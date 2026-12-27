//! The UI without a window, a network or a speaker. The tests find controls by
//! the names that a screen reader would say, and tap or drag them.

use super::now_playing::LyricsState;
use super::*;
use crate::cover::Cover;
use crate::lyrics::Lyrics;
use egui::{Event, Pos2, vec2};
use std::alloc::{GlobalAlloc, System};
use std::cell::Cell;
use std::sync::LazyLock;

const TOTAL: Duration = Duration::from_secs(200);
/// How much of a song a phone takes in advance.
const HELD: Duration = Duration::from_millis(44);

pub(super) fn playback(track: &Arc<SavedTrack>, position: Duration) -> Option<Playback> {
    Some(Playback {
        track: Arc::clone(track),
        position,
        held: HELD,
        total: TOTAL,
        paused: false,
        loading: false,
        ready: true,
    })
}

/// Its audio is a file, so playing it needs no network either.
fn track(id: u64) -> SavedTrack {
    SavedTrack {
        title: format!("Música {id}").into(),
        artist: "Um artista com um nome bem comprido para uma linha só".into(),
        local_path: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").into()),
        ..DzTrack {
            id,
            duration: 200,
            ..Default::default()
        }
        .into()
    }
}

fn tracks(ids: std::ops::RangeInclusive<u64>) -> Vec<Arc<SavedTrack>> {
    ids.map(track).map(Arc::new).collect()
}

fn episode(id: u64) -> SavedTrack {
    SavedTrack {
        title: format!("Episódio {id}, com um título que precisa de duas linhas inteiras").into(),
        artist: "Conversa".into(),
        kind: Kind::Episode,
        note: "há 5 dias".into(),
        pages: [link(PageKind::Podcast, "Conversa")].into(),
        ..track(id)
    }
}

struct Device {
    ctx: egui::Context,
    app: EsoundApp,
    size: Vec2,
    full_screen: bool,
    time: f64,
    /// Name and place of everything on the screen.
    widgets: Vec<(String, Rect)>,
    /// Each text and icon, where it is painted, and what cuts it off.
    texts: Vec<(String, Rect, Rect)>,
    /// The colors that a text begins with.
    colors: HashMap<String, HashSet<Color32>>,
    /// Each picture, what can be seen of it from 0 to 1, and where.
    pictures: Vec<(egui::TextureId, Rect, Rect)>,
}

/// Entries that nobody has to load a picture for.
fn cards(names: std::ops::RangeInclusive<u32>) -> Vec<Card> {
    let card = |i| Card {
        title: format!("Disco {i}").into(),
        subtitle: "Alguém".into(),
        cover: None,
        shape: Shape::Square,
        link: Link::Page(link(PageKind::Album, &format!("Disco {i}"))),
    };
    names.map(card).collect()
}

fn link(kind: PageKind, name: &str) -> PageLink {
    PageLink {
        kind,
        name: name.into(),
        id: format!("id of {name}").into(),
        params: Text::default(),
    }
}

/// What the window has as well.
fn icon() -> &'static egui::IconData {
    static ICON: LazyLock<egui::IconData> = LazyLock::new(theme::icon);
    &ICON
}

impl Device {
    /// The third of six songs is playing.
    fn new(size: Vec2) -> Self {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        let nowhere = crate::http::nowhere().unwrap();
        let engine = Engine::with(ctx.clone(), nowhere).unwrap();
        // Nothing is saved here unless a test asks for it.
        let store = Store::at(&std::env::temp_dir().join("esound-ui-test"));
        let mut app = EsoundApp::with(&ctx, engine, store, None, icon());
        app.lib = Library::default();
        let releases = Shelf::of_cards("Lançamentos", Layout::Sideways, cards(1..=24));
        let chart = Shelf::of_tracks("Em alta", tracks(1..=30), Follow::Radio);
        app.home = vec![
            (HomePart::Releases, Ok(releases)),
            (HomePart::Chart, Ok(chart)),
        ];
        app.engine
            .set_queue(tracks(1..=6).into(), 2, Follow::Nothing);
        app.fake_position = Some(Duration::from_secs(12));
        let lyrics = (0..20).map(|i| format!("[00:{:02}.00] Verso {i}\n", i * 3));
        for id in 1..=6 {
            let lyrics = Lyrics::parse(lyrics.clone().collect());
            let state = LyricsState::Ready(lyrics);
            app.now_playing.lyrics.insert(id, state);
        }
        let mut device = Self {
            ctx,
            app,
            size,
            full_screen: false,
            time: 0.0,
            widgets: Vec::new(),
            texts: Vec::new(),
            colors: HashMap::new(),
            pictures: Vec::new(),
        };
        device.settle();
        device
    }

    fn phone() -> Self {
        Self::new(vec2(384.0, 832.0))
    }

    fn draw(&mut self, events: Vec<Event>) -> egui::FullOutput {
        self.time += 1.0 / 60.0;
        self.app.queue = self.app.engine.queue();
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let window = input.viewports.entry(egui::ViewportId::ROOT);
        window.or_default().fullscreen = Some(self.full_screen);
        let mut output = self.ctx.run_ui(input, |ui| self.app.draw(ui));
        output.textures_delta.clear();
        output
    }

    /// How many copies it takes to draw, as long as no screen reader listens.
    fn copies_to_draw(&mut self) -> usize {
        self.ctx.disable_accesskit();
        copies();
        self.draw(Vec::new());
        self.ctx.enable_accesskit();
        copies()
    }

    /// Draw once. Returns whether something is still moving.
    fn frame(&mut self, events: Vec<Event>) -> bool {
        let output = self.draw(events);
        self.texts.clear();
        self.colors.clear();
        self.pictures.clear();
        for painted in &output.shapes {
            if let egui::Shape::Rect(shape) = &painted.shape
                && let Some(picture) = &shape.brush
            {
                let seen = (picture.fill_texture_id, picture.uv, shape.rect);
                self.pictures.push(seen);
            }
            let egui::Shape::Text(text) = &painted.shape else {
                continue;
            };
            let words = text.galley.text().to_owned();
            // Whoever has laid it out keeps it, and the frame only shares it.
            let is_shared = Arc::strong_count(&text.galley) > 1;
            assert!(is_shared, "the frame has a copy of '{words}'");
            if let Some(start) = text.galley.job.sections.first() {
                let colors = self.colors.entry(words.clone()).or_default();
                colors.insert(start.format.color);
            }
            let place = text.visual_bounding_rect();
            self.texts.push((words, place, painted.clip_rect));
        }
        let update = output.platform_output.accesskit_update.unwrap();
        let nodes: HashMap<_, _> = update.nodes.into_iter().collect();
        self.widgets.clear();
        // In the order that a screen reader follows.
        let mut rest = vec![update.tree.unwrap().root];
        while let Some(node) = rest.pop().and_then(|id| nodes.get(&id)) {
            rest.extend(node.children().iter().rev());
            if let (Some(name), Some(b)) = (node.label().or(node.value()), node.bounds()) {
                let [left, top, right, bottom] = [b.x0, b.y0, b.x1, b.y1].map(|v| v as f32);
                let rect = Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
                self.widgets.push((name.to_owned(), rect));
            }
        }
        let window = &output.viewport_output[&egui::ViewportId::ROOT];
        for command in &window.commands {
            if let egui::ViewportCommand::Fullscreen(full) = command {
                self.full_screen = *full;
            }
        }
        window.repaint_delay.is_zero()
    }

    /// Let animations finish.
    fn settle(&mut self) {
        let mut frames = 0;
        while self.frame(Vec::new()) {
            frames += 1;
            if self.is_waiting() && frames > 30 {
                return;
            }
            assert!(frames < 300, "the UI never comes to rest");
        }
    }

    /// Whether something turns on the screen until an answer arrives.
    fn is_waiting(&self) -> bool {
        let opened = match self.app.screen {
            Screen::Page(number) => self.app.pages.get(&number),
            _ => None,
        };
        let home = self.app.home.iter();
        let home = home.filter_map(|(_, shelf)| shelf.as_ref().err());
        let mut awaited = self.app.awaited.values().chain(home);
        opened.is_some_and(|page| !page.is_here())
            || awaited.any(|state| *state == Awaited::Loading)
    }

    fn find(&self, name: &str) -> Option<Rect> {
        let named = |(label, _): &&(String, Rect)| label == name;
        self.widgets.iter().rfind(named).map(|(_, rect)| *rect)
    }

    /// Whether all of this text can be seen.
    fn shows(&self, text: &str) -> bool {
        let mut texts = self.texts.iter().filter(|(t, ..)| t == text);
        texts.any(|(_, place, clip)| clip.contains_rect(*place))
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }

    fn tap(&mut self, name: &str) {
        let screen = Rect::from_min_size(Pos2::ZERO, self.size);
        let named = |(label, rect): &&(String, Rect)| {
            // Parts of a list are beside the screen.
            label == name && screen.contains(rect.center())
        };
        let Some((_, place)) = self.widgets.iter().rfind(named) else {
            let names: Vec<_> = self.widgets.iter().map(|(name, _)| name).collect();
            panic!("no {name:?} in {names:?}");
        };
        self.tap_at(place.center());
    }

    /// Tap a button that every row has.
    fn tap_in_row(&mut self, row: &str, name: &str) {
        let named = |name| {
            let widgets = self.widgets.iter();
            widgets.filter(move |(label, _)| label == name)
        };
        // The row and the text in it have the same name.
        let is_in_row = |pos| named(row).any(|(_, rect)| rect.contains(pos));
        let mut buttons = named(name).map(|(_, rect)| rect.center());
        let button = buttons.find(|pos| is_in_row(*pos)).unwrap();
        self.tap_at(button);
    }

    fn tap_at(&mut self, pos: Pos2) {
        self.frame(vec![Event::PointerMoved(pos), Self::button(pos, true)]);
        self.frame(vec![Self::button(pos, false), Event::PointerGone]);
        self.settle();
    }

    fn drag(&mut self, from: Pos2, by: Vec2) {
        self.stroke(from, by, |_, _| None);
    }

    /// The same with a finger, which also reports as a touch.
    fn swipe(&mut self, from: Pos2, by: Vec2) {
        self.stroke(from, by, |phase, pos| {
            Some(Event::Touch {
                device_id: egui::TouchDeviceId(1),
                id: egui::TouchId(1),
                phase,
                pos,
                force: None,
            })
        });
    }

    fn stroke(
        &mut self,
        from: Pos2,
        by: Vec2,
        touch: impl Fn(egui::TouchPhase, Pos2) -> Option<Event>,
    ) {
        use egui::TouchPhase::{End, Move, Start};
        let mut send = |phase, pos, button: Option<Event>| {
            let moved = Event::PointerMoved(pos);
            let events = touch(phase, pos).into_iter().chain([moved]).chain(button);
            self.frame(events.collect());
        };
        send(Start, from, Some(Self::button(from, true)));
        // It rests at the end, so nothing goes on by itself afterwards.
        for step in 1..=18 {
            let pos = from + by * (step as f32 / 10.0).min(1.0);
            send(Move, pos, None);
        }
        let to = from + by;
        send(End, to, Some(Self::button(to, false)));
        self.frame(vec![Event::PointerGone]);
        self.settle();
    }

    /// Tap something that opens a page, and let this one arrive.
    fn open(&mut self, name: &str, page: Page) {
        self.tap(name);
        assert!(matches!(self.app.screen, Screen::Page(_)), "{name}");
        self.app.install_page(self.app.last_page, Ok(page));
        self.settle();
    }

    /// Turn the wheel over the middle of the screen.
    fn scroll(&mut self, distance: f32) {
        let middle = (self.size / 2.0).to_pos2();
        self.frame(vec![Event::PointerMoved(middle)]);
        self.frame(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, distance),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        }]);
        self.settle();
    }

    fn press(&mut self, key: egui::Key) {
        self.frame(vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }]);
        self.settle();
    }

    fn type_text(&mut self, text: &str) {
        self.frame(vec![Event::Text(text.into())]);
        self.settle();
    }

    /// These are all on the screen, large enough and beside each other.
    fn fits(&self, names: &[&str], state: &str) {
        let screen = Rect::from_min_size(Pos2::ZERO, self.size).expand(0.1);
        let controls = names.iter().map(|&name| match self.find(name) {
            Some(rect) => (name, rect),
            None => panic!("no {name:?} on {:?}, {state}", self.size),
        });
        let controls: Vec<_> = controls.collect();
        for (i, (name, rect)) in controls.iter().enumerate() {
            let place = format!("{name:?} at {rect:?} on {:?}, {state}", self.size);
            assert!(screen.contains_rect(*rect), "{place}");
            assert!(rect.width() >= 34.0 && rect.height() >= 28.0, "{place}");
            for (other, rect2) in &controls[..i] {
                let common = rect.intersect(*rect2);
                assert!(!common.is_positive(), "{place} covers {other:?}");
            }
        }
    }

    fn position(&self) -> u64 {
        self.app.fake_position.unwrap().as_secs()
    }

    fn playing(&self) -> u64 {
        self.app.engine.queue().current().unwrap().id
    }
}

#[test]
fn the_controls_fit_on_every_screen() {
    for (width, height) in [
        (320.0, 568.0),
        (360.0, 640.0),
        (384.0, 832.0),
        (411.0, 731.0),
        (568.0, 320.0),
        (760.0, 520.0),
        (832.0, 384.0),
        (1040.0, 720.0),
        (1920.0, 1080.0),
    ] {
        let mut device = Device::new(vec2(width, height));
        device.app.now_playing.open();
        device.settle();
        let common = [
            "Fechar",
            "Favoritar",
            "Posição na música",
            "Anterior",
            "Pausar",
            "Próxima",
            "A seguir",
        ];
        for pane in ["", "Letra", "A seguir"] {
            if !pane.is_empty() {
                device.tap(pane);
            }
            device.fits(&[&common[..], &["Letra"]].concat(), pane);
        }
        let episodes = [episode(7), episode(8)].map(Arc::new);
        let engine = &device.app.engine;
        engine.set_queue(episodes.to_vec().into(), 0, Follow::Nothing);
        device.settle();
        let more = ["Voltar 15 segundos", "Avançar 15 segundos", "Sobre"];
        device.fits(&[&common[..], &more].concat(), "an episode");
    }
}

#[test]
fn the_cover_grows_with_the_window() {
    // The line of the position is as wide as the cover above it.
    let width = |width, height| {
        let mut device = Device::new(vec2(width, height));
        device.app.now_playing.open();
        device.settle();
        device.find("Posição na música").unwrap().width()
    };
    let small = width(1040.0, 720.0);
    assert!(width(1920.0, 1009.0) > 1.6 * small);
    assert!(width(2560.0, 1400.0) > 2.4 * small);
    // A square one gets no wider in a window that is low.
    assert!(width(1920.0, 720.0) < 1.2 * small);
}

#[test]
fn the_position_can_be_changed_in_the_player() {
    let mut device = Device::phone();
    device.tap("Abrir o player");
    let line = device.find("Posição na música").unwrap();
    // Nothing moves until the finger lifts.
    let start = line.left_center() + vec2(20.0, 0.0);
    device.drag(start, vec2(line.width() / 2.0 - 20.0, 30.0));
    assert_eq!(device.position(), 100);
    device.tap("Posição na música");
    assert_eq!(device.position(), 100);
}

#[test]
fn lyrics_follow_the_song_and_lead_to_any_line() {
    let mut device = Device::phone();
    device.tap("Abrir o player");
    // The line being sung is already below the cover, with the next one.
    assert!(device.find("Verso 4").is_some() && device.find("Verso 5").is_some());
    device.tap("Letra");
    let height = |device: &Device, line| device.find(line).unwrap().center().y;
    device.app.fake_position = Some(Duration::from_secs(24));
    device.settle();
    let middle = height(&device, "Verso 8");
    device.app.fake_position = Some(Duration::from_secs(30));
    device.settle();
    assert!((height(&device, "Verso 10") - middle).abs() < 2.0);

    device.tap("Verso 11");
    assert_eq!(device.position(), 33);
    assert!((height(&device, "Verso 11") - middle).abs() < 2.0);

    // Whoever scrolls away gets some time to read.
    device.app.now_playing.browse(device.time);
    device.app.fake_position = Some(Duration::from_secs(39));
    device.settle();
    assert!(height(&device, "Verso 13") > middle + 60.0);
    device.time += 4.0;
    device.settle();
    assert!((height(&device, "Verso 13") - middle).abs() < 2.0);

    // The first line and the last one stay where they are, and nothing moves.
    for (at, line) in [(0, "Verso 1"), (54, "Verso 19")] {
        device.app.fake_position = Some(Duration::from_secs(at));
        device.settle();
        let before = height(&device, line);
        device.app.fake_position = Some(Duration::from_secs(at + 3));
        let frames = (1..).find(|_| !device.frame(Vec::new())).unwrap();
        assert!(frames <= 2, "{frames} frames for a line that does not move");
        assert_eq!(height(&device, line), before);
    }

    device.tap("Ver a capa");
    assert!(device.find("Verso 16").is_none());
}

#[test]
fn the_position_is_drawn_once_for_each_point() {
    let ctx = egui::Context::default();
    let wait = |playback: Option<Playback>, width| {
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            if let Some(playback) = &playback {
                playback.draw_at_next_point(ui.ctx(), width);
            }
        });
        output.textures_delta.clear();
        output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    };
    while wait(None, 0.0).is_zero() {}
    let song = Arc::new(track(1));
    for width in [344.0, 1900.0] {
        let mut heard = Duration::from_secs(12);
        let mut last = None;
        // It holds more or less than that, whenever somebody looks.
        for held in [44, 3, 20, 0, 40, 31].repeat(30) {
            let position = heard + Duration::from_millis(held);
            let playback = playback(&song, position).unwrap();
            let point = (playback.progress() * width) as u32;
            assert_ne!(last.replace(point), Some(point), "{heard:?} on {width}");
            // No clock wakes anybody too soon.
            heard += wait(Some(playback), width) + Duration::from_micros(500);
        }
    }
}

#[test]
fn a_song_further_down_the_queue_can_be_chosen() {
    let mut device = Device::phone();
    device.tap("Abrir o player");
    device.tap("A seguir");
    assert!(device.find("Música 2").is_none(), "it already played");
    device.tap("Música 5");
    assert_eq!(device.playing(), 5);
    device.tap("Música 6");
    assert_eq!(device.playing(), 6);
    assert!(device.find("Nada mais na fila").is_some());
}

#[test]
fn songs_can_be_taken_out_of_the_queue() {
    let mut device = Device::phone();
    device.tap("Abrir o player");
    device.tap("A seguir");
    device.tap_in_row("Música 5", "Remover da fila");
    assert!(device.find("Música 5").is_none());
    assert_eq!(device.playing(), 3);
    device.tap("Próxima");
    assert_eq!(device.playing(), 4);
    // The next row moves up, under the same finger.
    let place = device.find("Remover da fila").unwrap().center();
    device.tap_at(place);
    assert!(device.find("Nada mais na fila").is_some());
    device.tap("Próxima");
    assert_eq!(device.playing(), 4);
}

#[test]
fn results_tell_versions_of_a_song_apart() {
    let mut device = Device::phone();
    let version = |id, title: &str, album: &str| SavedTrack {
        title: title.into(),
        album: album.into(),
        artist: "Dupla".into(),
        ..track(id)
    };
    let video = SavedTrack {
        youtube_id: Some("3mheNafgN80".into()),
        ..version(3, "Ao vivo", "")
    };
    let versions = [
        version(1, "Canção", "Canção"),
        version(2, "Canção", "Um álbum"),
        video,
    ];
    device.app.show_results(SearchResults {
        tracks: versions.map(Arc::new).into(),
        ..Default::default()
    });
    device.app.search_query = "canção".into();
    device.app.submitted_query = "canção".into();
    device.tap("Buscar");
    for subtitle in ["Dupla", "Dupla  ·  Um álbum", "Dupla  ·  Vídeo"] {
        assert!(device.find(subtitle).is_some(), "{subtitle}");
    }
}

#[test]
fn swipes_change_the_song_or_close_the_player() {
    let mut device = Device::phone();
    device.tap("Abrir o player");
    let cover = egui::pos2(200.0, 250.0);
    device.drag(cover, vec2(-150.0, 20.0));
    assert_eq!(device.playing(), 4);
    device.drag(cover, vec2(150.0, 20.0));
    assert_eq!(device.playing(), 3);
    // Too short to mean anything.
    device.drag(cover, vec2(-30.0, 0.0));
    device.drag(cover, vec2(0.0, 60.0));
    assert_eq!(device.playing(), 3);
    assert!(device.app.now_playing.is_open());
    device.drag(cover, vec2(20.0, 300.0));
    assert!(device.find("Abrir o player").is_some());
    let mini = device.find("Abrir o player").unwrap();
    device.drag(mini.center(), vec2(0.0, -100.0));
    assert!(device.app.now_playing.is_open());
    // A mouse can leave the window at the bottom.
    device.drag(cover, vec2(0.0, 900.0));
    device.tap("Abrir o player");
    assert!(device.find("Letra").is_some());
}

#[test]
fn back_closes_one_thing_at_a_time() {
    let mut device = Device::phone();
    device.app.lib.create_playlist("Festa");
    device.tap("Biblioteca");
    device.tap("Playlists");
    device.tap("Festa");
    device.tap("Abrir o player");
    device.tap("Letra");
    device.tap("Mais opções");
    let state = |device: &Device| {
        (
            device.find("Adicionar à playlist").is_some(),
            device
                .find("Verso 4")
                .is_some_and(|line| line.width() > 300.0),
            device.app.now_playing.is_open(),
            device.app.screen,
        )
    };
    let playlist = Screen::Playlist(1);
    assert_eq!(state(&device), (true, true, true, playlist));
    for expected in [
        (false, true, true, playlist),
        (false, false, true, playlist),
        (false, false, false, playlist),
        (false, false, false, Screen::Library),
        (false, false, false, Screen::Home),
        (false, false, false, Screen::Home),
    ] {
        device.press(egui::Key::BrowserBack);
        assert_eq!(state(&device), expected);
    }
}

/// Android brings the app to the front, and that is all that it does.
#[test]
fn a_tap_on_the_notification_shows_the_song() {
    let mut device = Device::phone();
    device.tap("Biblioteca");
    device.app.show_player();
    device.settle();
    device.tap("Letra");
    // Whoever reads along goes on doing so.
    device.app.show_player();
    device.settle();
    let verse = device.find("Verso 4").unwrap();
    assert!(verse.width() > 300.0);
    device.press(egui::Key::BrowserBack);
    device.press(egui::Key::BrowserBack);
    assert!(!device.app.now_playing.is_open());
    assert_eq!(device.app.screen, Screen::Library);

    let engine = &device.app.engine;
    engine.set_queue(Arc::default(), 0, Follow::Nothing);
    device.settle();
    device.app.show_player();
    assert!(!device.app.now_playing.is_open());
}

/// The window closes, the music goes on, and an icon brings the window back.
#[cfg(windows)]
mod tray {
    use super::*;
    use crate::tray::{Order, Tray};
    use egui::ViewportCommand::{self, CancelClose, Close, Focus, Minimized, Visible};

    impl Device {
        fn on_a_computer() -> Self {
            Self::new(vec2(1040.0, 720.0))
        }

        /// A frame as eframe runs it, in which somebody may close the window.
        /// Returns what the window has to do, and whether anything is drawn.
        fn run(&mut self, close: bool) -> (Vec<ViewportCommand>, bool) {
            self.time += 1.0 / 60.0;
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
                time: Some(self.time),
                ..Default::default()
            };
            let window = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            window
                .events
                .extend(close.then_some(egui::ViewportEvent::Close));
            let mut output = self.ctx.run_ui(input, |ui| {
                self.app.logic(ui.ctx());
                self.app.ui(ui);
            });
            output.textures_delta.clear();
            let window = &output.viewport_output[&egui::ViewportId::ROOT];
            (window.commands.clone(), !output.shapes.is_empty())
        }

        fn told(&self) -> (String, bool, bool) {
            self.app.tray.as_ref().unwrap().told()
        }
    }

    #[test]
    fn closing_the_window_only_hides_it() {
        let mut device = Device::on_a_computer();
        let (tray, orders) = Tray::fake(true);
        device.app.tray = Some(tray);
        assert_eq!(device.run(false), (vec![], true));
        // This frame is still on the screen while the window closes.
        let hide = vec![CancelClose, Visible(false)];
        assert_eq!(device.run(true), (hide, true));
        assert_eq!(device.run(false), (vec![], false));

        // What happens now is still there to be read later.
        device.app.notify(|say| say.downloaded);
        assert_eq!(device.run(false), (vec![], false));
        let (text, until) = device.app.notice.unwrap();
        assert_eq!((text(say()), until), ("Download concluído.", None));
        orders.send(Order::Show).unwrap();
        let show = vec![Visible(true), Minimized(false), Focus];
        assert_eq!(device.run(false), (show, true));
        assert!(device.app.notice.unwrap().1.is_some());
        // The start page loads again. Without a connection, it stays as it was.
        device.app.install_home(HomePart::Chart, None);
        assert!(device.app.home.iter().all(|(_, shelf)| shelf.is_ok()));

        orders.send(Order::Quit).unwrap();
        assert_eq!(device.run(false), (vec![Close], true));
        assert!(device.app.tray.is_none(), "the icon goes first");
        assert_eq!(device.run(true), (vec![], true));
    }

    #[test]
    fn without_an_icon_closing_the_window_ends_the_app() {
        let mut device = Device::on_a_computer();
        assert_eq!(device.run(true), (vec![], true));
        // Nobody could bring the window back if the taskbar has not taken it.
        device.app.tray = Some(Tray::fake(false).0);
        assert_eq!(device.run(true), (vec![], true));
    }

    #[test]
    fn the_icon_commands_a_hidden_player() {
        let mut device = Device::on_a_computer();
        device.app.player = Some(Player::silent());
        let (tray, orders) = Tray::fake(true);
        device.app.tray = Some(tray);
        device.run(true);
        assert_eq!(device.told(), ("Música 3".into(), false, true));
        for (order, title) in [(Order::Next, "Música 4"), (Order::Previous, "Música 3")] {
            orders.send(order).unwrap();
            // The next frame comes by itself.
            device.run(false);
            device.run(false);
            assert_eq!(device.told().0, title);
        }
        while device.app.loading_audio {
            device.run(false);
        }
        orders.send(Order::PlayOrPause).unwrap();
        device.run(false);
        assert!(device.app.loading_audio);
        assert_eq!(device.told(), ("Música 3".into(), false, false));
        assert!(device.app.hidden);
    }
}

/// The player does not go through all of the favorites in every frame.
#[test]
fn the_heart_follows_the_song_and_the_favorites() {
    let mut device = Device::phone();
    let is_favorite = |device: &Device| {
        let hearts = ["Remover das favoritas", "Favoritar"].map(|name| device.find(name).is_some());
        assert_ne!(hearts[0], hearts[1]);
        hearts[0]
    };
    device.tap("Abrir o player");
    assert!(!is_favorite(&device));
    device.tap("Favoritar");
    assert!(is_favorite(&device));
    device.tap("Próxima");
    assert!(!is_favorite(&device));
    // From somewhere else, and while the library has a list of its own.
    let song = Arc::clone(device.app.queue.current().unwrap());
    let folder = Arc::clone(device.app.store.dir());
    for expected in [true, false, true, false] {
        device.app.toggle_favorite(&song);
        device.app.store = Store::at(&folder);
        device.settle();
        assert_eq!(is_favorite(&device), expected);
    }
    device.tap("Anterior");
    assert!(is_favorite(&device));
}

#[test]
fn a_song_menu_works_from_any_list() {
    let mut device = Device::phone();
    let song = Arc::new(track(20));
    device.app.menu = Some(Arc::clone(&song));
    device.settle();
    device.tap("Tocar a seguir");
    assert_eq!(device.app.engine.queue().next().unwrap().id, 20);
    device.app.menu = Some(song);
    device.settle();
    device.tap("Adicionar à playlist");
    assert_eq!(device.app.add_target.as_ref().unwrap().id, 20);
    // The song that plays cannot come after itself.
    device.press(egui::Key::BrowserBack);
    device.app.menu = Some(track(3).into());
    device.settle();
    assert!(device.find("Favoritar").is_some());
    assert!(device.find("Tocar a seguir").is_none());

    // There is room for more choices than the last menu had.
    let page = |(kind, name)| link(kind, name);
    let pages = [
        (PageKind::Artist, "Banda"),
        (PageKind::Album, "Dois"),
        (PageKind::Podcast, "Conversa"),
    ];
    let song = SavedTrack {
        pages: pages.map(page).into(),
        ..track(20)
    };
    device.app.menu = Some(song.into());
    device.settle();
    for choice in [
        "Favoritar",
        "Baixar",
        "Ver Banda",
        "Ver Dois",
        "Ver Conversa",
    ] {
        assert!(device.shows(choice), "{choice}");
    }
}

#[test]
fn the_keyboard_does_not_cover_the_name_of_a_new_playlist() {
    let mut device = Device::phone();
    for i in 0..30 {
        device.app.lib.create_playlist(&format!("Lista {i}"));
    }
    device.app.add_target = Some(track(7).into());
    device.settle();
    let field = device.find("Nova playlist").unwrap();
    assert!(field.bottom() < 0.4 * device.size.y, "{field:?}");
    device.tap("Nova playlist");
    device.type_text("Festa");
    device.press(egui::Key::Enter);
    let list = device.app.lib.playlists.last().unwrap();
    assert_eq!((list.name.as_str(), list.tracks[0].id), ("Festa", 7));
    assert!(device.app.add_target.is_none());
}

#[test]
fn a_favorite_or_a_download_can_be_searched() {
    let mut device = Device::phone();
    device.app.lib.favorites = tracks(1..=40).into();
    device.app.lib.downloads = tracks(7..=8).into();
    device.tap("Biblioteca");
    // Far down the list, the field is still there.
    device.scroll(-400.0);
    assert!(device.find("Música 1").is_none());
    device.tap("Buscar nas favoritas");
    device.type_text("musica 3");
    assert!(device.find("Música 3").is_some() && device.find("Música 30").is_some());
    assert!(device.find("Música 4").is_none());
    device.type_text("9 artista");
    device.tap("Música 39");
    assert_eq!(device.playing(), 39);
    // The other favorites follow, and not only those found.
    assert_eq!(device.app.engine.queue().next().unwrap().id, 40);

    // Every tab starts with its whole list.
    device.tap("Downloads");
    assert!(device.find("Música 7").is_some() && device.find("Música 8").is_some());
    device.tap("Buscar nos downloads");
    device.type_text("x");
    assert!(device.find("Nenhuma música encontrada").is_some());
    device.tap("Limpar");
    assert!(device.ctx.text_edit_focused());
    device.type_text("8");
    assert!(device.find("Música 7").is_none());
    // Back leaves the field, then the search and only then the page.
    device.press(egui::Key::BrowserBack);
    assert!(!device.ctx.text_edit_focused() && device.find("Música 7").is_none());
    device.press(egui::Key::BrowserBack);
    assert!(device.find("Música 7").is_some());
    device.press(egui::Key::BrowserBack);
    assert_eq!(device.app.screen, Screen::Home);
}

#[test]
fn closing_the_keyboard_ends_the_typing() {
    let mut device = Device::phone();
    device.app.lib.favorites = tracks(1..=1).into();
    for (page, field) in [
        ("Buscar", "Música, artista ou podcast"),
        ("Biblioteca", "Buscar nas favoritas"),
        ("Playlists", "Nova playlist"),
    ] {
        device.tap(page);
        device.tap(field);
        let wait = |device: &mut Device, seconds| {
            device.time += seconds;
            device.settle();
            device.ctx.text_edit_focused()
        };
        assert!(wait(&mut device, 1.0), "the keyboard takes a while to open");
        device.app.fake_keyboard = true;
        assert!(wait(&mut device, 1.0));
        device.app.fake_keyboard = false;
        assert!(wait(&mut device, 0.05), "it may come back at once");
        device.app.fake_keyboard = true;
        assert!(wait(&mut device, 1.0));
        device.app.fake_keyboard = false;
        wait(&mut device, 0.05);
        assert!(!wait(&mut device, 0.15), "{field}");
    }
}

#[test]
fn the_fields_fit_on_every_screen() {
    for (width, height) in [
        (320.0, 568.0),
        (360.0, 640.0),
        (384.0, 832.0),
        (568.0, 320.0),
        (760.0, 520.0),
        // On its side, with the bars of the system above and below.
        (832.0, 384.0 - 76.0),
        (1040.0, 720.0),
        (1920.0, 1080.0),
    ] {
        let mut device = Device::new(vec2(width, height));
        device.app.update = UpdateState::Available(Arc::default(), 0);
        device.settle();
        let tabs = ["Início", "Buscar", "Biblioteca"];
        let others = ["Túnel do YouTube", "Atualizar o app", "Idioma", "Sonzeira"];
        // The new version takes the room of the name.
        let has_no_name = width < 380.0 || width >= WIDE && height < 420.0;
        let others = &others[..if has_no_name { 3 } else { 4 }];
        device.fits(&[&tabs[..], others].concat(), "start");
        device.app.lib.favorites = tracks(1..=1).into();
        // On the narrowest phones, the last one takes a swipe.
        let tabs = ["Favoritas", "Playlists", "Downloads", "Seguindo"];
        let tabs = &tabs[..if width < 350.0 { 3 } else { 4 }];
        for (page, field, names) in [
            ("Buscar", "Música, artista ou podcast", vec!["Limpar"]),
            ("Biblioteca", "Buscar nas favoritas", vec!["Limpar"]),
            ("Playlists", "Nova playlist", vec!["Limpar", "Criar"]),
        ] {
            device.tap(page);
            let icon = match field {
                "Nova playlist" => icons::LIST_PLUS,
                _ => icons::MAGNIFYING_GLASS,
            };
            let inside = device.find(field).unwrap();
            let painted = |text: &str| {
                let mut texts = device.texts.iter().filter(|(t, ..)| t == text);
                let found = texts.find(|(_, rect, _)| inside.contains(rect.center()));
                found.unwrap_or_else(|| panic!("no {text:?}")).1
            };
            let gap = painted(field).left() - painted(icon).right();
            assert!((4.0..16.0).contains(&gap), "{gap} after the icon");
            device.tap(field);
            device.type_text("Um nome que não cabe inteiro em nenhum destes campos");
            let tabs = tabs.iter().filter(|_| page != "Buscar");
            let names = tabs.chain(&names).chain([&field]);
            device.fits(&names.copied().collect::<Vec<_>>(), page);
            let line = device.find(field).unwrap();
            assert!(line.width() > 110.0, "{line:?} on {width}x{height}");
        }
    }
}

/// Artwork of this size, which no network has to deliver.
fn artwork(name: &str, size: usize) -> Text {
    format!("http://127.0.0.1:9/{name}/{size}x{size}-000000-80-0-0.jpg").into()
}

fn picture(size: usize) -> Option<Cover> {
    picture_of([size; 2])
}

fn picture_of(size: [usize; 2]) -> Option<Cover> {
    let image = egui::ColorImage::filled(size, Color32::RED);
    Some(Cover {
        image,
        file: Default::default(),
        tint: Color32::RED,
    })
}

#[test]
fn a_large_cover_gets_sharp_as_soon_as_it_can() {
    let device = &mut Device::phone();
    let ctx = device.ctx.clone();
    let shown = |device: &mut Device, link: &Text, pixels| {
        let place = Vec2::splat(pixels);
        let artwork = device.app.sharp_cover(Some(link), place, Fit::Whole);
        artwork.map(|artwork| artwork.texture.resolution()[0])
    };
    let [small, sharp] = [250, 500].map(|size| artwork("a", size));
    // Alone, a large cover only asks for the size that it needs.
    assert_eq!(shown(device, &small, 480.0), None);
    let covers = &device.app.covers;
    assert!(covers.contains_key(&*sharp) && !covers.contains_key(&*small));
    // The one of a list stands in until then, and goes on being the right one there.
    assert_eq!(shown(device, &small, 120.0), None);
    device.app.install_cover(&ctx, &small, picture(250));
    assert_eq!(shown(device, &small, 480.0), Some(250));
    device.app.install_cover(&ctx, &sharp, picture(500));
    assert_eq!(shown(device, &small, 480.0), Some(500));
    assert_eq!(shown(device, &small, 120.0), Some(250));

    // Some have no larger one.
    let small = artwork("b", 250);
    assert_eq!(shown(device, &small, 480.0), None);
    device.app.install_cover(&ctx, &artwork("b", 500), None);
    assert_eq!(shown(device, &small, 480.0), None);
    device.app.install_cover(&ctx, &small, picture(250));
    assert_eq!(shown(device, &small, 480.0), Some(250));
}

#[test]
fn only_a_round_place_cuts_artwork_of_another_shape() {
    let still = "https://i.ytimg.com/vi/3mheNafgN80/hqdefault.jpg".into();
    let covers = [(still, [400, 225]), (artwork("a", 250), [250, 250])];
    let screens = [vec2(384.0, 832.0), vec2(1920.0, 1009.0)];
    for ((link, size), screen) in covers.iter().flat_map(|cover| screens.map(|s| (cover, s))) {
        let mut device = Device::new(screen);
        let ctx = device.ctx.clone();
        // A computer shows them right away, and nothing arrives here.
        let lyrics = &mut device.app.now_playing.lyrics;
        lyrics.insert(7, LyricsState::Missing);
        let clip = Arc::new(SavedTrack {
            cover: Some(link.clone()),
            ..track(7)
        });
        let somebody = Card {
            cover: Some(link.clone()),
            shape: Shape::Round,
            ..cards(50..=50).remove(0)
        };
        let page = Page {
            title: "Clipes".into(),
            shelves: vec![
                Shelf::of_tracks("Linhas", vec![Arc::clone(&clip)], Follow::Radio),
                Shelf {
                    layout: Layout::Sideways,
                    ..Shelf::of_tracks("Cartões", vec![Arc::clone(&clip)], Follow::Radio)
                },
                Shelf::of_cards("Pessoas", Layout::Sideways, vec![somebody]),
            ],
            ..Default::default()
        };
        let queue = vec![clip, track(8).into()];
        device
            .app
            .engine
            .set_queue(queue.into(), 0, Follow::Nothing);
        device.settle();
        device.open("Disco 1", page);
        let cover = picture_of(*size);
        device.app.install_cover(&ctx, link, cover);
        device.settle();
        let CoverState::Ready(artwork) = &device.app.covers[&**link].0 else {
            panic!("no texture");
        };
        let texture = artwork.texture.id();
        let shape = size[0] as f32 / size[1] as f32;
        // Whether all of each picture can be seen, and how wide it is.
        let painted = |device: &Device| {
            let mut pictures = device.pictures.clone();
            pictures.retain(|(id, ..)| *id == texture);
            let pictures = pictures.iter().map(|(_, seen, place)| {
                let height = place.width() * seen.height() / (seen.width() * shape);
                let same = (height - place.height()).abs() <= 1.0;
                assert!(same, "another shape at {place:?}");
                (seen.area() > 0.98, place.width().round())
            });
            pictures.collect::<Vec<_>>()
        };
        // The small player, a row, a card and a person.
        let pictures = painted(&device);
        let card = pictures[2].1;
        let round = (shape == 1.0, card);
        assert_eq!(pictures, [(true, 44.0), (true, 46.0), (true, card), round]);
        device.tap("Abrir o player");
        let wide = device.find("Posição na música").unwrap().width().round();
        assert_eq!(
            painted(&device).last(),
            Some(&(true, wide)),
            "{size:?} on {screen}"
        );
        device.tap("Mais opções");
        assert_eq!(
            painted(&device).last(),
            Some(&(true, 46.0)),
            "{size:?} on {screen}"
        );
    }
}

#[test]
fn covers_out_of_sight_are_packed_until_they_are_needed() {
    const FILE: usize = 1000;
    let device = &mut Device::phone();
    // A picture of this screen takes as much as four files.
    device.app.pixels = 1000.0;
    let ctx = device.ctx.clone();
    let links: Vec<_> = (0..12).map(|i| artwork(&i.to_string(), 100)).collect();
    let arrive = |device: &mut Device, link: &Text| {
        let file = bytes::Bytes::from_static(&[0; FILE]);
        let cover = picture(100).map(|cover| Cover { file, ..cover });
        device.app.install_cover(&ctx, link, cover);
    };
    // The next frame needs these. How many of them are not there at once?
    let show = |device: &mut Device, shown: std::ops::RangeInclusive<usize>| {
        device.app.frame += 1;
        let shown = &links[shown];
        let missing = shown
            .iter()
            .filter(|link| device.app.load_cover(Some(link)).is_none());
        let missing: Vec<_> = missing.collect();
        missing.iter().for_each(|link| arrive(device, link));
        missing.len()
    };
    // Those with pixels, and those with only a file.
    let here = |device: &Device| {
        let [mut ready, mut packed] = [Vec::new(), Vec::new()];
        for (i, link) in links.iter().enumerate() {
            match device.app.covers.get(link) {
                Some((CoverState::Ready(_), _)) => ready.push(i),
                Some((CoverState::Packed(file), _)) if file.len() == FILE => packed.push(i),
                _ => {}
            }
        }
        (ready, packed)
    };

    // Two pages with three each, and the large one of the player.
    assert_eq!(show(device, 0..=2), 3);
    assert_eq!(show(device, 3..=5), 3);
    assert_eq!(here(device), (vec![0, 1, 2, 3, 4, 5], vec![]));
    assert_eq!(show(device, 6..=6), 1);
    assert_eq!(here(device), (vec![3, 4, 5, 6], vec![0, 1, 2]));
    // One step back, everything is there. After another one, it is unpacked.
    assert_eq!(show(device, 3..=5), 0);
    assert_eq!(show(device, 0..=2), 3);
    assert_eq!(here(device), (vec![0, 1, 2, 3, 4, 5], vec![6]));
    // The first file that has to arrive again is the oldest.
    assert_eq!(show(device, 7..=9), 3);
    assert_eq!(here(device), (vec![0, 1, 2, 7, 8, 9], vec![3, 4, 5, 6]));
    assert_eq!(show(device, 10..=10), 1);
    let (ready, packed) = here(device);
    assert_eq!(
        (&*ready, &packed[..3], packed.len()),
        (&[7, 8, 9, 10][..], &[0, 1, 2][..], 4)
    );

    // Nothing is made of one that arrives when nobody can see it any more.
    device.app.load_cover(Some(&links[11]));
    assert_eq!(show(device, 10..=10), 0);
    arrive(device, &links[11]);
    assert_eq!(here(device), (vec![7, 8, 9, 10], vec![0, 1, 2, 11]));
}

/// The window as eframe drives it, which runs more than what draws a frame.
struct Window<'a> {
    device: &'a mut Device,
    pixels_per_point: f32,
    minimized: bool,
    /// Whether the app wants to draw although nobody sees it.
    paints_hidden: bool,
}

/// A frame, and the picture with the letters after each time it was drawn.
type Drawn = (egui::FullOutput, Vec<[usize; 2]>);

impl<'a> Window<'a> {
    /// The graphics card can take much larger pictures than the app needs.
    fn open(device: &'a mut Device, pixels_per_point: f32) -> (Self, Drawn) {
        let mut window = Self {
            device,
            pixels_per_point,
            minimized: false,
            paints_hidden: false,
        };
        let drawn = window.run(Some(16384)).unwrap();
        (window, drawn)
    }

    fn frame(&mut self) -> Option<Drawn> {
        self.run(None)
    }

    fn run(&mut self, largest_picture: Option<usize>) -> Option<Drawn> {
        let ctx = self.device.ctx.clone();
        self.device.time += 1.0 / 60.0;
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.device.size)),
            time: Some(self.device.time),
            max_texture_side: largest_picture,
            ..Default::default()
        };
        let window = input.viewports.entry(egui::ViewportId::ROOT).or_default();
        window.native_pixels_per_point = Some(self.pixels_per_point);
        window.monitor_size = Some(self.device.size);
        window.minimized = Some(self.minimized);
        let app = &mut self.device.app;
        app.before(&ctx, &mut input);
        let is_painted = !self.minimized || std::mem::take(&mut self.paints_hidden);
        let (drawn, commands) = if is_painted {
            let mut letters = Vec::new();
            let mut output = ctx.run_ui(input, |ui| {
                app.logic(ui.ctx());
                app.has_let_go();
                app.ui(ui);
                letters.push(ui.fonts(|fonts| fonts.font_image_resolution()));
            });
            output.textures_delta.clear();
            let window = output.viewport_output.get_mut(&egui::ViewportId::ROOT);
            let commands = std::mem::take(&mut window.unwrap().commands);
            (Some((output, letters)), commands)
        } else {
            let output = ctx.run_logic(&input, |ctx| {
                app.logic(ctx);
                app.has_let_go();
            });
            let mut commands = output.viewport_commands;
            (
                None,
                commands.remove(&egui::ViewportId::ROOT).unwrap_or_default(),
            )
        };
        self.paints_hidden = commands.contains(&egui::ViewportCommand::RequestPaintWhileHidden);
        drawn
    }
}

/// Whether two letters of this frame share a place in their picture.
fn is_muddled(frame: &egui::FullOutput) -> bool {
    let texts = frame
        .shapes
        .iter()
        .filter_map(|painted| match &painted.shape {
            egui::Shape::Text(text) => Some(&text.galley.rows),
            _ => None,
        });
    let letters = texts.flatten().flat_map(|row| &row.glyphs);
    let places = letters.map(|letter| (letter.uv_rect.min, letter.uv_rect.max));
    let places: HashSet<_> = places.filter(|(min, max)| min != max).collect();
    let meet = |(min, max): &([u16; 2], [u16; 2]), other: &([u16; 2], [u16; 2])| {
        (0..2).all(|side| min[side] < other.1[side] && other.0[side] < max[side])
    };
    let mut pairs = places
        .iter()
        .flat_map(|a| places.iter().map(move |b| (a, b)));
    pairs.any(|(a, b)| a != b && meet(a, b))
}

#[test]
fn letters_get_no_more_room_than_a_page_needs() {
    const LEAST: usize = Letters::LEAST;
    let device = &mut Device::phone();
    // As many letters as a song in Chinese has.
    let letters = ('A'..='\u{52f}').filter(|c| c.is_alphabetic());
    let letters: Vec<_> = letters.take(450).collect();
    let lines = letters.chunks(20).enumerate().map(|(i, line)| {
        let line: String = line.iter().collect();
        format!("[00:{i:02}.00] {line}\n")
    });
    let lyrics = Lyrics::parse(lines.collect());
    device.tap("Abrir o player");
    device.tap("Letra");
    let state = &mut device.app.now_playing.lyrics;
    let few = state.insert(3, LyricsState::Loading).unwrap();

    let (mut window, (_, first)) = Window::open(device, 3.5);
    assert!(matches!(first[..], [[LEAST, 32..=512]]), "{first:?}");
    // A dialog is drawn twice before anybody sees it, with the same letters.
    window.device.app.menu = Some(track(20).into());
    let (_, dialog) = window.frame().unwrap();
    assert!(
        matches!(dialog[..], [[LEAST, a], [LEAST, b]] if a == b),
        "{dialog:?}"
    );
    window.device.app.menu = None;
    window.frame();

    // This is too much, even without what was there before. Nobody sees how
    // letters cover others.
    let state = &mut window.device.app.now_playing.lyrics;
    state.insert(3, LyricsState::Ready(lyrics));
    let (page, sizes) = window.frame().unwrap();
    assert!(
        matches!(sizes[..], [[LEAST, LEAST], [LEAST, LEAST], [side, _]] if side == 2 * LEAST),
        "{sizes:?}"
    );
    assert!(!is_muddled(&page));
    // The next one is drawn once, and has the same picture.
    let (page, next) = window.frame().unwrap();
    assert_eq!(next, sizes[2..]);
    assert!(!is_muddled(&page));

    // It only stays for as long as somebody looks, and goes in the first frame
    // that nobody sees.
    window.device.app.hidden = true;
    let (_, hidden) = window.frame().unwrap();
    assert!(
        matches!(hidden[..], [[side, _], [LEAST, _]] if side == 2 * LEAST),
        "{hidden:?}"
    );
    window.device.app.hidden = false;
    let (page, again) = window.frame().unwrap();
    assert_eq!(again, sizes[1..]);
    assert!(!is_muddled(&page));
    // The last frame of a minimized window looks like any other.
    let state = &mut window.device.app.now_playing.lyrics;
    state.insert(3, few);
    window.minimized = true;
    assert!(window.frame().is_none() && window.frame().is_some());
    window.minimized = false;
    let (_, small) = window.frame().unwrap();
    assert!(matches!(small[..], [[LEAST, _]]), "{small:?}");
}

#[test]
fn nobody_needs_covers_while_the_app_is_out_of_sight() {
    let device = &mut Device::phone();
    let ctx = device.ctx.clone();
    let links: Vec<_> = (0..30).map(|i| artwork(&i.to_string(), 250)).collect();
    let songs = links.iter().zip(20..).map(|(link, id)| SavedTrack {
        cover: Some(link.clone()),
        ..track(id)
    });
    let songs = Shelf::of_tracks("Em alta", songs.map(Arc::new).collect(), Follow::Radio);
    device.app.home = vec![(HomePart::Chart, Ok(songs))];
    device.settle();
    let cover = |device: &mut Device, link: &Text| {
        let mut file = std::io::Cursor::new(Vec::new());
        let image = image::RgbImage::from_pixel(9, 9, image::Rgb([200, 0, 0]));
        image.write_to(&mut file, image::ImageFormat::Png).unwrap();
        let cover = Cover::decode(file.into_inner().into());
        assert!(cover.is_some());
        device.app.install_cover(&ctx, link, cover);
    };
    let wanted = |device: &Device| {
        let wanted = links
            .iter()
            .filter(|link| device.app.covers.contains_key(*link));
        wanted.cloned().collect::<Vec<_>>()
    };
    let first = wanted(device);
    let (late, there) = first.split_last().unwrap();
    assert!(there.len() > 3 && first.len() < links.len());
    there.iter().for_each(|link| cover(device, link));
    // The app's icon and the letters are the only others.
    let pictures = || ctx.tex_manager().read().num_allocated() - 2;
    let shown = |(frame, _): &Drawn| {
        let shapes = frame.shapes.iter().map(|painted| &painted.shape);
        shapes
            .filter(|shape| matches!(shape, egui::Shape::Rect(rect) if rect.brush.is_some()))
            .count()
    };
    let (mut window, before) = Window::open(device, 2.0);
    assert_eq!(pictures(), there.len());

    // It takes one last frame, which looks the same.
    window.minimized = true;
    assert!(window.frame().is_none());
    let last = window.frame().unwrap();
    assert_eq!((shown(&last), pictures()), (shown(&before), 0));
    // The driver has them until the app asks for more after that.
    let asks = |window: &Window| window.device.app.unfinished && ctx.has_requested_repaint();
    assert!(asks(&window));
    for _ in 0..3 {
        assert!(window.frame().is_none() && !asks(&window));
    }
    // What arrives meanwhile waits as well.
    cover(window.device, late);
    assert_eq!(pictures(), 0);
    // The first thing that somebody sees is complete.
    window.minimized = false;
    let back = window.frame().unwrap();
    assert_eq!(
        (shown(&back), pictures()),
        (shown(&before) + 1, first.len())
    );

    // An icon next to the clock needs none either, not even for a last frame.
    window.device.app.hidden = true;
    let nothing = window.frame().unwrap();
    assert_eq!((shown(&nothing), pictures()), (0, 0));
    assert!(asks(&window) && window.frame().is_some() && !asks(&window));
    window.device.app.hidden = false;
    let back = window.frame().unwrap();
    assert_eq!(
        (shown(&back), pictures()),
        (shown(&before) + 1, first.len())
    );
}

#[test]
fn the_volume_is_the_same_the_next_time() {
    let folder = std::env::temp_dir().join(format!("esound-volume-{}", std::process::id()));
    let mut device = Device::new(vec2(1040.0, 720.0));
    device.app.store = Store::at(&folder);
    device.app.player = Some(Player::silent());
    device.settle();
    let slider = device.find("Volume").unwrap();
    let saved = || Store::at(&folder).load().volume;
    assert_eq!(saved(), None);
    device.drag(slider.center(), vec2(-0.25 * slider.width(), 0.0));
    // Closing it waits for the disk, as the end of the app does.
    device.app.store = Store::at(&folder);
    let volume = saved().unwrap();
    assert!((0.1..0.4).contains(&volume), "{volume}");

    let nowhere = crate::http::nowhere().unwrap();
    let engine = Engine::with(device.ctx.clone(), nowhere).unwrap();
    let player = Some(Player::silent());
    let next = EsoundApp::with(&device.ctx, engine, Store::at(&folder), player, icon());
    assert_eq!(next.player.unwrap().volume, volume);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_computer_gives_the_app_the_whole_screen() {
    let folder = std::env::temp_dir().join(format!("esound-screen-{}", std::process::id()));
    let mut device = Device::new(vec2(1040.0, 720.0));
    device.app.store = Store::at(&folder);
    // What the next start does.
    let saved = |device: &mut Device| {
        device.app.store = Store::at(&folder);
        device.app.store.load().full_screen
    };
    device.press(egui::Key::Escape);
    assert!(!device.full_screen && !saved(&mut device));
    device.press(egui::Key::F11);
    assert!(device.full_screen && saved(&mut device));
    // One thing at a time.
    device.tap("Túnel do YouTube");
    device.press(egui::Key::Escape);
    assert!(device.full_screen && device.find("Fechar").is_none());
    device.press(egui::Key::Escape);
    assert!(!device.full_screen && !saved(&mut device));
    // The system can give it the screen as well.
    device.full_screen = true;
    device.press(egui::Key::F11);
    assert!(!device.full_screen && !saved(&mut device));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn the_update_button_waits_for_what_already_runs() {
    let mut device = Device::phone();
    let button = "Atualizar o app";
    // The app looks when it starts, and says nothing without being asked.
    device.app.update = UpdateState::Checking;
    device.tap(button);
    assert!(device.app.update_asked);
    // A tap does not start over while the new version arrives.
    device.app.update = UpdateState::Installing(Arc::default(), 40);
    device.settle();
    device.tap(button);
    assert!(matches!(device.app.update, UpdateState::Installing(_, 40)));
}

#[test]
fn a_new_version_arrives_before_anybody_asks() {
    let mut device = Device::phone();
    let label = |text: &str| format!("{} {text}", icons::ARROWS_CLOCKWISE);
    // The button does not count along, as nobody waits for it.
    device.app.update = UpdateState::Available(Arc::default(), 45);
    device.settle();
    assert!(device.shows(&label("Atualizar")));
    device.tap("Atualizar o app");
    assert!(device.shows(&label("45%")));
    device.app.update = UpdateState::Installing(Arc::default(), 100);
    device.settle();
    assert!(device.shows(&label("Instalando")));
    // Whoever does not allow it finds everything as it was.
    device.app.notify(|say| say.comes_back);
    device.app.keep_this_version(None);
    device.settle();
    assert!(device.shows(&label("Atualizar")) && device.app.notice.is_none());
    assert!(matches!(device.app.update, UpdateState::Available(_, 100)));

    let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
    let no_space = "Falta espaço para a nova versão.";
    for (error, text) in [
        (Refused(6).into(), no_space),
        (anyhow::Error::from(full).context("save it"), no_space),
        (
            Refused(2).into(),
            "O celular bloqueou a instalação. Veja a segurança nas configurações.",
        ),
        (
            anyhow::anyhow!("the file is damaged"),
            "Não foi possível atualizar. Tente novamente.",
        ),
    ] {
        device.app.keep_this_version(Some(error));
        assert_eq!(device.app.notice.take().unwrap().0(say()), text);
    }
}

/// Where the first card of the start page is, and the chart below it.
fn start_page(device: &Device) -> (f32, f32) {
    let first = device.find("Disco 1").map_or(f32::MIN, |card| card.left());
    (first, device.find("Em alta").unwrap().top())
}

#[test]
fn a_late_shelf_moves_nothing_on_the_start_page() {
    for size in [vec2(384.0, 832.0), vec2(820.0, 1180.0), vec2(1040.0, 720.0)] {
        let mut device = Device::new(size);
        let late = (HomePart::Shows, Err(Awaited::Loading));
        device.app.home.insert(1, late);
        device.settle();
        let place = start_page(&device);
        let title = device.find("Podcasts").unwrap();
        // Who has moved on with the page is not in the way of what comes.
        device.scroll(-120.0);
        let scrolled = start_page(&device);
        assert!(scrolled.1 < place.1 - 60.0, "{size}: {scrolled:?}");

        device.app.install_home(HomePart::Shows, None);
        device.settle();
        assert_eq!(start_page(&device), scrolled, "{size}: after it failed");
        device.tap("Tentar novamente");
        let (_, shows) = &device.app.home[1];
        assert_eq!(shows, &Err(Awaited::Loading), "{size}");
        assert_eq!(start_page(&device), scrolled, "{size}: another try");

        let shows = Shelf::of_cards("Podcasts", Layout::Sideways, cards(101..=120));
        device.app.install_home(HomePart::Shows, Some(shows));
        device.settle();
        assert_eq!(start_page(&device), scrolled, "{size}: after it came");
        device.scroll(300.0);
        assert_eq!(start_page(&device), place, "{size}");
        assert_eq!(device.find("Podcasts"), Some(title), "{size}");
        device.tap("Disco 101");
        assert_eq!(device.app.screen, Screen::Page(1), "{size}");
    }
}

#[test]
fn a_start_page_without_a_connection_says_so_once() {
    let mut device = Device::phone();
    device.app.home = HomePart::ALL
        .map(|part| (part, Err(Awaited::Failed)))
        .into();
    device.settle();
    assert!(device.shows("Catálogo indisponível"));
    let retry = |(name, _): &&(String, Rect)| name == "Tentar novamente";
    assert_eq!(device.widgets.iter().filter(retry).count(), 1);
    device.tap("Tentar novamente");
    let loading =
        |(_, shelf): &(HomePart, Result<Shelf, Awaited>)| matches!(shelf, Err(Awaited::Loading));
    assert!(device.app.home.iter().all(loading));
    for part in HomePart::ALL {
        assert!(device.shows(part.title()), "{part:?}");
    }
    // One of them is enough to be a start page.
    let chart = Shelf::of_tracks("Em alta", tracks(1..=1), Follow::Radio);
    device.app.install_home(HomePart::Chart, Some(chart));
    device.app.install_home(HomePart::Releases, None);
    device.app.install_home(HomePart::Shows, None);
    device.settle();
    assert!(device.shows("Música 1") && !device.shows("Catálogo indisponível"));
    assert_eq!(device.widgets.iter().filter(retry).count(), 2);
}

#[test]
fn a_computer_moves_a_row_with_buttons_or_the_mouse() {
    let mut device = Device::new(vec2(1040.0, 720.0));
    let [back, forward] = ["Voltar em Lançamentos", "Avançar em Lançamentos"];
    let start = start_page(&device);
    let on_screen = |device: &Device, i: u32| {
        let card = device.find(&format!("Disco {i}"));
        card.is_some_and(|card| card.left() >= start.0 - 1.0 && card.right() <= device.size.x)
    };
    // There is nothing before the first one.
    device.tap(back);
    assert_eq!(start_page(&device), start);
    let mut seen = Vec::new();
    for step in 0.. {
        seen.extend((1..=24).filter(|&i| on_screen(&device, i)));
        if on_screen(&device, 24) {
            break;
        }
        assert!(step < 8, "24 cards take more than {step} steps");
        device.tap(forward);
    }
    seen.dedup();
    assert_eq!(seen, (1..=24).collect::<Vec<_>>(), "a step left some out");
    // Nor after the last one.
    let last = device.find("Disco 24");
    device.tap(forward);
    assert_eq!(device.find("Disco 24"), last);
    for _ in 0..8 {
        device.tap(back);
    }
    assert_eq!(start_page(&device), start);

    // The mouse takes the row along, and opens nothing on the way.
    let card = device.find("Disco 3").unwrap();
    device.drag(card.center(), vec2(-300.0, 0.0));
    let moved = device.find("Disco 3").unwrap();
    assert!(
        (card.left() - moved.left() - 300.0).abs() < 12.0,
        "{moved:?}"
    );
    assert_eq!(
        (start_page(&device).1, &device.app.screen),
        (start.1, &Screen::Home)
    );
    device.tap("Disco 4");
    assert_eq!(device.app.screen, Screen::Page(1));
}

#[test]
fn a_finger_moves_the_row_or_the_page() {
    let mut device = Device::phone();
    let (left, top) = start_page(&device);
    let card = device.find("Disco 2").unwrap().center();
    device.swipe(card, vec2(-150.0, 30.0));
    let (moved, same) = start_page(&device);
    assert!(moved < left - 130.0 && same == top, "{moved} {same}");
    device.swipe(card, vec2(150.0, 0.0));
    assert_eq!(start_page(&device), (left, top));
    // Most rows of a page go sideways, and it still has to move from there.
    device.swipe(card, vec2(30.0, -150.0));
    let (same, moved) = start_page(&device);
    assert!(same == left && moved < top - 130.0, "{same} {moved}");
    assert_eq!(device.app.screen, Screen::Home);
    // The next finger starts over.
    device.swipe(card, vec2(0.0, 150.0));
    device.swipe(card, vec2(-150.0, 0.0));
    assert!(start_page(&device).0 < left - 130.0);
}

fn artist() -> Page {
    let songs = Shelf {
        more: Some(link(PageKind::Playlist, "Top músicas")),
        ..Shelf::of_tracks("Top músicas", tracks(11..=15), Follow::List("songs".into()))
    };
    let albums = Shelf::of_cards("Álbuns", Layout::Sideways, cards(1..=10));
    Page {
        title: "Banda".into(),
        subtitle: "8 mi ouvintes mensais".into(),
        about: "Uma história comprida. ".repeat(40).into(),
        picture: Some((Text::default(), Shape::Wide)),
        link: Some(link(PageKind::Artist, "Banda")),
        shelves: vec![songs, albums],
        ..Default::default()
    }
}

#[test]
fn the_menu_of_a_song_leads_to_its_artist() {
    let mut device = Device::phone();
    let song = SavedTrack {
        pages: [
            link(PageKind::Artist, "Banda"),
            link(PageKind::Album, "Dois"),
        ]
        .into(),
        ..track(20)
    };
    device.app.menu = Some(song.into());
    device.app.now_playing.open();
    device.settle();
    assert!(device.find("Ver Dois").is_some());
    device.open("Ver Banda", artist());
    // The player would cover it.
    assert!(!device.app.now_playing.is_open());
    assert!(device.find("8 mi ouvintes mensais").is_some());

    // The whole description takes a tap.
    let songs = |device: &Device| device.find("Top músicas").map_or(f32::MAX, |r| r.top());
    let (about, before) = (artist().about, songs(&device));
    device.tap(&about);
    assert!(songs(&device) > before + 100.0);
    device.tap(&about);
    assert_eq!(songs(&device), before);

    device.tap("Tocar");
    let queue = device.app.engine.queue();
    let ids: Vec<_> = queue.tracks.iter().map(|track| track.id).collect();
    assert_eq!((ids, queue.pos), ((11..=15).collect(), 0));
    assert_eq!(
        (&queue.follow, device.app.source.name()),
        (&Follow::List("songs".into()), ["Banda", ""])
    );

    // One page after the other, and the same way back.
    device.open(
        "Ver tudo em Top músicas",
        Page {
            title: "Todas".into(),
            ..Default::default()
        },
    );
    assert!(device.find("Todas").is_some());
    device.press(egui::Key::BrowserBack);
    assert!(device.find("Banda").is_some() && device.app.pages.len() == 1);
    device.press(egui::Key::BrowserBack);
    assert_eq!(
        (&device.app.screen, device.app.pages.len()),
        (&Screen::Home, 0)
    );
}

#[test]
fn who_the_listener_follows_is_in_the_library() {
    let mut device = Device::phone();
    device.open("Disco 1", artist());
    device.tap("Seguir");
    device.tap("Biblioteca");
    device.tap("Seguindo");
    device.open("Banda", artist());
    assert!(device.find("Seguir").is_none());
    device.tap("Seguindo");
    assert!(device.find("Seguir").is_some());
    device.press(egui::Key::BrowserBack);
    assert!(device.find("Quem você segue fica aqui").is_some());
}

#[test]
fn a_page_that_does_not_load_goes_back() {
    let mut device = Device::phone();
    device.tap("Disco 2");
    // The name is there already.
    assert!(device.find("Disco 2").is_some());
    let number = device.app.last_page;
    let failed = || Err(anyhow::anyhow!("no answer"));
    device.app.install_page(number, failed());
    device.settle();
    assert_eq!(
        (&device.app.screen, device.app.pages.len()),
        (&Screen::Home, 0)
    );
    assert!(device.app.notice.is_some());
    // One that nobody waits for any more changes nothing.
    device.tap("Disco 1");
    device.tap("Voltar");
    device.app.notice = None;
    device.app.install_page(number + 1, failed());
    device.app.install_page(number + 1, Ok(artist()));
    assert_eq!(
        (&device.app.screen, device.app.pages.len()),
        (&Screen::Home, 0)
    );
    assert!(device.app.notice.is_none());
}

#[test]
fn a_network_that_youtube_refuses_is_not_called_a_bad_connection() {
    use crate::youtube::AudioUnavailable::VerificationRequired;
    let refused = || anyhow::Error::new(VerificationRequired).context("ask YouTube");
    type Try = fn(&mut Device, anyhow::Error) -> String;
    let page: Try = |device, error| {
        device.tap("Disco 1");
        let number = device.app.last_page;
        device.app.install_page(number, Err(error));
        device.app.notice.take().unwrap().0(say()).into()
    };
    let search: Try = |device, error| {
        device.app.show_results(SearchResults {
            without_youtube: Some(error),
            ..Default::default()
        });
        device.app.notice.take().unwrap().0(say()).into()
    };
    let song: Try = |device, error| device.app.explain(&error)(say()).into();
    for attempt in [page, search, song] {
        let mut device = Device::phone();
        assert_eq!(
            attempt(&mut device, refused()),
            "YouTube bloqueou esta rede"
        );
        device.settle();
        assert!(device.find("Ativar túnel").is_some());
        // Whoever does not want it is asked only once.
        device.press(egui::Key::Escape);
        assert_eq!(
            attempt(&mut device, refused()),
            "YouTube bloqueou esta rede"
        );
        device.settle();
        assert!(device.find("Ativar túnel").is_none());
    }

    let mut device = Device::phone();
    let other = page(&mut device, anyhow::anyhow!("no answer"));
    assert_eq!(other, "Não foi possível abrir. Confira a conexão.");
    device.settle();
    let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let profile = serde_json::json!({
        "private_key": key, "peer_key": key, "addresses": [], "endpoints": [],
    });
    device.app.lib.tunnel = Some(serde_json::from_value(profile).unwrap());
    let with_tunnel = page(&mut device, refused());
    assert_eq!(with_tunnel, "YouTube recusou esta rede e o túnel");
    device.settle();
    assert!(device.app.tunnel_dialog == TunnelDialog::Closed);
}

#[test]
fn a_long_list_goes_on_by_itself() {
    let mut device = Device::phone();
    let rest = |token: &str| Rest {
        service: "browse",
        token: token.into(),
    };
    let follow = |token| Follow::Page {
        rest: rest(token),
        common: Arc::default(),
    };
    let list = |ids: std::ops::RangeInclusive<u64>, token| Shelf {
        rest: Some(rest(token)),
        ..Shelf::of_tracks("Todas", tracks(ids), follow(token))
    };
    let page = Page {
        title: "Todas".into(),
        shelves: vec![list(1..=40, "a")],
        ..Default::default()
    };
    device.open("Disco 1", page);
    assert!(device.app.awaited.is_empty(), "the end is far away");
    device.scroll(-1500.0);
    assert!(device.app.awaited.contains_key("a") && device.find("Música 41").is_none());
    device
        .app
        .install_more(&rest("a"), Some((list(41..=60, "").items, Some(rest("b")))));
    device.scroll(-600.0);
    // What plays after them comes from where the list goes on now.
    device.tap("Música 41");
    let queue = device.app.engine.queue();
    assert_eq!((queue.tracks.len(), queue.pos), (60, 40));
    assert_eq!(queue.follow, follow("b"));

    // The listener decides when to ask again.
    device.scroll(-3000.0);
    device.app.install_more(&rest("b"), None);
    device.settle();
    device.tap("Tentar novamente");
    assert!(device.app.awaited[&*rest("b").token] == Awaited::Loading);
    device
        .app
        .install_more(&rest("b"), Some((list(61..=61, "").items, None)));
    device.scroll(-3000.0);
    assert!(device.find("Música 61").is_some() && device.app.awaited.is_empty());
}

#[test]
fn an_episode_can_be_heard_bit_by_bit() {
    let mut device = Device::phone();
    let folder = std::env::temp_dir().join(format!("esound-episodes-{}", std::process::id()));
    let store = Store::at(&folder);
    let mut places = store.places();
    places.keep(&episode(7).into(), Duration::from_secs(80));
    device.app.engine.set_places(places);
    device.settle();
    assert!(device.find("Continuar ouvindo").is_some());
    assert!(
        device
            .find("restam 2 min  ·  Conversa  ·  há 5 dias")
            .is_some()
    );
    device.tap(&episode(7).title);
    let queue = device.app.engine.queue();
    assert_eq!((queue.tracks.len(), &queue.follow), (1, &Follow::Radio));

    device.tap("Abrir o player");
    for (button, position) in [
        ("Avançar 15 segundos", 27),
        ("Voltar 15 segundos", 12),
        ("Voltar 15 segundos", 0),
    ] {
        device.tap(button);
        assert_eq!(device.position(), position, "{button}");
    }
    let about = Lyrics::plain("Sobre o episódio\n[00:12] Começo".into());
    let lyrics = &mut device.app.now_playing.lyrics;
    lyrics.insert(7, LyricsState::Ready(about));
    device.tap("Sobre");
    assert!(device.find("[00:12] Começo").is_some());

    device.tap("Mais opções");
    device.tap("Marcar como ouvido");
    device.press(egui::Key::BrowserBack);
    device.press(egui::Key::BrowserBack);
    assert!(device.find("Continuar ouvindo").is_none());
    drop((device, store));
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn an_episode_can_leave_those_to_go_on_with() {
    for size in [vec2(320.0, 640.0), vec2(384.0, 832.0), vec2(1040.0, 720.0)] {
        let mut device = Device::new(size);
        let mut places = crate::storage::Places::default();
        for id in [9, 8, 7] {
            places.keep(&episode(id).into(), Duration::from_secs(80));
        }
        device.app.engine.set_places(places);
        device.settle();
        let x = "Tirar de Continuar ouvindo";
        assert!(device.find("Remover da fila").is_none());
        device.tap_in_row(&episode(7).title, x);
        assert!(device.find(&episode(7).title).is_none(), "{size:?}");
        assert!(device.find(&episode(8).title).is_some());
        assert_eq!(device.app.queue.current().unwrap().id, 3, "nothing plays");
        // It has not been heard, and would go on where it was.
        assert!(!device.app.engine.heard().contains(7));
        assert_eq!(device.app.engine.begun().len(), 3);
        for _ in 0..2 {
            device.tap(x);
        }
        assert!(device.find("Continuar ouvindo").is_none() && device.find(x).is_none());
    }
}

#[test]
fn what_was_heard_has_its_own_color_in_every_list() {
    let mut device = Device::phone();
    let color = |device: &Device, text: &str| {
        let colors = device.colors.get(text);
        let colors = colors.unwrap_or_else(|| panic!("no {text:?} on the screen"));
        assert_eq!(colors.len(), 1, "{text}");
        *colors.iter().next().unwrap()
    };
    let mut places = crate::storage::Places::default();
    // Episode 9 plays for the second time.
    for (id, heard, begun) in [(7, true, false), (8, false, true), (9, true, true)] {
        places.set_heard(id, heard);
        if begun {
            places.keep(&episode(id).into(), Duration::from_secs(80));
        }
    }
    device.app.engine.set_places(places);
    let episodes: Vec<_> = (6..=9).map(episode).map(Arc::new).collect();
    let list = Shelf::of_tracks("Episódios", episodes.clone(), Follow::Radio);
    let grid = Shelf {
        layout: Layout::Grid,
        ..Shelf::of_tracks("Cartões", episodes.clone(), Follow::Radio)
    };
    for shelf in [grid, list] {
        device.app.open_tab(Screen::Home);
        device.settle();
        let page = Page {
            title: "Conversa".into(),
            shelves: vec![shelf],
            ..Default::default()
        };
        device.open("Disco 1", page);
        for (id, title, state) in [
            (6, theme::TEXT, ""),
            (7, theme::HEARD, "\u{E182} Ouvido  ·  "),
            (8, theme::TEXT, "restam 2 min  ·  "),
            (9, theme::HEARD, "restam 2 min  ·  "),
        ] {
            assert_eq!(color(&device, &episode(id).title), title, "episode {id}");
            let below = format!("{state}há 5 dias");
            let same = |(text, ..): &&(String, Rect, Rect)| *text == below;
            assert!(device.texts.iter().any(|text| same(&text)), "{below}");
        }
    }

    // The menu says what is not the case yet.
    device.tap_in_row(&episode(6).title, "Mais opções");
    device.tap("Marcar como ouvido");
    assert_eq!(color(&device, &episode(6).title), theme::HEARD);
    device.tap_in_row(&episode(6).title, "Mais opções");
    device.tap("Marcar como não ouvido");
    assert_eq!(color(&device, &episode(6).title), theme::TEXT);
    // The one that plays stands out most, as always.
    let queue = episodes.into();
    device.app.engine.set_queue(queue, 1, Follow::Nothing);
    device.settle();
    let row = &device.colors[&*episode(7).title];
    assert!(row.contains(&theme::ACCENT) && !row.contains(&theme::HEARD));
    // Songs have no such thing.
    device.app.open_tab(Screen::Home);
    device.settle();
    device.tap_in_row("Música 1", "Mais opções");
    assert!(device.find("Favoritar").is_some());
    assert!(device.find("Marcar como ouvido").is_none());
}

#[test]
fn a_search_shows_what_it_found_of_every_kind() {
    let mut device = Device::phone();
    let podcasts = Shelf::of_cards("Podcasts", Layout::Sideways, cards(1..=3));
    let episodes = Shelf::of_tracks("Episódios", vec![episode(7).into()], Follow::Radio);
    device.app.show_results(SearchResults {
        videos: tracks(1..=1),
        artists: vec![Shelf::of_cards("Artistas", Layout::Rows, cards(4..=5))],
        podcasts: vec![podcasts, episodes, Shelf::default()],
        ..Default::default()
    });
    device.app.search_query = "conversa".into();
    device.app.submitted_query = "conversa".into();
    device.tap("Buscar");
    // Nothing is said about what was not found, and videos can wait.
    assert!(device.find("Músicas").is_none() && device.find("Álbuns").is_none());
    assert!(device.find("Disco 4").is_some());
    device.tap("Podcasts");
    assert!(device.find("Disco 1").is_some() && device.find(&episode(7).title).is_some());
    device.tap("Vídeos");
    device.tap("Música 1");
    assert_eq!(device.app.source.name(), ["Rádio de ", "Música 1"]);
}

/// The length of a text and of a list that are of no use to anybody else.
/// Whoever asks for memory of exactly this size copies one of them.
const LONG: usize = 7_919;
const MANY: u64 = 1_009;

/// Counts the copies that a thread makes.
struct Watch;

thread_local! {
    static COPIES: Cell<usize> = const { Cell::new(0) };
}

/// How many there were since the last time.
fn copies() -> usize {
    COPIES.take()
}

impl Watch {
    fn see(&self, size: usize) {
        const POINTER: usize = size_of::<usize>();
        // A text that is shared has two counters in front of it.
        const SHARED: usize = (2 * POINTER + LONG).next_multiple_of(POINTER);
        const LIST: usize = MANY as usize * POINTER;
        // Some have room for one more.
        const LONGER: usize = LIST + POINTER;
        if matches!(size, LONG | SHARED | LIST | LONGER) {
            COPIES.set(COPIES.get() + 1);
        }
    }
}

// SAFETY: the allocator of the system does the work.
unsafe impl GlobalAlloc for Watch {
    unsafe fn alloc(&self, memory: std::alloc::Layout) -> *mut u8 {
        self.see(memory.size());
        unsafe { System.alloc(memory) }
    }

    unsafe fn dealloc(&self, place: *mut u8, memory: std::alloc::Layout) {
        unsafe { System.dealloc(place, memory) }
    }

    unsafe fn realloc(&self, place: *mut u8, memory: std::alloc::Layout, size: usize) -> *mut u8 {
        self.see(size);
        unsafe { System.realloc(place, memory, size) }
    }
}

#[global_allocator]
static WATCH: Watch = Watch;

fn long() -> Text {
    "x".repeat(LONG).into()
}

#[test]
fn a_copy_does_not_stay_unseen() {
    let text = long();
    let list = Arc::new(tracks(1..=MANY));
    copies();
    assert_eq!((text.clone(), Arc::clone(&list)), (text, list));
    assert_eq!(copies(), 0);
    let text = long();
    assert_eq!(copies(), 2, "the text, and what is shared of it");
    assert_eq!(text.to_string(), text);
    assert_eq!(copies(), 1);
    let mut list = Arc::new(tracks(1..=MANY));
    copies();
    let same = Arc::clone(&list);
    Arc::make_mut(&mut list).reverse();
    assert_ne!(list, same);
    assert_eq!(copies(), 1);
}

/// Lists, the queue and the player share the tracks that they show, and the
/// library its lists with the queue.
#[test]
fn no_tap_copies_a_track_or_a_list() {
    let song = |id| SavedTrack {
        youtube_id: Some(long()),
        ..track(id)
    };
    let songs = |ids: std::ops::RangeInclusive<u64>| ids.map(song).map(Arc::new).collect();
    for size in [vec2(384.0, 832.0), vec2(1040.0, 720.0)] {
        let mut device = Device::new(size);
        device.app.home[1].1 = Ok(Shelf::of_tracks("Em alta", songs(1..=30), Follow::Radio));
        let favorites: Vec<_> = songs(31..=30 + MANY);
        device.app.lib.favorites = favorites.into();
        let queue: Vec<_> = songs(1..=20);
        device
            .app
            .engine
            .set_queue(queue.into(), 2, Follow::Nothing);
        // A computer shows them right away, and nothing arrives here.
        for id in 33..=34 {
            let lyrics = &mut device.app.now_playing.lyrics;
            lyrics.insert(id, LyricsState::Missing);
        }
        let page = Page {
            title: "Disco 1".into(),
            shelves: vec![Shelf::of_tracks("Disco 1", songs(61..=80), Follow::Nothing)],
            ..Default::default()
        };
        let found = SearchResults {
            tracks: songs(81..=99),
            ..Default::default()
        };
        copies();

        device.settle();
        device.scroll(-200.0);
        device.tap("Música 5");
        assert_eq!((device.playing(), copies()), (5, 0), "start page, {size}");
        device.scroll(200.0);
        device.open("Disco 1", page);
        device.tap("Música 63");
        assert_eq!((device.playing(), copies()), (63, 0), "album, {size}");
        device.app.show_results(found);
        device.app.search_query = "canção".into();
        device.app.submitted_query = "canção".into();
        device.tap("Buscar");
        device.tap("Música 82");
        assert_eq!((device.playing(), copies()), (82, 0), "results, {size}");

        device.tap("Biblioteca");
        device.tap("Buscar nas favoritas");
        device.type_text("musica 3");
        device.tap("Música 33");
        assert_eq!((device.playing(), copies()), (33, 0), "favorites, {size}");
        device.tap_in_row("Música 34", "Mais opções");
        device.tap("Tocar a seguir");
        assert_eq!(copies(), 1, "the queue has another list now, {size}");
        device.tap_in_row("Música 35", "Mais opções");
        device.tap("Adicionar à playlist");
        device.tap("Nova playlist");
        device.type_text("Festa");
        device.press(egui::Key::Enter);
        assert_eq!(device.app.lib.playlists[0].tracks[0].id, 35);
        assert_eq!(copies(), 0, "menu, {size}");

        device.tap("Abrir o player");
        device.tap("Próxima");
        assert_eq!((device.playing(), copies()), (34, 0), "player, {size}");
        // Until it is on the disk, the library belongs to its writer as well.
        let folder = Arc::clone(device.app.store.dir());
        device.app.store = Store::at(&folder);
        device.tap("Remover das favoritas");
        assert_eq!(copies(), 0, "favorites without one, {size}");
        device.tap("A seguir");
        device.tap_in_row("Música 35", "Remover da fila");
        assert_eq!(copies(), 0, "queue, {size}");
    }
}

/// What was on the screen in the last frame was laid out once, for as long as
/// it stays there.
#[test]
fn a_frame_copies_nothing_that_is_there_already() {
    let song = |id| SavedTrack {
        title: long(),
        artist: long(),
        album: long(),
        note: long(),
        ..track(id)
    };
    // More than the screen has.
    let song = |id| if id > 30 { track(id) } else { song(id) };
    let songs = |ids: std::ops::RangeInclusive<u64>| ids.map(song).map(Arc::new).collect();
    let still = |device: &mut Device, place: &str| {
        device.settle();
        assert_eq!(device.copies_to_draw(), 0, "{place}, {}", device.size);
    };
    for size in [vec2(384.0, 832.0), vec2(1040.0, 720.0)] {
        let device = &mut Device::new(size);
        device.app.home[1].1 = Ok(Shelf::of_tracks("Em alta", songs(1..=30), Follow::Radio));
        assert_ne!(device.copies_to_draw(), 0, "they are new");
        let favorites = Arc::new(songs(1..=MANY));
        device.app.lib.downloads = Arc::clone(&favorites);
        device.app.lib.favorites = Arc::clone(&favorites);
        own(&mut device.app.lib.playlists, 1).push(Playlist {
            id: 1,
            name: long(),
            tracks: Arc::clone(&favorites),
        });
        let list = Arc::clone(&favorites);
        device.app.engine.set_queue(list, 2, Follow::Nothing);
        let words = format!("[00:10.00] {0}\n[00:15.00] {0}", long());
        let lyrics = LyricsState::Ready(Lyrics::parse(words));
        device.app.now_playing.lyrics.insert(3, lyrics);
        let mut places = crate::storage::Places::default();
        places.keep(&Arc::new(song(20)), Duration::from_secs(80));
        device.app.engine.set_places(places);
        still(device, "start");

        device.app.show_results(SearchResults {
            tracks: songs(1..=20),
            ..Default::default()
        });
        device.app.search_query = "canção".into();
        device.app.submitted_query = "canção".into();
        device.tap("Buscar");
        still(device, "results");
        device.tap("Biblioteca");
        still(device, "favorites");
        device.tap("Buscar nas favoritas");
        device.type_text("x");
        still(device, "some favorites");
        device.tap("Downloads");
        still(device, "downloads");
        device.tap("Playlists");
        still(device, "playlists");
        device.app.navigate(Screen::Playlist(1));
        still(device, "playlist");
        let page = Page {
            title: long(),
            subtitle: long(),
            about: long(),
            picture: Some((Text::default(), Shape::Square)),
            by: vec![(long(), None)],
            shelves: vec![Shelf::of_tracks("Álbum", songs(1..=20), Follow::Nothing)],
            ..Default::default()
        };
        device.app.open_tab(Screen::Home);
        device.settle();
        device.open("Disco 1", page);
        still(device, "page");
        device.app.menu = Some(Arc::clone(&favorites[4]));
        still(device, "menu");
        device.press(egui::Key::Escape);

        device.app.source = Source::Place(long());
        device.tap("Abrir o player");
        still(device, "player");
        device.tap("Letra");
        still(device, "lyrics");
        device.tap("A seguir");
        still(device, "queue");
    }
}

/// Back to the language of the other tests, also after a test that fails.
struct Spoken;

impl Drop for Spoken {
    fn drop(&mut self) {
        language::speak(None);
    }
}

#[test]
fn a_language_changes_all_at_once_and_stays() {
    let _spoken = Spoken;
    let folder = std::env::temp_dir().join(format!("esound-tongue-{}", std::process::id()));
    let mut device = Device::phone();
    device.app.store = Store::at(&folder);
    device.app.source = Source::Radio("Música 3".into());
    device.app.playback_error = Some(|say| say.offline);
    device.settle();
    assert!(device.shows("Sem conexão com a internet"));
    device.tap("Idioma");
    // Each one is found by those who speak it.
    let names = Language::ALL.map(|one| one.texts().name);
    device.fits(&names, "the languages");
    device.tap("Deutsch");
    // Closing it waits for the disk, as the end of the app does.
    device.app.store = Store::at(&folder);
    assert_eq!(device.app.store.load().language, Some(Language::German));
    assert!(!device.app.choosing_language);
    for text in ["Start", "Suchen", "Neuerscheinungen", "Im Trend"] {
        assert!(device.find(text).is_some(), "{text}");
    }
    assert!(device.shows("Keine Internetverbindung"));
    assert!(device.find("Lançamentos").is_none() && device.find("Início").is_none());
    assert_eq!(device.app.source.name(), ["Radio zu ", "Música 3"]);
    assert_eq!(language::for_services(), "de");

    // Escape changes nothing, and the first entry follows the system again.
    device.tap("Sprache");
    device.press(egui::Key::Escape);
    assert!(!device.app.choosing_language && device.find("Start").is_some());
    device.tap("Sprache");
    device.tap("Systemsprache");
    assert!(device.find("Início").is_some());
    device.app.store = Store::at(&folder);
    assert_eq!(device.app.store.load().language, None);
    drop(device);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn an_opened_page_stays_if_it_does_not_come_in_another_language() {
    let mut device = Device::phone();
    device.open("Disco 1", artist());
    let number = device.app.last_page;
    device
        .app
        .install_page(number, Err(anyhow::anyhow!("offline")));
    device.settle();
    assert!(device.app.screen == Screen::Page(number) && device.app.notice.is_none());
}

#[test]
fn every_language_fits_on_every_screen() {
    // Each thread speaks a language of its own.
    std::thread::scope(|scope| {
        for language in Language::ALL {
            scope.spawn(move || fits_on_every_screen(language));
        }
    });
}

fn fits_on_every_screen(language: Language) {
    let name = format!("esound-{}-{}", language.code(), std::process::id());
    let folder = std::env::temp_dir().join(name);
    {
        for (width, height) in [
            (320.0, 568.0),
            (360.0, 640.0),
            (384.0, 832.0),
            (832.0, 384.0 - 76.0),
            (1040.0, 720.0),
        ] {
            let mut device = Device::new(vec2(width, height));
            device.app.store = Store::at(&folder);
            device.app.lib.language = Some(language);
            device.app.speak();
            device.settle();
            let say = say();
            let wide = width >= WIDE;
            // All of a text is there, and inside of what it stands on.
            let label = |device: &Device, icon: &str, gap: &str, name: &str| {
                let text = format!("{icon}{gap}{name}");
                assert!(device.shows(&text), "{text:?} on {width}, {language:?}");
            };
            let tabs = [say.home, say.search, say.library];
            let about_app = [say.update_app, say.tunnel, say.language];
            let name = &["Sonzeira"][..if width < 350.0 { 0 } else { 1 }];
            device.fits(&[&tabs[..], &about_app, name].concat(), say.name);
            device.app.update = UpdateState::Available(Arc::default(), 0);
            device.settle();
            device.fits(&[&tabs[..], &about_app].concat(), say.name);
            label(&device, icons::ARROWS_CLOCKWISE, " ", say.update);
            if wide {
                for button in about_app {
                    assert!(device.find(button).unwrap().right() <= 200.0, "{button}");
                }
            } else {
                for tab in tabs {
                    label(&device, "", "", tab);
                }
            }

            device.app.tunnel_dialog = TunnelDialog::Open;
            device.settle();
            device.fits(&[say.close, say.tunnel_start], say.name);
            device.app.tunnel_dialog = TunnelDialog::Closed;

            let song = track(20).into();
            device.app.menu = Some(song);
            device.settle();
            label(&device, "", "", say.add_favorite);
            for choice in [say.add_favorite, say.play_next, say.add_to_playlist] {
                assert!(device.find(choice).is_some(), "{choice}");
            }
            device.app.menu = None;

            device.settle();
            device.tap(say.library);
            label(&device, "", "", say.no_favorites);
            device.tap(say.playlists);
            device.tap(say.new_playlist);
            device.type_text("Um nome que não cabe inteiro em nenhum destes campos");
            device.fits(&[say.new_playlist, say.clear, say.create], say.name);
            let field = device.find(say.new_playlist).unwrap();
            assert!(field.width() > 110.0, "{field:?} on {width}, {language:?}");

            device.app.now_playing.open();
            device.settle();
            let panes = [(icons::LYRICS, say.lyrics), (icons::QUEUE, say.up_next)];
            device.fits(&panes.map(|(_, name)| name), say.name);
            for (icon, name) in panes {
                let text = format!("{icon}  {name}");
                let mut texts = device.texts.iter();
                let (_, text, _) = texts.find(|(other, ..)| *other == text).unwrap();
                let pill = device.find(name).unwrap();
                assert!(pill.shrink(4.0).contains_rect(*text), "{name} on {width}");
            }
            device.app.now_playing.close();

            // On its side, a phone has to scroll to these.
            if height < 400.0 {
                continue;
            }
            let page = Link::Page(link(PageKind::Artist, "Banda"));
            device.app.open(page, "Banda".into());
            device.app.install_page(device.app.last_page, Ok(artist()));
            device.settle();
            device.fits(&[say.play, say.follow], say.name);
            device.tap(say.follow);
            device.fits(&[say.play, say.following], say.name);
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}
