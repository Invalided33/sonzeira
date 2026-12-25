//! Shelves of songs, albums, artists and episodes, with their rows and cards.
//!
//! Only what is in sight gets laid out, so the work is bounded by the screen
//! and not by the length of a chart, library or playlist.

use super::*;
use egui::style::ScrollAnimation;
use egui::{Align, Rangef, UiBuilder, vec2};
use std::ops::Range;

/// Between two cards.
const GAP: f32 = 14.0;
/// The name of a shelf, and what can be done with it.
const HEADER: f32 = 40.0;
/// The lines below the picture of a card.
const CAPTION: f32 = 50.0;
/// Where a finger that moved this far wants to go is clear. This is also when
/// a tap turns into a drag.
const DECIDED: f32 = 6.0;

/// Where a list is.
#[derive(Clone, Copy)]
pub(super) struct Place<'a> {
    /// The name of the page. What plays is said to come from there, and the
    /// rows do not repeat it.
    pub page: &'a str,
    pub row: Row,
    /// On a phone.
    pub compact: bool,
}

/// Entries that go on to the side.
#[derive(Clone, Copy)]
struct Line<'a> {
    title: &'a str,
    /// The service has others, on a page of their own.
    more: bool,
    /// How far the page is from the edges of the screen.
    margin: f32,
    /// Of each entry.
    size: Vec2,
    count: usize,
}

/// What is still to come of a list or a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Awaited {
    Loading,
    Failed,
}

/// The entries of a list that are in sight.
fn in_sight(sight: Rangef, start: f32, stride: f32, count: usize) -> Range<usize> {
    let entries_before = |position: f32| ((position - start) / stride).max(0.0);
    let last = (entries_before(sight.max).ceil() as usize).min(count);
    (entries_before(sight.min) as usize).min(last)..last
}

/// Rows of the same height, one below the other.
pub(super) fn rows(
    ui: &mut egui::Ui,
    height: f32,
    count: usize,
    mut row: impl FnMut(&mut egui::Ui, usize),
) {
    let stride = height + ui.spacing().item_spacing.y;
    let shown = in_sight(ui.clip_rect().y_range(), ui.cursor().top(), stride, count);
    // Claim the full extent, or the scroll range would change with the rows in
    // view.
    ui.add_space(shown.start as f32 * stride);
    for i in shown.clone() {
        row(ui, i);
    }
    ui.add_space((count - shown.end) as f32 * stride);
}

/// Leave a glimpse of the next card beside it, and keep what is below in reach
/// on short screens.
fn card_width(ui: &egui::Ui, compact: bool) -> f32 {
    if compact {
        (ui.available_width() * 0.41).clamp(114.0, 180.0)
    } else {
        168.0
    }
}

fn right_to_left(ui: &mut egui::Ui, rect: Rect) -> egui::Ui {
    let layout = egui::Layout::right_to_left(Align::Center);
    let mut ui = ui.new_child(UiBuilder::new().max_rect(rect).layout(layout));
    ui.spacing_mut().item_spacing.x = 0.0;
    ui
}

/// What plays after a tap on one of the tracks of a shelf.
fn play(shelf: &Shelf, track: &SavedTrack, page: &str) -> Action {
    // These are a choice. The one that was tapped starts a radio of its own.
    if shelf.follow == Follow::Radio {
        return Action::Play {
            tracks: vec![track.clone()],
            index: 0,
            follow: Follow::Radio,
            source: match track.kind {
                Kind::Episode if track.artist.is_empty() => shelf.title.clone(),
                Kind::Episode => track.artist.clone(),
                Kind::Music | Kind::Video => format!("Rádio de {}", track.title),
            },
        };
    }
    Action::Play {
        index: shelf.tracks().position(|t| t == track).unwrap_or(0),
        tracks: shelf.tracks().cloned().collect(),
        follow: shelf.follow.clone(),
        source: if page.is_empty() { &*shelf.title } else { page }.to_owned(),
    }
}

impl EsoundApp {
    /// A page that scrolls. Each one has its own place by `salt`, so opening
    /// another never inherits the position of the previous one.
    pub(super) fn page<R>(
        &mut self,
        ui: &mut egui::Ui,
        salt: impl egui::AsIdSalt,
        contents: impl FnOnce(&mut Self, &mut egui::Ui) -> R,
    ) -> R {
        // The bar goes to the edge of the window. Otherwise it would cross the
        // rows that reach into the margin of the page.
        let edge = ui.ctx().viewport_rect().right() - f32::from(insets(ui.ctx()).right);
        let room = ui.available_rect_before_wrap();
        let margin = (edge - room.right()).max(0.0);
        let room = room.with_max_x(room.right() + margin);
        let ui = &mut ui.new_child(UiBuilder::new().max_rect(room));
        let output = theme::scroll_area()
            .id_salt(salt)
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.set_max_width(ui.available_width() - margin);
                let result = contents(self, ui);
                ui.add_space(8.0);
                result
            });
        self.page_drag = Some(output.id.with("area"));
        output.inner
    }

    /// All shelves of a page, one below the other.
    pub(super) fn shelves(
        &mut self,
        ui: &mut egui::Ui,
        shelves: &[Shelf],
        common: &SavedTrack,
        place: Place<'_>,
    ) -> Option<Action> {
        let mut action = None;
        for (i, shelf) in shelves.iter().enumerate() {
            let tapped = ui.push_id(i, |ui| self.shelf(ui, shelf, common, place));
            action = tapped.inner.or(action);
        }
        action
    }

    pub(super) fn shelf(
        &mut self,
        ui: &mut egui::Ui,
        shelf: &Shelf,
        common: &SavedTrack,
        place: Place<'_>,
    ) -> Option<Action> {
        // A page that is only a list says its name already.
        let title = if shelf.title == place.page {
            ""
        } else {
            &shelf.title
        };
        let count = shelf.items.len();
        let is_wide = |item: &Item| item.shape() == Shape::Wide;
        let is_wide = shelf.items.iter().all(is_wide);
        let of_width = |width: f32| vec2(width, if is_wide { width * 9.0 / 16.0 } else { width });
        let tall = shelf.tracks().any(|track| track.kind == Kind::Episode);
        let height = Self::row_height(place.compact, tall);
        let line = Line {
            title,
            more: shelf.more.is_some(),
            margin: page_margin(place.compact).into(),
            size: Vec2::ZERO,
            count: 0,
        };
        let mut tap = None;
        let mut all = false;
        match shelf.layout {
            Layout::Rows | Layout::Grid if !title.is_empty() || shelf.more.is_some() => {
                let size = vec2(ui.available_width(), HEADER);
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                all = Self::shelf_header(ui, rect, title, shelf.more.is_some(), None).all;
            }
            _ => {}
        }
        match shelf.layout {
            Layout::Rows => rows(ui, height, count, |ui, i| {
                let tapped = self.row(ui, &shelf.items[i], tall, place);
                tap = tapped.map(|tap| (i, tap)).or(tap);
            }),
            Layout::Grid => {
                let least = if is_wide { 230.0 } else { 150.0 };
                let room = ui.available_width() + GAP;
                let columns = (room / (least + GAP)).floor() as usize;
                let columns = columns.max(if is_wide { 1 } else { 2 });
                let size = of_width((room / columns as f32 - GAP).floor());
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::splat(GAP);
                    let lines = count.div_ceil(columns);
                    rows(ui, size.y + CAPTION, lines, |ui, line| {
                        ui.horizontal(|ui| {
                            let items = shelf.items.iter().enumerate();
                            for (i, item) in items.skip(line * columns).take(columns) {
                                let tapped = self.card(ui, item, size, place);
                                tap = tapped.map(|tap| (i, tap)).or(tap);
                            }
                        });
                    });
                });
            }
            Layout::Sideways => {
                let width = card_width(ui, place.compact);
                let size = of_width((width * if is_wide { 1.5 } else { 1.0 }).floor());
                let whole = size + vec2(0.0, CAPTION);
                let line = Line {
                    size: whole,
                    count,
                    ..line
                };
                all = self.sideways(ui, line, |me, ui, i| {
                    let tapped = me.card(ui, &shelf.items[i], size, place);
                    tap = tapped.map(|tap| (i, tap)).or(tap);
                });
            }
            Layout::Columns(in_column) => {
                let in_column = in_column.clamp(1, count.max(1));
                let gap = ui.spacing().item_spacing.y;
                let width = (ui.available_width() * 0.88).min(400.0).floor();
                let size = vec2(width, in_column as f32 * (height + gap) - gap);
                let columns = count.div_ceil(in_column);
                let place = Place {
                    compact: true,
                    ..place
                };
                let line = Line {
                    size,
                    count: columns,
                    ..line
                };
                all = self.sideways(ui, line, |me, ui, n| {
                    let down = egui::Layout::top_down(Align::Min);
                    ui.allocate_ui_with_layout(size, down, |ui| {
                        let items = shelf.items.iter().enumerate();
                        for (i, item) in items.skip(n * in_column).take(in_column) {
                            let tapped = me.row(ui, item, tall, place);
                            tap = tapped.map(|tap| (i, tap)).or(tap);
                        }
                    });
                });
            }
        }
        if let (Layout::Rows | Layout::Grid, Some(rest)) = (shelf.layout, &shelf.rest) {
            self.list_end(ui, rest, common);
        }
        ui.add_space(12.0);
        if let Some(more) = shelf.more.as_ref().filter(|_| all) {
            return Some(Action::Open(Link::Page(more.clone()), shelf.title.clone()));
        }
        let (i, tap) = tap?;
        match (&shelf.items[i], tap) {
            (Item::Track(track, _), RowTap::Play) => Some(play(shelf, track, place.page)),
            (Item::Track(track, _), RowTap::Menu) => Some(Action::Menu(track.clone())),
            (Item::Card(card), RowTap::Play) => {
                Some(Action::Open(card.link.clone(), card.title.clone()))
            }
            _ => None,
        }
    }

    /// The rest of a list arrives before the listener does.
    fn list_end(&mut self, ui: &mut egui::Ui, rest: &Rest, common: &SavedTrack) {
        let size = vec2(ui.available_width(), 56.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let sight = ui.clip_rect();
        if !rect.intersects(sight.expand2(sight.size())) {
            return;
        }
        match self.awaited.get(&rest.token) {
            Some(Awaited::Loading) => {
                if ui.is_rect_visible(rect) {
                    let middle = Rect::from_center_size(rect.center(), Vec2::splat(24.0));
                    egui::Spinner::new().paint_at(ui, middle);
                }
            }
            Some(Awaited::Failed) => {
                if Self::retry_in(ui, rect) {
                    self.awaited.remove(&rest.token);
                }
            }
            None => {
                let token = rest.token.clone();
                self.awaited.insert(token, Awaited::Loading);
                self.engine.load_more(rest.clone(), common.clone());
            }
        }
    }

    fn retry_in(ui: &mut egui::Ui, rect: Rect) -> bool {
        let middle = Rect::from_center_size(rect.center(), vec2(160.0, 38.0));
        Self::retry_button(&mut ui.new_child(UiBuilder::new().max_rect(middle)))
    }

    /// Keeps the place of a row of cards that is not here yet, so that nothing
    /// moves when it comes. Returns whether to try again after it failed.
    pub(super) fn vacancy(
        &mut self,
        ui: &mut egui::Ui,
        title: &str,
        awaited: Awaited,
        compact: bool,
    ) -> bool {
        let picture = Vec2::splat(card_width(ui, compact).floor());
        let size = picture + vec2(0.0, CAPTION);
        let row = ui.available_rect_before_wrap();
        let row = Rect::from_min_size(row.min + vec2(0.0, HEADER), vec2(row.width(), picture.y));
        let count = match awaited {
            Awaited::Loading => (row.width() / (size.x + GAP)).ceil() as usize,
            Awaited::Failed => 0,
        };
        let line = Line {
            title,
            more: false,
            margin: page_margin(compact).into(),
            size,
            count,
        };
        self.sideways(ui, line, |_, ui, i| {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let picture = Rect::from_min_size(rect.min, picture);
            ui.painter().rect_filled(picture, 12, theme::BG_ELEV);
            if i == 0 {
                let middle = Rect::from_center_size(picture.center(), Vec2::splat(24.0));
                egui::Spinner::new().paint_at(ui, middle);
            }
        });
        ui.add_space(12.0);
        awaited == Awaited::Failed && Self::retry_in(ui, row)
    }

    // --- entries that go on to the side -------------------------------

    /// Entries of the same size beside each other, below their title. Returns
    /// whether the listener wants to see all of them.
    ///
    /// A finger or a mouse drags them, through the margin of the page as well.
    /// On a computer they also have buttons, which say that there is more in
    /// the first place.
    fn sideways(
        &mut self,
        ui: &mut egui::Ui,
        line: Line<'_>,
        mut entry: impl FnMut(&mut Self, &mut egui::Ui, usize),
    ) -> bool {
        let Line {
            title,
            more,
            margin,
            size,
            count,
        } = line;
        let space = vec2(ui.available_width(), HEADER + size.y);
        let (space, _) = ui.allocate_exact_size(space, Sense::hover());
        if !ui.is_rect_visible(space) {
            return false;
        }
        let (header, row) = space.split_top_bottom_at_y(space.top() + HEADER);
        let row = row.expand2(vec2(margin, 0.0));
        let stride = size.x + GAP;
        let step = ui.scope_id().with("step");
        let output = {
            let sight = ui.clip_rect().expand2(vec2(margin, 0.0));
            let ui = &mut ui.new_child(UiBuilder::new().max_rect(row));
            ui.set_clip_rect(sight.intersect(row));
            theme::sideways().show(ui, |ui| {
                if let Some(distance) = ui.data_mut(|data| data.remove_temp::<f32>(step)) {
                    let glide = ScrollAnimation::duration(0.35);
                    ui.scroll_with_delta_animation(vec2(-distance, 0.0), glide);
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(margin);
                    let sight = ui.clip_rect().x_range();
                    let shown = in_sight(sight, ui.cursor().left(), stride, count);
                    ui.add_space(shown.start as f32 * stride);
                    for i in shown.clone() {
                        entry(self, ui, i);
                        if i + 1 < count {
                            ui.add_space(GAP);
                        }
                    }
                    if shown.end < count {
                        ui.add_space((count - shown.end) as f32 * stride - GAP);
                    }
                    ui.add_space(margin);
                });
            })
        };
        self.share_drag(ui, output.id.with("area"));
        // The area takes taps where it was in the last frame. Right after it
        // moved, these are taps on what is there now.
        let last = ui.data_mut(|data| {
            let last = data.get_temp_mut_or(step.with("row"), Rect::NOTHING);
            std::mem::replace(last, row)
        });
        if last != row {
            ui.ctx().request_repaint();
        }

        // One step brings in as many as fit, from the first one that is cut off.
        let offset = output.state.clamped_offset().x;
        let view = space.width();
        let end = count as f32 * stride - GAP - view;
        let steps = (end > 1.0 && !cfg!(target_os = "android")).then(|| {
            let whole_until = ((offset + view + GAP + 0.5) / stride).floor();
            let whole_from = ((offset - 0.5) / stride).ceil();
            let next = (whole_until * stride).max(offset + stride).min(end);
            let first = ((whole_from * stride - GAP - view - 0.5) / stride).ceil();
            let previous = (first * stride).min(offset - stride).max(0.0);
            [previous - offset, next - offset]
        });
        let tapped = Self::shelf_header(ui, header, title, more, steps);
        if let Some(distance) = tapped.step {
            ui.data_mut(|data| data.insert_temp(step, distance));
            ui.ctx().request_repaint();
        }
        tapped.all
    }

    /// A finger that lands on a row that goes to the side may still want to
    /// move the page. The first movement tells, and the page then goes on with
    /// the same finger. A mouse has a wheel for that.
    fn share_drag(&mut self, ui: &egui::Ui, row: egui::Id) {
        if !ui.ctx().is_being_dragged(row) {
            if self.row_drag == Some(row) {
                self.row_drag = None;
            }
            return;
        }
        let (moved, touch) = ui.input(|i| (i.pointer.total_drag_delta(), i.has_touch_screen()));
        let Some(moved) = moved.filter(|moved| moved.length() > DECIDED) else {
            return;
        };
        if self.row_drag == Some(row) {
            return;
        }
        match self.page_drag {
            Some(page) if touch && moved.y.abs() > moved.x.abs() => ui.ctx().set_dragged_id(page),
            _ => self.row_drag = Some(row),
        }
    }

    /// `steps` is how far a step goes in either direction.
    fn shelf_header(
        ui: &mut egui::Ui,
        rect: Rect,
        title: &str,
        more: bool,
        steps: Option<[f32; 2]>,
    ) -> HeaderTap {
        let mut tap = HeaderTap::default();
        let mut end = right_to_left(ui, rect.expand2(vec2(6.0, 0.0)));
        if let Some([back, forward]) = steps {
            for (icon, name, distance) in [
                (icons::CARET_RIGHT, "Avançar", forward),
                (icons::CARET_LEFT, "Voltar", back),
            ] {
                let name = format!("{name} em {title}");
                let button = end.add_enabled_ui(distance.abs() > 1.0, |ui| {
                    Self::icon_button(ui, icon, 38.0, theme::TEXT, &name)
                });
                if button.inner.clicked() {
                    tap.step = Some(distance);
                }
            }
        }
        if more {
            let label = RichText::new("Ver tudo").font(theme::bold(13.5));
            let button = egui::Button::new(label.color(theme::TEXT_DIM))
                .fill(Color32::TRANSPARENT)
                .min_size(vec2(0.0, 38.0));
            let button = end.add(button);
            button.widget_info(|| {
                let name = format!("Ver tudo em {title}");
                egui::WidgetInfo::labeled(egui::Role::Button, true, name)
            });
            tap.all = button.clicked();
        }
        let name = RichText::new(title).font(theme::bold(21.0));
        let rect = rect.with_max_x(end.min_rect().left() - 4.0);
        let layout = egui::Layout::left_to_right(Align::Center);
        let mut start = ui.new_child(UiBuilder::new().max_rect(rect).layout(layout));
        start.add(egui::Label::new(name).truncate().selectable(false));
        tap
    }

    /// A few choices beside each other. They get narrower to fit on a phone,
    /// and what still does not is a swipe away.
    pub(super) fn chips<T: Copy + PartialEq>(
        ui: &mut egui::Ui,
        salt: &str,
        choices: &[(T, &str)],
        chosen: &mut T,
    ) -> bool {
        let before = *chosen;
        let gap = ui.spacing().item_spacing.x;
        let mut room = ui.available_width() + gap;
        for (_, name) in choices {
            let font = egui::FontId::proportional(14.0);
            let name = name.to_string();
            let text = ui.painter().layout_no_wrap(name, font, theme::TEXT);
            room -= text.size().x + gap;
        }
        let padding = room / (2 * choices.len()) as f32;
        let padding = padding.floor().clamp(7.0, 12.0);
        theme::sideways()
            .id_salt(salt)
            .auto_shrink(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (choice, name) in choices {
                        if Self::chip(ui, name, padding, *chosen == *choice) {
                            *chosen = *choice;
                        }
                    }
                });
            });
        *chosen != before
    }

    // --- rows ---------------------------------------------------------

    /// Episodes have long names, which take two lines.
    pub(super) fn row_height(compact: bool, tall: bool) -> f32 {
        match (tall, compact) {
            (true, _) => 76.0,
            (_, true) => 56.0,
            _ => 60.0,
        }
    }

    fn row(
        &mut self,
        ui: &mut egui::Ui,
        item: &Item,
        tall: bool,
        place: Place<'_>,
    ) -> Option<RowTap> {
        match item {
            Item::Track(track, _) => self.track_row(ui, track, tall, place),
            Item::Card(card) => self
                .card_row(ui, card, Self::row_height(place.compact, tall))
                .then_some(RowTap::Play),
        }
    }

    /// Tap a song to play it. The dots, or holding it, open its menu.
    pub(super) fn track_row(
        &mut self,
        ui: &mut egui::Ui,
        track: &SavedTrack,
        tall: bool,
        place: Place<'_>,
    ) -> Option<RowTap> {
        let is_current = self.is_displayed_track(track);

        // Register the row first. In egui later widgets take precedence
        // over overlapping ones, so trailing buttons receive their own taps.
        let height = Self::row_height(place.compact, tall);
        let (rect, row) =
            ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
        row.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &track.title)
        });
        if is_current || row.is_pointer_button_down_on() {
            ui.painter().rect_filled(
                rect.expand2(vec2(5.0, 0.0)),
                10,
                Color32::from_white_alpha(18),
            );
        }

        let side = if tall { 58.0 } else { 46.0 };
        let center = rect.left_center() + vec2(side / 2.0, 0.0);
        let cover = Rect::from_center_size(center, Vec2::splat(side));
        self.paint_cover(ui, track.cover.as_deref(), cover, 8);
        self.paint_heard(ui, track, cover);
        let mut actions = right_to_left(ui, rect);
        let menu = Self::icon_button(
            &mut actions,
            icons::DOTS_THREE,
            42.0,
            theme::TEXT_DIM,
            "Mais opções",
        );
        let remove = place.row == Row::Queued
            && Self::icon_button(
                &mut actions,
                icons::X,
                38.0,
                theme::TEXT_DIM,
                "Remover da fila",
            )
            .clicked();
        if !place.compact && track.duration > 0 {
            actions.label(
                RichText::new(track.duration_label())
                    .size(12.0)
                    .color(theme::TEXT_FAINT),
            );
        }

        let text = rect
            .with_min_x(cover.right() + 11.0)
            .with_max_x(actions.min_rect().left() - 4.0);
        let title = RichText::new(&track.title).size(15.0).color(if is_current {
            theme::ACCENT
        } else {
            theme::TEXT
        });
        let lines = if tall { 2 } else { 1 };
        let subtitle = self.track_subtitle(track, place);
        Self::metadata(ui, text, Align::Min, title, lines, subtitle);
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

    /// An artist, an album or a podcast as a line of a list.
    pub(super) fn card_row(&mut self, ui: &mut egui::Ui, card: &Card, height: f32) -> bool {
        let (rect, row) =
            ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
        row.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &card.title)
        });
        if row.is_pointer_button_down_on() {
            let fill = Color32::from_white_alpha(18);
            let rect = rect.expand2(vec2(5.0, 0.0));
            ui.painter().rect_filled(rect, 10, fill);
        }
        let center = rect.left_center() + vec2(24.0, 0.0);
        let picture = Rect::from_center_size(center, Vec2::splat(48.0));
        let radius = if card.shape == Shape::Round { 24 } else { 8 };
        self.paint_cover(ui, card.cover.as_deref(), picture, radius);
        let title = RichText::new(&card.title).size(15.0);
        let subtitle = RichText::new(&card.subtitle).size(12.5);
        let text = rect.with_min_x(picture.right() + 12.0);
        Self::metadata(
            ui,
            text,
            Align::Min,
            title,
            1,
            subtitle.color(theme::TEXT_DIM),
        );
        row.clicked()
    }

    /// Who made it and what else there is to say, after a mark for a track that
    /// is on this device or on its way there.
    fn track_subtitle(&self, track: &SavedTrack, place: Place<'_>) -> egui::text::LayoutJob {
        let mut job = egui::text::LayoutJob::default();
        let format = |color| egui::TextFormat::simple(egui::FontId::proportional(12.5), color);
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
        let left = self.begun(track.id).and_then(|begun| {
            let left = begun.track.duration.checked_sub(begun.position)?;
            Some(time_left(left))
        });
        let is_page = |name: &str| name == place.page;
        // A single has the name of its song.
        let origin = match &*track.album {
            _ if place.row != Row::Found => "",
            "" => "Vídeo",
            album if album == track.title => "",
            album => album,
        };
        let artist = Some(&*track.artist).filter(|artist| !is_page(artist));
        let parts = [
            (left.as_deref(), theme::ACCENT),
            (track.explicit.then_some("E"), theme::TEXT_DIM),
            (artist, theme::TEXT_DIM),
            (Some(&*track.note), theme::TEXT_DIM),
            (Some(origin), theme::TEXT_FAINT),
        ];
        let said = |(part, color): (Option<_>, _)| Some((part?, color));
        let parts = parts.into_iter().filter_map(said);
        for (i, (part, color)) in parts.filter(|(part, _)| !part.is_empty()).enumerate() {
            if i > 0 {
                job.append(DOT, 0.0, format(theme::TEXT_FAINT));
            }
            job.append(part, 0.0, format(color));
        }
        job
    }

    /// Where the listener is in an episode that is not over.
    fn begun(&self, id: u64) -> Option<&crate::storage::Begun> {
        self.begun.iter().find(|begun| begun.track.id == id)
    }

    /// The share of an episode that has been heard, at the bottom of its
    /// picture.
    fn paint_heard(&self, ui: &egui::Ui, track: &SavedTrack, picture: Rect) {
        let Some(begun) = self.begun(track.id).filter(|b| b.track.duration > 0) else {
            return;
        };
        let share = begun.position as f32 / begun.track.duration as f32;
        let line = picture.shrink2(vec2(5.0, 0.0));
        let line = line
            .with_min_y(line.bottom() - 6.0)
            .translate(vec2(0.0, -3.0));
        let line = line.with_max_y(line.top() + 3.0);
        let end = egui::lerp(line.x_range(), share.clamp(0.0, 1.0));
        ui.painter()
            .rect_filled(line, 1, Color32::from_black_alpha(150));
        ui.painter()
            .rect_filled(line.with_max_x(end), 1, theme::ACCENT);
    }

    // --- cards --------------------------------------------------------

    /// A picture of this size with a title below it.
    fn card(
        &mut self,
        ui: &mut egui::Ui,
        item: &Item,
        size: Vec2,
        place: Place<'_>,
    ) -> Option<RowTap> {
        let (title, cover) = match item {
            Item::Track(track, _) => (&track.title, &track.cover),
            Item::Card(card) => (&card.title, &card.cover),
        };
        let (rect, response) = ui.allocate_exact_size(size + vec2(0.0, CAPTION), Sense::click());
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), title));
        if ui.is_rect_visible(rect) {
            let picture = Rect::from_min_size(rect.min, size);
            let align = if item.shape() == Shape::Round {
                let circle = Rect::from_center_size(picture.center(), Vec2::splat(size.min_elem()));
                self.paint_cover(ui, cover.as_deref(), circle, (circle.width() / 2.0) as u8);
                Align::Center
            } else {
                self.paint_cover(ui, cover.as_deref(), picture, 12);
                Align::Min
            };
            let subtitle = match item {
                Item::Track(track, _) => {
                    self.paint_heard(ui, track, picture);
                    self.track_subtitle(track, place).into()
                }
                Item::Card(card) => {
                    let subtitle = RichText::new(&card.subtitle).size(12.5);
                    egui::WidgetText::from(subtitle.color(theme::TEXT_DIM))
                }
            };
            let caption = rect.with_min_y(picture.bottom() + 5.0);
            let title = RichText::new(title).size(15.0);
            Self::metadata(ui, caption, align, title, 1, subtitle);
        }
        if response.secondary_clicked() {
            Some(RowTap::Menu)
        } else {
            response.clicked().then_some(RowTap::Play)
        }
    }

    // --- songs of the library -----------------------------------------

    /// One scrolling page: a header, and the songs below it.
    pub(super) fn track_list(
        &mut self,
        ui: &mut egui::Ui,
        tracks: &[SavedTrack],
        name: &str,
        compact: bool,
        header: impl FnOnce(&mut Self, &mut egui::Ui) -> Option<Action>,
    ) -> Option<Action> {
        self.track_rows(ui, tracks, None, name, compact, header)
    }

    /// The same with only `some` of the songs, given by their places. The one
    /// that is tapped still continues with those that follow it in `tracks`.
    pub(super) fn track_rows(
        &mut self,
        ui: &mut egui::Ui,
        tracks: &[SavedTrack],
        some: Option<&[usize]>,
        name: &str,
        compact: bool,
        header: impl FnOnce(&mut Self, &mut egui::Ui) -> Option<Action>,
    ) -> Option<Action> {
        let place = Place {
            page: name,
            row: Row::Plain,
            compact,
        };
        let salt = (
            self.screen.clone(),
            self.library_tab,
            self.filter.text.clone(),
        );
        self.page(ui, egui::IdSalt::new(salt), |me, ui| {
            let mut action = header(me, ui);
            let count = some.map_or(tracks.len(), <[usize]>::len);
            rows(ui, Self::row_height(compact, false), count, |ui, row| {
                let i = some.map_or(row, |some| some[row]);
                match me.track_row(ui, &tracks[i], false, place) {
                    Some(RowTap::Menu) => action = Some(Action::Menu(tracks[i].clone())),
                    Some(RowTap::Play) => {
                        action = Some(Action::Play {
                            tracks: tracks.to_vec(),
                            index: i,
                            follow: Follow::Nothing,
                            source: name.to_owned(),
                        });
                    }
                    Some(RowTap::Remove) | None => {}
                }
            });
            action
        })
    }
}

#[derive(Default)]
struct HeaderTap {
    /// See all entries.
    all: bool,
    /// Move them this far.
    step: Option<f32>,
}
