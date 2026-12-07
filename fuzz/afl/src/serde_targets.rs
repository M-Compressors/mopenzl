//! Bounded, engine-neutral targets for the columnar `serde` layer.

use std::collections::BTreeMap;
use std::io::Cursor;

use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress, SerdeError, columns};
use mopenzl::framing::{FramedCompressor, FramedDecodeConfig, FramedDecompressor, FramingConfig};
use mopenzl::{DecodeLimits, DecoderConfig};
use serde::{Deserialize, Serialize};

/// Every column kind and shape of the layout: scalars of each width, strings,
/// bytes, options, sequences, maps, enums with every variant form, unit and
/// nested products, skipped fields, places that change shape (untagged and
/// internally tagged enums), maps keyed by names, and `#[columns]` field
/// numbers and codecs.
#[columns]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Row {
    flag: bool,
    small: (i8, u8, i16, u16),
    medium: (i32, u32, char),
    wide: (i64, u64, f64),
    huge: (i128, u128, f32),
    text: String,
    #[serde(with = "bytes")]
    blob: Vec<u8>,
    maybe: Option<Option<u16>>,
    list: Vec<Option<i32>>,
    map: BTreeMap<u8, String>,
    choice: Choice,
    nested: Vec<Vec<Choice>>,
    unit: (),
    #[serde(skip_serializing_if = "Option::is_none", default)]
    sparse: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    loose: Vec<Loose>,
    event: Event,
    attrs: BTreeMap<String, Loose>,
    #[column(id = 1, codec = "zstd")]
    numbered: Vec<u32>,
    #[column(id = 2, codec = "field_lz")]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    coded: Option<u16>,
    #[column(codec = "store")]
    stored: Choice,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Loose {
    Number(u64),
    Text(String),
    Pair(i8, i8),
}

#[columns]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    Start {
        #[column(id = 9)]
        at: u64,
    },
    Stop {
        code: i32,
        reason: Option<String>,
    },
    Ping,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Choice {
    Empty,
    Number(u32),
    Pair(i16, String),
    Fields { x: f32, y: Vec<u8> },
}

/// `Vec<u8>` through `serialize_bytes`, the `Bytes` column kind.
mod bytes {
    use serde::de::{Deserializer, Visitor};
    use serde::ser::Serializer;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        struct Bytes;
        impl Visitor<'_> for Bytes {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                Ok(v.to_vec())
            }
        }
        deserializer.deserialize_byte_buf(Bytes)
    }
}

/// Reads values from the fuzz input, then zeros.
struct Source<'a> {
    data: &'a [u8],
}

impl Source<'_> {
    fn byte(&mut self) -> u8 {
        let (&first, rest) = self.data.split_first().unwrap_or((&0, &[]));
        self.data = rest;
        first
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        std::array::from_fn(|_| self.byte())
    }

    fn len(&mut self, max: u8) -> usize {
        usize::from(self.byte() % (max + 1))
    }

    fn text(&mut self) -> String {
        let len = self.len(12);
        (0..len)
            .map(|_| char::from(b'a' + self.byte() % 26))
            .collect()
    }

    fn choice(&mut self) -> Choice {
        match self.byte() % 4 {
            0 => Choice::Empty,
            1 => Choice::Number(u32::from_le_bytes(self.array())),
            2 => Choice::Pair(i16::from_le_bytes(self.array()), self.text()),
            _ => Choice::Fields {
                x: f32::from_le_bytes(self.array()),
                y: (0..self.len(6)).map(|_| self.byte()).collect(),
            },
        }
    }

    fn loose(&mut self) -> Loose {
        match self.byte() % 3 {
            0 => Loose::Number(u64::from_le_bytes(self.array())),
            1 => Loose::Text(self.text()),
            _ => Loose::Pair(
                i8::from_le_bytes(self.array()),
                i8::from_le_bytes(self.array()),
            ),
        }
    }

    fn event(&mut self) -> Event {
        match self.byte() % 3 {
            0 => Event::Start {
                at: u64::from_le_bytes(self.array()),
            },
            1 => Event::Stop {
                code: i32::from_le_bytes(self.array()),
                reason: (self.byte() & 1 == 1).then(|| self.text()),
            },
            _ => Event::Ping,
        }
    }

    fn row(&mut self) -> Row {
        Row {
            flag: self.byte() & 1 == 1,
            small: (
                i8::from_le_bytes(self.array()),
                self.byte(),
                i16::from_le_bytes(self.array()),
                u16::from_le_bytes(self.array()),
            ),
            medium: (
                i32::from_le_bytes(self.array()),
                u32::from_le_bytes(self.array()),
                char::from_u32(u32::from_le_bytes(self.array()) % 0x11_0000).unwrap_or('?'),
            ),
            wide: (
                i64::from_le_bytes(self.array()),
                u64::from_le_bytes(self.array()),
                f64::from_le_bytes(self.array()),
            ),
            huge: (
                i128::from_le_bytes(self.array()),
                u128::from_le_bytes(self.array()),
                f32::from_le_bytes(self.array()),
            ),
            text: self.text(),
            blob: (0..self.len(16)).map(|_| self.byte()).collect(),
            maybe: match self.byte() % 3 {
                0 => None,
                1 => Some(None),
                _ => Some(Some(u16::from_le_bytes(self.array()))),
            },
            list: (0..self.len(5))
                .map(|_| (self.byte() & 1 == 1).then(|| i32::from_le_bytes(self.array())))
                .collect(),
            map: (0..self.len(4))
                .map(|_| (self.byte(), self.text()))
                .collect(),
            choice: self.choice(),
            nested: (0..self.len(3))
                .map(|_| (0..self.len(3)).map(|_| self.choice()).collect())
                .collect(),
            unit: (),
            sparse: (self.byte() & 1 == 1).then(|| u32::from_le_bytes(self.array())),
            loose: (0..self.len(3)).map(|_| self.loose()).collect(),
            event: self.event(),
            attrs: (0..self.len(4))
                .map(|_| (self.text(), self.loose()))
                .collect(),
            numbered: (0..self.len(4))
                .map(|_| u32::from_le_bytes(self.array()))
                .collect(),
            coded: (self.byte() & 1 == 1).then(|| u16::from_le_bytes(self.array())),
            stored: self.choice(),
        }
    }
}

fn decoder() -> FramedDecompressor {
    FramedDecompressor::new(FramedDecodeConfig {
        framing: FramingConfig {
            max_resources: 128,
            max_frame_bytes: 1 << 20,
            max_metadata_bytes: 4096,
            max_output_bytes: 1 << 20,
            max_container_bytes: 2 << 20,
        },
        decoder: DecoderConfig::default()
            .with_limits(DecodeLimits::default().with_max_output_bytes(Some(1 << 20))),
    })
    .expect("valid config")
}

/// A decoder for this encoder's own output. The limits of `decoder()` guard
/// against hostile containers; a valid container can exceed them (a small
/// block size makes many resources, a large one a long descriptor), so
/// round-trip oracles read with the defaults.
fn trusted() -> FramedDecompressor {
    FramedDecompressor::new(Default::default()).expect("default config")
}

fn encode(rows: &[Row], block: BlockSize) -> Vec<u8> {
    FramedCompressor::new(Default::default())
        .expect("encoder")
        .compress_rows(rows, block)
        .expect("encode")
}

/// The same failure class from two decoding paths.
fn same_outcome(one_shot: &Result<Vec<Row>, SerdeError>, streamed: &Result<Vec<Row>, SerdeError>) {
    match (one_shot, streamed) {
        (Ok(a), Ok(b)) => assert_eq!(a.len(), b.len()),
        (Err(_), Err(_)) => {}
        other => panic!("one-shot/streaming disagreement: {other:?}"),
    }
}

/// Arbitrary container bytes read as rows: no panic, the one-shot and
/// streaming readers agree, decoded rows re-encode deterministically, and
/// the schema-driven reader (`IgnoredAny`, through `deserialize_any`) walks
/// any stored layout without panicking.
pub fn serde_decode(data: &[u8]) {
    let data = &data[..data.len().min(2 << 20)];
    let one_shot = decoder().decompress_rows::<Row>(data);
    let mut owner = decoder();
    let streamed = owner
        .rows_reader::<_, Row>(Cursor::new(data))
        .collect::<Result<Vec<_>, _>>();
    same_outcome(&one_shot, &streamed);
    let _ = decoder().decompress_value::<Row>(data);
    let _ = decoder().decompress_rows::<serde::de::IgnoredAny>(data);
    if let Ok(rows) = one_shot {
        let bytes = encode(&rows, BlockSize::default());
        let again: Vec<Row> = trusted().decompress_rows(&bytes).expect("re-encoded rows");
        assert_eq!(encode(&again, BlockSize::default()), bytes);
    }
}

/// The block size and rows `serde_roundtrip` builds from its input.
fn rows_of(data: &[u8]) -> (BlockSize, Vec<Row>) {
    let data = &data[..data.len().min(64 << 10)];
    let mut source = Source { data };
    let block = BlockSize::from(usize::from(u16::from_le_bytes(source.array())));
    let mut rows = Vec::new();
    while !source.data.is_empty() && rows.len() < 256 {
        rows.push(source.row());
    }
    (block, rows)
}

/// The container `serde_roundtrip` writes for `data`: a seed for
/// `serde_decode`.
pub fn container_of(data: &[u8]) -> Vec<u8> {
    let (block, rows) = rows_of(data);
    encode(&rows, block)
}

/// Rows built from the input: they round-trip, the writer matches
/// `compress_rows`, and every resource frame decodes in the C library.
pub fn serde_roundtrip(data: &[u8]) {
    let (block, rows) = rows_of(data);
    let bytes = encode(&rows, block);

    let mut owner = FramedCompressor::new(Default::default()).expect("encoder");
    let mut writer = owner.rows_writer(Vec::new(), block).expect("writer");
    for row in &rows {
        writer.write(row).expect("row");
    }
    assert_eq!(writer.finish().expect("finish"), bytes);

    let decoded: Vec<Row> = trusted().decompress_rows(&bytes).expect("decode");
    assert_eq!(decoded.len(), rows.len());
    // Floats may be NaN, so compare through the deterministic encoding.
    assert_eq!(encode(&decoded, block), bytes);

    let resources = trusted().decompress(&bytes).expect("container").resources;
    for resource in &resources {
        let at = resource.info.offset as usize;
        let meta = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().expect("4 bytes")) as usize;
        let frame = &bytes[at + 28 + meta..at + resource.info.length as usize];
        let outputs = openzl_ffi::graph::decompress(frame).expect("C decode");
        assert_eq!(outputs.len(), resource.outputs.len());
        for (c, rust) in outputs.iter().zip(&resource.outputs) {
            assert_eq!(c.bytes, rust.content());
        }
    }
    serde_decode(&bytes);
}
