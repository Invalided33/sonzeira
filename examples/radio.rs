//! Print the YouTube Music "Up next" queue. Defaults to Blinding Lights.
//! Run with `cargo run --example radio -- J7p4bzqLvCw`.
use esound_rs::http;
use esound_rs::youtube::Innertube;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let seed = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "J7p4bzqLvCw".into());
    let radio = Innertube::new(http::client()?)
        .recommendations(&seed)
        .await?;
    println!("{} recommendations for {seed}", radio.len());
    for track in radio.iter().take(5) {
        println!(
            "{} / {} ({} s, {})",
            track.title, track.artist, track.duration_secs, track.video_id
        );
    }
    Ok(())
}
