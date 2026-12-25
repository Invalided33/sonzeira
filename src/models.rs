//! Core data models.
//!
//! The network structs map the JSON of the public Deezer API. The app turns every
//! song, from Deezer or YouTube, into a [`SavedTrack`]. The player, the library,
//! playlists and downloads use only that, so nothing on disk depends on a live
//! API.
//!
//! A track has a dozen texts and is in many places at once, such as a list, the
//! queue, the player and the library. All of them share it as an
//! `Arc<SavedTrack>`. The types that hold lists do not implement `Clone`, so
//! nobody copies one by accident. `Arc::make_mut` does copy, without a word, as
//! soon as anybody else has the track, too.

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Deezer network shapes (public API: https://api.deezer.com)
// ---------------------------------------------------------------------------

/// A paged list wrapper (`{ "data": [...], "total": n, "next": url }`).
#[derive(Debug, Deserialize)]
pub struct DzList<T> {
    #[serde(default = "Vec::new")]
    pub data: Vec<T>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub next: Option<String>,
}

impl<T> Default for DzList<T> {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            total: None,
            next: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct DzArtist {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub picture: Option<String>,
    #[serde(default)]
    pub picture_small: Option<String>,
    #[serde(default)]
    pub picture_medium: Option<String>,
    #[serde(default)]
    pub picture_big: Option<String>,
    #[serde(default)]
    pub picture_xl: Option<String>,
    #[serde(default)]
    pub nb_album: Option<u64>,
    #[serde(default)]
    pub nb_fan: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DzAlbum {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub cover_small: Option<String>,
    #[serde(default)]
    pub cover_medium: Option<String>,
    #[serde(default)]
    pub cover_big: Option<String>,
    #[serde(default)]
    pub cover_xl: Option<String>,
    #[serde(default)]
    pub nb_tracks: Option<u64>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub artist: Option<DzArtist>,
    #[serde(default)]
    pub tracks: Option<DzList<DzTrack>>,
    #[serde(default)]
    pub genres: Option<DzList<DzGenre>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DzTrack {
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub title_short: Option<String>,
    /// Seconds.
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub rank: Option<u64>,
    #[serde(default)]
    pub explicit_lyrics: bool,
    #[serde(default)]
    pub artist: Option<DzArtist>,
    #[serde(default)]
    pub album: Option<DzAlbum>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DzGenre {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub picture: Option<String>,
    #[serde(default)]
    pub picture_medium: Option<String>,
    #[serde(default)]
    pub picture_big: Option<String>,
}

/// `GET /chart` response.
#[derive(Debug, Default, Deserialize)]
pub struct DzChart {
    #[serde(default)]
    pub tracks: DzList<DzTrack>,
    #[serde(default)]
    pub albums: DzList<DzAlbum>,
    #[serde(default)]
    pub artists: DzList<DzArtist>,
}

// ---------------------------------------------------------------------------
// Normalized, self-contained models used across the app and local storage
// ---------------------------------------------------------------------------

/// What a recording is, by the word of YouTube Music.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    #[default]
    Music,
    /// One of a podcast.
    Episode,
    /// Whatever else somebody uploaded, such as a lesson.
    Video,
}

impl Kind {
    fn is_music(&self) -> bool {
        *self == Self::Music
    }
}

/// A fully self-describing track. Everything needed to show it in a list and
/// to resolve + play its audio is captured here, so the library/playlists work
/// offline and never need a second API round-trip.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SavedTrack {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub artist_id: u64,
    pub album: String,
    pub album_id: u64,
    /// Album art (medium).
    pub cover: Option<String>,
    /// Preserve the exact recording returned by YouTube Music radio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub youtube_id: Option<String>,
    /// In seconds, or 0 as long as nobody has said it.
    pub duration: u32,
    pub explicit: bool,
    /// When the audio has been downloaded, the absolute local path.
    #[serde(default)]
    pub local_path: Option<String>,
    #[serde(default, skip_serializing_if = "Kind::is_music")]
    pub kind: Kind,
    /// Who made it and what it is part of, as far as they have pages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pages: Vec<PageLink>,
    /// What else the service says about it where it lists it, in the
    /// listener's language, such as how long ago it came out.
    #[serde(skip)]
    pub note: String,
}

impl From<DzTrack> for SavedTrack {
    fn from(t: DzTrack) -> Self {
        let artist = t.artist.unwrap_or_default();
        let album = t.album.unwrap_or_default();
        SavedTrack {
            id: t.id,
            title: t.title,
            artist: artist.name,
            artist_id: artist.id,
            album: album.title,
            album_id: album.id,
            cover: album
                .cover_medium
                .or(album.cover_big)
                .or(album.cover)
                .filter(|s| !s.is_empty()),
            duration: t.duration,
            explicit: t.explicit_lyrics,
            ..Self::default()
        }
    }
}

/// Between two things that are said in one line.
pub const DOT: &str = "  ·  ";

/// A playing time, as `m:ss` or `h:mm:ss`.
pub fn clock(seconds: u32) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

impl SavedTrack {
    pub fn duration_label(&self) -> String {
        clock(self.duration)
    }

    /// Its audio, as long as that is on this device.
    pub fn file(&self) -> Option<&Path> {
        let path = self.local_path.as_deref().map(Path::new);
        path.filter(|path| path.is_file())
    }
}

/// The local name of a recording on YouTube. The high bit keeps it apart from
/// the numbers that Deezer gives its songs.
pub fn video_key(video: &str) -> u64 {
    let hash = video.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    hash | (1 << 63)
}

// ---------------------------------------------------------------------------
// Pages: what the app shows about an artist, an album or a podcast
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PageKind {
    Artist,
    /// Of somebody who publishes other things than music.
    Channel,
    Album,
    Playlist,
    Podcast,
    /// All entries of a shelf that only shows some of them.
    List,
}

impl PageKind {
    /// Whether something new can appear there, for those who follow it.
    pub fn goes_on(self) -> bool {
        self.is_maker() || self == Self::Podcast
    }

    /// Whether it is the page of somebody.
    pub fn is_maker(self) -> bool {
        matches!(self, Self::Artist | Self::Channel)
    }
}

/// A page of YouTube Music.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageLink {
    pub kind: PageKind,
    pub name: String,
    pub id: String,
    /// Which part of the page, in the service's own terms.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub params: String,
}

impl PageLink {
    /// The playlist with the episodes of a podcast. The service names its page
    /// after it.
    pub fn episodes(&self) -> Option<&str> {
        let is_podcast = self.kind == PageKind::Podcast;
        self.id.strip_prefix("MPSP").filter(|_| is_podcast)
    }
}

/// Where a tap leads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Link {
    /// An album in Deezer's catalog.
    Album(u64),
    Page(PageLink),
    /// Whoever made this recording.
    Maker(Arc<SavedTrack>),
}

/// How the picture of an entry is cut.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shape {
    #[default]
    Square,
    /// People.
    Round,
    /// Stills of a video.
    Wide,
}

/// An entry that opens a page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub title: String,
    pub subtitle: String,
    pub cover: Option<String>,
    pub shape: Shape,
    pub link: Link,
}

impl From<DzAlbum> for Card {
    fn from(a: DzAlbum) -> Self {
        let cover = a.cover_medium.or(a.cover_big).or(a.cover);
        Card {
            link: Link::Album(a.id),
            title: a.title,
            subtitle: a.artist.map(|artist| artist.name).unwrap_or_default(),
            cover: cover.filter(|link| !link.is_empty()),
            shape: Shape::Square,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Track(Arc<SavedTrack>, Shape),
    Card(Card),
}

impl Item {
    pub fn shape(&self) -> Shape {
        match self {
            Self::Track(_, shape) => *shape,
            Self::Card(card) => card.shape,
        }
    }

    pub fn into_track(self) -> Option<Arc<SavedTrack>> {
        match self {
            Self::Track(track, _) => Some(track),
            Self::Card(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Layout {
    /// One below the other.
    #[default]
    Rows,
    /// Cards beside each other, as many as there are.
    Sideways,
    /// Rows, so many below each other and the next ones beside them.
    Columns(usize),
    /// Cards that fill the width of the screen, line by line.
    Grid,
}

/// Where a list goes on that did not come as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rest {
    pub service: &'static str,
    pub token: Arc<str>,
}

/// What plays after the last track that is known. The queue is looked at in
/// every frame, and a copy of this only counts references.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Follow {
    #[default]
    Nothing,
    /// The rest of this playlist.
    List(Arc<str>),
    /// The rest of a page, in the order that the listener sees. The playlist of
    /// a podcast often has another one.
    Page {
        rest: Rest,
        /// What the page says about all of its tracks.
        common: Arc<SavedTrack>,
    },
    /// Others that go with it. A list that has this only offers a choice, so
    /// the tracks below the chosen one do not follow.
    Radio,
}

impl Follow {
    /// More of the page is known now, and it goes on there.
    pub fn advance(&mut self, next: Option<&Rest>) {
        if let Self::Page { rest, .. } = self {
            match next {
                Some(next) => rest.clone_from(next),
                None => *self = Self::Nothing,
            }
        }
    }
}

/// Entries that belong together.
#[derive(Debug, Default, PartialEq)]
pub struct Shelf {
    pub title: String,
    pub layout: Layout,
    pub items: Vec<Item>,
    /// All of them, where these are only some.
    pub more: Option<PageLink>,
    pub rest: Option<Rest>,
    pub follow: Follow,
}

impl Shelf {
    pub fn of_tracks(title: &str, tracks: Vec<Arc<SavedTrack>>, follow: Follow) -> Self {
        let item = |track| Item::Track(track, Shape::Square);
        Self {
            title: title.into(),
            items: tracks.into_iter().map(item).collect(),
            follow,
            ..Self::default()
        }
    }

    pub fn of_cards(title: &str, layout: Layout, cards: Vec<Card>) -> Self {
        Self {
            title: title.into(),
            layout,
            items: cards.into_iter().map(Item::Card).collect(),
            ..Self::default()
        }
    }

    /// More of the list is known now, and it goes on there.
    pub fn go_on(&mut self, items: Vec<Item>, rest: Option<Rest>) {
        self.items.extend(items);
        self.follow.advance(rest.as_ref());
        self.rest = rest;
    }

    pub fn tracks(&self) -> impl Iterator<Item = &Arc<SavedTrack>> {
        self.items.iter().filter_map(|item| match item {
            Item::Track(track, _) => Some(track),
            Item::Card(_) => None,
        })
    }
}

/// An artist, an album, a podcast or anything else that is made of shelves.
#[derive(Debug, Default, PartialEq)]
pub struct Page {
    /// Without one, the page is only a list.
    pub link: Option<PageLink>,
    pub title: String,
    /// Such as the year of an album or the audience of an artist.
    pub subtitle: String,
    pub about: String,
    pub picture: Option<(String, Shape)>,
    /// A small one for lists, if the large one has another shape.
    pub icon: Option<String>,
    /// Who made it, word by word. Names can have pages.
    pub by: Vec<(String, Option<Link>)>,
    pub shelves: Vec<Shelf>,
    /// What all tracks of the page have in common. Their rows leave it out.
    pub common: Arc<SavedTrack>,
}

/// A user playlist stored locally (no account required).
#[derive(Debug, Serialize, Deserialize)]
pub struct Playlist {
    pub id: u64,
    pub name: String,
    pub tracks: Vec<Arc<SavedTrack>>,
}

/// What a search has found, by the tabs that show it.
#[derive(Debug, Default)]
pub struct SearchResults {
    pub tracks: Vec<Arc<SavedTrack>>,
    /// What YouTube has for the query besides music.
    pub videos: Vec<Arc<SavedTrack>>,
    pub artists: Vec<Shelf>,
    pub albums: Vec<Shelf>,
    pub podcasts: Vec<Shelf>,
    /// Why the songs are not from YouTube, if so.
    pub without_youtube: Option<anyhow::Error>,
}

/// How long an episode goes on, in seconds. The service also only counts whole
/// minutes when it says how long all of it is.
pub fn time_left(seconds: u32) -> String {
    let minutes = (seconds / 60).max(1);
    match (minutes / 60, minutes % 60) {
        (0, 1) => "resta 1 min".into(),
        (0, minutes) => format!("restam {minutes} min"),
        (hours, 0) => format!("restam {hours} h"),
        (hours, minutes) => format!("restam {hours} h {minutes} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rest_of_an_episode_is_told_in_minutes() {
        for (seconds, label) in [
            (5, "resta 1 min"),
            (119, "resta 1 min"),
            (120, "restam 2 min"),
            (3659, "restam 1 h"),
            (3660, "restam 1 h 1 min"),
            (8000, "restam 2 h 13 min"),
        ] {
            assert_eq!(time_left(seconds), label);
        }
    }

    #[test]
    fn long_recordings_count_their_hours() {
        for (seconds, label) in [
            (0, "0:00"),
            (75, "1:15"),
            (3599, "59:59"),
            (3600, "1:00:00"),
            (36_061, "10:01:01"),
        ] {
            assert_eq!(clock(seconds), label);
        }
    }
}
