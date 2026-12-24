use super::{SavedTrack, focus::Focus, pick_total, track_duration};
use crate::opus_source::{open_audio, open_audio_at};
use crate::{media_session, source::GrowingBuffer};
use anyhow::{Context, Result};
use oboe::{
    AudioOutputCallback, AudioStream, AudioStreamAsync, AudioStreamBuilder, ContentType,
    DataCallbackResult, Error as OboeError, Output, PerformanceMode, SharingMode, Stereo, Usage,
};
use rodio::{Source, source::UniformSourceIterator};
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

/// Opus always decodes to this rate.
const DEFAULT_RATE: u32 = 48_000;
type Frame = (f32, f32);

/// Decoded audio on its way to the output.
struct Pcm {
    frames: rtrb::Consumer<Frame>,
    rate: u32,
}

/// The decoder owns the potentially blocking network reader. Decode in 20 ms
/// blocks directly into a bounded 160 ms queue. Replacing the consumer on
/// seek/skip disconnects its producer and discards any old predecoded data.
fn decode(source: Box<dyn Source<Item = f32> + Send>) -> Result<Pcm> {
    // Play CD-rate files as they are. Android's own resampler is far better
    // than the linear interpolation used for unusual rates here.
    let rate = match source.sample_rate().get() {
        44_100 => 44_100,
        _ => DEFAULT_RATE,
    };
    let block = rate as usize / 50;
    let (mut producer, frames) = rtrb::RingBuffer::new(block * 8);
    thread::Builder::new()
        .name("esound-decode".into())
        .spawn(move || {
            let mut samples = UniformSourceIterator::new(
                source,
                NonZeroU16::new(2).unwrap(),
                NonZeroU32::new(rate).unwrap(),
            );
            let mut frames = std::iter::from_fn(|| Some((samples.next()?, samples.next()?)));
            while !producer.is_abandoned() {
                if let Ok(chunk) = producer.write_chunk_uninit(block) {
                    if chunk.fill_from_iter(&mut frames) < block {
                        break;
                    }
                } else {
                    thread::sleep(Duration::from_millis(40));
                }
            }
        })
        .context("start decoder")?;
    Ok(Pcm { frames, rate })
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
    /// Position in the track, in frames of the current rate.
    frames_played: u64,
    rate: u32,
    /// Frames of silence since audio last ran out.
    starved: u64,
    finished: bool,
    callbacks: u64,
}

pub(crate) struct PreparedSource {
    pcm: Pcm,
    buffer: GrowingBuffer,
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
}

impl PlayerRemote {
    pub fn is_paused(&self) -> bool {
        !self.shared.lock().unwrap().playing()
    }

    pub fn position(&self) -> Duration {
        let s = self.shared.lock().unwrap();
        Duration::from_secs_f64(s.frames_played as f64 / f64::from(s.rate))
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

    /// Opening a demuxer may block. Keep it outside the engine's short
    /// publication lock so transport commands can supersede this request.
    pub(crate) fn prepare_source(
        track: &SavedTrack,
        buffer: GrowingBuffer,
    ) -> Result<PreparedSource> {
        let source = open_audio(buffer.reader(), track_duration(track))?;
        let total = pick_total(source.total_duration(), track.duration);
        let pcm = decode(source)?;
        Ok(PreparedSource { pcm, buffer, total })
    }

    pub(crate) fn install_source(&self, source: PreparedSource) -> Option<Duration> {
        let mut s = self.shared.lock().unwrap();
        s.version = s.version.wrapping_add(1);
        s.buffer = Some(source.buffer);
        s.move_to(Duration::ZERO, Some(source.pcm));
        s.focus.request(media_session::request_audio_focus);
        let _ = self.output.send(Command::Sync);
        source.total
    }

    pub fn play_source(
        &self,
        track: &SavedTrack,
        buffer: GrowingBuffer,
    ) -> Result<Option<Duration>> {
        Ok(self.install_source(Self::prepare_source(track, buffer)?))
    }

    /// Move at once and stay silent until the audio at `pos` is decoded.
    /// It may still have to be downloaded, so never wait for it here: this
    /// also runs on the main looper that delivers focus changes.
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
        let result = thread::Builder::new()
            .name("esound-seek".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                let pcm = open_audio_at(reader, pos).and_then(decode);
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
        if let Err(e) = result {
            log::warn!("start seek: {e}");
        }
    }
}

enum Command {
    Sync,
    Disconnected(u64),
    Quit,
}

struct Callback {
    remote: PlayerRemote,
    stream_id: u64,
    rate: u32,
}

impl AudioOutputCallback for Callback {
    type FrameType = (f32, Stereo);

    fn on_error_after_close(&mut self, _: &mut dyn oboe::AudioOutputStreamSafe, error: OboeError) {
        log::warn!("Oboe stream {} closed: {error:?}", self.stream_id);
        let _ = self
            .remote
            .output
            .send(Command::Disconnected(self.stream_id));
    }

    fn on_audio_ready(
        &mut self,
        _: &mut dyn oboe::AudioOutputStreamSafe,
        frames: &mut [Frame],
    ) -> DataCallbackResult {
        // Never wait on a control operation or decode in the real-time thread.
        let Ok(mut s) = self.remote.shared.try_lock() else {
            frames.fill((0.0, 0.0));
            return DataCallbackResult::Continue;
        };
        s.callbacks = s.callbacks.wrapping_add(1);
        if !s.playing() {
            frames.fill((0.0, 0.0));
            return DataCallbackResult::Continue;
        }
        let volume = s.volume;
        // This output may be about to be replaced by one with another rate.
        let Some(pcm) = s.pcm.as_mut().filter(|pcm| pcm.rate == self.rate) else {
            frames.fill((0.0, 0.0));
            s.starved += frames.len() as u64;
            return DataCallbackResult::Continue;
        };
        let (audio, silence) = pcm.frames.pop_partial_slice(frames);
        super::gain::apply(audio, volume);
        silence.fill((0.0, 0.0));
        // An underrun is temporary as long as the decoder is alive.
        s.finished = pcm.frames.is_abandoned() && pcm.frames.is_empty();
        s.frames_played += audio.len() as u64;
        s.starved = if silence.is_empty() {
            0
        } else {
            s.starved + silence.len() as u64
        };
        DataCallbackResult::Continue
    }
}

fn open_output(callback: Callback) -> oboe::Result<AudioStreamAsync<Output, Callback>> {
    let mut stream = AudioStreamBuilder::default()
        .set_usage(Usage::Media)
        .set_content_type(ContentType::Music)
        .set_performance_mode(PerformanceMode::None)
        .set_sharing_mode(SharingMode::Shared)
        .set_format::<f32>()
        .set_channel_count::<Stereo>()
        .set_sample_rate(callback.rate as i32)
        .set_callback(callback)
        .open_stream()?;
    stream.start()?;
    Ok(stream)
}

/// Only this thread owns the stream. It can recover while the Activity
/// is suspended. A phone call may switch routes, invalidate AAudio or
/// leave it stalled without a disconnect callback.
fn run_output(remote: PlayerRemote, commands: mpsc::Receiver<Command>) {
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
        let (playing, finished, callbacks, version, rate) = {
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
            if finished {
                media_session::refresh_playback();
                // Closing the route can take time. A manual skip or seek
                // during close must not also trigger the previous EOF.
                let advance = {
                    let s = remote.shared.lock().unwrap();
                    s.version == version && !s.buffer.as_ref().is_some_and(GrowingBuffer::failed)
                };
                if advance {
                    media_session::next_on_completion();
                }
            }
            continue;
        }
        if event.is_err() && stream.is_some() && last_callbacks == callbacks {
            log::warn!("Oboe callbacks stalled, reopening output");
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
            match open_output(Callback {
                remote: remote.clone(),
                stream_id,
                rate,
            }) {
                Ok(output) => {
                    log::info!(
                        "Oboe output {stream_id} started at {:?}, {rate} Hz",
                        remote.position()
                    );
                    stream = Some(output);
                }
                Err(e) => {
                    log::warn!("Oboe open/start failed: {e:?}, retrying");
                    poll = Some(Duration::from_millis(500));
                }
            }
        }
    }
}

pub struct Player {
    remote: PlayerRemote,
    pub current: Option<SavedTrack>,
    pub volume: f32,
    pub total: Option<Duration>,
}

impl Player {
    pub fn new() -> Result<Self> {
        let (output, commands) = mpsc::channel();
        let remote = PlayerRemote {
            output,
            shared: Arc::new(Mutex::new(Shared {
                pcm: None,
                buffer: None,
                version: 0,
                seeking: false,
                focus: Focus::default(),
                // The phone's volume keys are the only control on screen.
                volume: 1.0,
                frames_played: 0,
                rate: DEFAULT_RATE,
                starved: 0,
                finished: false,
                callbacks: 0,
            })),
        };
        let worker = remote.clone();
        thread::Builder::new()
            .name("esound-output".into())
            .spawn(move || run_output(worker, commands))?;
        Ok(Self {
            remote,
            current: None,
            volume: 1.0,
            total: None,
        })
    }

    pub fn play_source(&mut self, track: SavedTrack, buffer: GrowingBuffer) -> Result<()> {
        self.total = self.remote.play_source(&track, buffer)?;
        self.current = Some(track);
        Ok(())
    }

    pub fn play_file(&mut self, track: SavedTrack, path: &std::path::Path) -> Result<()> {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        self.play_source(track, GrowingBuffer::from_vec(bytes))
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
        s.playing() && s.starved > u64::from(s.rate) / 4
    }
    pub fn is_empty(&self) -> bool {
        !self.remote.shared.lock().unwrap().loaded()
    }
    pub fn stop(&mut self) {
        self.remote.clear_source();
        self.current = None;
        self.total = None;
    }
    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        self.remote.shared.lock().unwrap().volume = self.volume;
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
        let _ = self.remote.output.send(Command::Quit);
    }
}
