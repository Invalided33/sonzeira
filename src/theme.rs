//! App theme: colors, spacing, fonts.
//!
//! Dark palette inspired by Spotify / YouTube Music mobile: nearly-black
//! surface, slightly lifted panels, a single accent color (violet here to
//! stay distinctive). The accent is used sparingly — for the active nav
//! item, the current track, favorite hearts, and the progress bar fill.

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Stroke};
use std::sync::{Arc, LazyLock};

// --- palette ----------------------------------------------------------

/// Base surface (behind everything).
pub const BG: Color32 = Color32::from_rgb(15, 14, 22);
/// Mid-elevation panels (nav / player bar).
pub const BG_PANEL: Color32 = Color32::from_rgb(24, 23, 34);
/// Top-elevation surfaces (card hover, playing row).
pub const BG_ELEV: Color32 = Color32::from_rgb(39, 37, 52);
/// Subtle hairline between panels.
pub const BORDER: Color32 = Color32::from_rgb(40, 40, 48);

/// Primary accent (violet). One single accent across the UI.
pub const ACCENT: Color32 = Color32::from_rgb(189, 163, 255);
/// Muted accent for selected-tab fills.
pub const ACCENT_DIM: Color32 = Color32::from_rgb(58, 44, 87);

pub const TEXT: Color32 = Color32::from_rgb(240, 240, 244);
pub const TEXT_DIM: Color32 = Color32::from_rgb(181, 178, 196);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(149, 146, 166);
/// What the listener is through with.
pub const HEARD: Color32 = Color32::from_rgb(138, 194, 166);

/// One of the two faces of the app, in some size. The fonts of egui go by their
/// names, which are more work to compare and to pass around.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Font {
    size: f32,
    bold: bool,
}

pub const fn regular(size: f32) -> Font {
    Font { size, bold: false }
}

pub const fn bold(size: f32) -> Font {
    Font { size, bold: true }
}

static BOLD: LazyLock<FontFamily> = LazyLock::new(|| FontFamily::Name("Fira Bold".into()));
static ICONS: LazyLock<FontFamily> = LazyLock::new(|| FontFamily::Name("Phosphor".into()));

impl Font {
    /// The icons in this size.
    pub fn icons(self) -> FontId {
        FontId::new(self.size, FontFamily::clone(&ICONS))
    }
}

impl From<Font> for FontId {
    fn from(font: Font) -> Self {
        let family = if font.bold {
            FontFamily::clone(&BOLD)
        } else {
            FontFamily::Proportional
        };
        Self::new(font.size, family)
    }
}

/// The app's icon. Android has the same one in `res`.
pub fn icon() -> egui::IconData {
    let icon = image::load_from_memory(include_bytes!("../assets/icon.png"));
    let icon = icon.expect("the bundled icon is a picture").into_rgba8();
    egui::IconData {
        width: icon.width(),
        height: icon.height(),
        rgba: icon.into_raw(),
    }
}

// --- spacing ----------------------------------------------------------

pub fn margin(px: i8) -> Margin {
    Margin::same(px)
}

/// A page that scrolls. A finger needs no bar at the side, which would only
/// lie in the way of the buttons there.
pub fn scroll_area() -> egui::ScrollArea {
    use egui::scroll_area::ScrollBarVisibility::{AlwaysHidden, VisibleWhenNeeded};
    let touch = cfg!(target_os = "android");
    egui::ScrollArea::vertical().scroll_bar_visibility(if touch {
        AlwaysHidden
    } else {
        VisibleWhenNeeded
    })
}

/// The list in a dialog, as high as its entries but not above `height`. By
/// itself, it would only get the room that the last list in there had.
pub fn short_list(height: f32) -> egui::ScrollArea {
    scroll_area().max_height(height).min_scrolled_height(height)
}

/// A row that goes on to the side. A mouse can drag it like a finger does,
/// because most of them have no wheel for that direction.
pub fn sideways() -> egui::ScrollArea {
    use egui::scroll_area::{DragScroll, ScrollBarVisibility, ScrollSource};
    egui::ScrollArea::horizontal()
        .auto_shrink([false, true])
        .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
        .scroll_source(ScrollSource {
            drag: DragScroll::Always,
            ..Default::default()
        })
        .on_drag_cursor(egui::CursorIcon::Grabbing)
}

/// Install the theme and fonts. Call once at app startup.
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    install_visuals(ctx);
}

/// A real bold face gives headings a distinct weight. Fira Sans has the Latin,
/// Greek and Cyrillic letters, and Phosphor the icons. For whatever they lack,
/// egui asks the fonts of the system.
fn install_fonts(ctx: &egui::Context) {
    const FACES: [(&str, &[u8]); 4] = [
        ("Fira", include_bytes!("../assets/FiraSans-Regular.ttf")),
        ("Fira Bold", include_bytes!("../assets/FiraSans-Bold.ttf")),
        ("Phosphor", include_bytes!("../assets/Phosphor.ttf")),
        (
            "Phosphor Fill",
            include_bytes!("../assets/Phosphor-Fill.ttf"),
        ),
    ];
    let mut fonts = FontDefinitions::empty();
    for (name, bytes) in FACES {
        let font = Arc::new(FontData::from_static(bytes));
        fonts.font_data.insert(name.into(), font);
    }
    for (family, faces) in [
        (FontFamily::Proportional, &["Fira"][..]),
        (FontFamily::Monospace, &["Fira"]),
        (FontFamily::clone(&BOLD), &["Fira Bold"]),
        (FontFamily::clone(&ICONS), &["Phosphor Fill", "Phosphor"]),
    ] {
        let faces = faces.iter().copied().map(String::from);
        fonts.families.insert(family, faces.collect());
    }
    ctx.set_fonts(fonts);
    #[cfg(target_os = "android")]
    ctx.add_font_provider(Arc::new(cjk_font()));
}

/// Chinese, Japanese and Korean for titles and lyrics.
///
/// eframe finds system fonts for all scripts, but on Android only if the
/// system lists them by name, which version 11 does not. Every version has one
/// large font for these scripts. It is opened when the first such text appears,
/// and a clone of it shares the file.
#[cfg(target_os = "android")]
fn cjk_font() -> impl egui::epaint::text::FontProvider {
    let font = std::sync::OnceLock::new();
    move |request: &egui::epaint::text::FallbackRequest<'_>| {
        let cjk = matches!(
            request.cluster.chars().next()?,
            '\u{1100}'..='\u{11ff}'       // Hangul letters
                | '\u{2e80}'..='\u{9fff}' // punctuation, kana and ideographs
                | '\u{ac00}'..='\u{d7ff}' // Hangul syllables
                | '\u{f900}'..='\u{faff}' // more ideographs
                | '\u{ff00}'..='\u{ffef}' // wide and narrow forms
        );
        cjk.then(|| font.get_or_init(open_cjk_font).clone())?
    }
}

#[cfg(target_os = "android")]
fn open_cjk_font() -> Option<egui::epaint::text::FontInsert> {
    let name = std::fs::read_dir("/system/fonts")
        .ok()?
        .filter_map(|file| file.ok()?.file_name().into_string().ok())
        .filter(|name| name.contains("CJK-Regular") && !name.contains("Serif"))
        .min()?;
    let file = std::fs::File::open(format!("/system/fonts/{name}")).ok()?;
    // Only what a text needs of it is read, while a frame waits. Nobody writes
    // to the files of the system.
    let font = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    log::info!("text in {name}");
    Some(egui::epaint::text::FontInsert {
        name,
        data: FontData::from_blob(Arc::new(font), 0),
        // egui adds the one that it asks for.
        families: Vec::new(),
    })
}

fn install_visuals(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        let v = &mut style.visuals;
        v.dark_mode = true;
        v.override_text_color = Some(TEXT);
        v.panel_fill = BG;
        v.window_fill = BG_PANEL;
        v.extreme_bg_color = BG_ELEV;
        v.faint_bg_color = BG_PANEL;
        // egui paints up to four versions of a letter, for places between two
        // pixels. On a phone, these are too small to tell, and Android itself
        // does without.
        v.text_options.subpixel_binning = cfg!(not(target_os = "android"));

        // Flat, rounded controls across the UI.
        let r = CornerRadius::same(10);
        v.widgets.noninteractive.bg_fill = Color32::TRANSPARENT;
        v.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
        v.widgets.noninteractive.bg_stroke = Stroke::NONE;
        v.widgets.noninteractive.corner_radius = r;
        v.widgets.inactive.bg_fill = BG_ELEV;
        v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.inactive.corner_radius = r;
        v.widgets.hovered.bg_fill = BG_ELEV;
        v.widgets.hovered.weak_bg_fill = BG_ELEV;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER);
        v.widgets.hovered.corner_radius = r;
        v.widgets.active.bg_fill = ACCENT_DIM;
        v.widgets.active.weak_bg_fill = ACCENT_DIM;
        v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.active.corner_radius = r;

        v.selection.bg_fill = ACCENT_DIM;
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        v.text_cursor.stroke.color = ACCENT;
        v.hyperlink_color = ACCENT;
        v.window_stroke = Stroke::new(1.0, BORDER);

        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 8.0);
        style.spacing.interact_size = egui::vec2(28.0, 28.0);
    });
}
