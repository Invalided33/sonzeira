//! Audio output through Oboe, Google's library for AAudio and OpenSL ES.

use crate::audio::Frame;
use anyhow::Result;
use oboe::{
    AudioOutputCallback, AudioOutputStreamSafe, AudioStream, AudioStreamAsync, AudioStreamBuilder,
    ContentType, DataCallbackResult, Error, Output, PerformanceMode, SharingMode, Stereo, Usage,
};
use std::time::Duration;

/// There is always a speaker.
pub fn check() -> Result<()> {
    Ok(())
}

/// The rate to decode audio of another rate to. The system takes all of these
/// and converts them where the speaker needs it.
pub fn rate(audio: u32) -> u32 {
    audio.clamp(8_000, 192_000)
}

pub struct Callback<R, L> {
    render: R,
    lost: L,
}

impl<R, L> AudioOutputCallback for Callback<R, L>
where
    R: FnMut(&mut [Frame], Duration) + Send + 'static,
    L: Fn() + Send + 'static,
{
    type FrameType = (f32, Stereo);

    fn on_error_after_close(&mut self, _: &mut dyn AudioOutputStreamSafe, error: Error) {
        log::warn!("Oboe closed the stream: {error:?}");
        (self.lost)();
    }

    fn on_audio_ready(
        &mut self,
        stream: &mut dyn AudioOutputStreamSafe,
        frames: &mut [(f32, f32)],
    ) -> DataCallbackResult {
        // The app's side of the buffer, when full. The system plays what it has
        // taken from there even without the stream.
        let held = f64::from(stream.get_buffer_size_in_frames().max(0));
        let held = Duration::from_secs_f64(held / f64::from(stream.get_sample_rate().max(1)));
        // SAFETY: Oboe made this slice from a buffer of alternating samples,
        // which is what a slice of arrays is. Both have the same size.
        let frames =
            unsafe { std::slice::from_raw_parts_mut(frames.as_mut_ptr().cast(), frames.len()) };
        (self.render)(frames, held);
        DataCallbackResult::Continue
    }
}

/// Start to play what `render` returns. It also learns how much is still to be
/// heard of what it returned before. `lost` tells that the output is gone, such
/// as during a call.
pub fn open<R, L>(rate: u32, render: R, lost: L) -> Result<AudioStreamAsync<Output, Callback<R, L>>>
where
    R: FnMut(&mut [Frame], Duration) + Send + 'static,
    L: Fn() + Send + 'static,
{
    let mut stream = AudioStreamBuilder::default()
        .set_usage(Usage::Media)
        .set_content_type(ContentType::Music)
        .set_performance_mode(PerformanceMode::None)
        .set_sharing_mode(SharingMode::Shared)
        .set_format::<f32>()
        .set_channel_count::<Stereo>()
        .set_sample_rate(rate as i32)
        .set_callback(Callback { render, lost })
        .open_stream()?;
    stream.start()?;
    Ok(stream)
}
