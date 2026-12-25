//! The pages of artists, channels, albums, podcasts and longer lists.
//!
//! Each one is a [`Page`] made of shelves. They only differ in what is above
//! the first shelf, which depends on the pictures that they have.

use super::shelves::Place;
use super::*;
use egui::{Align, Align2, UiBuilder, pos2, vec2};

/// The lines of a description that show before somebody taps it.
const SUMMARY: usize = 3;

pub(super) struct Opened {
    /// What led here calls it like this.
    name: String,
    /// `None` until it is here.
    page: Option<Page>,
    /// The whole description is on the screen.
    unfolded: bool,
    /// The size of what is above the first shelf.
    head: Vec2,
}

#[cfg(test)]
impl Opened {
    pub(super) fn is_here(&self) -> bool {
        self.page.is_some()
    }
}

impl EsoundApp {
    pub(super) fn open(&mut self, link: Link, name: String) {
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
            Err(error) => {
                self.back.retain(|other| *other != screen);
                if self.screen == screen {
                    self.go_back();
                }
                let refusal = self.refusal(&error);
                self.notify(refusal.unwrap_or("Não foi possível abrir. Confira a conexão."));
            }
        }
        self.forget_pages();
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
        let mut lists: Vec<_> = shelves.chain(found).filter(ended_like_this).collect();
        // Nearly always, it is only one.
        let Some(last) = lists.pop() else {
            return;
        };
        for other in lists {
            other.go_on(items.clone(), next.clone());
        }
        last.go_on(items, next);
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
            self.banner(ui, page);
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
    fn banner(&mut self, ui: &mut egui::Ui, page: &Page) {
        let width = ui.available_width();
        // All of the picture, unless that would be a stripe on a phone, or half
        // of a large screen.
        let size = vec2(width, (width / 2.4).clamp(180.0, 300.0));
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let picture = page.picture.as_ref().map(|(picture, _)| &**picture);
        self.paint_cover(ui, picture, rect, 14, Fit::Fill);
        let shade = rect.with_min_y(rect.center().y - 10.0);
        now_playing::gradient(ui.painter(), shade, Color32::TRANSPARENT, theme::BG);
        let text = rect.shrink2(vec2(4.0, 6.0));
        let height = if page.subtitle.is_empty() { 44.0 } else { 62.0 };
        Self::metadata(
            ui,
            text.with_min_y(text.bottom() - height),
            Align::Min,
            plain(&page.title, theme::bold(32.0), theme::TEXT),
            1,
            plain(&page.subtitle, FontId::proportional(14.0), theme::TEXT_DIM),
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
            ui.label(RichText::new(&page.title).font(theme::bold(21.0)));
            action = Self::makers(ui, page);
            if !page.subtitle.is_empty() {
                gap(ui, 5.0);
                let subtitle = RichText::new(&page.subtitle).size(14.0);
                ui.label(subtitle.color(theme::TEXT_DIM));
            }
        });
        action
    }

    /// The names of those who made it. Each one leads to its own page.
    fn makers(ui: &mut egui::Ui, page: &Page) -> Option<Action> {
        let mut action = None;
        let font = theme::bold(14.5);
        let names = page.by.iter().map(|(name, link)| {
            let galley =
                ui.painter()
                    .layout_no_wrap(name.clone(), font.clone(), Color32::PLACEHOLDER);
            (name, link, galley)
        });
        let mut names: Vec<_> = names.collect();
        while !names.is_empty() {
            // As many as fit on a line, but at least one.
            let mut width = names[0].2.size().x;
            let mut count = 1;
            while let Some((.., name)) = names.get(count)
                && width + name.size().x <= ui.available_width()
            {
                width += name.size().x;
                count += 1;
            }
            gap(ui, 5.0);
            let (rect, _) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
            let mut left = rect.left();
            for (name, link, galley) in names.drain(..count) {
                let size = vec2(galley.size().x, rect.height());
                let rect = Rect::from_min_size(pos2(left, rect.top()), size);
                left = rect.right();
                let mut color = theme::TEXT_DIM;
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
                let place = Align2::LEFT_CENTER.anchor_size(rect.left_center(), galley.size());
                ui.painter().galley(place.min, galley, color);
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
        const PLAY: f32 = 128.0;
        const FOLLOW: f32 = 132.0;
        const GAP: f32 = 10.0;
        let mut width = 0.0;
        for part in [first.map(|_| PLAY), followed.map(|_| FOLLOW)] {
            width += part.map_or(0.0, |part| part + GAP);
        }
        if width == 0.0 {
            return None;
        }
        let line = vec2(ui.available_width(), 44.0);
        let (line, _) = ui.allocate_exact_size(line, Sense::hover());
        let mut free =
            Align2([align, Align::Center]).align_size_within_rect(vec2(width - GAP, 44.0), line);
        let mut action = None;
        let mut button = |id: &str, width, icon, label, color, fill| {
            let place = free.with_max_x(free.left() + width);
            free.min.x = place.right() + GAP;
            let button = ui.interact(place, ui.make_persistent_id(id), Sense::click());
            let text = plain(format!("{icon}  {label}"), theme::bold(15.0), color);
            Self::button_text(ui, &button, ui.painter().layout_job(text), 22, fill);
            button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
            button.clicked()
        };
        if let Some(shelf) = first
            && button("play", PLAY, icons::PLAY, "Tocar", theme::BG, theme::ACCENT)
        {
            action = Some(Action::Play {
                tracks: shelf.tracks().map(Arc::clone).collect(),
                index: 0,
                follow: shelf.follow.clone(),
                source: page.title.clone(),
            });
        }
        if let Some(link) = followed {
            let (icon, label, color) = if self.lib.is_followed(link) {
                (icons::CHECK, "Seguindo", theme::ACCENT)
            } else {
                (icons::PLUS, "Seguir", theme::TEXT)
            };
            if button("follow", FOLLOW, icon, label, color, theme::BG_ELEV) {
                self.toggle_followed(page, link);
            }
        }
        action
    }

    fn toggle_followed(&mut self, page: &Page, link: &PageLink) {
        let is_somebody = link.kind.is_maker();
        let added = self.lib.toggle_followed(link, || Card {
            title: page.title.clone(),
            subtitle: match link.kind {
                PageKind::Artist => "Artista".into(),
                PageKind::Channel => "Canal".into(),
                _ => "Podcast".into(),
            },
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
            "Você encontra em Biblioteca, na aba Seguindo."
        } else {
            "Você deixou de seguir."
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
        let format = egui::TextFormat::simple(egui::FontId::proportional(14.0), theme::TEXT_DIM);
        let mut job = egui::text::LayoutJob::single_section(page.about.clone(), format);
        // Longer lines are hard to read.
        job.wrap.max_width = ui.available_width().min(680.0);
        job.halign = align;
        if !opened.unfolded {
            job.wrap.max_rows = SUMMARY;
        }
        let text = ui.painter().layout_job(job);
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
        ui.painter().galley(start, text, theme::TEXT_DIM);
        if response.clicked() {
            opened.unfolded = !opened.unfolded;
        }
    }
}
