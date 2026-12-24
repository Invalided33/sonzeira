//! App theme: colors, spacing, fonts.
//!
//! Dark palette inspired by Spotify / YouTube Music mobile: nearly-black
//! surface, slightly lifted panels, a single accent color (violet here to
//! stay distinctive). The accent is used sparingly — for the active nav
//! item, the current track, favorite hearts, and the progress bar fill.

use egui::{
    Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, Margin, Rgba, Stroke,
};
use std::sync::Arc;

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

pub fn bold(size: f32) -> egui::FontId {
    egui::FontId::new(size, FontFamily::Name("Fira Bold".into()))
}

/// The strongest colour of a cover, dark enough for white and grey text.
pub fn tint(cover: &ColorImage) -> Color32 {
    // Sum the pixels of each hue, weighted by how vivid they are. Most covers
    // show faces, whose large and pale areas would win otherwise.
    const HUES: usize = 24;
    let mut hues = [[0.0f32; 4]; HUES];
    let step = (cover.pixels.len() / 4096).max(1);
    for &pixel in cover.pixels.iter().step_by(step) {
        let hsva = egui::epaint::Hsva::from(pixel);
        let vivid = hsva.s * hsva.s * hsva.v.sqrt();
        let color = Rgba::from(pixel);
        let hue = &mut hues[(hsva.h * HUES as f32) as usize % HUES];
        for (sum, part) in hue.iter_mut().zip([color.r(), color.g(), color.b(), 1.0]) {
            *sum += part * vivid;
        }
    }
    // A colour can lie across the border between two hues.
    let around = |hue: usize| {
        let near = [hue + HUES - 1, hue, hue + 1].map(|hue| hues[hue % HUES]);
        std::array::from_fn(|part| near.iter().map(|sums| sums[part]).sum())
    };
    let [r, g, b, weight]: [f32; 4] = (0..HUES)
        .map(around)
        .max_by(|a: &[f32; 4], b| a[3].total_cmp(&b[3]))
        .unwrap_or_default();
    let samples = cover.pixels.len().div_ceil(step) as f32;
    if weight < samples * 0.01 {
        return BG_ELEV;
    }
    let luminance = (0.2126 * r + 0.7152 * g + 0.0722 * b) / weight;
    let scale = luminance.clamp(0.03, 0.07) / luminance.max(1e-4);
    let grey = luminance * scale;
    let [r, g, b] = [r, g, b].map(|sum| egui::lerp(grey..=sum / weight * scale, 0.85).min(1.0));
    Rgba::from_rgb(r, g, b).into()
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

/// Install the theme and fonts. Call once at app startup.
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    install_visuals(ctx);
}

/// A real bold face gives headings a distinct weight. Keep the original
/// fallback chain for other scripts and Phosphor for inline icons.
fn install_fonts(ctx: &egui::Context) {
    const PHOSPHOR: &[u8] = include_bytes!("../assets/Phosphor.ttf");
    const PHOSPHOR_FILL: &[u8] = include_bytes!("../assets/Phosphor-Fill.ttf");

    let mut fonts = FontDefinitions::default();
    for (name, bytes) in [
        (
            "Fira",
            include_bytes!("../assets/FiraSans-Regular.ttf").as_slice(),
        ),
        (
            "Fira Bold",
            include_bytes!("../assets/FiraSans-Bold.ttf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_static(bytes)));
    }
    fonts.font_data.insert(
        "Phosphor".to_string(),
        Arc::new(FontData::from_static(PHOSPHOR)),
    );
    fonts.font_data.insert(
        "Phosphor Fill".to_string(),
        Arc::new(FontData::from_static(PHOSPHOR_FILL)),
    );
    let regular = fonts.families.entry(FontFamily::Proportional).or_default();
    regular.insert(0, "Fira".into());
    regular.insert(1, "Phosphor Fill".into());
    regular.push("Phosphor".into());
    let mut heading = regular.clone();
    heading[0] = "Fira Bold".into();
    fonts.families.insert(bold(18.0).family, heading);
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .push("Phosphor".to_string());
    ctx.set_fonts(fonts);
    #[cfg(target_os = "android")]
    ctx.add_font_provider(Arc::new(cjk_font()));
}

/// Chinese, Japanese and Korean for titles and lyrics.
///
/// eframe finds system fonts for all scripts, but on Android only if the
/// system lists them by name, which version 11 does not. Every version has one
/// large font for these scripts. It is read when the first such text appears.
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
        cjk.then(|| font.get_or_init(read_cjk_font).clone())?
    }
}

#[cfg(target_os = "android")]
fn read_cjk_font() -> Option<egui::epaint::text::FontInsert> {
    let name = std::fs::read_dir("/system/fonts")
        .ok()?
        .filter_map(|file| file.ok()?.file_name().into_string().ok())
        .filter(|name| name.contains("CJK-Regular") && !name.contains("Serif"))
        .min()?;
    let data = std::fs::read(format!("/system/fonts/{name}")).ok()?;
    log::info!("text in {name}");
    Some(egui::epaint::text::FontInsert {
        name,
        data: FontData::from_owned(data),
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
        v.hyperlink_color = ACCENT;
        v.window_stroke = Stroke::new(1.0, BORDER);

        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 8.0);
        style.spacing.interact_size = egui::vec2(28.0, 28.0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color32) -> f32 {
        let c = Rgba::from(color);
        0.2126 * c.r() + 0.7152 * c.g() + 0.0722 * c.b()
    }

    #[test]
    fn text_reads_well_on_any_cover() {
        for r in [0, 40, 128, 255] {
            for g in [0, 40, 128, 255] {
                for b in [0, 40, 128, 255] {
                    let cover = ColorImage::filled([8, 8], Color32::from_rgb(r, g, b));
                    let tint = tint(&cover);
                    let contrast = (luminance(TEXT_DIM) + 0.05) / (luminance(tint) + 0.05);
                    assert!(contrast > 4.0, "{r} {g} {b} -> {tint:?}: {contrast}");
                }
            }
        }
    }

    #[test]
    fn a_vivid_detail_colours_a_grey_cover() {
        let mut cover = ColorImage::filled([100, 100], Color32::from_gray(90));
        for y in 10..30 {
            for x in 0..100 {
                cover[(x, y)] = Color32::from_rgb(220, 20, 30);
            }
        }
        let tint = tint(&cover);
        assert!(
            tint.r() > 2 * tint.g() && tint.r() > 2 * tint.b(),
            "{tint:?}"
        );
        assert_eq!(
            super::tint(&ColorImage::filled([100, 100], Color32::from_gray(90))),
            BG_ELEV
        );
    }
}
