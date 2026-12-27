//! The picture into which egui paints every letter, once for each size.
//!
//! egui empties it as soon as most of it is in use. But it would be as wide as
//! the graphics card can take, so that a few letters more take megabytes, and
//! nothing would ever go. Here it has the least width, and more only if a page
//! alone needs that.

use std::num::NonZeroUsize;

pub(super) struct Letters {
    width: usize,
    /// The longest side that a picture on the graphics card may have.
    largest: usize,
    /// How much of it was in use after the last page.
    in_use: f32,
    /// How many pages in a row have begun with an empty one.
    emptied: usize,
}

impl Letters {
    /// egui takes no less.
    pub(super) const LEAST: usize = 1024;

    pub(super) fn new(ctx: &egui::Context) -> Self {
        // As it comes, in an empty picture, and in a wider one, see `end`.
        ctx.options_mut(|options| options.max_passes = const { NonZeroUsize::new(3).unwrap() });
        Self {
            width: Self::LEAST,
            // egui takes this for granted until the card has told.
            largest: 2048,
            in_use: 1.0,
            emptied: 0,
        }
    }

    /// The window tells the longest side when the window opens. What comes later is
    /// only what was said here.
    pub(super) fn tell(&mut self, input: &mut egui::RawInput) {
        let told = input.max_texture_side.replace(self.width);
        self.largest = self.largest.max(told.unwrap_or_default());
    }

    /// The next thing to draw is a page.
    pub(super) fn begin(&mut self, ctx: &egui::Context) {
        let is_empty = in_use(ctx) < self.in_use;
        self.emptied = if is_empty { self.emptied + 1 } else { 0 };
    }

    /// The page is drawn. If there was no room for all of its letters, some are
    /// on top of others. Then it is drawn again before anybody sees that, in an
    /// empty picture, or in a wider one if this was empty already.
    pub(super) fn end(&mut self, ctx: &egui::Context) {
        self.in_use = in_use(ctx);
        let muddled = self.in_use >= 1.0;
        // The other sign is that egui empties it for one frame after the other.
        if self.emptied > 1 || muddled && self.emptied > 0 {
            let width = (2 * self.width).min(self.largest);
            if width == self.width {
                return;
            }
            self.resize(width);
        }
        if muddled {
            self.start_over(ctx);
        }
    }

    /// Nobody looks any more, and the next page begins with the least again.
    /// Returns whether it had more.
    pub(super) fn shrink(&mut self) -> bool {
        let is_wide = self.width > Self::LEAST;
        self.resize(Self::LEAST);
        is_wide
    }

    fn resize(&mut self, width: usize) {
        self.width = width;
        self.emptied = 0;
    }

    /// Do this frame again, and begin with an empty picture.
    pub(super) fn start_over(&self, ctx: &egui::Context) {
        ctx.input_mut(|input| input.max_texture_side = self.width);
        ctx.request_discard("the letters are in another picture");
        // If egui has done it too often already, the next frame will do.
        ctx.request_repaint();
    }
}

fn in_use(ctx: &egui::Context) -> f32 {
    ctx.fonts(|fonts| fonts.font_atlas_fill_ratio())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Window {
        ctx: egui::Context,
        letters: Letters,
        /// Whether the last frame had nothing new for the graphics card.
        is_same: bool,
    }

    impl Window {
        fn open(largest: usize) -> Self {
            let ctx = egui::Context::default();
            crate::theme::apply(&ctx);
            let mut letters = Letters::new(&ctx);
            letters.largest = largest;
            Self {
                ctx,
                letters,
                is_same: false,
            }
        }

        /// A frame with so many letters, from this one on. Returns the picture
        /// after each time that it was drawn: how many times the least its
        /// width is, and how much of it is in use.
        fn show(&mut self, first: char, count: usize) -> Vec<(usize, f32)> {
            let page = (first..).filter(|c| c.is_alphabetic()).take(count);
            let page = egui::RichText::new(page.collect::<String>()).size(120.0);
            let mut input = egui::RawInput::default();
            self.letters.tell(&mut input);
            let mut drawn = Vec::new();
            let mut output = self.ctx.run_ui(input, |ui| {
                self.letters.begin(ui.ctx());
                ui.label(page.clone());
                self.letters.end(ui.ctx());
                let [width, _] = ui.fonts(|fonts| fonts.font_image_resolution());
                drawn.push((width / Letters::LEAST, in_use(ui.ctx())));
            });
            self.is_same = output.textures_delta.is_empty();
            output.textures_delta.clear();
            drawn
        }
    }

    #[test]
    fn a_page_gets_the_same_room_whatever_was_there_before() {
        let window = &mut Window::open(16384);
        let one = window.show('А', 100);
        assert!(matches!(one[..], [(1, 0.5..0.8)]), "{one:?}");
        // Another one does not fit in with it, but alone it does.
        let other = window.show('A', 120);
        assert!(matches!(other[..], [(1, 1.0), (1, 0.5..0.8)]), "{other:?}");
        assert_eq!(window.show('A', 120), other[1..]);
        assert!(window.is_same);
    }

    #[test]
    fn a_page_is_not_painted_again_for_every_frame() {
        let window = &mut Window::open(16384);
        // It fits, but egui empties a picture that is so full.
        for _ in 0..2 {
            let page = window.show('А', 120);
            assert!(matches!(page[..], [(1, 0.8..1.0)]), "{page:?}");
            assert!(!window.is_same);
        }
        let page = window.show('А', 120);
        assert!(matches!(page[..], [(2, 0.2..0.3)]), "{page:?}");
        assert_eq!(window.show('А', 120), page);
        assert!(window.is_same);
        // The least is enough again after a time in which nobody looks.
        assert!(window.letters.shrink() && !window.letters.shrink());
        let few = window.show('А', 40);
        assert!(matches!(few[..], [(1, 0.2..0.5)]), "{few:?}");
    }

    #[test]
    fn a_page_with_too_many_letters_for_the_card_comes_to_rest() {
        let window = &mut Window::open(Letters::LEAST);
        window.show('А', 40);
        // It may only be a matter of what was there before.
        assert_eq!(window.show('А', 250), [(1, 1.0), (1, 1.0)]);
        for _ in 0..3 {
            assert_eq!(window.show('А', 250), [(1, 1.0)]);
        }
        assert!(!window.ctx.has_requested_repaint());
    }
}
