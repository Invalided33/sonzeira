//! Benchmarks of what works on a lot of data: audio, covers and downloads.
//!
//! `cargo bench` compares with the previous run on the same computer. To also
//! decode a whole song, name its file: `SONG=song.webm cargo bench -- song`.

#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use egui::{Color32, ColorImage};
use esound_rs::audio::{Audio, Resampler};
use esound_rs::simd::{self, Frame};
use esound_rs::{cover, source::GrowingBuffer};
use std::hint::black_box;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// The same noise every time, between -1 and 1.
fn noise(count: usize) -> Vec<f32> {
    let mut seed = 1u32;
    let mut next = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    };
    (0..count).map(|_| next()).collect()
}

/// The loops of `src/simd.rs` over 20 ms of audio, next to the plain ones that
/// they replace.
fn bench_simd(c: &mut Criterion) {
    const FRAMES: usize = 960;
    let samples = noise(FRAMES * 2);
    let (left, right) = samples.split_at(FRAMES);
    let mut frames = samples.as_chunks::<2>().0.to_vec();

    let mut g = c.benchmark_group("interleave");
    g.throughput(Throughput::Elements(FRAMES as u64));
    g.bench_function("plain", |b| {
        b.iter(|| {
            let samples = black_box(left).iter().zip(black_box(right));
            for (frame, (&left, &right)) in frames.iter_mut().zip(samples) {
                *frame = [left, right];
            }
            black_box(&mut frames);
        });
    });
    g.bench_function("simd", |b| {
        b.iter(|| {
            simd::interleave(black_box(left), black_box(right), &mut frames);
            black_box(&mut frames);
        });
    });
    g.finish();

    // Up and down again, or the samples would fade to nothing, which some
    // processors are slow at.
    let volumes = [(0.5, 2.0), (2.0, 0.5)];
    let mut g = c.benchmark_group("volume");
    g.throughput(Throughput::Elements(FRAMES as u64));
    g.bench_function("plain", |b| {
        let mut turn = volumes.iter().cycle();
        b.iter(|| {
            let &(mut volume, to) = black_box(turn.next().unwrap());
            let step = (to - volume) / FRAMES as f32;
            for frame in &mut frames {
                volume += step;
                *frame = frame.map(|sample| sample * volume);
            }
            black_box(&mut frames);
        });
    });
    g.bench_function("simd", |b| {
        let mut turn = volumes.iter().cycle();
        b.iter(|| {
            let &(from, to) = black_box(turn.next().unwrap());
            simd::gain(&mut frames, from, to);
            black_box(&mut frames);
        });
    });
    g.finish();

    // What a single frame costs when the rate changes.
    let frames = samples.as_chunks::<2>().0;
    let (input, weights) = frames[..256].split_at(128);
    let mut g = c.benchmark_group("filter");
    g.throughput(Throughput::Elements(input.len() as u64));
    g.bench_function("plain", |b| {
        b.iter(|| {
            let mut sum: Frame = [0.0; 2];
            for (frame, weight) in black_box(input).iter().zip(black_box(weights)) {
                sum[0] += frame[0] * weight[0];
                sum[1] += frame[1] * weight[1];
            }
            sum
        });
    });
    g.bench_function("simd", |b| {
        b.iter(|| simd::weigh(black_box(input), black_box(weights)));
    });
    g.finish();

    let mut resampler = Resampler::new(44_100, 48_000);
    let mut g = c.benchmark_group("resampler");
    g.throughput(Throughput::Elements(FRAMES as u64));
    g.bench_function("44100_to_48000", |b| {
        b.iter(|| black_box(resampler.process(black_box(frames))).len());
    });
    g.finish();
}

/// A cover of the size that lists show, from the file to the screen.
fn bench_cover(c: &mut Criterion) {
    const SIZE: usize = 250;
    let pixels = noise(SIZE * SIZE).into_iter().enumerate();
    let pixels = pixels.map(|(i, noise)| {
        let (x, y) = ((i % SIZE) as f32, (i / SIZE) as f32);
        let (hue, saturation) = (x / SIZE as f32, y / SIZE as f32);
        egui::epaint::Hsva::new(hue, saturation, 0.8 + noise / 10.0, 1.0).into()
    });
    let picture = ColorImage::new([SIZE; 2], pixels.collect::<Vec<Color32>>());
    let rgb = picture.pixels().iter().flat_map(|p| [p.r(), p.g(), p.b()]);
    let rgb = image::RgbImage::from_raw(SIZE as u32, SIZE as u32, rgb.collect()).unwrap();
    let mut file = Cursor::new(Vec::new());
    rgb.write_to(&mut file, image::ImageFormat::Jpeg).unwrap();

    let mut g = c.benchmark_group("cover");
    g.throughput(Throughput::Elements((SIZE * SIZE) as u64));
    g.bench_function("decode", |b| {
        b.iter(|| cover::decode_jpeg(black_box(file.get_ref())).unwrap());
    });
    g.bench_function("tint", |b| b.iter(|| cover::tint(black_box(&picture))));
    g.finish();
}

/// Everything between a song's file and the queue that the output plays from.
fn bench_song(c: &mut Criterion) {
    let Some(path) = std::env::var_os("SONG") else {
        return;
    };
    let buffer = GrowingBuffer::from_vec(std::fs::read(path).expect("read SONG"));
    let decode = || {
        let mut audio = Audio::open(buffer.reader()).expect("open SONG");
        let mut count = 0;
        while let Some(frames) = audio.read() {
            count += black_box(frames).len();
        }
        count
    };
    let mut g = c.benchmark_group("song");
    g.throughput(Throughput::Elements(decode() as u64));
    g.sample_size(10);
    g.bench_function("decode", |b| b.iter(decode));
    g.finish();
}

/// Simulate what symphonia does: open the reader, read a small header,
/// seek to a late offset to peek at the end of the file, seek back, then
/// stream the whole thing in ~8 KiB chunks (what BufReader does).
fn bench_reader_sequential(c: &mut Criterion) {
    let total = 2_500_000; // typical 3-min AAC m4a size
    let payload = vec![0xABu8; total];
    let buf = GrowingBuffer::from_vec(payload);

    let mut g = c.benchmark_group("growing_reader");
    g.throughput(Throughput::Bytes(total as u64));
    g.bench_function("sequential_8k", |b| {
        b.iter(|| {
            let mut r = buf.reader();
            let mut header = [0u8; 32];
            r.read_exact(&mut header).unwrap();
            r.seek(SeekFrom::End(0)).unwrap();
            r.seek(SeekFrom::Start(0)).unwrap();
            let mut chunk = [0u8; 8 * 1024];
            let mut total_read = 0usize;
            loop {
                match r.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => total_read += n,
                    Err(e) => panic!("{e}"),
                }
            }
            black_box(total_read);
        });
    });
    g.finish();
}

/// What it would cost to copy the ranges of a song instead of keeping the
/// memory that they arrive in. Without the network.
fn bench_buffer_growth(c: &mut Criterion) {
    const CHUNK: usize = 512 * 1024;
    const TOTAL: usize = 6 * CHUNK;
    let chunks: Vec<_> = (0..6).map(|i| bytes::Bytes::from(vec![i; CHUNK])).collect();
    let mut g = c.benchmark_group("growing_buffer_append");
    g.throughput(Throughput::Bytes(TOTAL as u64));
    for owned in [false, true] {
        g.bench_function(
            if owned {
                "shared_ranges"
            } else {
                "copied_ranges"
            },
            |b| {
                b.iter(|| {
                    let buf = GrowingBuffer::with_capacity(TOTAL);
                    for chunk in &chunks {
                        let chunk = black_box(chunk);
                        buf.append(if owned {
                            chunk.clone()
                        } else {
                            bytes::Bytes::copy_from_slice(chunk)
                        });
                    }
                    buf.seal();
                    black_box(buf);
                });
            },
        );
    }
    g.finish();
}

/// Writer + reader in different threads — exercises the Condvar wait
/// path, as when a song plays while it is still arriving.
fn bench_reader_concurrent(c: &mut Criterion) {
    let total = 2_500_000;
    let chunks = 30;
    let chunk_sz = total / chunks;

    let mut g = c.benchmark_group("growing_reader");
    g.throughput(Throughput::Bytes(total as u64));
    g.bench_function("concurrent_producer_consumer", |b| {
        b.iter(|| {
            let buf = Arc::new(GrowingBuffer::new());
            let buf_w = Arc::clone(&buf);
            let writer = thread::spawn(move || {
                for _ in 0..chunks {
                    buf_w.append(vec![0xABu8; chunk_sz]);
                    // Small gap to let the reader run in parallel; this
                    // mirrors how ranges arrive over the network.
                    thread::sleep(Duration::from_micros(50));
                }
                buf_w.seal();
            });
            let mut r = buf.reader();
            let mut chunk = [0u8; 8 * 1024];
            let mut total_read = 0usize;
            loop {
                match r.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => total_read += n,
                    Err(e) => panic!("{e}"),
                }
            }
            writer.join().unwrap();
            black_box(total_read);
        });
    });
    g.finish();
}

criterion_group!(
    benches,
    bench_simd,
    bench_cover,
    bench_song,
    bench_reader_sequential,
    bench_buffer_growth,
    bench_reader_concurrent,
);
criterion_main!(benches);
