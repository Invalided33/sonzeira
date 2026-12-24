//! MP4 the way YouTube sends AAC: an index, and then fragments of some ten
//! seconds that each describe their own packets.
//!
//! In a file that it can go back in, symphonia visits all fragments before the
//! first sound. For a stream, that means the whole download. Where it cannot go
//! back, it takes them as they come. So this shows it a file that begins with
//! the fragment to play, and a seek opens the file once more at another one.

use crate::source::GrowingReader;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::Duration;
use symphonia::core::io::{MediaSource, ReadOnlySource};

pub(super) struct Fragments {
    reader: GrowingReader,
    /// Where the description of the track ends.
    head: u64,
    /// The second in which each fragment begins, and where it is in the file.
    /// The first one can begin before zero. The last entry is the end.
    index: Vec<(f64, u64)>,
}

/// A number of up to eight bytes.
fn number(file: &mut impl Read, len: usize) -> io::Result<u64> {
    let mut bytes = [0; 8];
    file.read_exact(&mut bytes[8 - len..])?;
    Ok(u64::from_be_bytes(bytes))
}

/// How long some of the numbers are that follow.
fn version(atom: &mut &[u8]) -> io::Result<usize> {
    Ok(if number(atom, 1)? == 0 { 4 } else { 8 })
}

/// What is in the atom with this path.
fn find<'a>(mut atoms: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let Some((name, path)) = path.split_first() else {
        return Some(atoms);
    };
    loop {
        let (size, rest) = atoms.split_first_chunk()?;
        let size = u32::from_be_bytes(*size) as usize;
        if rest.starts_with(*name) {
            return find(atoms.get(8..size)?, path);
        }
        atoms = atoms.get(size.max(8)..)?;
    }
}

/// How many seconds the encoder put before the actual audio. The first packets
/// have them, and the index does not count them.
fn delay(track: &[u8]) -> io::Result<f64> {
    let (Some(mut edit), Some(mut media)) = (
        find(track, &[b"trak", b"edts", b"elst"]),
        find(track, &[b"trak", b"mdia", b"mdhd"]),
    ) else {
        return Ok(0.0);
    };
    let long = version(&mut edit)?;
    // Flags, the number of edits, and how much of the audio is to be heard.
    number(&mut edit, 7)?;
    number(&mut edit, long)?;
    let unused = 64 - 8 * long;
    let before = (number(&mut edit, long)? << unused) as i64 >> unused;
    let long = version(&mut media)?;
    // Flags, and when it was made and changed.
    number(&mut media, 3)?;
    number(&mut media, long)?;
    number(&mut media, long)?;
    let scale = number(&mut media, 4)?.max(1);
    // A negative number is for a track that begins later than others.
    Ok(before.max(0) as f64 / scale as f64)
}

impl Fragments {
    /// Read the index, ISO/IEC 14496-12 §8.16.3. `None` for a file that does
    /// not begin with one. Symphonia reads that as it is.
    pub fn find(reader: &GrowingReader) -> io::Result<Option<Self>> {
        let mut file = reader.clone();
        file.rewind()?;
        let (mut head, mut track) = (0, Vec::new());
        let index = loop {
            let size = number(&mut file, 4)?;
            let name = (number(&mut file, 4)? as u32).to_be_bytes();
            if size < 8 || !matches!(&name, b"ftyp" | b"moov" | b"sidx") {
                return Ok(None);
            }
            let mut atom = Vec::new();
            file.by_ref().take(size - 8).read_to_end(&mut atom)?;
            match &name {
                b"sidx" => break atom,
                b"moov" => track = atom,
                _ => {}
            }
            head += size;
        };
        let end = head + 8 + index.len() as u64;
        let file = &mut index.as_slice();
        let long = version(file)?;
        // Flags, and the track that this is about.
        number(file, 7)?;
        let scale = number(file, 4)?.max(1) as f64;
        // When the audio begins. Playback calls that zero.
        number(file, long)?;
        let mut offset = end.saturating_add(number(file, long)?);
        let mut time = 0;
        let mut index = vec![(-delay(&track)?, offset)];
        for _ in 0..number(file, 4)? as u16 {
            let size = number(file, 4)?;
            // The highest bit is for parts that are an index themselves.
            if size >> 31 != 0 {
                return Ok(None);
            }
            offset = offset.saturating_add(size);
            time += number(file, 4)?;
            index.push((time as f64 / scale, offset));
            // Every packet of audio can be the first.
            number(file, 4)?;
        }
        Ok((index.len() > 1).then(|| Self {
            reader: reader.clone(),
            head,
            index,
        }))
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.index[self.index.len() - 1].0)
    }

    /// The file as if it began with the fragment that plays at `position`, and
    /// the second in which that one begins.
    pub fn at(&self, position: Duration) -> io::Result<(Box<dyn MediaSource>, f64)> {
        let fragments = &self.index[..self.index.len() - 1];
        let next = fragments.partition_point(|(time, _)| *time <= position.as_secs_f64());
        let (time, offset) = fragments[next - 1];
        let (mut head, mut rest) = (self.reader.clone(), self.reader.clone());
        head.rewind()?;
        rest.seek(SeekFrom::Start(offset))?;
        let file = ReadOnlySource::new(head.take(self.head).chain(rest));
        Ok((Box::new(file), time))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::GrowingBuffer;

    fn atom(name: &[u8], contents: &[&[u8]]) -> Vec<u8> {
        let contents = contents.concat();
        let size = 8 + contents.len() as u32;
        [&size.to_be_bytes(), name, &contents].concat()
    }

    fn numbers<const N: usize>(numbers: [u32; N]) -> Vec<u8> {
        numbers.map(u32::to_be_bytes).concat()
    }

    /// Ten seconds in a single part.
    fn index(part: u32) -> Vec<u8> {
        let index = numbers([0, 1, 1000, 0, 0, 1, part, 10_000, 0]);
        atom(b"sidx", &[&index])
    }

    fn open(track: &[u8], rest: &[u8]) -> Option<Fragments> {
        let kind = atom(b"ftyp", &[b"dash"]);
        let file = [&kind, track, rest, &atom(b"mdat", &[&[0; 50]])].concat();
        Fragments::find(&GrowingBuffer::from_vec(file).reader()).unwrap()
    }

    #[test]
    fn a_file_without_a_plain_index_is_left_to_symphonia() {
        let track = atom(b"moov", &[&[0; 50]]);
        let found = open(&track, &index(58)).expect("an index");
        assert_eq!(found.duration(), Duration::from_secs(10));
        assert_eq!(found.head, 12 + track.len() as u64);
        // Its parts would be somewhere else.
        assert!(open(&track, &index(58 | 1 << 31)).is_none());
        assert!(open(&track, &[]).is_none());
        // Sizes that mean "to the end" and "see below" are for large files.
        for size in [0u32, 1] {
            let rest = [&size.to_be_bytes()[..], b"moov"].concat();
            assert!(open(&track, &rest).is_none());
        }
    }

    #[test]
    fn the_first_packets_begin_before_the_audio() {
        // Both versions of the numbers, for 0.5 s and for a later beginning.
        let long = |n: i64| numbers([(n >> 32) as u32, n as u32]);
        for (ticks, begin) in [(24_000, -0.5), (-1, 0.0)] {
            let short = numbers([0, 1, 9, ticks as u32]);
            let long = [numbers([1 << 24, 1]), long(9), long(ticks)].concat();
            let short_time = numbers([0, 0, 0, 48_000]);
            let long_time = numbers([1 << 24, 0, 0, 0, 0, 48_000]);
            for (edit, time) in [(short, short_time), (long, long_time)] {
                let edits = atom(b"edts", &[&atom(b"elst", &[&edit])]);
                let media = atom(b"mdia", &[&atom(b"mdhd", &[&time])]);
                let track = atom(b"trak", &[&atom(b"tkhd", &[]), &edits, &media]);
                let found = open(&atom(b"moov", &[&track]), &index(58)).unwrap();
                assert_eq!(found.at(Duration::ZERO).unwrap().1, begin);
                assert_eq!(found.duration(), Duration::from_secs(10));
            }
        }
    }
}
