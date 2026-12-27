//! The language of the app: the one of the system, or the one that the listener
//! chose.
//!
//! Every language has all of the [`Texts`], or the app does not compile. They
//! are part of the program, so that another language takes no memory and no
//! time to load.

mod english;
mod french;
mod german;
mod italian;
mod portuguese;
mod spanish;

use crate::models::Text;
use serde::{Deserialize, Deserializer, Serialize};

/// All that the app says by itself. What songs, artists and podcasts are called
/// comes from the services.
pub struct Texts {
    /// What the language calls itself.
    pub name: &'static str,

    // Where the listener is.
    pub home: &'static str,
    pub search: &'static str,
    pub library: &'static str,
    pub back: &'static str,
    pub close: &'static str,
    pub clear: &'static str,
    pub more_options: &'static str,
    pub try_again: &'static str,
    pub loading: &'static str,

    // Kinds of things to hear.
    pub songs: &'static str,
    pub videos: &'static str,
    pub artists: &'static str,
    pub albums: &'static str,
    pub podcasts: &'static str,
    pub episodes: &'static str,
    pub video: &'static str,
    pub artist: &'static str,
    pub channel: &'static str,
    pub podcast: &'static str,
    /// "3 songs"
    pub song_count: fn(usize) -> Text,

    // The start page.
    pub releases: &'static str,
    pub trending: &'static str,
    pub go_on_listening: &'static str,
    pub no_catalog: &'static str,
    pub no_catalog_hint: &'static str,
    pub see_all: &'static str,
    /// The names of shelves come after these.
    pub see_all_in: &'static str,
    pub forward_in: &'static str,
    pub back_in: &'static str,

    // Episodes.
    pub heard: &'static str,
    /// Hours and minutes. At least one of them is not zero.
    pub time_left: fn(u32, u32) -> Text,

    // The search.
    pub search_hint: &'static str,
    pub nothing_searched: &'static str,
    pub nothing_searched_hint: &'static str,
    pub nothing_found: &'static str,
    pub nothing_found_hint: &'static str,

    // The library.
    pub favorites: &'static str,
    pub playlists: &'static str,
    pub downloads: &'static str,
    pub followed: &'static str,
    pub no_favorites: &'static str,
    pub no_favorites_hint: &'static str,
    pub no_downloads: &'static str,
    pub no_downloads_hint: &'static str,
    pub nobody_followed: &'static str,
    pub nobody_followed_hint: &'static str,
    pub search_favorites: &'static str,
    pub search_downloads: &'static str,
    pub no_match: &'static str,
    pub no_match_hint: &'static str,
    pub new_playlist: &'static str,
    pub create: &'static str,
    pub no_playlists: &'static str,
    pub no_playlists_hint: &'static str,
    pub delete_playlist: &'static str,
    pub empty_playlist: &'static str,
    pub empty_playlist_hint: &'static str,
    pub play_all: &'static str,

    // Pages.
    pub follow: &'static str,
    pub following: &'static str,

    // The player.
    pub play: &'static str,
    pub pause: &'static str,
    pub next: &'static str,
    pub previous: &'static str,
    pub forward_a_bit: &'static str,
    pub back_a_bit: &'static str,
    pub position: &'static str,
    pub volume: &'static str,
    pub open_player: &'static str,
    pub playing_from: &'static str,
    /// The name of a song comes after it.
    pub radio_of: &'static str,
    pub see_cover: &'static str,
    pub see_lyrics: &'static str,
    pub lyrics: &'static str,
    pub about: &'static str,
    pub up_next: &'static str,
    pub nothing_about: &'static str,
    pub about_failed: &'static str,
    pub instrumental: &'static str,
    pub no_lyrics: &'static str,
    pub lyrics_failed: &'static str,
    pub finding_more: &'static str,
    pub queue_ends: &'static str,

    // What can be done with a song.
    pub add_favorite: &'static str,
    pub remove_favorite: &'static str,
    pub download: &'static str,
    pub downloading: &'static str,
    pub remove_download: &'static str,
    pub mark_heard: &'static str,
    pub mark_unheard: &'static str,
    pub play_next: &'static str,
    pub add_to_playlist: &'static str,
    pub remove_from_playlist: &'static str,
    pub remove_from_queue: &'static str,
    pub remove_from_begun: &'static str,
    /// The name of an artist, album or podcast comes after it.
    pub see: &'static str,

    // What just happened.
    pub favorite_added: &'static str,
    pub favorite_removed: &'static str,
    pub downloaded: &'static str,
    pub download_failed: &'static str,
    pub download_removed: &'static str,
    pub plays_next: &'static str,
    pub begun_removed: &'static str,
    pub playlist_added: &'static str,
    pub playlist_known: &'static str,
    pub playlist_removed: &'static str,
    pub now_followed: &'static str,
    pub not_followed: &'static str,
    pub search_failed: &'static str,
    pub page_failed: &'static str,
    pub nothing_like_it: &'static str,

    // Why there is no sound.
    pub network_and_tunnel_refused: &'static str,
    pub network_refused: &'static str,
    pub too_many_requests: &'static str,
    pub tunnel_down: &'static str,
    pub login_required: &'static str,
    pub no_audio: &'static str,
    pub offline: &'static str,
    pub unavailable: &'static str,
    pub interrupted: &'static str,
    pub interrupted_hint: &'static str,
    pub no_output: &'static str,

    // The tunnel.
    pub tunnel: &'static str,
    pub tunnel_is_on: &'static str,
    pub tunnel_off_hint: &'static str,
    pub tunnel_about: &'static str,
    pub tunnel_privacy: &'static str,
    pub tunnel_terms: &'static str,
    pub tunnel_start: &'static str,
    pub tunnel_starting: &'static str,
    pub tunnel_stop: &'static str,
    pub tunnel_started: &'static str,
    pub tunnel_failed: &'static str,
    pub tunnel_stopped: &'static str,

    // New versions.
    pub update_app: &'static str,
    pub update: &'static str,
    pub installing: &'static str,
    pub up_to_date: &'static str,
    pub check_failed: &'static str,
    pub update_offline: &'static str,
    pub update_failed: &'static str,
    pub update_blocked: &'static str,
    pub update_no_space: &'static str,
    pub update_no_access: &'static str,
    /// Android ends the app for an update. How the listener gets back into it.
    pub comes_back: &'static str,
    pub comes_back_by_notice: &'static str,
    pub comes_back_by_hand: &'static str,

    // The language itself.
    pub language: &'static str,
    pub system_language: &'static str,

    // Outside of the window.
    pub open_app: &'static str,
    pub quit: &'static str,
    /// What Android calls the notification with the song in it.
    pub playback: &'static str,
}

/// One of the [`Texts`], in whatever language is spoken when it shows.
pub type Phrase = fn(&'static Texts) -> &'static str;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Language {
    #[serde(rename = "pt")]
    Portuguese,
    #[serde(rename = "en")]
    English,
    #[serde(rename = "es")]
    Spanish,
    #[serde(rename = "fr")]
    French,
    #[serde(rename = "de")]
    German,
    #[serde(rename = "it")]
    Italian,
}

impl Language {
    /// By name, for the list to choose from.
    pub const ALL: [Self; 6] = [
        Self::German,
        Self::English,
        Self::Spanish,
        Self::French,
        Self::Italian,
        Self::Portuguese,
    ];

    /// As in every standard, and in the services.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Portuguese => "pt",
            Self::English => "en",
            Self::Spanish => "es",
            Self::French => "fr",
            Self::German => "de",
            Self::Italian => "it",
        }
    }

    pub const fn texts(self) -> &'static Texts {
        match self {
            Self::Portuguese => &portuguese::TEXTS,
            Self::English => &english::TEXTS,
            Self::Spanish => &spanish::TEXTS,
            Self::French => &french::TEXTS,
            Self::German => &german::TEXTS,
            Self::Italian => &italian::TEXTS,
        }
    }

    fn known(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|known| known.code() == code)
    }

    /// The one to speak if the listener did not choose any.
    pub fn of_system() -> Self {
        Self::known(&system()).unwrap_or(Self::English)
    }
}

/// A language that only a later version speaks is no reason to lose the
/// library.
pub fn read<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Language>, D::Error> {
    let code = Option::<Text>::deserialize(from)?;
    Ok(code.and_then(|code| Language::known(&code)))
}

/// Such as "pt", also if the app does not speak it.
#[cfg(not(test))]
fn system() -> Text {
    // The other source only knows what the phone was set up with.
    #[cfg(target_os = "android")]
    if let Some(language) = crate::media_session::system_language() {
        return language;
    }
    let locale = sys_locale::get_locale().unwrap_or_default();
    let language = locale.split(['-', '_']).next().unwrap_or_default();
    language.chars().flat_map(char::to_lowercase).collect()
}

/// Most tests read Portuguese, whatever this computer speaks.
#[cfg(test)]
fn system() -> Text {
    Text::new_static("pt")
}

/// What to ask the services for. They speak many more languages than the app.
pub fn for_services() -> Text {
    let language = match now::get().chosen {
        Some(language) => Text::new_static(language.code()),
        None => system(),
    };
    if language.is_empty() {
        return Text::new_static(Language::English.code());
    }
    language
}

/// The texts in the language of the app.
pub fn say() -> &'static Texts {
    now::get().spoken.texts()
}

/// Speak this language from now on, or else that of the system. Returns whether
/// this is another one than before.
pub fn speak(chosen: Option<Language>) -> bool {
    let spoken = chosen.unwrap_or_else(Language::of_system);
    let before = now::set(Now { chosen, spoken });
    (before.chosen, before.spoken) != (chosen, spoken)
}

#[derive(Clone, Copy)]
struct Now {
    chosen: Option<Language>,
    spoken: Language,
}

/// Threads of the engine and of Android also have something to say.
#[cfg(not(test))]
mod now {
    use super::{Language, Now};
    use std::sync::RwLock;

    static NOW: RwLock<Now> = RwLock::new(Now {
        chosen: None,
        spoken: Language::English,
    });

    pub fn get() -> Now {
        *NOW.read().unwrap()
    }

    pub fn set(now: Now) -> Now {
        std::mem::replace(&mut NOW.write().unwrap(), now)
    }
}

/// Tests run beside each other, and each of them can choose.
#[cfg(test)]
mod now {
    use super::{Language, Now};
    use std::cell::Cell;

    thread_local! {
        static NOW: Cell<Now> = const {
            Cell::new(Now {
                chosen: None,
                spoken: Language::Portuguese,
            })
        };
    }

    pub fn get() -> Now {
        NOW.get()
    }

    pub fn set(now: Now) -> Now {
        NOW.replace(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_have_the_codes_that_the_library_keeps() {
        for language in Language::ALL {
            let saved = serde_json::to_value(language).unwrap();
            assert_eq!(saved, language.code());
            assert_eq!(read(saved).unwrap(), Some(language));
        }
        // From a later version.
        assert_eq!(read(serde_json::json!("eo")).unwrap(), None);
    }

    #[test]
    fn numbers_agree_with_what_they_count() {
        for (language, songs, left) in [
            (Language::Portuguese, ["1 música", "2 músicas"], "resta 1 h"),
            (Language::English, ["1 song", "2 songs"], "1 h left"),
            (Language::Spanish, ["1 canción", "2 canciones"], "queda 1 h"),
            (Language::French, ["1 titre", "2 titres"], "reste 1 h"),
            (Language::German, ["1 Song", "2 Songs"], "noch 1 Std."),
            (Language::Italian, ["1 brano", "2 brani"], "manca 1 h"),
        ] {
            let texts = language.texts();
            assert_eq!([1, 2].map(texts.song_count), songs);
            assert_eq!((texts.time_left)(1, 0), left);
        }
    }

    #[test]
    fn the_listener_decides_before_the_system() {
        assert!(speak(Some(Language::French)));
        assert!(!speak(Some(Language::French)));
        assert_eq!((say().home, &*for_services()), ("Accueil", "fr"));
        assert!(speak(None));
        assert_eq!((say().home, &*for_services()), ("Início", "pt"));
    }
}
