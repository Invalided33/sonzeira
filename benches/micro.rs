//! Benchmarks of the buffer between the transfer and the decoder.
//!
//! `cargo bench` compares with the previous run on the same computer.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use esound_rs::source::GrowingBuffer;
use std::hint::black_box;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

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

/// Compare borrowed bytes (copy required) to retaining HTTP range
/// allocations. Network I/O is excluded from both measurements.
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
                        if owned {
                            buf.append_bytes(black_box(chunk.clone()));
                        } else {
                            buf.append(black_box(chunk));
                        }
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
                    buf_w.append(&vec![0xABu8; chunk_sz]);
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
    bench_reader_sequential,
    bench_buffer_growth,
    bench_reader_concurrent,
);
criterion_main!(benches);
