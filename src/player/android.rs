//! Audio output through Oboe, Google's library for AAudio and OpenSL ES.

use crate::audio::Frame;
use anyhow::Result;
use oboe::{
    AudioOutputCallback, AudioOutputStreamSafe, AudioStream, AudioStreamAsync, AudioStreamBuilder,
    ContentType, DataCallbackResult, Error, Output, PerformanceMode, SharingMode, Stereo, Usage,
};

/// There is always a speaker.
pub fn check() -> Result<()> {
    Ok(())
}

/// The rate to decode audio of another rate to. Phones convert the two usual
/// ones well by themselves, where the speaker needs it.
pub fn rate(audio: u32) -> u32 {
    match audio {
        44_100 => 44_100,
        _ => 48_000,
    }
}

pub struct Callback<R, L> {
    render: R,
    lost: L,
}

impl<R, L> AudioOutputCallback for Callback<R, L>
where
    R: FnMut(&mut [Frame]) + Send + 'static,
    L: Fn() + Send + 'static,
{
    type FrameType = (f32, Stereo);

    fn on_error_after_close(&mut self, _: &mut dyn AudioOutputStreamSafe, error: Error) {
        log::warn!("Oboe closed the stream: {error:?}");
        (self.lost)();
    }

    fn on_audio_ready(
        &mut self,
        _: &mut dyn AudioOutputStreamSafe,
        frames: &mut [(f32, f32)],
    ) -> DataCallbackResult {
        // SAFETY: Oboe made this slice from a buffer of alternating samples,
        // which is what a slice of arrays is. Both have the same size.
        let frames =
            unsafe { std::slice::from_raw_parts_mut(frames.as_mut_ptr().cast(), frames.len()) };
        (self.render)(frames);
        DataCallbackResult::Continue
    }
}

/// Start to play what `render` returns. `lost` tells that the output is gone,
/// such as during a call.
pub fn open<R, L>(rate: u32, render: R, lost: L) -> Result<AudioStreamAsync<Output, Callback<R, L>>>
where
    R: FnMut(&mut [Frame]) + Send + 'static,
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
