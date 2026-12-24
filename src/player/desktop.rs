//! Audio output through cpal, for Windows, macOS and Linux.

use crate::audio::Frame;
use anyhow::{Context, Result, bail, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, ErrorKind, FromSample, SampleFormat, SizedSample, Stream};
use cpal::{StreamConfig, SupportedStreamConfig};

fn device() -> Result<Device> {
    let device = cpal::default_host().default_output_device();
    device.context("no audio device")
}

/// Whether there is anything to play on.
pub fn check() -> Result<()> {
    device().map(drop)
}

/// What the device takes at this rate or, failing that, at its own.
fn config(device: &Device, rate: u32) -> Result<SupportedStreamConfig> {
    let config = device
        .supported_output_configs()?
        .filter(|c| {
            use SampleFormat::{F32, I16, I32};
            matches!(c.sample_format(), F32 | I16 | I32)
                && (c.min_sample_rate()..=c.max_sample_rate()).contains(&rate)
        })
        .max_by(|a, b| a.cmp_default_heuristics(b));
    Ok(match config {
        Some(config) => config.with_sample_rate(rate),
        None => device.default_output_config()?,
    })
}

/// The rate to decode audio of another rate to.
pub fn rate(audio: u32) -> u32 {
    let config = device().and_then(|device| config(&device, audio));
    config.map_or(audio, |config| config.sample_rate())
}

/// Start to play what `render` returns. `lost` tells that the output is gone,
/// or that the user has chosen another device.
pub fn open(
    rate: u32,
    mut render: impl FnMut(&mut [Frame]) + Send + 'static,
    lost: impl Fn() + Send + 'static,
) -> Result<Stream> {
    let device = device()?;
    let config = config(&device, rate)?;
    ensure!(config.sample_rate() == rate, "no output at {rate} Hz");
    let (format, config) = (config.sample_format(), config.config());
    let stream = match (format, config.channels) {
        // By far the most common one takes the frames as they are.
        (SampleFormat::F32, 2) => {
            let render = move |out: &mut [f32]| render(out.as_chunks_mut().0);
            build(&device, config, render, lost)
        }
        (SampleFormat::F32, _) => build(&device, config, convert::<f32>(config, render), lost),
        (SampleFormat::I16, _) => build(&device, config, convert::<i16>(config, render), lost),
        (SampleFormat::I32, _) => build(&device, config, convert::<i32>(config, render), lost),
        _ => bail!("unknown output format {format}"),
    }?;
    stream.play()?;
    Ok(stream)
}

fn build<T: SizedSample>(
    device: &Device,
    mut config: StreamConfig,
    mut render: impl FnMut(&mut [T]) + Send + 'static,
    lost: impl Fn() + Send + 'static,
) -> Result<Stream> {
    // Some systems have a default that is too short to play without gaps, or
    // wake the app up more often than necessary. This is about 45 ms.
    config.buffer_size = BufferSize::Fixed(2048);
    let stream = device.build_output_stream(
        config,
        move |out, _| render(out),
        move |e| {
            log::warn!("audio output: {e}");
            use ErrorKind::{DeviceNotAvailable, StreamInvalidated};
            if matches!(e.kind(), DeviceNotAvailable | StreamInvalidated) {
                lost();
            }
        },
        None,
    )?;
    Ok(stream)
}

/// Fit stereo to another number of channels or kind of sample.
fn convert<T: SizedSample + FromSample<f32>>(
    config: StreamConfig,
    mut render: impl FnMut(&mut [Frame]),
) -> impl FnMut(&mut [T]) {
    let channels = usize::from(config.channels);
    let mut frames = Vec::new();
    move |out| {
        frames.resize(out.len() / channels, [0.0; 2]);
        render(&mut frames);
        for (out, &[left, right]) in out.chunks_exact_mut(channels).zip(&frames) {
            match out {
                [mono] => *mono = T::from_sample((left + right) / 2.0),
                [first, second, others @ ..] => {
                    *first = T::from_sample(left);
                    *second = T::from_sample(right);
                    others.fill(T::EQUILIBRIUM);
                }
                [] => {}
            }
        }
    }
}
