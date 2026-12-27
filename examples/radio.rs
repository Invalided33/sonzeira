//! Print the YouTube Music "Up next" queue. Defaults to Blinding Lights.
//! Run with `cargo run --example radio -- J7p4bzqLvCw`.

#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]

use esound_rs::http;
use esound_rs::models::clock;
use esound_rs::youtube::Innertube;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let seed = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "J7p4bzqLvCw".into());
    let radio = Innertube::new(http::client()?)
        .following(&seed, None)
        .await?;
    println!("{} recommendations for {seed}", radio.len());
    for track in radio.iter().take(5) {
        println!(
            "{} / {} ({}, {})",
            track.title,
            track.artist,
            clock(track.duration),
            track.youtube_id.as_deref().unwrap_or_default()
        );
    }
    Ok(())
}
