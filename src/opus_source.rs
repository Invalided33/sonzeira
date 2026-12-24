//! WebM/Opus playback and fallback audio decoding.
//!
//! The best audio YouTube offers without a Premium account is `itag=251`:
//! Opus peaking at ~160 kbps, 48 kHz, packed in a WebM container. Reaching
//! it has three moving parts:
//! 1. Pull the itag-251 direct URL from `streamingData.adaptiveFormats`
//!    (see `youtube.rs`).
//! 2. Fetch its bytes in ranges, following the listener (see `source.rs`).
//! 3. Demux the WebM and decode the Opus packets (this file).
//!
//! The demuxer is `symphonia-format-mkv` (pure-Rust, container only —
//! symphonia ships no Opus codec). The decoder is `libopus` compiled
//! by the vendored CMake project in `opus-head-sys`. Decode directly
//! to the float samples consumed by the audio sink.
//!
//! [`OpusWebmSource`] is a `rodio::Source` — an iterator of
//! interleaved `f32` samples at the Opus native rate (48 kHz) — so
//! the existing `UniformSourceIterator` + Oboe output pipeline
//! consumes it unchanged.

use crate::source::GrowingReader;
use anyhow::{Context, Result, anyhow};
use opus_head_sys as opus_sys;
use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};
use std::num::{NonZeroU16, NonZeroU32};
use std::os::raw::c_int;
use std::sync::Arc;
use std::time::Duration;
use symphonia::core::codecs::CODEC_TYPE_OPUS;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::default::formats::MkvReader;

/// Opus always decodes to 48 kHz regardless of the original track's
/// sample rate. RFC 6716 §2.1.1.
const OPUS_SAMPLE_RATE: u32 = 48_000;
/// An Opus packet can bundle frames totaling up to 120 ms.
const MAX_PACKET_SAMPLES_PER_CHANNEL: usize = 48_000 * 120 / 1000;
/// Each packet builds on the previous ones, so decode some earlier audio
/// after a seek. RFC 7845 §4.6 asks for at least 80 ms. The remaining error
/// halves with every 20 ms, which makes it inaudible here.
const PRE_ROLL: Duration = Duration::from_millis(200);

/// Detect WebM by its EBML signature. Old downloads and imported files
/// can have an extension that does not match the encoded format.
pub fn open_audio(
    mut reader: GrowingReader,
    duration_hint: Option<Duration>,
) -> Result<Box<dyn Source<Item = f32> + Send>> {
    use std::io::{Read, Seek};
    use symphonia::core::io::MediaSource;
    let mut header = [0; 10];
    reader
        .read_exact(&mut header)
        .context("read audio header")?;
    // Some local MP3 files begin with an empty ID3v2.4 tag.
    // Symphonia 0.5 reports "out of bounds" on that zero-length tag.
    // Preserve all other metadata and make seeks relative to the first frame.
    if &header == b"ID3\x04\0\0\0\0\0\0" {
        reader.start_here();
    } else {
        reader.rewind()?;
    }
    if header[..4] == [0x1a, 0x45, 0xdf, 0xa3] {
        return Ok(Box::new(OpusWebmSource::new(reader, duration_hint)?));
    }
    let mut builder = rodio::Decoder::builder();
    if let Some(len) = reader.byte_len() {
        builder = builder.with_byte_len(len);
    }
    Ok(Box::new(
        builder.with_data(reader).build().context("decode audio")?,
    ))
}

/// Playing time of an audio file. Reads the whole file.
pub(crate) fn file_duration(path: &std::path::Path) -> Option<Duration> {
    let buffer = crate::source::GrowingBuffer::from_vec(std::fs::read(path).ok()?);
    open_audio(buffer.reader(), None).ok()?.total_duration()
}

/// Open the same audio at another position.
pub fn open_audio_at(
    reader: GrowingReader,
    position: Duration,
) -> Result<Box<dyn Source<Item = f32> + Send>> {
    let from_start = reader.clone();
    let mut source = open_audio(reader, None)?;
    if let Err(e) = source.try_seek(position) {
        // Some files carry no index. Decoding up to the position still works.
        log::info!("no direct seek to {position:?}: {e}");
        source = open_audio(from_start, None)?;
        let frames = (position.as_secs_f64() * f64::from(source.sample_rate().get())) as usize;
        let samples = frames * usize::from(source.channels().get());
        if samples > 0 {
            source.nth(samples - 1);
        }
    }
    Ok(source)
}

/// Safe RAII wrapper around libopus's `OpusDecoder *`.
///
/// `opus_head_sys` is low-level FFI — we own the raw pointer and are
/// responsible for freeing it in `Drop`. The decoder itself is `!Send`
/// in principle (libopus guarantees serialization inside a single
/// decoder but not across threads), but the audio callback is the
/// sole consumer so we only ever touch it from one thread anyway.
/// Marking the Rust wrapper `Send` is still fine because we move the
/// whole struct, including the pointer, across the init / play
/// boundary.
struct SafeOpusDecoder {
    raw: *mut opus_sys::OpusDecoder,
    channels: u16,
}

unsafe impl Send for SafeOpusDecoder {}

impl SafeOpusDecoder {
    fn new(channels: u16) -> Result<Self> {
        let mut err: c_int = 0;
        // SAFETY: calling into libopus C API with a well-formed sample
        // rate (48 kHz) and channel count (1 or 2). On error libopus
        // writes a non-zero `err` and returns null, which we check
        // before using the pointer.
        let raw = unsafe {
            opus_sys::opus_decoder_create(OPUS_SAMPLE_RATE as i32, channels as c_int, &mut err)
        };
        if raw.is_null() || err != 0 {
            return Err(anyhow!("opus_decoder_create failed: err={err}"));
        }
        Ok(Self { raw, channels })
    }

    /// Decode one Opus packet into interleaved f32 PCM. `pcm` must
    /// have room for at least `frame_size * channels` samples;
    /// returns the number of samples per channel actually written
    /// (libopus works it out from the TOC byte).
    fn decode(&mut self, packet: &[u8], pcm: &mut [f32]) -> Result<usize> {
        // `frame_size` is the max per-channel samples the caller is
        // ready to receive. libopus uses it only to sanity-check the
        // output buffer; we pass the actual capacity in per-channel
        // units.
        let frame_size = (pcm.len() / self.channels as usize) as c_int;
        // SAFETY: `self.raw` is a valid OpusDecoder we own, `packet`
        // is a borrowed byte slice with a known length, `pcm` is a
        // mutable slice with capacity at least `frame_size * channels`
        // samples. libopus does not retain either pointer past the
        // call.
        let n = unsafe {
            opus_sys::opus_decode_float(
                self.raw,
                packet.as_ptr(),
                packet.len() as i32,
                pcm.as_mut_ptr(),
                frame_size,
                0, // decode_fec = 0 (no forward error correction)
            )
        };
        if n < 0 {
            return Err(anyhow!("opus_decode error code {n}"));
        }
        Ok(n as usize)
    }

    /// Forget the audio decoded so far, as if newly created.
    fn reset(&mut self) {
        // SAFETY: `self.raw` is a valid decoder and this request takes no
        // further arguments.
        unsafe { opus_sys::opus_decoder_ctl(self.raw, opus_sys::OPUS_RESET_STATE as c_int) };
    }
}

impl Drop for SafeOpusDecoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was returned by `opus_decoder_create`
            // and hasn't been freed before (`Drop` runs once).
            unsafe { opus_sys::opus_decoder_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

/// A `rodio::Source` that pulls Opus packets out of a WebM container
/// and decodes them on demand.
pub struct OpusWebmSource {
    format: Box<dyn FormatReader>,
    decoder: SafeOpusDecoder,
    /// Track id of the Opus audio stream. WebM files from YouTube
    /// only have one audio track, but the packet iterator yields
    /// packets from every track interleaved so we still filter by id.
    track_id: u32,
    /// Interleaved f32 PCM decoded from the current packet, waiting
    /// to be yielded one sample at a time via `Iterator::next`.
    pcm_buf: Box<[f32]>,
    pcm_len: usize,
    /// Read cursor into `pcm_buf`.
    pcm_pos: usize,
    channels: u16,
    /// Samples (per channel) that the encoder put before the actual audio,
    /// from the OpusHead. Packet timestamps count them too.
    pre_skip: usize,
    /// Decoded samples (per channel) still to be dropped before the first
    /// audible one, at the start of the track and after a seek.
    discard: usize,
    /// Total container duration if known. Reported via
    /// `Source::total_duration` so the UI can render the scrub bar.
    total: Option<Duration>,
    /// Set to true after `next_packet` returned EOF or a hard error.
    /// `Iterator::next` returns `None` from then on.
    exhausted: bool,
}

impl OpusWebmSource {
    pub fn new(reader: GrowingReader, duration_hint: Option<Duration>) -> Result<Self> {
        // symphonia wants a `MediaSource` (Read + Seek + Send + Sync).
        // `MediaSourceStream` already wraps the source in its own
        // buffered reader, so we hand it the GrowingReader straight.
        let mss = MediaSourceStream::new(Box::new(reader), Default::default());
        // Open MkvReader directly rather than going through Probe —
        // we know the container type, and Probe sometimes tries to
        // seek for trailing metadata which blocks on a growing stream.
        let format: Box<dyn FormatReader> = Box::new(
            MkvReader::try_new(mss, &FormatOptions::default()).context("open WebM container")?,
        );

        // Find the first Opus audio track and read OpusHead.
        let mut track_id: Option<u32> = None;
        let mut channels: u16 = 2;
        let mut pre_skip: usize = 0;
        let mut total: Option<Duration> = None;

        for t in format.tracks() {
            if t.codec_params.codec != CODEC_TYPE_OPUS {
                continue;
            }
            track_id = Some(t.id);
            channels = t
                .codec_params
                .channels
                .map(|c| c.count() as u16)
                .unwrap_or(2);

            // OpusHead layout (RFC 7845 §5.1):
            //   bytes 0..8   "OpusHead" magic
            //   byte 8       version
            //   byte 9       channel count
            //   bytes 10..12 pre-skip (u16 little-endian, 48 kHz samples)
            // Rest (sample rate, gain, channel mapping) we don't need.
            if let Some(hd) = t.codec_params.extra_data.as_deref()
                && hd.len() >= 12
                && &hd[0..8] == b"OpusHead"
            {
                pre_skip = u16::from_le_bytes([hd[10], hd[11]]) as usize;
            }

            // Prefer the container's advertised track duration.
            if let (Some(tb), Some(n)) = (t.codec_params.time_base, t.codec_params.n_frames) {
                let time = tb.calc_time(n);
                total = Some(Duration::new(
                    time.seconds,
                    (time.frac * 1_000_000_000.0) as u32,
                ));
            }
            break;
        }

        let track_id = track_id.ok_or_else(|| anyhow!("no Opus track in WebM"))?;
        if channels == 0 || channels > 2 {
            return Err(anyhow!("unsupported Opus channel count {channels}"));
        }
        let total = total.or(duration_hint);

        let decoder = SafeOpusDecoder::new(channels)?;

        Ok(Self {
            format,
            decoder,
            track_id,
            pcm_buf: vec![0.0; MAX_PACKET_SAMPLES_PER_CHANNEL * channels as usize]
                .into_boxed_slice(),
            pcm_len: 0,
            pcm_pos: 0,
            channels,
            pre_skip,
            discard: pre_skip,
            total,
            exhausted: false,
        })
    }

    /// Pull the next Opus packet out of the WebM and decode it into
    /// `pcm_buf`. Returns `true` if `pcm_buf` has fresh samples,
    /// `false` on EOF (sets `self.exhausted`). Soft-recovers from
    /// mid-stream packet errors by skipping them.
    fn fill_next(&mut self) -> bool {
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    self.exhausted = true;
                    return false;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.exhausted = true;
                    return false;
                }
                Err(e) => {
                    log::warn!("mkv next_packet: {e}");
                    self.exhausted = true;
                    return false;
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let per_channel = match self.decoder.decode(packet.buf(), &mut self.pcm_buf) {
                Ok(n) => n,
                Err(e) => {
                    log::warn!("opus decode: {e}");
                    // One corrupted packet shouldn't kill the whole
                    // stream — skip and try the next one.
                    continue;
                }
            };
            let valid = per_channel * self.channels as usize;
            self.pcm_len = valid;
            self.pcm_pos = 0;
            let drop_per_channel = self.discard.min(per_channel);
            self.discard -= drop_per_channel;
            self.pcm_pos = drop_per_channel * self.channels as usize;
            if self.pcm_pos < self.pcm_len {
                return true;
            }
            // No audible samples yet. Loop and fetch the next packet.
        }
    }
}

impl Iterator for OpusWebmSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        if self.pcm_pos >= self.pcm_len {
            if self.exhausted {
                return None;
            }
            if !self.fill_next() {
                return None;
            }
        }
        let s = self.pcm_buf[self.pcm_pos];
        self.pcm_pos += 1;
        Some(s)
    }
}

impl Source for OpusWebmSource {
    #[inline]
    fn current_span_len(&self) -> Option<usize> {
        // Opus packets have variable sizes (2.5–60 ms). Returning
        // `None` matches what symphonia's own `Source` impls do for
        // streamed input and keeps `UniformSourceIterator` happy.
        None
    }
    #[inline]
    fn channels(&self) -> ChannelCount {
        NonZeroU16::new(self.channels).unwrap()
    }
    #[inline]
    fn sample_rate(&self) -> SampleRate {
        NonZeroU32::new(OPUS_SAMPLE_RATE).unwrap()
    }
    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        self.total
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        // Clamp to the known total so we don't ask the demuxer to
        // seek past EOF.
        let target = self.total.map_or(pos, |total| pos.min(total));
        let start = target.saturating_sub(PRE_ROLL);
        let time = symphonia::core::units::Time::new(
            start.as_secs(),
            f64::from(start.subsec_nanos()) / 1_000_000_000.0,
        );
        let seek_to = SeekTo::Time {
            time,
            track_id: Some(self.track_id),
        };
        self.pcm_len = 0;
        self.pcm_pos = 0;
        self.exhausted = false;
        self.decoder.reset();
        match self.format.seek(SeekMode::Accurate, seek_to) {
            Ok(found) => {
                // The demuxer stops at a packet boundary, and packets count
                // time from before the pre-skip. Land on the exact sample.
                let packet = self
                    .format
                    .tracks()
                    .iter()
                    .find(|track| track.id == self.track_id)
                    .and_then(|track| track.codec_params.time_base)
                    .map_or(0.0, |base| {
                        let time = base.calc_time(found.actual_ts);
                        time.seconds as f64 + time.frac
                    });
                let early = (target.as_secs_f64() - packet) * f64::from(OPUS_SAMPLE_RATE);
                self.discard = self.pre_skip + early.max(0.0).round() as usize;
                Ok(())
            }
            // The last packet was before the target: the track is over.
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                self.exhausted = true;
                Ok(())
            }
            Err(e) => Err(SeekError::Other(Arc::new(std::io::Error::other(
                e.to_string(),
            )))),
        }
    }
}

/// A WebM file laid out like YouTube's: index first, ten-second clusters.
/// 480 kbps make a short track as large as an ordinary song.
#[cfg(test)]
pub(crate) fn test_webm(seconds: usize) -> Vec<u8> {
    const FRAME: usize = 960; // 20 ms
    const CLUSTER: usize = 500; // packets
    fn element(id: u32, body: &[u8]) -> Vec<u8> {
        let id = id.to_be_bytes().into_iter().skip_while(|&b| b == 0);
        id.chain((body.len() as u64 | 1 << 56).to_be_bytes())
            .chain(body.iter().copied())
            .collect()
    }
    let uint = |id, value: usize| element(id, &(value as u64).to_be_bytes());
    let float = |id, value: f64| element(id, &value.to_be_bytes());

    // A tone that never repeats, so that every position sounds different.
    let mut packets = Vec::new();
    let mut err = 0;
    let encoder = unsafe {
        let application = opus_sys::OPUS_APPLICATION_AUDIO as c_int;
        let encoder =
            opus_sys::opus_encoder_create(OPUS_SAMPLE_RATE as i32, 2, application, &mut err);
        for (request, value) in [
            (opus_sys::OPUS_SET_BITRATE_REQUEST, 480_000),
            (opus_sys::OPUS_SET_VBR_REQUEST, 0),
            (opus_sys::OPUS_SET_COMPLEXITY_REQUEST, 0),
        ] {
            err |= opus_sys::opus_encoder_ctl(encoder, request as c_int, value as c_int);
        }
        encoder
    };
    assert_eq!(err, 0);
    let mut phase = 0.0f64;
    for packet in 0..seconds * 50 {
        let mut pcm = Vec::with_capacity(FRAME * 2);
        for i in 0..FRAME {
            let time = (packet * FRAME + i) as f64 / f64::from(OPUS_SAMPLE_RATE);
            phase += (200.0 + 25.0 * time) / f64::from(OPUS_SAMPLE_RATE);
            let sample = (phase * std::f64::consts::TAU).sin() as f32 * 0.5;
            pcm.extend([sample, -sample]);
        }
        let mut data = vec![0; 4000];
        let len = unsafe {
            opus_sys::opus_encode_float(
                encoder,
                pcm.as_ptr(),
                FRAME as c_int,
                data.as_mut_ptr(),
                data.len() as i32,
            )
        };
        data.truncate(len.try_into().unwrap());
        packets.push(data);
    }
    unsafe { opus_sys::opus_encoder_destroy(encoder) };

    let clusters: Vec<_> = packets
        .chunks(CLUSTER)
        .enumerate()
        .map(|(index, packets)| {
            let mut body = uint(0xE7, index * CLUSTER * 20);
            for (i, packet) in packets.iter().enumerate() {
                let time = (i as i16 * 20).to_be_bytes();
                let block = [&[0x81, time[0], time[1], 0x80], packet.as_slice()].concat();
                body.extend(element(0xA3, &block));
            }
            element(0x1F43_B675, &body)
        })
        .collect();
    let header = [
        uint(0x4286, 1),
        uint(0x42F7, 1),
        uint(0x42F2, 4),
        uint(0x42F3, 8),
        element(0x4282, b"webm"),
        uint(0x4287, 4),
        uint(0x4285, 2),
    ];
    let info = [
        uint(0x2A_D7B1, 1_000_000),
        float(0x4489, seconds as f64 * 1000.0),
        element(0x4D80, b"test"),
        element(0x5741, b"test"),
    ];
    let mut opus_head = b"OpusHead\x01\x02\x38\x01".to_vec();
    opus_head.extend(OPUS_SAMPLE_RATE.to_le_bytes());
    opus_head.extend([0; 3]);
    let audio = [float(0xB5, f64::from(OPUS_SAMPLE_RATE)), uint(0x9F, 2)];
    let track = [
        uint(0xD7, 1),
        uint(0x73C5, 1),
        uint(0x83, 2),
        element(0x86, b"A_OPUS"),
        element(0x63A2, &opus_head),
        element(0xE1, &audio.concat()),
    ];
    let front = [
        element(0x1549_A966, &info.concat()),
        element(0x1654_AE6B, &element(0xAE, &track.concat())),
    ]
    .concat();
    let cues = |start: usize| {
        let mut position = start;
        let mut points = Vec::new();
        for (index, cluster) in clusters.iter().enumerate() {
            let target = [uint(0xF7, 1), uint(0xF1, position)].concat();
            let point = [uint(0xB3, index * CLUSTER * 20), element(0xB7, &target)];
            points.extend(element(0xBB, &point.concat()));
            position += cluster.len();
        }
        element(0x1C53_BB6B, &points)
    };
    let index = cues(front.len() + cues(0).len());
    let segment = [front, index, clusters.concat()].concat();
    [
        element(0x1A45_DFA3, &header.concat()),
        element(0x1853_8067, &segment),
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::GrowingBuffer;

    #[test]
    fn seek_continues_from_the_exact_sample() {
        let buffer = GrowingBuffer::from_vec(test_webm(25));
        let full: Vec<f32> = open_audio(buffer.reader(), None).unwrap().collect();
        assert_eq!(full.len(), 2 * (25 * 48_000 - 312));
        let check = |mut source: Box<dyn Source<Item = f32> + Send>, millis: u64| {
            let start = millis as usize * 48 * 2;
            let heard: Vec<f32> = source.by_ref().take(9600).collect();
            let expected = &full[start..full.len().min(start + 9600)];
            assert_eq!(heard.len(), expected.len(), "after {millis} ms");
            let error = heard
                .iter()
                .zip(expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            assert!(error < 0.02, "off by {error} after {millis} ms");
        };
        // Cluster boundaries, the pre-roll limit and arbitrary positions.
        for millis in [0, 50, 200, 7_321, 9_990, 10_000, 10_010, 19_999, 24_950] {
            let source = open_audio_at(buffer.reader(), Duration::from_millis(millis));
            check(source.unwrap(), millis);
        }
        // The same decoder can also be moved, in both directions.
        let mut source = open_audio(buffer.reader(), None).unwrap();
        for millis in [15_004, 3_500] {
            source.nth(50_000);
            source.try_seek(Duration::from_millis(millis)).unwrap();
            let rest = source.by_ref().take(9600).collect::<Vec<_>>();
            check(
                Box::new(rodio::buffer::SamplesBuffer::new(
                    NonZeroU16::new(2).unwrap(),
                    NonZeroU32::new(OPUS_SAMPLE_RATE).unwrap(),
                    rest,
                )),
                millis,
            );
        }
    }

    #[test]
    fn seek_past_the_last_packet_ends_the_track() {
        let buffer = GrowingBuffer::from_vec(test_webm(3));
        let mut source = open_audio_at(buffer.reader(), Duration::from_secs(60)).unwrap();
        assert_eq!(source.next(), None);
    }

    #[test]
    fn files_without_an_index_are_decoded_up_to_the_position() {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        let buffer = GrowingBuffer::from_vec(frame.repeat(200));
        let all = open_audio(buffer.reader(), None).unwrap().count();
        let rest = open_audio_at(buffer.reader(), Duration::from_secs(2))
            .unwrap()
            .count();
        let skipped = (all - rest) as f64 / 2.0 / 44_100.0;
        assert!((1.9..=2.1).contains(&skipped), "skipped {skipped} s");
    }

    #[test]
    fn decode_silent_opus_packet_to_float() {
        for channels in [1, 2] {
            let mut decoder = SafeOpusDecoder::new(channels).unwrap();
            let mut pcm = vec![f32::NAN; MAX_PACKET_SAMPLES_PER_CHANNEL * channels as usize];
            let frames = decoder.decode(&[0xf8, 0xff, 0xfe], &mut pcm).unwrap();
            assert_eq!(frames, 960);
            let valid = frames * channels as usize;
            assert!(pcm[..valid].iter().all(|s| s.abs() < 0.001));
            assert!(pcm[valid].is_nan());
        }
    }

    #[test]
    fn fallback_decodes_non_webm_by_content() {
        // Three valid MPEG-1 Layer III silence frames, 128 kbps, 44.1 kHz.
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        for prefix in [&b""[..], b"ID3\x04\0\0\0\0\0\0"] {
            let buffer = GrowingBuffer::new();
            buffer.append(prefix);
            buffer.append_bytes(frame.repeat(64).into());
            buffer.seal();
            let mut source = open_audio(buffer.reader(), None).unwrap();
            assert_eq!(source.sample_rate().get(), 44_100);
            assert_eq!(source.by_ref().take(100).count(), 100);
            source.try_seek(Duration::from_millis(500)).unwrap();
            assert!(source.next().is_some());
        }
    }
}
