//! Background engine: owns the async runtime and the HTTP client, runs all
//! network/disk work off the UI thread, and reports results back through a
//! channel. The UI drains [`Engine::poll`] every frame.

use crate::deezer::Deezer;
use crate::lyrics::{self, Lyrics};
use crate::models::*;
use crate::opus_source::file_duration;
use crate::queue::QueueSnapshot;
use crate::search;
use crate::source::{self, GrowingBuffer, Playable, YouTubeSource};
use crate::storage::DownloadIndex;
use crate::tunnel::{self, Profile};
use crate::updater::{self, Update};
use crate::youtube::Innertube;
use anyhow::Context;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

/// Artwork, decoded off the UI thread.
pub struct Cover {
    pub image: egui::ColorImage,
    /// As downloaded, for the Android notification.
    pub bytes: bytes::Bytes,
    pub tint: egui::Color32,
}

/// A result produced by a background task, consumed by the UI.
pub enum Event {
    Home {
        chart: Vec<SavedTrack>,
        releases: Vec<AlbumCard>,
    },
    /// `None` without a connection.
    Search(String, Option<SearchResults>),
    Album(AlbumDetail),
    ArtistTop {
        artist: ArtistCard,
        tracks: Vec<SavedTrack>,
    },
    /// The album or artist with this id did not load.
    PageFailed(u64),
    Cover(String, Option<Cover>),
    /// `None` when the lyrics service does not know the track.
    Lyrics(u64, anyhow::Result<Option<Lyrics>>),
    /// A playable audio source ready to hand to the player. The
    /// buffer may still be filling in the background — the player's
    /// reader-side reads briefly block when they reach the live
    /// edge. Keeping the `GrowingBuffer` (rather than a
    /// `GrowingReader`) here lets the player stash it in its shared
    /// state so `seek` can rebuild a decoder at any offset without
    /// re-fetching the audio. The last field is where to start.
    #[cfg(not(target_os = "android"))]
    AudioReady(SavedTrack, GrowingBuffer, Duration),
    /// Android installed the source already. The UI only mirrors metadata.
    #[cfg(target_os = "android")]
    Playing(SavedTrack, Option<Duration>),
    PlaybackStarted,
    PlaybackFailed(anyhow::Error),
    /// The new version, if there is one.
    UpdateChecked(anyhow::Result<Option<Update>>),
    /// The share of the new version that has arrived.
    UpdateProgress(f32),
    /// The user cancelled, or it failed.
    UpdateStopped(anyhow::Result<()>),
    /// A track finished downloading to `path`.
    Downloaded(SavedTrack, PathBuf),
    /// `None` when the audio was available but could not be saved.
    DownloadFailed(u64, Option<anyhow::Error>),
    /// The new tunnel is in use. Keep the profile for the next start.
    TunnelReady(Profile),
    TunnelFailed,
}

type PlaybackSlot = Arc<std::sync::Mutex<Option<PendingPlayback>>>;

/// A stream can outlive its resolver once the prebuffer has been handed off.
/// Keep both handles in one slot so a skip cancels either phase atomically.
struct PendingPlayback {
    resolver: tokio::task::AbortHandle,
    transfer: Option<tokio::task::AbortHandle>,
}

impl PendingPlayback {
    fn abort(self) {
        self.resolver.abort();
        if let Some(task) = self.transfer {
            task.abort();
        }
    }

    fn start_transfer(
        &mut self,
        buffer: &GrowingBuffer,
        fetch: impl Future<Output = ()> + Send + 'static,
    ) {
        // Construct before spawning: abort can precede the very first poll.
        // Blocking demuxers and spawn_blocking prebuffer tasks cannot be
        // cancelled by Tokio and must be woken on every cancellation path.
        struct WakeOnCancel(Option<GrowingBuffer>);
        impl Drop for WakeOnCancel {
            fn drop(&mut self) {
                if let Some(buffer) = self.0.take() {
                    buffer.fail("playback cancelled");
                }
            }
        }
        let mut guard = WakeOnCancel(Some(buffer.clone()));
        let task = tokio::spawn(async move {
            fetch.await;
            // The transfer already sealed the buffer or reported an error.
            drop(guard.0.take());
        });
        self.transfer = Some(task.abort_handle());
    }
}

/// `Send + Sync` clone of the engine's shared state. Hands the
/// background media-session callbacks everything they need to start
/// a new track (resolve, fetch, hand to `PlayerRemote`) without
/// borrowing `Engine` itself.
#[derive(Clone)]
pub struct EngineHandle {
    rt: tokio::runtime::Handle,
    http: reqwest::Client,
    yt: Arc<YouTubeSource>,
    tx: Sender<Event>,
    ctx: egui::Context,
    queue: Arc<std::sync::Mutex<QueueSnapshot>>,
    downloads: Arc<std::sync::Mutex<DownloadIndex>>,
    #[cfg(target_os = "android")]
    player_remote: Arc<std::sync::Mutex<Option<crate::player::PlayerRemote>>>,
    pending_play: PlaybackSlot,
}

impl EngineHandle {
    pub fn media_next(&self) -> bool {
        self.step(true)
    }

    pub fn media_prev(&self) -> bool {
        self.step(false)
    }

    /// Continue with a track chosen further down the queue.
    pub fn jump(&self, index: usize) -> bool {
        let track = self.queue.lock().unwrap().jump(index);
        let found = track.is_some();
        if let Some(track) = track {
            self.start_play(track, Duration::ZERO);
        }
        found
    }

    fn step(&self, forward: bool) -> bool {
        let (track, refill) = self.queue.lock().unwrap().request_step(forward);
        if let Some((generation, seed)) = refill {
            self.fetch_radio(generation, seed);
        }
        if let Some(track) = track {
            self.start_play(track, Duration::ZERO);
            true
        } else {
            false
        }
    }

    fn fetch_radio(&self, generation: u64, seed: SavedTrack) {
        let handle = self.clone();
        self.rt.spawn(async move {
            let video = handle.yt.match_video(&seed).await;
            let result = match &video {
                Ok(id) => {
                    Innertube::new(handle.http.clone())
                        .recommendations(id)
                        .await
                }
                Err(e) => Err(anyhow::anyhow!("radio seed unavailable: {e}")),
            };
            if let Err(e) = &result {
                log::warn!("YouTube Music radio: {e}");
            }
            let next = handle.queue.lock().unwrap().complete_radio(
                generation,
                video.ok(),
                result.unwrap_or_default(),
            );
            handle.ctx.request_repaint();
            if let Some(track) = next {
                handle.start_play(track, Duration::ZERO);
            }
        });
    }

    /// Resolve the best source for a track and make its audio available:
    /// local files are read off-thread and returned as bytes; remote URLs
    /// are resolved only for full-length recordings.
    fn start_play(&self, track: SavedTrack, start: Duration) {
        let (yt, tx, ctx) = (self.yt.clone(), self.tx.clone(), self.ctx.clone());
        #[cfg(target_os = "android")]
        let remote_slot = self.player_remote.clone();
        // Rapid taps, including Next from the lock screen, must not let
        // a slower search replace the most recent track.
        let mut pending = self.pending_play.lock().unwrap();
        // Queue navigation and a completing radio request can arrive on
        // different threads. A late result must not supersede a newer tap.
        if self
            .queue
            .lock()
            .unwrap()
            .current()
            .is_some_and(|current| current.id != track.id)
        {
            return;
        }
        if let Some(previous) = pending.take() {
            previous.abort();
        }
        // Do not keep playing the previous song behind an unavailable one.
        #[cfg(target_os = "android")]
        if let Some(remote) = remote_slot.lock().unwrap().as_ref() {
            remote.clear_source();
            crate::media_session::refresh_playback();
        }
        Engine::emit(&tx, &ctx, Event::PlaybackStarted);
        let radio = self.queue.lock().unwrap().request_radio();
        if let Some((generation, seed)) = radio {
            self.fetch_radio(generation, seed);
        }
        let active = self.pending_play.clone();
        let downloads = self.downloads.clone();
        let play = self.rt.spawn(async move {
            let mut track = track;
            if track.local_path.is_none() && track.youtube_id.is_some() {
                track.local_path = downloads
                    .lock()
                    .unwrap()
                    .for_radio(&track)
                    .map(str::to_owned);
            }
            let result = Self::load_buffer(yt, &track, &active).await;
            #[cfg(target_os = "android")]
            let result = result.and_then(|buffer| {
                let remote = remote_slot
                    .lock()
                    .unwrap()
                    .clone()
                    .context("Audio output unavailable")?;
                let prepared = crate::player::PlayerRemote::prepare_source(&track, buffer)
                    .context("Playback error")?;
                Ok((remote, prepared))
            });

            // Aborting a task does not interrupt synchronous decoder setup.
            // Serialize only the final installation and event with start_play.
            let mut pending = active.lock().unwrap();
            let Some(current) = pending
                .as_mut()
                .filter(|p| p.resolver.id() == tokio::task::id())
            else {
                return;
            };
            let event = match result {
                Err(e) => {
                    if let Some(task) = current.transfer.take() {
                        task.abort();
                    }
                    #[cfg(target_os = "android")]
                    crate::media_session::hide();
                    Event::PlaybackFailed(e)
                }
                #[cfg(not(target_os = "android"))]
                Ok(buffer) => Event::AudioReady(track, buffer, start),
                #[cfg(target_os = "android")]
                Ok((remote, prepared)) => {
                    let total = remote.install_source(prepared);
                    if !start.is_zero() {
                        remote.seek(start);
                    }
                    let mut snap = crate::media_session::Snapshot::from_track(
                        &track,
                        remote.position(),
                        !remote.is_paused(),
                    );
                    if let Some(duration) = total {
                        snap.duration_ms = duration.as_millis() as u64;
                    }
                    crate::media_session::set_state(snap);
                    Event::Playing(track, total)
                }
            };
            Engine::emit(&tx, &ctx, event);
        });
        *pending = Some(PendingPlayback {
            resolver: play.abort_handle(),
            transfer: None,
        });
    }

    async fn load_buffer(
        yt: Arc<YouTubeSource>,
        track: &SavedTrack,
        active: &PlaybackSlot,
    ) -> anyhow::Result<GrowingBuffer> {
        let t0 = Instant::now();
        let stream = match source::resolve_best(&yt, track).await? {
            Playable::File(path) => {
                let bytes = tokio::fs::read(path).await.context("Open failed")?;
                return Ok(GrowingBuffer::from_vec(bytes));
            }
            Playable::Stream(stream) => stream,
        };
        let resolve_ms = t0.elapsed().as_millis();
        log::info!(
            "streaming '{}' as {} at {} b/s (resolved in {resolve_ms} ms)",
            track.title,
            stream.mime,
            stream.bitrate
        );

        let total = stream.content_length as usize;
        // The MP4 demuxer visits every fragment before the first sample.
        let (buf, prebuffer) = if stream.mime.starts_with("audio/mp4") {
            (GrowingBuffer::with_capacity(total), total)
        } else {
            (GrowingBuffer::for_playback(total), source::REFILL as usize)
        };
        let fetch = {
            let (buf, title) = (buf.clone(), track.title.clone());
            async move {
                let started = Instant::now();
                match yt.fetch(stream, &buf).await {
                    Ok(()) => log::info!(
                        "download complete for '{title}' — {} ms, {} KiB",
                        started.elapsed().as_millis(),
                        buf.len() / 1024
                    ),
                    Err(e) => log::warn!("stream err for '{title}': {e:#}"),
                }
            }
        };
        // Register before releasing the lock. A simultaneous skip
        // must either prevent spawning or see the transfer handle.
        active
            .lock()
            .unwrap()
            .as_mut()
            .filter(|p| p.resolver.id() == tokio::task::id())
            .context("playback superseded")?
            .start_transfer(&buf, fetch);
        tokio::task::spawn_blocking({
            let buf = buf.clone();
            move || buf.wait_until_ready(prebuffer)
        })
        .await
        .context("Prebuffer task died")?
        .context("Stream failed")?;
        log::info!(
            "audio ready for '{}' — prebuffer {} ms ({} KiB buffered)",
            track.title,
            t0.elapsed().as_millis().saturating_sub(resolve_ms),
            buf.len() / 1024
        );
        Ok(buf)
    }
}

pub struct Engine {
    rt: tokio::runtime::Runtime,
    http: reqwest::Client,
    dz: Deezer,
    /// Shared InnerTube-backed audio resolver. `Arc` so it clones cheaply
    /// into each spawned task; the inner `Mutex<HashMap>` caches video ids.
    yt: Arc<YouTubeSource>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    ctx: egui::Context,
    /// Shared queue state. Populated by `EsoundApp::play_queue` and
    /// read by the Android media-session Next/Prev handlers.
    queue: Arc<std::sync::Mutex<QueueSnapshot>>,
    downloads: Arc<std::sync::Mutex<DownloadIndex>>,
    /// Audio sink the engine can hand decoded sources to directly
    /// (so background Next/Prev actually start the next track even
    /// when the egui UI loop is suspended). Installed by the app
    /// after it creates the `Player`.
    #[cfg(target_os = "android")]
    player_remote: Arc<std::sync::Mutex<Option<crate::player::PlayerRemote>>>,
    pending_play: PlaybackSlot,
}

impl Engine {
    pub fn new(ctx: egui::Context) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()?;
        let http = crate::http::client()?;
        let dz = Deezer::new(http.clone());
        let yt = Arc::new(YouTubeSource::new(http.clone())?);
        let (tx, rx) = std::sync::mpsc::channel();
        Ok(Self {
            rt,
            http,
            dz,
            yt,
            tx,
            rx,
            ctx,
            queue: Arc::new(std::sync::Mutex::new(QueueSnapshot::default())),
            downloads: Arc::default(),
            #[cfg(target_os = "android")]
            player_remote: Arc::new(std::sync::Mutex::new(None)),
            pending_play: Arc::default(),
        })
    }

    pub fn set_queue(&self, tracks: Vec<SavedTrack>, pos: usize, radio: bool) {
        self.queue.lock().unwrap().replace(tracks, pos, radio);
    }

    pub fn play_next(&self, track: SavedTrack) {
        self.queue.lock().unwrap().play_next(track);
    }

    /// A radio that runs short of songs this way asks for more.
    pub fn remove_from_queue(&self, index: usize) {
        let mut queue = self.queue.lock().unwrap();
        queue.remove(index);
        let refill = queue.request_radio();
        drop(queue);
        if let Some((generation, seed)) = refill {
            self.handle().fetch_radio(generation, seed);
        }
    }

    pub fn set_downloads(&self, tracks: &[SavedTrack]) {
        let mut index = DownloadIndex::default();
        for track in tracks {
            index.insert(track);
        }
        *self.downloads.lock().unwrap() = index;
    }

    pub fn queue(&self) -> QueueSnapshot {
        self.queue.lock().unwrap().clone()
    }

    pub fn update_download(&self, id: u64, path: &std::path::Path) {
        let mut queue = self.queue.lock().unwrap();
        if queue.tracks.iter().any(|q| q.id == id) {
            for queued in Arc::make_mut(&mut queue.tracks)
                .iter_mut()
                .filter(|q| q.id == id)
            {
                queued.local_path = Some(path.to_string_lossy().into_owned());
            }
        }
    }

    /// Install an audio sink the engine can push decoded sources to
    /// without hopping through the UI thread. Called from
    /// `EsoundApp::new` once the Oboe player is up.
    #[cfg(target_os = "android")]
    pub fn set_player_remote(&self, remote: crate::player::PlayerRemote) {
        *self.player_remote.lock().unwrap() = Some(remote);
    }

    /// Cheap `Send + Sync + 'static` clone of the engine's shared
    /// state. Only exposes the thread-safe entry points — enough for
    /// the Android media-session Next / Previous callbacks.
    pub fn handle(&self) -> EngineHandle {
        EngineHandle {
            rt: self.rt.handle().clone(),
            http: self.http.clone(),
            yt: self.yt.clone(),
            tx: self.tx.clone(),
            ctx: self.ctx.clone(),
            queue: self.queue.clone(),
            downloads: self.downloads.clone(),
            #[cfg(target_os = "android")]
            player_remote: self.player_remote.clone(),
            pending_play: self.pending_play.clone(),
        }
    }

    /// Drain all pending events (called once per frame).
    pub fn poll(&self) -> Vec<Event> {
        self.rx.try_iter().collect()
    }

    fn emit(tx: &Sender<Event>, ctx: &egui::Context, ev: Event) {
        if let Event::PlaybackFailed(message) = &ev {
            log::warn!("playback failed: {message}");
        }
        let _ = tx.send(ev);
        ctx.request_repaint();
    }

    // ---- updates ---------------------------------------------------------

    pub fn check_update(&self) {
        let (http, tx, ctx) = (self.http.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let result = updater::check(&http).await;
            if let Err(e) = &result {
                log::warn!("check for updates: {e:#}");
            }
            Engine::emit(&tx, &ctx, Event::UpdateChecked(result));
        });
    }

    pub fn install_update(&self, update: Update, dir: PathBuf) {
        let (http, tx, ctx) = (self.http.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let progress = |share| Engine::emit(&tx, &ctx, Event::UpdateProgress(share));
            let result = async {
                let path = updater::download_path(&dir)?;
                updater::download(&http, &update, &path, progress).await?;
                progress(1.0);
                updater::install(&path).await
            };
            let result = result.await;
            if let Err(e) = &result {
                log::warn!("update: {e:#}");
            }
            Engine::emit(&tx, &ctx, Event::UpdateStopped(result.map(|_| ())));
        });
    }

    // ---- catalog actions -------------------------------------------------

    pub fn load_home(&self) {
        let (dz, tx, ctx) = (self.dz.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let (chart, releases) = tokio::join!(dz.chart_tracks(), dz.new_releases());
            Engine::emit(
                &tx,
                &ctx,
                Event::Home {
                    chart: chart.unwrap_or_default(),
                    releases: releases.unwrap_or_default(),
                },
            );
        });
    }

    pub fn search(&self, query: String) {
        let (dz, tx, ctx) = (self.dz.clone(), self.tx.clone(), self.ctx.clone());
        let yt = Innertube::new(self.http.clone());
        self.rt.spawn(async move {
            let results = search::search(&dz, &yt, &query).await;
            if let Err(e) = &results {
                log::warn!("search: {e:#}");
            }
            Engine::emit(&tx, &ctx, Event::Search(query, results.ok()));
        });
    }

    pub fn open_album(&self, id: u64) {
        let (dz, tx, ctx) = (self.dz.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            match dz.album(id).await {
                Ok(a) => {
                    Engine::emit(&tx, &ctx, Event::Album(a));
                }
                Err(e) => {
                    log::warn!("album {id}: {e:#}");
                    Engine::emit(&tx, &ctx, Event::PageFailed(id));
                }
            }
        });
    }

    pub fn open_artist(&self, artist: ArtistCard) {
        let (dz, tx, ctx) = (self.dz.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            match dz.artist_top(artist.id).await {
                Ok(tracks) => {
                    Engine::emit(&tx, &ctx, Event::ArtistTop { artist, tracks });
                }
                Err(e) => {
                    log::warn!("artist {}: {e:#}", artist.id);
                    Engine::emit(&tx, &ctx, Event::PageFailed(artist.id));
                }
            }
        });
    }

    // ---- tunnel ----------------------------------------------------------

    /// Use a tunnel that the user enabled earlier.
    pub fn restore_tunnel(&self, profile: Profile) {
        self.yt.set_tunnel(Some(profile));
    }

    /// Register a tunnel. Only call this after the user agreed to
    /// [`tunnel::WARP_TERMS`].
    pub fn enable_tunnel(&self) {
        let (http, yt, tx, ctx) = (
            self.http.clone(),
            self.yt.clone(),
            self.tx.clone(),
            self.ctx.clone(),
        );
        self.rt.spawn(async move {
            let event = match tunnel::register_warp(&http).await {
                Ok(profile) => {
                    yt.set_tunnel(Some(profile.clone()));
                    Event::TunnelReady(profile)
                }
                Err(e) => {
                    log::warn!("enable tunnel: {e:#}");
                    Event::TunnelFailed
                }
            };
            Engine::emit(&tx, &ctx, event);
        });
    }

    pub fn disable_tunnel(&self, profile: Profile) {
        self.yt.set_tunnel(None);
        let http = self.http.clone();
        self.rt.spawn(async move {
            if let Err(e) = tunnel::unregister_warp(&http, &profile).await {
                log::warn!("remove the tunnel registration: {e:#}");
            }
        });
    }

    // ---- lyrics and images -----------------------------------------------

    /// `track.duration` has to be the length of the audio that plays, see
    /// [`lyrics::load`].
    pub fn fetch_lyrics(&self, track: SavedTrack) {
        let (http, tx, ctx) = (self.http.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let result = lyrics::load(&http, &track).await;
            if let Err(e) = &result {
                log::warn!("lyrics of '{}': {e:#}", track.title);
            }
            Engine::emit(&tx, &ctx, Event::Lyrics(track.id, result));
        });
    }

    pub fn fetch_cover(&self, url: String) {
        let (http, tx, ctx) = (self.http.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let cover = async {
                let bytes = http
                    .get(&url)
                    .timeout(std::time::Duration::from_secs(25))
                    .send()
                    .await
                    .ok()?
                    .error_for_status()
                    .ok()?
                    .bytes()
                    .await
                    .ok()?;
                tokio::task::spawn_blocking(move || {
                    let image = image::load_from_memory(&bytes).ok()?;
                    let size = [image.width() as usize, image.height() as usize];
                    let image = match image {
                        image::DynamicImage::ImageRgb8(rgb) => {
                            egui::ColorImage::from_rgb(size, &rgb)
                        }
                        other => {
                            egui::ColorImage::from_rgba_unmultiplied(size, &other.into_rgba8())
                        }
                    };
                    let tint = crate::theme::tint(&image);
                    Some(Cover { image, bytes, tint })
                })
                .await
                .ok()?
            }
            .await;
            Engine::emit(&tx, &ctx, Event::Cover(url, cover));
        });
    }

    // ---- playback / download --------------------------------------------

    pub fn play(&self, track: SavedTrack, start: Duration) {
        self.handle().start_play(track, start);
    }

    /// Offline playback must never replace a full song with a preview.
    /// Only resolve the full stream and publish the file after a complete write.
    pub fn download(&self, mut track: SavedTrack, dest: PathBuf) {
        let (downloads, http) = (self.downloads.clone(), self.http.clone());
        let (yt, tx, ctx) = (self.yt.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            // Save the exact recording alongside the catalog ID so future
            // YouTube radio results can use it without another stream request.
            let stream = match yt.match_video(&track).await {
                Ok(video) => {
                    track.youtube_id = Some(video);
                    yt.resolve_stream(&track).await
                }
                Err(e) => Err(e),
            };
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    log::warn!("Unable to download full track {}: {e:#}", track.id);
                    Engine::emit(&tx, &ctx, Event::DownloadFailed(track.id, Some(e)));
                    return;
                }
            };
            let dest = if stream.mime.starts_with("audio/mp4") {
                dest.with_extension("m4a")
            } else {
                dest
            };
            let temp = dest.with_extension("partial");
            let download: anyhow::Result<()> = async {
                yt.download(stream, temp.clone()).await?;
                tokio::fs::rename(&temp, &dest).await?;
                Ok(())
            }
            .await;
            match download {
                Ok(()) => {
                    track.local_path = Some(dest.to_string_lossy().into_owned());
                    // The UI may be asleep when the next radio track starts.
                    downloads.lock().unwrap().insert(&track);
                    Engine::emit(&tx, &ctx, Event::Downloaded(track.clone(), dest.clone()));
                    // Leave the lyrics beside the audio, for when there is no
                    // connection.
                    let length = tokio::task::spawn_blocking(move || file_duration(&dest));
                    if let Ok(Some(length)) = length.await {
                        track.duration = length.as_secs_f32().round() as u32;
                    }
                    if let Err(e) = lyrics::load(&http, &track).await {
                        log::warn!("lyrics of '{}': {e:#}", track.title);
                    }
                }
                Err(e) => {
                    log::warn!("Download failed for {}: {e:#}", track.id);
                    let _ = tokio::fs::remove_file(&temp).await;
                    Engine::emit(&tx, &ctx, Event::DownloadFailed(track.id, None));
                }
            }
        });
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use std::io::Read;

    #[tokio::test]
    async fn skipping_cancels_the_fetch_and_releases_blocking_readers() {
        // Single-threaded runtime lets the first case abort before the
        // transfer is polled. The second case has already handed off audio.
        for started in [false, true] {
            let buffer = GrowingBuffer::for_playback(1024 * 1024);
            let mut playback = PendingPlayback {
                resolver: tokio::spawn(std::future::pending::<()>()).abort_handle(),
                transfer: None,
            };
            let (ready, running) = tokio::sync::oneshot::channel();
            let writer = buffer.clone();
            playback.start_transfer(&buffer, async move {
                writer.append(b"pcm");
                let _ = ready.send(());
                std::future::pending::<()>().await;
            });
            if started {
                running.await.unwrap();
            }
            let reader = buffer.clone();
            let waiter = tokio::task::spawn_blocking(move || {
                let mut data = Vec::new();
                reader.reader().read_to_end(&mut data).unwrap();
                (data, reader.wait_until_ready(128 * 1024))
            });
            playback.abort();
            let result = tokio::time::timeout(Duration::from_secs(3), waiter).await;
            // Ensure a regression cannot hang runtime shutdown on the waiter.
            if result.is_err() {
                buffer.fail("test timed out");
            }
            let (data, status) = result.unwrap().unwrap();
            assert_eq!(data, if started { b"pcm".as_slice() } else { b"" });
            assert!(status.unwrap_err().to_string().contains("cancelled"));
        }
    }

    #[test]
    fn next_uses_shared_download_without_changing_radio_identity_or_order() {
        let engine = Engine::new(egui::Context::default()).unwrap();
        let remote = engine.handle();
        let radio: SavedTrack = crate::youtube::Recommendation {
            video_id: "fHI8X4OXluQ".into(),
            title: "Blinding Lights".into(),
            artist: "The Weeknd".into(),
            album: String::new(),
            duration_secs: 204,
            cover: None,
        }
        .into();
        let mut saved = radio.clone();
        saved.id = 42;
        saved.local_path = Some(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").into());
        // A fixed queue exercises the notification's Next path with no refill
        // request. This handle predates the index update, like a sleeping UI.
        let seed: SavedTrack = DzTrack::default().into();
        engine.set_queue(vec![seed, radio.clone(), saved.clone()], 0, false);
        engine.set_downloads(std::slice::from_ref(&saved));
        assert!(remote.media_next());
        let receive = || engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(receive(), Event::PlaybackStarted));
        let Event::AudioReady(track, ..) = receive() else {
            panic!("expected the local file");
        };
        assert_eq!(track.local_path, saved.local_path);
        assert_eq!(track.id, radio.id);
        assert_eq!(track.youtube_id, radio.youtube_id);
        assert_eq!(engine.queue().next().unwrap().id, saved.id);
    }

    #[test]
    fn late_radio_advance_cannot_replace_a_new_selection() {
        let engine = Engine::new(egui::Context::default()).unwrap();
        let mut selected: SavedTrack = DzTrack {
            id: 42,
            ..Default::default()
        }
        .into();
        // Desktop sends the raw buffer to the UI. No decoder or network
        // is needed to exercise playback publication and ordering.
        selected.local_path = Some(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").into());
        let stale: SavedTrack = DzTrack {
            id: 7,
            ..Default::default()
        }
        .into();
        engine.set_queue(vec![selected.clone()], 0, false);
        engine.play(selected, Duration::ZERO);
        engine.handle().start_play(stale, Duration::ZERO);
        let receive = || engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(receive(), Event::PlaybackStarted));
        assert!(matches!(receive(), Event::AudioReady(track, ..) if track.id == 42));
        assert!(engine.poll().is_empty());
    }
}
