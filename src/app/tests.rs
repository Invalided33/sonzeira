//! The UI without a window, a network or a speaker. The tests find controls by
//! the names that a screen reader would say, and tap or drag them.

use super::now_playing::LyricsState;
use super::*;
use crate::cover::Cover;
use crate::lyrics::Lyrics;
use egui::{Event, Pos2, vec2};

const TOTAL: Duration = Duration::from_secs(200);

pub(super) fn playback(track: &SavedTrack, position: Duration) -> Option<Playback> {
    Some(Playback {
        track: track.clone(),
        position,
        total: TOTAL,
        paused: false,
        loading: false,
        ready: true,
    })
}

/// Its audio is a file, so playing it needs no network either.
fn track(id: u64) -> SavedTrack {
    SavedTrack {
        title: format!("Música {id}"),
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

fn episode(id: u64) -> SavedTrack {
    SavedTrack {
        title: format!("Episódio {id}, com um título que precisa de duas linhas inteiras"),
        artist: "Conversa".into(),
        kind: Kind::Episode,
        note: "há 5 dias".into(),
        pages: vec![link(PageKind::Podcast, "Conversa")],
        ..track(id)
    }
}

struct Device {
    ctx: egui::Context,
    app: EsoundApp,
    size: Vec2,
    time: f64,
    /// Name and place of everything on the screen.
    widgets: Vec<(String, Rect)>,
    /// Each text and icon, where it is painted, and what cuts it off.
    texts: Vec<(String, Rect, Rect)>,
}

/// Entries that nobody has to load a picture for.
fn cards(names: std::ops::RangeInclusive<u32>) -> Vec<Card> {
    let card = |i| Card {
        title: format!("Disco {i}"),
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
        id: format!("id of {name}"),
        params: String::new(),
    }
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
        let mut app = EsoundApp::with(&ctx, engine, store, None);
        app.lib = Library::default();
        let releases = Shelf::of_cards("Lançamentos", Layout::Sideways, cards(1..=24));
        let chart = Shelf::of_tracks("Em alta", (1..=30).map(track).collect(), Follow::Radio);
        app.home = vec![
            (HomePart::Releases, Ok(releases)),
            (HomePart::Chart, Ok(chart)),
        ];
        let queue = (1..=6).map(track).collect();
        app.engine.set_queue(queue, 2, Follow::Nothing);
        app.fake_position = Some(Duration::from_secs(12));
        let lyrics = (0..20).map(|i| format!("[00:{:02}.00] Verso {i}\n", i * 3));
        for id in 1..=6 {
            let lyrics = Lyrics::parse(&lyrics.clone().collect::<String>());
            let state = LyricsState::Ready(lyrics);
            app.now_playing.lyrics.insert(id, state);
        }
        let mut device = Self {
            ctx,
            app,
            size,
            time: 0.0,
            widgets: Vec::new(),
            texts: Vec::new(),
        };
        device.settle();
        device
    }

    fn phone() -> Self {
        Self::new(vec2(384.0, 832.0))
    }

    /// Draw once. Returns whether something is still moving.
    fn frame(&mut self, events: Vec<Event>) -> bool {
        self.time += 1.0 / 60.0;
        self.app.queue = self.app.engine.queue();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |ui| self.app.draw(ui));
        output.textures_delta.clear();
        let texts = output.shapes.iter().filter_map(|painted| {
            let egui::Shape::Text(text) = &painted.shape else {
                return None;
            };
            let place = text.visual_bounding_rect();
            Some((text.galley.text().to_owned(), place, painted.clip_rect))
        });
        self.texts = texts.collect();
        let tree = output.platform_output.accesskit_update.unwrap();
        self.widgets = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| {
                let bounds = node.bounds()?;
                let [left, top, right, bottom] =
                    [bounds.x0, bounds.y0, bounds.x1, bounds.y1].map(|v| v as f32);
                let rect = Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
                Some((node.label().or(node.value())?.to_owned(), rect))
            })
            .collect();
        output.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero()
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
        let names: Vec<_> = self.widgets.iter().map(|(name, _)| name).collect();
        let place = self
            .find(name)
            .unwrap_or_else(|| panic!("no {name:?} in {names:?}"));
        self.tap_at(place.center());
    }

    /// Tap a button that every row has.
    fn tap_in_row(&mut self, row: &str, name: &str) {
        let row = self.find(row).unwrap().center();
        let buttons = self.widgets.iter().filter(|(label, _)| label == name);
        let distance = |rect: &Rect| (rect.center().y - row.y).abs();
        let nearest = buttons.min_by(|(_, a), (_, b)| distance(a).total_cmp(&distance(b)));
        self.tap_at(nearest.unwrap().1.center());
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
        self.app.install_page(self.app.last_page, Some(page));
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
        device
            .app
            .engine
            .set_queue(vec![episode(7), episode(8)], 0, Follow::Nothing);
        device.settle();
        let more = ["Voltar 15 segundos", "Avançar 15 segundos", "Sobre"];
        device.fits(&[&common[..], &more].concat(), "an episode");
    }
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

    device.tap("Ver a capa");
    assert!(device.find("Verso 16").is_none());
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
    device.app.show_results(SearchResults {
        tracks: vec![
            version(1, "Canção", "Canção"),
            version(2, "Canção", "Um álbum"),
            video,
        ],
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
            device.app.screen.clone(),
        )
    };
    let playlist = Screen::Playlist(1);
    assert_eq!(state(&device), (true, true, true, playlist.clone()));
    for expected in [
        (false, true, true, playlist.clone()),
        (false, false, true, playlist.clone()),
        (false, false, false, playlist),
        (false, false, false, Screen::Library),
        (false, false, false, Screen::Home),
        (false, false, false, Screen::Home),
    ] {
        device.press(egui::Key::BrowserBack);
        assert_eq!(state(&device), expected);
    }
}

#[test]
fn a_song_menu_works_from_any_list() {
    let mut device = Device::phone();
    let song = track(20);
    device.app.menu = Some(song.clone());
    device.settle();
    device.tap("Tocar a seguir");
    assert_eq!(device.app.engine.queue().next().unwrap().id, 20);
    device.app.menu = Some(song.clone());
    device.settle();
    device.tap("Adicionar à playlist");
    assert_eq!(device.app.add_target.as_ref().unwrap().id, 20);
    // The song that plays cannot come after itself.
    device.press(egui::Key::BrowserBack);
    device.app.menu = Some(track(3));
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
    device.app.menu = Some(SavedTrack {
        pages: pages.map(page).into(),
        ..track(20)
    });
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
    device.app.add_target = Some(track(7));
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
    device.app.lib.favorites = (1..=40).map(track).collect();
    device.app.lib.downloads = vec![track(7), track(8)];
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
    device.app.lib.favorites = vec![track(1)];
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
        device.app.update = UpdateState::Available(Update::default());
        device.settle();
        let tabs = ["Início", "Buscar", "Biblioteca"];
        let others = ["Sonzeira", "Túnel do YouTube", "Atualizar o app"];
        device.fits(&[tabs, others].concat(), "start");
        device.app.lib.favorites = vec![track(1)];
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
fn artwork(name: &str, size: u32) -> String {
    format!("http://127.0.0.1:9/{name}/{size}x{size}-000000-80-0-0.jpg")
}

fn picture(size: u32) -> Option<Cover> {
    let image = egui::ColorImage::filled([size as usize; 2], Color32::RED);
    Some(Cover {
        image,
        bytes: Default::default(),
        tint: Color32::RED,
    })
}

#[test]
fn a_large_cover_gets_sharp_as_soon_as_it_can() {
    let device = &mut Device::phone();
    let ctx = device.ctx.clone();
    let shown = |device: &mut Device, link: &str, pixels| {
        let texture = device.app.sharp_cover(Some(link), Vec2::splat(pixels));
        texture.map(|texture| texture.size()[0])
    };
    let [small, sharp] = [250, 500].map(|size| artwork("a", size));
    // Alone, a large cover only asks for the size that it needs.
    assert_eq!(shown(device, &small, 480.0), None);
    assert!(device.app.covers.contains_key(&sharp) && !device.app.covers.contains_key(&small));
    // The one of a list stands in until then, and goes on being the right one there.
    assert_eq!(shown(device, &small, 120.0), None);
    device.app.install_cover(&ctx, small.clone(), picture(250));
    assert_eq!(shown(device, &small, 480.0), Some(250));
    device.app.install_cover(&ctx, sharp, picture(500));
    assert_eq!(shown(device, &small, 480.0), Some(500));
    assert_eq!(shown(device, &small, 120.0), Some(250));

    // Some have no larger one.
    let small = artwork("b", 250);
    assert_eq!(shown(device, &small, 480.0), None);
    device.app.install_cover(&ctx, artwork("b", 500), None);
    assert_eq!(shown(device, &small, 480.0), None);
    device.app.install_cover(&ctx, small.clone(), picture(250));
    assert_eq!(shown(device, &small, 480.0), Some(250));
}

#[test]
fn covers_out_of_sight_make_room_for_others() {
    let device = &mut Device::phone();
    let ctx = device.ctx.clone();
    let many = COVER_MEMORY / (4 * 1000 * 1000) + 3;
    let links: Vec<_> = (0..many).map(|i| artwork(&i.to_string(), 1000)).collect();
    let here = |device: &mut Device| {
        let ready = links.iter().filter(|link| {
            let cover = device.app.covers.get(*link);
            cover.is_some_and(|(state, _)| matches!(state, CoverState::Ready(..)))
        });
        ready.cloned().collect::<Vec<_>>()
    };
    for link in &links {
        // The first one stays on the screen all the time.
        device.app.load_cover(Some(&links[0]));
        device.app.load_cover(Some(link));
        device.app.install_cover(&ctx, link.clone(), picture(1000));
        device.frame(Vec::new());
    }
    let last = &links[4..];
    assert_eq!(here(device), [&links[..1], last].concat());

    // However many the screen has, all of them stay.
    for link in &links {
        device.app.load_cover(Some(link));
    }
    for link in &links[1..4] {
        device.app.install_cover(&ctx, link.clone(), picture(1000));
    }
    assert_eq!(here(device), links);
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
    let next = EsoundApp::with(&device.ctx, engine, Store::at(&folder), player);
    assert_eq!(next.player.unwrap().volume, volume);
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
    device.app.update = UpdateState::Installing(Update::default(), 0.4);
    device.settle();
    device.tap(button);
    assert!(matches!(device.app.update, UpdateState::Installing(_, 0.4)));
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
    let chart = Shelf::of_tracks("Em alta", vec![track(1)], Follow::Radio);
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
        ..Shelf::of_tracks(
            "Top músicas",
            (11..=15).map(track).collect(),
            Follow::List("songs".into()),
        )
    };
    let albums = Shelf::of_cards("Álbuns", Layout::Sideways, cards(1..=10));
    Page {
        title: "Banda".into(),
        subtitle: "8 mi ouvintes mensais".into(),
        about: "Uma história comprida. ".repeat(40),
        picture: Some((String::new(), Shape::Wide)),
        link: Some(link(PageKind::Artist, "Banda")),
        shelves: vec![songs, albums],
        ..Default::default()
    }
}

#[test]
fn the_menu_of_a_song_leads_to_its_artist() {
    let mut device = Device::phone();
    device.app.menu = Some(SavedTrack {
        pages: vec![
            link(PageKind::Artist, "Banda"),
            link(PageKind::Album, "Dois"),
        ],
        ..track(20)
    });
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
        (&queue.follow, &*device.app.source),
        (&Follow::List("songs".into()), "Banda")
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
    device.app.install_page(number, None);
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
    device.app.install_page(number + 1, None);
    device.app.install_page(number + 1, Some(artist()));
    assert_eq!(
        (&device.app.screen, device.app.pages.len()),
        (&Screen::Home, 0)
    );
    assert!(device.app.notice.is_none());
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
        common: Box::default(),
    };
    let list = |ids: std::ops::RangeInclusive<u64>, token| Shelf {
        rest: Some(rest(token)),
        ..Shelf::of_tracks("Todas", ids.map(track).collect(), follow(token))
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
    places.keep(&episode(7), Duration::from_secs(80));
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
    let about = Lyrics::Plain(vec!["Sobre o episódio".into(), "[00:12] Começo".into()]);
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
fn a_search_shows_what_it_found_of_every_kind() {
    let mut device = Device::phone();
    let podcasts = Shelf::of_cards("Podcasts", Layout::Sideways, cards(1..=3));
    let episodes = Shelf::of_tracks("Episódios", vec![episode(7)], Follow::Radio);
    device.app.show_results(SearchResults {
        videos: vec![track(1)],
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
    assert_eq!(device.app.source, "Rádio de Música 1");
}
