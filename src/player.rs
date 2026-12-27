//! Audio playback engine.
//!
//! Three threads share the work. One decodes into a queue of about a second,
//! the system's own real-time thread plays from it, and the last one opens and
//! closes the output. A phone call or unplugged headphones can take the output
//! away without losing the track, and nothing waits for the network or the UI.
//!
//! Android and desktop only differ in the output itself, see [`output`].

mod focus;
#[cfg_attr(target_os = "android", path = "player/android.rs")]
#[cfg_attr(not(target_os = "android"), path = "player/desktop.rs")]
mod output;

use crate::audio::{Audio, Frame, Resampler};
use crate::models::SavedTrack;
use crate::source::GrowingBuffer;
use crate::{media_session, simd};
use anyhow::{Context, Result};
use focus::Focus;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tokio::runtime::Handle;

/// Until the listener chooses another one. The phone's volume keys are the only
/// control on its screen.
const VOLUME: f32 = if cfg!(target_os = "android") {
    1.0
} else {
    0.8
};

/// Decoded audio on its way to the output.
struct Pcm {
    // The first field goes first, so that the decoder finds the queue abandoned
    // when the second one wakes it up.
    frames: rtrb::Consumer<Frame>,
    decoder: Decoder,
    rate: u32,
}

struct Decoder(thread::Thread);

impl Drop for Decoder {
    fn drop(&mut self) {
        self.0.unpark();
    }
}

/// The decoder owns the potentially blocking network reader. It fills a queue
/// of one second and sleeps until half of it has been played, which wakes the
/// processor twice a second and not at all during a pause. Replacing the
/// consumer on seek/skip ends it and discards any old predecoded audio.
fn decode(mut audio: Audio, threads: &Handle) -> Result<Pcm> {
    let rate = output::rate(audio.rate());
    let mut resampler = (audio.rate() != rate).then(|| Resampler::new(audio.rate(), rate));
    let (mut queue, frames) = rtrb::RingBuffer::new(rate as usize);
    let mut push = move |mut frames: &[Frame]| {
        while !frames.is_empty() && !queue.is_abandoned() {
            frames = queue.push_partial_slice(frames).1;
            if !frames.is_empty() {
                thread::park();
            }
        }
        frames.is_empty()
    };
    let (started, start) = mpsc::channel();
    threads.spawn_blocking(move || {
        let _ = started.send(thread::current());
        while let Some(frames) = audio.read() {
            let frames = match &mut resampler {
                Some(resampler) => resampler.process(frames),
                None => frames,
            };
            if !push(frames) {
                return;
            }
        }
        if let Some(mut resampler) = resampler {
            push(resampler.finish());
        }
    });
    Ok(Pcm {
        frames,
        decoder: Decoder(start.recv().context("start decoder")?),
        rate,
    })
}

struct Shared {
    pcm: Option<Pcm>,
    buffer: Option<GrowingBuffer>,
    version: u64,
    /// The decoder for the new position is not ready yet. The output goes on
    /// with silence, so that the seek does not count as a pause.
    seeking: bool,
    focus: Focus,
    volume: f32,
    /// The volume at the end of what has been played.
    last_volume: f32,
    /// Position in the track, in frames of the current rate.
    frames_played: u64,
    /// How much audio the output holds at most. Whenever some of that is played,
    /// it asks for more.
    held: Duration,
    rate: u32,
    /// Frames of silence since audio last ran out.
    starved: u64,
    finished: bool,
    callbacks: u64,
}

pub(crate) struct PreparedSource {
    pcm: Pcm,
    buffer: GrowingBuffer,
    start: Duration,
    total: Option<Duration>,
}

impl Shared {
    fn loaded(&self) -> bool {
        (self.pcm.is_some() || self.seeking) && !self.finished
    }

    fn playing(&self) -> bool {
        self.focus.playing() && self.loaded()
    }

    /// Continue with other audio, or with none, at a position of the track.
    fn move_to(&mut self, position: Duration, pcm: Option<Pcm>) {
        if let Some(pcm) = &pcm {
            self.rate = pcm.rate;
        }
        self.pcm = pcm;
        self.frames_played = (position.as_secs_f64() * f64::from(self.rate)) as u64;
        self.starved = 0;
        self.seeking = false;
        self.finished = false;
    }

    fn pause(&mut self) {
        if self.focus.release() {
            media_session::abandon_audio_focus();
        }
    }
}

#[derive(Clone)]
pub struct PlayerRemote {
    shared: Arc<Mutex<Shared>>,
    output: mpsc::Sender<Command>,
    threads: Handle,
}

impl PlayerRemote {
    fn new(output: mpsc::Sender<Command>, threads: Handle) -> Self {
        let shared = Shared {
            pcm: None,
            buffer: None,
            version: 0,
            seeking: false,
            focus: Focus::default(),
            volume: VOLUME,
            last_volume: VOLUME,
            frames_played: 0,
            held: Duration::ZERO,
            rate: 48_000,
            starved: 0,
            finished: false,
            callbacks: 0,
        };
        Self {
            shared: Arc::new(Mutex::new(shared)),
            output,
            threads,
        }
    }

    /// Plays without an output, which nobody can hear.
    #[cfg(test)]
    pub(crate) fn silent() -> Self {
        use tokio::runtime::Runtime;
        static THREADS: std::sync::LazyLock<Runtime> =
            std::sync::LazyLock::new(|| Runtime::new().unwrap());
        Self::new(mpsc::channel().0, THREADS.handle().clone())
    }

    pub fn is_paused(&self) -> bool {
        !self.shared.lock().unwrap().playing()
    }

    pub fn position(&self) -> Duration {
        let s = self.shared.lock().unwrap();
        Duration::from_secs_f64(s.frames_played as f64 / f64::from(s.rate))
    }

    /// The position may be ahead of what is heard by so much.
    pub fn held(&self) -> Duration {
        self.shared.lock().unwrap().held
    }

    pub fn pause(&self) {
        self.shared.lock().unwrap().pause();
        let _ = self.output.send(Command::Sync);
    }

    /// A track change also cancels a delayed focus grant or a pending
    /// seek. A paused decoder must not be resumable after a failed skip.
    pub(crate) fn clear_source(&self) {
        let mut s = self.shared.lock().unwrap();
        s.pause();
        s.version = s.version.wrapping_add(1);
        s.buffer = None;
        s.move_to(Duration::ZERO, None);
        let _ = self.output.send(Command::Sync);
    }

    pub fn resume(&self) {
        let mut s = self.shared.lock().unwrap();
        if s.loaded() {
            s.focus.request(media_session::request_audio_focus);
            let _ = self.output.send(Command::Sync);
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn focus_changed(&self, id: i64, change: i32) {
        let mut s = self.shared.lock().unwrap();
        let old = s.focus.playing();
        s.focus.change(id, change);
        if old != s.focus.playing() {
            log::info!(
                "audio focus playing={} frame={}",
                s.playing(),
                s.frames_played
            );
            let _ = self.output.send(Command::Sync);
        }
    }

    /// Open a track to play from `start`. This waits until the audio there has
    /// been downloaded, so keep it outside the engine's short publication lock.
    /// Transport commands can then supersede this request.
    pub(crate) fn prepare_source(
        &self,
        track: &SavedTrack,
        buffer: GrowingBuffer,
        start: Duration,
    ) -> Result<PreparedSource> {
        let audio = Audio::open_at(buffer.reader(), start, output::rate)?;
        // Not every file tells its length.
        let catalog = Duration::from_secs(track.duration.into());
        let total = audio.duration().or((!catalog.is_zero()).then_some(catalog));
        let pcm = decode(audio, &self.threads)?;
        Ok(PreparedSource {
            pcm,
            buffer,
            start,
            total,
        })
    }

    pub(crate) fn install_source(&self, source: PreparedSource) -> Option<Duration> {
        let mut s = self.shared.lock().unwrap();
        s.version = s.version.wrapping_add(1);
        s.buffer = Some(source.buffer);
        s.move_to(source.start, Some(source.pcm));
        s.focus.request(media_session::request_audio_focus);
        let _ = self.output.send(Command::Sync);
        source.total
    }

    /// Move at once and stay silent until the audio at `pos` is decoded.
    /// It may still have to be downloaded, so never wait for it here: on
    /// Android this also runs on the main looper that delivers focus changes.
    pub fn seek(&self, pos: Duration) {
        let (buffer, reader, version) = {
            let mut s = self.shared.lock().unwrap();
            let Some(buffer) = s.buffer.clone() else {
                return;
            };
            s.version = s.version.wrapping_add(1);
            s.move_to(pos, None);
            s.seeking = true;
            let _ = self.output.send(Command::Sync);
            // The newest reader is the one that downloads follow. It also
            // releases a decoder blocked at the old position.
            let reader = buffer.reader();
            (buffer, reader, s.version)
        };
        let remote = self.clone();
        self.threads.spawn_blocking(move || {
            let started = std::time::Instant::now();
            let audio = Audio::open_at(reader, pos, output::rate);
            let pcm = audio.and_then(|audio| decode(audio, &remote.threads));
            {
                let mut s = remote.shared.lock().unwrap();
                if version != s.version {
                    return;
                }
                match pcm {
                    Ok(pcm) => {
                        log::info!("seek to {pos:?} ready in {:?}", started.elapsed());
                        s.move_to(pos, Some(pcm));
                    }
                    Err(e) => {
                        // The UI offers to continue from here.
                        buffer.fail(format!("seek to {pos:?}: {e:#}"));
                        s.move_to(pos, None);
                    }
                }
                let _ = remote.output.send(Command::Sync);
            }
            media_session::refresh_position();
        });
    }

    /// Play into the output's buffer. `held` is how much of what it got before
    /// is still to be heard. This is the system's real-time thread, which must
    /// neither decode nor wait.
    fn render(&self, frames: &mut [Frame], rate: u32, held: Duration) {
        // Everybody else holds the lock for less than a microsecond. Giving up
        // at once would be heard as a click.
        let lock = (0..200).find_map(|_| {
            std::hint::spin_loop();
            self.shared.try_lock().ok()
        });
        let Some(mut s) = lock else {
            frames.fill([0.0; 2]);
            return;
        };
        s.callbacks = s.callbacks.wrapping_add(1);
        if !s.playing() {
            frames.fill([0.0; 2]);
            return;
        }
        let mut played = 0;
        let mut over = false;
        // This output may be about to be replaced by one with another rate.
        if let Some(pcm) = s.pcm.as_mut().filter(|pcm| pcm.rate == rate) {
            played = pcm.frames.pop_partial_slice(frames).0.len();
            // An underrun is temporary as long as the decoder is alive.
            over = pcm.frames.is_abandoned() && pcm.frames.is_empty();
            if pcm.frames.slots() < pcm.frames.buffer().capacity() / 2 {
                pcm.decoder.0.unpark();
            }
        }
        let (audio, silence) = frames.split_at_mut(played);
        simd::gain(audio, s.last_volume, s.volume);
        s.last_volume = s.volume;
        silence.fill([0.0; 2]);
        s.frames_played += audio.len() as u64;
        // A broken clock must not make a wait endless.
        s.held = held.min(Duration::from_secs(2));
        // Closing the output cuts off what it still holds, so wait until that
        // is only silence.
        let ended = over && s.starved as f64 >= s.held.as_secs_f64() * f64::from(rate);
        s.starved = if silence.is_empty() {
            0
        } else {
            s.starved + silence.len() as u64
        };
        if ended {
            s.finished = true;
            // The next song should not wait until the output is checked again.
            let _ = self.output.send(Command::Sync);
        }
    }
}

enum Command {
    Sync,
    Disconnected(u64),
    Quit,
}

/// Only this thread owns the stream. On Android it can recover while the
/// Activity is suspended. A phone call may switch routes, invalidate AAudio or
/// leave it stalled without a disconnect callback.
fn run_output(remote: PlayerRemote, commands: mpsc::Receiver<Command>, finished: impl Fn()) {
    let mut stream = None;
    let mut stream_rate = 0;
    let mut stream_id = 0;
    let mut last_callbacks = 0;
    let mut poll = None;
    loop {
        let event = match poll {
            Some(delay) => commands.recv_timeout(delay),
            None => commands
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match event {
            Ok(Command::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Command::Disconnected(id)) if id == stream_id => stream = None,
            Ok(Command::Disconnected(_)) => continue,
            _ => {}
        }
        let (playing, completed, callbacks, version, rate) = {
            let mut s = remote.shared.lock().unwrap();
            // Consume EOF once. Explicit stop clears pcm first, and temporary
            // focus loss leaves both the decoder and the queue intact.
            let completed = s.finished && s.pcm.take().is_some();
            if completed {
                s.pause();
            }
            (s.playing(), completed, s.callbacks, s.version, s.rate)
        };
        if !playing {
            stream = None;
            poll = None;
            if completed {
                media_session::refresh_playback();
                // Closing the route can take time. A manual skip or seek
                // during close must not also trigger the previous EOF.
                let advance = {
                    let s = remote.shared.lock().unwrap();
                    s.version == version && !s.buffer.as_ref().is_some_and(GrowingBuffer::failed)
                };
                if advance {
                    finished();
                }
            }
            continue;
        }
        if event.is_err() && stream.is_some() && last_callbacks == callbacks {
            log::warn!("the audio output stalled, reopening it");
            stream = None;
        }
        last_callbacks = callbacks;
        poll = Some(Duration::from_secs(1));
        if stream_rate != rate {
            stream = None;
        }
        if stream.is_none() {
            stream_id += 1;
            stream_rate = rate;
            let (player, id) = (remote.clone(), stream_id);
            let commands = remote.output.clone();
            let opened = output::open(
                rate,
                move |frames, held| player.render(frames, rate, held),
                move || drop(commands.send(Command::Disconnected(id))),
            );
            match opened {
                Ok(output) => {
                    log::info!(
                        "audio output {id} started at {:?}, {rate} Hz",
                        remote.position()
                    );
                    stream = Some(output);
                }
                Err(e) => {
                    log::warn!("audio output: {e:#}, retrying");
                    poll = Some(Duration::from_millis(500));
                    // Another device can have taken over that wants another rate.
                    if output::rate(rate) != rate {
                        remote.seek(remote.position());
                    }
                }
            }
        }
    }
}

pub struct Player {
    remote: PlayerRemote,
    pub current: Option<Arc<SavedTrack>>,
    pub volume: f32,
    pub total: Option<Duration>,
}

impl Player {
    /// `finished` runs when a track ends by itself, even while the UI sleeps.
    pub fn new(threads: Handle, finished: impl Fn() + Send + 'static) -> Result<Self> {
        output::check()?;
        let (output, commands) = mpsc::channel();
        let remote = PlayerRemote::new(output, threads);
        let worker = remote.clone();
        thread::Builder::new()
            .name("esound-output".into())
            .spawn(move || run_output(worker, commands, finished))?;
        Ok(Self::with(remote))
    }

    fn with(remote: PlayerRemote) -> Self {
        Self {
            remote,
            current: None,
            volume: VOLUME,
            total: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn silent() -> Self {
        Self::with(PlayerRemote::silent())
    }

    pub fn remote(&self) -> PlayerRemote {
        self.remote.clone()
    }
    pub fn has_track(&self) -> bool {
        self.current.is_some()
    }
    pub fn position(&self) -> Duration {
        self.remote.position()
    }
    pub fn held(&self) -> Duration {
        self.remote.held()
    }
    pub fn seek(&self, pos: Duration) {
        self.remote.seek(pos);
    }
    pub fn pause(&self) {
        self.remote.pause();
    }
    pub fn resume(&self) {
        self.remote.resume();
    }
    pub fn is_paused(&self) -> bool {
        self.remote.is_paused()
    }
    pub fn toggle_pause(&self) {
        if self.is_paused() {
            self.resume();
        } else {
            self.pause();
        }
    }
    pub(crate) fn stream_failed(&self) -> bool {
        let s = self.remote.shared.lock().unwrap();
        s.buffer.as_ref().is_some_and(GrowingBuffer::failed)
    }
    /// The listener is waiting for audio.
    pub fn is_buffering(&self) -> bool {
        let s = self.remote.shared.lock().unwrap();
        // At the end of the song, only the output still has something to play.
        let ending = s.pcm.as_ref().is_some_and(|p| p.frames.is_abandoned());
        s.playing() && !ending && s.starved > u64::from(s.rate) / 4
    }
    pub fn is_empty(&self) -> bool {
        !self.remote.shared.lock().unwrap().loaded()
    }
    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        self.remote.shared.lock().unwrap().volume = self.volume;
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.remote.clear_source();
        let _ = self.remote.output.send(Command::Quit);
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use crate::audio::{difference, rest, test_webm};
    use std::time::Instant;

    const RATE: u32 = 48_000;
    /// What the output has not played yet, two and a half blocks.
    const HELD: Duration = Duration::from_millis(25);

    /// A player that already plays this file at full volume.
    fn play(file: &[u8]) -> PlayerRemote {
        play_from(file, Duration::ZERO)
    }

    fn play_from(file: &[u8], start: Duration) -> PlayerRemote {
        let remote = PlayerRemote::silent();
        let buffer = GrowingBuffer::from_vec(file.to_vec());
        let source = remote.prepare_source(&SavedTrack::default(), buffer, start);
        remote.install_source(source.unwrap());
        let mut s = remote.shared.lock().unwrap();
        (s.volume, s.last_volume) = (1.0, 1.0);
        drop(s);
        remote
    }

    /// Be the output, for as long as it takes to hear this many frames. Real
    /// ones are slower and give the decoder more time.
    fn hear(remote: &PlayerRemote, count: usize) -> Vec<Frame> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut heard = Vec::new();
        while heard.len() < count {
            assert!(Instant::now() < deadline, "{} of {count}", heard.len());
            let mut frames = [[f32::NAN; 2]; 480];
            let wanted = frames.len().min(count - heard.len());
            let before = remote.shared.lock().unwrap().frames_played;
            remote.render(&mut frames[..wanted], RATE, HELD);
            let after = remote.shared.lock().unwrap().frames_played;
            let (audio, silence) = frames[..wanted].split_at((after - before) as usize);
            assert!(silence.iter().all(|&frame| frame == [0.0; 2]));
            heard.extend(audio);
            if !silence.is_empty() {
                thread::sleep(Duration::from_millis(1));
            }
        }
        heard
    }

    #[test]
    fn a_track_plays_to_its_last_sample_and_then_ends() {
        let file = test_webm(4);
        let all = rest(&mut Audio::open(GrowingBuffer::from_vec(file.clone()).reader()).unwrap());
        let mut remote = play(&file);
        let (output, commands) = mpsc::channel();
        remote.output = output;
        assert_eq!(hear(&remote, all.len()), all);
        // What the system has not played yet needs the output a little longer.
        for _ in 0..3 {
            remote.render(&mut [[0.0; 2]; 480], RATE, HELD);
            assert!(!remote.is_paused() && commands.try_recv().is_err());
        }
        remote.render(&mut [[0.0; 2]; 480], RATE, HELD);
        assert!(remote.is_paused() && remote.shared.lock().unwrap().finished);
        // Once is enough to go on to the next song.
        remote.render(&mut [[0.0; 2]; 480], RATE, HELD);
        assert!(matches!(commands.try_recv(), Ok(Command::Sync)));
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn a_pause_keeps_the_place() {
        let file = test_webm(3);
        let all = rest(&mut Audio::open(GrowingBuffer::from_vec(file.clone()).reader()).unwrap());
        let remote = play(&file);
        assert_eq!(hear(&remote, 10_000), all[..10_000]);
        remote.pause();
        let mut frames = [[1.0; 2]; 480];
        remote.render(&mut frames, RATE, HELD);
        assert!(remote.is_paused() && frames == [[0.0; 2]; 480]);
        remote.resume();
        assert_eq!(hear(&remote, 10_000), all[10_000..20_000]);
    }

    #[test]
    fn a_seek_moves_at_once_and_is_heard_from_the_exact_sample() {
        let file = test_webm(6);
        let all = rest(&mut Audio::open(GrowingBuffer::from_vec(file.clone()).reader()).unwrap());
        let remote = play(&file);
        hear(&remote, 1000);
        // Only the last of them counts.
        for seconds in [5, 1, 3] {
            remote.seek(Duration::from_secs(seconds));
            assert_eq!(remote.position(), Duration::from_secs(seconds));
        }
        let heard = hear(&remote, 4800);
        assert!(difference(&heard, &all[3 * RATE as usize..]) < 0.02);
        assert_eq!(remote.position(), Duration::from_millis(3100));
        // A paused song can be moved as well, and stays paused.
        remote.pause();
        remote.seek(Duration::from_secs(1));
        while remote.shared.lock().unwrap().seeking {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(remote.is_paused());
        remote.resume();
        assert!(difference(&hear(&remote, 4800), &all[RATE as usize..]) < 0.02);
    }

    #[test]
    fn a_track_can_start_in_the_middle() {
        let file = test_webm(4);
        let all = rest(&mut Audio::open(GrowingBuffer::from_vec(file.clone()).reader()).unwrap());
        let remote = play_from(&file, Duration::from_secs(2));
        assert_eq!(remote.position(), Duration::from_secs(2));
        let heard = hear(&remote, 4800);
        assert!(difference(&heard, &all[2 * RATE as usize..]) < 0.02);
        assert_eq!(remote.position(), Duration::from_millis(2100));
    }

    #[test]
    fn the_volume_changes_without_a_step() {
        let remote = play(&test_webm(2));
        let loud = hear(&remote, 480);
        remote.shared.lock().unwrap().volume = 0.0;
        let fading = hear(&remote, 480);
        let step = |a: &Frame, b: &Frame| (a[0] - b[0]).abs();
        let steps = loud.windows(2).map(|w| step(&w[0], &w[1]));
        let largest = steps.fold(0.0, f32::max);
        assert!(step(&loud[479], &fading[0]) <= largest * 1.1);
        assert!(fading[479][0].abs() < 1e-6);
        assert_eq!(hear(&remote, 480), [[0.0; 2]; 480]);
    }

    #[test]
    fn a_decoder_ends_with_its_track_and_leaves_its_thread_to_the_next() {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let threads = runtime.as_ref().unwrap().handle();
        let buffer = GrowingBuffer::from_vec(test_webm(10));
        let start = || decode(Audio::open(buffer.reader()).unwrap(), threads).unwrap();
        let pcm = start();
        let first = pcm.decoder.0.id();
        // Wait until it sleeps because its queue is full.
        while pcm.frames.slots() < RATE as usize {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(buffer.owners(), 2);
        drop(pcm);
        let deadline = Instant::now() + Duration::from_secs(5);
        while buffer.owners() > 1 {
            assert!(Instant::now() < deadline, "the decoder still waits");
            thread::sleep(Duration::from_millis(1));
        }
        // It takes a moment until it is ready for more.
        while start().decoder.0.id() != first {
            assert!(Instant::now() < deadline, "every track has its own thread");
            thread::sleep(Duration::from_millis(1));
        }
    }
}
