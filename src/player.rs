//! Audio playback engine.
//!
//! One `Player` struct, same public API, two backends:
//!
//! - **Desktop** (`target_os != "android"`): `rodio` + `cpal`. `cpal` opens
//!   the platform default audio device (CoreAudio / WASAPI / ALSA /
//!   PulseAudio) and `rodio` wires a sink around it.
//! - **Android**: `oboe` (Google's native C++ audio library) talks to
//!   AAudio / OpenSL ES. A separate worker decodes into a bounded PCM
//!   queue, so call interruptions can close and reopen the output without
//!   losing the track, blocking on the network or depending on the UI.
//!
//! The [`EsoundApp`](crate::app::EsoundApp) talks to `Player` through
//! `new / play_bytes / play_file / toggle_pause / pause / resume /
//! is_paused / stop / set_volume / position / seek / is_buffering /
//! is_empty / has_track`. All platform selection happens inside this module.

use crate::models::SavedTrack;
use std::time::Duration;

/// Pick the better total-duration between what the decoder reports and what
/// the catalog says.
///
/// The decoder's value is preferred when it's present and plausible
/// (≥ 10 s). For streams that haven't fully downloaded yet the WebM
/// demuxer can return `None` or a short stale duration. Falling back
/// to the Deezer-provided catalog `SavedTrack.duration` (always a
/// full-track figure in seconds) keeps the scrub bar honest in that
/// case.
fn pick_total(decoder: Option<Duration>, catalog_secs: u32) -> Option<Duration> {
    let catalog = if catalog_secs > 0 {
        Some(Duration::from_secs(catalog_secs as u64))
    } else {
        None
    };
    match decoder {
        Some(d) if d >= Duration::from_secs(10) => Some(d),
        _ => catalog,
    }
}

/// Convert the catalog's seconds-as-u32 into the `Option<Duration>` the
/// decoder expects as its duration hint. `0` means "unknown" and comes
/// back as `None`.
fn track_duration(track: &SavedTrack) -> Option<Duration> {
    if track.duration > 0 {
        Some(Duration::from_secs(track.duration as u64))
    } else {
        None
    }
}

// =========================================================================
// Desktop backend (rodio + cpal)
// =========================================================================

#[cfg(not(target_os = "android"))]
mod desktop {
    use super::*;
    use crate::opus_source::{open_audio, open_audio_at};
    use crate::source::GrowingBuffer;
    use anyhow::{Context, Result};
    use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player as Sink};
    use std::sync::{Arc, Mutex};

    /// The sink counts time from the start of its source, which after a seek
    /// is somewhere inside the track.
    #[derive(Default)]
    struct Timeline {
        version: u64,
        start: Duration,
        /// The decoder for the new position is not ready yet.
        seeking: bool,
    }

    pub struct Player {
        _device: MixerDeviceSink,
        sink: Arc<Sink>,
        timeline: Arc<Mutex<Timeline>>,
        buffer: Option<GrowingBuffer>,
        pub current: Option<SavedTrack>,
        pub volume: f32,
        pub total: Option<Duration>,
    }

    impl Player {
        pub fn new() -> Result<Self> {
            let device =
                DeviceSinkBuilder::open_default_sink().context("open default audio output")?;
            let sink = Sink::connect_new(device.mixer());
            let volume = 0.8;
            sink.set_volume(volume);
            Ok(Self {
                _device: device,
                sink: Arc::new(sink),
                timeline: Arc::default(),
                buffer: None,
                current: None,
                volume,
                total: None,
            })
        }

        /// Play a growing stream or a downloaded file using its detected format.
        pub fn play_source(&mut self, track: SavedTrack, buffer: GrowingBuffer) -> Result<()> {
            let source = open_audio(buffer.reader(), track_duration(&track))?;
            self.total = pick_total(source.total_duration(), track.duration);
            self.restart(Duration::ZERO, false);
            self.sink.append(source);
            self.buffer = Some(buffer);
            self.sink.set_volume(self.volume);
            self.sink.play();
            self.current = Some(track);
            Ok(())
        }

        /// Drop the current source, and any seek still in progress.
        fn restart(&self, start: Duration, seeking: bool) -> u64 {
            let mut timeline = self.timeline.lock().unwrap();
            self.sink.clear();
            *timeline = Timeline {
                version: timeline.version + 1,
                start,
                seeking,
            };
            timeline.version
        }

        pub fn play_file(&mut self, track: SavedTrack, path: &std::path::Path) -> Result<()> {
            let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
            self.play_source(track, GrowingBuffer::from_vec(bytes))
        }

        pub fn toggle_pause(&self) {
            if self.sink.is_paused() {
                self.sink.play();
            } else {
                self.sink.pause();
            }
        }
        pub fn pause(&self) {
            self.sink.pause();
        }
        pub fn resume(&self) {
            self.sink.play();
        }
        pub fn is_paused(&self) -> bool {
            self.sink.is_paused()
        }
        pub fn stop(&mut self) {
            self.restart(Duration::ZERO, false);
            self.buffer = None;
            self.current = None;
            self.total = None;
        }
        pub fn set_volume(&mut self, v: f32) {
            self.volume = v.clamp(0.0, 1.0);
            self.sink.set_volume(self.volume);
        }
        pub fn position(&self) -> Duration {
            let timeline = self.timeline.lock().unwrap();
            if timeline.seeking {
                timeline.start
            } else {
                timeline.start + self.sink.get_pos()
            }
        }
        /// The audio at the target may still have to be downloaded. Prepare
        /// it on another thread instead of blocking the UI.
        pub fn seek(&self, pos: Duration) {
            let Some(buffer) = self.buffer.clone() else {
                return;
            };
            // The sink may be waiting for audio at the old position. A newer
            // reader releases it.
            let reader = buffer.reader();
            let paused = self.sink.is_paused();
            let version = self.restart(pos, true);
            if !paused {
                self.sink.play();
            }
            let (sink, timeline) = (self.sink.clone(), self.timeline.clone());
            std::thread::spawn(move || {
                let source = open_audio_at(reader, pos);
                let mut timeline = timeline.lock().unwrap();
                if timeline.version != version {
                    return;
                }
                timeline.seeking = false;
                match source {
                    Ok(source) => sink.append(source),
                    Err(e) => buffer.fail(format!("seek to {pos:?}: {e:#}")),
                }
            });
        }
        /// The listener is waiting for audio.
        pub fn is_buffering(&self) -> bool {
            self.timeline.lock().unwrap().seeking
        }
        pub(crate) fn stream_failed(&self) -> bool {
            self.buffer.as_ref().is_some_and(GrowingBuffer::failed)
        }
        pub fn is_empty(&self) -> bool {
            !self.is_buffering() && self.sink.empty()
        }
        pub fn has_track(&self) -> bool {
            self.current.is_some()
        }
    }
}

// =========================================================================
// Android backend (Oboe, Android audio focus)
// =========================================================================

#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "android", test))]
mod focus;
#[cfg(any(target_os = "android", test))]
mod gain;

// =========================================================================
// Public re-export: the UI never knows which backend is in use.
// =========================================================================

#[cfg(target_os = "android")]
pub use android::{Player, PlayerRemote};
#[cfg(not(target_os = "android"))]
pub use desktop::Player;
