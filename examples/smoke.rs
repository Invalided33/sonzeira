//! End-to-end smoke test of the music data layer (no GUI).
//!
//! Run with: `cargo run --example smoke`
//! Exercises the real services used by the app: chart, search and album
//! detail. Streaming availability is tested separately in youtube.rs.
//!
//! `cargo run --example smoke -- "amor a 3"` prints what the app lists for a
//! search, with the album of released songs and the id of each video.

use esound_rs::deezer::Deezer;
use esound_rs::search::search;
use esound_rs::youtube::Innertube;
use std::time::Instant;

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
                    track.duration_label(),
                    track.title,
                    track.artist,
                    track.album,
                    track.youtube_id.as_deref().unwrap_or_default()
                );
            }
        }
    }
    if !queries.is_empty() {
        return Ok(());
    }

    println!("== chart ==");
    let chart = dz.chart_tracks().await?;
    println!("chart tracks: {}", chart.len());
    for t in chart.iter().take(3) {
        println!("  {} — {} [{}]", t.title, t.artist, t.duration_label());
    }

    println!("== search 'daft punk' ==");
    let res = search(&dz, &yt, "daft punk").await?;
    println!(
        "tracks={} albums={} artists={}",
        res.tracks.len(),
        res.albums.len(),
        res.artists.len()
    );
    if let Some(t) = res.tracks.first() {
        println!("  first track: {} — {}", t.title, t.artist);
    }

    if let Some(a) = res.albums.first() {
        println!("== album detail: {} ==", a.title);
        let detail = dz.album(a.id).await?;
        println!(
            "  '{}' has {} tracks",
            detail.card.title,
            detail.tracks.len()
        );
    }

    println!("== new releases ==");
    let releases = dz.new_releases().await?;
    println!("new releases: {}", releases.len());

    println!("OK");
    Ok(())
}
