//! What the listener sees: a responsive mobile / desktop UI.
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
mod letters;
mod now_playing;
mod pages;
mod shelves;
#[cfg(test)]
mod tests;
mod words;

use crate::cover::{Cover, Fit};
use crate::engine::{Engine, Event, HomePart};
use crate::icons;
use crate::language::{self, Language, Phrase, say};
use crate::models::*;
use crate::player::Player;
use crate::storage::{Begun, Heard, Library, Store};
use crate::theme;
#[cfg(windows)]
use crate::tray::{Calls, Order, Tray};
use crate::updater::{Refused, Update};
use egui::emath::GuiRounding;
use egui::epaint::{Brush, RectShape};
use egui::{Align2, Color32, CornerRadius, Frame, Rect, Sense, Stroke, Vec2};
use filter::Filter;
use letters::Letters;
use now_playing::{LyricsState, NowPlaying};
use pages::Opened;
use shelves::{Awaited, NAMELESS, Place};
use smol_str::format_smolstr;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use words::Words;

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

/// Explains a button, in the size that egui has for it.
const TOOLTIP: theme::Font = theme::regular(13.0);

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

const TABS: [(Screen, &str, Phrase); 3] = [
    (Screen::Home, icons::HOUSE, |say| say.home),
    (Screen::Search, icons::MAGNIFYING_GLASS, |say| say.search),
    (Screen::Library, icons::MUSIC_NOTES, |say| say.library),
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
            Self::Tracks => say().songs,
            Self::Videos => say().videos,
            Self::Artists => say().artists,
            Self::Albums => say().albums,
            Self::Podcasts => say().podcasts,
        }
    }
}

struct Artwork {
    texture: egui::TextureHandle,
    /// Its main colour, see [`crate::cover::tint`].
    tint: Color32,
    /// The part of it that showed the last time, as egui wants to have it.
    brush: Arc<Brush>,
    file: bytes::Bytes,
}

impl Artwork {
    fn new(ctx: &egui::Context, cover: Cover) -> Self {
        // `Context::load_texture` insists on a cover that is no larger than the
        // picture with the letters.
        let textures = ctx.tex_manager();
        let image = cover.image.into();
        let id = (textures.write()).alloc(String::new(), image, Default::default());
        let texture = egui::TextureHandle::new(textures, id);
        Self {
            brush: whole(&texture),
            texture,
            tint: cover.tint,
            file: cover.file,
        }
    }
}

enum CoverState {
    /// On its way, or being unpacked.
    Loading,
    Ready(Artwork),
    /// Out of sight, and only there as the file that arrived. Its pixels take
    /// more than ten times as much.
    Packed(bytes::Bytes),
    Failed,
}

/// By link, with the last frame that needed each.
type Covers = HashMap<Text, (CoverState, u64)>;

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
    /// So much of it is here already, in percent.
    Available(Arc<Update>, u8),
    /// Kept for another try if the installer never answers.
    Installing(Arc<Update>, u8),
}

/// Where the songs in the queue come from.
#[derive(Clone)]
enum Source {
    /// Such as the name of an album.
    Place(Text),
    /// Other songs like this one.
    Radio(Text),
    /// A list of the app itself.
    Own(Phrase),
}

impl Source {
    /// What it is called, in two parts.
    fn name(&self) -> [&str; 2] {
        match self {
            Self::Place(name) => [name, ""],
            Self::Radio(song) => [say().radio_of, song],
            Self::Own(name) => [name(say()), ""],
        }
    }
}

/// Action bubbled up from a widget so we can mutate `self` after the list
/// borrow ends (keeps the borrow checker happy during iteration).
enum Action {
    Play {
        tracks: Tracks,
        /// The one to start with.
        index: usize,
        follow: Follow,
        source: Source,
    },
    Menu(Arc<SavedTrack>),
    /// Take an episode off those to go on with.
    Hide(u64),
    /// The name is there until the page is.
    Open(Link, Text),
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
    /// Is on this device like all the others, and does not say it.
    Saved,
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
            Self::Plain | Self::Saved | Self::Found => None,
            Self::Queued => Some(say().remove_from_queue),
            Self::Begun => Some(say().remove_from_begun),
        }
    }
}

/// What a button does, and to what if that is not clear.
#[derive(Clone, Copy)]
struct Name<'a>([&'a str; 2]);

impl<'a> From<&'a str> for Name<'a> {
    fn from(name: &'a str) -> Self {
        Self([name, ""])
    }
}

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|part| f.write_str(part))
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
    /// It may be ahead of what is heard by so much.
    held: Duration,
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
            // It moves in steps, and may already have taken the next one.
            let wait = position - self.position.as_secs_f32() + self.held.as_secs_f32();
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
    to_continue: Shelf,
    /// The ids of episodes that are over.
    heard: Heard,
    search_query: String,
    /// Only the tabs that have something.
    results: Vec<(SearchTab, Vec<Shelf>)>,
    search_tab: SearchTab,
    submitted_query: Text,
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

    icon: Arc<Brush>,
    /// Goes away with its last handle.
    #[cfg_attr(not(any(windows, target_os = "android")), expect(dead_code))]
    icon_texture: egui::TextureHandle,
    covers: Covers,
    /// Nobody looks, and there are only the files of the covers.
    put_away: bool,
    /// The graphics card has not given back yet what was put away.
    unfinished: bool,
    letters: Letters,
    /// How many pixels the screen has.
    pixels: f32,
    /// What the covers of the fullest page so far took, as pixels.
    fullest: usize,
    frame: u64,
    /// Where [`crate::cover::sharper`] puts its links together.
    sharper: String,

    // playback queue
    queue: crate::queue::QueueSnapshot,
    /// Where the queue comes from, such as the name of an album.
    source: Source,
    playback_error: Option<Phrase>,
    playing: bool,
    loading_audio: bool,
    /// Where to start the current track when it is loaded again.
    resume_at: Duration,
    now_playing: NowPlaying,
    tunnel_dialog: TunnelDialog,
    /// The list of languages is open.
    choosing_language: bool,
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

    /// What has just happened, and until when to say so. The time only counts
    /// from when it is on the screen.
    notice: Option<(Phrase, Option<Instant>)>,
    downloading: HashSet<u64>,

    /// The icon next to the clock.
    #[cfg(windows)]
    tray: Option<Tray>,
    /// Whether the window is closed, and only that icon is left.
    hidden: bool,
    minimized: bool,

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
    /// `icon` is the one from [`theme::icon`].
    pub fn new(ctx: &egui::Context, icon: &egui::IconData) -> Self {
        theme::apply(ctx);

        let engine = Engine::new(ctx.clone()).expect("engine init");
        let store = Store::new().expect("store init");

        // The next song starts even while the UI sleeps in the background.
        let next = Arc::clone(engine.shared());
        let finished = move || next.track_ended();
        let player = match Player::new(engine.threads().clone(), finished) {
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
        crate::media_session::attach_ctx(ctx);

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

        let app = Self::with(ctx, engine, store, player, icon);
        // By now, the app knows its language.
        for part in HomePart::ALL {
            app.engine.load_home(part);
        }
        app.engine.check_update();
        if app.lib.full_screen {
            let command = egui::ViewportCommand::Fullscreen(true);
            ctx.send_viewport_cmd(command);
        }
        app
    }

    fn with(
        ctx: &egui::Context,
        engine: Engine,
        store: Store,
        mut player: Option<Player>,
        icon: &egui::IconData,
    ) -> Self {
        let lib = store.load();
        language::speak(lib.language);
        crate::media_session::follow_language();
        if let (Some(player), Some(volume)) = (&mut player, lib.volume) {
            player.set_volume(volume);
        }
        engine.set_downloads(Arc::clone(&lib.downloads));
        engine.set_places(store.places());
        if let Some(profile) = &lib.tunnel {
            engine.restore_tunnel(Arc::clone(profile));
        }
        let (icon_texture, icon) = load_icon(ctx, icon);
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
            to_continue: Shelf {
                layout: Layout::Columns(1),
                ..Shelf::of_tracks(say().go_on_listening, Vec::new(), Follow::Radio)
            },
            heard: Heard::default(),
            search_query: String::new(),
            results: Vec::new(),
            search_tab: SearchTab::Tracks,
            submitted_query: Text::default(),
            searching: false,
            pages: HashMap::new(),
            last_page: 0,
            awaited: HashMap::new(),
            page_drag: None,
            row_drag: None,
            icon,
            icon_texture,
            covers: HashMap::new(),
            put_away: false,
            unfinished: false,
            letters: Letters::new(ctx),
            pixels: 0.0,
            fullest: 0,
            frame: 0,
            sharper: String::new(),
            queue: Default::default(),
            source: Source::Place(Text::default()),
            playback_error: None,
            playing: false,
            loading_audio: false,
            resume_at: Duration::ZERO,
            now_playing: NowPlaying::default(),
            tunnel_dialog: TunnelDialog::Closed,
            choosing_language: false,
            tunnel_offered: None,
            menu: None,
            keyboard: Keyboard::default(),
            filter: Filter::default(),
            new_playlist_name: String::new(),
            add_target: None,
            update: UpdateState::Checking,
            update_asked: crate::media_session::goes_on_updating(),
            notice: None,
            downloading: HashSet::new(),
            #[cfg(windows)]
            tray: None,
            hidden: false,
            minimized: false,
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
                CoverState::Ready(Artwork { file, .. }) | CoverState::Packed(file) => Some(file),
                CoverState::Loading | CoverState::Failed => None,
            });
            let mut snap = snap.with_cover(file.cloned());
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
                crate::media_session::MediaEvent::Show => self.show_player(),
            }
        }
    }

    /// The way back leads to where the listener was.
    fn show_player(&mut self) {
        if !self.now_playing.is_open() && self.displayed_track().is_some() {
            self.now_playing.open();
        }
    }

    // --- event loop ----------------------------------------------------

    fn handle_events(&mut self, ctx: &egui::Context) {
        while let Some(event) = self.engine.poll() {
            match event {
                Event::Home(part, shelf) => self.install_home(part, shelf),
                Event::Search(query, result) if query == self.submitted_query => {
                    self.searching = false;
                    let Some(result) = result else {
                        // The words stay in the field for another try.
                        self.submitted_query = Text::default();
                        self.notify(|say| say.search_failed);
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
                    self.notify(|say| say.downloaded);
                }
                Event::DownloadFailed(id, error) => {
                    self.downloading.remove(&id);
                    let message: Phrase = match error {
                        Some(error) => self.explain(&error),
                        None => |say| say.download_failed,
                    };
                    self.notify(message);
                }
                Event::UpdateChecked(result) => {
                    let asked = std::mem::take(&mut self.update_asked);
                    self.update = UpdateState::Idle;
                    match result {
                        Ok(Some(update)) if asked => self.install_update(update.into(), 0),
                        Ok(Some(update)) => {
                            let update = Arc::new(update);
                            // Nobody has asked for it, so it must not cost anything.
                            if !crate::media_session::is_network_metered() {
                                let dir = Arc::clone(self.store.dir());
                                self.engine.fetch_update(Arc::clone(&update), dir);
                            }
                            self.update = UpdateState::Available(update, 0);
                        }
                        Ok(None) => {
                            crate::updater::clean_up(self.store.dir());
                            if asked {
                                self.notify(|say| say.up_to_date);
                            }
                        }
                        Err(_) if asked => {
                            self.notify(|say| say.check_failed);
                        }
                        Err(_) => {}
                    }
                }
                Event::UpdateProgress(percent) => {
                    if let UpdateState::Available(_, shown) | UpdateState::Installing(_, shown) =
                        &mut self.update
                    {
                        *shown = percent;
                    }
                }
                #[cfg(not(target_os = "android"))]
                Event::UpdateEnded(Ok(true)) => self.quit(ctx),
                Event::UpdateEnded(result) => self.keep_this_version(result.err()),
                Event::TunnelReady(profile) => {
                    self.lib.tunnel = Some(profile);
                    self.store.save(&self.lib);
                    self.tunnel_dialog = TunnelDialog::Closed;
                    self.notify(|say| say.tunnel_started);
                    if self.playback_error.is_some() {
                        self.start_current(self.resume_at);
                    }
                }
                Event::TunnelFailed => {
                    self.tunnel_dialog = TunnelDialog::Open;
                    self.notify(|say| say.tunnel_failed);
                }
            }
        }
    }

    fn install_cover(&mut self, ctx: &egui::Context, url: &str, cover: Option<Cover>) {
        let Some((state, frame)) = self.covers.get_mut(url) else {
            return;
        };
        *state = match cover {
            None => CoverState::Failed,
            // It was gone from the screen before it arrived.
            Some(cover) if self.put_away || *frame < self.frame => CoverState::Packed(cover.file),
            Some(cover) => CoverState::Ready(Artwork::new(ctx, cover)),
        };
        self.pack_covers();
        let track = self.player.as_ref().and_then(|p| p.current.as_ref());
        if track.is_some_and(|track| track.cover.as_deref() == Some(url)) {
            // The lock screen shows it as well.
            self.sync_media_session(true);
        }
    }

    /// Covers out of sight keep their pixels as long as these take no more than
    /// those of the fullest page, which is enough for one step back. Of the
    /// others, there is only the file, and all of these take no more than a
    /// picture of the screen. What was out of sight the longest goes first, and
    /// is unpacked or arrives again when it is needed.
    fn pack_covers(&mut self) {
        let (mut in_sight, mut hidden, mut packed) = (0, 0, 0);
        for (state, frame) in self.covers.values() {
            match state {
                CoverState::Ready(artwork) if *frame < self.frame => {
                    hidden += artwork.texture.byte_size();
                }
                CoverState::Ready(artwork) => in_sight += artwork.texture.byte_size(),
                CoverState::Packed(file) => packed += file.len(),
                CoverState::Loading | CoverState::Failed => {}
            }
        }
        self.fullest = self.fullest.max(in_sight);
        while hidden > self.fullest
            && let Some((_, state)) = oldest(&mut self.covers, |state| {
                matches!(state, CoverState::Ready(_))
            })
            && let CoverState::Ready(artwork) = state
        {
            hidden -= artwork.texture.byte_size();
            packed += artwork.file.len();
            *state = CoverState::Packed(std::mem::take(&mut artwork.file));
        }
        while packed > self.pixels as usize * size_of::<Color32>()
            && let Some((url, CoverState::Packed(file))) = oldest(&mut self.covers, |state| {
                matches!(state, CoverState::Packed(_))
            })
        {
            packed -= file.len();
            let url = url.clone();
            self.covers.remove(&url);
        }
    }

    /// Nobody looks any more. Only the files of the covers stay, and the next
    /// frame starts with the least room for letters again.
    pub(crate) fn put_away(&mut self, ctx: &egui::Context) {
        self.letters.shrink();
        if std::mem::replace(&mut self.put_away, true) {
            return;
        }
        for (state, _) in self.covers.values_mut() {
            if let CoverState::Ready(artwork) = state {
                *state = CoverState::Packed(std::mem::take(&mut artwork.file));
            }
        }
        self.pack_covers();
        // A window goes on with `logic`, while a phone has none any more.
        if self.hidden || self.minimized {
            self.unfinished = true;
            ctx.request_repaint();
        }
    }

    /// Somebody looks again, and the last page is there at once, with its
    /// covers.
    fn take_out(&mut self, ctx: &egui::Context) {
        if !std::mem::take(&mut self.put_away) {
            return;
        }
        self.speak();
        let last = self.covers.values_mut();
        let last = last.filter(|(_, frame)| *frame == self.frame);
        let packed = last.filter_map(|(state, _)| match state {
            CoverState::Packed(file) => {
                let file = std::mem::take(file);
                Some((state, file))
            }
            _ => None,
        });
        let (states, files): (Vec<_>, Vec<_>) = packed.unzip();
        for (state, cover) in states.into_iter().zip(self.engine.unpack_covers(files)) {
            let artwork = cover.map(|cover| Artwork::new(ctx, cover));
            *state = artwork.map_or(CoverState::Failed, CoverState::Ready);
        }
    }

    /// What YouTube has against this network, if that is what went wrong.
    /// Offers the tunnel where that is the cure.
    fn refusal(&mut self, error: &anyhow::Error) -> Option<Phrase> {
        use crate::youtube::AudioUnavailable::{RateLimited, TunnelDown, VerificationRequired};
        let tunnelled = self.lib.tunnel.is_some();
        let refusal: Phrase = match error.downcast_ref()? {
            VerificationRequired if tunnelled => |say| say.network_and_tunnel_refused,
            VerificationRequired => |say| say.network_refused,
            RateLimited(_) => |say| say.too_many_requests,
            TunnelDown => |say| say.tunnel_down,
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
    fn explain(&mut self, error: &anyhow::Error) -> Phrase {
        use crate::youtube::AudioUnavailable::{LoginRequired, NoAudio};
        let refusal = self.refusal(error);
        refusal.unwrap_or_else(|| match error.downcast_ref() {
            Some(LoginRequired) => |say| say.login_required,
            Some(NoAudio) => |say| say.no_audio,
            None if is_offline(error) => |say| say.offline,
            _ => |say| say.unavailable,
        })
    }

    fn notify(&mut self, text: Phrase) {
        self.notice = Some((text, None));
    }

    // --- playback ------------------------------------------------------

    fn play_queue(&mut self, tracks: Tracks, index: usize, follow: Follow, source: Source) {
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
                self.notify(|say| say.no_output);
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
            self.notify(|say| say.nothing_like_it);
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
            held: player.map_or(Duration::ZERO, |p| p.held()),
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
                self.notify(|say| say.begun_removed);
            }
            Some(Action::Open(link, name)) => self.open(link, name),
        }
    }

    fn toggle_favorite(&mut self, track: &Arc<SavedTrack>) {
        let added = self.lib.toggle_favorite(track);
        self.store.save(&self.lib);
        self.notify(if added {
            |say| say.favorite_added
        } else {
            |say| say.favorite_removed
        });
    }

    fn download(&mut self, track: Arc<SavedTrack>) {
        if self.downloading.insert(track.id) {
            let dest = self.store.download_path(track.id);
            self.notify(|say| say.downloading);
            self.engine.download(track, dest);
        }
    }

    fn remove_download(&mut self, id: u64) {
        if let Some(track) = self.lib.remove_download(id) {
            self.store.save(&self.lib);
            self.engine.set_downloads(Arc::clone(&self.lib.downloads));
            self.store.delete_download(&track);
            self.notify(|say| say.download_removed);
        }
    }

    fn play_next(&mut self, track: Arc<SavedTrack>) {
        self.change_queue(|engine| engine.play_next(track));
        self.notify(|say| say.plays_next);
    }

    /// Without the one that is on the screen, the engine is alone with its
    /// queue and does not have to copy it for a change.
    fn change_queue(&mut self, change: impl FnOnce(&Engine)) {
        self.queue = Default::default();
        change(&self.engine);
        self.queue = self.engine.queue();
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
        if std::mem::take(&mut self.choosing_language)
            || self.add_target.take().is_some()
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

    fn load_cover(&mut self, url: Option<&Text>) -> Option<&mut Artwork> {
        let url = url?;
        let own = || url.clone();
        load_cover(&mut self.covers, &self.engine, self.frame, url, own)
    }

    /// Artwork for a place of this many pixels on the screen. A smaller one that
    /// is here already stands in until it arrives, or if there is none.
    fn sharp_cover(&mut self, url: Option<&Text>, place: Vec2, fit: Fit) -> Option<&mut Artwork> {
        let link = url?;
        let (covers, engine) = (&mut self.covers, &self.engine);
        if let Some(sharper) = crate::cover::sharper(link, place, fit, &mut self.sharper) {
            let own = || Text::from(sharper);
            let ready = load_cover(covers, engine, self.frame, sharper, own).is_some();
            let failed = matches!(covers.get(sharper), Some((CoverState::Failed, _)));
            if ready || !(failed || covers.contains_key(&**link)) {
                return load_cover(covers, engine, self.frame, sharper, own);
            }
        }
        self.load_cover(url)
    }

    /// Request and draw only covers which intersect the viewport. Rows and
    /// cards own the click target, so artwork never intercepts a tap.
    fn paint_cover(&mut self, ui: &egui::Ui, url: Option<&Text>, rect: Rect, radius: u8, fit: Fit) {
        if ui.is_rect_visible(rect) {
            let pixels = rect.size() * ui.pixels_per_point();
            paint_picture(ui, self.sharp_cover(url, pixels, fit), rect, radius, fit);
        }
    }

    /// Keep the glyph centered in its entire touch target, independent of
    /// the surrounding layout's button padding and text baseline.
    fn icon_button<'a>(
        ui: &mut egui::Ui,
        icon: &str,
        size: f32,
        color: Color32,
        name: impl Into<Name<'a>>,
    ) -> egui::Response {
        let (_, button) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
        Self::button_icon(ui, button, icon, color, name)
    }

    /// What a button that has its place already looks like.
    fn button_icon<'a>(
        ui: &egui::Ui,
        button: egui::Response,
        icon: &str,
        color: Color32,
        name: impl Into<Name<'a>>,
    ) -> egui::Response {
        let name = name.into();
        button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name));
        let (center, size) = (button.rect.center(), button.rect.height());
        if button.is_pointer_button_down_on() || button.hovered() {
            ui.painter()
                .circle_filled(center, size * 0.45, Color32::from_white_alpha(20));
        }
        let icon = Words::new(icon, theme::regular(size * 0.52), color);
        icon.paint(ui, center, Align2::CENTER_CENTER);
        let name = name.0.map(|part| (part, theme::TEXT));
        Words::of(&name, TOOLTIP).explain(button)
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
            let place = Align2::CENTER_CENTER;
            let place = place.align_size_within_rect(text.size(), button.rect);
            words::draw(ui.painter(), place.min, text);
        }
    }

    /// The name on a chip. The chips have to know how wide all of them are.
    fn chip_name(ui: &egui::Ui, name: &str, chosen: bool) -> Arc<egui::Galley> {
        let color = if chosen { theme::BG } else { theme::TEXT };
        Words::new(name, theme::regular(14.0), color).lay_out(ui.ctx())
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
        let name = Self::chip_name(ui, say().try_again, false);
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
        title: Words<'_>,
        lines: usize,
        subtitle: Words<'_>,
    ) {
        const GAP: f32 = 2.0;
        let texts = [
            title.within(rect.width(), lines),
            subtitle.within(rect.width(), 1),
        ];
        let texts = texts.map(|words| (words, words.lay_out(ui.ctx())));
        let height = texts[0].1.size().y + GAP + texts[1].1.size().y;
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
        texts: [(Words<'_>, Arc<egui::Galley>); 2],
    ) {
        for (words, text) in texts {
            let align = Align2([align, egui::Align::Min]);
            let place = align.align_size_within_rect(text.size(), free);
            free.min.y = place.bottom() + gap;
            Self::label(ui, clip, place, words, text);
        }
    }

    /// Text in a place that is known already, as far as it is inside `clip`. As
    /// with the labels of egui, a screen reader finds it, and the pointer
    /// brings up what was cut off.
    fn label(
        ui: &mut egui::Ui,
        clip: Rect,
        place: Rect,
        words: Words<'_>,
        text: Arc<egui::Galley>,
    ) {
        let label = ui.interact(place, ui.next_auto_id(), Sense::hover());
        ui.skip_ahead_auto_ids(1);
        label.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), text.text())
        });
        if text.elided {
            words.explain(label);
        }
        if ui.is_rect_visible(place) {
            words::draw(&ui.painter().with_clip_rect(clip), place.min, text);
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
            Words::new(icon, theme::regular(46.0), theme::ACCENT).show(ui);
            Words::new(title, theme::bold(19.0), theme::TEXT).show(ui);
            Words::new(hint, theme::regular(14.0), theme::TEXT_DIM).show(ui);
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
            page: &NAMELESS,
            row: Row::Plain,
            compact,
        };
        let all_failed = home
            .iter()
            .all(|(_, shelf)| matches!(shelf, Err(Awaited::Failed)));
        let action = self.page(ui, "home", |me, ui| {
            // Each part keeps its own identity when another one changes.
            let begun = ui.push_id("continue", |ui| {
                if to_continue.items.is_empty() {
                    return None;
                }
                let place = Place {
                    row: Row::Begun,
                    ..place
                };
                me.shelf(ui, &to_continue, None, place)
            });
            let mut action = begun.inner;
            let mut again = false;
            if all_failed {
                Self::empty_state(
                    ui,
                    icons::MUSIC_NOTES,
                    say().no_catalog,
                    say().no_catalog_hint,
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

    /// Without a shelf, it did not load. What was there before is still better
    /// than nothing.
    fn install_home(&mut self, part: HomePart, shelf: Option<Shelf>) {
        let shelf = shelf.ok_or(Awaited::Failed);
        if let Some((_, place)) = self.home.iter_mut().find(|(other, _)| *other == part)
            && (shelf.is_ok() || place.is_err())
        {
            *place = shelf;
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
        let shown = shown.map(|begun| Item::Track(Arc::clone(&begun.track), Shape::Square));
        self.to_continue.items.clear();
        self.to_continue.items.extend(shown);
        self.begun = begun;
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
        let icon = Words::new(icon, theme::regular(20.0), color);
        let place = rect.left_center() + egui::vec2(24.0, 0.0);
        icon.paint(ui, place, Align2::CENTER_CENTER);

        let mut end = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(egui::vec2(5.0, 0.0)))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        let (mut submitted, mut cleared) = (false, false);
        if !text.is_empty() {
            if let Some(label) = submit {
                let label = Words::new(label, theme::bold(14.0), theme::BG).lay_out(ui.ctx());
                let size = egui::vec2(label.size().x + 24.0, 34.0);
                submitted = Self::text_button(&mut end, size, label, 17, theme::ACCENT).clicked();
                gap(&mut end, 0.0);
            }
            cleared =
                Self::icon_button(&mut end, icons::X, 38.0, theme::TEXT_DIM, say().clear).clicked();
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
        let font = theme::regular(15.0);
        let start = egui::Margin {
            left: 44,
            ..egui::Margin::ZERO
        };
        let mut layouter = |ui: &egui::Ui, text: &dyn egui::TextBuffer, _| {
            Words::typed(text.as_str(), font, theme::TEXT).lay_out(ui.ctx())
        };
        let edit = egui::TextEdit::singleline(text)
            .id(id)
            .font(egui::FontId::from(font))
            .layouter(&mut layouter)
            .frame(Frame::NONE.inner_margin(start))
            .align(Align2::LEFT_CENTER)
            .min_size(rect.size());
        let edit = ui.put(rect, edit);
        if let Some(before) = before {
            surrender(before);
        }
        if text.is_empty() {
            let place = rect - start;
            let color = ui.visuals().weak_text_color();
            let hint = Words::new(hint, theme::regular(13.0), color);
            let hint = hint.within(place.width(), 1).lay_out(ui.ctx());
            let place = Align2::LEFT_CENTER.align_size_within_rect(hint.size(), place);
            words::draw(ui.painter(), place.min, hint);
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
            say().search_hint,
            &mut self.search_query,
            new.then_some(say().search),
        );
        if typed.cleared {
            typed.edit.request_focus();
        }
        if self.search_query.is_empty() && !self.submitted_query.is_empty() {
            self.submitted_query = Text::default();
            self.results.clear();
            self.searching = false;
        }
        if typed.submitted {
            self.searching = true;
            self.submitted_query = self.search_query.trim().into();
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
                say().nothing_searched,
                say().nothing_searched_hint,
            );
            return None;
        }
        if self.results.is_empty() {
            Self::empty_state(
                ui,
                icons::MAGNIFYING_GLASS,
                say().nothing_found,
                say().nothing_found_hint,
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
                page: &NAMELESS,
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
    fn library_songs(&self) -> &Tracks {
        match self.library_tab {
            LibraryTab::Downloads => &self.lib.downloads,
            _ => &self.lib.favorites,
        }
    }

    fn ui_library(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        if !Self::field_beside_tabs(ui) {
            self.library_field(ui);
            ui.add_space(4.0);
        }
        let (source, row, icon, title, hint): (Phrase, _, _, _, _) = match self.library_tab {
            LibraryTab::Playlists => {
                self.ui_playlists(ui);
                return None;
            }
            LibraryTab::Followed => return self.ui_followed(ui, compact),
            LibraryTab::Favorites => (
                |say| say.favorites,
                Row::Plain,
                icons::HEART_STRAIGHT,
                say().no_favorites,
                say().no_favorites_hint,
            ),
            LibraryTab::Downloads => (
                |say| say.downloads,
                Row::Saved,
                icons::DOWNLOAD_SIMPLE,
                say().no_downloads,
                say().no_downloads_hint,
            ),
        };
        let tracks = Arc::clone(self.library_songs());
        if tracks.is_empty() {
            self.filter.clear();
            Self::empty_state(ui, icon, title, hint);
            return None;
        }
        let found = self.filter.find(&tracks);
        let some = found.as_ref().map(|places| places.as_slice());
        if some.is_some_and(<[usize]>::is_empty) {
            Self::empty_state(
                ui,
                icons::MAGNIFYING_GLASS,
                say().no_match,
                say().no_match_hint,
            );
            return None;
        }
        let place = Place {
            page: &NAMELESS,
            row,
            compact,
        };
        self.track_list(ui, &tracks, some, place, &Source::Own(source))
    }

    fn ui_followed(&mut self, ui: &mut egui::Ui, compact: bool) -> Option<Action> {
        if self.lib.followed.is_empty() {
            Self::empty_state(
                ui,
                icons::ARTIST,
                say().nobody_followed,
                say().nobody_followed_hint,
            );
            return None;
        }
        let followed = Arc::clone(&self.lib.followed);
        let mut action = None;
        self.page(ui, "followed", |me, ui| {
            let height = Self::row_height(compact, false);
            shelves::rows(ui, height, followed.len(), |ui, i| {
                let card = &followed[i];
                // The app gave them this name, and not YouTube.
                let kind = match &card.link {
                    Link::Page(page) => pages::kind_name(page.kind),
                    _ => &card.subtitle,
                };
                if me.card_row(ui, card, kind, height) {
                    action = Some(Action::Open(card.link.clone(), card.title.clone()));
                }
            });
        });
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
            LibraryTab::Favorites => say().search_favorites,
            LibraryTab::Downloads => say().search_downloads,
        };
        if !self.library_songs().is_empty() {
            let icon = icons::MAGNIFYING_GLASS;
            Self::text_field(ui, "filter", icon, hint, &mut self.filter.text, None);
        }
    }

    fn new_playlist(&mut self, ui: &mut egui::Ui) -> Option<u64> {
        let name = &mut self.new_playlist_name;
        let (icon, hint) = (icons::LIST_PLUS, say().new_playlist);
        if !Self::text_field(ui, "new_playlist", icon, hint, name, Some(say().create)).submitted {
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
                say().no_playlists,
                say().no_playlists_hint,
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
                let icon = Words::new(icons::PLAYLIST, theme::regular(24.0), theme::ACCENT);
                let place = rect.left_center() + egui::vec2(25.0, 0.0);
                icon.paint(ui, place, Align2::CENTER_CENTER);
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
                    say().delete_playlist,
                );
                let text = rect
                    .with_min_x(rect.left() + 50.0)
                    .with_max_x(trash.rect.left());
                let count = (say().song_count)(list.tracks.len());
                Self::metadata(
                    ui,
                    text,
                    egui::Align::Min,
                    Words::new(&list.name, theme::regular(15.0), theme::TEXT),
                    1,
                    Words::new(&count, theme::regular(12.5), theme::TEXT_DIM),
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
        let list = self.lib.playlist(id);
        let Some(list) = list.filter(|list| !list.tracks.is_empty()) else {
            Self::empty_state(
                ui,
                icons::PLAYLIST,
                say().empty_playlist,
                say().empty_playlist_hint,
            );
            return None;
        };
        // The page shares them with the library.
        let (name, tracks) = (list.name.clone(), Arc::clone(&list.tracks));
        let place = Place {
            page: &name,
            row: Row::Plain,
            compact,
        };
        self.track_list(ui, &tracks, None, place, &Source::Place(name.clone()))
    }

    fn play_all_button(ui: &mut egui::Ui) -> bool {
        let label = [icons::PLAY, "  ", say().play_all].map(|part| (part, theme::BG));
        let label = Words::of(&label, theme::bold(15.0)).lay_out(ui.ctx());
        let size = egui::vec2(label.size().x + 40.0, 44.0);
        Self::text_button(ui, size, label, 22, theme::ACCENT).clicked()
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
                    && Self::icon_button(ui, icons::ARROW_LEFT, 42.0, theme::TEXT, say().back)
                        .clicked()
                {
                    self.go_back();
                }
                match self.screen {
                    Screen::Home => {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.update_button(ui);
                            self.app_buttons(ui);
                            let rest = egui::Layout::left_to_right(egui::Align::Center);
                            ui.with_layout(rest, |ui| self.brand(ui));
                        });
                    }
                    Screen::Search => self.search_field(ui),
                    Screen::Library => self.library_tabs(ui),
                    Screen::Playlist(id) => {
                        if let Some(list) = self.lib.playlist(id) {
                            let name = Words::new(&list.name, theme::bold(22.0), theme::TEXT);
                            name.show_line(ui, false);
                        }
                    }
                    Screen::Page(number) => {
                        if let Some(name) = self.page_name(number) {
                            let name = Words::new(name, theme::bold(22.0), theme::TEXT);
                            name.show_line(ui, false);
                        }
                    }
                }
            },
        );
    }

    fn app_icon(&self, ui: &mut egui::Ui) {
        let (icon, picture) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
        picture.widget_info(|| egui::WidgetInfo::new(egui::Role::Image));
        paint_texture(ui, &self.icon, icon, 0);
    }

    fn brand(&self, ui: &mut egui::Ui) {
        self.app_icon(ui);
        ui.add_space(2.0);
        // The narrowest phones have no room for the name, and others have none
        // beside the button for a new version.
        let name = Words::new(crate::NAME, theme::bold(24.0), theme::TEXT);
        if name.lay_out(ui.ctx()).size().x <= ui.available_width() {
            name.show_line(ui, false);
        }
    }

    /// What concerns the app itself, and not the music in it, besides the button
    /// for a new version.
    fn app_buttons(&mut self, ui: &mut egui::Ui) {
        let color = if self.lib.tunnel.is_some() {
            theme::ACCENT
        } else {
            theme::TEXT_DIM
        };
        let shield = icons::SHIELD_CHECK;
        if Self::icon_button(ui, shield, 42.0, color, say().tunnel).clicked() {
            self.tunnel_dialog = TunnelDialog::Open;
        }
        let globe = icons::TRANSLATE;
        if Self::icon_button(ui, globe, 42.0, theme::TEXT_DIM, say().language).clicked() {
            self.choosing_language = true;
        }
    }

    /// One button for all of it: look for a new version, fetch and install it.
    fn update_button(&mut self, ui: &mut egui::Ui) {
        let percent;
        let (label, fill, color) = match &self.update {
            UpdateState::Idle => ("", Color32::TRANSPARENT, theme::TEXT_DIM),
            UpdateState::Checking => ("", Color32::TRANSPARENT, theme::TEXT_FAINT),
            UpdateState::Available(..) => (say().update, theme::ACCENT, theme::BG),
            UpdateState::Installing(_, 100) => (say().installing, theme::BG_ELEV, theme::TEXT),
            UpdateState::Installing(_, share) => {
                percent = format_smolstr!("{share}%");
                (&*percent, theme::BG_ELEV, theme::TEXT)
            }
        };
        let font = theme::regular(if label.is_empty() { 22.0 } else { 14.0 });
        let gap = if label.is_empty() { "" } else { " " };
        let text = [icons::ARROWS_CLOCKWISE, gap, label].map(|part| (part, color));
        let text = Words::of(&text, font).lay_out(ui.ctx());
        let size = text.size() + 2.0 * ui.spacing().button_padding;
        let size = size.max(egui::vec2(42.0, 36.0));
        let (rect, button) = ui.allocate_exact_size(size, Sense::click());
        let name = say().update_app;
        button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name));
        ui.painter().rect_filled(rect, 18, fill);
        let place = Align2::CENTER_CENTER.align_size_within_rect(text.size(), rect);
        words::draw(ui.painter(), place.min, text);
        let name = Words::new(name, TOOLTIP, theme::TEXT);
        if !name.explain(button).clicked() {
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
            UpdateState::Installing(_, 0..100) => {}
            UpdateState::Available(update, percent) | UpdateState::Installing(update, percent) => {
                self.install_update(Arc::clone(update), *percent);
            }
        }
    }

    fn install_update(&mut self, update: Arc<Update>, percent: u8) {
        let dir = Arc::clone(self.store.dir());
        self.engine.install_update(Arc::clone(&update), dir);
        self.update = UpdateState::Installing(update, percent);
        #[cfg(target_os = "android")]
        self.notify(crate::media_session::way_back());
    }

    /// Without an error, the listener has changed their mind.
    fn keep_this_version(&mut self, error: Option<anyhow::Error>) {
        if let UpdateState::Installing(update, percent) = &self.update {
            self.update = UpdateState::Available(Arc::clone(update), *percent);
        }
        // What it says until now is that the app is about to close.
        self.notice = error.map(|error| (why_no_update(&error), None));
    }

    fn library_tabs(&mut self, ui: &mut egui::Ui) {
        let beside = Self::field_beside_tabs(ui);
        let tabs = [
            (LibraryTab::Favorites, say().favorites),
            (LibraryTab::Playlists, say().playlists),
            (LibraryTab::Downloads, say().downloads),
            (LibraryTab::Followed, say().followed),
        ];
        if Self::chips(ui, "library tabs", tabs.into_iter(), &mut self.library_tab) {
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
            let label = label(say());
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
            let icon = Words::new(icon, theme::regular(23.0), color);
            icon.paint(ui, center, Align2::CENTER_CENTER);
            let label = Words::new(label, theme::regular(11.5), color);
            let place = rect.center_bottom() - egui::vec2(0.0, 11.0);
            label.paint(ui, place, Align2::CENTER_CENTER);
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
        // With a name, the button for a new version has a line of its own above
        // the others, or else the place of the name of the app.
        let is_named = !matches!(self.update, UpdateState::Idle | UpdateState::Checking);
        let has_line = is_named && ui.available_height() >= heights.max + 44.0;
        ui.add_space(space(0.0, 8.0));
        ui.horizontal(|ui| {
            ui.set_height(36.0);
            if is_named && !has_line {
                self.app_icon(ui);
                self.update_button(ui);
            } else {
                self.brand(ui);
            }
        });
        gap(ui, space(4.0, 20.0));
        let tab = space(34.0, 40.0);
        for (screen, icon, label) in TABS {
            let label = label(say());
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
            let name = [icon, "   ", label].map(|part| (part, text));
            let name = Words::of(&name, theme::regular(14.0)).lay_out(ui.ctx());
            let place = rect.with_min_x(rect.left() + 12.0);
            let place = Align2::LEFT_CENTER.align_size_within_rect(name.size(), place);
            words::draw(ui.painter(), place.min, name);
            if btn.clicked() {
                self.open_tab(screen);
            }
            gap(ui, space(0.0, 14.0));
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(space(0.0, 8.0));
            ui.horizontal(|ui| {
                if !is_named {
                    self.update_button(ui);
                }
                self.app_buttons(ui);
            });
            if has_line {
                self.update_button(ui);
            }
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
            Some(say().loading)
        } else {
            self.playback_error.map(|error| error(say()))
        }
    }

    /// Cover, title and artist of the song in the player.
    fn current_song(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback) {
        let track = &playback.track;
        let cover = Rect::from_center_size(
            rect.left_center() + egui::vec2(22.0, 0.0),
            Vec2::splat(44.0),
        );
        self.paint_cover(ui, track.cover.as_ref(), cover, 8, Fit::Whole);
        let text = rect.with_min_x(cover.right() + 11.0);
        let subtitle = self.playback_status(playback).unwrap_or(&track.artist);
        Self::metadata(
            ui,
            text,
            egui::Align::Min,
            Words::new(&track.title, theme::regular(15.0), theme::TEXT),
            1,
            Words::new(
                subtitle,
                theme::regular(12.5),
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
            let label = if playback.paused {
                say().play
            } else {
                say().pause
            };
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
            let icon = if playback.paused {
                icons::PLAY
            } else {
                icons::PAUSE
            };
            let icon = Words::new(icon, theme::regular(size * 0.5), color);
            icon.paint(ui, rect.center(), Align2::CENTER_CENTER);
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
        if Self::icon_button(ui, icons::SKIP_BACK, step, theme::TEXT, say().previous).clicked() {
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
            (icons::FORWARD_A_BIT, say().forward_a_bit)
        } else {
            (icons::BACK_A_BIT, say().back_a_bit)
        };
        let button = ui.add_enabled_ui(playback.ready, |ui| {
            // Larger than the others, for the number in it.
            let button = Self::icon_button(ui, "", size, theme::TEXT, name);
            for (text, font) in [
                (icon, theme::regular(size * 0.68)),
                ("15", theme::bold(size * 0.23)),
            ] {
                let text = Words::new(text, font, theme::TEXT);
                text.paint(ui, button.rect.center(), Align2::CENTER_CENTER);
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
            Self::icon_button(ui, icons::SKIP_FORWARD, size, theme::TEXT, say().next)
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
        for (align, place, seconds) in [
            (Align2::LEFT_CENTER, rect.left_center(), progress * total),
            (Align2::RIGHT_CENTER, rect.right_center(), total),
        ] {
            let time = clock(seconds as u32);
            Words::new(&time, theme::regular(12.0), dim).paint(ui, place, align);
        }
        if let Some(status) = self.playback_status(playback) {
            let status = Words::new(status, theme::regular(13.0), theme::TEXT);
            status.paint(ui, rect.center(), Align2::CENTER_CENTER);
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
            egui::WidgetInfo::slider(playback.ready, seconds, say().position)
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
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), say().open_player)
        });
        let tint = self
            .load_cover(playback.track.cover.as_ref())
            .map_or(theme::BG_ELEV, |artwork| artwork.tint);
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
        let name = say().open_player;
        open.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name));
        let open = Words::new(name, TOOLTIP, theme::TEXT).explain(open);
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
                egui::WidgetInfo::slider(ui.is_enabled(), f64::from(volume), say().volume)
            });
            p.set_volume(volume);
            // Not at every step on the way there.
            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                self.lib.volume = Some(volume);
                self.store.save(&self.lib);
            }
            Words::new(icons::SPEAKER_HIGH, theme::regular(16.0), theme::TEXT_DIM).show(ui);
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
        let id = track.id;
        let favorite = if self.lib.is_favorite(id) {
            (icons::HEART_FILLED, say().remove_favorite)
        } else {
            (icons::HEART_STRAIGHT, say().add_favorite)
        };
        let current = self.displayed_track();
        let is_other = current.is_some_and(|current| current.id != id);
        let playlist = match self.screen {
            Screen::Playlist(list) if !self.now_playing.is_open() => Some(list),
            _ => None,
        };
        let download = if self.lib.local_path(id).is_some() {
            let choice = Choice::RemoveDownload;
            (icons::DOWNLOADED, say().remove_download, choice)
        } else if self.downloading.contains(&id) {
            (icons::DOWNLOAD_SIMPLE, say().downloading, Choice::Download)
        } else {
            (icons::DOWNLOAD_SIMPLE, say().download, Choice::Download)
        };
        // One that plays again is not over.
        let heard = if self.heard.contains(id) && self.begun(id).is_none() {
            let choice = Choice::Heard(false);
            (icons::CIRCLE, say().mark_unheard, choice)
        } else {
            (icons::CHECK, say().mark_heard, Choice::Heard(true))
        };
        let to_do = [
            Some((favorite.0, favorite.1, Choice::Favorite)),
            is_other.then_some((icons::PLAY_NEXT, say().play_next, Choice::PlayNext)),
            Some((
                icons::LIST_PLUS,
                say().add_to_playlist,
                Choice::AddToPlaylist,
            )),
            playlist.map(|list| {
                let choice = Choice::RemoveFromPlaylist(list);
                (icons::TRASH, say().remove_from_playlist, choice)
            }),
            Some(download),
            (track.kind == Kind::Episode).then_some(heard),
        ];
        let pages = track.pages.iter().map(|page| {
            let icon = match page.kind {
                PageKind::Artist | PageKind::Channel => icons::ARTIST,
                PageKind::Podcast => icons::PODCAST,
                PageKind::Album | PageKind::Playlist | PageKind::List => icons::ALBUM,
            };
            (icon, &page.name, Choice::Page(page))
        });
        // Songs from the catalog do not know any page of YouTube Music.
        let is_known = track.pages.is_empty();
        let maker = is_known && !track.artist.is_empty();
        let album = is_known && track.album_id != 0 && !track.album.is_empty();
        let known = [
            maker.then_some((icons::ARTIST, &track.artist, Choice::Maker)),
            album.then_some((icons::ALBUM, &track.album, Choice::Album)),
        ];
        // An icon, what it does, and to what.
        let to_do = to_do.into_iter().flatten();
        let to_do = to_do.map(|(icon, label, choice)| (icon, [label, ""], choice));
        let to_see = pages.chain(known.into_iter().flatten());
        let to_see = to_see.map(|(icon, name, choice)| (icon, [say().see, name], choice));
        let choices = to_do.chain(to_see);

        let id = egui::Id::unique("track_menu");
        let mut area = egui::Modal::default_area(id);
        let mut frame = window();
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
        let modal = modal(ctx, area, frame, |ui| {
            ui.set_width(width);
            let (song, _) = ui.allocate_exact_size(egui::vec2(width, 52.0), Sense::hover());
            let cover = Rect::from_min_size(song.min, Vec2::splat(46.0));
            self.paint_cover(ui, track.cover.as_ref(), cover, 8, Fit::Whole);
            let text = cover
                .with_min_x(cover.right() + 11.0)
                .with_max_x(song.right());
            Self::metadata(
                ui,
                text,
                egui::Align::Min,
                Words::new(&track.title, theme::regular(15.0), theme::TEXT),
                1,
                Words::new(&track.artist, theme::regular(12.5), theme::TEXT_DIM),
            );
            gap(ui, 6.0);
            let row = |ui: &mut egui::Ui, icon: &str, label: [&str; 2]| {
                let (row, response) =
                    ui.allocate_exact_size(egui::vec2(width, 48.0), Sense::click());
                gap(ui, 0.0);
                let text = row.with_min_x(row.left() + 57.0);
                let words = label.map(|part| (part, theme::TEXT));
                let words = Words::of(&words, theme::regular(15.5)).within(text.width(), 1);
                let label = words.lay_out(ui.ctx());
                response.widget_info(|| {
                    let label = label.text();
                    egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label)
                });
                if response.hovered() || response.is_pointer_button_down_on() {
                    ui.painter().rect_filled(row, 10, theme::BG_ELEV);
                }
                let icon = Words::new(icon, theme::regular(23.0), theme::TEXT_DIM);
                let place = row.left_center() + egui::vec2(23.0, 0.0);
                icon.paint(ui, place, Align2::CENTER_CENTER);
                let place = Align2::LEFT_CENTER.align_size_within_rect(label.size(), text);
                Self::label(ui, row, place, words, label);
                response.clicked()
            };
            let mut chosen = None;
            // A phone held sideways is not high enough for all of them.
            theme::short_list(screen.height() - 110.0).show(ui, |ui| {
                for (icon, label, choice) in choices {
                    if row(ui, icon, label) {
                        chosen = Some(choice);
                    }
                }
            });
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
                self.notify(|say| say.playlist_removed);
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
        let modal = modal(ctx, area, window(), |ui| {
            ui.set_width(width);
            let row = egui::Layout::left_to_right(egui::Align::Center);
            let close = ui
                .allocate_ui_with_layout(egui::vec2(width, 40.0), row, |ui| {
                    Words::new(title, theme::bold(18.0), theme::TEXT).show(ui);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        Self::icon_button(ui, icons::X, 40.0, theme::TEXT_DIM, say().close)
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
        let open = Self::dialog(ctx, say().add_to_playlist, place, |ui, width| {
            let song = [&*track.title, DOT, &track.artist].map(|part| (part, theme::TEXT_DIM));
            Words::of(&song, theme::regular(14.0)).show_line(ui, true);
            ui.add_space(4.0);
            selected = self.new_playlist(ui);
            theme::short_list(ctx.viewport_rect().height() * 0.35).show(ui, |ui| {
                let room = width - 2.0 * ui.spacing().button_padding.x;
                for list in self.lib.playlists.iter() {
                    let name = [icons::PLAYLIST, "   ", &list.name].map(|part| (part, theme::TEXT));
                    let name = Words::of(&name, theme::regular(14.0)).within(room, 1);
                    let name = name.lay_out(ctx);
                    let size = egui::vec2(width, 42.0);
                    if Self::text_button(ui, size, name, 10, theme::BG_ELEV).clicked() {
                        selected = Some(list.id);
                    }
                }
            });
        });
        if let Some(id) = selected {
            let added = self.lib.add_to_playlist(id, &track);
            self.store.save(&self.lib);
            self.notify(if added {
                |say| say.playlist_added
            } else {
                |say| say.playlist_known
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
        let open = Self::dialog(ctx, say().tunnel, place, |ui, width| {
            let text = |ui: &mut egui::Ui, text: &str| {
                Words::new(text, theme::regular(14.0), theme::TEXT_DIM).show(ui);
            };
            if enabled {
                text(ui, say().tunnel_is_on);
                ui.add_space(4.0);
                text(ui, say().tunnel_off_hint);
            } else {
                text(ui, say().tunnel_about);
                ui.add_space(4.0);
                text(ui, say().tunnel_privacy);
                ui.add_space(4.0);
                let terms = Words::new(say().tunnel_terms, theme::regular(14.0), theme::ACCENT);
                let terms = terms.underlined().within(ui.available_width(), usize::MAX);
                let link = ui.add(egui::Link::new(terms.lay_out(ctx)));
                let new_tab = link.clicked_with_open_in_background();
                if new_tab || link.clicked() {
                    let url = crate::tunnel::WARP_TERMS.into();
                    ctx.open_url(egui::OpenUrl { url, new_tab });
                }
            }
            ui.add_space(8.0);
            let label = match (connecting, enabled) {
                (true, _) => say().tunnel_starting,
                (false, true) => say().tunnel_stop,
                (false, false) => say().tunnel_start,
            };
            let label = Words::new(label, theme::bold(15.0), theme::BG).lay_out(ctx);
            let size = egui::vec2(width, 44.0);
            let button = ui.add_enabled_ui(!connecting && unread.is_none(), |ui| {
                Self::text_button(ui, size, label, 10, theme::ACCENT)
            });
            confirmed = button.inner.clicked();
        });
        if !confirmed {
            if !open && unread.is_none() {
                self.tunnel_dialog = TunnelDialog::Closed;
            }
        } else if let Some(profile) = self.lib.tunnel.take() {
            self.store.save(&self.lib);
            self.engine.disable_tunnel(profile);
            self.tunnel_dialog = TunnelDialog::Closed;
            self.notify(|say| say.tunnel_stopped);
        } else {
            self.tunnel_dialog = TunnelDialog::Connecting;
            self.engine.enable_tunnel();
        }
    }
}

// --- the language ------------------------------------------------------

impl EsoundApp {
    /// Each one is called what those who speak it call it.
    fn language_modal(&mut self, ctx: &egui::Context) {
        if !self.choosing_language {
            return;
        }
        let mut chosen = None;
        let place = egui::Align2::CENTER_CENTER;
        self.choosing_language = Self::dialog(ctx, say().language, place, |ui, width| {
            let known = Language::ALL.map(Some);
            theme::short_list(ctx.viewport_rect().height() - 160.0).show(ui, |ui| {
                for language in [None].into_iter().chain(known) {
                    let name = language.map_or(say().system_language, |one| one.texts().name);
                    let (fill, color) = if self.lib.language == language {
                        (theme::ACCENT, theme::BG)
                    } else {
                        (theme::BG_ELEV, theme::TEXT)
                    };
                    let name = Words::new(name, theme::regular(14.0), color).lay_out(ctx);
                    let size = egui::vec2(width, 42.0);
                    if Self::text_button(ui, size, name, 10, fill).clicked() {
                        chosen = Some(language);
                    }
                }
            });
        });
        if let Some(language) = chosen {
            self.choosing_language = false;
            self.lib.language = language;
            self.store.save(&self.lib);
            self.speak();
        }
    }

    /// Follow what the listener chose, or else the system, whose language can
    /// change while the app is out of sight.
    fn speak(&mut self) {
        if !language::speak(self.lib.language) {
            return;
        }
        crate::media_session::follow_language();
        self.to_continue.title = Text::new_static(say().go_on_listening);
        // What comes from the services speaks it as well. Until that is here,
        // or without a connection, the old answers stay.
        for (part, shelf) in &mut self.home {
            if let Ok(shelf) = shelf {
                shelf.title = Text::new_static(part.title());
            }
            self.engine.load_home(*part);
        }
        if !self.submitted_query.is_empty() {
            self.engine.search(self.submitted_query.clone());
        }
        self.reload_pages();
    }
}

// --- helpers -----------------------------------------------------------

/// What the listener can do about an update that failed.
fn why_no_update(error: &anyhow::Error) -> Phrase {
    use std::io::ErrorKind::{PermissionDenied, StorageFull};
    // Of Android's `PackageInstaller`.
    const BLOCKED: i32 = 2;
    const STORAGE: i32 = 6;
    let refused = error.downcast_ref().map(|Refused(why)| *why);
    let file = error.downcast_ref().map(std::io::Error::kind);
    match (refused, file) {
        (Some(BLOCKED), _) => |say| say.update_blocked,
        (Some(STORAGE), _) | (_, Some(StorageFull)) => |say| say.update_no_space,
        (_, Some(PermissionDenied)) => |say| say.update_no_access,
        _ if is_offline(error) => |say| say.update_offline,
        _ => |say| say.update_failed,
    }
}

/// Whether a request never got as far as the server.
fn is_offline(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .any(|e| e.is_connect() || e.is_timeout())
}

/// The next widget comes after this space, and not after the usual one. A `Ui`
/// that changes its spacing copies the whole style, in every frame.
fn gap(ui: &mut egui::Ui, space: f32) {
    let usual = ui.spacing().item_spacing;
    let is_row = ui.layout().is_horizontal();
    ui.add_space(space - if is_row { usual.x } else { usual.y });
}

/// The cover that was out of sight the longest, among those of a kind.
fn oldest(
    covers: &mut Covers,
    is_one: impl Fn(&CoverState) -> bool,
) -> Option<(&Text, &mut CoverState)> {
    let covers = covers.iter_mut().filter(|(_, (state, _))| is_one(state));
    let (url, (state, _)) = covers.min_by_key(|(_, (_, frame))| *frame)?;
    Some((url, state))
}

/// Ask for artwork once, and return it if it is here. `own` is the link for
/// those who keep it.
fn load_cover<'a>(
    covers: &'a mut Covers,
    engine: &Engine,
    this_frame: u64,
    url: &str,
    own: impl Fn() -> Text,
) -> Option<&'a mut Artwork> {
    if url.is_empty() {
        return None;
    }
    if !covers.contains_key(url) {
        let url = own();
        covers.insert(url.clone(), (CoverState::Loading, 0));
        engine.fetch_cover(url);
    }
    let (state, frame) = covers.get_mut(url)?;
    *frame = this_frame;
    if let CoverState::Packed(file) = state {
        engine.unpack_cover(own(), std::mem::take(file));
        *state = CoverState::Loading;
    }
    match state {
        CoverState::Ready(artwork) => Some(artwork),
        _ => None,
    }
}

/// Artwork in its place, or a mark as long as it is not here. What it leaves
/// free of the place gets its main colour.
fn paint_picture(
    ui: &egui::Ui,
    artwork: Option<&mut Artwork>,
    mut place: Rect,
    mut radius: u8,
    fit: Fit,
) {
    let Some(artwork) = artwork else {
        ui.painter().rect_filled(place, radius, theme::BG_ELEV);
        let size = (place.size().min_elem() * 0.35).max(14.0);
        let mark = Words::new(icons::MUSIC_NOTES, theme::regular(size), theme::TEXT_FAINT);
        mark.paint(ui, place.center(), Align2::CENTER_CENTER);
        return;
    };
    let size = artwork.texture.resolution_vec2();
    let picture = size * fit.zoom(size, place.size());
    let free = ((place.size() - picture) / 2.0).max_elem();
    // Less than a pixel is only a matter of rounding.
    if free * ui.pixels_per_point() >= 1.0 {
        ui.painter().rect_filled(place, radius, artwork.tint);
        place = Rect::from_center_size(place.center(), picture);
        // Its corners stay within those of the place.
        radius = (f32::from(radius) - free).max(0.0) as u8;
    }
    let part = place.size() / (size * Fit::Fill.zoom(size, place.size()));
    let part = Rect::from_center_size(egui::pos2(0.5, 0.5), part);
    // Nearly always, it is the same as in the last frame.
    if artwork.brush.uv != part {
        artwork.brush = Arc::new(Brush {
            uv: part,
            ..*artwork.brush
        });
    }
    paint_texture(ui, &artwork.brush, place, radius);
}

/// The icon of the app, and what paints it.
fn load_icon(ctx: &egui::Context, icon: &egui::IconData) -> (egui::TextureHandle, Arc<Brush>) {
    let size = [icon.width as usize, icon.height as usize];
    let icon = egui::ColorImage::from_rgba_unmultiplied(size, &icon.rgba);
    // Much smaller on the screen than in the file.
    let smooth = egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
    let texture = ctx.load_texture("", icon, smooth);
    let brush = whole(&texture);
    (texture, brush)
}

/// All of a picture.
fn whole(texture: &egui::TextureHandle) -> Arc<Brush> {
    Arc::new(Brush {
        fill_texture_id: texture.id(),
        uv: Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
    })
}

/// The image of egui makes such a brush in every frame.
fn paint_texture(ui: &egui::Ui, brush: &Arc<Brush>, place: Rect, radius: u8) {
    let place = place.round_to_pixels(ui.pixels_per_point());
    ui.painter().add(RectShape {
        brush: Some(Arc::clone(brush)),
        ..RectShape::filled(place, radius, Color32::WHITE)
    });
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

/// What a window in the middle of the screen looks like.
fn window() -> Frame {
    Frame::new()
        .fill(theme::BG_PANEL)
        .corner_radius(18)
        .inner_margin(16)
}

/// Show a window above everything else.
fn modal<R>(
    ctx: &egui::Context,
    area: egui::Area,
    frame: Frame,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::ModalResponse<R> {
    let id = area.layer().id;
    let modal = egui::Modal::new(id).area(area).frame(frame);
    let modal = modal.backdrop_color(BACKDROP);
    let modal = modal.show(ctx, |ui| words::appearing(ui, contents));
    // egui places it by the size that it had when it was last drawn. If it has
    // another one now, such as a menu with more entries, draw it again.
    let size = modal.response.rect.size();
    if ctx.data(|data| data.get_temp(id)) != Some(size) {
        ctx.data_mut(|data| data.insert_temp(id, size));
        ctx.request_discard("a dialog has another size");
        ctx.request_repaint();
    }
    modal
}

// --- what the window calls --------------------------------------------

#[cfg(not(any(windows, target_os = "android")))]
impl eframe::App for EsoundApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.before(ctx, input);
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.logic(ctx);
        if self.has_let_go()
            && let Some(gl) = frame.gl()
        {
            // SAFETY: the last frame was drawn with it on this thread.
            unsafe { eframe::glow::HasContext::finish(&**gl) };
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.ui(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.end();
    }
}

impl EsoundApp {
    /// egui is about to get the input.
    pub(crate) fn before(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.letters.tell(input);
        let window = input.viewport();
        // A phone has none while the app is in the background.
        let monitor = window.monitor_size.filter(|size| size.min_elem() > 0.0);
        if let (Some(monitor), Some(scale)) = (monitor, window.native_pixels_per_point) {
            let monitor = monitor * scale * ctx.zoom_factor();
            self.pixels = monitor.x * monitor.y;
        }
    }

    /// Whatever draws nothing. It comes before every frame, and goes on without
    /// one while the window is hidden or minimized.
    pub(crate) fn logic(&mut self, ctx: &egui::Context) {
        // Apply transport commands from the Android media session
        // (lock screen / notification buttons) first so the rest of
        // the frame sees the updated state.
        self.queue = self.engine.queue();
        self.drain_media_events();
        self.handle_events(ctx);
        #[cfg(windows)]
        self.follow_tray(ctx);

        if self.playing
            && !self.loading_audio
            && let Some(player) = self.player.as_ref()
            && player.is_empty()
        {
            // The player goes on to the next song by itself.
            self.playing = false;
            if player.stream_failed() {
                self.resume_at = player.position();
                self.playback_error = Some(|say| say.interrupted);
                self.notify(|say| say.interrupted_hint);
            }
        }
        if self.playing && self.player.as_ref().is_some_and(|p| !p.is_paused()) {
            // Whatever moves with the song asks for its own next frame. This
            // one is for what comes unannounced, like a stream that stalls.
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        // Keep the system media session in sync.
        self.sync_media_session(false);
        #[cfg(windows)]
        self.tell_tray();

        // A minimized window only gets this far, but it takes one more frame to
        // let go of pictures.
        let minimized = ctx.input(|i| i.viewport().visible()) == Some(false);
        if minimized && !self.minimized {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }
        self.minimized = minimized;
    }

    /// Whether pictures have gone that the graphics card still holds. Without
    /// more frames, it does so until it is told to give them back. This is only
    /// true once.
    #[cfg(not(target_os = "android"))]
    pub(crate) fn has_let_go(&mut self) -> bool {
        std::mem::take(&mut self.unfinished)
    }

    /// The graphics card has none of the pictures any more, as after an update of
    /// its driver, or when the app comes back on a phone.
    #[cfg(any(windows, target_os = "android"))]
    pub(crate) fn start_afresh(&mut self, ctx: &egui::Context) {
        (self.icon_texture, self.icon) = load_icon(ctx, &theme::icon());
        self.put_away(ctx);
    }

    pub(crate) fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // There can be frames that nobody sees. The one that closes the
        // window is still on the screen.
        if self.hidden && !ctx.input(|i| i.viewport().close_requested()) {
            if self.letters.shrink() {
                self.letters.start_over(&ctx);
            }
            self.put_away(&ctx);
            return;
        }
        self.take_out(&ctx);
        self.letters.begin(&ctx);
        self.draw(ui);
        self.letters.end(&ctx);
        #[cfg(windows)]
        self.tell_tray();
        if ctx.will_discard() {
            return;
        }
        // The last frame looks like any other. When the app comes back, all of
        // it is still there.
        if self.minimized {
            self.put_away(&ctx);
        }
    }

    pub(crate) fn end(&mut self) {
        self.engine.shared().keep_place();
    }
}

impl EsoundApp {
    /// With an icon next to the clock, closing the window only hides it.
    #[cfg(windows)]
    pub(crate) fn with_tray(mut self, calls: Calls, ctx: &egui::Context) -> Self {
        self.tray = Tray::new(calls, ctx.clone())
            .inspect_err(|e| log::warn!("notification area: {e:#}"))
            .ok();
        self
    }

    /// Do what the listener wants from the icon, or from closing the window.
    #[cfg(windows)]
    fn follow_tray(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand::{CancelClose, Focus, Minimized, Visible};
        while let Some(order) = self.tray.as_ref().and_then(Tray::poll) {
            match order {
                Order::Show => {
                    // The window opens after this frame, with all that is new.
                    if std::mem::take(&mut self.hidden) {
                        self.catch_up();
                    }
                    for command in [Visible(true), Minimized(false), Focus] {
                        ctx.send_viewport_cmd(command);
                    }
                }
                Order::PlayOrPause => self.toggle_playback(),
                Order::Next => _ = self.next_track(),
                Order::Previous => _ = self.prev_track(),
                Order::Quit => self.quit(ctx),
            }
        }
        let close = ctx.input(|i| i.viewport().close_requested());
        if close && self.tray.as_ref().is_some_and(Tray::is_there) {
            self.hidden = true;
            ctx.send_viewport_cmd(CancelClose);
            ctx.send_viewport_cmd(Visible(false));
        }
    }

    /// The window may have been closed for days. Whoever opens it wants to see
    /// what is new, as after a start.
    #[cfg(windows)]
    fn catch_up(&mut self) {
        for part in HomePart::ALL {
            self.engine.load_home(part);
        }
        if let UpdateState::Idle = self.update {
            self.update = UpdateState::Checking;
            self.engine.check_update();
        }
    }

    #[cfg(windows)]
    fn tell_tray(&self) {
        if let Some(tray) = &self.tray {
            let paused = self.player.as_ref().is_none_or(|p| p.is_paused());
            let playing = self.playing && !paused;
            tray.tell(self.displayed_track(), playing, !self.loading_audio);
        }
    }

    /// End the app, and not only hide its window.
    #[cfg(not(target_os = "android"))]
    fn quit(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            self.tray = None;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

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
        words::begin(&ctx);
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
        self.language_modal(&ctx);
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
        let Some((text, until)) = &mut self.notice else {
            return;
        };
        let (text, now) = (text(say()), Instant::now());
        let until = until.get_or_insert(now + Duration::from_secs(4));
        let Some(rest) = until.checked_duration_since(now) else {
            self.notice = None;
            return;
        };
        ctx.request_repaint_after(rest);
        let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("toast"));
        let painter = ctx.layer_painter(layer);
        let screen = ctx.viewport_rect() - insets(ctx);
        let width = (screen.width() - 64.0).min(420.0);
        let text = Words::new(text, theme::regular(14.0), theme::BG).low();
        let text = text.within(width, usize::MAX).lay_out(ctx);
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
        words::draw(&painter, rect.min + egui::vec2(16.0, 10.0), text);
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
