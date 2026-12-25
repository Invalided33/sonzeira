//! Background engine: owns the async runtime and the HTTP client, runs all
//! network/disk work off the UI thread, and reports results back through a
//! channel. The UI drains [`Engine::poll`] every frame.

use crate::audio::file_duration;
use crate::cover::Cover;
use crate::deezer::Deezer;
use crate::lyrics::{self, Lyrics};
use crate::models::*;
use crate::player::PlayerRemote;
use crate::queue::{Found, QueueSnapshot, Request};
use crate::search;
use crate::source::{self, GrowingBuffer, Playable, YouTubeSource};
use crate::storage::{Begun, DownloadIndex, Places};
use crate::tunnel::{self, Profile};
use crate::updater::{self, Update};
use crate::youtube::Innertube;
use anyhow::Context;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

/// A result produced by a background task, consumed by the UI.
pub enum Event {
    /// A shelf of the start page, or `None` if it failed.
    Home(HomePart, Option<Shelf>),
    /// `None` without a connection.
    Search(String, Option<SearchResults>),
    /// The page that was opened under this number, or `None` if it failed.
    Page(u64, Option<Box<Page>>),
    /// How a list goes on that ended like this, or `None` if it failed.
    More(Rest, Option<(Vec<Item>, Option<Rest>)>),
    Cover(String, Option<Cover>),
    /// `None` when the lyrics service does not know the track.
    Lyrics(u64, anyhow::Result<Option<Lyrics>>),
    /// The player has the track already. The UI only mirrors metadata.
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
            Self::Releases => "Lançamentos",
            Self::Shows => "Podcasts",
            Self::Chart => "Em alta",
        }
    }
}

/// At most this much of an episode is heard twice if the app ends without
/// notice.
const KEEP_PLACE: Duration = Duration::from_secs(10);

/// The episode in the player.
struct Listening {
    track: SavedTrack,
    /// Remembers the place every now and then.
    keeper: tokio::task::AbortHandle,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.keeper.abort();
    }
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
    player_remote: Arc<std::sync::Mutex<Option<PlayerRemote>>>,
    pending_play: PlaybackSlot,
    places: Arc<std::sync::Mutex<Places>>,
    listening: Arc<std::sync::Mutex<Option<Listening>>>,
}

impl EngineHandle {
    /// The player got to the end of a track by itself.
    pub fn track_ended(&self) {
        let episode = self.listening.lock().unwrap().take();
        if let Some(episode) = episode {
            self.places.lock().unwrap().forget(episode.track.id);
        }
        self.media_next();
    }

    /// Remember where the listener is in an episode.
    pub fn keep_place(&self) {
        let listening = self.listening.lock().unwrap();
        let remote = self.player_remote.lock().unwrap();
        if let (Some(episode), Some(remote)) = (&*listening, &*remote) {
            let position = remote.position();
            self.places.lock().unwrap().keep(&episode.track, position);
        }
    }

    fn listen_to(&self, track: &SavedTrack, total: Option<Duration>) {
        if track.kind != Kind::Episode {
            return;
        }
        let mut track = track.clone();
        if let Some(total) = total {
            track.duration = total.as_secs() as u32;
        }
        let handle = self.clone();
        let keeper = self.rt.spawn(async move {
            loop {
                tokio::time::sleep(KEEP_PLACE).await;
                handle.keep_place();
            }
        });
        *self.listening.lock().unwrap() = Some(Listening {
            track,
            keeper: keeper.abort_handle(),
        });
    }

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

    fn fetch_following(&self, request: Request) {
        let handle = self.clone();
        self.rt.spawn(async move {
            let found = handle.following(&request).await;
            if let Err(e) = &found {
                log::warn!("what follows '{}': {e:#}", request.seed.title);
            }
            let mut queue = handle.queue.lock().unwrap();
            let next = queue.complete(request.generation, found.ok());
            drop(queue);
            handle.ctx.request_repaint();
            if let Some(track) = next {
                handle.start_play(track, Duration::ZERO);
            }
        });
    }

    /// What comes after a track: more of the page or the playlist, what the
    /// podcast has after this episode, or songs that go with this one.
    async fn following(&self, request: &Request) -> anyhow::Result<Found> {
        let yt = Innertube::new(self.http.clone());
        if let Follow::Page { rest, common } = &request.follow {
            let (items, rest) = yt.more(rest, common).await?;
            let tracks = items.into_iter().filter_map(Item::into_track).collect();
            return Ok(Found {
                tracks,
                rest,
                ..Found::default()
            });
        }
        let video = self.yt.match_video(&request.seed).await?;
        let list = match &request.follow {
            Follow::List(list) => Some(list.clone()),
            _ if request.seed.kind == Kind::Episode => {
                let mut pages = request.seed.pages.clone();
                if !pages.iter().any(|page| page.kind == PageKind::Podcast) {
                    pages = yt
                        .describe(std::slice::from_ref(&video))
                        .await?
                        .pop()
                        .map_or(pages, |t| t.pages);
                }
                let list = pages.iter().find_map(PageLink::episodes);
                Some(list.context("an episode of no podcast")?.to_owned())
            }
            _ => None,
        };
        let tracks = yt.following(&video, list.as_deref()).await?;
        Ok(Found {
            video: Some(video),
            tracks,
            rest: None,
        })
    }

    /// Resolve the best source for a track and make its audio available.
    /// Remote URLs are resolved only for full-length recordings. An episode
    /// goes on from where the listener was, unless `start` says otherwise.
    fn start_play(&self, track: SavedTrack, start: Duration) {
        let (yt, tx, ctx) = (self.yt.clone(), self.tx.clone(), self.ctx.clone());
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
        self.keep_place();
        *self.listening.lock().unwrap() = None;
        let start = if start.is_zero() {
            self.places.lock().unwrap().of(track.id)
        } else {
            start
        };
        // Do not keep playing the previous song behind an unavailable one.
        if let Some(remote) = remote_slot.lock().unwrap().as_ref() {
            remote.clear_source();
            crate::media_session::refresh_playback();
        }
        Engine::emit(&tx, &ctx, Event::PlaybackStarted);
        let refill = self.queue.lock().unwrap().request_more();
        if let Some(request) = refill {
            self.fetch_following(request);
        }
        let handle = self.clone();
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
            let result = async {
                let buffer = Self::load_buffer(yt, &track, &active).await?;
                let remote = remote_slot.lock().unwrap().clone();
                let remote = remote.context("Audio output unavailable")?;
                let source = track.clone();
                // The audio at `start` may still have to be downloaded.
                let prepared = tokio::task::spawn_blocking(move || {
                    PlayerRemote::prepare_source(&source, buffer, start)
                });
                let prepared = prepared.await.context("Decoder task died")?;
                anyhow::Ok((remote, prepared.context("Playback error")?))
            };
            let result = result.await;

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
                    crate::media_session::hide();
                    Event::PlaybackFailed(e)
                }
                Ok((remote, prepared)) => {
                    let total = remote.install_source(prepared);
                    handle.listen_to(&track, total);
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
            Playable::File(path) => return GrowingBuffer::open(&path).context("Open failed"),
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
        let buf = GrowingBuffer::for_playback(total, stream.bitrate);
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
    player_remote: Arc<std::sync::Mutex<Option<PlayerRemote>>>,
    pending_play: PlaybackSlot,
    places: Arc<std::sync::Mutex<Places>>,
    listening: Arc<std::sync::Mutex<Option<Listening>>>,
}

impl Engine {
    pub fn new(ctx: egui::Context) -> anyhow::Result<Self> {
        Self::with(ctx, crate::http::client()?)
    }

    pub(crate) fn with(ctx: egui::Context, http: reqwest::Client) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()?;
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
            player_remote: Arc::default(),
            pending_play: Arc::default(),
            places: Arc::default(),
            listening: Arc::default(),
        })
    }

    pub fn set_queue(&self, tracks: Vec<SavedTrack>, pos: usize, follow: Follow) {
        self.queue.lock().unwrap().replace(tracks, pos, follow);
    }

    pub fn play_next(&self, track: SavedTrack) {
        self.queue.lock().unwrap().play_next(track);
    }

    /// A radio that runs short of songs this way asks for more.
    pub fn remove_from_queue(&self, index: usize) {
        let mut queue = self.queue.lock().unwrap();
        queue.remove(index);
        let refill = queue.request_more();
        drop(queue);
        if let Some(request) = refill {
            self.handle().fetch_following(request);
        }
    }

    pub(crate) fn set_places(&self, places: Places) {
        *self.places.lock().unwrap() = places;
    }

    /// The episodes to go on with.
    pub fn begun(&self) -> Arc<Vec<Begun>> {
        self.places.lock().unwrap().all()
    }

    /// The listener is through with an episode.
    pub fn forget_place(&self, id: u64) {
        self.places.lock().unwrap().forget(id);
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
    /// `EsoundApp::new` once the player is up.
    pub fn set_player_remote(&self, remote: PlayerRemote) {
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
            player_remote: self.player_remote.clone(),
            pending_play: self.pending_play.clone(),
            places: self.places.clone(),
            listening: self.listening.clone(),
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

    /// Load a shelf of the start page.
    pub fn load_home(&self, part: HomePart) {
        let (dz, tx, ctx) = (self.dz.clone(), self.tx.clone(), self.ctx.clone());
        let yt = Innertube::new(self.http.clone());
        self.rt.spawn(async move {
            let title = part.title();
            let shelf = async {
                let shelf = match part {
                    HomePart::Releases => {
                        Shelf::of_cards(title, Layout::Sideways, dz.new_releases().await?)
                    }
                    HomePart::Shows => yt.shows().await?,
                    HomePart::Chart => {
                        Shelf::of_tracks(title, dz.chart_tracks().await?, Follow::Radio)
                    }
                };
                anyhow::ensure!(!shelf.items.is_empty(), "there are none");
                Ok(shelf)
            };
            let shelf = shelf.await;
            if let Err(e) = &shelf {
                log::warn!("{title}: {e:#}");
            }
            Engine::emit(&tx, &ctx, Event::Home(part, shelf.ok()));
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

    /// Load a page and report it under this number.
    pub fn open(&self, number: u64, link: Link) {
        let (dz, tx, ctx) = (self.dz.clone(), self.tx.clone(), self.ctx.clone());
        let (source, yt) = (self.yt.clone(), Innertube::new(self.http.clone()));
        self.rt.spawn(async move {
            let page = async {
                match &link {
                    Link::Album(id) => dz.album(*id).await,
                    Link::Page(link) => yt.page(link).await,
                    Link::Maker(track) => {
                        let video = source.match_video(track).await?;
                        let found = yt.describe(&[video]).await?;
                        let mut pages = found.iter().flat_map(|track| &track.pages);
                        let by = pages.find(|page| page.kind.is_maker());
                        yt.page(by.context("nobody has a page")?).await
                    }
                }
            };
            let page = page.await;
            if let Err(e) = &page {
                log::warn!("open {link:?}: {e:#}");
            }
            Engine::emit(&tx, &ctx, Event::Page(number, page.ok().map(Box::new)));
        });
    }

    /// See [`Innertube::more`].
    pub fn load_more(&self, rest: Rest, common: SavedTrack) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let yt = Innertube::new(self.http.clone());
        self.rt.spawn(async move {
            let more = yt.more(&rest, &common).await;
            if let Err(e) = &more {
                log::warn!("the rest of a list: {e:#}");
            }
            Engine::emit(&tx, &ctx, Event::More(rest, more.ok()));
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
                tokio::task::spawn_blocking(move || Cover::decode(bytes))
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
                yt.download(stream, &temp).await?;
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
            let buffer = GrowingBuffer::for_playback(1024 * 1024, 128_000);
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

    /// An engine whose player nobody hears, and some seconds of downloaded
    /// audio.
    fn offline(name: &str) -> (Engine, Option<String>) {
        let nowhere = crate::http::nowhere().unwrap();
        let engine = Engine::with(egui::Context::default(), nowhere).unwrap();
        engine.set_player_remote(PlayerRemote::silent());
        let path = std::env::temp_dir().join(format!("sonzeira-{name}.webm"));
        std::fs::write(&path, crate::audio::test_webm(4)).unwrap();
        (engine, Some(path.to_string_lossy().into_owned()))
    }

    #[test]
    fn next_uses_shared_download_without_changing_radio_identity_or_order() {
        let (engine, file) = offline("next");
        let remote = engine.handle();
        let radio = SavedTrack {
            id: video_key("fHI8X4OXluQ"),
            youtube_id: Some("fHI8X4OXluQ".into()),
            title: "Blinding Lights".into(),
            artist: "The Weeknd".into(),
            duration: 204,
            ..Default::default()
        };
        let mut saved = radio.clone();
        saved.id = 42;
        saved.local_path = file;
        // A fixed queue exercises the notification's Next path with no refill
        // request. This handle predates the index update, like a sleeping UI.
        let queue = vec![SavedTrack::default(), radio.clone(), saved.clone()];
        engine.set_queue(queue, 0, Follow::Nothing);
        engine.set_downloads(std::slice::from_ref(&saved));
        assert!(remote.media_next());
        let receive = || engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(receive(), Event::PlaybackStarted));
        let Event::Playing(track, _) = receive() else {
            panic!("expected the local file");
        };
        assert_eq!(track.local_path, saved.local_path);
        assert_eq!(track.id, radio.id);
        assert_eq!(track.youtube_id, radio.youtube_id);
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
        let (episode, song) = (track(1, Kind::Episode), track(2, Kind::Music));
        let remote = engine.player_remote.lock().unwrap().clone().unwrap();
        let handle = engine.handle();
        let play = |tracks: &[SavedTrack], start| {
            engine.set_queue(tracks.to_vec(), 0, Follow::Nothing);
            engine.play(tracks[0].clone(), Duration::from_secs(start));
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
        play(&[episode.clone(), song.clone()], 0);
        assert_eq!(starts(), 0);
        remote.seek(Duration::from_secs(2));
        // A song does not count, and the episode is not over.
        assert!(handle.media_next());
        assert_eq!((starts(), place()), (0, vec![2]));
        assert_eq!(engine.begun()[0].track.duration, 4, "as long as its audio");
        remote.seek(Duration::from_secs(3));
        play(&[episode.clone(), song.clone()], 0);
        assert_eq!((starts(), place()), (2, vec![2]));
        // The listener can also choose, and closing the app is no loss.
        play(&[episode.clone(), song], 3);
        assert_eq!(starts(), 3);
        handle.keep_place();
        assert_eq!(place(), [3]);
        handle.track_ended();
        assert_eq!((starts(), place()), (0, vec![]));
        assert_eq!(engine.queue().current().unwrap().id, 2);
        play(&[episode], 0);
        assert_eq!(starts(), 0);
    }

    #[test]
    fn late_radio_advance_cannot_replace_a_new_selection() {
        let (engine, file) = offline("late");
        let selected = SavedTrack {
            id: 42,
            local_path: file,
            ..Default::default()
        };
        let stale = SavedTrack {
            id: 7,
            ..Default::default()
        };
        engine.set_queue(vec![selected.clone()], 0, Follow::Nothing);
        engine.play(selected, Duration::ZERO);
        engine.handle().start_play(stale, Duration::ZERO);
        let receive = || engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(receive(), Event::PlaybackStarted));
        assert!(matches!(receive(), Event::Playing(track, _) if track.id == 42));
        assert!(engine.poll().is_empty());
    }
}
