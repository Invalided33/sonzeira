//! Audio output through cpal, for Windows, macOS and Linux.

use crate::audio::Frame;
use anyhow::{Context, Result, bail, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Device, ErrorKind, FromSample, SampleFormat, SizedSample, Stream};
use cpal::{StreamConfig, SupportedBufferSize, SupportedStreamConfig};
use std::time::Duration;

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

/// Some systems have a default that is too short to play without gaps, or wake
/// the app up more often than necessary.
fn buffer(config: &SupportedStreamConfig) -> BufferSize {
    let frames = config.sample_rate() * 45 / 1000;
    BufferSize::Fixed(match *config.buffer_size() {
        // Windows takes any size, and only tells the one of its own here.
        SupportedBufferSize::Range { min, max } if !cfg!(windows) => frames.max(min).min(max),
        _ => frames,
    })
}

/// Start to play what `render` returns. It also learns how much is still to be
/// heard of what it returned before. `lost` tells that the output is gone, or
/// that the user has chosen another device.
pub fn open(
    rate: u32,
    mut render: impl FnMut(&mut [Frame], Duration) + Send + 'static,
    lost: impl Fn() + Send + 'static,
) -> Result<Stream> {
    let device = device()?;
    let supported = config(&device, rate)?;
    ensure!(supported.sample_rate() == rate, "no output at {rate} Hz");
    let (format, mut config) = (supported.sample_format(), supported.config());
    config.buffer_size = buffer(&supported);
    let stream = match (format, config.channels) {
        // By far the most common one takes the frames as they are.
        (SampleFormat::F32, 2) => {
            let render = move |out: &mut [f32], held| render(out.as_chunks_mut().0, held);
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
    config: StreamConfig,
    mut render: impl FnMut(&mut [T], Duration) + Send + 'static,
    lost: impl Fn() + Send + 'static,
) -> Result<Stream> {
    let stream = device.build_output_stream(
        config,
        move |out, info| {
            let time = info.timestamp();
            render(out, time.playback.duration_since(time.callback));
        },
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
    mut render: impl FnMut(&mut [Frame], Duration),
) -> impl FnMut(&mut [T], Duration) {
    let channels = usize::from(config.channels);
    let mut frames = Vec::new();
    move |out, held| {
        frames.resize(out.len() / channels, [0.0; 2]);
        render(&mut frames, held);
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
