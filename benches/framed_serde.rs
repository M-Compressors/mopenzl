//! Columnar `serde` rows versus the C encoder/decoder on the same columns.
//!
//! The Rust side runs end to end: shredding rows into columns, compressing one
//! frame per block and framing them, and the reverse into typed rows. The C
//! API has neither `serde` nor the container, so its times cover only the
//! frames of the same columns (with `compress_generic`, which the Rust frames
//! match byte for byte). A row-major byte layout of the same rows, compressed
//! as one serial input, gives the size a non-columnar format would reach; for
//! `serde_json::Value` rows that layout is the JSON text itself.

use hotpath::criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress};
use mopenzl::framing::{FramedCompressor, FramedDecompressor};
use mopenzl::input::{Input, Numbers, Records, Strings};
use mopenzl::{Compressor, DataType, Decompressor, TypedOutput};
use openzl_ffi::graph::{self, Graph, Input as CInput};
use serde::{Deserialize, Serialize};
use std::hint::black_box;

const GRAPH_COMPRESS_GENERIC: u32 = 13;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

/// A structured log line: mixed numbers, low-cardinality strings, an enum,
/// an optional field and a short list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct LogLine {
    at: u64,
    level: Level,
    host: String,
    path: String,
    status: u16,
    latency_us: u32,
    bytes: Option<u64>,
    tags: Vec<u16>,
}

/// A sensor sample: numeric columns only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Sample {
    sensor: u32,
    at: u64,
    value: f64,
    quality: u8,
}

/// Deterministic xorshift noise.
struct Noise(u32);

impl Noise {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
}

fn logs(rows: usize) -> Vec<LogLine> {
    let mut noise = Noise(0x9E37_79B9);
    let levels = [
        Level::Info,
        Level::Info,
        Level::Info,
        Level::Debug,
        Level::Warn,
        Level::Error,
    ];
    let paths = [
        "/",
        "/api/v1/users",
        "/api/v1/orders",
        "/static/app.js",
        "/health",
    ];
    (0..rows)
        .map(|i| {
            let r = noise.next();
            LogLine {
                at: 1_700_000_000_000 + i as u64 * 17 + u64::from(r % 13),
                level: levels[r as usize % levels.len()].clone(),
                host: format!("web-{:02}", r % 12),
                path: paths[(r >> 8) as usize % paths.len()].to_string(),
                status: [200, 200, 200, 304, 404, 500][(r >> 4) as usize % 6],
                latency_us: 200 + (r >> 12) % 5000,
                bytes: (!r.is_multiple_of(4)).then(|| u64::from(r >> 20)),
                tags: (0..r % 3).map(|t| (t * 7 + r % 5) as u16).collect(),
            }
        })
        .collect()
}

/// Log lines as `serde_json::Value` objects, as read from JSON logs: string
/// keys, values of mixed types, and keys present in only some rows.
fn json_logs(rows: usize) -> Vec<serde_json::Value> {
    logs(rows)
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let mut value = serde_json::to_value(&line).expect("json");
            let object = value.as_object_mut().expect("object");
            if i % 7 == 0 {
                object.insert("trace".into(), format!("{:016x}", i * 2_654_435_761).into());
            }
            if line.status >= 400 {
                object.insert("error".into(), serde_json::json!({"retry": i % 3 == 0}));
            }
            value
        })
        .collect()
}

fn samples(rows: usize) -> Vec<Sample> {
    let mut noise = Noise(0x1234_5678);
    (0..rows)
        .map(|i| Sample {
            sensor: (i % 64) as u32,
            at: 1_700_000_000 + (i / 64) as u64,
            value: 20.0 + f64::from(noise.next() % 1000) / 100.0,
            quality: u8::from(noise.next().is_multiple_of(4)),
        })
        .collect()
}

/// A row-major layout like `bincode`'s: fields in order, fixed-width
/// little-endian numbers, length-prefixed strings and lists.
trait RowMajor {
    fn write(&self, out: &mut Vec<u8>);
}

impl RowMajor for LogLine {
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.at.to_le_bytes());
        out.extend_from_slice(&(self.level.clone() as u32).to_le_bytes());
        for text in [&self.host, &self.path] {
            out.extend_from_slice(&(text.len() as u64).to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out.extend_from_slice(&self.status.to_le_bytes());
        out.extend_from_slice(&self.latency_us.to_le_bytes());
        match self.bytes {
            None => out.push(0),
            Some(bytes) => {
                out.push(1);
                out.extend_from_slice(&bytes.to_le_bytes());
            }
        }
        out.extend_from_slice(&(self.tags.len() as u64).to_le_bytes());
        for tag in &self.tags {
            out.extend_from_slice(&tag.to_le_bytes());
        }
    }
}

/// JSON text, one object per line.
impl RowMajor for serde_json::Value {
    fn write(&self, out: &mut Vec<u8>) {
        serde_json::to_writer(&mut *out, self).expect("json");
        out.push(b'\n');
    }
}

impl RowMajor for Sample {
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.sensor.to_le_bytes());
        out.extend_from_slice(&self.at.to_le_bytes());
        out.extend_from_slice(&self.value.to_bits().to_le_bytes());
        out.push(self.quality);
    }
}

/// The Rust input of a decoded column.
fn input(output: &TypedOutput) -> Input<'_> {
    match output.data_type() {
        DataType::Numeric => Numbers::try_from((output.content(), output.width()))
            .expect("numbers")
            .into(),
        DataType::Struct => Records::try_from((output.content(), output.width()))
            .expect("records")
            .into(),
        DataType::String => Strings::try_from((output.content(), output.string_lens()))
            .expect("strings")
            .into(),
        _ => output.content().into(),
    }
}

fn bench_rows<T>(c: &mut Criterion, name: &str, rows: &[T])
where
    T: Serialize + for<'de> Deserialize<'de> + RowMajor + PartialEq + std::fmt::Debug,
{
    let mut group = c.benchmark_group("framed-serde");
    let block = BlockSize::default();
    let mut encoder = FramedCompressor::new(Default::default()).expect("encoder");
    let mut decoder = FramedDecompressor::new(Default::default()).expect("decoder");
    let container = encoder.compress_rows(rows, block).expect("encode");
    let decoded: Vec<T> = decoder.decompress_rows(&container).expect("decode");
    assert_eq!(decoded, rows);

    // The same columns, through the C encoder; verify byte identity.
    let resources = decoder.decompress(&container).expect("decode").resources;
    let columns: Vec<Vec<CInput<'_>>> = resources
        .iter()
        .map(|resource| {
            resource
                .outputs
                .iter()
                .map(|output| match output.data_type() {
                    DataType::Numeric => CInput::Numeric {
                        bytes: output.content(),
                        width: output.width(),
                    },
                    DataType::Struct => CInput::Struct {
                        bytes: output.content(),
                        width: output.width(),
                    },
                    DataType::String => CInput::String {
                        bytes: output.content(),
                        lens: output.string_lens(),
                    },
                    _ => CInput::Serial(output.content()),
                })
                .collect()
        })
        .collect();
    let generic = Graph::Id(GRAPH_COMPRESS_GENERIC);
    let c_frames: Vec<Vec<u8>> = columns
        .iter()
        .map(|inputs| graph::compress(inputs, &generic, &[]).expect("C frame"))
        .collect();
    for (resource, frame) in resources.iter().zip(&c_frames) {
        let start = resource.info.offset as usize;
        let end = start + resource.info.length as usize;
        assert!(
            container[start..end].ends_with(frame),
            "frame differs from C"
        );
        assert_eq!(
            graph::decompress(frame).expect("C decode").len(),
            resource.outputs.len()
        );
    }

    let mut row_major = Vec::new();
    for row in rows {
        row.write(&mut row_major);
    }
    let serial = openzl_ffi::compress(&row_major, Default::default()).expect("C serial");
    let column_bytes: usize = resources
        .iter()
        .flat_map(|r| &r.outputs)
        .map(|o| o.content().len() + 4 * o.string_lens().len())
        .sum();
    println!(
        "{name}: {} rows, row-major {} B -> {} B serial OpenZL ({:.2}x); \
         columns {} B -> {} B container ({:.2}x), {} resources",
        rows.len(),
        row_major.len(),
        serial.len(),
        row_major.len() as f64 / serial.len() as f64,
        column_bytes,
        container.len(),
        row_major.len() as f64 / container.len() as f64,
        resources.len(),
    );

    group.throughput(Throughput::Bytes(row_major.len() as u64));
    group.bench_function(BenchmarkId::new("rust-compress-rows", name), |b| {
        b.iter(|| {
            encoder
                .compress_rows(black_box(rows), block)
                .expect("encode")
        });
    });
    let rust_columns: Vec<Vec<Input<'_>>> = resources
        .iter()
        .map(|resource| resource.outputs.iter().map(input).collect())
        .collect();
    let mut raw = Compressor::default();
    for (inputs, frame) in rust_columns.iter().zip(&c_frames) {
        assert_eq!(&raw.compress_inputs(inputs).expect("frame"), frame);
    }
    group.bench_function(BenchmarkId::new("rust-compress-columns", name), |b| {
        b.iter(|| {
            rust_columns
                .iter()
                .map(|inputs| raw.compress_inputs(black_box(inputs)).expect("encode"))
                .collect::<Vec<_>>()
        });
    });
    group.bench_function(BenchmarkId::new("c-compress-columns", name), |b| {
        b.iter(|| {
            columns
                .iter()
                .map(|inputs| graph::compress(black_box(inputs), &generic, &[]).expect("C"))
                .collect::<Vec<_>>()
        });
    });
    group.bench_function(BenchmarkId::new("c-compress-row-major", name), |b| {
        b.iter(|| openzl_ffi::compress(black_box(&row_major), Default::default()).expect("C"));
    });
    group.bench_function(BenchmarkId::new("rust-decompress-rows", name), |b| {
        b.iter(|| {
            decoder
                .decompress_rows::<T>(black_box(&container))
                .expect("decode")
        });
    });
    let mut raw_decoder = Decompressor::default();
    group.bench_function(BenchmarkId::new("rust-decompress-columns", name), |b| {
        b.iter(|| {
            c_frames
                .iter()
                .map(|frame| {
                    raw_decoder
                        .decompress_typed(black_box(frame))
                        .expect("decode")
                })
                .collect::<Vec<_>>()
        });
    });
    group.bench_function(BenchmarkId::new("c-decompress-columns", name), |b| {
        b.iter(|| {
            c_frames
                .iter()
                .map(|frame| graph::decompress(black_box(frame)).expect("C"))
                .collect::<Vec<_>>()
        });
    });
    group.finish();
}

fn framed_serde(c: &mut Criterion) {
    bench_rows(c, "logs-1k", &logs(1_000));
    bench_rows(c, "logs-100k", &logs(100_000));
    bench_rows(c, "samples-1k", &samples(1_000));
    bench_rows(c, "samples-200k", &samples(200_000));
    bench_rows(c, "json-logs-1k", &json_logs(1_000));
    bench_rows(c, "json-logs-100k", &json_logs(100_000));
}

criterion_group!(benches, framed_serde);
criterion_main!(benches);
