//! What the search page lists.
//!
//! Songs come from YouTube Music's catalog and from all of YouTube, because
//! many concerts, duets and medleys were only ever uploaded as videos. YouTube
//! Music then says what each of them is, see [`Innertube::describe`], so
//! nothing here has to guess from titles or lengths. Every result plays exactly
//! the recording it names. Artists, albums and podcasts are its own as well.
//!
//! Without an answer from there, Deezer has songs and albums.

use crate::deezer::Deezer;
use crate::language::say;
use crate::models::{Follow, Item, Kind, Layout, SavedTrack, SearchResults, Shelf, Text};
use crate::youtube::{Innertube, SearchKind};
use anyhow::Result;
use std::sync::Arc;

/// Fails only if neither service has an answer.
pub async fn search(dz: &Deezer, yt: &Innertube, query: &str) -> Result<SearchResults> {
    let list = |kind, title, layout| list(yt, query, kind, title, layout);
    let (found, artists, albums, shows, mut episodes) = tokio::join!(
        songs(dz, yt, query),
        list(SearchKind::Artists, "", Layout::Rows),
        list(SearchKind::Albums, "", Layout::Grid),
        list(SearchKind::Podcasts, say().podcasts, Layout::Sideways),
        list(SearchKind::Episodes, say().episodes, Layout::Rows),
    );
    let mut found = found?;
    found.artists = artists;
    if !albums.is_empty() {
        found.albums = albums;
    }
    // The videos can have other episodes than the list of them.
    let videos = std::mem::take(&mut found.podcasts);
    let mut videos = videos.into_iter().flat_map(|shelf| shelf.items).peekable();
    if episodes.is_empty() && videos.peek().is_some() {
        episodes.push(Shelf::of_tracks(say().episodes, Vec::new(), Follow::Radio));
    }
    if let Some(shelf) = episodes.last_mut() {
        let known = shelf.items.len();
        for item in videos {
            // The lists are short enough to look through them.
            let mut listed = shelf.items[..known].iter().filter_map(Item::track);
            if let Item::Track(track, _) = &item
                && listed.all(|other| other.id != track.id)
            {
                shelf.items.push(item);
            }
        }
    }
    found.podcasts = shows.into_iter().chain(episodes).collect();
    Ok(found)
}

/// One of the lists that YouTube Music has for a query. It is a choice, so what
/// is below an entry does not follow it.
async fn list(
    yt: &Innertube,
    query: &str,
    kind: SearchKind,
    title: &str,
    layout: Layout,
) -> Vec<Shelf> {
    let shelves = yt.list(query, kind).await.unwrap_or_else(|e| {
        log::warn!("YouTube Music's {kind:?}: {e:#}");
        Vec::new()
    });
    let shelf = |shelf| Shelf {
        title: title.into(),
        layout,
        follow: Follow::Radio,
        ..shelf
    };
    shelves.into_iter().map(shelf).collect()
}

async fn songs(dz: &Deezer, yt: &Innertube, query: &str) -> Result<SearchResults> {
    let mut results = SearchResults::default();
    match recordings(yt, query).await {
        Ok(found) => {
            let mut episodes = Vec::new();
            for track in found {
                let list = match track.kind {
                    Kind::Music => &mut results.tracks,
                    Kind::Video => &mut results.videos,
                    Kind::Episode => &mut episodes,
                };
                list.push(track);
            }
            results.podcasts = vec![Shelf::of_tracks("", episodes, Follow::Radio)];
            Ok(results)
        }
        Err(e) => {
            log::warn!("YouTube search: {e:#}");
            let found = dz.search(query).await?;
            Ok(SearchResults {
                without_youtube: Some(e),
                ..found
            })
        }
    }
}

/// What YouTube and YouTube Music play for a query, best match first.
async fn recordings(yt: &Innertube, query: &str) -> Result<Vec<Arc<SavedTrack>>> {
    let (songs, videos) = tokio::join!(
        yt.find(query, SearchKind::Songs),
        yt.find(query, SearchKind::Videos)
    );
    // One missing list is no reason to hide the other.
    let (songs, videos) = match (songs, videos) {
        (Err(e), Err(_)) => return Err(e),
        (songs, videos) => (songs.unwrap_or_default(), videos.unwrap_or_default()),
    };
    yt.describe(&take_turns(songs, videos)).await
}

/// Both lists have the best match first.
fn take_turns(songs: Vec<Text>, videos: Vec<Text>) -> Vec<Text> {
    let mut ids = Vec::with_capacity(songs.len() + videos.len());
    let mut add = |id| {
        // The lists are short enough to look through them.
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    let mut videos = videos.into_iter();
    for song in songs {
        add(song);
        if let Some(video) = videos.next() {
            add(video);
        }
    }
    videos.for_each(add);
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn songs_and_videos_take_turns_and_appear_once() {
        let ids = |text: &str| text.split(' ').map(Text::from).collect::<Vec<_>>();
        assert_eq!(take_turns(ids("a b"), ids("c a d e")), ids("a c b d e"));
        assert_eq!(take_turns(Vec::new(), ids("c a")), ids("c a"));
    }
}
