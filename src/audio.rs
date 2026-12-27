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
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::os::raw::c_int;
use std::time::Duration;
use symphonia::core::audio::{Audio as _, GenericAudioBufferRef};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::formats::well_known::{FORMAT_ID_ADTS, FORMAT_ID_MP3};
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::packet::Packet;
use symphonia::core::units::TimeBase;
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
    Other(Box<dyn AudioDecoder>),
}

/// Go past the ID3 tags in front of the audio. They can hold megabytes of
/// pictures, which nobody looks at here.
fn skip_tags(reader: &mut GrowingReader) -> io::Result<()> {
    let mut header = [0; 10];
    loop {
        reader.read_exact(&mut header)?;
        let [b'I', b'D', b'3', _, _, flags, size @ ..] = header else {
            return reader.rewind();
        };
        // Seven bits of each byte count. A footer is as long as the header.
        let size = size
            .iter()
            .fold(0, |size, byte| size << 7 | i64::from(byte & 0x7f));
        let footer = if flags & 0x10 == 0 { 0 } else { 10 };
        reader.seek(SeekFrom::Current(size + footer))?;
        reader.start_here();
    }
}

/// Read what a file says about its audio.
fn container(source: Box<dyn MediaSource>) -> Result<Box<dyn FormatReader>> {
    let stream = MediaSourceStream::new(source, Default::default());
    let (hint, format, metadata) = Default::default();
    let found = get_probe().probe(&hint, stream, format, metadata);
    found.context("unknown audio format")
}

/// A time of the packets' clock in seconds.
fn seconds(ticks: f64, base: TimeBase) -> f64 {
    ticks * f64::from(base.numer.get()) / f64::from(base.denom.get())
}

/// The audio of one file or stream.
pub struct Audio {
    format: Box<dyn FormatReader>,
    /// Where `format` can begin, if it cannot go back.
    fragments: Option<Fragments>,
    /// The second from which the packets' timestamps count.
    begin: f64,
    codec: Codec,
    /// The id of the track. Packets of all tracks arrive interleaved.
    track: u32,
    /// Unit of the packets' timestamps.
    base: TimeBase,
    rate: u32,
    duration: Option<Duration>,
    /// The position to be heard first. Decoding starts a little earlier.
    start: Duration,
    /// The last packet, and the part of it that is still to be handed out.
    frames: Vec<Frame>,
    fresh: Range<usize>,
    /// The channels of a packet with whole numbers.
    planes: Vec<Vec<f32>>,
    over: bool,
}

impl Audio {
    /// Open audio as it is, at its beginning.
    pub fn open(reader: GrowingReader) -> Result<Self> {
        Self::open_for(reader, Duration::ZERO, |rate| rate)
    }

    /// Open audio at a position, exactly, for an output that plays audio of
    /// one rate at the rate that `output` returns for it.
    pub fn open_at(
        reader: GrowingReader,
        position: Duration,
        output: impl Fn(u32) -> u32,
    ) -> Result<Self> {
        let mut audio = Self::open_for(reader.clone(), position, &output)?;
        // What is near the beginning is decoded from there.
        let from = audio.start.saturating_sub(audio.pre_roll());
        if !from.is_zero()
            && let Err(e) = audio.seek(from)
        {
            // Some files carry no index. Decoding up to the position still works.
            log::info!("no direct seek to {position:?}: {e:#}");
            audio = Self::open_for(reader, position, output)?;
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
        skip_tags(&mut reader).context("read audio header")?;
        let fragments = Fragments::find(&reader).context("read the index")?;
        let (file, begin) = match &fragments {
            Some(fragments) => fragments.at(Duration::ZERO)?,
            None => (Box::new(reader) as _, 0.0),
        };
        let format = container(file)?;
        let track = format.first_track_known_codec(TrackType::Audio);
        let track = track.context("no audio track")?;
        let params = track.codec_params.as_ref();
        let params = params.and_then(CodecParameters::audio);
        let params = params.context("no audio track")?;
        // Files of bare packets do not tell their length. Symphonia guesses it
        // from the first ones, so do not cut off anything there.
        let kind = format.format_info().format;
        let bare = matches!(kind, FORMAT_ID_MP3 | FORMAT_ID_ADTS);
        let guess = bare && track.padding.is_none();
        // Only the first packet tells the rate of other codecs for certain.
        let mut rate = OPUS_RATE;
        let mut skip = None;
        let codec = if params.codec == CODEC_ID_OPUS {
            // OpusHead layout (RFC 7845 §5.1):
            //   bytes 0..8   "OpusHead" magic
            //   byte 8       version
            //   byte 9       channel count
            //   bytes 10..12 pre-skip (u16 little-endian, 48 kHz samples)
            // Rest (gain, channel mapping) we don't need. The sample rate in
            // there is that of the original, not one to play at.
            let channels = params.channels.as_ref();
            if channels.is_some_and(|channels| channels.count() > 2) {
                return Err(anyhow!("unsupported Opus channels"));
            }
            // Opus also decodes to lower rates, which spares the conversion
            // for a headset that takes no more.
            let decoder = OpusDecoder::new(output(OPUS_RATE));
            let decoder = decoder.or_else(|_| OpusDecoder::new(OPUS_RATE))?;
            rate = decoder.rate;
            let head = params.extra_data.as_deref().unwrap_or_default();
            if let Some([_, _, low, high, ..]) = head.strip_prefix(b"OpusHead") {
                let count = u16::from_le_bytes([*low, *high]);
                skip = Some(f64::from(count) / f64::from(OPUS_RATE));
            }
            Codec::Opus(decoder)
        } else {
            let options = AudioDecoderOptions::default().gapless(!guess);
            let decoder = get_codecs().make_audio_decoder(params, &options);
            Codec::Other(decoder.context("unknown audio codec")?)
        };
        let (track, base, length) = (track.id, track.time_base, track.duration);
        let info = format.media_info();
        let length = base.zip(length).or(info.time_base.zip(info.duration));
        let length = length.map(|(base, ticks)| seconds(ticks.get() as f64, base));
        let length = length.and_then(|length| Duration::try_from_secs_f64(length).ok());
        let duration = fragments.as_ref().map(Fragments::duration).or(length);
        let duration = duration.filter(|duration| !duration.is_zero());
        let mut audio = Self {
            track,
            base: base.context("audio without a clock")?,
            duration,
            format,
            fragments,
            begin,
            codec,
            rate,
            start: duration.filter(|_| !guess).unwrap_or(start).min(start),
            frames: Vec::new(),
            fresh: 0..0,
            planes: Vec::new(),
            over: false,
        };
        let first = audio.next_packet().context("no audio")?;
        if let Some(skip) = skip {
            // The encoder puts something before the actual audio, and that is
            // before zero. WebM rounds it to milliseconds, and Ogg leaves it
            // out. The first packet begins with it either way.
            audio.begin = -skip - seconds(first.pts.get() as f64, audio.base);
        }
        if !audio.take(&first) {
            audio.decode();
        }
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
        match self.codec {
            // The error of Opus halves with every 20 ms, however long its
            // packets are. This is 100 dB below the music, where RFC 7845 §4.6
            // settles for 80 ms and 17 dB.
            Codec::Opus(_) => Duration::from_millis(400),
            // Others need a number of packets. Most do with one, but MP3 can
            // spread a sound over two dozen of them at 8 kbps.
            Codec::Other(_) => Duration::from_secs(24 * 1152) / self.rate,
        }
    }

    /// Continue from the last packet that is not after a position.
    fn seek(&mut self, position: Duration) -> Result<()> {
        if let Some(fragments) = &self.fragments {
            let (file, begin) = fragments.at(position)?;
            (self.format, self.begin) = (container(file)?, begin);
        }
        match &mut self.codec {
            Codec::Opus(decoder) => decoder.reset(),
            Codec::Other(decoder) => decoder.reset(),
        }
        self.fresh = 0..0;
        let ticks = (position.as_secs_f64() - self.begin) / seconds(1.0, self.base);
        let to = SeekTo::Timestamp {
            ts: (ticks.max(0.0) as i64).into(),
            track_id: self.track,
        };
        if let Err(e) = self.format.seek(SeekMode::Accurate, to) {
            // The last packet may have been before the position.
            self.over = matches!(self.format.next_packet(), Ok(None));
            anyhow::ensure!(self.over, e);
        }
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

    /// Decode the next packet.
    fn decode(&mut self) {
        while let Some(packet) = self.next_packet() {
            if self.take(&packet) {
                return;
            }
        }
        self.over = true;
    }

    /// The next packet of the track, or `None` at the end.
    fn next_packet(&mut self) -> Option<Packet> {
        loop {
            match self.format.next_packet() {
                Ok(Some(packet)) if packet.track_id != self.track => {}
                Ok(packet) => return packet,
                Err(e) => {
                    log::warn!("read audio: {e}");
                    return None;
                }
            }
        }
    }

    /// Decode a packet. What is before the start is not to be heard.
    fn take(&mut self, packet: &Packet) -> bool {
        match self.decode_packet(packet) {
            Ok(count) => {
                let base = [self.base.numer, self.base.denom];
                let [numer, denom] = base.map(|n| i128::from(n.get()));
                let ticks = packet.pts.saturating_add(packet.trim_start);
                let ticks = i128::from(ticks.get()) * numer;
                let first = (ticks * i128::from(self.rate) / denom) as i64;
                let begin = self.start.as_secs_f64() - self.begin;
                let begin = (begin * f64::from(self.rate)).round() as i64;
                let early = begin.saturating_sub(first).clamp(0, count as i64);
                self.fresh = early as usize..count;
                true
            }
            // A damaged packet should not end the song. MP3 also has some
            // after a seek that build on packets before the pre-roll.
            Err(e) => {
                log::debug!("skip a packet: {e:#}");
                false
            }
        }
    }

    /// Fill the start of `frames`. Returns how many the packet has.
    fn decode_packet(&mut self, packet: &Packet) -> Result<usize> {
        let decoder = match &mut self.codec {
            Codec::Opus(decoder) => return decoder.decode(&packet.data, &mut self.frames),
            Codec::Other(decoder) => decoder,
        };
        let decoded = decoder.decode(packet)?;
        self.rate = decoded.spec().rate();
        let count = decoded.frames();
        let frames = room(&mut self.frames, count);
        let planes = if let GenericAudioBufferRef::F32(decoded) = decoded {
            [decoded.plane(0), decoded.plane(1)]
        } else {
            // FLAC and WAV have whole numbers.
            decoded.copy_to_vecs_planar(&mut self.planes);
            [0, 1].map(|side| self.planes.get(side).map(Vec::as_slice))
        };
        match planes {
            [Some(left), Some(right)] => simd::interleave(left, right, frames),
            [Some(mono), None] => simd::interleave(mono, mono, frames),
            _ => return Err(anyhow!("no channels")),
        }
        Ok(count)
    }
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
        uint(0x56AA, 6_500_000), // the same 312 samples, in nanoseconds
        uint(0x56BB, 80_000_000),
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

    fn open_at(buffer: &GrowingBuffer, millis: u64) -> Audio {
        let position = Duration::from_millis(millis);
        Audio::open_at(buffer.reader(), position, |rate| rate).unwrap()
    }

    #[test]
    fn seek_continues_from_the_exact_sample() {
        let buffer = GrowingBuffer::from_vec(test_webm(25));
        let full = rest(&mut open_at(&buffer, 0));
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
        for millis in [
            0, 50, 400, 401, 7_321, 9_990, 10_000, 10_010, 19_999, 24_950,
        ] {
            check(&mut open_at(&buffer, millis), millis);
        }
    }

    #[test]
    fn seek_past_the_last_packet_ends_the_track() {
        let mut file = test_webm(3);
        let audio = |file: &[u8]| open_at(&GrowingBuffer::from_vec(file.to_vec()), 60_000);
        assert_eq!(audio(&file).read(), None);
        // The file can also promise more than it has, here an hour.
        let length = 3000f64.to_be_bytes();
        let place = file.windows(8).position(|bytes| bytes == length).unwrap();
        file[place..][..8].copy_from_slice(&3_600_000f64.to_be_bytes());
        assert_eq!(audio(&file).duration(), Some(Duration::from_hours(1)));
        assert_eq!(audio(&file).read(), None);
    }

    #[test]
    fn files_without_an_index_are_decoded_up_to_the_position() {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        let buffer = GrowingBuffer::from_vec(frame.repeat(200));
        let all = rest(&mut open_at(&buffer, 0)).len();
        assert_eq!(all, 200 * 1152);
        assert_eq!(all - rest(&mut open_at(&buffer, 2_000)).len(), 2 * 44_100);
    }

    /// The length is a guess here, from the first packets.
    #[test]
    fn an_mp3_plays_to_the_end_when_its_length_is_a_guess() {
        // Silence at 320 kbps, and then at 64 kbps.
        let packet = |bits: u8, len: usize| {
            let mut packet = vec![0u8; len];
            packet[..4].copy_from_slice(&[0xff, 0xfb, bits, 0x00]);
            packet
        };
        let file = [packet(0xe0, 1044).repeat(30), packet(0x50, 208).repeat(170)].concat();
        let buffer = GrowingBuffer::from_vec(file);
        for seconds in [0, 1, 4] {
            let mut audio = open_at(&buffer, seconds * 1000);
            assert!(audio.duration() < Some(Duration::from_secs(2)));
            let before = seconds as usize * 44_100;
            assert_eq!(rest(&mut audio).len(), 200 * 1152 - before);
        }
    }

    /// At 8 kbps, the packets have parts of their sound in many earlier ones.
    #[test]
    fn a_seek_goes_back_as_far_as_the_packets_need() {
        let file = include_bytes!("audio/spread.mp3").to_vec();
        let buffer = GrowingBuffer::from_vec(file);
        let all = rest(&mut open_at(&buffer, 0));
        assert_eq!(all.len(), 3 * 22_050);
        for millis in [1, 500, 1_300, 1_734, 2_000, 2_900] {
            let expected = &all[(millis as f64 * 22.05).round() as usize..];
            let heard = rest(&mut open_at(&buffer, millis));
            assert_eq!(heard, expected, "after {millis} ms");
        }
    }

    /// AAC in the layout of YouTube, with a fragment for every 2.048 s. One
    /// packet of 64 ms comes before the audio.
    const CHIRP: &[u8] = include_bytes!("audio/chirp.m4a");

    #[test]
    fn a_seek_in_fragments_continues_from_the_exact_sample() {
        let buffer = GrowingBuffer::from_vec(CHIRP.to_vec());
        let mut audio = open_at(&buffer, 0);
        assert_eq!(audio.duration(), Some(Duration::from_secs(12)));
        let all = rest(&mut audio);
        // Whole packets, but the first one was before the audio.
        assert_eq!((audio.rate(), all.len()), (16_000, 188 * 1024));
        // Decoding begins 1.728 s earlier. Around the beginning of a fragment,
        // for the audio and for the decoder, and anywhere else.
        for millis in [
            500, 1_728, 1_983, 1_984, 1_985, 3_711, 3_712, 3_713, 7_321, 11_950,
        ] {
            let heard = rest(&mut open_at(&buffer, millis));
            let expected = &all[millis as usize * 16..];
            assert_eq!(heard.len(), expected.len(), "after {millis} ms");
            let error = difference(&heard, expected);
            assert!(error < 0.0001, "off by {error} after {millis} ms");
        }
        assert!(rest(&mut open_at(&buffer, 60_000)).len() < 1024);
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
        let mut audio = open_at(&buffer, 7_000);
        assert_eq!(audio.duration(), Some(Duration::from_secs(12)));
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
            buffer.append(frame.repeat(64));
            buffer.seal();
            let mut audio = open_at(&buffer, 1_000);
            assert_eq!(audio.rate(), 44_100);
            assert_eq!(rest(&mut audio).len(), 64 * 1152 - 44_100);
        }
    }

    #[test]
    fn pictures_in_front_of_the_audio_are_not_needed() {
        const PICTURE: usize = 3_000_000;
        // Two tags. One has a picture and a footer, and the other is empty.
        let size = [21, 14, 7, 0].map(|bits| (PICTURE >> bits) as u8 & 0x7f);
        let tag = [&b"ID3\x04\0\x10"[..], &size].concat();
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        let rest_of_file = [&[7; 10], &b"ID3\x03\0\0\0\0\0\0"[..], &frame.repeat(200)].concat();
        let after = tag.len() + PICTURE;
        let buffer = GrowingBuffer::with_capacity(after + rest_of_file.len());
        buffer.insert(0, tag.into());
        buffer.insert(after as u64, rest_of_file.into());
        // Anything that has not come would now be the end.
        buffer.seal();
        for (millis, before) in [(0, 0), (2_000, 88_200)] {
            let mut audio = open_at(&buffer, millis);
            let length = audio.duration().unwrap().as_secs_f64();
            assert!((length - 200.0 * 1152.0 / 44_100.0).abs() < 0.05);
            assert_eq!(rest(&mut audio).len(), 200 * 1152 - before);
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
