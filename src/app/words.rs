//! The texts on the screen. Each one is laid out once, and kept for as long as
//! it stays there.
//!
//! egui takes a text as a `String` of its own with a list of its colours, in
//! every frame, only to find that it knows where all letters go already. But
//! nearly always, a frame has the same texts as the last one, in the same
//! order. So each text is compared with the one that was there the last time,
//! and only a new one gets copied.

use crate::icons;
use crate::theme::{self, Font};
use egui::epaint::{TextShape, shape_transform::adjust_colors};
use egui::layers::ShapeIdx;
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{Align, Align2, Color32, Galley, Pos2, Shape, Stroke, TextWrapMode};
use std::cell::RefCell;
use std::fmt;
use std::sync::Arc;

/// A text and its colour.
pub(super) type Part<'a> = (&'a str, Color32);

/// Something to read, and how it looks. Saying so copies nothing.
#[derive(Clone, Copy)]
pub(super) struct Words<'a> {
    parts: Parts<'a>,
    look: Look,
}

#[derive(Clone, Copy)]
enum Parts<'a> {
    One(Part<'a>),
    /// One after the other. Empty ones do not count.
    Several(&'a [Part<'a>]),
}

/// All that decides where the letters go.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    font: Font,
    /// Of a line.
    width: f32,
    rows: usize,
    align: Align,
    /// How letters of different heights stand beside each other.
    valign: Align,
    underlined: bool,
    /// In a field, where spaces count and there is only one line.
    typed: bool,
}

impl<'a> Words<'a> {
    /// On the same height as in the labels and buttons of egui.
    pub fn new(text: &'a str, font: Font, color: Color32) -> Self {
        Self::with(Parts::One((text, color)), font)
    }

    pub fn of(parts: &'a [Part<'a>], font: Font) -> Self {
        Self::with(Parts::Several(parts), font)
    }

    /// What somebody types.
    pub fn typed(text: &'a str, font: Font, color: Color32) -> Self {
        let mut words = Self::new(text, font, color).low();
        words.look.typed = true;
        words
    }

    fn with(parts: Parts<'a>, font: Font) -> Self {
        let look = Look {
            font,
            width: f32::INFINITY,
            rows: usize::MAX,
            align: Align::LEFT,
            valign: Align::Center,
            underlined: false,
            typed: false,
        };
        Self { parts, look }
    }

    /// Small letters stand on the same line as large ones.
    pub fn low(mut self) -> Self {
        self.look.valign = Align::BOTTOM;
        self
    }

    pub fn underlined(mut self) -> Self {
        self.look.underlined = true;
        self
    }

    pub fn aligned(mut self, align: Align) -> Self {
        self.look.align = align;
        self
    }

    /// Lines of this width, and as many as fit into so many rows. A single one
    /// goes on to its end, even if that is in the middle of a word.
    pub fn within(mut self, width: f32, rows: usize) -> Self {
        (self.look.width, self.look.rows) = (width, rows);
        self
    }

    /// Without the parts that say nothing.
    fn parts(&self) -> impl Iterator<Item = Part<'a>> + use<'a> {
        let (one, several) = match self.parts {
            Parts::One(part) => (Some(part), &[][..]),
            Parts::Several(parts) => (None, parts),
        };
        let several = several.iter().filter(|(text, _)| !text.is_empty());
        one.into_iter().chain(several.copied())
    }

    /// Whether `job` has the same letters in the same colours.
    fn are_those_of(&self, job: &LayoutJob) -> bool {
        let (text, mut sections) = (job.text.as_bytes(), job.sections.iter().peekable());
        let mut start = 0;
        for (part, color) in self.parts() {
            let end = start + part.len();
            if text.get(start..end) != Some(part.as_bytes()) {
                return false;
            }
            // Icons and letters have sections of their own. Parts of the same
            // colour share one, which may go on after this part.
            while let Some(section) = sections.next_if(|section| section.byte_range.end.0 <= end) {
                if section.format.color != color {
                    return false;
                }
            }
            let next = sections.peek();
            if next.is_some_and(|next| next.byte_range.start.0 < end && next.format.color != color)
            {
                return false;
            }
            start = end;
        }
        start == text.len()
    }

    /// The copy that egui wants to have.
    fn to_job(self, ctx: &egui::Context) -> LayoutJob {
        let look = self.look;
        let mut job = LayoutJob {
            text: String::with_capacity(self.parts().map(|(text, _)| text.len()).sum()),
            sections: Vec::with_capacity(self.parts().flat_map(|(text, _)| runs(text)).count()),
            wrap: TextWrapping {
                max_width: look.width,
                max_rows: look.rows,
                break_anywhere: look.rows == 1,
                ..Default::default()
            },
            halign: look.align,
            break_on_newline: !look.typed,
            keep_trailing_whitespace: look.typed,
            ..Default::default()
        };
        let letters = egui::FontId::from(look.font);
        let line_height = ctx.fonts_mut(|fonts| fonts.row_height(&letters));
        for (text, color) in self.parts() {
            for (run, is_icon) in runs(text) {
                let format = TextFormat {
                    font_id: if is_icon {
                        look.font.icons()
                    } else {
                        letters.clone()
                    },
                    color,
                    valign: look.valign,
                    // Icons are not as high as letters, and stay in the middle.
                    line_height: (is_icon || look.typed).then_some(line_height),
                    underline: if look.underlined {
                        Stroke::new(1.0, color)
                    } else {
                        Stroke::NONE
                    },
                    ..Default::default()
                };
                job.append(run, 0.0, format);
            }
        }
        job
    }

    pub fn lay_out(self, ctx: &egui::Context) -> Arc<Galley> {
        TEXTS.with_borrow_mut(|texts| texts.find(self, ctx))
    }

    /// Around, beside, above or below a point, and no part of the layout. egui
    /// paints such texts [low](Self::low) as well.
    pub fn paint(self, ui: &egui::Ui, place: Pos2, anchor: Align2) {
        let text = self.low().lay_out(ui.ctx());
        let place = anchor.anchor_size(place, text.size());
        draw(ui.painter(), place.min, text);
    }

    /// Where the next widget goes, like the labels of egui.
    pub fn show(self, ui: &mut egui::Ui) -> egui::Response {
        let words = match ui.wrap_mode() {
            TextWrapMode::Extend => self,
            _ => self.within(ui.available_width(), usize::MAX),
        };
        let words = words.aligned(ui.layout().horizontal_placement());
        ui.add(egui::Label::new(words.lay_out(ui.ctx())))
    }

    /// The same on one line, as much of it as fits.
    pub fn show_line(self, ui: &mut egui::Ui, selectable: bool) -> egui::Response {
        let line = self.within(ui.available_width(), 1);
        let line = line.aligned(ui.layout().horizontal_placement());
        let text = line.lay_out(ui.ctx());
        let is_cut = text.elided;
        // egui would copy the rest of it in every frame, in case anybody asks.
        let label = egui::Label::new(text).show_tooltip_when_elided(false);
        let label = ui.add(label.selectable(selectable));
        if is_cut { self.explain(label) } else { label }
    }

    /// Show this while the pointer rests on a widget. Most of the time nobody
    /// looks.
    pub fn explain(self, widget: egui::Response) -> egui::Response {
        if !widget.hovered() && !widget.is_tooltip_open() {
            return widget;
        }
        // egui does the same for a tooltip that is only a text.
        if widget.ctx.has_accesskit_node(widget.id) {
            widget.ctx.accesskit_node_builder(widget.id, |node| {
                if node.description().is_none() {
                    node.set_description(self.to_string());
                }
            });
        }
        widget.on_hover_ui(|ui| {
            ui.set_max_width(ui.spacing().tooltip_width);
            appearing(ui, |ui| self.show(ui));
        })
    }
}

/// The pieces of a text that are all icons, or none. An empty text is one piece.
fn runs(text: &str) -> impl Iterator<Item = (&str, bool)> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest.take()?;
        let is_icon = text.starts_with(icons::is_icon);
        let end = text.find(|letter| icons::is_icon(letter) != is_icon);
        let (run, after) = text.split_at(end.unwrap_or(text.len()));
        rest = end.map(|_| after);
        Some((run, is_icon))
    })
}

impl fmt::Display for Words<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.parts().try_for_each(|(text, _)| f.write_str(text))
    }
}

/// Paint a text that has its place. In a button that cannot be used, it is
/// pale. To make it so, egui would copy the text in every frame.
pub(super) fn draw(painter: &egui::Painter, place: Pos2, text: Arc<Galley>) {
    if text.is_empty() {
        return;
    }
    let opacity = painter.opacity();
    let text = TextShape::new(place, text, theme::TEXT).with_opacity_factor(opacity);
    if opacity < 1.0 {
        let mut painter = painter.clone();
        painter.set_opacity(1.0);
        painter.add(text);
    } else {
        painter.add(text);
    }
}

/// A window becomes visible little by little. Its contents are drawn as they
/// are, and then made pale where they are. egui would copy all of the texts.
pub(super) fn appearing<R>(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let opacity = ui.opacity();
    if opacity == 1.0 {
        return contents(ui);
    }
    let (ctx, layer) = (ui.ctx().clone(), ui.layer_id());
    let start = ctx.graphics_mut(|layers| layers.entry(layer).next_idx());
    ui.set_opacity(1.0);
    let result = contents(ui);
    ui.set_opacity(opacity);
    let pale = move |color: &mut Color32| {
        if *color != Color32::PLACEHOLDER {
            *color = color.gamma_multiply(opacity);
        }
    };
    ctx.graphics_mut(|layers| {
        let list = layers.entry(layer);
        for i in start.0..list.next_idx().0 {
            list.mutate_shape(ShapeIdx(i), |painted| match &mut painted.shape {
                Shape::Text(text) => text.opacity_factor *= opacity,
                shape => adjust_colors(shape, pale),
            });
        }
    });
    result
}

// --- what is kept from one frame to the next ----------------------------

struct Kept {
    look: Look,
    text: Arc<Galley>,
    /// In this frame.
    seen: bool,
}

struct Texts {
    /// In the order in which they are drawn.
    kept: Vec<Kept>,
    /// Where the next one is, unless something has changed.
    next: usize,
    /// egui has it for as long as what it has laid out is good.
    seal: Option<Arc<Galley>>,
}

thread_local! {
    /// Most of what draws only gets a `Ui`.
    static TEXTS: RefCell<Texts> = const {
        RefCell::new(Texts { kept: Vec::new(), next: 0, seal: None })
    };
}

/// A new frame starts. Forget the texts that were not in the last one.
pub(super) fn begin(ctx: &egui::Context) {
    // Other fonts, other pixels, and a full picture of all letters make egui
    // forget what it has laid out, and the kept texts would show wrong letters.
    // Without any rows this is no work, and egui forgets it with the others.
    let nothing = LayoutJob {
        wrap: TextWrapping {
            max_rows: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let seal = ctx.fonts_mut(|fonts| fonts.layout_job(nothing));
    TEXTS.with_borrow_mut(|texts| {
        texts.next = 0;
        if texts
            .seal
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, &seal))
        {
            texts.kept.retain_mut(|kept| std::mem::take(&mut kept.seen));
        } else {
            texts.kept.clear();
            texts.seal = Some(seal);
        }
    });
}

impl Texts {
    fn find(&mut self, words: Words<'_>, ctx: &egui::Context) -> Arc<Galley> {
        let is_it = |kept: &Kept| kept.look == words.look && words.are_those_of(&kept.text.job);
        let (before, after) = self.kept.split_at_mut(self.next);
        // Nearly always, it is the first one. What is in between has gone.
        if let Some(i) = after.iter().position(is_it) {
            after[i].seen = true;
            self.next += i + 1;
            return Arc::clone(&after[i].text);
        }
        // Others are in every row, or it has moved down.
        let text = before.iter().find(|kept| is_it(kept));
        let text = text.map(|kept| Arc::clone(&kept.text)).unwrap_or_else(|| {
            let job = words.to_job(ctx);
            ctx.fonts_mut(|fonts| fonts.layout_job(job))
        });
        let kept = Kept {
            look: words.look,
            text: Arc::clone(&text),
            seen: true,
        };
        self.kept.insert(self.next, kept);
        self.next += 1;
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIGHT: Color32 = Color32::WHITE;
    const DARK: Color32 = Color32::BLACK;

    /// egui would put them on the line that the letters stand on.
    #[test]
    fn icons_are_in_the_middle_of_the_line() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        // The size of a point only counts from the next frame on.
        for next in [1.0, 1.25, 2.625, 1.0] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                begin(ui.ctx());
                let density = ui.ctx().pixels_per_point();
                for size in 12..=40 {
                    let font = theme::regular(size as f32);
                    let letters = Words::new("Ouvido", font, LIGHT).lay_out(ui.ctx());
                    let parts = [(icons::CIRCLE, LIGHT), ("Ouvido", LIGHT)];
                    for count in [1, 2] {
                        let line = Words::of(&parts[..count], font).lay_out(ui.ctx());
                        assert_eq!(line.size().y, letters.size().y);
                        let [icon, rest @ ..] = &*line.rows[0].glyphs else {
                            panic!("nothing in the line");
                        };
                        let top = icon.pos.y + icon.uv_rect.offset.y;
                        let middle = top + icon.uv_rect.size.y / 2.0;
                        let off = (middle - line.size().y / 2.0) * density;
                        // Three times half a pixel: the line, the place, the icon.
                        assert!(off.abs() <= 1.5, "{off} in size {size} at {density}");
                        let same = (rest.iter().zip(&letters.rows[0].glyphs))
                            .all(|(a, b)| (a.chr, a.pos.y) == (b.chr, b.pos.y));
                        assert!(same, "the letters have moved in size {size}");
                    }
                }
            });
            output.textures_delta.clear();
            ctx.set_pixels_per_point(next);
        }
    }

    #[test]
    fn a_text_is_only_kept_with_its_colours() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let heard = format!("{} Ouvido", icons::CHECK);
        let (icon, name) = heard.split_at(icons::CHECK.len());
        let all = [
            vec![(&*heard, LIGHT)],
            vec![(&*heard, DARK)],
            vec![(icon, LIGHT), (name, DARK)],
            vec![(icon, DARK), (name, LIGHT)],
            vec![(name, LIGHT), (icon, LIGHT)],
            vec![(icon, LIGHT), (" Ou", LIGHT), ("vido", DARK)],
            vec![(name, LIGHT)],
            vec![("", LIGHT)],
        ];
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for (i, parts) in all.iter().enumerate() {
                let words = Words::of(parts, theme::regular(14.0));
                let job = words.to_job(ui.ctx());
                for (j, others) in all.iter().enumerate() {
                    let others = Words::of(others, theme::regular(14.0));
                    assert_eq!(others.are_those_of(&job), i == j, "{i} {j}");
                }
            }
            // However it is cut, it is the same text.
            let whole = Words::new(&heard, theme::regular(14.0), LIGHT);
            let parts = [(icon, LIGHT), (" Ou", LIGHT), ("vido", LIGHT)];
            let parts = Words::of(&parts, theme::regular(14.0));
            assert!(parts.are_those_of(&whole.to_job(ui.ctx())));
            assert!(whole.are_those_of(&parts.to_job(ui.ctx())));
        });
        output.textures_delta.clear();
    }
}
