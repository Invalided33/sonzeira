//! Verify the same match, fetch and decode paths used during playback.
//!
//! `cargo run --example youtube` tries up to three Deezer chart songs.
//! `cargo run --example youtube -- --network` tells how YouTube treats this
//! network over TCP and over HTTP/3.
//! `cargo run --release --example youtube -- --tunnel` checks whether
//! YouTube still answers through the tunnel, and accepts songs there. It
//! registers a temporary Cloudflare WARP device, which accepts
//! <https://www.cloudflare.com/application/terms/>, and deletes it at the end.
//! To inspect the recording selected independently of playback restrictions:
//! `cargo run --example youtube -- --match-only "The Weeknd" "Blinding Lights" 202`

#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]

use anyhow::{Context, ensure};
use esound_rs::audio::Audio;
use esound_rs::deezer::Deezer;
use esound_rs::models::SavedTrack;
use esound_rs::source::{GrowingBuffer, YouTubeSource};
use esound_rs::youtube::{Innertube, SearchKind};
use esound_rs::{http, tunnel};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("esound_rs=info"))
        .init();
    let http = http::client()?;
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    match args.as_slice() {
        [] => {}
        ["--network"] => return check_network(http).await,
        ["--tunnel"] => {
            let profile = Arc::new(tunnel::register_warp(&http).await?);
            let result = check_tunnel(&http, Arc::clone(&profile)).await;
            tunnel::unregister_warp(&http, &profile)
                .await
                .context("delete the temporary WARP device")?;
            println!("Deleted the temporary WARP device");
            return result;
        }
        ["--match-only", artist, title, seconds] => {
            let id = Innertube::new(http)
                .match_track(artist, title, seconds.parse()?)
                .await?;
            println!("{artist} — {title} → {id}");
            return Ok(());
        }
        _ => anyhow::bail!("expected --network, --tunnel or --match-only ARTIST TITLE SECONDS"),
    }

    let chart = Deezer::new(http.clone()).chart_tracks().await?;
    let yt = YouTubeSource::new(http.clone())?;
    let mut last_error = None;
    for track in chart.iter().take(3) {
        match check_stream(&yt, track).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                eprintln!("Stream check failed: {e:#}");
                last_error = Some(e);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Deezer chart returned no tracks")))
}

/// Requests made together need separate connections, and each one is judged.
async fn check_network(http: reqwest::Client) -> anyhow::Result<()> {
    let routes = [
        ("TCP", Innertube::new(http.clone())),
        ("HTTP/3", Innertube::over_http3(http)?),
    ];
    for (name, yt) in routes {
        let requests = (0..8).map(|_| yt.audio_stream("J7p4bzqLvCw"));
        let results = futures::future::join_all(requests).await;
        let accepted = results.iter().filter(|r| r.is_ok()).count();
        let reason = results.into_iter().find_map(|r| r.err());
        println!(
            "{name}: {accepted} of 8 accepted{}",
            reason.map_or(String::new(), |e| format!(" ({e:#})"))
        );
    }
    Ok(())
}

async fn check_tunnel(http: &reqwest::Client, profile: Arc<tunnel::Profile>) -> anyhow::Result<()> {
    let route = tunnel::Tunnel::open(&profile).await?;
    let direct = Innertube::new(http.clone());
    let tunnelled = Innertube::new(route.client(http::builder()?)?);
    let chart = Deezer::new(http.clone()).chart_tracks().await?;
    let mut failed = 0;
    for track in chart.iter().take(5) {
        let id = direct
            .match_track(&track.artist, &track.title, track.duration)
            .await?;
        let mut line = format!("{} — {}", track.artist, track.title);
        for (route, yt) in [("direct", &direct), ("tunnel", &tunnelled)] {
            let started = Instant::now();
            let result = yt.audio_stream(&id).await;
            failed += usize::from(route == "tunnel" && result.is_err());
            line += &match result {
                Ok(stream) => format!(" | {route}: {} {:?}", stream.bitrate, started.elapsed()),
                Err(e) => format!(" | {route}: {e}"),
            };
        }
        println!("{line}");
    }
    ensure!(failed == 0, "{failed} songs refused through the tunnel");

    let track = chart.first().context("empty chart")?;
    let query = format!("{} {}", track.artist, track.title);
    let songs = tunnelled.find(&query, SearchKind::Songs).await?;
    let radio = tunnelled.following(songs.first().context("no song")?, None);
    let (radio, shows) = (radio.await?.len(), tunnelled.shows().await?.items.len());
    println!(
        "tunnel: {} songs found, {radio} in the radio of the first one, {shows} podcasts",
        songs.len()
    );
    drop(route);

    // Now the way the app does it, including a jump close to the end.
    let yt = YouTubeSource::new(http.clone())?;
    yt.set_tunnel(Some(profile));
    check_stream(&yt, track).await
}

async fn check_stream(yt: &YouTubeSource, track: &SavedTrack) -> anyhow::Result<()> {
    let started = Instant::now();
    let stream = yt.resolve_stream(track).await?;
    println!(
        "{} — {}: {} at {} b/s, resolved in {:?}",
        track.artist,
        track.title,
        stream.codec,
        stream.bitrate,
        started.elapsed()
    );
    let total = stream.content_length as usize;
    let started = Instant::now();
    let buffer = GrowingBuffer::with_capacity(total);
    yt.fetch(stream, &buffer).await?;
    println!("Received {total} bytes in {:?}", started.elapsed());
    for position in [
        Duration::ZERO,
        Duration::from_secs(track.duration.into()) * 9 / 10,
    ] {
        let mut audio = Audio::open_at(buffer.reader(), position, |rate| rate)?;
        let mut decoded = 0;
        while decoded < audio.rate() as usize {
            let frames = audio.read().context("less than a second of audio")?;
            let finite = frames.as_flattened().iter().all(|s| s.is_finite());
            ensure!(finite, "damaged audio at {position:?}");
            decoded += frames.len();
        }
        println!("Decoded a second at {} Hz from {position:?}", audio.rate());
    }
    Ok(())
}
