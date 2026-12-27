//! Background engine: owns the async runtime and the HTTP client, runs all
//! network/disk work off the UI thread, and reports results back through a
//! channel. The UI drains [`Engine::poll`] every frame.

use crate::audio::file_duration;
use crate::cover::Cover;
use crate::deezer::Deezer;
use crate::language::say;
use crate::lyrics::{self, Lyrics};
use crate::models::*;
use crate::player::PlayerRemote;
use crate::queue::{Found, QueueSnapshot, Request};
use crate::search;
use crate::source::{GrowingBuffer, YouTubeSource};
use crate::storage::{Begun, Downloads, Heard, Places};
use crate::tunnel::{self, Profile};
use crate::updater::{self, Update};
use anyhow::Context;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;

/// A result produced by a background task, consumed by the UI.
pub enum Event {
    /// A shelf of the start page, or `None` if it failed.
    Home(HomePart, Option<Shelf>),
    /// `None` without a connection.
    Search(Text, Option<SearchResults>),
    /// The page that was opened under this number.
    Page(u64, anyhow::Result<Box<Page>>),
    /// How a list goes on that ended like this, or `None` if it failed.
    More(Rest, Option<(Vec<Item>, Option<Rest>)>),
    Cover(Text, Option<Cover>),
    /// `None` when the lyrics service does not know the track.
    Lyrics(u64, anyhow::Result<Option<Lyrics>>),
    /// The player has the track already. The UI only mirrors metadata.
    Playing(Arc<SavedTrack>, Option<Duration>),
    PlaybackStarted,
    PlaybackFailed(anyhow::Error),
    /// The new version, if there is one.
    UpdateChecked(anyhow::Result<Option<Update>>),
    /// How much of the new version has arrived, in percent.
    UpdateProgress(u8),
    /// Whether the new version is in place, or else the user cancelled.
    UpdateEnded(anyhow::Result<bool>),
    /// A track is on this device now, and knows its file.
    Downloaded(Arc<SavedTrack>),
    /// `None` when the audio was available but could not be saved.
    DownloadFailed(u64, Option<anyhow::Error>),
    /// The new tunnel is in use. Keep the profile for the next start.
    TunnelReady(Arc<Profile>),
    TunnelFailed,
}

/// The shelves of the start page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HomePart {
    Releases,
    Shows,
    Chart,
}

impl HomePart {
    /// From the top.
    pub const ALL: [Self; 3] = [Self::Releases, Self::Shows, Self::Chart];

    pub fn title(self) -> &'static str {
        match self {
            Self::Releases => say().releases,
            Self::Shows => say().podcasts,
            Self::Chart => say().trending,
        }
    }
}

/// At most this much of an episode is heard twice if the app ends without
/// notice.
const KEEP_PLACE: Duration = Duration::from_secs(10);

/// The episode in the player.
struct Listening {
    track: Arc<SavedTrack>,
    /// The listener said that they have heard it, so there is no place to keep
    /// any longer.
    over: bool,
    /// Remembers the place every now and then.
    keeper: tokio::task::AbortHandle,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.keeper.abort();
    }
}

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

/// What the tasks, the player and the buttons of the notification work with.
/// All of them hold the same one, so none needs a copy of what is in it, and
/// all of it goes on while the UI sleeps.
pub struct Shared {
    rt: Handle,
    /// One turn for each. More work at a time would not end any sooner.
    processors: Semaphore,
    http: reqwest::Client,
    dz: Deezer,
    /// InnerTube-backed audio resolver.
    yt: YouTubeSource,
    tx: Sender<Event>,
    ctx: egui::Context,
    /// Filled by the UI, and advanced from everywhere.
    queue: Mutex<QueueSnapshot>,
    downloads: Mutex<Downloads>,
    /// Audio sink the engine can hand decoded sources to directly
    /// (so background Next/Prev actually start the next track even
    /// when the egui UI loop is suspended). Installed by the app
    /// after it creates the `Player`.
    player_remote: Mutex<Option<PlayerRemote>>,
    pending_play: Mutex<Option<PendingPlayback>>,
    places: Mutex<Places>,
    listening: Mutex<Option<Listening>>,
}

impl Shared {
    fn emit(&self, event: Event) {
        if let Event::PlaybackFailed(message) = &event {
            log::warn!("playback failed: {message}");
        }
        let _ = self.tx.send(event);
        self.ctx.request_repaint();
    }

    /// Where the new version is, once it is here.
    async fn fetch_update(&self, update: &Update, dir: &Path) -> anyhow::Result<PathBuf> {
        let path = updater::download_path(dir);
        let progress = |percent| self.emit(Event::UpdateProgress(percent));
        updater::download(&self.http, update, &path, progress).await?;
        Ok(path)
    }

    async fn download_cover(&self, url: &str) -> reqwest::Result<bytes::Bytes> {
        let request = self.http.get(url).timeout(Duration::from_secs(25));
        let answer = request.send().await?.error_for_status()?;
        // A small one is only a part of what the connection has read.
        let mut file = Vec::from(answer.bytes().await?);
        file.shrink_to_fit();
        Ok(file.into())
    }

    /// Do this as soon as a processor has time for it.
    async fn compute<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let _turn = self.processors.acquire().await.ok()?;
        self.rt.spawn_blocking(work).await.ok()
    }

    /// `file` is not always a picture.
    async fn unpack_cover(&self, file: bytes::Bytes) -> Option<Cover> {
        self.compute(|| Cover::decode(file)).await.flatten()
    }

    /// The player got to the end of a track by itself.
    pub fn track_ended(self: &Arc<Self>) {
        let episode = self.listening.lock().unwrap().take();
        if let Some(episode) = episode {
            let mut places = self.places.lock().unwrap();
            places.set_heard(episode.track.id, true);
        }
        self.media_next();
    }

    /// Remember where the listener is in an episode.
    pub fn keep_place(&self) {
        let listening = self.listening.lock().unwrap();
        let remote = self.player_remote.lock().unwrap();
        let episode = listening.as_ref().filter(|episode| !episode.over);
        if let (Some(episode), Some(remote)) = (episode, &*remote) {
            let position = remote.position();
            self.places.lock().unwrap().keep(&episode.track, position);
        }
    }

    fn listen_to(self: &Arc<Self>, track: &Arc<SavedTrack>, total: Option<Duration>) {
        if track.kind != Kind::Episode {
            return;
        }
        // Its place is kept over and over again. This is the only time that
        // anything changes in what is kept with it.
        let mut track = Arc::clone(track);
        let duration = total.map_or(track.duration, |total| total.as_secs() as u32);
        if track.duration != duration || track.local_path.is_some() {
            let track = Arc::make_mut(&mut track);
            track.duration = duration;
            // The library knows better where the file is.
            track.local_path = None;
        }
        let shared = Arc::clone(self);
        let keeper = self.rt.spawn(async move {
            loop {
                tokio::time::sleep(KEEP_PLACE).await;
                shared.keep_place();
            }
        });
        *self.listening.lock().unwrap() = Some(Listening {
            track,
            over: false,
            keeper: keeper.abort_handle(),
        });
    }

    pub fn media_next(self: &Arc<Self>) -> bool {
        self.step(true)
    }

    pub fn media_prev(self: &Arc<Self>) -> bool {
        self.step(false)
    }

    /// Continue with a track chosen further down the queue.
    pub fn jump(self: &Arc<Self>, index: usize) -> bool {
        let track = self.queue.lock().unwrap().jump(index);
        let found = track.is_some();
        if let Some(track) = track {
            self.start_play(track, Duration::ZERO);
        }
        found
    }

    fn step(self: &Arc<Self>, forward: bool) -> bool {
        let (track, refill) = self.queue.lock().unwrap().request_step(forward);
        if let Some(request) = refill {
            self.fetch_following(request);
        }
        if let Some(track) = track {
            self.start_play(track, Duration::ZERO);
            true
        } else {
            false
        }
    }

    fn fetch_following(self: &Arc<Self>, request: Request) {
        let shared = Arc::clone(self);
        self.rt.spawn(async move {
            let found = shared.following(&request).await;
            if let Err(e) = &found {
                log::warn!("what follows '{}': {e:#}", request.seed.title);
            }
            let mut queue = shared.queue.lock().unwrap();
            let next = queue.complete(request.generation, found.ok());
            drop(queue);
            shared.ctx.request_repaint();
            if let Some(track) = next {
                shared.start_play(track, Duration::ZERO);
            }
        });
    }

    /// What comes after a track: more of the page or the playlist, what the
    /// podcast has after this episode, or songs that go with this one.
    async fn following(&self, request: &Request) -> anyhow::Result<Found> {
        let yt = self.yt.innertube();
        if let Follow::Page { rest, common } = &request.follow {
            let (items, rest) = yt.more(rest, common).await?;
            let tracks = items.into_iter().filter_map(Item::into_track).collect();
            return Ok(Found {
                tracks,
                rest,
                ..Found::default()
            });
        }
        let seed = &request.seed;
        let video = self.yt.match_video(seed).await?;
        let described;
        let list = match &request.follow {
            Follow::List(list) => Some(&**list),
            _ if seed.kind == Kind::Episode => {
                let mut pages = &seed.pages;
                if !pages.iter().any(|page| page.kind == PageKind::Podcast) {
                    described = yt.describe(std::slice::from_ref(&video)).await?;
                    pages = described.last().map_or(pages, |track| &track.pages);
                }
                let list = pages.iter().find_map(PageLink::episodes);
                Some(list.context("an episode of no podcast")?)
            }
            _ => None,
        };
        let tracks = yt.following(&video, list).await?;
        Ok(Found {
            video: Some(video),
            tracks,
            rest: None,
        })
    }

    /// Resolve the best source for a track and make its audio available.
    /// Remote URLs are resolved only for full-length recordings. An episode
    /// goes on from where the listener was, unless `start` says otherwise.
    fn start_play(self: &Arc<Self>, track: Arc<SavedTrack>, start: Duration) {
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
        self.keep_place();
        *self.listening.lock().unwrap() = None;
        let place = self.places.lock().unwrap().open(track.id);
        let start = if start.is_zero() { place } else { start };
        // Do not keep playing the previous song behind an unavailable one.
        if let Some(remote) = self.player_remote.lock().unwrap().as_ref() {
            remote.clear_source();
            crate::media_session::refresh_playback();
        }
        self.emit(Event::PlaybackStarted);
        let refill = self.queue.lock().unwrap().request_more();
        if let Some(request) = refill {
            self.fetch_following(request);
        }
        let shared = Arc::clone(self);
        let play = self
            .rt
            .spawn(async move { shared.play(track, start).await });
        *pending = Some(PendingPlayback {
            resolver: play.abort_handle(),
            transfer: None,
        });
    }

    /// The task of [`Self::start_play`].
    async fn play(self: &Arc<Self>, track: Arc<SavedTrack>, start: Duration) {
        let saved = self.downloads.lock().unwrap().find(&track);
        let result = async {
            let buffer = match saved.file() {
                Some(file) => GrowingBuffer::open(file).context("Open failed")?,
                None => self.stream(&track).await?,
            };
            let remote = self.player_remote.lock().unwrap().clone();
            let remote = remote.context("Audio output unavailable")?;
            let source = Arc::clone(&track);
            // The audio at `start` may still have to be downloaded.
            let prepared = tokio::task::spawn_blocking(move || {
                let prepared = remote.prepare_source(&source, buffer, start);
                (remote, prepared)
            });
            let (remote, prepared) = prepared.await.context("Decoder task died")?;
            anyhow::Ok((remote, prepared.context("Playback error")?))
        };
        let result = result.await;

        // Aborting a task does not interrupt synchronous decoder setup.
        // Serialize only the final installation and event with start_play.
        let mut pending = self.pending_play.lock().unwrap();
        let Some(current) = pending
            .as_mut()
            .filter(|p| p.resolver.id() == tokio::task::id())
        else {
            return;
        };
        self.emit(match result {
            Err(e) => {
                if let Some(task) = current.transfer.take() {
                    task.abort();
                }
                crate::media_session::hide();
                Event::PlaybackFailed(e)
            }
            Ok((remote, prepared)) => {
                let total = remote.install_source(prepared);
                self.listen_to(&track, total);
                let mut snap = crate::media_session::Snapshot::new(
                    &track,
                    remote.position(),
                    !remote.is_paused(),
                );
                if let Some(duration) = total {
                    snap.duration_ms = duration.as_millis() as u64;
                }
                crate::media_session::set_state(snap);
                #[cfg(target_os = "android")]
                self.show_cover(&track);
                Event::Playing(track, total)
            }
        });
    }

    /// The notification has a picture even if a song starts while there is no
    /// window. With one, the UI asks for it anyway.
    #[cfg(target_os = "android")]
    fn show_cover(self: &Arc<Self>, track: &Arc<SavedTrack>) {
        if crate::media_session::has_window() {
            return;
        }
        let (shared, track) = (Arc::clone(self), Arc::clone(track));
        self.rt.spawn(async move {
            if let Some(url) = &track.cover
                && let Ok(file) = shared.download_cover(url).await
            {
                crate::media_session::set_cover(track.id, file);
            }
        });
    }

    /// The audio of a track that is not on this device. An error of YouTube is
    /// returned unchanged, including playability restrictions, so the UI can
    /// distinguish them from network errors.
    async fn stream(self: &Arc<Self>, track: &Arc<SavedTrack>) -> anyhow::Result<GrowingBuffer> {
        let t0 = Instant::now();
        let stream = self.yt.resolve_stream(track).await?;
        let resolve_ms = t0.elapsed().as_millis();
        log::info!(
            "streaming '{}' as {} at {} b/s (resolved in {resolve_ms} ms)",
            track.title,
            stream.codec,
            stream.bitrate
        );

        let total = stream.content_length as usize;
        let buf = GrowingBuffer::for_playback(total, stream.bitrate);
        let fetch = {
            let (shared, buf, track) = (Arc::clone(self), buf.clone(), Arc::clone(track));
            async move {
                let (started, title) = (Instant::now(), &track.title);
                match shared.yt.fetch(stream, &buf).await {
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
        self.pending_play
            .lock()
            .unwrap()
            .as_mut()
            .filter(|p| p.resolver.id() == tokio::task::id())
            .context("playback superseded")?
            .start_transfer(&buf, fetch);
        tokio::task::spawn_blocking({
            let buf = buf.clone();
            move || buf.wait_until_ready()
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
    /// There until the engine is dropped, which ends all tasks.
    rt: Option<tokio::runtime::Runtime>,
    rx: Receiver<Event>,
    shared: Arc<Shared>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        // It would wait for what the system is asked for at the moment. A name
        // server can take many seconds to answer.
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl Engine {
    pub fn new(ctx: egui::Context) -> anyhow::Result<Self> {
        Self::with(ctx, crate::http::client()?)
    }

    pub(crate) fn with(ctx: egui::Context, http: reqwest::Client) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            // It takes time to start a thread, and drivers of graphics cards can
            // keep memory for each one that there ever was. So whoever has
            // nothing to do waits for the next work.
            .thread_keep_alive(Duration::MAX)
            .enable_all()
            .build()?;
        let processors = std::thread::available_parallelism()?;
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Shared {
            rt: rt.handle().clone(),
            processors: Semaphore::new(processors.get()),
            dz: Deezer::new(http.clone()),
            yt: YouTubeSource::new(http.clone())?,
            http,
            tx,
            ctx,
            queue: Mutex::default(),
            downloads: Mutex::default(),
            player_remote: Mutex::default(),
            pending_play: Mutex::default(),
            places: Mutex::default(),
            listening: Mutex::default(),
        };
        Ok(Self {
            rt: Some(rt),
            rx,
            shared: Arc::new(shared),
        })
    }

    /// For those who have to go on without the UI, such as the Next and
    /// Previous of the Android media session.
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Where to do what takes long or has to wait.
    pub fn threads(&self) -> &Handle {
        &self.shared.rt
    }

    /// Run a task that has everything at hand.
    fn spawn<F>(&self, task: impl FnOnce(Arc<Shared>) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.shared.rt.spawn(task(Arc::clone(&self.shared)));
    }

    pub fn set_queue(&self, tracks: Tracks, pos: usize, follow: Follow) {
        let mut queue = self.shared.queue.lock().unwrap();
        queue.replace(tracks, pos, follow);
    }

    pub fn play_next(&self, track: Arc<SavedTrack>) {
        self.shared.queue.lock().unwrap().play_next(track);
    }

    /// A radio that runs short of songs this way asks for more.
    pub fn remove_from_queue(&self, index: usize) {
        let mut queue = self.shared.queue.lock().unwrap();
        queue.remove(index);
        let refill = queue.request_more();
        drop(queue);
        if let Some(request) = refill {
            self.shared.fetch_following(request);
        }
    }

    pub(crate) fn set_places(&self, places: Places) {
        *self.shared.places.lock().unwrap() = places;
    }

    /// The episodes that are not over, starting with the last one heard.
    pub fn begun(&self) -> Arc<Vec<Begun>> {
        self.shared.places.lock().unwrap().begun()
    }

    /// The episodes that the listener has heard.
    pub fn heard(&self) -> Heard {
        self.shared.places.lock().unwrap().heard()
    }

    /// The listener is through with an episode, or takes that back.
    pub fn set_heard(&self, id: u64, heard: bool) {
        let mut listening = self.shared.listening.lock().unwrap();
        if let Some(episode) = listening.as_mut().filter(|e| e.track.id == id) {
            episode.over = heard;
        }
        self.shared.places.lock().unwrap().set_heard(id, heard);
        self.shared.ctx.request_repaint();
    }

    /// Do not remind the listener of an episode until they play it again.
    pub fn hide_begun(&self, id: u64) {
        self.shared.places.lock().unwrap().set_hidden(id, true);
        self.shared.ctx.request_repaint();
    }

    pub fn set_downloads(&self, tracks: Tracks) {
        *self.shared.downloads.lock().unwrap() = Downloads(tracks);
    }

    pub fn queue(&self) -> QueueSnapshot {
        self.shared.queue.lock().unwrap().clone()
    }

    /// Install an audio sink the engine can push decoded sources to
    /// without hopping through the UI thread. Called from
    /// `EsoundApp::new` once the player is up.
    pub fn set_player_remote(&self, remote: PlayerRemote) {
        *self.shared.player_remote.lock().unwrap() = Some(remote);
    }

    /// What has happened since the last time, one after the other.
    pub fn poll(&self) -> Option<Event> {
        self.rx.try_recv().ok()
    }

    // ---- updates ---------------------------------------------------------

    pub fn check_update(&self) {
        self.spawn(|shared| async move {
            let result = updater::check(&shared.http).await;
            if let Err(e) = &result {
                log::warn!("check for updates: {e:#}");
            }
            shared.emit(Event::UpdateChecked(result));
        });
    }

    /// Get the new version before anybody asks for it. Then the button only has
    /// to install it.
    pub fn fetch_update(&self, update: Arc<Update>, dir: Arc<Path>) {
        self.spawn(|shared| async move {
            if let Err(e) = shared.fetch_update(&update, &dir).await {
                log::warn!("fetch the new version: {e:#}");
            }
        });
    }

    pub fn install_update(&self, update: Arc<Update>, dir: Arc<Path>) {
        self.spawn(|shared| async move {
            let result = match shared.fetch_update(&update, &dir).await {
                Ok(path) => updater::install(&path).await,
                Err(e) => Err(e),
            };
            if let Err(e) = &result {
                log::warn!("update: {e:#}");
            }
            shared.emit(Event::UpdateEnded(result));
        });
    }

    // ---- catalog actions -------------------------------------------------

    /// Load a shelf of the start page.
    pub fn load_home(&self, part: HomePart) {
        self.spawn(move |shared| async move {
            let title = part.title();
            let shelf = async {
                let shelf = match part {
                    HomePart::Releases => {
                        let releases = shared.dz.new_releases().await?;
                        Shelf::of_cards(title, Layout::Sideways, releases)
                    }
                    HomePart::Shows => shared.yt.innertube().shows().await?,
                    HomePart::Chart => {
                        Shelf::of_tracks(title, shared.dz.chart_tracks().await?, Follow::Radio)
                    }
                };
                anyhow::ensure!(!shelf.items.is_empty(), "there are none");
                Ok(shelf)
            };
            let shelf = shelf.await;
            if let Err(e) = &shelf {
                log::warn!("{title}: {e:#}");
            }
            shared.emit(Event::Home(part, shelf.ok()));
        });
    }

    pub fn search(&self, query: Text) {
        self.spawn(|shared| async move {
            let results = search::search(&shared.dz, shared.yt.innertube(), &query).await;
            if let Err(e) = &results {
                log::warn!("search: {e:#}");
            }
            shared.emit(Event::Search(query, results.ok()));
        });
    }

    /// Load a page and report it under this number.
    pub fn open(&self, number: u64, link: Link) {
        self.spawn(move |shared| async move {
            let yt = shared.yt.innertube();
            let page = async {
                match &link {
                    Link::Album(id) => shared.dz.album(*id).await,
                    Link::Page(link) => yt.page(link).await,
                    Link::Maker(track) => {
                        let video = shared.yt.match_video(track).await?;
                        let found = yt.describe(&[video]).await?;
                        let mut pages = found.iter().flat_map(|track| &*track.pages);
                        let by = pages.find(|page| page.kind.is_maker());
                        yt.page(by.context("nobody has a page")?).await
                    }
                }
            };
            let page = page.await;
            if let Err(e) = &page {
                log::warn!("open {link:?}: {e:#}");
            }
            shared.emit(Event::Page(number, page.map(Box::new)));
        });
    }

    /// See [`crate::youtube::Innertube::more`].
    pub fn load_more(&self, rest: Rest, common: Arc<SavedTrack>) {
        self.spawn(|shared| async move {
            let more = shared.yt.innertube().more(&rest, &common).await;
            if let Err(e) = &more {
                log::warn!("the rest of a list: {e:#}");
            }
            shared.emit(Event::More(rest, more.ok()));
        });
    }

    // ---- tunnel ----------------------------------------------------------

    /// Use a tunnel that the user enabled earlier.
    pub fn restore_tunnel(&self, profile: Arc<Profile>) {
        self.shared.yt.set_tunnel(Some(profile));
    }

    /// Register a tunnel. Only call this after the user agreed to
    /// [`tunnel::WARP_TERMS`].
    pub fn enable_tunnel(&self) {
        self.spawn(|shared| async move {
            shared.emit(match tunnel::register_warp(&shared.http).await {
                Ok(profile) => {
                    let profile = Arc::new(profile);
                    shared.yt.set_tunnel(Some(Arc::clone(&profile)));
                    Event::TunnelReady(profile)
                }
                Err(e) => {
                    log::warn!("enable tunnel: {e:#}");
                    Event::TunnelFailed
                }
            });
        });
    }

    pub fn disable_tunnel(&self, profile: Arc<Profile>) {
        self.shared.yt.set_tunnel(None);
        self.spawn(|shared| async move {
            if let Err(e) = tunnel::unregister_warp(&shared.http, &profile).await {
                log::warn!("remove the tunnel registration: {e:#}");
            }
        });
    }

    // ---- lyrics and images -----------------------------------------------

    /// `length` is the one of the audio that plays, see [`lyrics::load`].
    pub fn fetch_lyrics(&self, track: Arc<SavedTrack>, length: u32) {
        self.spawn(move |shared| async move {
            // They may be beside its file.
            let saved = shared.downloads.lock().unwrap().find(&track);
            let yt = shared.yt.innertube();
            let result = lyrics::load(&shared.http, yt, &track, saved.file(), length).await;
            if let Err(e) = &result {
                log::warn!("lyrics of '{}': {e:#}", track.title);
            }
            shared.emit(Event::Lyrics(track.id, result));
        });
    }

    pub fn fetch_cover(&self, url: Text) {
        self.spawn(|shared| async move {
            let cover = match shared.download_cover(&url).await {
                Ok(file) => shared.unpack_cover(file).await,
                Err(_) => None,
            };
            shared.emit(Event::Cover(url, cover));
        });
    }

    /// The pixels of a cover that arrived before.
    pub fn unpack_cover(&self, url: Text, file: bytes::Bytes) {
        self.spawn(|shared| async move {
            let cover = shared.unpack_cover(file).await;
            shared.emit(Event::Cover(url, cover));
        });
    }

    /// Those of all these, for which the UI waits.
    pub fn unpack_covers(&self, files: Vec<bytes::Bytes>) -> Vec<Option<Cover>> {
        let covers = files.into_iter();
        let covers = covers.map(|file| self.shared.unpack_cover(file));
        self.shared.rt.block_on(futures::future::join_all(covers))
    }

    // ---- playback / download --------------------------------------------

    pub fn play(&self, track: Arc<SavedTrack>, start: Duration) {
        self.shared.start_play(track, start);
    }

    /// Offline playback must never replace a full song with a preview.
    /// Only resolve the full stream and publish the file after a complete write.
    pub fn download(&self, mut track: Arc<SavedTrack>, mut dest: PathBuf) {
        self.spawn(|shared| async move {
            let yt = &shared.yt;
            // Save the exact recording alongside the catalog ID so future
            // YouTube radio results can use it without another stream request.
            let stream = match yt.match_video(&track).await {
                Ok(video) => {
                    if track.youtube_id.is_none() {
                        Arc::make_mut(&mut track).youtube_id = Some(video);
                    }
                    yt.resolve_stream(&track).await
                }
                Err(e) => Err(e),
            };
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    log::warn!("Unable to download full track {}: {e:#}", track.id);
                    shared.emit(Event::DownloadFailed(track.id, Some(e)));
                    return;
                }
            };
            dest.set_extension(stream.extension());
            let temp = dest.with_extension("partial");
            let download: anyhow::Result<()> = async {
                yt.download(stream, &temp).await?;
                tokio::fs::rename(&temp, &dest).await?;
                Ok(())
            }
            .await;
            match download {
                Ok(()) => {
                    let path = dest.to_string_lossy().into();
                    Arc::make_mut(&mut track).local_path = Some(path);
                    // The UI may be asleep when the next radio track starts.
                    let known = Arc::clone(&track);
                    shared.downloads.lock().unwrap().insert(known);
                    shared.emit(Event::Downloaded(Arc::clone(&track)));
                    // Leave the lyrics beside the audio, for when there is no
                    // connection.
                    let length = tokio::task::spawn_blocking(move || file_duration(&dest));
                    let length = length.await.ok().flatten();
                    let length =
                        length.map_or(track.duration, |length| length.as_secs_f32().round() as u32);
                    let (yt, file) = (yt.innertube(), track.file());
                    let lyrics = lyrics::load(&shared.http, yt, &track, file, length);
                    if let Err(e) = lyrics.await {
                        log::warn!("lyrics of '{}': {e:#}", track.title);
                    }
                }
                Err(e) => {
                    log::warn!("Download failed for {}: {e:#}", track.id);
                    let _ = tokio::fs::remove_file(&temp).await;
                    shared.emit(Event::DownloadFailed(track.id, None));
                }
            }
        });
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn skipping_cancels_the_fetch_and_releases_blocking_readers() {
        // Single-threaded runtime lets the first case abort before the
        // transfer is polled. The second case has already handed off audio.
        for started in [false, true] {
            let buffer = GrowingBuffer::for_playback(1024 * 1024, 128_000);
            let mut playback = PendingPlayback {
                resolver: tokio::spawn(std::future::pending::<()>()).abort_handle(),
                transfer: None,
            };
            let (ready, running) = tokio::sync::oneshot::channel();
            let writer = buffer.clone();
            playback.start_transfer(&buffer, async move {
                writer.append("pcm");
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
                (data, reader.wait_until_ready())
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
    fn the_end_of_the_app_does_not_wait_for_a_name_server() {
        let nowhere = crate::http::nowhere().unwrap();
        let engine = Engine::with(egui::Context::default(), nowhere).unwrap();
        let (asked, question) = std::sync::mpsc::channel();
        let (answer, silence) = std::sync::mpsc::channel::<()>();
        engine.spawn(|_| async {
            // This is how reqwest looks up a name.
            let lookup = move || {
                asked.send(()).unwrap();
                let _ = silence.recv_timeout(Duration::from_secs(5));
            };
            let _ = tokio::task::spawn_blocking(lookup).await;
        });
        question.recv().unwrap();
        let quit = Instant::now();
        drop(engine);
        assert!(quit.elapsed() < Duration::from_secs(1));
        drop(answer);
    }

    #[test]
    fn a_page_full_of_covers_takes_no_more_threads_than_there_are_processors() {
        let nowhere = crate::http::nowhere().unwrap();
        let engine = Engine::with(egui::Context::default(), nowhere).unwrap();
        let processors = std::thread::available_parallelism().unwrap().get();
        let busy = Arc::new(AtomicUsize::new(0));
        let covers = (0..10 * processors).map(|_| {
            let busy = Arc::clone(&busy);
            engine.shared.compute(move || {
                let others = busy.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(10));
                busy.fetch_sub(1, Ordering::SeqCst);
                others + 1
            })
        });
        let busy = engine.threads().block_on(futures::future::join_all(covers));
        let most = busy.into_iter().flatten().max().unwrap();
        assert!(most <= processors, "{most}");
    }

    /// An engine whose player nobody hears, and some seconds of downloaded
    /// audio.
    fn offline(name: &str) -> (Engine, Option<Text>) {
        let nowhere = crate::http::nowhere().unwrap();
        let engine = Engine::with(egui::Context::default(), nowhere).unwrap();
        engine.set_player_remote(PlayerRemote::silent());
        let path = std::env::temp_dir().join(format!("sonzeira-{name}.webm"));
        std::fs::write(&path, crate::audio::test_webm(4)).unwrap();
        (engine, Some(path.to_string_lossy().into()))
    }

    #[test]
    fn next_uses_shared_download_without_changing_radio_identity_or_order() {
        let (engine, file) = offline("next");
        let notification = Arc::clone(engine.shared());
        let radio = Arc::new(SavedTrack {
            id: video_key("fHI8X4OXluQ"),
            youtube_id: Some("fHI8X4OXluQ".into()),
            title: "Blinding Lights".into(),
            artist: "The Weeknd".into(),
            duration: 204,
            ..Default::default()
        });
        let saved = Arc::new(SavedTrack {
            id: 42,
            local_path: file,
            ..SavedTrack::clone(&radio)
        });
        // A fixed queue exercises the notification's Next path with no refill
        // request. It was there before the downloads, like a sleeping UI.
        let queue = vec![Arc::default(), Arc::clone(&radio), Arc::clone(&saved)];
        engine.set_queue(queue.into(), 0, Follow::Nothing);
        engine.set_downloads(vec![Arc::clone(&saved)].into());
        assert!(notification.media_next());
        let receive = || engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(receive(), Event::PlaybackStarted));
        // There is no network, so this is the audio of the file.
        let Event::Playing(track, _) = receive() else {
            panic!("expected the local file");
        };
        assert!(Arc::ptr_eq(&track, &radio), "not even a copy of it");
        assert_eq!(engine.queue().next().unwrap().id, saved.id);
    }

    #[test]
    fn an_episode_goes_on_from_its_place_until_it_is_over() {
        let (engine, file) = offline("episode");
        let track = |id, kind| SavedTrack {
            id,
            kind,
            local_path: file.clone(),
            ..Default::default()
        };
        let both = [track(1, Kind::Episode), track(2, Kind::Music)].map(Arc::new);
        let shared = engine.shared();
        let remote = shared.player_remote.lock().unwrap().clone().unwrap();
        let play = |tracks: &[Arc<SavedTrack>], start| {
            engine.set_queue(tracks.to_vec().into(), 0, Follow::Nothing);
            engine.play(Arc::clone(&tracks[0]), Duration::from_secs(start));
        };
        // Where the player is once it has the audio.
        let starts = || {
            loop {
                match engine.rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                    Event::Playing(..) => return remote.position().as_secs(),
                    Event::PlaybackFailed(e) => panic!("{e:#}"),
                    _ => {}
                }
            }
        };
        let place = || {
            engine
                .begun()
                .iter()
                .map(|b| b.position)
                .collect::<Vec<_>>()
        };
        play(&both, 0);
        assert_eq!(starts(), 0);
        remote.seek(Duration::from_secs(2));
        // A song does not count, and the episode is not over.
        assert!(shared.media_next());
        assert_eq!((starts(), place()), (0, vec![2]));
        let kept = Arc::clone(&engine.begun()[0].track);
        assert_eq!(kept.duration, 4, "as long as its audio");
        assert_eq!(kept.local_path, None, "the library knows it better");
        remote.seek(Duration::from_secs(3));
        play(&both, 0);
        assert_eq!((starts(), place()), (2, vec![2]));
        // The listener can also choose, and closing the app is no loss.
        play(&both, 3);
        assert_eq!(starts(), 3);
        shared.keep_place();
        assert_eq!(place(), [3]);
        let heard = || [1, 2].map(|id| engine.heard().contains(id));
        assert_eq!(heard(), [false, false]);
        shared.track_ended();
        assert_eq!((starts(), place()), (0, vec![]));
        assert_eq!(engine.queue().current().unwrap().id, 2);
        shared.track_ended();
        assert_eq!(heard(), [true, false], "a song does not count");
        play(&both[..1], 0);
        assert_eq!(starts(), 0);
    }

    #[test]
    fn what_the_listener_says_of_an_episode_holds_while_it_plays() {
        let (engine, file) = offline("marks");
        let episode = Arc::new(SavedTrack {
            id: 1,
            kind: Kind::Episode,
            local_path: file,
            ..Default::default()
        });
        let shared = engine.shared();
        let remote = shared.player_remote.lock().unwrap().clone().unwrap();
        let play = || {
            engine.set_queue(vec![Arc::clone(&episode)].into(), 0, Follow::Nothing);
            engine.play(Arc::clone(&episode), Duration::ZERO);
            while !matches!(
                engine.rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                Event::Playing(..)
            ) {}
        };
        // The place that is kept after so many seconds, and if it is shown.
        let keep_at = |seconds| {
            remote.seek(Duration::from_secs(seconds));
            shared.keep_place();
            let begun = engine.begun();
            begun.first().map(|begun| (begun.position, !begun.hidden))
        };
        play();
        assert_eq!(keep_at(1), Some((1, true)));
        engine.hide_begun(1);
        assert_eq!(keep_at(2), Some((2, false)));
        play();
        assert_eq!(remote.position().as_secs(), 2, "hidden, not lost");
        assert_eq!(keep_at(3), Some((3, true)));

        engine.set_heard(1, true);
        assert_eq!(keep_at(2), None);
        engine.set_heard(1, false);
        assert!(!engine.heard().contains(1));
        assert_eq!(keep_at(2), Some((2, true)));
        // Once more from the start, as nothing else is known of it.
        engine.set_heard(1, true);
        play();
        assert_eq!(remote.position().as_secs(), 0);
        assert_eq!(keep_at(1), Some((1, true)));
        assert!(engine.heard().contains(1));
    }

    #[test]
    fn late_radio_advance_cannot_replace_a_new_selection() {
        let (engine, file) = offline("late");
        let selected = Arc::new(SavedTrack {
            id: 42,
            local_path: file,
            ..Default::default()
        });
        let stale = Arc::new(SavedTrack {
            id: 7,
            ..Default::default()
        });
        engine.set_queue(vec![Arc::clone(&selected)].into(), 0, Follow::Nothing);
        engine.play(selected, Duration::ZERO);
        engine.shared().start_play(stale, Duration::ZERO);
        let receive = || engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(receive(), Event::PlaybackStarted));
        assert!(matches!(receive(), Event::Playing(track, _) if track.id == 42));
        assert!(engine.poll().is_none());
    }
}
