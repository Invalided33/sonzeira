//! What the search page lists.
//!
//! Songs come from YouTube Music's catalog and from all of YouTube, because
//! many concerts, duets and medleys were only ever uploaded as videos. YouTube
//! Music then says what each of them is, see [`Innertube::describe`], so
//! nothing here has to guess from titles or lengths. Every result plays exactly
//! the recording it names.
//!
//! Artists and albums come from Deezer, and also the songs if YouTube fails.

use crate::deezer::Deezer;
use crate::models::{SavedTrack, SearchResults};
use crate::youtube::{Innertube, SearchKind};
use anyhow::Result;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::timeout;

/// The catalog alone is a good answer too. Do not hold it back for longer.
const PATIENCE: Duration = Duration::from_secs(6);

/// Fails only if neither service has an answer.
pub async fn search(dz: &Deezer, yt: &Innertube, query: &str) -> Result<SearchResults> {
    let (catalog, found) = tokio::join!(dz.search(query), timeout(PATIENCE, recordings(yt, query)));
    let found = found.map_err(anyhow::Error::from).flatten();
    match (catalog, found) {
        (catalog, Ok((tracks, videos))) => Ok(SearchResults {
            tracks,
            videos,
            ..catalog.unwrap_or_else(|e| {
                log::warn!("catalog search: {e:#}");
                SearchResults::default()
            })
        }),
        (Ok(catalog), Err(e)) => {
            log::warn!("YouTube search: {e:#}");
            Ok(catalog)
        }
        (Err(e), Err(_)) => Err(e),
    }
}

/// The music for a query, and the videos that are something else.
async fn recordings(yt: &Innertube, query: &str) -> Result<(Vec<SavedTrack>, Vec<SavedTrack>)> {
    let (songs, videos) = tokio::join!(
        yt.find(query, SearchKind::Songs),
        yt.find(query, SearchKind::Videos)
    );
    // One missing list is no reason to hide the other.
    let (songs, videos) = match (songs, videos) {
        (Err(e), Err(_)) => return Err(e),
        (songs, videos) => (songs.unwrap_or_default(), videos.unwrap_or_default()),
    };
    let ids = take_turns(songs, videos);
    let (music, other): (Vec<_>, Vec<_>) = yt
        .describe(&ids)
        .await?
        .into_iter()
        .partition(|(is_music, _)| *is_music);
    let tracks = |found: Vec<(bool, _)>| found.into_iter().map(|(_, r)| SavedTrack::from(r));
    Ok((tracks(music).collect(), tracks(other).collect()))
}

/// Both lists have the best match first.
fn take_turns(songs: Vec<String>, videos: Vec<String>) -> Vec<String> {
    let mut videos = videos.into_iter();
    let mut ids = Vec::new();
    for song in songs {
        ids.push(song);
        ids.extend(videos.next());
    }
    ids.extend(videos);
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn songs_and_videos_take_turns_and_appear_once() {
        let ids = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(take_turns(ids("a b"), ids("c a d e")), ids("a c b d e"));
        assert_eq!(take_turns(Vec::new(), ids("c a")), ids("c a"));
    }
}
