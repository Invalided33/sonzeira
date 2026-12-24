//! Deezer public-API client (catalog metadata only).
//!
//! Search, artists, albums, charts and editorial listings. Audio never comes
//! from Deezer.
//!
//! Base URL: `https://api.deezer.com`

use crate::models::*;
use anyhow::{Context, Result};

pub const BASE: &str = "https://api.deezer.com";

/// Deezer sometimes labels a live recording only on its album. Keep the
/// original spelling of the base title for matching another catalog entry.
fn live_base(title: &str) -> Option<&str> {
    let lower = title.to_ascii_lowercase();
    for marker in ["ao vivo", "en vivo", "live", "unplugged"] {
        for (i, _) in lower.match_indices(marker) {
            let before = &title[..i];
            let after = &lower[i + marker.len()..];
            if before.ends_with(char::is_alphanumeric) || after.starts_with(char::is_alphanumeric) {
                continue;
            }
            // Avoid interpreting a song like "Live Forever" as a version.
            if marker == "live"
                && i == 0
                && !after.is_empty()
                && ![" at ", " from ", " in ", " on "]
                    .iter()
                    .any(|s| after.starts_with(s))
            {
                continue;
            }
            return Some(before.trim_end_matches([' ', '(', '[', '-', '–', '—']));
        }
    }
    None
}

fn live_track_base(track: &SavedTrack) -> Option<&str> {
    live_base(&track.title).or_else(|| live_base(&track.album).map(|_| track.title.as_str()))
}

/// Swap only alternate recordings of the same song. Moving every concert
/// to the bottom of search would bury exact matches behind unrelated hits.
fn prefer_studio_versions(tracks: &mut [SavedTrack], query: &str) {
    if live_base(query).is_some() {
        return;
    }
    for i in 0..tracks.len() {
        let Some(base) = live_track_base(&tracks[i]) else {
            continue;
        };
        let same_song = |other: &SavedTrack| {
            other.artist_id == tracks[i].artist_id
                && other.artist == tracks[i].artist
                && other.title.eq_ignore_ascii_case(base)
                && live_track_base(other).is_none()
        };
        if let Some(offset) = tracks[i + 1..].iter().position(same_song) {
            tracks.swap(i, i + 1 + offset);
        }
    }
}

/// Thin wrapper around a shared [`reqwest::Client`].
#[derive(Clone)]
pub struct Deezer {
    http: reqwest::Client,
}

impl Deezer {
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let url = format!("{BASE}{path}");
        let resp = self
            .http
            .get(&url)
            .timeout(std::time::Duration::from_secs(25))
            .query(query)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?
            .error_for_status()?;
        let val = resp
            .json::<T>()
            .await
            .with_context(|| format!("decode {url}"))?;
        Ok(val)
    }

    /// Unified search: tracks + albums + artists for a query string.
    pub async fn search(&self, query: &str) -> Result<SearchResults> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(SearchResults::default());
        }
        // Three lightweight parallel calls, one for each search tab.
        // Bind the query slices so they outlive the joined futures.
        let tq = [("q", q), ("limit", "40")];
        let aq = [("q", q), ("limit", "24")];
        let rq = [("q", q), ("limit", "24")];
        let (tracks, albums, artists) = tokio::join!(
            self.get_json::<DzList<DzTrack>>("/search/track", &tq),
            self.get_json::<DzList<DzAlbum>>("/search/album", &aq),
            self.get_json::<DzList<DzArtist>>("/search/artist", &rq),
        );

        // One missing list is no reason to hide the others.
        if albums.is_err() && artists.is_err() {
            tracks.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        }
        let mut tracks: Vec<_> = tracks
            .map(|l| l.data.into_iter().map(SavedTrack::from).collect())
            .unwrap_or_default();
        prefer_studio_versions(&mut tracks, q);
        Ok(SearchResults {
            tracks,
            albums: albums
                .map(|l| l.data.into_iter().map(AlbumCard::from).collect())
                .unwrap_or_default(),
            videos: Vec::new(),
            artists: artists
                .map(|l| l.data.into_iter().map(ArtistCard::from).collect())
                .unwrap_or_default(),
        })
    }

    /// Top chart tracks (the "home / trending" feed).
    pub async fn chart_tracks(&self) -> Result<Vec<SavedTrack>> {
        let chart: DzChart = self.get_json("/chart", &[("limit", "50")]).await?;
        let mut tracks: Vec<_> = chart
            .tracks
            .data
            .into_iter()
            .map(SavedTrack::from)
            .collect();
        // The home feed is unnumbered. Preserve chart order within each
        // group and keep every track accessible, including live releases.
        tracks.sort_by_cached_key(|track| live_track_base(track).is_some());
        Ok(tracks)
    }

    /// Top chart albums.
    pub async fn chart_albums(&self) -> Result<Vec<AlbumCard>> {
        let chart: DzChart = self.get_json("/chart", &[("limit", "24")]).await?;
        Ok(chart.albums.data.into_iter().map(AlbumCard::from).collect())
    }

    /// Editorial "new releases" albums, falling back to chart albums (the
    /// editorial endpoint is often empty for anonymous callers).
    pub async fn new_releases(&self) -> Result<Vec<AlbumCard>> {
        let list: DzList<DzAlbum> = self
            .get_json("/editorial/0/releases", &[("limit", "24")])
            .await
            .unwrap_or_default();
        if !list.data.is_empty() {
            return Ok(list.data.into_iter().map(AlbumCard::from).collect());
        }
        // Fallback: top chart albums.
        self.chart_albums().await
    }

    /// Full album with its track list.
    pub async fn album(&self, id: u64) -> Result<AlbumDetail> {
        let a: DzAlbum = self.get_json(&format!("/album/{id}"), &[]).await?;
        let card = AlbumCard::from(a.clone());
        let tracks = a
            .tracks
            .unwrap_or_default()
            .data
            .into_iter()
            .map(|mut t| {
                // Album sub-tracks omit the album block; backfill it.
                if t.album.is_none() {
                    t.album = Some(DzAlbum {
                        id: a.id,
                        title: a.title.clone(),
                        cover_medium: a.cover_medium.clone(),
                        cover_big: a.cover_big.clone(),
                        cover: a.cover.clone(),
                        ..Default::default()
                    });
                }
                SavedTrack::from(t)
            })
            .collect();
        Ok(AlbumDetail {
            card,
            release_date: a.release_date,
            tracks,
        })
    }

    /// An artist's top tracks.
    pub async fn artist_top(&self, id: u64) -> Result<Vec<SavedTrack>> {
        let list: DzList<DzTrack> = self
            .get_json(&format!("/artist/{id}/top"), &[("limit", "50")])
            .await?;
        let mut tracks: Vec<_> = list.data.into_iter().map(SavedTrack::from).collect();
        prefer_studio_versions(&mut tracks, "");
        Ok(tracks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: u64, artist: &str, title: &str) -> SavedTrack {
        DzTrack {
            id,
            title: title.into(),
            artist: Some(DzArtist {
                name: artist.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
        .into()
    }

    #[test]
    fn search_promotes_only_the_same_song_and_respects_explicit_live_queries() {
        let mut tracks = [
            track(1, "Artista", "Canção (Ao Vivo)"),
            track(2, "Outro", "Canção"),
            track(3, "Artista", "Outra faixa"),
            track(4, "Artista", "Canção"),
        ];
        prefer_studio_versions(&mut tracks, "canção ao vivo");
        assert_eq!(tracks[0].id, 1);
        prefer_studio_versions(&mut tracks, "canção");
        assert_eq!(tracks.map(|t| t.id), [4, 2, 3, 1]);
    }

    #[test]
    fn recognizes_live_album_and_word_boundaries() {
        let mut track = track(1, "Pearl Jam", "Alive");
        assert!(live_track_base(&track).is_none());
        assert!(live_base("Live Forever").is_none());
        track.album = "Live at Wembley".into();
        assert_eq!(live_track_base(&track), Some("Alive"));
        assert_eq!(
            live_base("Céu Azul Ao Vivo - Chegou Quem Faltava"),
            Some("Céu Azul")
        );
    }
}
