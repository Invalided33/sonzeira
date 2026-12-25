//! eframe application: responsive mobile / desktop UI.
//!
//! Two layouts share the same state and screens:
//!
//! - **Mobile** (viewport width < 640 pts, phones): bottom navigation bar
//!   with 3 tabs and a mini player directly above it.
//! - **Desktop** (viewport width ≥ 640 pts, tablets and above): left
//!   sidebar nav + a full-width player bar across the bottom.
//!
//! In both of them, a tap on the current song opens the full player, see
//! [`now_playing`]. Whatever lists music is made of [`shelves`], and [`pages`]
//! adds what is above them on the page of an artist, an album or a podcast.
//!
//! Icons are Phosphor glyphs rendered as inline codepoints — see
//! [`crate::icons`] and [`crate::theme::apply`]. There are **no emoji
//! characters** anywhere in the UI code; everything that looks like a
//! control (play, pause, heart, download, etc.) resolves through the icon
//! font.

mod filter;
mod now_playing;
mod pages;
mod shelves;
#[cfg(test)]
mod tests;

use crate::cover::{Cover, Fit};
use crate::engine::{Engine, Event, HomePart};
use crate::icons;
use crate::models::*;
use crate::player::Player;
use crate::storage::{Begun, Library, Store};
use crate::theme;
use crate::updater::Update;
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{Color32, CornerRadius, FontId, Frame, Rect, RichText, Sense, Stroke, Vec2};
use filter::Filter;
use now_playing::{LyricsState, NowPlaying};
use pages::Opened;
use shelves::{Awaited, Place};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Display;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Windows from this width on use the desktop layout.
const WIDE: f32 = 640.0;

const NAV_HEIGHT: f32 = 64.0;
const MINI_HEIGHT: f32 = 68.0;
/// The player at the bottom of the desktop layout.
const BAR_HEIGHT: f32 = 96.0;

/// Between a page and the edges of its panel.
const fn page_margin(compact: bool) -> i8 {
    if compact { 16 } else { 24 }
}

/// Darkens the page behind a dialog.
const BACKDROP: Color32 = Color32::from_black_alpha(150);

// --- state --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Hash)]
enum Screen {
    Home,
    Search,
    Library,
    Playlist(u64),
    /// One of [`EsoundApp::pages`].
    Page(u64),
}

const TABS: [(Screen, &str, &str); 3] = [
    (Screen::Home, icons::HOUSE, "Início"),
    (Screen::Search, icons::MAGNIFYING_GLASS, "Buscar"),
    (Screen::Library, icons::MUSIC_NOTES, "Biblioteca"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LibraryTab {
    Favorites,
    Playlists,
    Downloads,
    Followed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SearchTab {
    Tracks,
    Videos,
    Artists,
    Albums,
    Podcasts,
}

impl SearchTab {
    fn name(self) -> &'static str {
        match self {
            Self::Tracks => "Músicas",
            Self::Videos => "Vídeos",
            Self::Artists => "Artistas",
            Self::Albums => "Álbuns",
            Self::Podcasts => "Podcasts",
        }
    }
}

struct Artwork {
    texture: egui::TextureHandle,
    /// Its main colour, see [`crate::cover::tint`].
    tint: Color32,
    /// Android's lock screen and notification want the picture as it arrived.
    #[cfg(target_os = "android")]
    file: bytes::Bytes,
}

enum CoverState {
    Loading,
    Ready(Artwork),
    Failed,
}

/// By link, with the last frame that needed each.
type Covers = HashMap<Arc<str>, (CoverState, u64)>;

/// What artwork may take that is out of sight, which is some hundred covers of
/// lists. Without a limit, it would grow with every page.
const COVER_MEMORY: usize = 96 << 20;

/// Where the user is in enabling the tunnel for refused networks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TunnelDialog {
    Closed,
    Open,
    Connecting,
}

/// What the update button shows and does.
enum UpdateState {
    /// Up to date, as far as anybody knows.
    Idle,
    Checking,
    Available(Arc<Update>),
    /// Kept for another try if the installer never answers.
    Installing(Arc<Update>, f32),
}

/// Action bubbled up from a widget so we can mutate `self` after the list
/// borrow ends (keeps the borrow checker happy during iteration).
enum Action {
    Play {
        tracks: Vec<Arc<SavedTrack>>,
        /// The one to start with.
        index: usize,
        follow: Follow,
        /// Where they come from, such as the name of an album.
        source: String,
    },
    Menu(Arc<SavedTrack>),
    /// Take an episode off those to go on with.
    Hide(u64),
    /// The name is there until the page is.
    Open(Link, String),
}

#[derive(Clone, Copy)]
enum RowTap {
    Play,
    Menu,
    Remove,
}

/// What the row of a song has besides its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Plain,
    /// Tells versions of a song apart.
    Found,
    /// Can leave the queue.
    Queued,
    /// Can leave the episodes to go on with.
    Begun,
}

impl Row {
    /// What the button that takes something off the list says.
    fn removal(self) -> Option<&'static str> {
        match self {
            Self::Plain | Self::Found => None,
            Self::Queued => Some("Remover da fila"),
            Self::Begun => Some("Tirar de Continuar ouvindo"),
        }
    }
}

/// The on-screen keyboard, as long as somebody types in the same field.
#[derive(Clone, Copy, Default)]
enum Keyboard {
    /// Not open yet. A computer has none.
    #[default]
    Unseen,
    Open,
    ClosedAt(f64),
}

/// What happened in a [`EsoundApp::text_field`] since the last frame.
struct Typed {
    edit: egui::Response,
    /// Enter or its button, with something to act on.
    submitted: bool,
    cleared: bool,
}

/// The current song as every player on the screen shows it.
struct Playback {
    track: Arc<SavedTrack>,
    position: Duration,
    total: Duration,
    paused: bool,
    /// There is nothing to hear yet.
    loading: bool,
    /// The player holds this song, so its position can change.
    ready: bool,
}

impl Playback {
    fn progress(&self) -> f32 {
        (self.position.as_secs_f32() / self.total.as_secs_f32()).clamp(0.0, 1.0)
    }

    /// Draw again when the song gets to this position. A finished frame looks
    /// the same until then, and drawing it costs more than playing the song.
    fn draw_at(&self, ctx: &egui::Context, position: f32) {
        if !self.paused && !self.loading {
            // The position moves in steps, and one may be missing.
            let wait = (position - self.position.as_secs_f32()).max(0.05);
            ctx.request_repaint_after_secs(wait);
        }
    }

    /// Draw again when a bar of this width has moved on by one point, the
    /// smallest step that can be seen.
    fn draw_at_next_point(&self, ctx: &egui::Context, width: f32) {
        let width = width.max(1.0);
        let next = (self.progress() * width).floor() + 1.0;
        self.draw_at(ctx, next / width * self.total.as_secs_f32());
    }
}

pub struct EsoundApp {
    engine: Engine,
    store: Store,
    lib: Library,
    player: Option<Player>,

    screen: Screen,
    back: Vec<Screen>,
    library_tab: LibraryTab,

    // catalog caches
    /// The start page from the top.
    home: Vec<(HomePart, Result<Shelf, Awaited>)>,
    /// Episodes that are not over, and those of them that the start page
    /// shows.
    begun: Arc<Vec<Begun>>,
    to_continue: Vec<Shelf>,
    /// The ids of episodes that are over.
    heard: Arc<BTreeSet<u64>>,
    search_query: String,
    /// Only the tabs that have something.
    results: Vec<(SearchTab, Vec<Shelf>)>,
    search_tab: SearchTab,
    submitted_query: String,
    searching: bool,
    /// Those on the screen and on the way back from there, by the number that
    /// each one got when it was opened.
    pages: HashMap<u64, Opened>,
    last_page: u64,
    /// The lists that are about to go on, by [`Rest::token`].
    awaited: HashMap<Arc<str>, Awaited>,

    /// What a finger drags to move the page.
    page_drag: Option<egui::Id>,
    /// The row that it moves sideways instead.
    row_drag: Option<egui::Id>,

    icon: egui::TextureHandle,
    covers: Covers,
    frame: u64,
    /// Where [`crate::cover::sharper`] puts its links together.
    sharper: String,

    // playback queue
    queue: crate::queue::QueueSnapshot,
    /// Where the queue comes from, such as the name of an album.
    source: String,
    playback_error: Option<&'static str>,
    playing: bool,
    loading_audio: bool,
    /// Where to start the current track when it is loaded again.
    resume_at: Duration,
    now_playing: NowPlaying,
    tunnel_dialog: TunnelDialog,
    /// When the tunnel dialog opened by itself. It does so only once, and has a
    /// button for later.
    tunnel_offered: Option<Instant>,

    /// The song whose menu is open.
    menu: Option<Arc<SavedTrack>>,
    keyboard: Keyboard,
    /// What to look for in the songs of the open library tab.
    filter: Filter,
    // playlist editing / modal
    new_playlist_name: String,
    add_target: Option<Arc<SavedTrack>>,

    update: UpdateState,
    /// The user asked, and not the app when it started.
    update_asked: bool,

    notice: Option<(Cow<'static, str>, Instant)>,
    downloading: HashSet<u64>,

    /// When we last pushed a full snapshot to the system media
    /// session, and the position in it. The system counts on from there,
    /// so there is nothing to push until it is wrong.
    last_media_push: Option<(Instant, Duration)>,

    /// Fraction (0..1) the user is currently dragging the scrub bar
    /// to, if any. Used to render the preview during a drag; cleared
    /// when the finger lifts and the seek commits.
    scrub_drag: Option<f32>,

    /// Tests have no audio output.
    #[cfg(test)]
    fake_position: Option<Duration>,
    #[cfg(test)]
    fake_keyboard: bool,
}

// --- init --------------------------------------------------------------

impl EsoundApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx);

        let engine = Engine::new(cc.egui_ctx.clone()).expect("engine init");
        let store = Store::new().expect("store init");

        // The next song starts even while the UI sleeps in the background.
        let next = Arc::clone(engine.shared());
        let finished = move || next.track_ended();
        let player = match Player::new(finished) {
            Ok(p) => {
                // Hand a cheap pause/resume handle to the media
                // session so the Android broadcast receiver can
                // flip the audio flag synchronously — otherwise the
                // transport buttons would only land after the user
                // brought the activity back to the foreground.
                crate::media_session::attach_player(p.remote());
                engine.set_player_remote(p.remote());
                Some(p)
            }
            Err(e) => {
                log::warn!("audio output: {e:#}");
                None
            }
        };

        // Give the media session a handle on egui so it can
        // request_repaint after a transport event. This keeps the
        // UI state (highlighted track, mini-player icon) in sync
        // when the user next brings the app to the foreground.
        crate::media_session::attach_ctx(&cc.egui_ctx);

        // Bind Next / Previous actions in the notification shade
        // to the engine so they advance the queue even when the
        // UI thread is suspended (activity in background).
        let [eng_next, eng_prev] = [engine.shared(); 2].map(Arc::clone);
        crate::media_session::attach_skip_callback(
            move || {
                eng_next.media_next();
            },
            move || {
                eng_prev.media_prev();
            },
        );

        // Ask for POST_NOTIFICATIONS so the media session's
        // notification can actually surface on the lock screen and
        // in the shade. Without this the system silently drops every
        // `NotificationManager.notify` on Android 13+, which is why
        // the lock-screen media controls were missing on the
        // Samsung A35 (Android 15). No-op on desktop.
        crate::media_session::request_notification_permission();

        for part in HomePart::ALL {
            engine.load_home(part);
        }
        engine.check_update();

        let app = Self::with(&cc.egui_ctx, engine, store, player);
        if app.lib.full_screen {
            let command = egui::ViewportCommand::Fullscreen(true);
            cc.egui_ctx.send_viewport_cmd(command);
        }
        app
    }

    fn with(ctx: &egui::Context, engine: Engine, store: Store, mut player: Option<Player>) -> Self {
        let lib = store.load();
        if let (Some(player), Some(volume)) = (&mut player, lib.volume) {
            player.set_volume(volume);
        }
        engine.set_downloads(&lib.downloads);
        engine.set_places(store.places());
        if let Some(profile) = &lib.tunnel {
            engine.restore_tunnel(profile.clone());
        }
        let icon = theme::icon();
        let size = [icon.width as usize, icon.height as usize];
        let icon = egui::ColorImage::from_rgba_unmultiplied(size, &icon.rgba);
        // Much smaller on the screen than in the file.
        let smooth =
            egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
        Self {
            engine,
            store,
            lib,
            player,
            screen: Screen::Home,
            back: Vec::new(),
            library_tab: LibraryTab::Favorites,
            home: HomePart::ALL
                .map(|part| (part, Err(Awaited::Loading)))
                .into(),
            begun: Arc::default(),
            to_continue: Vec::new(),
            heard: Arc::default(),
            search_query: String::new(),
            results: Vec::new(),
            search_tab: SearchTab::Tracks,
            submitted_query: String::new(),
            searching: false,
            pages: HashMap::new(),
            last_page: 0,
            awaited: HashMap::new(),
            page_drag: None,
            row_drag: None,
            icon: ctx.load_texture("icon", icon, smooth),
            covers: HashMap::new(),
            frame: 0,
            sharper: String::new(),
            queue: Default::default(),
            source: String::new(),
            playback_error: None,
            playing: false,
            loading_audio: false,
            resume_at: Duration::ZERO,
            now_playing: NowPlaying::default(),
            tunnel_dialog: TunnelDialog::Closed,
            tunnel_offered: None,
            menu: None,
            keyboard: Keyboard::default(),
            filter: Filter::default(),
            new_playlist_name: String::new(),
            add_target: None,
            update: UpdateState::Checking,
            update_asked: false,
            notice: None,
            downloading: HashSet::new(),
            last_media_push: None,
            scrub_drag: None,
            #[cfg(test)]
            fake_position: None,
            #[cfg(test)]
            fake_keyboard: false,
        }
    }

    /// Push the current player state to the Android lock-screen /
    /// notification media session. No-op on desktop and when there's
    /// no current track.
    ///
    /// Use `force` on transitions (track change, play ↔ pause). Without
    /// it, only a position that the system can't know is pushed.
    fn sync_media_session(&mut self, force: bool) {
        // The engine starts Android's service before sending Event::Playing.
        // A UI frame in that interval still sees the previous track (or none).
        // Publishing it or stopping the service races startForeground().
        if self.loading_audio {
            return;
        }
        let player = match self.player.as_ref() {
            Some(p) => p,
            None => return,
        };
        let track = match player.current.as_ref() {
            Some(t) => t,
            None => {
                // Only a transition from an actual track to empty is a stop.
                if self.last_media_push.take().is_some() {
                    crate::media_session::hide();
                }
                return;
            }
        };
        let position = player.position();
        let playing = self.playing && !player.is_paused();
        if !force && let Some((then, start)) = self.last_media_push {
            let expected = if playing {
                start + then.elapsed()
            } else {
                start
            };
            if position.abs_diff(expected) < Duration::from_secs(1) {
                return;
            }
        }
        let snap = crate::media_session::Snapshot::new(track, position, playing);
        // Attach the picture if it is here already.
        #[cfg(target_os = "android")]
        let snap = {
            let cover = track.cover.as_deref().and_then(|url| self.covers.get(url));
            let file = cover.and_then(|(state, _)| match state {
                CoverState::Ready(artwork) => Some(artwork.file.clone()),
                CoverState::Loading | CoverState::Failed => None,
            });
            let mut snap = snap.with_cover(file);
            if let Some(total) = player.total {
                snap.duration_ms = total.as_millis() as u64;
            }
            snap
        };
        crate::media_session::set_state(snap);
        self.last_media_push = Some((Instant::now(), position));
    }

    /// Drain any transport commands received from the notification /
    /// lock screen and apply them to the player.
    ///
    /// For Pause/Play the audio-callback flag is already flipped by
    /// the BroadcastReceiver (see `media_session::attach_player`);
    /// here we just mirror the state into `self.playing` so the
    /// mini-player renders the right icon.
    ///
    /// Skip controls update the engine queue directly, including in background.
    fn drain_media_events(&mut self) {
        while let Some(ev) = crate::media_session::poll() {
            match ev {
                crate::media_session::MediaEvent::Play
                | crate::media_session::MediaEvent::Pause => {
                    // Transport commands already ran on Android's callback thread.
                    // Replaying stale events here could override a newer focus loss.
                    self.playing = self.player.as_ref().is_some_and(|p| p.has_track());
                    self.sync_media_session(true);
                }
                crate::media_session::MediaEvent::Next
                | crate::media_session::MediaEvent::Previous => {}
            }
        }
    }

    // --- event loop ----------------------------------------------------

    fn handle_events(&mut self, ctx: &egui::Context) {
        for ev in self.engine.poll() {
            match ev {
                Event::Home(part, shelf) => self.install_home(part, shelf),
                Event::Search(query, result) if query == self.submitted_query => {
                    self.searching = false;
                    let Some(result) = result else {
                        // The words stay in the field for another try.
                        self.submitted_query.clear();
                        self.notify("Não foi possível buscar. Confira a conexão.");
                        continue;
                    };
                    self.show_results(result);
                }
                Event::Search(..) => {} // Cleared or superseded by another query.
                Event::Page(number, page) => self.install_page(number, page.map(|page| *page)),
                Event::More(rest, more) => self.install_more(&rest, more),
                Event::Cover(url, cover) => self.install_cover(ctx, &url, cover),
                Event::Lyrics(id, lyrics) => {
                    let state = match lyrics {
                        Ok(Some(lyrics)) => LyricsState::Ready(lyrics),
                        Ok(None) => LyricsState::Missing,
                        Err(_) => LyricsState::Failed,
                    };
                    self.now_playing.lyrics.insert(id, state);
                }
                Event::PlaybackStarted => {
                    // The engine has silenced the previous song already.
                    if let Some(player) = self.player.as_mut() {
                        player.current = None;
                        player.total = None;
                    }
                    self.playback_error = None;
                    self.loading_audio = true;
                    self.playing = false;
                    self.now_playing.retry_lyrics();
                }
                Event::PlaybackFailed(error) => {
                    self.playback_error = Some(self.explain(&error));
                    self.loading_audio = false;
                    self.playing = false;
                }
                Event::Playing(track, total) => {
                    self.loading_audio = false;
                    self.resume_at = Duration::ZERO;
                    if let Some(p) = self.player.as_mut() {
                        p.current = Some(track);
                        p.total = total;
                        self.playing = true;
                        self.sync_media_session(true);
                    }
                }
                Event::Downloaded(track) => {
                    self.downloading.remove(&track.id);
                    self.lib.mark_downloaded(track);
                    self.store.save(&self.lib);
                    self.notify("Download concluído.");
                }
                Event::DownloadFailed(id, error) => {
                    self.downloading.remove(&id);
                    let message = match error {
                        Some(error) => self.explain(&error),
                        None => "Falha ao baixar. Tente novamente.",
                    };
                    self.notify(message);
                }
                Event::UpdateChecked(result) => {
                    let asked = std::mem::take(&mut self.update_asked);
                    self.update = UpdateState::Idle;
                    match result {
                        Ok(Some(update)) if asked => self.install_update(update.into()),
                        Ok(Some(update)) => self.update = UpdateState::Available(update.into()),
                        Ok(None) => {
                            crate::updater::clean_up(self.store.dir());
                            if asked {
                                let version = crate::updater::VERSION;
                                self.notify(format!("Você já tem a versão mais nova ({version})."));
                            }
                        }
                        Err(_) if asked => {
                            self.notify("Não foi possível verificar. Confira a conexão.");
                        }
                        Err(_) => {}
                    }
                }
                Event::UpdateProgress(share) => {
                    if let UpdateState::Installing(_, shown) = &mut self.update {
                        *shown = share;
                    }
                }
                Event::UpdateStopped(result) => {
                    if let UpdateState::Installing(update, _) = &self.update {
                        self.update = UpdateState::Available(Arc::clone(update));
                    }
                    if result.is_err() {
                        self.notify("Não foi possível atualizar. Tente novamente.");
                    }
                }
                Event::TunnelReady(profile) => {
                    self.lib.tunnel = Some(profile);
                    self.store.save(&self.lib);
                    self.tunnel_dialog = TunnelDialog::Closed;
                    self.notify("Túnel ativado.");
                    if self.playback_error.is_some() {
                        self.start_current(self.resume_at);
                    }
                }
                Event::TunnelFailed => {
                    self.tunnel_dialog = TunnelDialog::Open;
                    self.notify("Não foi possível ativar o túnel. Confira a conexão.");
                }
            }
        }
    }

    fn install_cover(&mut self, ctx: &egui::Context, url: &str, cover: Option<Cover>) {
        let Some((state, _)) = self.covers.get_mut(url) else {
            return;
        };
        *state = cover.map_or(CoverState::Failed, |cover| {
            CoverState::Ready(Artwork {
                texture: ctx.load_texture(url, cover.image, egui::TextureOptions::default()),
                tint: cover.tint,
                #[cfg(target_os = "android")]
                file: cover.bytes,
            })
        });
        self.forget_covers();
        let track = self.player.as_ref().and_then(|p| p.current.as_ref());
        if track.is_some_and(|track| track.cover.as_deref() == Some(url)) {
            // The lock screen shows it as well.
            self.sync_media_session(true);
        }
    }

    /// Make room, starting with the covers that were out of sight the longest.
    /// They arrive again when needed. Those of the last frame stay, even if a
    /// very large screen has more of them than that.
    fn forget_covers(&mut self) {
        let size = |state: &CoverState| match state {
            CoverState::Ready(artwork) => artwork.texture.byte_size(),
            CoverState::Loading | CoverState::Failed => 0,
        };
        let mut total: usize = self.covers.values().map(|(state, _)| size(state)).sum();
        while total > COVER_MEMORY {
            let hidden = self
                .covers
                .iter()
                .filter(|(_, (_, frame))| *frame < self.frame);
            let hidden = hidden.filter(|(_, (state, _))| size(state) > 0);
            let oldest = hidden.min_by_key(|(_, (_, frame))| *frame);
            let Some((url, (state, _))) = oldest.map(|(url, cover)| (Arc::clone(url), cover))
            else {
                return;
            };
            total -= size(state);
            self.covers.remove(&url);
        }
    }

    /// What YouTube has against this network, if that is what went wrong.
    /// Offers the tunnel where that is the cure.
    fn refusal(&mut self, error: &anyhow::Error) -> Option<&'static str> {
        use crate::youtube::AudioUnavailable::{RateLimited, TunnelDown, VerificationRequired};
        let tunnelled = self.lib.tunnel.is_some();
        let refusal = match error.downcast_ref()? {
            VerificationRequired if tunnelled => "YouTube recusou esta rede e o túnel",
            VerificationRequired => "YouTube bloqueou esta rede",
            RateLimited(_) => "Limite do YouTube atingido",
            TunnelDown => "O túnel não conectou nesta rede",
            _ => return None,
        };
        if !tunnelled && self.tunnel_dialog == TunnelDialog::Closed && self.tunnel_offered.is_none()
        {
            self.tunnel_offered = Some(Instant::now());
            self.tunnel_dialog = TunnelDialog::Open;
        }
        Some(refusal)
    }

    /// Why a song has no audio.
    fn explain(&mut self, error: &anyhow::Error) -> &'static str {
        use crate::youtube::AudioUnavailable::{LoginRequired, NoAudio};
        let refusal = self.refusal(error);
        refusal.unwrap_or_else(|| match error.downcast_ref() {
            Some(LoginRequired) => "YouTube exige login",
            Some(NoAudio) => "Sem áudio compatível",
            None if is_offline(error) => "Sem conexão com a internet",
            _ => "Faixa indisponível",
        })
    }

    fn notify(&mut self, text: impl Into<Cow<'static, str>>) {
        self.notice = Some((text.into(), Instant::now() + Duration::from_secs(4)));
    }

    // --- playback ------------------------------------------------------

    fn play_queue(
        &mut self,
        tracks: Vec<Arc<SavedTrack>>,
        index: usize,
        follow: Follow,
        source: String,
    ) {
        if tracks.is_empty() {
            return;
        }
        self.source = source;
        self.engine.set_queue(tracks, index, follow);
        self.queue = self.engine.queue();
        self.start_current(Duration::ZERO);
    }

    fn start_current(&mut self, position: Duration) {
        self.resume_at = position;
        if let Some(track) = self.queue.current() {
            if self.player.is_some() {
                self.loading_audio = true;
                self.playing = false;
                self.playback_error = None;
                self.engine.play(Arc::clone(track), position);
            } else {
                self.notify("Saída de áudio indisponível.");
            }
        }
    }

    /// Whether another song starts now.
    fn next_track(&mut self) -> bool {
        if self.engine.shared().media_next() {
            self.track_changed();
            return true;
        }
        if !self.engine.queue().fetching && self.queue.follow != Follow::Nothing {
            self.notify("Nenhuma outra recomendação disponível.");
        }
        false
    }

    /// Whether another song starts now. Without one before it, the current song
    /// starts over.
    fn prev_track(&mut self) -> bool {
        if self.engine.shared().media_prev() {
            self.track_changed();
            return true;
        }
        self.seek(Duration::ZERO);
        false
    }

    /// Continue with a song further down the queue.
    fn jump_to(&mut self, index: usize) {
        if self.engine.shared().jump(index) {
            self.track_changed();
        }
    }

    fn track_changed(&mut self) {
        self.loading_audio = true;
        self.resume_at = Duration::ZERO;
    }

    fn seek(&mut self, position: Duration) {
        if self.playback_error.is_some() {
            // The audio stopped arriving. Ask for it again, from here on.
            self.start_current(position);
        } else if let Some(player) = &self.player {
            player.seek(position);
            self.sync_media_session(true);
        }
        #[cfg(test)]
        if let Some(fake) = &mut self.fake_position {
            *fake = position;
        }
    }

    /// The track the UI should be rendering right now — favors the
    /// queue's current position (what the user just tapped) over
    /// `player.current` (what has actually started to play).
    /// They differ for the few seconds between a Next/Prev tap and
    /// the new track's prebuffer landing, and matching user intent
    /// makes the mini-player and the currently-playing highlight
    /// flip instantly on a tap instead of lagging the audio.
    fn displayed_track(&self) -> Option<&Arc<SavedTrack>> {
        self.queue
            .current()
            .or_else(|| self.player.as_ref().and_then(|p| p.current.as_ref()))
    }

    fn playback(&self) -> Option<Playback> {
        #[cfg(test)]
        if let Some(position) = self.fake_position {
            return tests::playback(self.displayed_track()?, position);
        }
        let track = Arc::clone(self.displayed_track()?);
        // During prebuffer, don't show the position or the length of the
        // outgoing track, and don't seek into it.
        let player = self.player.as_ref().filter(|p| {
            !self.loading_audio && p.current.as_ref().is_some_and(|c| c.id == track.id)
        });
        Some(Playback {
            position: player.map_or(Duration::ZERO, |p| p.position()),
            total: player
                .and_then(|p| p.total)
                .unwrap_or(Duration::from_secs(track.duration.into()))
                .max(Duration::from_secs(1)),
            paused: !self.playing || player.is_none_or(|p| p.is_paused()),
            loading: self.loading_audio || player.is_some_and(|p| p.is_buffering()),
            ready: player.is_some(),
            track,
        })
    }

    /// Whether `track` is the one the UI currently claims to be
    /// playing, to highlight its row.
    fn is_displayed_track(&self, track: &SavedTrack) -> bool {
        self.displayed_track()
            .map(|t| t.id == track.id)
            .unwrap_or(false)
    }

    fn apply_action(&mut self, action: Option<Action>) {
        match action {
            None => {}
            Some(Action::Play {
                tracks,
                index,
                follow,
                source,
            }) => self.play_queue(tracks, index, follow, source),
            Some(Action::Menu(track)) => self.menu = Some(track),
            Some(Action::Hide(id)) => {
                self.engine.hide_begun(id);
                self.notify("Tirado da lista. O ponto fica guardado.");
            }
            Some(Action::Open(link, name)) => self.open(link, name),
        }
    }

    fn toggle_favorite(&mut self, track: &Arc<SavedTrack>) {
        let added = self.lib.toggle_favorite(track);
        self.store.save(&self.lib);
        self.notify(if added {
            "Adicionada às favoritas."
        } else {
            "Removida das favoritas."
        });
    }

    fn download(&mut self, track: Arc<SavedTrack>) {
        if self.downloading.insert(track.id) {
            let dest = self.store.download_path(track.id);
            self.notify("Baixando…");
            self.engine.download(track, dest);
        }
    }

    fn remove_download(&mut self, id: u64) {
        if let Some(track) = self.lib.remove_download(id) {
            self.store.save(&self.lib);
            self.engine.set_downloads(&self.lib.downloads);
            self.store.delete_download(&track);
            self.notify("Download removido.");
        }
    }

    fn play_next(&mut self, track: Arc<SavedTrack>) {
        self.engine.play_next(track);
        self.notify("Vai tocar a seguir.");
    }

    fn navigate(&mut self, screen: Screen) {
        if self.screen != screen {
            self.back.push(self.screen);
            self.screen = screen;
        }
    }

    /// `false` on the first page, where there is nothing to go back to.
    fn go_back(&mut self) -> bool {
        let leaving = self.screen != Screen::Home;
        self.screen = self.back.pop().unwrap_or(Screen::Home);
        self.forget_pages();
        leaving
    }

    fn open_tab(&mut self, tab: Screen) {
        self.filter.clear();
        self.back.clear();
        self.screen = tab;
        self.forget_pages();
    }

    /// The tab that the current page belongs to.
    fn tab(&self) -> Screen {
        self.back.first().copied().unwrap_or(self.screen)
    }

    /// Close whatever is on top of the page. `false` if nothing is.
    fn dismiss(&mut self, wide: bool) -> bool {
        if self.tunnel_dialog != TunnelDialog::Closed {
            self.tunnel_dialog = TunnelDialog::Closed;
            return true;
        }
        if self.add_target.take().is_some()
            || self.menu.take().is_some()
            || self.now_playing.dismiss(wide)
        {
            return true;
        }
        // Back to the whole list.
        let filtered = self.filter.is_active();
        self.filter.clear();
        filtered
    }

    // --- reusable widgets ---------------------------------------------

    fn load_cover(&mut self, url: Option<&str>) -> Option<(&egui::TextureHandle, Color32)> {
        load_cover(&mut self.covers, &self.engine, self.frame, url?)
    }

    /// Artwork for a place of this many pixels on the screen, with its main
    /// colour. A smaller one that is here already stands in until it arrives, or
    /// if there is none.
    fn sharp_cover(
        &mut self,
        url: Option<&str>,
        place: Vec2,
        fit: Fit,
    ) -> Option<(&egui::TextureHandle, Color32)> {
        let mut url = url?;
        let (covers, engine) = (&mut self.covers, &self.engine);
        if let Some(sharper) = crate::cover::sharper(url, place, fit, &mut self.sharper) {
            let ready = load_cover(covers, engine, self.frame, sharper).is_some();
            let failed = matches!(covers.get(sharper), Some((CoverState::Failed, _)));
            if ready || !(failed || covers.contains_key(url)) {
                url = sharper;
            }
        }
        load_cover(covers, engine, self.frame, url)
    }

    /// Request and draw only covers which intersect the viewport. Rows and
    /// cards own the click target, so artwork never intercepts a tap.
    fn paint_cover(&mut self, ui: &egui::Ui, url: Option<&str>, rect: Rect, radius: u8, fit: Fit) {
        if ui.is_rect_visible(rect) {
            let pixels = rect.size() * ui.pixels_per_point();
            paint_picture(ui, self.sharp_cover(url, pixels, fit), rect, radius, fit);
        }
    }

    /// Keep the glyph centered in its entire touch target, independent of
    /// the surrounding layout's button padding and text baseline.
    fn icon_button(
        ui: &mut egui::Ui,
        icon: &str,
        size: f32,
        color: Color32,
        name: impl Display,
    ) -> egui::Response {
        let (_, button) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
        Self::button_icon(ui, button, icon, color, name)
    }

    /// What a button that has its place already looks like.
    fn button_icon(
        ui: &egui::Ui,
        button: egui::Response,
        icon: &str,
        color: Color32,
        name: impl Display,
    ) -> egui::Response {
        button
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &name));
        let (center, size) = (button.rect.center(), button.rect.height());
        if button.is_pointer_button_down_on() || button.hovered() {
            ui.painter()
                .circle_filled(center, size * 0.45, Color32::from_white_alpha(20));
        }
        ui.painter().text(
            center,
            egui::Align2::CENTER_CENTER,
            icon,
            FontId::proportional(size * 0.52),
            color,
        );
        with_tooltip(button, || name.to_string())
    }

    /// A button of this size with a text in the middle.
    fn text_button(
        ui: &mut egui::Ui,
        size: Vec2,
        text: Arc<egui::Galley>,
        radius: u8,
        fill: Color32,
    ) -> egui::Response {
        let (_, button) = ui.allocate_exact_size(size, Sense::click());
        Self::button_text(ui, &button, text, radius, fill);
        button
    }

    /// What a button that has its place already looks like. The one of egui
    /// keeps another copy of the text, in every frame.
    fn button_text(
        ui: &egui::Ui,
        button: &egui::Response,
        text: Arc<egui::Galley>,
        radius: u8,
        fill: Color32,
    ) {
        button.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), text.text())
        });
        if ui.is_rect_visible(button.rect) {
            let outline = ui.style().interact(button).bg_stroke;
            let inside = egui::StrokeKind::Inside;
            ui.painter()
                .rect(button.rect, radius, fill, outline, inside);
            let place = egui::Align2::CENTER_CENTER;
            let place = place.align_size_within_rect(text.size(), button.rect);
            ui.painter().galley(place.min, text, theme::TEXT);
        }
    }

    /// The name on a chip. The chips have to know how wide all of them are.
    fn chip_name(ui: &egui::Ui, name: &str, chosen: bool) -> Arc<egui::Galley> {
        let color = if chosen { theme::BG } else { theme::TEXT };
        let name = plain(name, FontId::proportional(14.0), color);
        ui.painter().layout_job(name)
    }

    /// One of a few choices next to each other, see [`Self::chips`].
    fn chip(ui: &mut egui::Ui, name: Arc<egui::Galley>, padding: f32, chosen: bool) -> bool {
        let fill = if chosen {
            theme::ACCENT
        } else {
            theme::BG_ELEV
        };
        let size = egui::vec2(name.size().x + 2.0 * padding, 38.0);
        Self::text_button(ui, size, name, 20, fill).clicked()
    }

    fn retry_button(ui: &mut egui::Ui) -> bool {
        let name = Self::chip_name(ui, "Tentar novamente", false);
        Self::chip(ui, name, 12.0, false)
    }

    /// Two texts in the middle of the height of `rect`. The title may take
    /// some `lines`. The parent owns clicks. Truncating inside a fixed width
    /// keeps long titles, artist names and translated text clear of the
    /// controls.
    ///
    /// Every row and card has them, so they go straight to their places. A
    /// child `Ui` would copy the whole style to do that.
    fn metadata(
        ui: &mut egui::Ui,
        rect: Rect,
        align: egui::Align,
        title: LayoutJob,
        lines: usize,
        subtitle: LayoutJob,
    ) {
        const GAP: f32 = 2.0;
        let layout = |mut job: LayoutJob, lines| {
            job.wrap = TextWrapping {
                max_width: rect.width(),
                max_rows: lines,
                break_anywhere: lines == 1,
                ..Default::default()
            };
            ui.painter().layout_job(job)
        };
        let texts = [layout(title, lines), layout(subtitle, 1)];
        let height = texts[0].size().y + GAP + texts[1].size().y;
        let free = rect.with_min_y((rect.center().y - height / 2.0).max(rect.top()));
        Self::texts(ui, rect, free, align, GAP, texts);
    }

    /// One text below the other, from the top of `free`.
    fn texts(
        ui: &mut egui::Ui,
        clip: Rect,
        mut free: Rect,
        align: egui::Align,
        gap: f32,
        texts: [Arc<egui::Galley>; 2],
    ) {
        for text in texts {
            let align = egui::Align2([align, egui::Align::Min]);
            let place = align.align_size_within_rect(text.size(), free);
            free.min.y = place.bottom() + gap;
            Self::label(ui, clip, place, text);
        }
    }

    /// Text in a place that is known already, as far as it is inside `clip`. As
    /// with the labels of egui, a screen reader finds it, and the pointer
    /// brings up what was cut off.
    fn label(ui: &mut egui::Ui, clip: Rect, place: Rect, text: Arc<egui::Galley>) {
        let label = ui.interact(place, ui.next_auto_id(), Sense::hover());
        ui.skip_ahead_auto_ids(1);
        label.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), text.text())
        });
        if text.elided {
            with_tooltip(label, || LayoutJob {
                text: text.text().to_owned(),
                sections: text.job.sections.clone(),
                ..Default::default()
            });
        }
        if ui.is_rect_visible(place) {
            let painter = ui.painter().with_clip_rect(clip);
            painter.galley(place.min, text, theme::TEXT);
        }
    }

    // --- screens ------------------------------------------------------

    fn render_screen(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        match self.screen {
            Screen::Home => self.ui_home(ui, compact),
            Screen::Search => self.ui_search(ui, compact),
            Screen::Library => self.ui_library(ui, compact),
            Screen::Playlist(id) => self.ui_playlist(ui, id, compact),
            Screen::Page(number) => self.ui_page(ui, number, compact),
        }
    }

    fn empty_state(ui: &mut egui::Ui, icon: &str, title: &str, hint: &str) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.16).clamp(16.0, 96.0));
            ui.label(RichText::new(icon).size(46.0).color(theme::ACCENT));
            ui.label(RichText::new(title).font(theme::bold(19.0)));
            ui.label(RichText::new(hint).size(14.0).color(theme::TEXT_DIM));
        });
    }

    fn page_spinner(ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(40.0);
            ui.spinner();
        });
    }

    fn ui_home(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        // Move them out for as long as they are drawn, instead of cloning them.
        let mut home = std::mem::take(&mut self.home);
        let to_continue = std::mem::take(&mut self.to_continue);
        let place = Place {
            page: "",
            row: Row::Plain,
            compact,
        };
        let all_failed = home
            .iter()
            .all(|(_, shelf)| matches!(shelf, Err(Awaited::Failed)));
        let action = self.page(ui, "home", |me, ui| {
            // Each part keeps its own identity when another one changes.
            let begun = ui.push_id("continue", |ui| {
                let place = Place {
                    row: Row::Begun,
                    ..place
                };
                me.shelves(ui, &to_continue, None, place)
            });
            let mut action = begun.inner;
            let mut again = false;
            if all_failed {
                Self::empty_state(
                    ui,
                    icons::MUSIC_NOTES,
                    "Catálogo indisponível",
                    "Confira sua conexão e tente de novo.",
                );
                ui.vertical_centered(|ui| {
                    ui.add_space(6.0);
                    again = Self::retry_button(ui);
                });
            }
            for (part, shelf) in &mut home {
                let tapped = ui.push_id(*part, |ui| match shelf {
                    Ok(shelf) => me.shelf(ui, shelf, None, place),
                    Err(awaited) => {
                        let title = part.title();
                        if again || !all_failed && me.vacancy(ui, title, *awaited, compact) {
                            *awaited = Awaited::Loading;
                            me.engine.load_home(*part);
                        }
                        None
                    }
                });
                action = tapped.inner.or(action);
            }
            action
        });
        self.to_continue = to_continue;
        self.home = home;
        action
    }

    /// Without a shelf, it did not load.
    fn install_home(&mut self, part: HomePart, shelf: Option<Shelf>) {
        if let Some((_, place)) = self.home.iter_mut().find(|(other, _)| *other == part) {
            *place = shelf.ok_or(Awaited::Failed);
        }
    }

    /// The engine keeps the places in episodes, also while the UI sleeps.
    fn follow_episodes(&mut self) {
        self.heard = self.engine.heard();
        let begun = self.engine.begun();
        if Arc::ptr_eq(&begun, &self.begun) {
            return;
        }
        let shown = begun.iter().filter(|begun| !begun.hidden);
        let tracks: Vec<_> = shown.map(|begun| Arc::clone(&begun.track)).collect();
        self.begun = begun;
        self.to_continue.clear();
        if !tracks.is_empty() {
            self.to_continue.push(Shelf {
                layout: Layout::Columns(1),
                ..Shelf::of_tracks("Continuar ouvindo", tracks, Follow::Radio)
            });
        }
    }

    /// A line to type in. All of them look and work the same. A tap anywhere
    /// starts to type and the X clears the text. `submit` names what Enter
    /// does, for a button that is there as long as there is a text.
    fn text_field(
        ui: &mut egui::Ui,
        id: &str,
        icon: &str,
        hint: &str,
        text: &mut String,
        submit: Option<&str>,
    ) -> Typed {
        let id = egui::Id::unique(id);
        let size = egui::vec2(ui.available_width().min(560.0), 44.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let typing = ui.memory(|m| m.has_focus(id));
        let color = if typing {
            theme::ACCENT
        } else {
            theme::TEXT_DIM
        };
        ui.painter().rect_filled(rect, 22, theme::BG_ELEV);
        if typing {
            let outline = Stroke::new(1.5, theme::ACCENT);
            let inside = egui::StrokeKind::Inside;
            ui.painter().rect_stroke(rect, 22, outline, inside);
        }
        ui.painter().text(
            rect.left_center() + egui::vec2(24.0, 0.0),
            egui::Align2::CENTER_CENTER,
            icon,
            egui::FontId::proportional(20.0),
            color,
        );

        let mut end = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(egui::vec2(5.0, 0.0)))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        let (mut submitted, mut cleared) = (false, false);
        if !text.is_empty() {
            if let Some(label) = submit {
                let label = plain(label, theme::bold(14.0), theme::BG);
                let label = end.painter().layout_job(label);
                let size = egui::vec2(label.size().x + 24.0, 34.0);
                submitted = Self::text_button(&mut end, size, label, 17, theme::ACCENT).clicked();
                gap(&mut end, 0.0);
            }
            cleared =
                Self::icon_button(&mut end, icons::X, 38.0, theme::TEXT_DIM, "Limpar").clicked();
            if cleared {
                text.clear();
            }
        }
        let rect = rect.with_max_x(end.min_rect().left() - 4.0);

        // A click outside of a field ends the typing. Not so the one on the X,
        // or the keyboard would close and open again.
        let ctx = ui.ctx().clone();
        let surrender = |on| {
            ctx.options_mut(|o| std::mem::replace(&mut o.input_options.surrender_focus_on, on))
        };
        let before = cleared.then(|| surrender(egui::SurrenderFocusOn::Never));
        let edit = egui::TextEdit::singleline(text)
            .id(id)
            .hint_text(hint)
            .font(egui::FontId::proportional(15.0))
            .frame(Frame::NONE.inner_margin(egui::Margin {
                left: 44,
                ..egui::Margin::ZERO
            }))
            .align(egui::Align2::LEFT_CENTER)
            .min_size(rect.size());
        let edit = ui.put(rect, edit);
        if let Some(before) = before {
            surrender(before);
        }
        edit.widget_info(|| egui::WidgetInfo {
            label: Some(hint.to_owned()),
            ..egui::WidgetInfo::text_edit(true, text.as_str(), text.as_str(), hint)
        });
        submitted |= edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        Typed {
            edit,
            submitted: submitted && !text.trim().is_empty(),
            cleared,
        }
    }

    fn search_field(&mut self, ui: &mut egui::Ui) {
        // The results on the page may already be those of the text.
        let new = self.search_query.trim() != self.submitted_query;
        let typed = Self::text_field(
            ui,
            "search",
            icons::MAGNIFYING_GLASS,
            "Música, artista ou podcast",
            &mut self.search_query,
            new.then_some("Buscar"),
        );
        if typed.cleared {
            typed.edit.request_focus();
        }
        if self.search_query.is_empty() && !self.submitted_query.is_empty() {
            self.submitted_query.clear();
            self.results.clear();
            self.searching = false;
        }
        if typed.submitted {
            self.searching = true;
            self.submitted_query = self.search_query.trim().to_owned();
            self.engine.search(self.submitted_query.clone());
        }
    }

    fn show_results(&mut self, found: SearchResults) {
        let tracks = |tracks| vec![Shelf::of_tracks("", tracks, Follow::Radio)];
        self.results = vec![
            (SearchTab::Tracks, tracks(found.tracks)),
            (SearchTab::Videos, tracks(found.videos)),
            (SearchTab::Artists, found.artists),
            (SearchTab::Albums, found.albums),
            (SearchTab::Podcasts, found.podcasts),
        ];
        self.results.retain_mut(|(_, shelves)| {
            shelves.retain(|shelf| !shelf.items.is_empty());
            !shelves.is_empty()
        });
        // Whatever YouTube has besides music is the last choice.
        let mut tabs = self.results.iter().map(|(tab, _)| *tab);
        let first = tabs.find(|tab| *tab != SearchTab::Videos);
        self.search_tab = first.unwrap_or(SearchTab::Videos);
        let trouble = found.without_youtube;
        if let Some(refusal) = trouble.and_then(|error| self.refusal(&error)) {
            self.notify(refusal);
        }
    }

    fn ui_search(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        if self.searching {
            Self::page_spinner(ui);
            return None;
        }
        if self.submitted_query.is_empty() {
            Self::empty_state(
                ui,
                icons::MAGNIFYING_GLASS,
                "O que você quer ouvir?",
                "Digite um nome e toque em Buscar.",
            );
            return None;
        }
        if self.results.is_empty() {
            Self::empty_state(
                ui,
                icons::MAGNIFYING_GLASS,
                "Nenhum resultado",
                "Confira a grafia ou tente uma busca diferente.",
            );
            return None;
        }
        // Move them out temporarily instead of cloning dozens of titles, cover
        // URLs and track records on each frame.
        let results = std::mem::take(&mut self.results);
        let tabs = results.iter().map(|(tab, _)| (*tab, tab.name()));
        Self::chips(ui, "search tabs", tabs, &mut self.search_tab);
        ui.add_space(4.0);
        let shown = results.iter().find(|(tab, _)| *tab == self.search_tab);
        let action = shown.and_then(|(tab, shelves)| {
            let place = Place {
                page: "",
                row: match tab {
                    SearchTab::Tracks => Row::Found,
                    _ => Row::Plain,
                },
                compact,
            };
            let salt = egui::IdSalt::new((&self.submitted_query, tab));
            self.page(ui, salt, |me, ui| me.shelves(ui, shelves, None, place))
        });
        self.results = results;
        action
    }

    /// The songs of the open library tab. Playlists have their own pages.
    fn library_songs(&mut self) -> &mut Vec<Arc<SavedTrack>> {
        match self.library_tab {
            LibraryTab::Downloads => &mut self.lib.downloads,
            _ => &mut self.lib.favorites,
        }
    }

    fn ui_library(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        if !Self::field_beside_tabs(ui) {
            self.library_field(ui);
            ui.add_space(4.0);
        }
        let (name, icon, title, hint) = match self.library_tab {
            LibraryTab::Playlists => {
                self.ui_playlists(ui);
                return None;
            }
            LibraryTab::Followed => return self.ui_followed(ui, compact),
            LibraryTab::Favorites => (
                "Favoritas",
                icons::HEART_STRAIGHT,
                "Suas favoritas ficam aqui",
                "Toque nos três pontos de uma música e escolha Favoritar.",
            ),
            LibraryTab::Downloads => (
                "Downloads",
                icons::DOWNLOAD_SIMPLE,
                "Ouça sem internet",
                "Toque nos três pontos de uma música e escolha Baixar.",
            ),
        };
        // While they are drawn, the library has no downloads. Their rows
        // therefore go without the mark that all of them would have.
        let tracks = std::mem::take(self.library_songs());
        let found = self.filter.find(&tracks);
        let action = if tracks.is_empty() {
            self.filter.clear();
            Self::empty_state(ui, icon, title, hint);
            None
        } else if found.as_ref().is_some_and(Vec::is_empty) {
            Self::empty_state(
                ui,
                icons::MAGNIFYING_GLASS,
                "Nenhuma música encontrada",
                "Confira a grafia ou limpe a busca.",
            );
            None
        } else {
            self.track_rows(ui, &tracks, found.as_deref(), name, compact, |_, _| None)
        };
        *self.library_songs() = tracks;
        action
    }

    fn ui_followed(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        if self.lib.followed.is_empty() {
            Self::empty_state(
                ui,
                icons::ARTIST,
                "Quem você segue fica aqui",
                "Abra um artista ou podcast e toque em Seguir.",
            );
            return None;
        }
        let followed = std::mem::take(&mut self.lib.followed);
        let mut action = None;
        self.page(ui, "followed", |me, ui| {
            let height = Self::row_height(compact, false);
            shelves::rows(ui, height, followed.len(), |ui, i| {
                let card = &followed[i];
                if me.card_row(ui, card, height) {
                    action = Some(Action::Open(card.link.clone(), card.title.clone()));
                }
            });
        });
        self.lib.followed = followed;
        action
    }

    /// Whether the field of the library fits beside its tabs.
    fn field_beside_tabs(ui: &egui::Ui) -> bool {
        ui.available_width() >= 720.0
    }

    /// The field that belongs to the open tab of the library.
    fn library_field(&mut self, ui: &mut egui::Ui) {
        let hint = match self.library_tab {
            LibraryTab::Playlists => {
                if self.new_playlist(ui).is_some() {
                    self.store.save(&self.lib);
                }
                return;
            }
            LibraryTab::Followed => return,
            LibraryTab::Favorites => "Buscar nas favoritas",
            LibraryTab::Downloads => "Buscar nos downloads",
        };
        if !self.library_songs().is_empty() {
            let icon = icons::MAGNIFYING_GLASS;
            Self::text_field(ui, "filter", icon, hint, &mut self.filter.text, None);
        }
    }

    fn new_playlist(&mut self, ui: &mut egui::Ui) -> Option<u64> {
        let name = &mut self.new_playlist_name;
        let (icon, hint) = (icons::LIST_PLUS, "Nova playlist");
        if !Self::text_field(ui, "new_playlist", icon, hint, name, Some("Criar")).submitted {
            return None;
        }
        let id = self.lib.create_playlist(&self.new_playlist_name);
        self.new_playlist_name.clear();
        Some(id)
    }

    fn ui_playlists(&mut self, ui: &mut egui::Ui) {
        if self.lib.playlists.is_empty() {
            Self::empty_state(
                ui,
                icons::PLAYLIST,
                "Crie sua primeira playlist",
                "Escolha um nome acima para começar.",
            );
            return;
        }
        let mut open = None;
        let mut delete = None;
        self.page(ui, "playlists", |me, ui| {
            let lists = &me.lib.playlists;
            shelves::rows(ui, 60.0, lists.len(), |ui, i| {
                let list = &lists[i];
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(ui.available_width(), 60.0), Sense::click());
                ui.painter().rect_filled(rect, 12, theme::BG_PANEL);
                ui.painter().text(
                    rect.left_center() + egui::vec2(25.0, 0.0),
                    egui::Align2::CENTER_CENTER,
                    icons::PLAYLIST,
                    egui::FontId::proportional(24.0),
                    theme::ACCENT,
                );
                let mut actions = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::right_to_left(egui::Align::Center)),
                );
                let trash = Self::icon_button(
                    &mut actions,
                    icons::TRASH,
                    44.0,
                    theme::TEXT_DIM,
                    "Excluir playlist",
                );
                let text = rect
                    .with_min_x(rect.left() + 50.0)
                    .with_max_x(trash.rect.left());
                let count = track_count(list.tracks.len());
                Self::metadata(
                    ui,
                    text,
                    egui::Align::Min,
                    plain(&list.name, FontId::proportional(15.0), theme::TEXT),
                    1,
                    plain(count, FontId::proportional(12.5), theme::TEXT_DIM),
                );
                if trash.clicked() {
                    delete = Some(list.id);
                } else if response.clicked() {
                    open = Some(list.id);
                }
            });
        });
        if let Some(id) = delete {
            self.lib.delete_playlist(id);
            self.store.save(&self.lib);
        } else if let Some(id) = open {
            self.navigate(Screen::Playlist(id));
        }
    }

    fn ui_playlist(&mut self, ui: &mut egui::Ui, id: u64, compact: bool) -> Option<Action> {
        // Move them out for as long as they are drawn, instead of cloning them.
        let (name, tracks) = match self.lib.playlist_mut(id) {
            Some(list) if !list.tracks.is_empty() => (
                std::mem::take(&mut list.name),
                std::mem::take(&mut list.tracks),
            ),
            _ => {
                Self::empty_state(
                    ui,
                    icons::PLAYLIST,
                    "Playlist vazia",
                    "Toque nos três pontos de uma música para adicioná-la.",
                );
                return None;
            }
        };
        let action = self.track_list(ui, &tracks, &name, compact, |_, ui| {
            Self::play_all_button(ui, &tracks, &name)
        });
        if let Some(list) = self.lib.playlist_mut(id) {
            (list.name, list.tracks) = (name, tracks);
        }
        action
    }

    fn play_all_button(
        ui: &mut egui::Ui,
        tracks: &[Arc<SavedTrack>],
        name: &str,
    ) -> Option<Action> {
        if tracks.is_empty() {
            return None;
        }
        let label = format!("{}  Tocar tudo", icons::PLAY);
        let label = ui
            .painter()
            .layout_job(plain(label, theme::bold(15.0), theme::BG));
        let size = egui::vec2(156.0, 44.0);
        let button = Self::text_button(ui, size, label, 22, theme::ACCENT);
        button.clicked().then(|| Action::Play {
            tracks: tracks.to_vec(),
            index: 0,
            follow: Follow::Nothing,
            source: name.to_owned(),
        })
    }

    // --- chrome: top bar, side nav, bottom nav, player bars -----------

    /// The tab in use is marked in the navigation, so its name is not
    /// repeated here. Only a page that does not show its own name gets one.
    fn ui_top_bar(&mut self, ui: &mut egui::Ui) {
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 44.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                if !self.back.is_empty()
                    && Self::icon_button(ui, icons::ARROW_LEFT, 42.0, theme::TEXT, "Voltar")
                        .clicked()
                {
                    self.go_back();
                }
                match self.screen {
                    Screen::Home => {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.app_buttons(ui);
                            let rest = egui::Layout::left_to_right(egui::Align::Center);
                            ui.with_layout(rest, |ui| self.brand(ui));
                        });
                    }
                    Screen::Search => self.search_field(ui),
                    Screen::Library => self.library_tabs(ui),
                    Screen::Playlist(id) => {
                        if let Some(list) = self.lib.playlist_mut(id) {
                            let name = RichText::new(&list.name).font(theme::bold(22.0));
                            ui.add(egui::Label::new(name).truncate().selectable(false));
                        }
                    }
                    Screen::Page(number) => {
                        if let Some(name) = self.page_name(number) {
                            let name = RichText::new(name).font(theme::bold(22.0));
                            ui.add(egui::Label::new(name).truncate().selectable(false));
                        }
                    }
                }
            },
        );
    }

    fn brand(&self, ui: &mut egui::Ui) {
        ui.add(egui::Image::new(&self.icon).fit_to_exact_size(Vec2::splat(32.0)));
        ui.add_space(2.0);
        let name = RichText::new(crate::NAME).font(theme::bold(24.0));
        ui.add(egui::Label::new(name).truncate().selectable(false));
    }

    /// What concerns the app itself, and not the music in it.
    fn app_buttons(&mut self, ui: &mut egui::Ui) {
        self.update_button(ui);
        let color = if self.lib.tunnel.is_some() {
            theme::ACCENT
        } else {
            theme::TEXT_DIM
        };
        let shield = icons::SHIELD_CHECK;
        if Self::icon_button(ui, shield, 42.0, color, "Túnel do YouTube").clicked() {
            self.tunnel_dialog = TunnelDialog::Open;
        }
    }

    /// One button for all of it: look for a new version, fetch and install it.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        let (label, fill, color) = match &self.update {
            UpdateState::Idle => (Cow::Borrowed(""), Color32::TRANSPARENT, theme::TEXT_DIM),
            UpdateState::Checking => ("".into(), Color32::TRANSPARENT, theme::TEXT_FAINT),
            UpdateState::Available(_) => (" Atualizar".into(), theme::ACCENT, theme::BG),
            UpdateState::Installing(_, share) if *share < 1.0 => {
                let percent = format!(" {:.0}%", share * 100.0);
                (percent.into(), theme::BG_ELEV, theme::TEXT)
            }
            UpdateState::Installing(..) => (" Instalar".into(), theme::BG_ELEV, theme::TEXT),
        };
        let font = FontId::proportional(if label.is_empty() { 22.0 } else { 14.0 });
        let text = format!("{}{label}", icons::ARROWS_CLOCKWISE);
        let text = ui.painter().layout_job(plain(text, font, color));
        let size = text.size() + 2.0 * ui.spacing().button_padding;
        let size = size.max(egui::vec2(42.0, 36.0));
        let (rect, button) = ui.allocate_exact_size(size, Sense::click());
        let name = "Atualizar o app";
        button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name));
        ui.painter().rect_filled(rect, 18, fill);
        let place = egui::Align2::CENTER_CENTER.align_size_within_rect(text.size(), rect);
        ui.painter().galley(place.min, text, color);
        if !with_tooltip(button, || name).clicked() {
            return;
        }
        match &self.update {
            UpdateState::Idle => {
                self.update = UpdateState::Checking;
                self.update_asked = true;
                self.engine.check_update();
            }
            // Say what comes out of the check that already runs.
            UpdateState::Checking => self.update_asked = true,
            UpdateState::Installing(_, share) if *share < 1.0 => {}
            UpdateState::Available(update) | UpdateState::Installing(update, _) => {
                self.install_update(Arc::clone(update));
            }
        }
    }

    fn install_update(&mut self, update: Arc<Update>) {
        let dir = self.store.dir().to_owned();
        self.engine.install_update(Arc::clone(&update), dir);
        self.update = UpdateState::Installing(update, 0.0);
        // Android ends the app, and it can only come back with a tap.
        if cfg!(target_os = "android") {
            self.notify("O app fecha para atualizar. Depois é só abrir de novo.");
        }
    }

    fn library_tabs(&mut self, ui: &mut egui::Ui) {
        let beside = Self::field_beside_tabs(ui);
        let tabs = [
            (LibraryTab::Favorites, "Favoritas"),
            (LibraryTab::Playlists, "Playlists"),
            (LibraryTab::Downloads, "Downloads"),
            (LibraryTab::Followed, "Seguindo"),
        ];
        if Self::chips(ui, "library tabs", tabs, &mut self.library_tab) {
            self.filter.clear();
        }
        if beside {
            ui.add_space(8.0);
            self.library_field(ui);
        }
    }

    /// One target per tab. The text and the space around the icon are as
    /// tappable as the icon itself.
    fn ui_bottom_nav(&mut self, ui: &mut egui::Ui) {
        let size = egui::vec2(ui.available_width(), 56.0);
        let (mut rest, _) = ui.allocate_exact_size(size, Sense::hover());
        let width = rest.width() / TABS.len() as f32;
        for (screen, icon, label) in TABS {
            let rect;
            (rect, rest) = rest.split_left_right_at_x(rest.left() + width);
            let selected = self.tab() == screen;
            let color = if selected {
                theme::ACCENT
            } else {
                theme::TEXT_DIM
            };
            let resp = ui.interact(rect, ui.make_persistent_id(label), Sense::click());
            resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, label)
            });
            let center = rect.center_top() + egui::vec2(0.0, 18.0);
            if selected || resp.is_pointer_button_down_on() {
                ui.painter().rect_filled(
                    Rect::from_center_size(center, egui::vec2(50.0, 30.0)),
                    16,
                    theme::ACCENT_DIM,
                );
            }
            ui.painter().text(
                center,
                egui::Align2::CENTER_CENTER,
                icon,
                egui::FontId::proportional(23.0),
                color,
            );
            ui.painter().text(
                rect.center_bottom() - egui::vec2(0.0, 11.0),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(11.5),
                color,
            );
            if resp.clicked() {
                self.open_tab(screen);
            }
        }
    }

    /// Desktop sidebar: brand + the same tabs.
    fn ui_sidebar(&mut self, ui: &mut egui::Ui) {
        // All of it fits on a phone on its side too, with less space between.
        let heights = egui::Rangef::new(184.0, 276.0);
        let room = heights.clamp(ui.available_height());
        let space = |least, most| egui::remap(room, heights, least..=most);
        ui.add_space(space(0.0, 8.0));
        ui.horizontal(|ui| {
            ui.set_height(36.0);
            self.brand(ui);
        });
        gap(ui, space(4.0, 20.0));
        let tab = space(34.0, 40.0);
        for (screen, icon, label) in TABS {
            let selected = self.tab() == screen;
            let (text, fill) = if selected {
                (theme::TEXT, theme::BG_ELEV)
            } else {
                (theme::TEXT_DIM, Color32::TRANSPARENT)
            };
            let size = egui::vec2(ui.available_width(), tab);
            let (rect, btn) = ui.allocate_exact_size(size, Sense::click());
            btn.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, label)
            });
            ui.painter().rect_filled(rect, 10, fill);
            let name = format!("{icon}   {label}");
            let name = plain(name, FontId::proportional(14.0), text);
            let name = ui.painter().layout_job(name);
            let place = egui::Align2::LEFT_CENTER;
            let place =
                place.align_size_within_rect(name.size(), rect.with_min_x(rect.left() + 12.0));
            ui.painter().galley(place.min, name, text);
            if btn.clicked() {
                self.open_tab(screen);
            }
            gap(ui, space(0.0, 14.0));
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(space(0.0, 8.0));
            ui.horizontal(|ui| self.app_buttons(ui));
        });
    }

    fn toggle_playback(&mut self) {
        if self.loading_audio {
            return;
        }
        if let Some(p) = self.player.as_ref() {
            if self.playback_error.is_some()
                || p.is_empty()
                || !p
                    .current
                    .as_ref()
                    .is_some_and(|track| self.is_displayed_track(track))
            {
                self.start_current(self.resume_at);
                return;
            }
            p.toggle_pause();
            // Audio focus can still be held by a call. The player's
            // pause state determines the icon and repaint cadence.
            self.playing = true;
            self.sync_media_session(true);
        }
    }

    /// What keeps the song from playing, if anything does.
    fn playback_status(&self, playback: &Playback) -> Option<&'static str> {
        if playback.loading {
            Some("Carregando…")
        } else {
            self.playback_error
        }
    }

    /// Cover, title and artist of the song in the player.
    fn current_song(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback) {
        let track = &playback.track;
        let cover = Rect::from_center_size(
            rect.left_center() + egui::vec2(22.0, 0.0),
            Vec2::splat(44.0),
        );
        self.paint_cover(ui, track.cover.as_deref(), cover, 8, Fit::Whole);
        let text = rect.with_min_x(cover.right() + 11.0);
        let subtitle = self.playback_status(playback).unwrap_or(&track.artist);
        Self::metadata(
            ui,
            text,
            egui::Align::Min,
            plain(&track.title, FontId::proportional(15.0), theme::TEXT),
            1,
            plain(
                subtitle,
                FontId::proportional(12.5),
                Color32::from_white_alpha(190),
            ),
        );
    }

    fn play_button(
        ui: &mut egui::Ui,
        playback: &Playback,
        size: f32,
        fill: Color32,
        color: Color32,
    ) -> bool {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
        response.widget_info(|| {
            let label = if playback.paused { "Tocar" } else { "Pausar" };
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label)
        });
        let radius = size
            * if response.is_pointer_button_down_on() {
                0.47
            } else {
                0.5
            };
        ui.painter().circle_filled(rect.center(), radius, fill);
        if playback.loading {
            egui::Spinner::new()
                .color(color)
                .paint_at(ui, rect.shrink(size * 0.28));
        } else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                if playback.paused {
                    icons::PLAY
                } else {
                    icons::PAUSE
                },
                egui::FontId::proportional(size * 0.5),
                color,
            );
        }
        response.clicked()
    }

    /// Previous, play and next in the middle of `rect`, with a play button of
    /// the given size. An episode can also go a bit back and forward.
    fn transport(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback, size: f32) {
        let step = (size * 0.8).round();
        let is_episode = playback.track.kind == Kind::Episode;
        let (bit, gaps) = if is_episode {
            ((size * 0.7).round(), 4.0)
        } else {
            (0.0, 2.0)
        };
        let buttons = size + 2.0 * (step + bit);
        // They move closer together on the narrowest phones.
        let space = ((rect.width() - buttons) / gaps).min(size * 0.3).floor();
        let row = egui::vec2(buttons + gaps * space, size);
        let ui = &mut ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_center_size(rect.center(), row))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        ui.set_min_height(size);
        if is_episode {
            self.bit_button(ui, playback, bit, false);
            gap(ui, space);
        }
        if Self::icon_button(ui, icons::SKIP_BACK, step, theme::TEXT, "Anterior").clicked() {
            self.prev_track();
        }
        gap(ui, space);
        if Self::play_button(ui, playback, size, theme::TEXT, theme::BG) {
            self.toggle_playback();
        }
        gap(ui, space);
        self.next_button(ui, step);
        if is_episode {
            gap(ui, space);
            self.bit_button(ui, playback, bit, true);
        }
    }

    /// Hear something again, or skip it.
    fn bit_button(&mut self, ui: &mut egui::Ui, playback: &Playback, size: f32, forward: bool) {
        const BIT: Duration = Duration::from_secs(15);
        let (icon, name) = if forward {
            (icons::FORWARD_A_BIT, "Avançar 15 segundos")
        } else {
            (icons::BACK_A_BIT, "Voltar 15 segundos")
        };
        let button = ui.add_enabled_ui(playback.ready, |ui| {
            // Larger than the others, for the number in it.
            let button = Self::icon_button(ui, "", size, theme::TEXT, name);
            for (text, font) in [
                (icon, egui::FontId::proportional(size * 0.68)),
                ("15", theme::bold(size * 0.23)),
            ] {
                let center = egui::Align2::CENTER_CENTER;
                let place = button.rect.center();
                ui.painter().text(place, center, text, font, theme::TEXT);
            }
            button
        });
        if button.inner.clicked() {
            let position = playback.position;
            self.seek(if forward {
                (position + BIT).min(playback.total)
            } else {
                position.saturating_sub(BIT)
            });
        }
    }

    /// A radio finds more songs when it runs out of them, and other queues end.
    fn next_button(&mut self, ui: &mut egui::Ui, size: f32) {
        let next = ui.add_enabled_ui(self.queue.goes_on(), |ui| {
            Self::icon_button(ui, icons::SKIP_FORWARD, size, theme::TEXT, "Próxima")
        });
        if next.inner.clicked() {
            self.next_track();
        }
    }

    /// The song as a line to tap or drag along, with the times below it.
    fn scrubber(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback) {
        let total = playback.total.as_secs_f32();
        let (line, times) = rect.split_top_bottom_at_y(rect.top() + 28.0);
        let progress = self.scrub_bar(ui, line, playback);
        playback.draw_at(ui.ctx(), playback.position.as_secs_f32().floor() + 1.0);
        let rect = times.with_max_y(times.top() + 14.0);
        let dim = Color32::from_white_alpha(190);
        for (align, seconds) in [
            (egui::Align2::LEFT_CENTER, progress * total),
            (egui::Align2::RIGHT_CENTER, total),
        ] {
            let font = egui::FontId::proportional(12.0);
            let time = clock(seconds as u32);
            let time = ui.painter().layout_no_wrap(time, font, dim);
            let place = align.align_size_within_rect(time.size(), rect);
            ui.painter().galley(place.min, time, dim);
        }
        if let Some(status) = self.playback_status(playback) {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                status,
                egui::FontId::proportional(13.0),
                theme::TEXT,
            );
        }
    }

    /// Tappable / draggable progress bar. Returns the fraction it shows, which
    /// is where the finger is during a drag.
    fn scrub_bar(&mut self, ui: &mut egui::Ui, hit: Rect, playback: &Playback) -> f32 {
        // The tap area is much taller than the line, so touch inputs
        // don't have to hit it pixel-perfectly.
        let sense = if playback.ready {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        };
        let resp = ui.interact(hit, ui.make_persistent_id("scrub_bar"), sense);
        resp.widget_info(|| {
            let seconds = playback.position.as_secs_f64();
            egui::WidgetInfo::slider(playback.ready, seconds, "Posição na música")
        });

        // Visual preview follows the pointer during a drag so the
        // bar feels responsive, but the actual seek is only applied
        // on release or a tap. Issuing a seek on every drag frame
        // would rebuild the decoder dozens of times a second and the
        // audio would never catch up. The in-progress drag fraction
        // is cached in `scrub_drag` so `drag_stopped` (where the
        // pointer position is already gone) can still commit it.
        let pointer = resp
            .interact_pointer_pos()
            .map(|pos| ((pos.x - hit.min.x) / hit.width()).clamp(0.0, 1.0));
        let held = resp.dragged() || resp.is_pointer_button_down_on();
        if held && pointer.is_some() {
            self.scrub_drag = pointer;
        }
        let shown = self.scrub_drag.unwrap_or(playback.progress());

        let commit = if resp.clicked() {
            pointer
        } else if resp.drag_stopped() {
            self.scrub_drag
        } else {
            None
        };
        if let Some(target) = commit {
            self.seek(playback.total.mul_f32(target));
        }
        // The track can also end under the finger.
        if !held {
            self.scrub_drag = None;
        }

        let thickness = if held { 6.0 } else { 4.0 };
        let line = Rect::from_center_size(hit.center(), egui::vec2(hit.width(), thickness));
        let knob = egui::pos2(egui::lerp(line.x_range(), shown), line.center().y);
        let painter = ui.painter();
        painter.rect_filled(line, 3, Color32::from_white_alpha(60));
        painter.rect_filled(line.with_max_x(knob.x), 3, theme::TEXT);
        painter.circle_filled(knob, if held { 9.0 } else { 6.0 }, theme::TEXT);
        playback.draw_at_next_point(ui.ctx(), line.width());
        shown
    }

    /// A summary of the song. A tap opens the full player.
    fn ui_mini_player(&mut self, ui: &mut egui::Ui, playback: &Playback) {
        let (card, open) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 60.0),
            Sense::click_and_drag(),
        );
        open.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), "Abrir o player")
        });
        let tint = self
            .load_cover(playback.track.cover.as_deref())
            .map_or(theme::BG_ELEV, |(_, tint)| tint);
        ui.painter().rect_filled(card, 12, tint);
        let line = Rect::from_min_max(
            egui::pos2(card.left() + 10.0, card.bottom() - 2.5),
            egui::pos2(card.right() - 10.0, card.bottom() - 0.5),
        );
        ui.painter()
            .rect_filled(line, 1, Color32::from_white_alpha(50));
        let end = egui::lerp(line.x_range(), playback.progress());
        ui.painter()
            .rect_filled(line.with_max_x(end), 1, theme::TEXT);
        playback.draw_at_next_point(ui.ctx(), line.width());

        let mut controls = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(card.shrink2(egui::vec2(6.0, 0.0)))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        self.next_button(&mut controls, 44.0);
        gap(&mut controls, 0.0);
        let toggle = Self::play_button(
            &mut controls,
            playback,
            44.0,
            Color32::TRANSPARENT,
            theme::TEXT,
        );
        let song = Rect::from_min_max(
            egui::pos2(card.left() + 8.0, card.top()),
            egui::pos2(controls.min_rect().left() - 4.0, card.bottom()),
        );
        self.current_song(ui, song, playback);
        let pulled_up = open.total_drag_delta().is_some_and(|d| d.y < -24.0);
        if toggle {
            self.toggle_playback();
        } else if open.clicked() || pulled_up {
            self.now_playing.open();
        }
    }

    /// Desktop player bar (bottom, full width). Shows metadata, transport,
    /// progress and volume all at once.
    fn ui_player_bar(&mut self, ui: &mut egui::Ui, playback: &Playback) {
        let bar = ui.max_rect();
        let side = bar.width() * 0.3;
        let song = bar.with_max_x(bar.left() + side - 24.0);
        let open = ui.interact(song, ui.make_persistent_id("open"), Sense::click());
        let name = "Abrir o player";
        open.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name));
        let open = with_tooltip(open, || name);
        self.current_song(ui, song, playback);
        if open.clicked() {
            self.now_playing.open();
        }

        let center = bar.shrink2(egui::vec2(side, 0.0));
        let (controls, line) = center.split_top_bottom_at_y(center.top() + 38.0);
        self.transport(ui, controls, playback, 38.0);
        self.scrubber(ui, line, playback);

        let mut right = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(bar.with_min_x(bar.right() - side))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        self.volume(&mut right);
    }

    fn volume(&mut self, ui: &mut egui::Ui) {
        if let Some(p) = self.player.as_mut() {
            let mut volume = p.volume;
            let slider = ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false));
            slider.widget_info(|| {
                egui::WidgetInfo::slider(ui.is_enabled(), f64::from(volume), "Volume")
            });
            p.set_volume(volume);
            // Not at every step on the way there.
            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                self.lib.volume = Some(volume);
                self.store.save(&self.lib);
            }
            ui.label(
                RichText::new(icons::SPEAKER_HIGH)
                    .size(16.0)
                    .color(theme::TEXT_DIM),
            );
        }
    }

    // --- dialogs ------------------------------------------------------

    /// Everything that can be done with a song.
    fn track_menu(&mut self, ctx: &egui::Context, compact: bool) {
        enum Choice<'a> {
            Favorite,
            Download,
            RemoveDownload,
            AddToPlaylist,
            RemoveFromPlaylist(u64),
            PlayNext,
            Heard(bool),
            /// Whoever made it, its album or its podcast.
            Page(&'a PageLink),
            /// By what the catalog knows of the track.
            Maker,
            Album,
        }
        let Some(track) = self.menu.take() else {
            return;
        };
        // An icon, what it does, and to what.
        let mut choices: Vec<(&str, &str, &str, Choice<'_>)> = Vec::new();
        let mut add = |icon, label, choice| choices.push((icon, label, "", choice));
        if self.lib.is_favorite(track.id) {
            add(
                icons::HEART_FILLED,
                "Remover das favoritas",
                Choice::Favorite,
            );
        } else {
            add(icons::HEART_STRAIGHT, "Favoritar", Choice::Favorite);
        }
        if self
            .displayed_track()
            .is_some_and(|current| current.id != track.id)
        {
            add(icons::PLAY_NEXT, "Tocar a seguir", Choice::PlayNext);
        }
        add(
            icons::LIST_PLUS,
            "Adicionar à playlist",
            Choice::AddToPlaylist,
        );
        if let Screen::Playlist(id) = self.screen
            && !self.now_playing.is_open()
        {
            let choice = Choice::RemoveFromPlaylist(id);
            add(icons::TRASH, "Remover desta playlist", choice);
        }
        if self.lib.local_path(track.id).is_some() {
            add(
                icons::DOWNLOADED,
                "Remover download",
                Choice::RemoveDownload,
            );
        } else if self.downloading.contains(&track.id) {
            add(icons::DOWNLOAD_SIMPLE, "Baixando…", Choice::Download);
        } else {
            add(icons::DOWNLOAD_SIMPLE, "Baixar", Choice::Download);
        }
        if track.kind == Kind::Episode {
            // One that plays again is not over.
            if self.heard.contains(&track.id) && self.begun(track.id).is_none() {
                add(
                    icons::CIRCLE,
                    "Marcar como não ouvido",
                    Choice::Heard(false),
                );
            } else {
                add(icons::CHECK, "Marcar como ouvido", Choice::Heard(true));
            }
        }
        let mut lead = |icon, name, choice| choices.push((icon, "Ver ", name, choice));
        for page in &track.pages {
            let icon = match page.kind {
                PageKind::Artist | PageKind::Channel => icons::ARTIST,
                PageKind::Podcast => icons::PODCAST,
                PageKind::Album | PageKind::Playlist | PageKind::List => icons::ALBUM,
            };
            lead(icon, &page.name, Choice::Page(page));
        }
        // Songs from the catalog do not know any page of YouTube Music.
        if track.pages.is_empty() {
            if !track.artist.is_empty() {
                lead(icons::ARTIST, &track.artist, Choice::Maker);
            }
            if track.album_id != 0 && !track.album.is_empty() {
                lead(icons::ALBUM, &track.album, Choice::Album);
            }
        }

        let id = egui::Id::unique("track_menu");
        let mut area = egui::Modal::default_area(id);
        let mut frame = Frame::new()
            .fill(theme::BG_PANEL)
            .corner_radius(18)
            .inner_margin(16);
        let mut width = 340.0;
        let insets = insets(ctx);
        let screen = ctx.viewport_rect() - insets;
        if compact {
            // At the bottom, where the thumb is.
            area = area.anchor(egui::Align2::LEFT_BOTTOM, Vec2::ZERO);
            width = ctx.viewport_rect().width() - 32.0;
            frame.corner_radius = CornerRadius {
                nw: 18,
                ne: 18,
                sw: 0,
                se: 0,
            };
            frame.inner_margin.bottom += insets.bottom;
        }
        let modal = egui::Modal::new(id)
            .area(area)
            .frame(frame)
            .backdrop_color(BACKDROP)
            .show(ctx, |ui| {
                ui.set_width(width);
                let (song, _) = ui.allocate_exact_size(egui::vec2(width, 52.0), Sense::hover());
                let cover = Rect::from_min_size(song.min, Vec2::splat(46.0));
                self.paint_cover(ui, track.cover.as_deref(), cover, 8, Fit::Whole);
                let text = cover
                    .with_min_x(cover.right() + 11.0)
                    .with_max_x(song.right());
                Self::metadata(
                    ui,
                    text,
                    egui::Align::Min,
                    plain(&track.title, FontId::proportional(15.0), theme::TEXT),
                    1,
                    plain(&track.artist, FontId::proportional(12.5), theme::TEXT_DIM),
                );
                gap(ui, 6.0);
                let row = |ui: &mut egui::Ui, icon: &str, label: String| {
                    let (row, response) =
                        ui.allocate_exact_size(egui::vec2(width, 48.0), Sense::click());
                    gap(ui, 0.0);
                    let text = row.with_min_x(row.left() + 57.0);
                    let label = plain(label, FontId::proportional(15.5), theme::TEXT);
                    let label = one_line(ui, label, text.width());
                    response.widget_info(|| {
                        let label = label.text();
                        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label)
                    });
                    if response.hovered() || response.is_pointer_button_down_on() {
                        ui.painter().rect_filled(row, 10, theme::BG_ELEV);
                    }
                    ui.painter().text(
                        row.left_center() + egui::vec2(23.0, 0.0),
                        egui::Align2::CENTER_CENTER,
                        icon,
                        egui::FontId::proportional(23.0),
                        theme::TEXT_DIM,
                    );
                    let place = egui::Align2::LEFT_CENTER;
                    let place = place.align_size_within_rect(label.size(), text);
                    Self::label(ui, row, place, label);
                    response.clicked()
                };
                let mut chosen = None;
                // A phone held sideways is not high enough for all of them.
                theme::short_list(screen.height() - 110.0).show(ui, |ui| {
                    for (i, (icon, label, name, _)) in choices.iter().enumerate() {
                        if row(ui, icon, [*label, *name].concat()) {
                            chosen = Some(i);
                        }
                    }
                });
                chosen
            });
        settle_dialog(ctx, id, modal.response.rect.size());
        let chosen = modal.inner.map(|i| choices.swap_remove(i).3);
        match chosen {
            Some(Choice::Favorite) => self.toggle_favorite(&track),
            Some(Choice::Download) => self.download(track),
            Some(Choice::RemoveDownload) => self.remove_download(track.id),
            Some(Choice::AddToPlaylist) => self.add_target = Some(track),
            Some(Choice::RemoveFromPlaylist(id)) => {
                self.lib.remove_from_playlist(id, track.id);
                self.store.save(&self.lib);
                self.notify("Removida da playlist.");
            }
            Some(Choice::PlayNext) => self.play_next(track),
            Some(Choice::Heard(heard)) => self.engine.set_heard(track.id, heard),
            Some(Choice::Page(page)) => {
                self.open(Link::Page(page.clone()), page.name.clone());
            }
            Some(Choice::Maker) => {
                let name = track.artist.clone();
                self.open(Link::Maker(track), name);
            }
            Some(Choice::Album) => {
                self.open(Link::Album(track.album_id), track.album.clone());
            }
            None if modal.should_close() => {}
            None => self.menu = Some(track),
        }
    }

    /// A dialog above everything else. `false` once the user dismisses it.
    fn dialog(
        ctx: &egui::Context,
        title: &str,
        place: egui::Align2,
        contents: impl FnOnce(&mut egui::Ui, f32),
    ) -> bool {
        let width = (ctx.viewport_rect().width() - 64.0).clamp(200.0, 360.0);
        let id = egui::Id::unique(title);
        let mut area = egui::Modal::default_area(id);
        if place == egui::Align2::CENTER_TOP {
            let top = f32::from(insets(ctx).top) + 24.0;
            area = area.anchor(place, egui::vec2(0.0, top));
        }
        let modal = egui::Modal::new(id)
            .area(area)
            .frame(
                Frame::new()
                    .fill(theme::BG_PANEL)
                    .corner_radius(18)
                    .inner_margin(16),
            )
            .backdrop_color(BACKDROP)
            .show(ctx, |ui| {
                ui.set_width(width);
                let row = egui::Layout::left_to_right(egui::Align::Center);
                let close = ui
                    .allocate_ui_with_layout(egui::vec2(width, 40.0), row, |ui| {
                        ui.label(RichText::new(title).font(theme::bold(18.0)));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            Self::icon_button(ui, icons::X, 40.0, theme::TEXT_DIM, "Fechar")
                                .clicked()
                        })
                        .inner
                    })
                    .inner;
                contents(ui, width);
                close
            });
        settle_dialog(ctx, id, modal.response.rect.size());
        !modal.inner && !modal.should_close()
    }

    fn add_to_playlist_modal(&mut self, ctx: &egui::Context) {
        let Some(track) = self.add_target.take() else {
            return;
        };
        let mut selected = None;
        // An on-screen keyboard covers the lower half. The field to type in has
        // to stay above it, however many playlists there are.
        let place = egui::Align2::CENTER_TOP;
        let open = Self::dialog(ctx, "Adicionar à playlist", place, |ui, width| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}  ·  {}", track.title, track.artist))
                        .size(14.0)
                        .color(theme::TEXT_DIM),
                )
                .truncate(),
            );
            ui.add_space(4.0);
            selected = self.new_playlist(ui);
            theme::short_list(ctx.viewport_rect().height() * 0.35).show(ui, |ui| {
                for list in &self.lib.playlists {
                    let label =
                        RichText::new(format!("{}   {}", icons::PLAYLIST, list.name)).size(14.0);
                    if ui
                        .add_sized(
                            [width, 42.0],
                            egui::Button::new(label).truncate().fill(theme::BG_ELEV),
                        )
                        .clicked()
                    {
                        selected = Some(list.id);
                    }
                }
            });
        });
        if let Some(id) = selected {
            let added = self.lib.add_to_playlist(id, &track);
            self.store.save(&self.lib);
            self.notify(if added {
                "Adicionada à playlist."
            } else {
                "Já está nessa playlist."
            });
        } else if open {
            self.add_target = Some(track);
        }
    }

    /// Enabling the tunnel registers a device with a third party and accepts
    /// its terms, so it only happens on an explicit tap.
    fn tunnel_modal(&mut self, ctx: &egui::Context) {
        if self.tunnel_dialog == TunnelDialog::Closed {
            return;
        }
        let connecting = self.tunnel_dialog == TunnelDialog::Connecting;
        let enabled = self.lib.tunnel.is_some();
        // The dialog may have appeared under a finger aimed at a song, and the
        // button accepts terms.
        let unread = self
            .tunnel_offered
            .and_then(|t| Duration::from_secs(1).checked_sub(t.elapsed()));
        if let Some(rest) = unread {
            ctx.request_repaint_after(rest);
        }
        let mut confirmed = false;
        let place = egui::Align2::CENTER_CENTER;
        let open = Self::dialog(ctx, "Túnel do YouTube", place, |ui, width| {
            let text = |text: &str| {
                egui::Label::new(RichText::new(text).size(14.0).color(theme::TEXT_DIM)).wrap()
            };
            if enabled {
                ui.add(text(
                    "Ativado. Quando o YouTube bloqueia a rede em uso, a busca e o \
                         áudio passam pelo Cloudflare WARP.",
                ));
                ui.add_space(4.0);
                ui.add(text("Ao desativar, o registro deste aparelho é apagado."));
            } else {
                ui.add(text(
                    "O YouTube bloqueia algumas redes Wi-Fi. O túnel registra este \
                         aparelho no Cloudflare WARP, gratuito e sem conta, e faz a busca e \
                         o áudio passarem por ele quando a rede em uso está bloqueada.",
                ));
                ui.add_space(4.0);
                ui.add(text(
                    "Só o que o app pede ao YouTube usa o túnel. A Cloudflare vê seu \
                         endereço IP, mas não o que você busca ou ouve.",
                ));
                ui.add_space(4.0);
                ui.hyperlink_to(
                    RichText::new("Ao ativar, você aceita os termos da Cloudflare")
                        .size(14.0)
                        .color(theme::ACCENT)
                        .underline(),
                    crate::tunnel::WARP_TERMS,
                );
            }
            ui.add_space(8.0);
            let label = match (connecting, enabled) {
                (true, _) => "Ativando…",
                (false, true) => "Desativar",
                (false, false) => "Ativar túnel",
            };
            let button = egui::Button::new(
                RichText::new(label)
                    .font(theme::bold(15.0))
                    .color(theme::BG),
            )
            .fill(theme::ACCENT);
            confirmed = ui
                .add_enabled_ui(!connecting && unread.is_none(), |ui| {
                    ui.add_sized([width, 44.0], button)
                })
                .inner
                .clicked();
        });
        if !confirmed {
            if !open && unread.is_none() {
                self.tunnel_dialog = TunnelDialog::Closed;
            }
        } else if let Some(profile) = self.lib.tunnel.take() {
            self.store.save(&self.lib);
            self.engine.disable_tunnel(profile);
            self.tunnel_dialog = TunnelDialog::Closed;
            self.notify("Túnel desativado.");
        } else {
            self.tunnel_dialog = TunnelDialog::Connecting;
            self.engine.enable_tunnel();
        }
    }
}

// --- helpers -----------------------------------------------------------

/// Whether a request never got as far as the server.
fn is_offline(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .any(|e| e.is_connect() || e.is_timeout())
}

/// Explain a widget while the pointer rests on it. Most of the time nobody
/// looks, and egui would still copy the text in every frame.
fn with_tooltip<T: Into<egui::WidgetText>>(
    widget: egui::Response,
    text: impl FnOnce() -> T,
) -> egui::Response {
    if widget.hovered() || widget.is_tooltip_open() {
        widget.on_hover_text(text())
    } else {
        widget
    }
}

/// The next widget comes after this space, and not after the usual one. A `Ui`
/// that changes its spacing copies the whole style, in every frame.
fn gap(ui: &mut egui::Ui, space: f32) {
    let usual = ui.spacing().item_spacing;
    let is_row = ui.layout().is_horizontal();
    ui.add_space(space - if is_row { usual.x } else { usual.y });
}

/// Text in one font and one colour, on the same height as in the labels and
/// buttons of egui.
fn plain(text: impl Into<String>, font: FontId, color: Color32) -> LayoutJob {
    let mut format = TextFormat::simple(font, color);
    format.valign = egui::Align::Center;
    LayoutJob::simple_format(text.into(), format)
}

/// As much of the text as fits.
fn one_line(ui: &egui::Ui, mut text: LayoutJob, width: f32) -> Arc<egui::Galley> {
    text.wrap = TextWrapping::truncate_at_width(width);
    ui.painter().layout_job(text)
}

fn track_count(count: usize) -> String {
    if count == 1 {
        "1 música".into()
    } else {
        format!("{count} músicas")
    }
}

/// Ask for artwork once, and return its texture and main colour if they are
/// here.
fn load_cover<'a>(
    covers: &'a mut Covers,
    engine: &Engine,
    this_frame: u64,
    url: &str,
) -> Option<(&'a egui::TextureHandle, Color32)> {
    if url.is_empty() {
        return None;
    }
    if !covers.contains_key(url) {
        let url = Arc::from(url);
        covers.insert(Arc::clone(&url), (CoverState::Loading, 0));
        engine.fetch_cover(url);
    }
    let (state, frame) = covers.get_mut(url)?;
    *frame = this_frame;
    match state {
        CoverState::Ready(artwork) => Some((&artwork.texture, artwork.tint)),
        CoverState::Loading | CoverState::Failed => None,
    }
}

/// Artwork in its place, or a mark as long as it is not here. What it leaves
/// free of the place gets its main colour.
fn paint_picture(
    ui: &egui::Ui,
    artwork: Option<(&egui::TextureHandle, Color32)>,
    mut place: Rect,
    mut radius: u8,
    fit: Fit,
) {
    let Some((texture, tint)) = artwork else {
        ui.painter().rect_filled(place, radius, theme::BG_ELEV);
        ui.painter().text(
            place.center(),
            egui::Align2::CENTER_CENTER,
            icons::MUSIC_NOTES,
            egui::FontId::proportional((place.size().min_elem() * 0.35).max(14.0)),
            theme::TEXT_FAINT,
        );
        return;
    };
    let size = texture.size_vec2();
    let picture = size * fit.zoom(size, place.size());
    let free = ((place.size() - picture) / 2.0).max_elem();
    // Less than a pixel is only a matter of rounding.
    if free * ui.pixels_per_point() >= 1.0 {
        ui.painter().rect_filled(place, radius, tint);
        place = Rect::from_center_size(place.center(), picture);
        // Its corners stay within those of the place.
        radius = (f32::from(radius) - free).max(0.0) as u8;
    }
    let part = place.size() / (size * Fit::Fill.zoom(size, place.size()));
    egui::Image::new((texture.id(), place.size()))
        .uv(Rect::from_center_size(egui::pos2(0.5, 0.5), part))
        .corner_radius(radius)
        .paint_at(ui, place);
}

/// Android safe-area insets in **logical points**.
///
/// Edge-to-edge is mandatory on Android 15+, so without padding our bottom
/// nav gets overlaid by the system gesture / 3-button bar and the status
/// bar eats into the app bar. We pull the current window `content_rect`
/// from `AndroidApp` (set up in `lib::android_main`), diff it against the
/// full-screen pixel rect, and convert to points — which is exactly what
/// WindowInsets would give us on the Java side.
///
/// If the handle hasn't been captured yet (very first frame) or returns a
/// degenerate rect, we fall back to defaults sized for a 3-button nav bar.
/// All insets are zero on desktop.
#[cfg(target_os = "android")]
fn insets(ctx: &egui::Context) -> egui::Margin {
    const FALLBACK_TOP: f32 = 28.0;
    const FALLBACK_BOTTOM: f32 = 48.0;
    // Status bars take 24 to 40dp, and the three buttons 48dp. In landscape,
    // these can be on either side. A title bar would count as well, so the
    // theme in `res/values/styles.xml` has none.
    const MAX: f32 = 72.0;

    let Some(app) = crate::ANDROID_APP.get() else {
        return egui::Margin {
            top: FALLBACK_TOP as i8,
            bottom: FALLBACK_BOTTOM as i8,
            ..egui::Margin::ZERO
        };
    };
    let rect = app.content_rect();
    let ppp = ctx.pixels_per_point().max(0.001);
    // `content_rect` is in physical pixels; the viewport is in logical
    // points, so bring them into the same unit. If the viewport
    // already excludes the system bars (which happens in some
    // winit/android-activity versions), the diff below will be ~0 and the
    // fallback max() clamps kick in — we never go below sensible minimums.
    let screen = ctx.viewport_rect().size() * ppp;
    let left = rect.left as f32 / ppp;
    let right = (screen.x - rect.right as f32) / ppp;
    let top = rect.top as f32 / ppp;
    let bottom = (screen.y - rect.bottom as f32) / ppp;
    egui::Margin {
        left: left.clamp(0.0, MAX) as i8,
        right: right.clamp(0.0, MAX) as i8,
        top: top.clamp(FALLBACK_TOP * 0.5, MAX) as i8,
        bottom: bottom.clamp(FALLBACK_BOTTOM * 0.5, MAX) as i8,
    }
}

#[cfg(not(target_os = "android"))]
fn insets(_ctx: &egui::Context) -> egui::Margin {
    egui::Margin::ZERO
}

/// egui places a dialog by the size that it had when it was last drawn. If it
/// has another one now, such as a menu with more entries, draw it again.
fn settle_dialog(ctx: &egui::Context, id: egui::Id, size: Vec2) {
    let last = ctx.data_mut(|data| {
        let last = data.get_temp(id);
        data.insert_temp(id, size);
        last
    });
    if last != Some(size) {
        ctx.request_discard("a dialog has another size");
        ctx.request_repaint();
    }
}

// --- eframe entry point -----------------------------------------------

impl eframe::App for EsoundApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Apply transport commands from the Android media session
        // (lock screen / notification buttons) first so the rest of
        // the frame sees the updated state.
        self.queue = self.engine.queue();
        self.drain_media_events();
        self.handle_events(&ctx);

        if self.playing
            && !self.loading_audio
            && let Some(player) = self.player.as_ref()
            && player.is_empty()
        {
            // The player goes on to the next song by itself.
            self.playing = false;
            if player.stream_failed() {
                self.resume_at = player.position();
                self.playback_error = Some("Áudio interrompido");
                self.notify("O áudio foi interrompido. Toque em reproduzir para tentar de novo.");
            }
        }
        if self.playing && self.player.as_ref().is_some_and(|p| !p.is_paused()) {
            // Whatever moves with the song asks for its own next frame. This
            // one is for what comes unannounced, like a stream that stalls.
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        // Keep the system media session in sync.
        self.sync_media_session(false);

        self.draw(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.engine.shared().keep_place();
    }
}

impl EsoundApp {
    /// Android's back button closes the keyboard without a word to the app, and
    /// the field would go on looking as if somebody typed in it.
    fn follow_keyboard(&mut self, ctx: &egui::Context, open: bool) {
        // Android may close the keyboard only to open it again at once.
        const GONE: f64 = 0.15;
        let now = ctx.input(|i| i.time);
        self.keyboard = match self.keyboard {
            _ if !ctx.text_edit_focused() => Keyboard::Unseen,
            _ if open => Keyboard::Open,
            Keyboard::Unseen => Keyboard::Unseen,
            Keyboard::ClosedAt(time) if now >= time + GONE => {
                ctx.memory_mut(|m| m.stop_text_input());
                Keyboard::Unseen
            }
            Keyboard::Open => Keyboard::ClosedAt(now),
            closed @ Keyboard::ClosedAt(_) => closed,
        };
        if let Keyboard::ClosedAt(time) = self.keyboard {
            ctx.request_repaint_after_secs((time + GONE - now) as f32);
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        self.frame += 1;
        let ctx = ui.ctx().clone();
        // Two layouts, one decision: anything narrower than 640 logical
        // points goes mobile. That covers every phone portrait and leaves
        // tablets + desktop on the sidebar layout.
        let screen = ui.max_rect();
        let wide = screen.width() >= WIDE;
        #[cfg(not(test))]
        let keyboard = crate::media_session::keyboard_open();
        #[cfg(test)]
        let keyboard = self.fake_keyboard;
        self.follow_keyboard(&ctx, keyboard);
        #[cfg(not(target_os = "android"))]
        self.handle_full_screen(&ctx);
        self.handle_back(&ctx, wide);
        self.follow_episodes();

        let playback = self.playback();
        self.now_playing.animate(&ctx, screen.height());
        if !self.now_playing.covers_all() {
            let action = if wide {
                self.render_desktop(ui, playback.as_ref())
            } else {
                self.render_mobile(ui, playback.as_ref())
            };
            self.apply_action(action);
        }
        if let Some(playback) = &playback {
            self.ui_now_playing(ui, playback, screen);
        }

        self.track_menu(&ctx, !wide);
        self.add_to_playlist_modal(&ctx);
        self.tunnel_modal(&ctx);
        self.toast(&ctx, wide, playback.is_some());
    }

    /// F11 takes the whole screen or gives it back, as in a browser. The next
    /// start is like this.
    #[cfg(not(target_os = "android"))]
    fn handle_full_screen(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F11)) {
            let full = ctx.input(|i| i.viewport().fullscreen) == Some(true);
            self.set_full_screen(ctx, !full);
        }
    }

    fn set_full_screen(&mut self, ctx: &egui::Context, full: bool) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(full));
        if self.lib.full_screen != full {
            self.lib.full_screen = full;
            self.store.save(&self.lib);
        }
    }

    /// Android's back button closes one thing at a time and then leaves the
    /// app playing in the background. Escape only closes what is open, and
    /// then brings back the frame of the window.
    fn handle_back(&mut self, ctx: &egui::Context, wide: bool) {
        let (back, escape) = ctx.input_mut(|i| {
            let mut pressed = |key| i.consume_key(egui::Modifiers::NONE, key);
            (pressed(egui::Key::BrowserBack), pressed(egui::Key::Escape))
        });
        // The key only comes here if there is no on-screen keyboard to close.
        if back && ctx.text_edit_focused() {
            ctx.memory_mut(|m| m.stop_text_input());
            return;
        }
        if !(back || escape) || self.dismiss(wide) {
            return;
        }
        if !back {
            if self.lib.full_screen {
                self.set_full_screen(ctx, false);
            }
        } else if !self.go_back() {
            crate::media_session::move_to_background();
        }
    }

    /// One line about what just happened. Taps go through to what is below.
    fn toast(&mut self, ctx: &egui::Context, wide: bool, playing: bool) {
        let Some((text, until)) = &self.notice else {
            return;
        };
        let Some(rest) = until.checked_duration_since(Instant::now()) else {
            self.notice = None;
            return;
        };
        ctx.request_repaint_after(rest);
        let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("toast"));
        let painter = ctx.layer_painter(layer);
        let screen = ctx.viewport_rect() - insets(ctx);
        let text = painter.layout(
            text.to_string(),
            egui::FontId::proportional(14.0),
            theme::BG,
            (screen.width() - 64.0).min(420.0),
        );
        let size = text.size() + egui::vec2(32.0, 20.0);
        let top = if self.now_playing.is_open() {
            screen.top() + 56.0
        } else {
            let bars = match (wide, playing) {
                (false, true) => NAV_HEIGHT + MINI_HEIGHT,
                (false, false) => NAV_HEIGHT,
                (true, true) => BAR_HEIGHT,
                (true, false) => 0.0,
            };
            screen.bottom() - bars - 10.0 - size.y
        };
        let rect = Rect::from_min_size(egui::pos2(screen.center().x - size.x / 2.0, top), size);
        painter.rect_filled(rect, 10, theme::TEXT);
        painter.galley(rect.min + egui::vec2(16.0, 10.0), text, theme::BG);
    }

    fn render_mobile(&mut self, ui: &mut egui::Ui, playback: Option<&Playback>) -> Option<Action> {
        let insets = insets(ui.ctx());
        let margin = |side: i8, top: i8, bottom: i8| egui::Margin {
            left: side + insets.left,
            right: side + insets.right,
            top,
            bottom,
        };
        let plain = Frame::new().fill(theme::BG);

        // The top bar also owns the status-bar area, so there's no
        // visible gap between the system clock / icons and our title. The
        // top inset becomes the panel's own top padding — the content
        // still sits at a consistent height below the status bar whether
        // the OS reports 24pt or 48pt of top inset.
        egui::Panel::top("top_bar")
            .frame(plain.inner_margin(margin(16, insets.top + 6, 6)))
            .exact_size(56.0 + f32::from(insets.top))
            .resizable(false)
            .show(ui, |ui| self.ui_top_bar(ui));

        // Bottom nav sits at the very bottom, mini player sits above it when
        // there's a current track. The bottom inset is applied as the
        // panel's inner-margin bottom so the nav content itself stays a
        // fixed 64pt tall but is padded away from the system gesture bar.
        egui::Panel::bottom("bottom_nav")
            .frame(
                Frame::new()
                    .fill(theme::BG_PANEL)
                    .inner_margin(margin(0, 4, 4 + insets.bottom)),
            )
            .exact_size(NAV_HEIGHT + f32::from(insets.bottom))
            .resizable(false)
            .show(ui, |ui| self.ui_bottom_nav(ui));

        if let Some(playback) = playback {
            egui::Panel::bottom("mini_player")
                .frame(plain.inner_margin(margin(8, 2, 6)))
                .exact_size(MINI_HEIGHT)
                .resizable(false)
                .show(ui, |ui| self.ui_mini_player(ui, playback));
        }

        egui::CentralPanel::default()
            .frame(plain.inner_margin(margin(page_margin(true), 8, 0)))
            .show(ui, |ui| self.render_screen(ui, true))
            .inner
    }

    fn render_desktop(&mut self, ui: &mut egui::Ui, playback: Option<&Playback>) -> Option<Action> {
        // An Android tablet, or a phone on its side.
        let insets = insets(ui.ctx());
        let bottom = if playback.is_some() { 0 } else { insets.bottom };
        let panel = Frame::new().fill(theme::BG_PANEL);
        if let Some(playback) = playback {
            let margin = egui::Margin {
                top: 8,
                ..insets + egui::Margin::symmetric(16, 8)
            };
            egui::Panel::bottom("player_bar")
                .resizable(false)
                .exact_size(BAR_HEIGHT + f32::from(insets.bottom))
                .frame(panel.inner_margin(margin))
                .show(ui, |ui| self.ui_player_bar(ui, playback));
        }

        egui::Panel::left("sidebar")
            .resizable(false)
            .exact_size(200.0 + f32::from(insets.left))
            .frame(panel.inner_margin(egui::Margin {
                left: 12 + insets.left,
                right: 12,
                top: 12 + insets.top,
                bottom,
            }))
            .show(ui, |ui| self.ui_sidebar(ui));

        let content = Frame::new().fill(theme::BG).inner_margin(egui::Margin {
            left: page_margin(false),
            right: page_margin(false) + insets.right,
            top: 12 + insets.top,
            bottom,
        });
        egui::CentralPanel::default()
            .frame(content)
            .show(ui, |ui| {
                // The sidebar already shows the brand.
                if self.screen != Screen::Home {
                    self.ui_top_bar(ui);
                }
                self.render_screen(ui, false)
            })
            .inner
    }
}
