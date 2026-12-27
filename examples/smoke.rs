//! End-to-end smoke test of the music data layer (no GUI).
//!
//! Run with: `cargo run --example smoke`
//! Exercises the real services used by the app: the start page, search, and the
//! pages of an album, an artist and a podcast. Streaming availability is tested
//! separately in youtube.rs.
//!
//! `cargo run --example smoke -- "amor a 3"` prints what the app lists for a
//! search, with the album of released songs and the id of each video.

#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]

use esound_rs::deezer::Deezer;
use esound_rs::models::{Item, Link, Shelf, clock};
use esound_rs::search::search;
use esound_rs::youtube::Innertube;
use std::time::Instant;

fn list(shelves: &[Shelf]) {
    for shelf in shelves {
        let more = if shelf.more.is_some() || shelf.rest.is_some() {
            " and more"
        } else {
            ""
        };
        let count = shelf.items.len();
        println!("-- {}: {count}{more}, {:?}", shelf.title, shelf.follow);
        for item in shelf.items.iter().take(5) {
            match item {
                Item::Track(t, _) => println!(
                    "{:>8} {:?} {} / {} [{}] {}",
                    clock(t.duration),
                    t.kind,
                    t.title,
                    t.artist,
                    t.album,
                    t.note
                ),
                Item::Card(card) => println!("         {} / {}", card.title, card.subtitle),
            }
        }
    }
}

/// The page behind the first entry that has one.
fn first_page(shelves: &[Shelf]) -> Option<&esound_rs::models::PageLink> {
    let items = shelves.iter().flat_map(|shelf| &shelf.items);
    items.into_iter().find_map(|item| match item {
        Item::Card(card) => match &card.link {
            Link::Page(link) => Some(link),
            _ => None,
        },
        Item::Track(..) => None,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let http = esound_rs::http::client()?;
    let dz = Deezer::new(http.clone());
    let yt = Innertube::new(http);
    let queries: Vec<_> = std::env::args().skip(1).collect();
    for query in &queries {
        let started = Instant::now();
        let found = search(&dz, &yt, query).await?;
        println!("== {query}: {:.1?}", started.elapsed());
        for (name, tracks) in [("music", found.tracks), ("other videos", found.videos)] {
            println!("-- {name}: {}", tracks.len());
            for (i, track) in tracks.iter().enumerate() {
                println!(
                    "{:3} {:>7} {} / {} [{}] {}",
                    i + 1,
                    clock(track.duration),
                    track.title,
                    track.artist,
                    track.album,
                    track.youtube_id.as_deref().unwrap_or_default()
                );
            }
        }
        for shelves in [&found.artists, &found.albums, &found.podcasts] {
            list(shelves);
        }
    }
    if !queries.is_empty() {
        return Ok(());
    }

    println!("== chart ==");
    let chart = dz.chart_tracks().await?;
    println!("chart tracks: {}", chart.len());
    for t in chart.iter().take(3) {
        println!("  {} — {} [{}]", t.title, t.artist, clock(t.duration));
    }

    println!("== search 'daft punk' ==");
    let res = search(&dz, &yt, "daft punk").await?;
    println!("tracks={} videos={}", res.tracks.len(), res.videos.len());
    for (name, shelves) in [
        ("artist", &res.artists),
        ("album", &res.albums),
        ("podcast", &res.podcasts),
    ] {
        let Some(link) = first_page(shelves) else {
            println!("== no {name} ==");
            continue;
        };
        let started = Instant::now();
        let page = yt.page(link).await?;
        let took = started.elapsed();
        println!(
            "== {name}: {} / {} ({took:.1?}) ==",
            page.title, page.subtitle
        );
        list(&page.shelves);
    }

    println!("== podcasts ==");
    list(&[yt.shows().await?]);

    println!("== new releases ==");
    let releases = dz.new_releases().await?;
    println!("new releases: {}", releases.len());

    println!("OK");
    Ok(())
}
