//! The full player: cover, seeking, lyrics and what plays next.
//!
//! It is a sheet over the whole window. The controls stay in place at the
//! bottom, in reach of the thumb. Above them, the cover gives way to the lyrics
//! or the queue. A window that is wide enough shows the cover beside either.

use super::*;
use crate::lyrics::Lyrics;
use crate::theme::Font;
use egui::epaint::Vertex;
use egui::{Align, Layout, UiBuilder, pos2, vec2};

/// The lyrics stay where the listener scrolled them for this many seconds.
const BROWSE: f64 = 3.0;

/// What fills the space above the controls.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Pane {
    #[default]
    Cover,
    Lyrics,
    Queue,
}

pub(super) enum LyricsState {
    Loading,
    Ready(Lyrics),
    /// The lyrics service does not know the song.
    Missing,
    Failed,
}

#[derive(Clone, Copy)]
enum Axis {
    Horizontal,
    Vertical,
}

pub(super) struct NowPlaying {
    open: bool,
    /// How much of the sheet is below the window, from 0 to 1.
    closed: f32,
    pane: Pane,
    /// What the finger on the sheet is doing.
    drag: Option<Axis>,
    /// How far a swipe moved the cover sideways.
    slide: f32,
    /// Main colour of the cover, on its way from the previous song's.
    tint: Option<[f32; 3]>,
    pub lyrics: HashMap<u64, LyricsState>,
    lines: Lines,
    /// The style of the rest of the app, and the same for lists on a colored
    /// background.
    styles: Option<[Arc<egui::Style>; 2]>,
    /// The last song that was looked for in the favorites, and whether it was
    /// there. It takes longer the more there are.
    favorite: (u64, bool),
    favorites: Seen,
    background: Gradient,
    /// Of a list.
    edges: [Gradient; 2],
    /// The song and line that the lyrics last scrolled to. Within a song they
    /// glide, and otherwise start in the right place.
    followed: Option<(u64, usize)>,
    /// When the listener last scrolled the lyrics.
    browsed: Option<f64>,
    /// Reading along should not end with the screen turning off by itself.
    screen_on: bool,
}

impl Default for NowPlaying {
    fn default() -> Self {
        Self {
            open: false,
            closed: 1.0,
            pane: Pane::default(),
            drag: None,
            slide: 0.0,
            tint: None,
            lyrics: HashMap::new(),
            lines: Lines::default(),
            styles: None,
            favorite: (0, false),
            favorites: Seen::default(),
            background: Gradient::default(),
            edges: Default::default(),
            followed: None,
            browsed: None,
            screen_on: false,
        }
    }
}

impl NowPlaying {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn covers_all(&self) -> bool {
        self.closed <= 0.0
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn open(&mut self) {
        self.open = true;
        self.show(Pane::Cover);
        self.retry_lyrics();
    }

    /// Forget failed lookups, so that they are made again.
    pub fn retry_lyrics(&mut self) {
        self.lyrics
            .retain(|_, lyrics| !matches!(lyrics, LyricsState::Failed));
    }

    /// Go back one step. `false` if the player is closed already.
    pub fn dismiss(&mut self, wide: bool) -> bool {
        if self.open && self.pane != Pane::Cover && !wide {
            self.show(Pane::Cover);
            return true;
        }
        std::mem::take(&mut self.open)
    }

    #[cfg(test)]
    pub fn browse(&mut self, now: f64) {
        self.browsed = Some(now);
    }

    fn show(&mut self, pane: Pane) {
        self.pane = pane;
        self.followed = None;
        self.browsed = None;
    }

    /// Move towards where the finger left off to.
    pub fn animate(&mut self, ctx: &egui::Context, height: f32) {
        if self.drag.is_none() {
            let closed = if self.open { 0.0 } else { 1.0 };
            approach(ctx, &mut self.closed, closed, 0.5 / height);
            approach(ctx, &mut self.slide, 0.0, 0.5);
        }
    }

    fn approach_tint(&mut self, ctx: &egui::Context, tint: Color32) -> Color32 {
        let target = [tint.r(), tint.g(), tint.b()].map(f32::from);
        let current = self.tint.get_or_insert(target);
        for (value, target) in current.iter_mut().zip(target) {
            approach(ctx, value, target, 0.5);
        }
        let [r, g, b] = current.map(|value| value.round() as u8);
        Color32::from_rgb(r, g, b)
    }
}

/// The size of each line of lyrics or notes. Those out of sight take their
/// place without being laid out in every frame.
#[derive(Default)]
struct Lines {
    /// The song, and the width that there is.
    of: (u64, f32),
    sizes: Vec<Vec2>,
}

impl Lines {
    fn begin(&mut self, song: u64, width: f32) {
        if self.of != (song, width) {
            self.of = (song, width);
            self.sizes.clear();
        }
    }

    /// Line `i`, with a margin above and below it. One that can be tapped is as
    /// wide as the list.
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        (text, font, color): (&str, Font, Color32),
        margin: f32,
        sense: Sense,
    ) -> egui::Response {
        let width = ui.available_width();
        let words = Words::new(text, font, color).within(width, usize::MAX);
        if i == self.sizes.len() {
            self.sizes.push(words.lay_out(ui.ctx()).size());
        }
        let known = self.sizes[i];
        let (width, role) = if sense.senses_click() {
            (width, egui::Role::Button)
        } else {
            (known.x, egui::Role::Label)
        };
        let (place, line) = ui.allocate_exact_size(vec2(width, known.y + 2.0 * margin), sense);
        line.widget_info(|| egui::WidgetInfo::labeled(role, ui.is_enabled(), text));
        if ui.is_rect_visible(place) {
            let text = words.lay_out(ui.ctx());
            // The font for its script may have arrived just now.
            if text.size() != known {
                self.of = Default::default();
                ui.ctx().request_repaint();
            }
            words::draw(ui.painter(), place.min + vec2(0.0, margin), text);
        }
        line
    }
}

/// Cover most of the distance to `target` in a tenth of a second.
fn approach(ctx: &egui::Context, value: &mut f32, target: f32, precision: f32) {
    if (*value - target).abs() <= precision {
        *value = target;
        return;
    }
    let elapsed = ctx.input(|i| i.stable_dt).min(0.05);
    *value = egui::lerp(*value..=target, 1.0 - (-16.0 * elapsed).exp());
    ctx.request_repaint();
}

fn cut_top(rect: &mut Rect, height: f32) -> Rect {
    let (top, rest) = rect.split_top_bottom_at_y(rect.top() + height);
    *rect = rest;
    top
}

fn cut_bottom(rect: &mut Rect, height: f32) -> Rect {
    let (rest, bottom) = rect.split_top_bottom_at_y(rect.bottom() - height);
    *rect = rest;
    bottom
}

fn child(ui: &mut egui::Ui, rect: Rect, layout: Layout) -> egui::Ui {
    ui.new_child(UiBuilder::new().max_rect(rect).layout(layout))
}

/// A rectangle that changes its colour on the way down. Most of the time, it is
/// the same as in the last frame.
#[derive(Default)]
pub(super) struct Gradient(Arc<egui::Mesh>);

impl Gradient {
    pub fn paint(&mut self, painter: &egui::Painter, rect: Rect, top: Color32, bottom: Color32) {
        let corners = [
            (rect.left_top(), top),
            (rect.right_top(), top),
            (rect.left_bottom(), bottom),
            (rect.right_bottom(), bottom),
        ];
        let corners = corners.map(|(place, color)| Vertex::untextured(place, color));
        if self.0.vertices != corners {
            let mesh = Arc::make_mut(&mut self.0);
            mesh.vertices.clear();
            mesh.vertices.extend(corners);
            mesh.indices.clear();
            mesh.indices.extend([0, 1, 2, 1, 2, 3]);
        }
        painter.add(Arc::clone(&self.0));
    }
}

/// The background of the sheet.
#[derive(Clone, Copy)]
struct Backdrop {
    sheet: Rect,
    tint: Color32,
}

impl Backdrop {
    fn at(&self, y: f32) -> Color32 {
        let depth = ((y - self.sheet.top()) / self.sheet.height()).clamp(0.0, 1.0);
        self.tint.lerp_to_gamma(theme::BG, 0.85 * depth)
    }

    /// Let a list fade out at both ends instead of cutting through a line.
    fn fade_edges(&self, edges: &mut [Gradient; 2], painter: &egui::Painter, list: Rect) {
        let [mut top, mut bottom] = [list; 2];
        top.max.y = list.top() + 20.0;
        bottom.min.y = list.bottom() - 20.0;
        let clear = Color32::TRANSPARENT;
        edges[0].paint(painter, top, self.at(list.top()), clear);
        edges[1].paint(painter, bottom, clear, self.at(list.bottom()));
    }
}

impl EsoundApp {
    pub(super) fn ui_now_playing(&mut self, ui: &mut egui::Ui, playback: &Playback, screen: Rect) {
        let wide = screen.width() >= WIDE;
        let shown = match self.now_playing.pane {
            Pane::Cover if wide => Pane::Lyrics,
            pane => pane,
        };
        let reading = self.now_playing.open && shown == Pane::Lyrics && !playback.paused;
        if reading != self.now_playing.screen_on {
            self.now_playing.screen_on = reading;
            crate::media_session::keep_screen_on(reading);
        }
        if self.now_playing.closed >= 1.0 {
            self.now_playing.tint = None;
            return;
        }
        self.load_lyrics(playback);
        // Have the next cover ready for a swipe.
        if let Some(next) = self.queue.next().map(Arc::clone) {
            self.load_cover(next.cover.as_ref());
        }

        let sheet = screen.translate(vec2(0.0, self.now_playing.closed * screen.height()));
        let ui = &mut ui.new_child(UiBuilder::new().id_salt("now_playing").max_rect(sheet));
        // Nothing underneath reacts while the sheet moves.
        ui.interact(
            sheet,
            ui.make_persistent_id("sheet"),
            Sense::click_and_drag(),
        );
        // The usual one assumes that lists have a plain background. One other
        // serves until the app looks different.
        let styles = self.now_playing.styles.take();
        let styles = styles.filter(|[usual, _]| Arc::ptr_eq(usual, ui.style()));
        let [_, style] = self.now_playing.styles.insert(styles.unwrap_or_else(|| {
            let mut style = egui::Style::clone(ui.style());
            style.spacing.scroll.fade.strength = 0.0;
            [Arc::clone(ui.style()), Arc::new(style)]
        }));
        ui.set_style(Arc::clone(style));

        let tint = self
            .load_cover(playback.track.cover.as_ref())
            .map_or(theme::BG_ELEV, |artwork| artwork.tint);
        let backdrop = Backdrop {
            sheet,
            tint: self.now_playing.approach_tint(ui.ctx(), tint),
        };
        self.now_playing.background.paint(
            ui.painter(),
            sheet,
            backdrop.at(sheet.top()),
            backdrop.at(sheet.bottom()),
        );

        let mut main = (sheet - insets(ui.ctx())).shrink2(vec2(20.0, 0.0));
        main.max.y -= 8.0;
        let mut side = main;
        // What is above and below the cover. The name of an episode takes more
        // than a line.
        let is_episode = playback.track.kind == Kind::Episode;
        let (header, scrubber, transport) = (52.0, 46.0, 72.0);
        let title = if is_episode { 66.0 } else { 58.0 };
        if wide {
            // As wide as a square cover gets, if that is enough for the rest.
            let cover = main.height() - header - title - 6.0 - scrubber - transport;
            main.max.x = main.left() + (main.width() * 0.44).min(cover.max(480.0));
            side.min.x = main.right() + 32.0;
            side.min.y += 6.0;
        }
        let header = cut_top(&mut main, header);
        let switch = if wide {
            cut_top(&mut side, 42.0)
        } else {
            let switch = cut_bottom(&mut main, 42.0);
            main.max.y -= 6.0;
            switch
        };
        let transport = cut_bottom(&mut main, transport);
        let scrubber = cut_bottom(&mut main, scrubber);
        let title = cut_bottom(&mut main, title);
        main.max.y -= 6.0;

        // On a phone held sideways, the cover gets too small to be worth it.
        let cover = (wide || shown == Pane::Cover) && main.width().min(main.height()) >= 110.0;
        self.grip(ui, if cover { header.union(title) } else { header });
        self.player_header(ui, header, playback);
        if cover {
            self.cover_pane(ui, main, playback, !wide);
        }
        self.song_title(ui, title, playback, !cover);
        self.scrubber(ui, scrubber, playback);
        self.transport(ui, transport, playback, 66.0);
        self.pane_switch(ui, switch, shown, playback.track.kind);

        let list = if wide {
            side.with_min_y(side.top() + 8.0)
        } else {
            main
        };
        match shown {
            Pane::Cover => return,
            Pane::Lyrics => self.lyrics_pane(ui, list, playback),
            Pane::Queue => self.queue_pane(ui, list),
        }
        backdrop.fade_edges(&mut self.now_playing.edges, ui.painter(), list);
    }

    /// Ask for the lyrics once the song plays. Only then the length of its
    /// audio is known, which tells apart lyrics of different recordings.
    fn load_lyrics(&mut self, playback: &Playback) {
        let id = playback.track.id;
        let settled = playback.ready || self.playback_error.is_some();
        if !settled || self.now_playing.lyrics.contains_key(&id) {
            return;
        }
        self.now_playing.lyrics.insert(id, LyricsState::Loading);
        let length = playback.total.as_secs_f32().round() as u32;
        self.engine
            .fetch_lyrics(Arc::clone(&playback.track), length);
    }

    /// Pull the sheet down to close it, or swipe to change the song.
    fn grip(&mut self, ui: &egui::Ui, rect: Rect) {
        let grip = ui.interact(rect, ui.make_persistent_id("grip"), Sense::click_and_drag());
        let player = &mut self.now_playing;
        if let Some(moved) = grip.total_drag_delta() {
            // The first movement decides which of the two it is.
            if player.drag.is_none() && moved.length() > 6.0 {
                player.drag = Some(if moved.x.abs() > moved.y.abs() {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                });
            }
            match player.drag {
                Some(Axis::Horizontal) => player.slide = moved.x,
                Some(Axis::Vertical) => {
                    // A sheet that is out of sight could not see the drag end.
                    player.closed = (moved.y / ui.max_rect().height()).clamp(0.0, 0.99);
                }
                None => {}
            }
        } else if let Some(axis) = player.drag.take() {
            let pulled = player.closed * ui.max_rect().height();
            let speed = ui.input(|i| i.pointer.velocity().y);
            match axis {
                Axis::Vertical if pulled > 110.0 || (pulled > 16.0 && speed > 700.0) => {
                    player.open = false;
                }
                Axis::Horizontal if player.slide.abs() > 64.0 => {
                    let forward = player.slide < 0.0;
                    let changed = if forward {
                        self.next_track()
                    } else {
                        self.prev_track()
                    };
                    if changed {
                        // The new cover follows from the other side.
                        let side = if forward { 0.6 } else { -0.6 };
                        self.now_playing.slide = side * rect.width();
                    }
                }
                _ => {}
            }
            ui.ctx().request_repaint();
        }
    }

    fn player_header(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback) {
        // Line up the glyphs, and not their touch targets, with the cover.
        let row = rect.expand2(vec2(10.0, 0.0));
        let button = |align, icon, name| {
            let size = Vec2::splat(44.0);
            let place = Align2([align, Align::Center]).align_size_within_rect(size, row);
            let button = ui.interact(place, ui.make_persistent_id(name), Sense::click());
            Self::button_icon(ui, button, icon, theme::TEXT, name).clicked()
        };
        if button(Align::Min, icons::CARET_DOWN, say().close) {
            self.now_playing.open = false;
        }
        if button(Align::Max, icons::DOTS_THREE, say().more_options) {
            self.menu = Some(Arc::clone(&playback.track));
        }
        let place = Rect::from_center_size(rect.center(), vec2(rect.width() - 88.0, 36.0));
        let dim = Color32::from_white_alpha(190);
        let source = self.source.name().map(|part| (part, theme::TEXT));
        let texts = [
            Words::new(say().playing_from, theme::regular(12.0), dim),
            Words::of(&source, theme::bold(14.0)),
        ];
        let texts = texts.map(|words| words.within(place.width(), 1));
        let texts = texts.map(|words| (words, words.lay_out(ui.ctx())));
        Self::texts(ui, ui.clip_rect(), place, Align::Center, 1.0, texts);
    }

    fn song_title(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback, thumbnail: bool) {
        let track = &playback.track;
        let player = &mut self.now_playing;
        if player.favorites.is_new(&self.lib.favorites) || player.favorite.0 != track.id {
            player.favorite = (track.id, self.lib.is_favorite(track.id));
        }
        let (heart, color, label) = if player.favorite.1 {
            (icons::HEART_FILLED, theme::ACCENT, say().remove_favorite)
        } else {
            (icons::HEART_STRAIGHT, theme::TEXT, say().add_favorite)
        };
        let favorite = rect.with_max_x(rect.right() + 10.0);
        let favorite = Align2::RIGHT_CENTER.align_size_within_rect(Vec2::splat(48.0), favorite);
        let favorite = ui.interact(favorite, ui.make_persistent_id("favorite"), Sense::click());
        let favorite = Self::button_icon(ui, favorite, heart, color, label);
        let mut text = rect.with_max_x(favorite.rect.left() - 8.0);
        let (title, artist) = if thumbnail {
            let cover =
                Rect::from_center_size(rect.left_center() + vec2(24.0, 0.0), Vec2::splat(48.0));
            self.paint_cover(ui, track.cover.as_ref(), cover, 8, Fit::Whole);
            let back = ui.interact(cover, ui.make_persistent_id("thumbnail"), Sense::click());
            let name = say().see_cover;
            back.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name)
            });
            let name = Words::new(name, TOOLTIP, theme::TEXT);
            if name.explain(back).clicked() {
                self.now_playing.show(Pane::Cover);
            }
            text.min.x = cover.right() + 12.0;
            (18.0, 14.0)
        } else {
            (22.0, 15.0)
        };
        let (title, lines) = match track.kind {
            Kind::Episode => (17.0, 2),
            Kind::Music | Kind::Video => (title, 1),
        };
        Self::metadata(
            ui,
            text,
            Align::Min,
            Words::new(&track.title, theme::bold(title), theme::TEXT),
            lines,
            Words::new(
                &track.artist,
                theme::regular(artist),
                Color32::from_white_alpha(190),
            ),
        );
        if favorite.clicked() {
            self.toggle_favorite(track);
        }
    }

    /// The cover, with the lines being sung below it.
    fn cover_pane(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback, lyrics: bool) {
        let mut rect = rect;
        if lyrics {
            let preview = cut_bottom(&mut rect, 54.0);
            rect.max.y -= 4.0;
            self.lyrics_preview(ui, preview, playback);
        }
        let slide = self.now_playing.slide;
        let url = playback.track.cover.as_ref();
        let pixels = rect.size() * ui.pixels_per_point();
        let picture = self.sharp_cover(url, pixels, Fit::Whole);
        // As large as it gets here, in the shape that it has.
        let shape = picture
            .as_ref()
            .map(|picture| picture.texture.resolution_vec2());
        let shape = shape.unwrap_or(Vec2::splat(1.0));
        let size = shape * Fit::Whole.zoom(shape, rect.size());
        let cover = Rect::from_center_size(rect.center() + vec2(slide, 0.0), size);
        let mut ui = child(ui, cover, Layout::default());
        ui.multiply_opacity(1.0 - (slide.abs() / rect.width()).min(1.0));
        let shadow = egui::Shadow {
            offset: [0, 8],
            blur: 28,
            spread: 0,
            color: Color32::from_black_alpha(110),
        };
        ui.painter().add(shadow.as_shape(cover, 14));
        paint_picture(&ui, picture, cover, 14, Fit::Whole);
    }

    /// The current line and the next one. The space is there for every song, so
    /// that nothing moves when the lyrics arrive.
    fn lyrics_preview(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback) {
        let state = self.now_playing.lyrics.get(&playback.track.id);
        let Some(LyricsState::Ready(Lyrics::Synced(lines))) = state else {
            return;
        };
        let current = lines.at(playback.position);
        let next = current.map_or(0, |line| line + 1);
        let lines = [current.and_then(|line| lines.get(line)), lines.get(next)];
        if let Some((start, _)) = lines[1] {
            playback.draw_at(ui.ctx(), start.as_secs_f32());
        }
        let open = ui.interact(rect, ui.make_persistent_id("preview"), Sense::click());
        let name = say().see_lyrics;
        open.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name));
        let open = Words::new(name, TOOLTIP, theme::TEXT).explain(open);
        let texts = [(lines[0], 17.0, 255), (lines[1], 15.0, 165)];
        let texts = texts.map(|(line, size, alpha)| {
            let words = match line {
                Some((_, words)) if !words.is_empty() => words,
                // Nobody sings yet, or for the moment.
                _ if alpha == 255 => icons::MUSIC_NOTES,
                _ => " ",
            };
            let words = Words::new(words, theme::bold(size), Color32::from_white_alpha(alpha));
            let words = words.within(rect.width(), 1);
            (words, words.lay_out(ui.ctx()))
        });
        let place = rect.with_min_y(rect.top() + 6.0);
        Self::texts(ui, ui.clip_rect(), place, Align::Center, 3.0, texts);
        if open.clicked() {
            self.now_playing.show(Pane::Lyrics);
        }
    }

    /// Lyrics and queue, one tap away from the cover and from each other. An
    /// episode has notes in place of lyrics.
    fn pane_switch(&mut self, ui: &mut egui::Ui, rect: Rect, shown: Pane, kind: Kind) {
        let gap = 12.0;
        let width = ((rect.width() - gap) / 2.0).min(200.0);
        let start = rect.center().x - width - gap / 2.0;
        let words = match kind {
            Kind::Episode => (Pane::Lyrics, icons::NOTES, say().about),
            Kind::Music | Kind::Video => (Pane::Lyrics, icons::LYRICS, say().lyrics),
        };
        for (i, (pane, icon, label)) in [words, (Pane::Queue, icons::QUEUE, say().up_next)]
            .into_iter()
            .enumerate()
        {
            let pill = Rect::from_min_size(
                pos2(start + i as f32 * (width + gap), rect.top()),
                vec2(width, rect.height()),
            );
            let selected = shown == pane;
            let response = ui.interact(pill, ui.make_persistent_id(label), Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, label)
            });
            let (fill, color) = if selected {
                (theme::TEXT, theme::BG)
            } else {
                (Color32::from_white_alpha(24), theme::TEXT)
            };
            ui.painter().rect_filled(pill, 21, fill);
            let text = [icon, "  ", label].map(|part| (part, color));
            let text = Words::of(&text, theme::regular(15.0));
            text.paint(ui, pill.center(), Align2::CENTER_CENTER);
            if response.clicked() {
                self.now_playing
                    .show(if selected { Pane::Cover } else { pane });
            }
        }
    }

    // --- lyrics -------------------------------------------------------

    fn lyrics_pane(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback) {
        let id = playback.track.id;
        let is_episode = playback.track.kind == Kind::Episode;
        let message = match self.now_playing.lyrics.get(&id) {
            Some(LyricsState::Ready(Lyrics::Synced(_))) => {
                self.synced_lyrics(ui, rect, playback);
                return;
            }
            Some(LyricsState::Ready(Lyrics::Plain(lines))) => {
                // Notes are longer than lyrics, and nobody sings along.
                let font = if is_episode {
                    theme::regular(16.0)
                } else {
                    theme::bold(19.0)
                };
                let measured = &mut self.now_playing.lines;
                measured.begin(id, rect.width());
                let ui = &mut child(ui, rect, Layout::top_down(Align::Min));
                theme::scroll_area()
                    .id_salt(("lyrics", id))
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        ui.add_space(12.0);
                        for (i, (_, line)) in lines.iter().enumerate() {
                            let line = (line, font, theme::TEXT);
                            measured.show(ui, i, line, 0.0, Sense::hover());
                        }
                        ui.add_space(24.0);
                    });
                return;
            }
            None | Some(LyricsState::Loading) => {
                let spinner = Rect::from_center_size(rect.center(), Vec2::splat(28.0));
                egui::Spinner::new()
                    .color(theme::TEXT)
                    .paint_at(ui, spinner);
                return;
            }
            Some(LyricsState::Ready(Lyrics::Instrumental) | LyricsState::Missing) if is_episode => {
                say().nothing_about
            }
            Some(LyricsState::Failed) if is_episode => say().about_failed,
            Some(LyricsState::Ready(Lyrics::Instrumental)) => say().instrumental,
            Some(LyricsState::Missing) => say().no_lyrics,
            Some(LyricsState::Failed) => say().lyrics_failed,
        };
        let failed = matches!(self.now_playing.lyrics.get(&id), Some(LyricsState::Failed));
        let middle = Rect::from_center_size(rect.center(), vec2(rect.width(), 80.0));
        let ui = &mut child(ui, middle, Layout::top_down(Align::Center));
        Words::new(message, theme::bold(18.0), theme::TEXT).show(ui);
        if failed && Self::retry_button(ui) {
            self.now_playing.lyrics.remove(&id);
        }
    }

    /// The current line stays in the middle. Tap any other to go there.
    fn synced_lyrics(&mut self, ui: &mut egui::Ui, rect: Rect, playback: &Playback) {
        let id = playback.track.id;
        let player = &mut self.now_playing;
        let Some(LyricsState::Ready(Lyrics::Synced(lines))) = player.lyrics.get(&id) else {
            return;
        };
        let current = lines.at(playback.position);
        if let Some((start, _)) = lines.get(current.map_or(0, |line| line + 1)) {
            playback.draw_at(ui.ctx(), start.as_secs_f32());
        }

        let scrolls = ui.rect_contains_pointer(rect)
            && ui.input(|i| {
                i.smooth_scroll_delta().y != 0.0
                    || (i.pointer.any_down() && i.pointer.is_decidedly_dragging())
            });
        let now = ui.input(|i| i.time);
        if scrolls {
            player.browsed = Some(now);
        }
        // A paused song leaves time to read on.
        if let Some(at) = player.browsed
            && !playback.paused
        {
            if now - at > BROWSE {
                player.browsed = None;
                player.followed = Some((id, usize::MAX));
            } else {
                let rest = at + BROWSE - now;
                ui.ctx().request_repaint_after_secs(rest as f32 + 0.01);
            }
        }
        let target = (id, current.unwrap_or(0));
        let scroll = if player.browsed.is_some() || player.followed == Some(target) {
            None
        } else if player.followed.is_some_and(|(song, _)| song == id) {
            Some(egui::style::ScrollAnimation::duration(0.35))
        } else {
            Some(egui::style::ScrollAnimation::none())
        };
        if scroll.is_some() {
            player.followed = Some(target);
        }

        player.lines.begin(id, rect.width());
        let mut chosen = None;
        let ui = &mut child(ui, rect, Layout::top_down(Align::Min));
        theme::scroll_area()
            .id_salt(("lyrics", id))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.add_space(12.0);
                let mut middle = 0.0;
                for (i, (start, text)) in lines.iter().enumerate() {
                    let text = if text.is_empty() {
                        icons::MUSIC_NOTES
                    } else {
                        text
                    };
                    let color = match current {
                        Some(line) if line == i => theme::TEXT,
                        Some(line) if line > i => Color32::from_white_alpha(120),
                        _ => Color32::from_white_alpha(155),
                    };
                    let text = (text, theme::bold(23.0), color);
                    let line = player.lines.show(ui, i, text, 8.0, Sense::click());
                    gap(ui, 0.0);
                    if i == target.1 {
                        middle = line.rect.center().y;
                    }
                    if line.clicked() {
                        chosen = Some(start);
                    }
                }
                ui.add_space(24.0);
                if let Some(animation) = scroll {
                    // Nothing is above the first lines and below the last ones.
                    // egui would draw one frame after the other on its way there.
                    let half = ui.clip_rect().height() / 2.0;
                    let all = ui.min_rect().shrink2(vec2(0.0, half));
                    let middle = middle.min(all.bottom()).max(all.top());
                    let place = Rect::from_pos(pos2(all.left(), middle));
                    ui.scroll_to_rect_animation(place, Some(Align::Center), animation);
                }
            });
        if let Some(start) = chosen
            && playback.ready
        {
            self.now_playing.browsed = None;
            self.seek(start);
        }
    }

    // --- queue --------------------------------------------------------

    fn queue_pane(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let (tracks, pos) = (Arc::clone(&self.queue.tracks), self.queue.pos);
        let upcoming = tracks.get(pos + 1..).unwrap_or_default();
        let ui = &mut child(ui, rect, Layout::top_down(Align::Min));
        if upcoming.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space((rect.height() / 2.0 - 30.0).max(0.0));
                if self.queue.fetching {
                    ui.spinner();
                }
                let text = if self.queue.fetching {
                    say().finding_more
                } else {
                    say().queue_ends
                };
                Words::new(text, theme::bold(18.0), theme::TEXT).show(ui);
            });
            return;
        }
        let mut tapped = None;
        theme::scroll_area()
            // Start from the top again when another song plays.
            .id_salt(("queue", pos))
            .auto_shrink(false)
            .show(ui, |ui| {
                let place = Place {
                    page: &NAMELESS,
                    row: Row::Queued,
                    compact: true,
                };
                let height = Self::row_height(true, false);
                shelves::rows(ui, height, upcoming.len(), |ui, i| {
                    let tap = self.track_row(ui, &upcoming[i], false, place);
                    tapped = tap.map(|tap| (i, tap)).or(tapped.take());
                });
            });
        match tapped {
            Some((i, RowTap::Play)) => self.jump_to(pos + 1 + i),
            Some((i, RowTap::Menu)) => self.menu = Some(Arc::clone(&upcoming[i])),
            Some((i, RowTap::Remove)) => {
                drop(tracks);
                self.change_queue(|engine| engine.remove_from_queue(pos + 1 + i));
                ui.ctx().request_repaint();
            }
            None => {}
        }
    }
}
