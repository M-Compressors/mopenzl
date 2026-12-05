//! mopenzl's decoder against OpenZL v0.3.0's `ZL_decompress`.
//!
//! Every case decodes the same reference frame with both implementations
//! after checking that both regenerate the input. The C side sizes its
//! output from the frame header, as `ZL_decompress` callers do; the Rust
//! side decodes into a reused slice. A streaming group drives a
//! `DecoderSession` with 64 KiB pieces of a segmented frame. A typed group
//! decodes multi-output numeric frames with fresh and with refilled outputs.

mod support;

use hotpath::criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use mopenzl::input::{Input, Numbers};
use mopenzl::{Compressor, DecodeOperation, DecoderStatus, Decompressor};
use std::hint::black_box;

fn decompress(c: &mut Criterion) {
    let mut group = c.benchmark_group("decompress");
    for (name, input) in support::corpora() {
        for level in [1, 6] {
            let params = openzl_ffi::Params {
                level,
                ..Default::default()
            };
            let frame = openzl_ffi::compress(&input, params).expect("reference frame");
            let mut decoder = Decompressor::default();
            assert_eq!(decoder.decompress(&frame).expect("rust"), input);
            assert_eq!(openzl_ffi::decompress(&frame).expect("c"), input);
            group.throughput(Throughput::Bytes(input.len() as u64));
            let mut out = vec![0u8; input.len()];
            let id = format!("{name}/L{level}");
            group.bench_function(BenchmarkId::new("rust", &id), |b| {
                b.iter(|| {
                    decoder
                        .decompress_to_slice(black_box(&frame), &mut out)
                        .expect("rust")
                });
            });
            let mut spare: Vec<u8> = Vec::with_capacity(input.len());
            group.bench_function(BenchmarkId::new("rust-uninit", &id), |b| {
                b.iter(|| {
                    decoder
                        .decompress_to_uninit(black_box(&frame), spare.spare_capacity_mut())
                        .expect("rust")
                });
            });
            group.bench_function(BenchmarkId::new("rust-vec", &id), |b| {
                b.iter(|| decoder.decompress(black_box(&frame)).expect("rust"));
            });
            group.bench_function(BenchmarkId::new("c", &id), |b| {
                b.iter(|| openzl_ffi::decompress(black_box(&frame)).expect("c"));
            });
        }
    }
    group.finish();
}

fn stream(c: &mut Criterion) {
    let mut group = c.benchmark_group("decompress-stream");
    for (name, input) in support::corpora() {
        let params = openzl_ffi::Params {
            chunk_size: 64 << 10,
            ..Default::default()
        };
        let frame = openzl_ffi::compress(&input, params).expect("reference frame");
        let mut decoder = Decompressor::default();
        let mut buffer = vec![0u8; 1 << 17];
        let mut run = |decoder: &mut Decompressor| {
            let mut content = Vec::with_capacity(input.len());
            let mut session = decoder.start();
            let mut pieces = frame.chunks(64 << 10).peekable();
            let mut piece: &[u8] = pieces.next().unwrap_or_default();
            loop {
                let operation = if pieces.peek().is_none() {
                    DecodeOperation::Finish
                } else {
                    DecodeOperation::Process
                };
                let progress = session
                    .process(piece, &mut buffer, operation)
                    .expect("decode");
                piece = &piece[progress.consumed..];
                content.extend_from_slice(&buffer[..progress.produced]);
                match progress.status {
                    DecoderStatus::Finished => return content,
                    DecoderStatus::NeedsInput if piece.is_empty() => {
                        piece = pieces.next().unwrap_or_default();
                    }
                    _ => {}
                }
            }
        };
        assert_eq!(run(&mut decoder), input);
        group.throughput(Throughput::Bytes(input.len() as u64));
        group.bench_function(BenchmarkId::new("rust-session", name), |b| {
            b.iter(|| run(&mut decoder));
        });
    }
    group.finish();
}

/// A two-output numeric frame shaped like a time series: an 8-byte time
/// axis and `rows * 16` 4-byte values, slowly varying per column.
fn series_frame(rows: u32) -> Vec<u8> {
    let times: Vec<u8> = (0..i64::from(rows))
        .flat_map(|i| (1_700_000_000_000 + i * 60_000).to_le_bytes())
        .collect();
    let values: Vec<u8> = (0..rows * 16)
        .flat_map(|i| ((i % rows) / 7 + (i / rows) * 1000).to_le_bytes())
        .collect();
    Compressor::default()
        .compress_inputs(&[
            Input::from(Numbers::try_from((&times[..], 8)).expect("times")),
            Input::from(Numbers::try_from((&values[..], 4)).expect("values")),
        ])
        .expect("frame")
}

/// Typed decoding of multi-output numeric frames, below and above the
/// 16 MiB default chunk: `decompress_typed` (fresh outputs),
/// `decompress_typed_into` (outputs refilled across iterations) and the
/// reference's `ZL_DCtx_decompressMultiTBuffer` with library-allocated
/// outputs.
///
/// `rust-typed` drops the returned outputs inside the timed closure, while
/// `rust-typed-into` keeps them for the next iteration: the comparison is
/// end to end, since freeing (and faulting fresh blocks in again) is the
/// cost `decompress_typed_into` removes.
fn typed(c: &mut Criterion) {
    let mut group = c.benchmark_group("decompress-typed");
    for rows in [1u32 << 16, 3 << 17] {
        let frame = series_frame(rows);
        let mut decoder = Decompressor::default();
        let expected = decoder.decompress_typed(&frame).expect("rust");
        let reference = openzl_ffi::graph::decompress(&frame).expect("c");
        assert_eq!(expected.len(), reference.len());
        for (ours, theirs) in expected.iter().zip(&reference) {
            assert_eq!(ours.content(), theirs.bytes);
        }
        let mut outputs = Vec::new();
        decoder
            .decompress_typed_into(&frame, &mut outputs)
            .expect("rust");
        assert_eq!(outputs, expected);
        let size: usize = expected.iter().map(|out| out.content().len()).sum();
        group.throughput(Throughput::Bytes(size as u64));
        let id = format!("series/{}MiB", size >> 20);
        group.bench_function(BenchmarkId::new("rust-typed", &id), |b| {
            b.iter(|| decoder.decompress_typed(black_box(&frame)).expect("rust"));
        });
        group.bench_function(BenchmarkId::new("rust-typed-into", &id), |b| {
            b.iter(|| {
                decoder
                    .decompress_typed_into(black_box(&frame), &mut outputs)
                    .expect("rust");
            });
        });
        group.bench_function(BenchmarkId::new("c", &id), |b| {
            b.iter(|| openzl_ffi::graph::decompress(black_box(&frame)).expect("c"));
        });
    }
    group.finish();
}

criterion_group!(benches, decompress, stream, typed);
criterion_main!(benches);
