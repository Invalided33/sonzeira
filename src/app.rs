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
//! [`now_playing`].
//!
//! Icons are Phosphor glyphs rendered as inline codepoints — see
//! [`crate::icons`] and [`crate::theme::apply`]. There are **no emoji
//! characters** anywhere in the UI code; everything that looks like a
//! control (play, pause, heart, download, etc.) resolves through the icon
//! font.

mod filter;
mod now_playing;
#[cfg(test)]
mod tests;

use crate::cover::Cover;
use crate::engine::{Engine, Event};
use crate::icons;
use crate::models::*;
use crate::player::Player;
use crate::storage::{Library, Store};
use crate::theme;
use crate::updater::Update;
use egui::{Color32, CornerRadius, Frame, Rect, RichText, Sense, Stroke, Vec2};
use filter::Filter;
use now_playing::{LyricsState, NowPlaying};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Windows from this width on use the desktop layout.
const WIDE: f32 = 640.0;

const NAV_HEIGHT: f32 = 64.0;
const MINI_HEIGHT: f32 = 68.0;
/// The player at the bottom of the desktop layout.
const BAR_HEIGHT: f32 = 96.0;

/// Darkens the page behind a dialog.
const BACKDROP: Color32 = Color32::from_black_alpha(150);

// --- state --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Hash)]
enum Screen {
    Home,
    Search,
    Library,
    Playlist(u64),
    Album(u64),
    Artist(u64),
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchTab {
    Tracks,
    Videos,
    Artists,
    Albums,
}

enum CoverState {
    Loading,
    /// The artwork and its main colour, see [`crate::cover::tint`].
    Ready(egui::TextureHandle, Color32),
    Failed,
}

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
#[derive(Clone)]
enum UpdateState {
    /// Up to date, as far as anybody knows.
    Idle,
    Checking,
    Available(Update),
    /// Kept for another try if the installer never answers.
    Installing(Update, f32),
}

/// Action bubbled up from a widget so we can mutate `self` after the list
/// borrow ends (keeps the borrow checker happy during iteration).
enum Action {
    Play(Vec<SavedTrack>, usize),
    Menu(SavedTrack),
    OpenAlbum(u64),
    OpenArtist(ArtistCard),
}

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
    track: SavedTrack,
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
    home_chart: Vec<SavedTrack>,
    home_releases: Vec<AlbumCard>,
    home_loaded: bool,
    search_query: String,
    search_results: SearchResults,
    search_tab: SearchTab,
    submitted_query: String,
    searching: bool,
    album: Option<AlbumDetail>,
    artist: Option<(ArtistCard, Vec<SavedTrack>)>,

    icon: egui::TextureHandle,
    /// By link, with the last frame that needed each.
    covers: HashMap<String, (CoverState, u64)>,
    frame: u64,
    /// Raw cover bytes kept alongside the decoded egui texture so we
    /// can also hand them to Android's `BitmapFactory` for the
    /// lock-screen / notification album art. Only populated on
    /// Android (desktop pays an empty map).
    #[cfg(target_os = "android")]
    cover_bytes: HashMap<String, bytes::Bytes>,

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
    /// When the tunnel dialog opened by itself. It does so only once, and stays
    /// available in Biblioteca.
    tunnel_offered: Option<Instant>,

    /// The song whose menu is open.
    menu: Option<SavedTrack>,
    keyboard: Keyboard,
    /// What to look for in the songs of the open library tab.
    filter: Filter,
    // playlist editing / modal
    new_playlist_name: String,
    add_target: Option<SavedTrack>,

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
        let next = engine.handle();
        let finished = move || {
            next.media_next();
        };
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
        let eng_next = engine.handle();
        let eng_prev = engine.handle();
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

        engine.load_home();
        engine.check_update();

        Self::with(&cc.egui_ctx, engine, store, player)
    }

    fn with(ctx: &egui::Context, engine: Engine, store: Store, mut player: Option<Player>) -> Self {
        let lib = store.load();
        if let (Some(player), Some(volume)) = (&mut player, lib.volume) {
            player.set_volume(volume);
        }
        engine.set_downloads(&lib.downloads);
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
            home_chart: Vec::new(),
            home_releases: Vec::new(),
            home_loaded: false,
            search_query: String::new(),
            search_results: SearchResults::default(),
            search_tab: SearchTab::Tracks,
            submitted_query: String::new(),
            searching: false,
            album: None,
            artist: None,
            icon: ctx.load_texture("icon", icon, smooth),
            covers: HashMap::new(),
            frame: 0,
            #[cfg(target_os = "android")]
            cover_bytes: HashMap::new(),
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
        let snap = crate::media_session::Snapshot::from_track(track, position, playing);
        // Attach raw cover bytes when we have them cached locally
        // (populated by the `Event::Cover` handler, Android only).
        #[cfg(target_os = "android")]
        let snap = {
            let bytes = track
                .cover
                .as_ref()
                .and_then(|url| self.cover_bytes.get(url))
                .cloned();
            let mut snap = snap.with_cover(bytes);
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
                Event::Home { chart, releases } => {
                    self.home_chart = chart;
                    self.home_releases = releases;
                    self.home_loaded = true;
                }
                Event::Search(query, result) if query == self.submitted_query => {
                    self.searching = false;
                    let Some(result) = result else {
                        // The words stay in the field for another try.
                        self.submitted_query.clear();
                        self.notify("Não foi possível buscar. Confira a conexão.");
                        continue;
                    };
                    self.search_results = result;
                    self.search_tab = if !self.search_results.tracks.is_empty() {
                        SearchTab::Tracks
                    } else if !self.search_results.artists.is_empty() {
                        SearchTab::Artists
                    } else if !self.search_results.albums.is_empty() {
                        SearchTab::Albums
                    } else {
                        SearchTab::Videos
                    };
                }
                Event::Search(..) => {} // Cleared or superseded by another query.
                // The user may have left the page before it loaded.
                Event::Album(a) if self.screen == Screen::Album(a.card.id) => self.album = Some(a),
                Event::Album(_) => {}
                Event::ArtistTop { artist, tracks } => {
                    if self.screen == Screen::Artist(artist.id) {
                        self.artist = Some((artist, tracks));
                    }
                }
                Event::PageFailed(id) => {
                    if self.screen == Screen::Album(id) || self.screen == Screen::Artist(id) {
                        self.go_back();
                        self.notify("Não foi possível abrir. Confira a conexão.");
                    }
                }
                Event::Cover(url, cover) => self.install_cover(ctx, url, cover),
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
                Event::Downloaded(track, path) => {
                    self.downloading.remove(&track.id);
                    self.engine.update_download(track.id, &path);
                    self.lib.mark_downloaded(track, &path);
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
                        Ok(Some(update)) if asked => self.install_update(update),
                        Ok(Some(update)) => self.update = UpdateState::Available(update),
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
                        self.update = UpdateState::Available(update.clone());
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

    fn install_cover(&mut self, ctx: &egui::Context, url: String, cover: Option<Cover>) {
        let Some((state, _)) = self.covers.get_mut(&url) else {
            return;
        };
        #[cfg(target_os = "android")]
        if let Some(cover) = &cover {
            self.cover_bytes.insert(url.clone(), cover.bytes.clone());
        }
        *state = cover.map_or(CoverState::Failed, |cover| {
            let texture = ctx.load_texture(&url, cover.image, egui::TextureOptions::default());
            CoverState::Ready(texture, cover.tint)
        });
        self.forget_covers();
        let track = self.player.as_ref().and_then(|p| p.current.as_ref());
        if track.is_some_and(|track| track.cover.as_ref() == Some(&url)) {
            // The lock screen shows it as well.
            self.sync_media_session(true);
        }
    }

    /// Make room, starting with the covers that were out of sight the longest.
    /// They arrive again when needed. Those of the last frame stay, even if a
    /// very large screen has more of them than that.
    fn forget_covers(&mut self) {
        let size = |state: &CoverState| match state {
            CoverState::Ready(texture, _) => texture.byte_size(),
            _ => 0,
        };
        let mut total: usize = self.covers.values().map(|(state, _)| size(state)).sum();
        while total > COVER_MEMORY {
            let hidden = self
                .covers
                .iter()
                .filter(|(_, (_, frame))| *frame < self.frame);
            let hidden = hidden.filter(|(_, (state, _))| size(state) > 0);
            let oldest = hidden.min_by_key(|(_, (_, frame))| *frame);
            let Some((url, (state, _))) = oldest.map(|(url, cover)| (url.clone(), cover)) else {
                return;
            };
            total -= size(state);
            self.covers.remove(&url);
            #[cfg(target_os = "android")]
            self.cover_bytes.remove(&url);
        }
    }

    /// Why a song has no audio. Offers the tunnel where that is the cure.
    fn explain(&mut self, error: &anyhow::Error) -> &'static str {
        use crate::youtube::AudioUnavailable;
        let reason = error.downcast_ref();
        let tunnelled = self.lib.tunnel.is_some();
        if matches!(
            reason,
            Some(AudioUnavailable::VerificationRequired | AudioUnavailable::RateLimited(_))
        ) && !tunnelled
            && self.tunnel_dialog == TunnelDialog::Closed
            && self.tunnel_offered.is_none()
        {
            self.tunnel_offered = Some(Instant::now());
            self.tunnel_dialog = TunnelDialog::Open;
        }
        match reason {
            Some(AudioUnavailable::LoginRequired) => "YouTube exige login",
            Some(AudioUnavailable::VerificationRequired) if tunnelled => {
                "YouTube recusou esta rede e o túnel"
            }
            Some(AudioUnavailable::VerificationRequired) => "YouTube bloqueou esta rede",
            Some(AudioUnavailable::RateLimited(_)) => "Limite do YouTube atingido",
            Some(AudioUnavailable::NoAudio) => "Sem áudio compatível",
            Some(AudioUnavailable::TunnelDown) => "O túnel não conectou nesta rede",
            None if is_offline(error) => "Sem conexão com a internet",
            Some(AudioUnavailable::Refused(_)) | None => "Faixa indisponível",
        }
    }

    fn notify(&mut self, text: impl Into<Cow<'static, str>>) {
        self.notice = Some((text.into(), Instant::now() + Duration::from_secs(4)));
    }

    // --- playback ------------------------------------------------------

    fn play_queue(&mut self, mut tracks: Vec<SavedTrack>, index: usize) {
        if tracks.is_empty() {
            return;
        }
        for track in &mut tracks {
            if let Some(path) = self.lib.local_path(track.id) {
                track.local_path = Some(path.to_owned());
            }
        }
        self.source = match self.screen {
            Screen::Home | Screen::Search => format!("Rádio de {}", tracks[index].title),
            Screen::Library if self.library_tab == LibraryTab::Downloads => "Downloads".into(),
            Screen::Library => "Favoritas".into(),
            Screen::Playlist(id) => match self.lib.playlist_mut(id) {
                Some(list) => list.name.clone(),
                None => String::new(),
            },
            Screen::Album(_) => match &self.album {
                Some(album) => album.card.title.clone(),
                None => String::new(),
            },
            Screen::Artist(_) => match &self.artist {
                Some((artist, _)) => artist.name.clone(),
                None => String::new(),
            },
        };
        let radio = matches!(self.screen, Screen::Search | Screen::Home);
        self.engine.set_queue(tracks, index, radio);
        self.queue = self.engine.queue();
        self.start_current(Duration::ZERO);
    }

    fn start_current(&mut self, position: Duration) {
        self.resume_at = position;
        if let Some(t) = self.queue.current().cloned() {
            if self.player.is_some() {
                self.loading_audio = true;
                self.playing = false;
                self.playback_error = None;
                self.engine.play(t, position);
            } else {
                self.notify("Saída de áudio indisponível.");
            }
        }
    }

    /// Whether another song starts now.
    fn next_track(&mut self) -> bool {
        if self.engine.handle().media_next() {
            self.track_changed();
            return true;
        }
        if !self.engine.queue().fetching && self.queue.radio {
            self.notify("Nenhuma outra recomendação disponível.");
        }
        false
    }

    /// Whether another song starts now. Without one before it, the current song
    /// starts over.
    fn prev_track(&mut self) -> bool {
        if self.engine.handle().media_prev() {
            self.track_changed();
            return true;
        }
        self.seek(Duration::ZERO);
        false
    }

    /// Continue with a song further down the queue.
    fn jump_to(&mut self, index: usize) {
        if self.engine.handle().jump(index) {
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
    fn displayed_track(&self) -> Option<&SavedTrack> {
        self.queue
            .current()
            .or_else(|| self.player.as_ref().and_then(|p| p.current.as_ref()))
    }

    fn playback(&self) -> Option<Playback> {
        #[cfg(test)]
        if let Some(position) = self.fake_position {
            return tests::playback(self.displayed_track()?, position);
        }
        let track = self.displayed_track()?.clone();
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
            Some(Action::Play(tracks, i)) => self.play_queue(tracks, i),
            Some(Action::Menu(track)) => self.menu = Some(track),
            Some(Action::OpenAlbum(id)) => {
                self.album = None;
                self.navigate(Screen::Album(id));
                self.engine.open_album(id);
            }
            Some(Action::OpenArtist(card)) => {
                self.artist = None;
                self.navigate(Screen::Artist(card.id));
                self.engine.open_artist(card);
            }
        }
    }

    fn toggle_favorite(&mut self, track: &SavedTrack) {
        let added = self.lib.toggle_favorite(track);
        self.store.save(&self.lib);
        self.notify(if added {
            "Adicionada às favoritas."
        } else {
            "Removida das favoritas."
        });
    }

    fn download(&mut self, track: SavedTrack) {
        if self.downloading.insert(track.id) {
            let dest = self.store.download_path(track.id);
            self.notify("Baixando música…");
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

    fn play_next(&mut self, mut track: SavedTrack) {
        track.local_path = self.lib.local_path(track.id).map(str::to_owned);
        self.engine.play_next(track);
        self.notify("Vai tocar a seguir.");
    }

    fn navigate(&mut self, screen: Screen) {
        if self.screen != screen {
            self.back.push(self.screen.clone());
            self.screen = screen;
        }
    }

    /// `false` on the first page, where there is nothing to go back to.
    fn go_back(&mut self) -> bool {
        let leaving = self.screen != Screen::Home;
        self.screen = self.back.pop().unwrap_or(Screen::Home);
        leaving
    }

    fn open_tab(&mut self, tab: Screen) {
        self.filter.clear();
        self.back.clear();
        self.screen = tab;
    }

    /// The tab that the current page belongs to.
    fn tab(&self) -> &Screen {
        self.back.first().unwrap_or(&self.screen)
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

    /// Ask for artwork once, and return its texture and main colour if they
    /// are here.
    fn load_cover(&mut self, url: Option<&str>) -> Option<(&egui::TextureHandle, Color32)> {
        let url = url.filter(|u| !u.is_empty())?;
        if !self.covers.contains_key(url) {
            self.covers.insert(url.to_owned(), (CoverState::Loading, 0));
            self.engine.fetch_cover(url.to_owned());
        }
        let (state, frame) = self.covers.get_mut(url)?;
        *frame = self.frame;
        match state {
            CoverState::Ready(texture, tint) => Some((texture, *tint)),
            _ => None,
        }
    }

    /// Artwork for this many pixels on the screen. A smaller one that is here
    /// already stands in until it arrives, or if there is none.
    fn sharp_cover(&mut self, url: Option<&str>, pixels: f32) -> Option<&egui::TextureHandle> {
        let mut url = url?;
        let sharper = crate::cover::sharper(url, pixels);
        if let Some(sharper) = &sharper {
            let ready = self.load_cover(Some(sharper)).is_some();
            let failed = matches!(self.covers.get(sharper), Some((CoverState::Failed, _)));
            if ready || !(failed || self.covers.contains_key(url)) {
                url = sharper;
            }
        }
        self.load_cover(Some(url)).map(|(texture, _)| texture)
    }

    /// Request and draw only covers which intersect the viewport. Rows and
    /// cards own the click target, so artwork never intercepts a tap.
    fn paint_cover(&mut self, ui: &egui::Ui, url: Option<&str>, rect: Rect, radius: u8) {
        if !ui.is_rect_visible(rect) {
            return;
        }
        let pixels = rect.width() * ui.ctx().pixels_per_point();
        if let Some(texture) = self.sharp_cover(url, pixels) {
            paint_square(ui, texture, rect, radius);
            return;
        }
        ui.painter().rect_filled(rect, radius, theme::BG_ELEV);
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            icons::MUSIC_NOTES,
            egui::FontId::proportional((rect.width() * 0.35).max(14.0)),
            theme::TEXT_FAINT,
        );
    }

    /// Keep the glyph centered in its entire touch target, independent of
    /// the surrounding layout's button padding and text baseline.
    fn icon_button(
        ui: &mut egui::Ui,
        icon: &str,
        size: f32,
        color: Color32,
        tooltip: &str,
    ) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), tooltip)
        });
        if resp.is_pointer_button_down_on() || resp.hovered() {
            ui.painter()
                .circle_filled(rect.center(), size * 0.45, Color32::from_white_alpha(20));
        }
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            icon,
            egui::FontId::proportional(size * 0.52),
            color,
        );
        resp.on_hover_text(tooltip)
    }

    /// One of a few choices next to each other.
    fn chip(ui: &mut egui::Ui, label: &str, selected: bool) -> bool {
        let (text, fill) = if selected {
            (theme::BG, theme::ACCENT)
        } else {
            (theme::TEXT, theme::BG_ELEV)
        };
        // All of them stay in view on the narrowest phones.
        let narrow = ui.ctx().viewport_rect().width() < 350.0;
        let (size, padding) = if narrow { (13.0, 7.0) } else { (14.0, 12.0) };
        let button = egui::Button::new(RichText::new(label).size(size).color(text))
            .min_size(egui::vec2(0.0, 38.0))
            .corner_radius(20)
            .fill(fill);
        ui.scope(|ui| {
            ui.spacing_mut().button_padding.x = padding;
            ui.add(button).clicked()
        })
        .inner
    }

    /// The parent owns clicks. Truncating inside a fixed width keeps long
    /// titles, artist names and translated text clear of the controls.
    fn metadata(
        ui: &mut egui::Ui,
        rect: Rect,
        title: RichText,
        subtitle: impl Into<egui::WidgetText>,
    ) {
        let mut text = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        text.spacing_mut().item_spacing.y = 2.0;
        text.set_clip_rect(ui.clip_rect().intersect(rect));
        text.add(egui::Label::new(title).truncate().selectable(false));
        text.add(egui::Label::new(subtitle).truncate().selectable(false));
    }

    /// Tap a song to play it. The dots, or holding it, open its menu.
    fn track_row(
        &mut self,
        ui: &mut egui::Ui,
        track: &SavedTrack,
        compact: bool,
        kind: Row,
    ) -> Option<RowTap> {
        let is_current = self.is_displayed_track(track);

        // Register the row first. In egui later widgets take precedence
        // over overlapping ones, so trailing buttons receive their own taps.
        let (rect, row) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), Self::track_row_height(compact)),
            Sense::click(),
        );
        row.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &track.title)
        });
        if is_current || row.is_pointer_button_down_on() {
            ui.painter().rect_filled(
                rect.expand2(egui::vec2(5.0, 0.0)),
                10,
                Color32::from_white_alpha(18),
            );
        }

        let cover = Rect::from_center_size(
            rect.left_center() + egui::vec2(23.0, 0.0),
            Vec2::splat(46.0),
        );
        self.paint_cover(ui, track.cover.as_deref(), cover, 8);
        let mut actions = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        actions.spacing_mut().item_spacing.x = 0.0;
        let menu = Self::icon_button(
            &mut actions,
            icons::DOTS_THREE,
            42.0,
            theme::TEXT_DIM,
            "Mais opções",
        );
        let remove = kind == Row::Queued
            && Self::icon_button(
                &mut actions,
                icons::X,
                38.0,
                theme::TEXT_DIM,
                "Remover da fila",
            )
            .clicked();
        if !compact {
            actions.label(
                RichText::new(track.duration_label())
                    .size(12.0)
                    .color(theme::TEXT_FAINT),
            );
        }

        let text = Rect::from_min_max(
            egui::pos2(cover.right() + 11.0, rect.center().y - 18.5),
            egui::pos2(actions.min_rect().left() - 4.0, rect.bottom()),
        );
        let title = RichText::new(&track.title).size(15.0).color(if is_current {
            theme::ACCENT
        } else {
            theme::TEXT
        });
        Self::metadata(ui, text, title, self.track_subtitle(track, kind));
        if remove {
            Some(RowTap::Remove)
        } else if menu.clicked() || row.secondary_clicked() {
            Some(RowTap::Menu)
        } else if row.clicked() {
            Some(RowTap::Play)
        } else {
            None
        }
    }

    /// The artist, after a mark for a song that is on this device or on its
    /// way there.
    fn track_subtitle(&self, track: &SavedTrack, kind: Row) -> egui::text::LayoutJob {
        let format = |color| egui::TextFormat::simple(egui::FontId::proportional(12.5), color);
        let mut job = egui::text::LayoutJob::default();
        let mark = if self.lib.local_path(track.id).is_some() {
            icons::DOWNLOADED
        } else if self.downloading.contains(&track.id) {
            icons::DOWNLOAD_SIMPLE
        } else {
            ""
        };
        if !mark.is_empty() {
            job.append(mark, 0.0, format(theme::ACCENT));
            job.append(" ", 0.0, format(theme::ACCENT));
        }
        if track.explicit {
            job.append("E  ·  ", 0.0, format(theme::TEXT_DIM));
        }
        job.append(&track.artist, 0.0, format(theme::TEXT_DIM));
        let origin = if track.album.is_empty() {
            "Vídeo"
        } else {
            &track.album
        };
        // A single has the name of its song.
        if kind == Row::Found && !origin.is_empty() && origin != track.title {
            let origin = format!("  ·  {origin}");
            job.append(&origin, 0.0, format(theme::TEXT_FAINT));
        }
        job
    }

    fn track_row_height(compact: bool) -> f32 {
        if compact { 56.0 } else { 60.0 }
    }

    /// One scrolling page: a header, and the tracks below it. Only the rows
    /// that intersect the viewport are laid out, so work is bounded by the
    /// screen and not by the length of a chart, library or playlist.
    ///
    /// Scroll offsets belong to each screen, so opening a detail page
    /// never inherits the position of the previous list.
    fn track_list(
        &mut self,
        ui: &mut egui::Ui,
        tracks: &[SavedTrack],
        compact: bool,
        header: impl FnOnce(&mut Self, &mut egui::Ui) -> Option<Action>,
    ) -> Option<Action> {
        self.track_rows(ui, tracks, None, compact, header)
    }

    /// The same with only `some` of the tracks, given by their places. The one
    /// that is tapped still continues with those that follow it in `tracks`.
    fn track_rows(
        &mut self,
        ui: &mut egui::Ui,
        tracks: &[SavedTrack],
        some: Option<&[usize]>,
        compact: bool,
        header: impl FnOnce(&mut Self, &mut egui::Ui) -> Option<Action>,
    ) -> Option<Action> {
        let count = some.map_or(tracks.len(), <[usize]>::len);
        let mut action = None;
        let row_stride = Self::track_row_height(compact) + ui.spacing().item_spacing.y;
        let kind = if self.screen == Screen::Search && self.search_tab == SearchTab::Tracks {
            Row::Found
        } else {
            Row::Plain
        };

        theme::scroll_area()
            .id_salt((&self.screen, self.library_tab, &self.filter.text))
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, viewport| {
                // Content coordinates: (0, 0) is the top of the scroll
                // content; `viewport.min.y` is the user's current scroll
                // offset. We compare row ranges against those and use
                // `ui.cursor()` only for diffing the header's own
                // height (which is independent of the viewport).
                let top_screen_y = ui.cursor().top();
                action = header(self, ui);
                let header_height = ui.cursor().top() - top_screen_y;

                let row_at = |y: f32| (y - header_height).max(0.0) / row_stride;
                let last = (row_at(viewport.max.y).ceil() as usize).min(count);
                let first = (row_at(viewport.min.y) as usize).min(last);

                // Claim the full extent, or the scroll range would change
                // with the rows in view.
                ui.add_space(first as f32 * row_stride);
                for row in first..last {
                    let i = some.map_or(row, |some| some[row]);
                    let track = &tracks[i];
                    match self.track_row(ui, track, compact, kind) {
                        Some(RowTap::Menu) => action = Some(Action::Menu(track.clone())),
                        // These pages list alternatives. The song that was
                        // tapped starts a radio of its own.
                        Some(RowTap::Play)
                            if matches!(self.screen, Screen::Search | Screen::Home) =>
                        {
                            action = Some(Action::Play(vec![track.clone()], 0));
                        }
                        Some(RowTap::Play) => action = Some(Action::Play(tracks.to_vec(), i)),
                        Some(RowTap::Remove) | None => {}
                    }
                }
                ui.add_space((count - last) as f32 * row_stride + 8.0);
            });
        action
    }

    fn album_card(
        &mut self,
        ui: &mut egui::Ui,
        album: &AlbumCard,
        width: f32,
        action: &mut Option<Action>,
    ) {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, width + 50.0), Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &album.title)
        });
        if ui.is_rect_visible(rect) {
            let cover = Rect::from_min_size(rect.min, Vec2::splat(width));
            self.paint_cover(ui, album.cover.as_deref(), cover, 12);
            let text = Rect::from_min_max(cover.left_bottom() + egui::vec2(0.0, 8.0), rect.max);
            Self::metadata(
                ui,
                text,
                RichText::new(&album.title).size(15.0),
                RichText::new(&album.artist)
                    .size(12.5)
                    .color(theme::TEXT_DIM),
            );
        }
        if response.clicked() {
            *action = Some(Action::OpenAlbum(album.id));
        }
    }

    /// Leave a glimpse of the next album, and keep the charts in reach on
    /// short screens. The entire collection is still available by swiping.
    fn releases(
        &mut self,
        ui: &mut egui::Ui,
        albums: &[AlbumCard],
        compact: bool,
    ) -> Option<Action> {
        let width = if compact {
            (ui.available_width() * 0.41).clamp(114.0, 180.0).floor()
        } else {
            168.0
        };
        let mut action = None;
        egui::ScrollArea::horizontal()
            .id_salt("releases")
            .auto_shrink([false, true])
            .max_height(width + 52.0)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    for album in albums {
                        self.album_card(ui, album, width, &mut action);
                    }
                });
            });
        action
    }

    fn album_grid(&mut self, ui: &mut egui::Ui, albums: &[AlbumCard]) -> Option<Action> {
        let mut action = None;
        let available = ui.available_width();
        let columns = ((available / 150.0).floor() as usize).clamp(2, 6);
        let gap = 14.0;
        let width = ((available - gap * (columns - 1) as f32) / columns as f32).floor();
        for row in albums.chunks(columns) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for album in row {
                    self.album_card(ui, album, width, &mut action);
                }
            });
        }
        action
    }

    // --- screens ------------------------------------------------------

    fn render_screen(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        match self.screen {
            Screen::Home => self.ui_home(ui, compact),
            Screen::Search => self.ui_search(ui, compact),
            Screen::Library => self.ui_library(ui, compact),
            Screen::Playlist(id) => self.ui_playlist(ui, id, compact),
            Screen::Album(_) => self.ui_album(ui, compact),
            Screen::Artist(_) => self.ui_artist(ui, compact),
        }
    }

    fn section_title(ui: &mut egui::Ui, text: &str) {
        ui.label(
            RichText::new(text)
                .font(theme::bold(21.0))
                .color(theme::TEXT),
        );
        ui.add_space(3.0);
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
        if !self.home_loaded {
            Self::page_spinner(ui);
            return None;
        }
        if self.home_chart.is_empty() && self.home_releases.is_empty() {
            Self::empty_state(
                ui,
                icons::MUSIC_NOTES,
                "Catálogo indisponível",
                "Confira sua conexão e tente de novo.",
            );
            ui.vertical_centered(|ui| {
                ui.add_space(6.0);
                if Self::chip(ui, "Tentar novamente", false) {
                    self.home_loaded = false;
                    self.engine.load_home();
                }
            });
            return None;
        }
        let chart = std::mem::take(&mut self.home_chart);
        let releases = std::mem::take(&mut self.home_releases);
        let action = self.track_list(ui, &chart, compact, |me, ui| {
            let mut action = None;
            if !releases.is_empty() {
                Self::section_title(ui, "Lançamentos");
                action = me.releases(ui, &releases, compact);
                ui.add_space(12.0);
            }
            if !chart.is_empty() {
                Self::section_title(ui, "Em alta");
            }
            action
        });
        self.home_chart = chart;
        self.home_releases = releases;
        action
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
        end.spacing_mut().item_spacing.x = 0.0;
        let (mut submitted, mut cleared) = (false, false);
        if !text.is_empty() {
            if let Some(label) = submit {
                let label = RichText::new(label).font(theme::bold(14.0));
                let button = egui::Button::new(label.color(theme::BG))
                    .min_size(egui::vec2(0.0, 34.0))
                    .corner_radius(17)
                    .fill(theme::ACCENT);
                submitted = end.add(button).clicked();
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
            "Música, artista ou álbum",
            &mut self.search_query,
            new.then_some("Buscar"),
        );
        if typed.cleared {
            typed.edit.request_focus();
        }
        if self.search_query.is_empty() && !self.submitted_query.is_empty() {
            self.submitted_query.clear();
            self.search_results = SearchResults::default();
            self.searching = false;
        }
        if typed.submitted {
            self.searching = true;
            self.submitted_query = self.search_query.trim().to_owned();
            self.engine.search(self.submitted_query.clone());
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

        // Let listeners reach a song without scrolling past every artist
        // and album. Move the vectors out temporarily instead of cloning
        // dozens of titles, cover URLs and track records on each frame.
        let results = std::mem::take(&mut self.search_results);
        let search_id = egui::IdSalt::new(&self.submitted_query);
        let action = ui
            .push_id(search_id, |ui| {
                if results.tracks.is_empty()
                    && results.videos.is_empty()
                    && results.artists.is_empty()
                    && results.albums.is_empty()
                {
                    Self::empty_state(
                        ui,
                        icons::MAGNIFYING_GLASS,
                        "Nenhum resultado",
                        "Confira a grafia ou tente uma busca diferente.",
                    );
                    return None;
                }
                ui.horizontal(|ui| {
                    for (tab, name, count) in [
                        (SearchTab::Tracks, "Músicas", results.tracks.len()),
                        (SearchTab::Videos, "Vídeos", results.videos.len()),
                        (SearchTab::Artists, "Artistas", results.artists.len()),
                        (SearchTab::Albums, "Álbuns", results.albums.len()),
                    ] {
                        if count > 0 && Self::chip(ui, name, self.search_tab == tab) {
                            self.search_tab = tab;
                        }
                    }
                });
                ui.add_space(4.0);
                match self.search_tab {
                    SearchTab::Tracks => self.track_list(ui, &results.tracks, compact, |_, _| None),
                    SearchTab::Videos => self.track_list(ui, &results.videos, compact, |_, _| None),
                    SearchTab::Albums => {
                        theme::scroll_area()
                            .id_salt("albums")
                            .show(ui, |ui| self.album_grid(ui, &results.albums))
                            .inner
                    }
                    SearchTab::Artists => self.artist_list(ui, &results.artists),
                }
            })
            .inner;
        self.search_results = results;
        action
    }

    fn artist_list(&mut self, ui: &mut egui::Ui, artists: &[ArtistCard]) -> Option<Action> {
        let mut action = None;
        theme::scroll_area()
            .id_salt("artists")
            .show_rows(ui, 56.0, artists.len(), |ui, range| {
                for artist in &artists[range] {
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 56.0),
                        Sense::click(),
                    );
                    let picture = Rect::from_center_size(
                        rect.left_center() + egui::vec2(24.0, 0.0),
                        Vec2::splat(48.0),
                    );
                    self.paint_cover(ui, artist.picture.as_deref(), picture, 24);
                    let mut name = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect.with_min_x(picture.right() + 12.0))
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    name.add(
                        egui::Label::new(RichText::new(&artist.name).size(15.0))
                            .truncate()
                            .selectable(false),
                    );
                    if resp.clicked() {
                        action = Some(Action::OpenArtist(artist.clone()));
                    }
                }
            });
        action
    }

    /// The songs of the open library tab. Playlists have their own pages.
    fn library_songs(&mut self) -> &mut Vec<SavedTrack> {
        match self.library_tab {
            LibraryTab::Downloads => &mut self.lib.downloads,
            LibraryTab::Favorites | LibraryTab::Playlists => &mut self.lib.favorites,
        }
    }

    fn ui_library(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        if !Self::field_beside_tabs(ui) {
            self.library_field(ui);
            ui.add_space(4.0);
        }
        let (icon, title, hint) = match self.library_tab {
            LibraryTab::Playlists => {
                self.ui_playlists(ui);
                return None;
            }
            LibraryTab::Favorites => (
                icons::HEART_STRAIGHT,
                "Suas favoritas ficam aqui",
                "Toque nos três pontos de uma música e escolha Favoritar.",
            ),
            LibraryTab::Downloads => (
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
            self.track_rows(ui, &tracks, found.as_deref(), compact, |_, _| None)
        };
        *self.library_songs() = tracks;
        action
    }

    /// Whether the field of the library fits between its tabs and the shield.
    fn field_beside_tabs(ui: &egui::Ui) -> bool {
        ui.available_width() >= 620.0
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
        theme::scroll_area().auto_shrink([false, false]).show_rows(
            ui,
            60.0,
            self.lib.playlists.len(),
            |ui, range| {
                for list in &self.lib.playlists[range] {
                    let (rect, response) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 60.0),
                        Sense::click(),
                    );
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
                    let text = Rect::from_min_max(
                        rect.min + egui::vec2(50.0, 11.0),
                        egui::pos2(trash.rect.left(), rect.bottom()),
                    );
                    Self::metadata(
                        ui,
                        text,
                        RichText::new(&list.name).size(15.0),
                        RichText::new(track_count(list.tracks.len()))
                            .size(12.5)
                            .color(theme::TEXT_DIM),
                    );
                    if trash.clicked() {
                        delete = Some(list.id);
                    } else if response.clicked() {
                        open = Some(list.id);
                    }
                }
            },
        );
        if let Some(id) = delete {
            self.lib.delete_playlist(id);
            self.store.save(&self.lib);
        } else if let Some(id) = open {
            self.navigate(Screen::Playlist(id));
        }
    }

    fn ui_playlist(&mut self, ui: &mut egui::Ui, id: u64, compact: bool) -> Option<Action> {
        let tracks = match self.lib.playlist_mut(id) {
            Some(list) if !list.tracks.is_empty() => std::mem::take(&mut list.tracks),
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
        let action = self.track_list(ui, &tracks, compact, |_, ui| {
            Self::play_all_button(ui, &tracks)
        });
        if let Some(list) = self.lib.playlist_mut(id) {
            list.tracks = tracks;
        }
        action
    }

    fn ui_album(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        let Some(album) = self.album.take() else {
            Self::page_spinner(ui);
            return None;
        };
        let action = self.track_list(ui, &album.tracks, compact, |me, ui| {
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                let size = (ui.available_width() * 0.50).clamp(126.0, 208.0);
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
                me.paint_cover(ui, album.card.cover.as_deref(), rect, 14);
                ui.add_space(7.0);
                ui.label(RichText::new(&album.card.title).font(theme::bold(21.0)));
                let artist =
                    if let Some(year) = album.release_date.as_deref().and_then(|d| d.get(..4)) {
                        format!("{}  ·  {year}", album.card.artist)
                    } else {
                        album.card.artist.clone()
                    };
                ui.label(RichText::new(artist).size(14.0).color(theme::TEXT_DIM));
                ui.add_space(8.0);
                let action = Self::play_all_button(ui, &album.tracks);
                ui.add_space(8.0);
                action
            })
            .inner
        });
        self.album = Some(album);
        action
    }

    fn ui_artist(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        let Some((artist, tracks)) = self.artist.take() else {
            Self::page_spinner(ui);
            return None;
        };
        let action = self.track_list(ui, &tracks, compact, |me, ui| {
            let action = ui
                .vertical_centered(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(144.0), Sense::hover());
                    me.paint_cover(ui, artist.picture.as_deref(), rect, 72);
                    ui.label(RichText::new(&artist.name).font(theme::bold(22.0)));
                    Self::play_all_button(ui, &tracks)
                })
                .inner;
            ui.add_space(8.0);
            Self::section_title(ui, "Mais ouvidas");
            action
        });
        self.artist = Some((artist, tracks));
        action
    }

    fn play_all_button(ui: &mut egui::Ui, tracks: &[SavedTrack]) -> Option<Action> {
        if tracks.is_empty() {
            return None;
        }
        let label = RichText::new(format!("{}  Tocar tudo", icons::PLAY))
            .font(theme::bold(15.0))
            .color(theme::BG);
        let button = egui::Button::new(label)
            .fill(theme::ACCENT)
            .corner_radius(22);
        ui.add_sized([156.0, 44.0], button)
            .clicked()
            .then(|| Action::Play(tracks.to_vec(), 0))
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
                        self.brand(ui);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.update_button(ui);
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
                    Screen::Album(_) | Screen::Artist(_) => {}
                }
            },
        );
    }

    fn brand(&self, ui: &mut egui::Ui) {
        ui.add(egui::Image::new(&self.icon).fit_to_exact_size(Vec2::splat(32.0)));
        ui.add_space(2.0);
        let name = RichText::new(crate::NAME).font(theme::bold(24.0));
        ui.add(egui::Label::new(name).selectable(false));
    }

    /// One button for all of it: look for a new version, fetch and install it.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        let (label, fill, color) = match &self.update {
            UpdateState::Idle => (String::new(), Color32::TRANSPARENT, theme::TEXT_DIM),
            UpdateState::Checking => (String::new(), Color32::TRANSPARENT, theme::TEXT_FAINT),
            UpdateState::Available(_) => (" Atualizar".into(), theme::ACCENT, theme::BG),
            UpdateState::Installing(_, share) if *share < 1.0 => {
                let percent = share * 100.0;
                (format!(" {percent:.0}%"), theme::BG_ELEV, theme::TEXT)
            }
            UpdateState::Installing(..) => (" Instalar".into(), theme::BG_ELEV, theme::TEXT),
        };
        let text = RichText::new(format!("{}{label}", icons::ARROWS_CLOCKWISE))
            .size(if label.is_empty() { 22.0 } else { 14.0 })
            .color(color);
        let button = egui::Button::new(text)
            .fill(fill)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(18))
            .min_size(egui::vec2(42.0, 36.0));
        let button = ui.add(button).on_hover_text("Atualizar o app");
        let enabled = ui.is_enabled();
        button.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, enabled, "Atualizar o app")
        });
        if !button.clicked() {
            return;
        }
        match self.update.clone() {
            UpdateState::Idle => {
                self.update = UpdateState::Checking;
                self.update_asked = true;
                self.engine.check_update();
            }
            // Say what comes out of the check that already runs.
            UpdateState::Checking => self.update_asked = true,
            UpdateState::Available(update) => self.install_update(update),
            UpdateState::Installing(update, share) if share >= 1.0 => self.install_update(update),
            UpdateState::Installing(..) => {}
        }
    }

    fn install_update(&mut self, update: Update) {
        let dir = self.store.dir().to_owned();
        self.engine.install_update(update.clone(), dir);
        self.update = UpdateState::Installing(update, 0.0);
        // Android ends the app, and it can only come back with a tap.
        if cfg!(target_os = "android") {
            self.notify("O app fecha para atualizar. Depois é só abrir de novo.");
        }
    }

    fn library_tabs(&mut self, ui: &mut egui::Ui) {
        let beside = Self::field_beside_tabs(ui);
        for (tab, name) in [
            (LibraryTab::Favorites, "Favoritas"),
            (LibraryTab::Playlists, "Playlists"),
            (LibraryTab::Downloads, "Downloads"),
        ] {
            if Self::chip(ui, name, self.library_tab == tab) {
                self.library_tab = tab;
                self.filter.clear();
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let color = if self.lib.tunnel.is_some() {
                theme::ACCENT
            } else {
                theme::TEXT_DIM
            };
            if Self::icon_button(ui, icons::SHIELD_CHECK, 42.0, color, "Túnel do YouTube").clicked()
            {
                self.tunnel_dialog = TunnelDialog::Open;
            }
            if beside {
                ui.add_space(8.0);
                let room = ui.available_size() - egui::vec2(8.0, 0.0);
                let row = egui::Layout::left_to_right(egui::Align::Center);
                ui.allocate_ui_with_layout(room, row, |ui| self.library_field(ui));
            }
        });
    }

    /// One target per tab. The text and the space around the icon are as
    /// tappable as the icon itself.
    fn ui_bottom_nav(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width() / TABS.len() as f32;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (screen, icon, label) in TABS {
                let selected = *self.tab() == screen;
                let color = if selected {
                    theme::ACCENT
                } else {
                    theme::TEXT_DIM
                };
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 56.0), Sense::click());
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
        });
    }

    /// Desktop sidebar: brand + the same tabs.
    fn ui_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.horizontal(|ui| self.brand(ui));
        ui.add_space(20.0);
        for (screen, icon, label) in TABS {
            let selected = *self.tab() == screen;
            let (text, fill) = if selected {
                (theme::TEXT, theme::BG_ELEV)
            } else {
                (theme::TEXT_DIM, Color32::TRANSPARENT)
            };
            let content = RichText::new(format!("{icon}   {label}"))
                .size(14.0)
                .color(text);
            let btn = egui::Button::new(content)
                .fill(fill)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(10))
                .min_size(egui::vec2(ui.available_width(), 40.0));
            let btn = ui.add(btn);
            btn.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, label)
            });
            if btn.clicked() {
                self.open_tab(screen);
            }
            ui.add_space(2.0);
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(8.0);
            self.update_button(ui);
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
        self.paint_cover(ui, track.cover.as_deref(), cover, 8);
        let text = Rect::from_min_max(
            egui::pos2(cover.right() + 11.0, rect.center().y - 18.5),
            rect.max,
        );
        let subtitle = self.playback_status(playback).unwrap_or(&track.artist);
        Self::metadata(
            ui,
            text,
            RichText::new(&track.title).size(15.0),
            RichText::new(subtitle)
                .size(12.5)
                .color(Color32::from_white_alpha(190)),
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
    /// the given size.
    fn transport(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback, size: f32) {
        let step = (size * 0.8).round();
        let gap = (size * 0.3).round();
        let row = egui::vec2(size + 2.0 * (step + gap), size);
        let ui = &mut ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_center_size(rect.center(), row))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        ui.set_min_height(size);
        ui.spacing_mut().item_spacing.x = gap;
        if Self::icon_button(ui, icons::SKIP_BACK, step, theme::TEXT, "Anterior").clicked() {
            self.prev_track();
        }
        if Self::play_button(ui, playback, size, theme::TEXT, theme::BG) {
            self.toggle_playback();
        }
        self.next_button(ui, step);
    }

    /// A radio finds more songs when it runs out of them, and other queues end.
    fn next_button(&mut self, ui: &mut egui::Ui, size: f32) {
        let more = self.queue.next().is_some() || self.queue.radio;
        let next = ui.add_enabled_ui(more, |ui| {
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
        for (position, align, text) in [
            (
                rect.left_center(),
                egui::Align2::LEFT_CENTER,
                clock((progress * total) as u32),
            ),
            (
                rect.right_center(),
                egui::Align2::RIGHT_CENTER,
                clock(total as u32),
            ),
        ] {
            ui.painter()
                .text(position, align, text, egui::FontId::proportional(12.0), dim);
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
        controls.spacing_mut().item_spacing.x = 0.0;
        self.next_button(&mut controls, 44.0);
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
        let open = ui
            .interact(song, ui.make_persistent_id("open"), Sense::click())
            .on_hover_text("Abrir o player");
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
        #[derive(Clone, Copy)]
        enum Choice {
            Favorite,
            Download,
            RemoveDownload,
            AddToPlaylist,
            RemoveFromPlaylist(u64),
            PlayNext,
        }
        let Some(track) = self.menu.take() else {
            return;
        };
        let favorite = if self.lib.is_favorite(track.id) {
            (icons::HEART_FILLED, "Remover das favoritas")
        } else {
            (icons::HEART_STRAIGHT, "Favoritar")
        };
        let mut choices = vec![(favorite.0, favorite.1, Choice::Favorite)];
        if self
            .displayed_track()
            .is_some_and(|current| current.id != track.id)
        {
            choices.push((icons::PLAY_NEXT, "Tocar a seguir", Choice::PlayNext));
        }
        choices.push((
            icons::LIST_PLUS,
            "Adicionar à playlist",
            Choice::AddToPlaylist,
        ));
        if let Screen::Playlist(id) = self.screen
            && !self.now_playing.is_open()
        {
            choices.push((
                icons::TRASH,
                "Remover desta playlist",
                Choice::RemoveFromPlaylist(id),
            ));
        }
        choices.push(if self.lib.local_path(track.id).is_some() {
            (
                icons::DOWNLOADED,
                "Remover download",
                Choice::RemoveDownload,
            )
        } else if self.downloading.contains(&track.id) {
            (icons::DOWNLOAD_SIMPLE, "Baixando…", Choice::Download)
        } else {
            (icons::DOWNLOAD_SIMPLE, "Baixar", Choice::Download)
        });

        let id = egui::Id::unique("track_menu");
        let mut area = egui::Modal::default_area(id);
        let mut frame = Frame::new()
            .fill(theme::BG_PANEL)
            .corner_radius(18)
            .inner_margin(16);
        let mut width = 340.0;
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
            frame.inner_margin.bottom += insets(ctx).bottom;
        }
        let modal = egui::Modal::new(id)
            .area(area)
            .frame(frame)
            .backdrop_color(BACKDROP)
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = 0.0;
                let (song, _) = ui.allocate_exact_size(egui::vec2(width, 52.0), Sense::hover());
                let cover = Rect::from_min_size(song.min, Vec2::splat(46.0));
                self.paint_cover(ui, track.cover.as_deref(), cover, 8);
                let text = Rect::from_min_max(
                    egui::pos2(cover.right() + 11.0, cover.center().y - 18.5),
                    song.max,
                );
                Self::metadata(
                    ui,
                    text,
                    RichText::new(&track.title).size(15.0),
                    RichText::new(&track.artist)
                        .size(12.5)
                        .color(theme::TEXT_DIM),
                );
                ui.add_space(6.0);
                let mut chosen = None;
                for (icon, label, choice) in choices {
                    let (row, response) =
                        ui.allocate_exact_size(egui::vec2(width, 48.0), Sense::click());
                    response.widget_info(|| {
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
                    ui.painter().text(
                        row.left_center() + egui::vec2(57.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        label,
                        egui::FontId::proportional(15.5),
                        theme::TEXT,
                    );
                    if response.clicked() {
                        chosen = Some(choice);
                    }
                }
                chosen
            });
        match modal.inner {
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
            theme::scroll_area()
                .max_height(ctx.viewport_rect().height() * 0.35)
                .show(ui, |ui| {
                    for list in &self.lib.playlists {
                        let label = RichText::new(format!("{}   {}", icons::PLAYLIST, list.name))
                            .size(14.0);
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
                    "Ativado. Quando o YouTube bloqueia a rede em uso, o áudio passa \
                         pelo Cloudflare WARP.",
                ));
                ui.add_space(4.0);
                ui.add(text("Ao desativar, o registro deste aparelho é apagado."));
            } else {
                ui.add(text(
                    "O YouTube bloqueia algumas redes Wi-Fi. O túnel registra este \
                         aparelho no Cloudflare WARP, gratuito e sem conta, e busca o áudio \
                         por ele quando a rede em uso está bloqueada.",
                ));
                ui.add_space(4.0);
                ui.add(text(
                    "Só o áudio do YouTube usa o túnel. A Cloudflare vê seu endereço IP, \
                         mas não o que você ouve.",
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

fn track_count(count: usize) -> String {
    if count == 1 {
        "1 música".into()
    } else {
        format!("{count} músicas")
    }
}

/// Fill a square with artwork. Of a wide picture, such as a video still, it
/// shows the middle.
fn paint_square(ui: &egui::Ui, texture: &egui::TextureHandle, rect: Rect, radius: u8) {
    let size = texture.size_vec2();
    let middle = Vec2::splat(size.min_elem()) / size;
    egui::Image::new((texture.id(), rect.size()))
        .uv(Rect::from_center_size(egui::pos2(0.5, 0.5), middle))
        .corner_radius(radius)
        .paint_at(ui, rect);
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
        self.handle_back(&ctx, wide);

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

    /// Android's back button closes one thing at a time and then leaves the
    /// app playing in the background. Escape only closes what is open.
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
        if (back || escape) && !self.dismiss(wide) && back && !self.go_back() {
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
            .frame(plain.inner_margin(margin(16, 8, 0)))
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
            left: 24,
            right: 24 + insets.right,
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
