//! The pages of artists, channels, albums, podcasts and longer lists.
//!
//! Each one is a [`Page`] made of shelves. They only differ in what is above
//! the first shelf, which depends on the pictures that they have.

use super::now_playing::Gradient;
use super::shelves::Place;
use super::*;
use egui::{Align, UiBuilder, vec2};

/// The lines of a description that show before somebody taps it.
const SUMMARY: usize = 3;

pub(super) struct Opened {
    /// What led here calls it like this.
    name: Text,
    /// `None` until it is here.
    page: Option<Page>,
    /// The whole description is on the screen.
    unfolded: bool,
    /// The size of what is above the first shelf.
    head: Vec2,
    /// Below the name of an artist, on the picture.
    shade: Gradient,
}

#[cfg(test)]
impl Opened {
    pub(super) fn is_here(&self) -> bool {
        self.page.is_some()
    }
}

pub(super) fn kind_name(kind: PageKind) -> &'static str {
    match kind {
        PageKind::Artist => say().artist,
        PageKind::Channel => say().channel,
        _ => say().podcast,
    }
}

impl EsoundApp {
    pub(super) fn open(&mut self, link: Link, name: Text) {
        // What led here may be a sheet over the page.
        self.now_playing.close();
        let current = match self.screen {
            Screen::Page(number) => self.pages.get(&number),
            _ => None,
        };
        let current = current.and_then(|opened| opened.page.as_ref()?.link.as_ref());
        if let (Link::Page(link), Some(current)) = (&link, current)
            && (&link.id, &link.params) == (&current.id, &current.params)
        {
            return;
        }
        self.last_page += 1;
        let opened = Opened {
            name,
            page: None,
            unfolded: false,
            head: Vec2::ZERO,
            shade: Gradient::default(),
        };
        self.pages.insert(self.last_page, opened);
        self.engine.open(self.last_page, link);
        self.navigate(Screen::Page(self.last_page));
    }

    pub(super) fn install_page(&mut self, number: u64, page: anyhow::Result<Page>) {
        let screen = Screen::Page(number);
        // The listener may have left before it was here.
        if self.screen != screen && !self.back.contains(&screen) {
            return;
        }
        match page {
            Ok(page) => {
                if let Some(opened) = self.pages.get_mut(&number) {
                    opened.page = Some(page);
                }
            }
            // It only did not come in another language.
            Err(_) if self.pages.get(&number).is_some_and(|it| it.page.is_some()) => {}
            Err(error) => {
                self.back.retain(|other| *other != screen);
                if self.screen == screen {
                    self.go_back();
                }
                let refusal = self.refusal(&error);
                self.notify(refusal.unwrap_or(|say| say.page_failed));
            }
        }
        self.forget_pages();
    }

    /// Get them again, in the language that the app speaks now.
    pub(super) fn reload_pages(&self) {
        for (number, opened) in &self.pages {
            let page = opened.page.as_ref();
            if let Some(link) = page.and_then(|page| page.link.clone()) {
                self.engine.open(*number, Link::Page(link));
            }
        }
    }

    /// Keep only those that the back button still leads to.
    pub(super) fn forget_pages(&mut self) {
        let Self {
            pages,
            screen,
            back,
            ..
        } = self;
        let is_open = |number| {
            back.iter()
                .chain([&*screen])
                .any(|s| *s == Screen::Page(number))
        };
        pages.retain(|number, _| is_open(*number));
    }

    /// Put more entries into every list that ended like this.
    pub(super) fn install_more(&mut self, rest: &Rest, more: Option<(Vec<Item>, Option<Rest>)>) {
        let Some((items, next)) = more else {
            self.awaited
                .insert(Arc::clone(&rest.token), Awaited::Failed);
            return;
        };
        self.awaited.remove(&rest.token);
        let pages = self.pages.values_mut().filter_map(|p| p.page.as_mut());
        let shelves = pages.flat_map(|page| &mut page.shelves);
        let found = self.results.iter_mut().flat_map(|(_, shelves)| shelves);
        let ended_like_this = |shelf: &&mut Shelf| shelf.rest.as_ref() == Some(rest);
        let mut lists = shelves.chain(found).filter(ended_like_this).peekable();
        while let Some(list) = lists.next() {
            // Nearly always, it is only one.
            if lists.peek().is_none() {
                return list.go_on(items, next);
            }
            list.go_on(items.clone(), next.clone());
        }
    }

    /// The name of a page that does not show it by itself.
    pub(super) fn page_name(&self, number: u64) -> Option<&str> {
        let opened = self.pages.get(&number)?;
        match &opened.page {
            Some(page) if page.picture.is_some() => None,
            Some(page) => Some(&page.title),
            None => Some(&opened.name),
        }
    }

    pub(super) fn ui_page(
        &mut self,
        ui: &mut egui::Ui,
        number: u64,
        compact: bool,
    ) -> Option<Action> {
        // Move it out for as long as it is drawn, instead of cloning it.
        let opened = self.pages.get_mut(&number);
        let Some(page) = opened.and_then(|opened| opened.page.take()) else {
            Self::page_spinner(ui);
            return None;
        };
        let place = Place {
            page: &page.title,
            row: Row::Plain,
            compact,
        };
        let action = self.page(ui, ("page", number), |me, ui| {
            let above = me.page_head(ui, number, &page);
            let below = me.shelves(ui, &page.shelves, Some(&page.common), place);
            above.or(below)
        });
        if let Some(opened) = self.pages.get_mut(&number) {
            opened.page = Some(page);
        }
        action
    }

    /// What is above the first shelf. It has long texts, so it only takes its
    /// place while it is out of sight.
    fn page_head(&mut self, ui: &mut egui::Ui, number: u64, page: &Page) -> Option<Action> {
        let start = ui.cursor().min;
        let width = ui.available_width();
        let known = self.pages.get(&number).map(|opened| opened.head);
        if let Some(size) = known.filter(|size| size.x == width)
            && !ui.is_rect_visible(Rect::from_min_size(start, size))
        {
            // As many as the child below.
            ui.skip_ahead_auto_ids(1);
            ui.add_space(size.y);
            return None;
        }
        let place = UiBuilder::new().max_rect(ui.available_rect_before_wrap());
        let mut head = ui.new_child(place);
        let action = self.whole_page_head(&mut head, number, page);
        let height = head.cursor().top() - start.y;
        ui.add_space(height);
        if let Some(opened) = self.pages.get_mut(&number) {
            opened.head = vec2(width, height);
        }
        action
    }

    fn whole_page_head(&mut self, ui: &mut egui::Ui, number: u64, page: &Page) -> Option<Action> {
        let is_wide = matches!(&page.picture, Some((_, Shape::Wide)));
        let mut action = None;
        if is_wide {
            self.banner(ui, number, page);
        } else if page.picture.is_some() {
            action = self.portrait(ui, page);
        }
        ui.add_space(4.0);
        let align = if page.picture.is_some() && !is_wide {
            Align::Center
        } else {
            Align::Min
        };
        action = self.page_buttons(ui, page, align).or(action);
        self.description(ui, number, page, align);
        ui.add_space(4.0);
        action
    }

    /// The wide picture of an artist, with the name on it.
    fn banner(&mut self, ui: &mut egui::Ui, number: u64, page: &Page) {
        let width = ui.available_width();
        // All of the picture, unless that would be a stripe on a phone, or half
        // of a large screen.
        let size = vec2(width, (width / 2.4).clamp(180.0, 300.0));
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let picture = page.picture.as_ref().map(|(picture, _)| picture);
        self.paint_cover(ui, picture, rect, 14, Fit::Fill);
        if let Some(opened) = self.pages.get_mut(&number) {
            let place = rect.with_min_y(rect.center().y - 10.0);
            let shade = &mut opened.shade;
            shade.paint(ui.painter(), place, Color32::TRANSPARENT, theme::BG);
        }
        let text = rect.shrink2(vec2(4.0, 6.0));
        let height = if page.subtitle.is_empty() { 44.0 } else { 62.0 };
        Self::metadata(
            ui,
            text.with_min_y(text.bottom() - height),
            Align::Min,
            Words::new(&page.title, theme::bold(32.0), theme::TEXT),
            1,
            Words::new(&page.subtitle, theme::regular(14.0), theme::TEXT_DIM),
        );
    }

    /// The cover of an album or a podcast in the middle, with who made it.
    fn portrait(&mut self, ui: &mut egui::Ui, page: &Page) -> Option<Action> {
        let mut action = None;
        ui.vertical_centered(|ui| {
            let side = (ui.available_width() * 0.50).clamp(126.0, 208.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
            if let Some((picture, shape)) = &page.picture {
                let (radius, fit) = match shape {
                    Shape::Round => ((side / 2.0) as u8, Fit::Fill),
                    Shape::Square | Shape::Wide => (14, Fit::Whole),
                };
                self.paint_cover(ui, Some(picture), rect, radius, fit);
            }
            gap(ui, 12.0);
            Words::new(&page.title, theme::bold(21.0), theme::TEXT).show(ui);
            action = Self::makers(ui, page);
            if !page.subtitle.is_empty() {
                gap(ui, 5.0);
                Words::new(&page.subtitle, theme::regular(14.0), theme::TEXT_DIM).show(ui);
            }
        });
        action
    }

    /// The names of those who made it. Each one leads to its own page.
    fn makers(ui: &mut egui::Ui, page: &Page) -> Option<Action> {
        let mut action = None;
        let layout = |ui: &egui::Ui, name, color| {
            let name = Words::new(name, theme::bold(14.5), color).low();
            name.lay_out(ui.ctx())
        };
        let mut names = &*page.by;
        while !names.is_empty() {
            // As many as fit on a line, but at least one.
            let (mut width, mut count) = (0.0, 0);
            for (name, link) in names {
                let color = if link.is_some() {
                    theme::TEXT
                } else {
                    theme::TEXT_DIM
                };
                let name = layout(ui, name, color).size().x;
                if count > 0 && width + name > ui.available_width() {
                    break;
                }
                width += name;
                count += 1;
            }
            let line;
            (line, names) = names.split_at(count);
            gap(ui, 5.0);
            let (mut rest, _) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
            for (name, link) in line {
                let mut color = theme::TEXT_DIM;
                let width = layout(ui, name, if link.is_some() { theme::TEXT } else { color });
                let rect;
                (rect, rest) = rest.split_left_right_at_x(rest.left() + width.size().x);
                if let Some(link) = link {
                    let id = ui.scope_id().with(("maker", name));
                    let button = ui.interact(rect.expand2(vec2(4.0, 6.0)), id, Sense::click());
                    button.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), name)
                    });
                    color = theme::TEXT;
                    let button = button.on_hover_cursor(egui::CursorIcon::PointingHand);
                    if button.hovered() {
                        color = theme::ACCENT;
                    }
                    if button.clicked() {
                        action = Some(Action::Open(link.clone(), name.clone()));
                    }
                }
                let name = Words::new(name, theme::bold(14.5), color);
                name.paint(ui, rect.left_center(), Align2::LEFT_CENTER);
            }
        }
        action
    }

    /// Play the first music of the page, or follow it.
    fn page_buttons(&mut self, ui: &mut egui::Ui, page: &Page, align: Align) -> Option<Action> {
        let has_tracks = |shelf: &&Shelf| shelf.tracks().next().is_some();
        let first = page.shelves.iter().find(has_tracks);
        // A list of videos that have nothing to do with each other has no order
        // to play them in.
        let first = first.filter(|shelf| shelf.follow != Follow::Radio);
        let followed = page.link.as_ref().filter(|link| link.kind.goes_on());
        if first.is_none() && followed.is_none() {
            return None;
        }
        const GAP: f32 = 10.0;
        // How wide they are depends on the language.
        let name = |icon, label, color| {
            let text = [icon, "  ", label].map(|part| (part, color));
            Words::of(&text, theme::bold(15.0)).lay_out(ui.ctx())
        };
        let play = first.map(|shelf| (shelf, name(icons::PLAY, say().play, theme::BG)));
        let follow = followed.map(|link| {
            let text = if self.lib.is_followed(link) {
                name(icons::CHECK, say().following, theme::ACCENT)
            } else {
                name(icons::PLUS, say().follow, theme::TEXT)
            };
            (link, text)
        });
        let wide = |text: &Arc<egui::Galley>| text.size().x + 44.0;
        let widths = [
            play.as_ref().map(|(_, text)| wide(text)),
            follow.as_ref().map(|(_, text)| wide(text)),
        ];
        let width: f32 = widths.iter().flatten().map(|width| width + GAP).sum();
        let line = vec2(ui.available_width(), 44.0);
        let (line, _) = ui.allocate_exact_size(line, Sense::hover());
        let mut free =
            Align2([align, Align::Center]).align_size_within_rect(vec2(width - GAP, 44.0), line);
        let mut button = |id: &str, text, fill| {
            let place = free.with_max_x(free.left() + wide(&text));
            free.min.x = place.right() + GAP;
            let button = ui.interact(place, ui.make_persistent_id(id), Sense::click());
            Self::button_text(ui, &button, text, 22, fill);
            button
        };
        let labeled = |label| egui::WidgetInfo::labeled(egui::Role::Button, true, label);
        let mut action = None;
        if let Some((shelf, text)) = play {
            let button = button("play", text, theme::ACCENT);
            button.widget_info(|| labeled(say().play));
            if button.clicked() {
                action = Some(shelves::play_shelf(shelf, 0, &page.title));
            }
        }
        if let Some((link, text)) = follow {
            let button = button("follow", text, theme::BG_ELEV);
            let is_followed = self.lib.is_followed(link);
            button.widget_info(|| {
                labeled(if is_followed {
                    say().following
                } else {
                    say().follow
                })
            });
            if button.clicked() {
                self.toggle_followed(page, link);
            }
        }
        action
    }

    fn toggle_followed(&mut self, page: &Page, link: &PageLink) {
        let is_somebody = link.kind.is_maker();
        let added = self.lib.toggle_followed(link, || Card {
            title: page.title.clone(),
            // The library names their kind.
            subtitle: Text::default(),
            // The banner of an artist does not look like much in a circle.
            cover: page
                .icon
                .clone()
                .or_else(|| Some(page.picture.as_ref()?.0.clone())),
            shape: if is_somebody {
                Shape::Round
            } else {
                Shape::Square
            },
            link: Link::Page(link.clone()),
        });
        self.store.save(&self.lib);
        self.notify(if added {
            |say| say.now_followed
        } else {
            |say| say.not_followed
        });
    }

    /// What the page says about itself. A tap shows all of it.
    fn description(&mut self, ui: &mut egui::Ui, number: u64, page: &Page, align: Align) {
        if page.about.is_empty() {
            return;
        }
        let Some(opened) = self.pages.get_mut(&number) else {
            return;
        };
        // Longer lines are hard to read.
        let width = ui.available_width().min(680.0);
        let rows = if opened.unfolded { usize::MAX } else { SUMMARY };
        let text = Words::new(&page.about, theme::regular(14.0), theme::TEXT_DIM).low();
        let text = text.within(width, rows).aligned(align).lay_out(ui.ctx());
        let can_change = opened.unfolded || text.elided;
        ui.add_space(4.0);
        let size = vec2(ui.available_width(), text.size().y);
        let sense = if can_change {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(size, sense);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text.text()));
        let start = match align {
            Align::Center => rect.center_top(),
            _ => rect.left_top(),
        };
        words::draw(ui.painter(), start, text);
        if response.clicked() {
            opened.unfolded = !opened.unfolded;
        }
    }
}
