//! Phosphor icon constants used across the UI.
//!
//! The actual font bytes (`Phosphor.ttf`, regular variant) are bundled in
//! `theme::install_fonts`. Any text of the app may have these codepoints among
//! its letters, see `app::words`.
//!
//! Codepoints come from the public Phosphor icon set (MIT licensed). We copy
//! only the constants we reference — adding one is a one-liner, so this file
//! deliberately stays small instead of mirroring the ~1500-icon catalog.
//!
//! Filled glyphs come from `Phosphor-Fill.ttf`, cut down to the ones below.
//! There they sit 0x1000 above the outlined glyph, so that both weights work
//! in the same text. Another one takes a new cut of the published font with
//! fontTools. Its left side bearings are all 0 and have to be computed anew, or
//! the glyphs end up off centre.

/// Whether this is one of them. Unicode leaves these codepoints to everybody.
pub fn is_icon(letter: char) -> bool {
    matches!(letter, '\u{E000}'..='\u{F8FF}')
}

// --- navigation ---------------------------------------------------------
pub const HOUSE: &str = "\u{E2C2}";
pub const MAGNIFYING_GLASS: &str = "\u{E30C}";
pub const MUSIC_NOTES: &str = "\u{E340}";
pub const PLAYLIST: &str = "\u{E6AA}";
pub const DOWNLOAD_SIMPLE: &str = "\u{E20C}";
pub const ARROW_LEFT: &str = "\u{E058}";
pub const CARET_DOWN: &str = "\u{E136}";
pub const CARET_LEFT: &str = "\u{E138}";
pub const CARET_RIGHT: &str = "\u{E13A}";
pub const ARTIST: &str = "\u{E4C2}";
pub const ALBUM: &str = "\u{ECAC}";
pub const PODCAST: &str = "\u{E326}";

// --- player ------------------------------------------------------------
pub const PLAY: &str = "\u{F3D0}";
pub const PAUSE: &str = "\u{F39E}";
pub const SKIP_BACK: &str = "\u{F5A4}";
pub const SKIP_FORWARD: &str = "\u{F5A6}";
pub const SPEAKER_HIGH: &str = "\u{E44A}";
pub const BACK_A_BIT: &str = "\u{E038}";
pub const FORWARD_A_BIT: &str = "\u{E036}";
pub const LYRICS: &str = "\u{E75C}";
pub const NOTES: &str = "\u{E2CE}";
pub const QUEUE: &str = "\u{E6AC}";

// --- actions -----------------------------------------------------------
pub const HEART_STRAIGHT: &str = "\u{E2AA}";
pub const HEART_FILLED: &str = "\u{F2AA}";
pub const LIST_PLUS: &str = "\u{E2F8}";
pub const PLAY_NEXT: &str = "\u{E01A}";
pub const DOWNLOADED: &str = "\u{F028}";
pub const TRASH: &str = "\u{E4A6}";
pub const PLUS: &str = "\u{E3D4}";
pub const CHECK: &str = "\u{E182}";
pub const CIRCLE: &str = "\u{E18A}";
pub const DOTS_THREE: &str = "\u{E208}";
pub const X: &str = "\u{E4F6}";
pub const SHIELD_CHECK: &str = "\u{E40C}";
pub const TRANSLATE: &str = "\u{E4A2}";
pub const ARROWS_CLOCKWISE: &str = "\u{E094}";
