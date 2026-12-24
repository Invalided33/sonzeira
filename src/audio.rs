//! Opens audio and decodes it, one packet at a time.
//!
//! The best audio YouTube offers without a Premium account is `itag=251`:
//! Opus peaking at ~160 kbps, 48 kHz, packed in a WebM container. Reaching
//! it has three moving parts:
//! 1. Pull the itag-251 direct URL from `streamingData.adaptiveFormats`
//!    (see `youtube.rs`).
//! 2. Fetch its bytes in ranges, following the listener (see `source.rs`).
//! 3. Demux the WebM and decode the Opus packets (this file).
//!
//! symphonia reads every container and decodes all but Opus. That is what
//! `libopus` does, compiled by the vendored CMake project in `opus-head-sys`.
//!
//! Whoever plays the audio gets whole packets. Handing out single samples
//! took as long as decoding them.

mod fragments;
mod resampler;

pub use crate::simd::Frame;
pub use resampler::Resampler;

use crate::simd;
use crate::source::{GrowingBuffer, GrowingReader};
use anyhow::{Context, Result, anyhow};
use fragments::Fragments;
use opus_head_sys as opus_sys;
use std::io::{Read, Seek};
use std::ops::Range;
use std::os::raw::c_int;
use std::time::Duration;
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, Packet, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::TimeBase;
use symphonia::default::formats::MkvReader;
use symphonia::default::{get_codecs, get_probe};

/// The most that Opus has to offer, and what it counts in even when it decodes
/// to less. RFC 7845 §4.
const OPUS_RATE: u32 = 48_000;

/// Safe RAII wrapper around libopus's `OpusDecoder *`. Always decodes to
/// stereo, as libopus copies a single channel to both.
struct OpusDecoder {
    raw: *mut opus_sys::OpusDecoder,
    rate: u32,
}

// SAFETY: the decoder has no ties to the thread that created it, and `&mut`
// keeps two threads from using it at once.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    /// Fails for a rate that Opus does not have.
    fn new(rate: u32) -> Result<Self> {
        let mut err: c_int = 0;
        // SAFETY: libopus checks the rate and the channel count. On error it
        // returns null or sets `err`, and both are checked before the pointer
        // is used.
        let raw = unsafe { opus_sys::opus_decoder_create(rate as i32, 2, &mut err) };
        if raw.is_null() || err != 0 {
            return Err(anyhow!("opus_decoder_create failed: err={err}"));
        }
        Ok(Self { raw, rate })
    }

    /// Decode one packet to the start of `frames`. Returns how many it has.
    fn decode(&mut self, packet: &[u8], frames: &mut Vec<Frame>) -> Result<usize> {
        let (data, len) = (packet.as_ptr(), packet.len() as i32);
        // SAFETY: `self.raw` is a decoder we own, and `packet` is a slice of
        // the given length.
        let count = unsafe { opus_sys::opus_decoder_get_nb_samples(self.raw, data, len) };
        let count = usize::try_from(count).map_err(|_| anyhow!("no Opus packet: {count}"))?;
        let frames = room(frames, count);
        // SAFETY: as above, and `frames` has room for the given number of
        // stereo frames. libopus keeps neither pointer after the call.
        let count = unsafe {
            opus_sys::opus_decode_float(
                self.raw,
                data,
                len,
                frames.as_flattened_mut().as_mut_ptr(),
                count as c_int,
                0, // no forward error correction
            )
        };
        usize::try_from(count).map_err(|_| anyhow!("opus_decode error code {count}"))
    }

    /// Forget the audio decoded so far, as if newly created.
    fn reset(&mut self) {
        // SAFETY: `self.raw` is a valid decoder and this request takes no
        // further arguments.
        unsafe { opus_sys::opus_decoder_ctl(self.raw, opus_sys::OPUS_RESET_STATE as c_int) };
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: `new` checked the pointer, and `drop` runs once.
        unsafe { opus_sys::opus_decoder_destroy(self.raw) };
    }
}

/// The first `count` of `frames`, which grow with the longest packet.
fn room(frames: &mut Vec<Frame>, count: usize) -> &mut [Frame] {
    if frames.len() < count {
        frames.resize(count, [0.0; 2]);
    }
    &mut frames[..count]
}

enum Codec {
    Opus(OpusDecoder),
    Other(Box<dyn Decoder>),
}

/// Read what a file says about its audio.
fn container(source: Box<dyn MediaSource>, webm: bool) -> Result<Box<dyn FormatReader>> {
    let stream = MediaSourceStream::new(source, Default::default());
    let options = FormatOptions {
        enable_gapless: true,
        ..Default::default()
    };
    if webm {
        // The probe can look for metadata at the end, which blocks on a
        // stream that is still growing.
        let format = MkvReader::try_new(stream, &options);
        return Ok(Box::new(format.context("open WebM container")?));
    }
    let (hint, metadata) = (Hint::new(), MetadataOptions::default());
    let found = get_probe().format(&hint, stream, &options, &metadata);
    Ok(found.context("unknown audio format")?.format)
}

/// The audio of one file or stream.
pub struct Audio {
    format: Box<dyn FormatReader>,
    /// Where `format` can begin, if it cannot go back.
    fragments: Option<Fragments>,
    /// The second from which the packets' timestamps count. The encoder puts
    /// something before the actual audio, and that is before zero.
    begin: f64,
    codec: Codec,
    /// The id of the track. Packets of all tracks arrive interleaved.
    track: u32,
    /// Unit of the packets' timestamps.
    base: Option<TimeBase>,
    rate: u32,
    duration: Option<Duration>,
    /// The position to be heard first. Decoding starts a little earlier.
    start: Duration,
    /// The last packet, and the part of it that is still to be handed out.
    frames: Vec<Frame>,
    fresh: Range<usize>,
    over: bool,
}

impl Audio {
    /// Open audio as it is, at its beginning.
    pub fn open(reader: GrowingReader) -> Result<Self> {
        Self::open_for(reader, Duration::ZERO, |rate| rate)
    }

    /// Open audio at a position, for an output that plays audio of one rate at
    /// the rate that `output` returns for it.
    pub fn open_at(
        reader: GrowingReader,
        position: Duration,
        output: impl Fn(u32) -> u32,
    ) -> Result<Self> {
        let from_start = reader.clone();
        let mut audio = Self::open_for(reader, Duration::ZERO, &output)?;
        if position.is_zero() {
            return Ok(audio);
        }
        if let Err(e) = audio.seek(position) {
            // Some files carry no index. Decoding up to the position still works.
            log::info!("no direct seek to {position:?}: {e:#}");
            audio = Self::open_for(from_start, position, output)?;
        }
        Ok(audio)
    }

    /// Tell the format by the content. Old downloads and imported files can
    /// have an extension that does not match it.
    fn open_for(
        mut reader: GrowingReader,
        start: Duration,
        output: impl Fn(u32) -> u32,
    ) -> Result<Self> {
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
        let fragments = match &header[4..8] {
            b"ftyp" => Fragments::find(&reader).context("read the index")?,
            _ => None,
        };
        let webm = header.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]);
        let (file, mut begin) = match &fragments {
            Some(fragments) => fragments.at(Duration::ZERO)?,
            None => (Box::new(reader) as _, 0.0),
        };
        let format = container(file, webm)?;
        let mut tracks = format.tracks().iter();
        let track = tracks
            .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
            .context("no audio track")?;
        let params = &track.codec_params;
        // Only the first packet tells the rate of other codecs for certain.
        let mut rate = OPUS_RATE;
        let codec = if params.codec == CODEC_TYPE_OPUS {
            // OpusHead layout (RFC 7845 §5.1):
            //   bytes 0..8   "OpusHead" magic
            //   byte 8       version
            //   byte 9       channel count
            //   bytes 10..12 pre-skip (u16 little-endian, 48 kHz samples)
            // Rest (gain, channel mapping) we don't need. The sample rate in
            // there is that of the original, not one to play at.
            if params.channels.is_some_and(|channels| channels.count() > 2) {
                return Err(anyhow!("unsupported Opus channels"));
            }
            // Opus also decodes to lower rates, which spares the conversion
            // for a headset that takes no more.
            let decoder = OpusDecoder::new(output(OPUS_RATE));
            let decoder = decoder.or_else(|_| OpusDecoder::new(OPUS_RATE))?;
            rate = decoder.rate;
            let head = params.extra_data.as_deref().unwrap_or_default();
            if let Some([_, _, low, high, ..]) = head.strip_prefix(b"OpusHead") {
                let skip = u16::from_le_bytes([*low, *high]);
                begin = -f64::from(skip) / f64::from(OPUS_RATE);
            }
            Codec::Opus(decoder)
        } else {
            let decoder = get_codecs().make(params, &DecoderOptions::default());
            Codec::Other(decoder.context("unknown audio codec")?)
        };
        let duration = params.time_base.zip(params.n_frames);
        let duration = duration.map(|(base, count)| Duration::from(base.calc_time(count)));
        let duration = fragments.as_ref().map(Fragments::duration).or(duration);
        let mut audio = Self {
            track: track.id,
            base: params.time_base,
            duration: duration.filter(|duration| !duration.is_zero()),
            format,
            fragments,
            begin,
            codec,
            rate,
            start,
            frames: Vec::new(),
            fresh: 0..0,
            over: false,
        };
        audio.decode();
        anyhow::ensure!(!audio.over, "no audio");
        Ok(audio)
    }

    /// Frames in a second.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    /// Packets build on the previous ones, so decode this much of the audio
    /// before a position to get there.
    fn pre_roll(&self) -> Duration {
        // The error of Opus halves with every 20 ms, however long its packets
        // are. This is 100 dB below the music, where RFC 7845 §4.6 settles for
        // 80 ms and 17 dB.
        let least = Duration::from_millis(400);
        match self.codec {
            Codec::Opus(_) => least,
            // Others need a number of packets. Most do with one, but MP3 can
            // spread a sound over two dozen of them at 8 kbps.
            Codec::Other(_) => {
                let packet = self.frames.len() as f64 / f64::from(self.rate);
                least.max(Duration::from_secs_f64(24.0 * packet))
            }
        }
    }

    /// Continue from another position, exactly.
    pub fn seek(&mut self, position: Duration) -> Result<()> {
        self.start = self.duration.map_or(position, |end| position.min(end));
        self.fresh = 0..0;
        match &mut self.codec {
            Codec::Opus(decoder) => decoder.reset(),
            Codec::Other(decoder) => decoder.reset(),
        }
        let pre_roll = self.pre_roll();
        if let Some(fragments) = &self.fragments {
            let (file, begin) = fragments.at(self.start.saturating_sub(pre_roll))?;
            (self.format, self.begin) = (container(file, false)?, begin);
        }
        let from = self.start.as_secs_f64() - self.begin - pre_roll.as_secs_f64();
        let to = SeekTo::Time {
            time: Duration::from_secs_f64(from.max(0.0)).into(),
            track_id: Some(self.track),
        };
        self.over = match self.format.seek(SeekMode::Accurate, to) {
            Ok(_) => false,
            // The last packet was before the position.
            Err(e) if is_end(&e) => true,
            Err(e) => return Err(e.into()),
        };
        Ok(())
    }

    /// The next few milliseconds, or `None` at the end.
    pub fn read(&mut self) -> Option<&[Frame]> {
        while self.fresh.is_empty() {
            if self.over {
                return None;
            }
            self.decode();
        }
        let fresh = std::mem::take(&mut self.fresh);
        Some(&self.frames[fresh])
    }

    /// Decode the next packet. What is before the start is not to be heard.
    fn decode(&mut self) {
        while !self.over {
            let packet = match self.format.next_packet() {
                Ok(packet) if packet.track_id() == self.track => packet,
                Ok(_) => continue,
                Err(e) => {
                    if !is_end(&e) {
                        log::warn!("read audio: {e}");
                    }
                    self.over = true;
                    return;
                }
            };
            match self.decode_packet(&packet) {
                Ok(count) => {
                    let base = self.base.unwrap_or(TimeBase::new(1, self.rate));
                    let ticks = u128::from(packet.ts()) * u128::from(base.numer);
                    let first = ticks * u128::from(self.rate) / u128::from(base.denom);
                    let begin = self.start.as_secs_f64() - self.begin;
                    let begin = (begin * f64::from(self.rate)).round() as u64;
                    let early = begin.saturating_sub(first as u64);
                    self.fresh = count.min(early as usize)..count;
                    return;
                }
                // A damaged packet should not end the song. MP3 also has some
                // after a seek that build on packets before the pre-roll.
                Err(e) => log::debug!("skip a packet: {e:#}"),
            }
        }
    }

    /// Fill the start of `frames`. Returns how many the packet has.
    fn decode_packet(&mut self, packet: &Packet) -> Result<usize> {
        let decoder = match &mut self.codec {
            Codec::Opus(decoder) => return decoder.decode(packet.buf(), &mut self.frames),
            Codec::Other(decoder) => decoder,
        };
        let decoded = decoder.decode(packet)?;
        self.rate = decoded.spec().rate;
        let converted;
        let decoded = match &decoded {
            AudioBufferRef::F32(decoded) => decoded.as_ref(),
            // FLAC and WAV have whole numbers.
            other => {
                let mut floats = other.make_equivalent();
                other.convert(&mut floats);
                converted = floats;
                &converted
            }
        };
        let count = decoded.frames();
        let (planes, frames) = (decoded.planes(), room(&mut self.frames, count));
        match planes.planes() {
            [] => return Err(anyhow!("no channels")),
            [mono] => simd::interleave(mono, mono, frames),
            [left, right, ..] => simd::interleave(left, right, frames),
        }
        Ok(count)
    }
}

fn is_end(error: &SymphoniaError) -> bool {
    let kind = std::io::ErrorKind::UnexpectedEof;
    matches!(error, SymphoniaError::IoError(e) if e.kind() == kind)
}

/// Playing time of an audio file.
pub(crate) fn file_duration(path: &std::path::Path) -> Option<Duration> {
    let buffer = GrowingBuffer::open(path).ok()?;
    Audio::open(buffer.reader()).ok()?.duration()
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
        let encoder = opus_sys::opus_encoder_create(OPUS_RATE as i32, 2, application, &mut err);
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
            let time = (packet * FRAME + i) as f64 / f64::from(OPUS_RATE);
            phase += (200.0 + 25.0 * time) / f64::from(OPUS_RATE);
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
    opus_head.extend(OPUS_RATE.to_le_bytes());
    opus_head.extend([0; 3]);
    let audio = [float(0xB5, f64::from(OPUS_RATE)), uint(0x9F, 2)];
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

/// Everything that is left, in one piece.
#[cfg(test)]
pub(crate) fn rest(audio: &mut Audio) -> Vec<Frame> {
    let mut frames = Vec::new();
    while let Some(more) = audio.read() {
        frames.extend_from_slice(more);
    }
    frames
}

/// The largest one between two samples in the same place.
#[cfg(test)]
pub(crate) fn difference(heard: &[Frame], expected: &[Frame]) -> f32 {
    let pairs = heard.as_flattened().iter().zip(expected.as_flattened());
    pairs.map(|(a, b)| (a - b).abs()).fold(0.0, f32::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_continues_from_the_exact_sample() {
        let buffer = GrowingBuffer::from_vec(test_webm(25));
        let full = rest(&mut Audio::open(buffer.reader()).unwrap());
        assert_eq!(full.len(), 25 * 48_000 - 312);
        let check = |audio: &mut Audio, millis: u64| {
            let expected = &full[millis as usize * 48..];
            let heard = rest(audio);
            assert_eq!(heard.len(), expected.len(), "after {millis} ms");
            let start = expected.len().min(4800);
            let error = difference(&heard[..start], &expected[..start]);
            assert!(error < 0.0001, "off by {error} after {millis} ms");
        };
        // Cluster boundaries, the pre-roll limit and arbitrary positions.
        for millis in [0, 50, 400, 7_321, 9_990, 10_000, 10_010, 19_999, 24_950] {
            let position = Duration::from_millis(millis);
            let audio = Audio::open_at(buffer.reader(), position, |rate| rate);
            check(&mut audio.unwrap(), millis);
        }
        // The same decoder can also be moved, in both directions.
        let mut audio = Audio::open(buffer.reader()).unwrap();
        assert!((0..30).all(|_| audio.read().is_some()));
        for millis in [15_004, 3_500] {
            audio.seek(Duration::from_millis(millis)).unwrap();
            check(&mut audio, millis);
        }
    }

    #[test]
    fn seek_past_the_last_packet_ends_the_track() {
        let buffer = GrowingBuffer::from_vec(test_webm(3));
        let minute = Duration::from_secs(60);
        let mut audio = Audio::open_at(buffer.reader(), minute, |rate| rate).unwrap();
        assert_eq!(audio.read(), None);
        // The way back is still open.
        audio.seek(Duration::from_secs(2)).unwrap();
        assert_eq!(rest(&mut audio).len(), 48_000 - 312);
    }

    #[test]
    fn files_without_an_index_are_decoded_up_to_the_position() {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        let buffer = GrowingBuffer::from_vec(frame.repeat(200));
        let all = rest(&mut Audio::open(buffer.reader()).unwrap()).len();
        assert_eq!(all, 200 * 1152);
        let audio = Audio::open_at(buffer.reader(), Duration::from_secs(2), |rate| rate);
        assert_eq!(all - rest(&mut audio.unwrap()).len(), 2 * 44_100);
    }

    /// At 8 kbps, the packets have parts of their sound in many earlier ones.
    #[test]
    fn a_seek_goes_back_as_far_as_the_packets_need() {
        let file = include_bytes!("audio/spread.mp3").to_vec();
        let buffer = GrowingBuffer::from_vec(file);
        let mut audio = Audio::open(buffer.reader()).unwrap();
        let all = rest(&mut audio);
        assert_eq!(all.len(), 3 * 22_050);
        for millis in [500, 1_000, 1_234, 2_000, 2_900] {
            audio.seek(Duration::from_millis(millis)).unwrap();
            let expected = &all[(millis as f64 * 22.05).round() as usize..];
            assert_eq!(rest(&mut audio), expected, "after {millis} ms");
        }
    }

    /// AAC in the layout of YouTube, with a fragment for every 2.048 s. One
    /// packet of 64 ms comes before the audio.
    const CHIRP: &[u8] = include_bytes!("audio/chirp.m4a");

    #[test]
    fn a_seek_in_fragments_continues_from_the_exact_sample() {
        let buffer = GrowingBuffer::from_vec(CHIRP.to_vec());
        let mut audio = Audio::open(buffer.reader()).unwrap();
        assert_eq!(audio.duration(), Some(Duration::from_secs(12)));
        let all = rest(&mut audio);
        // Whole packets, but the first one was before the audio.
        assert_eq!((audio.rate(), all.len()), (16_000, 188 * 1024));
        // Forward, back, and around the beginning of a fragment.
        for millis in [500, 11_950, 1_983, 1_984, 1_985, 3_700, 7_321, 0] {
            audio.seek(Duration::from_millis(millis)).unwrap();
            let (heard, expected) = (rest(&mut audio), &all[millis as usize * 16..]);
            assert_eq!(heard.len(), expected.len(), "after {millis} ms");
            let error = difference(&heard, expected);
            assert!(error < 0.0001, "off by {error} after {millis} ms");
        }
        audio.seek(Duration::from_secs(60)).unwrap();
        assert!(rest(&mut audio).len() < 1024);
    }

    #[test]
    fn fragments_that_do_not_play_are_not_needed() {
        let buffer = GrowingBuffer::with_capacity(CHIRP.len());
        // The index and the first fragment, and then the third and the fourth.
        for range in [0..4_520, 7_924..14_787] {
            buffer.insert(range.start as u64, CHIRP[range].to_vec().into());
        }
        // Anything else would now be the end.
        buffer.seal();
        let mut audio = Audio::open(buffer.reader()).unwrap();
        assert_eq!(audio.duration(), Some(Duration::from_secs(12)));
        audio.seek(Duration::from_millis(7_000)).unwrap();
        assert_eq!(rest(&mut audio).len(), (4 * 2_048 - 64 - 7_000) * 16);
    }

    #[test]
    fn opus_decodes_to_what_the_output_takes() {
        let buffer = GrowingBuffer::from_vec(test_webm(3));
        let open = |seconds, rate| {
            let position = Duration::from_secs(seconds);
            Audio::open_at(buffer.reader(), position, |_| rate).unwrap()
        };
        let full = rest(&mut open(0, OPUS_RATE));
        for rate in [8_000, 16_000, 24_000] {
            let mut audio = open(0, rate);
            assert_eq!(audio.rate(), rate);
            let step = (OPUS_RATE / rate) as usize;
            let expected: Vec<Frame> = full.iter().copied().step_by(step).collect();
            let all = rest(&mut audio);
            assert_eq!(all.len(), expected.len());
            let error = difference(&all, &expected);
            assert!(error < 0.01, "off by {error} at {rate} Hz");
            let heard = rest(&mut open(2, rate));
            assert!(difference(&heard, &all[2 * rate as usize..]) < 0.0001);
        }
        // Opus does not have this one.
        assert_eq!(open(0, 44_100).rate(), OPUS_RATE);
    }

    #[test]
    fn an_opus_packet_can_have_any_length_and_one_channel() {
        // Silence, as mono and as stereo.
        for toc in [0xe0, 0xe4] {
            let mut decoder = OpusDecoder::new(OPUS_RATE).unwrap();
            let mut frames = Vec::new();
            // From one frame of 2.5 ms to six of 20 ms.
            let long = [&[toc | 0x1b, 6][..], &[0xff, 0xfe].repeat(6)].concat();
            for (packet, expected) in [(&[toc, 0xff, 0xfe][..], 120), (&long, 5760)] {
                frames.fill([f32::NAN; 2]);
                assert_eq!(decoder.decode(packet, &mut frames).unwrap(), expected);
                assert_eq!(frames.len(), expected);
                assert!(frames.iter().flatten().all(|sample| sample.abs() < 0.001));
            }
            assert!(decoder.decode(&[], &mut frames).is_err());
        }
    }

    #[test]
    fn formats_are_told_apart_by_content() {
        // Valid MPEG-1 Layer III silence frames, 128 kbps, 44.1 kHz.
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        for prefix in [&b""[..], b"ID3\x04\0\0\0\0\0\0"] {
            let buffer = GrowingBuffer::new();
            buffer.append(prefix);
            buffer.append_bytes(frame.repeat(64).into());
            buffer.seal();
            let mut audio = Audio::open(buffer.reader()).unwrap();
            assert_eq!(audio.rate(), 44_100);
            audio.seek(Duration::from_millis(500)).unwrap();
            assert_eq!(rest(&mut audio).len(), 64 * 1152 - 22_050);
        }
    }

    /// Whole numbers, with a different value on each side.
    #[test]
    fn a_wav_file_keeps_its_samples() {
        let samples: Vec<i16> = (0..5000).flat_map(|i| [i * 6, -i * 6]).collect();
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut file = b"RIFF".to_vec();
        file.extend((36 + data.len() as u32).to_le_bytes());
        file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        file.extend(22_050u32.to_le_bytes());
        file.extend((22_050u32 * 4).to_le_bytes());
        file.extend(b"\x04\0\x10\0data");
        file.extend((data.len() as u32).to_le_bytes());
        file.extend(data);
        let buffer = GrowingBuffer::from_vec(file);
        let mut audio = Audio::open(buffer.reader()).unwrap();
        assert_eq!(audio.rate(), 22_050);
        let samples = samples.as_chunks::<2>().0.iter();
        let expected: Vec<Frame> = samples.map(|f| f.map(|s| f32::from(s) / 32768.0)).collect();
        assert_eq!(rest(&mut audio), expected);
    }
}
