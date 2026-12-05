//! `Decompressor::decompress_typed_into`: outputs refilled across frames.
#![cfg(all(
    feature = "compression",
    feature = "decompression",
    feature = "all-codecs"
))]

use mopenzl::input::{Input, Numbers};
use mopenzl::{
    ChunkSize, Chunking, Compressor, DataType, Decompressor, EncoderConfig, TypedOutput,
};

/// A two-output numeric frame shaped like a time series: an 8-byte time
/// axis and `rows * 16` 4-byte values, written in `chunk`-byte chunks.
fn series(rows: u32, seed: u32, chunk: ChunkSize) -> Vec<u8> {
    let times: Vec<u8> = (0..i64::from(rows))
        .flat_map(|i| (1_700_000_000_000 + i * 60_000).to_le_bytes())
        .collect();
    let values: Vec<u8> = (0..rows * 16)
        .flat_map(|i| (i % 97 + seed).to_le_bytes())
        .collect();
    let mut compressor =
        Compressor::builder(EncoderConfig::default().with_chunking(Chunking::Fixed(chunk)))
            .build()
            .unwrap();
    compressor
        .compress_inputs(&[
            Input::from(Numbers::try_from((&times[..], 8)).unwrap()),
            Input::from(Numbers::try_from((&values[..], 4)).unwrap()),
        ])
        .unwrap()
}

fn content_addresses(outputs: &[TypedOutput]) -> Vec<*const u8> {
    outputs.iter().map(|out| out.content().as_ptr()).collect()
}

#[test]
fn refilled_outputs_equal_fresh_ones_across_chunks() {
    let mut decoder = Decompressor::default();
    let mut outputs = Vec::new();
    for chunk in [ChunkSize::MIN, ChunkSize::DEFAULT] {
        for (rows, seed) in [(4096, 0), (4096, 5), (100, 1), (6000, 2)] {
            let frame = series(rows, seed, chunk);
            decoder.decompress_typed_into(&frame, &mut outputs).unwrap();
            let fresh = Decompressor::default().decompress_typed(&frame).unwrap();
            assert_eq!(outputs, fresh, "{rows} rows, seed {seed}");
            assert_eq!(outputs[1].len(), rows as usize * 16);
        }
    }
}

/// An output takes the decoder's stream buffer and hands its former one to
/// the stream, so with a steady frame shape the same two buffers per output
/// alternate between the caller and the decoder: no call allocates afresh.
#[test]
fn a_steady_shape_alternates_two_buffers_per_output() {
    for chunk in [ChunkSize::MIN, ChunkSize::DEFAULT] {
        let frames = [series(4096, 3, chunk), series(4096, 4, chunk)];
        let mut decoder = Decompressor::default();
        let mut outputs = Vec::new();
        let mut addresses = Vec::new();
        for frame in frames.iter().cycle().take(8) {
            decoder.decompress_typed_into(frame, &mut outputs).unwrap();
            assert_eq!(
                outputs,
                Decompressor::default().decompress_typed(frame).unwrap()
            );
            addresses.push(content_addresses(&outputs));
        }
        for call in 4..8 {
            assert_eq!(
                addresses[call],
                addresses[call - 2],
                "call {call} refills the buffers of call {}",
                call - 2
            );
        }
    }
}

#[test]
fn outputs_take_the_frame_shape() {
    let mut decoder = Decompressor::default();
    let mut outputs = vec![TypedOutput::default(); 5];
    decoder
        .decompress_typed_into(&series(10, 0, ChunkSize::DEFAULT), &mut outputs)
        .unwrap();
    assert_eq!(outputs.len(), 2, "extra entries are dropped");
    assert!(
        outputs
            .iter()
            .all(|out| out.data_type() == DataType::Numeric)
    );
    assert_eq!((outputs[0].width(), outputs[1].width()), (8, 4));

    let serial = Compressor::default()
        .compress(b"one serial output")
        .unwrap();
    decoder
        .decompress_typed_into(&serial, &mut outputs)
        .unwrap();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].data_type(), DataType::Serial);
    assert_eq!(outputs[0].content(), b"one serial output");
}

#[test]
fn a_failed_decode_leaves_reusable_outputs() {
    let frame = series(512, 0, ChunkSize::DEFAULT);
    let mut decoder = Decompressor::default();
    let mut outputs = Vec::new();
    decoder.decompress_typed_into(&frame, &mut outputs).unwrap();
    assert!(
        decoder
            .decompress_typed_into(&frame[..frame.len() - 1], &mut outputs)
            .is_err()
    );
    decoder.decompress_typed_into(&frame, &mut outputs).unwrap();
    assert_eq!(
        outputs,
        Decompressor::default().decompress_typed(&frame).unwrap()
    );
}
