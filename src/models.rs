//! Core data models.
//!
//! The network structs map the JSON of the public Deezer API. The app turns every
//! song, from Deezer or YouTube, into a [`SavedTrack`]. The player, the library,
//! playlists and downloads use only that, so nothing on disk depends on a live
//! API.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Deezer network shapes (public API: https://api.deezer.com)
// ---------------------------------------------------------------------------

/// A paged list wrapper (`{ "data": [...], "total": n, "next": url }`).
#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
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
#[derive(Debug, Clone, Default, Deserialize)]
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

/// A fully self-describing track. Everything needed to show it in a list and
/// to resolve + play its audio is captured here, so the library/playlists work
/// offline and never need a second API round-trip.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    pub duration: u32,
    pub explicit: bool,
    /// When the audio has been downloaded, the absolute local path.
    #[serde(default)]
    pub local_path: Option<String>,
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
            youtube_id: None,
            duration: t.duration,
            explicit: t.explicit_lyrics,
            local_path: None,
        }
    }
}

impl SavedTrack {
    /// `m:ss` duration label.
    pub fn duration_label(&self) -> String {
        let m = self.duration / 60;
        let s = self.duration % 60;
        format!("{m}:{s:02}")
    }

    /// The same artwork at the size of a phone screen. The catalog and
    /// YouTube Music both name the size in the link. Few videos lack it.
    pub fn large_cover(&self) -> Option<String> {
        let url = self.cover.as_deref()?;
        if let Some(rest) = url.strip_prefix("https://i.ytimg.com/vi/") {
            let (video, _) = rest.split_once('/')?;
            return Some(format!("https://i.ytimg.com/vi/{video}/maxresdefault.jpg"));
        }
        if let Some((base, _)) = url.rsplit_once("=w") {
            return Some(format!("{base}=w1000-h1000-l90-rj"));
        }
        let (base, file) = url.rsplit_once('/')?;
        let (size, format) = file.split_once('-')?;
        let (width, height) = size.split_once('x')?;
        let is_size = width == height && width.parse::<u32>().is_ok();
        is_size.then(|| format!("{base}/1000x1000-{format}"))
    }

    pub fn is_downloaded(&self) -> bool {
        self.local_path
            .as_ref()
            .map(|p| std::path::Path::new(p).exists())
            .unwrap_or(false)
    }
}

/// Lightweight album card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumCard {
    pub id: u64,
    pub title: String,
    pub artist: String,
    pub cover: Option<String>,
}

impl From<DzAlbum> for AlbumCard {
    fn from(a: DzAlbum) -> Self {
        AlbumCard {
            id: a.id,
            title: a.title,
            artist: a.artist.map(|x| x.name).unwrap_or_default(),
            cover: a
                .cover_medium
                .or(a.cover_big)
                .or(a.cover)
                .filter(|s| !s.is_empty()),
        }
    }
}

/// Lightweight artist card.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistCard {
    pub id: u64,
    pub name: String,
    pub picture: Option<String>,
}

impl From<DzArtist> for ArtistCard {
    fn from(a: DzArtist) -> Self {
        ArtistCard {
            id: a.id,
            name: a.name,
            picture: a
                .picture_medium
                .or(a.picture_big)
                .or(a.picture)
                .filter(|s| !s.is_empty()),
        }
    }
}

/// A user playlist stored locally (no account required).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playlist {
    pub id: u64,
    pub name: String,
    pub tracks: Vec<SavedTrack>,
}

/// Aggregated results of a search.
#[derive(Debug, Clone, Default)]
pub struct SearchResults {
    pub tracks: Vec<SavedTrack>,
    /// What YouTube has for the query besides music.
    pub videos: Vec<SavedTrack>,
    pub albums: Vec<AlbumCard>,
    pub artists: Vec<ArtistCard>,
}

/// Album detail (header + track list).
#[derive(Debug, Clone)]
pub struct AlbumDetail {
    pub card: AlbumCard,
    pub release_date: Option<String>,
    pub tracks: Vec<SavedTrack>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artwork_links_can_ask_for_a_larger_size() {
        let large = |cover: &str| {
            SavedTrack {
                cover: Some(cover.into()),
                ..DzTrack::default().into()
            }
            .large_cover()
        };
        assert_eq!(
            large("https://cdn-images.dzcdn.net/images/cover/ab12/250x250-000000-80-0-0.jpg"),
            Some(
                "https://cdn-images.dzcdn.net/images/cover/ab12/1000x1000-000000-80-0-0.jpg".into()
            )
        );
        assert_eq!(
            large("https://yt3.googleusercontent.com/R_c=jQ-w=w302-h302-l90-rj"),
            Some("https://yt3.googleusercontent.com/R_c=jQ-w=w1000-h1000-l90-rj".into())
        );
        assert_eq!(
            large("https://i.ytimg.com/vi/fHI8X4OXluQ/hqdefault.jpg?sqp=-oa&rs=AM"),
            Some("https://i.ytimg.com/vi/fHI8X4OXluQ/maxresdefault.jpg".into())
        );
        assert_eq!(large("https://api.deezer.com/album/1/image"), None);
    }
}
