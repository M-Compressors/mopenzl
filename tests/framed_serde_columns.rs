//! `#[columns]`: field numbers and per-field codecs of the columnar serde
//! format.
#![cfg(all(feature = "serde", feature = "compression", feature = "decompression"))]

use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress, SerdeError, columns};
use mopenzl::framing::{FramedCompressor, FramedDecompressor};
use mopenzl::graph::{
    CompressorGraph, Edge, FunctionGraph, GraphBuilder, GraphContext, GraphError, GraphParams,
    StandardGraph, StandardNode, TypeSet,
};
use mopenzl::{Compressor, DataType, EncoderConfig};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

fn compressor() -> FramedCompressor {
    FramedCompressor::new(Default::default()).unwrap()
}

fn with_graph(graph: CompressorGraph) -> FramedCompressor {
    FramedCompressor::from(
        Compressor::builder(EncoderConfig::default())
            .with_graph(graph)
            .build()
            .unwrap(),
    )
}

fn decompressor() -> FramedDecompressor {
    FramedDecompressor::new(Default::default()).unwrap()
}

fn rows<T: Serialize>(encoder: &mut FramedCompressor, rows: &[T]) -> Vec<u8> {
    encoder.compress_rows(rows, BlockSize::default()).unwrap()
}

fn read<T: DeserializeOwned>(container: &[u8]) -> Vec<T> {
    decompressor().decompress_rows(container).unwrap()
}

/// The layout descriptor of every resource.
fn descriptors(container: &[u8]) -> Vec<Vec<u8>> {
    decompressor()
        .decompress(container)
        .unwrap()
        .resources
        .into_iter()
        .map(|resource| resource.metadata[0].value.clone())
        .collect()
}

/// Every resource frame decodes in the C library to the Rust outputs.
fn frames_decode_in_c(container: &[u8]) {
    for resource in decompressor().decompress(container).unwrap().resources {
        let at = resource.info.offset as usize;
        let meta = u32::from_le_bytes(container[at + 4..at + 8].try_into().unwrap()) as usize;
        let frame = &container[at + 28 + meta..at + resource.info.length as usize];
        let outputs = openzl_ffi::graph::decompress(frame).unwrap();
        assert_eq!(outputs.len(), resource.outputs.len());
        for (c, rust) in outputs.iter().zip(&resource.outputs) {
            assert_eq!(c.bytes, rust.content());
        }
    }
}

#[columns]
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Tick {
    #[column(id = 1)]
    timestamp: u64,
    #[column(id = 2)]
    venue: String,
    price: u32,
}

fn ticks(n: u64) -> Vec<Tick> {
    (0..n)
        .map(|i| Tick {
            timestamp: 1_700_000_000 + i,
            venue: format!("venue-{}", i % 3),
            price: (i % 50) as u32,
        })
        .collect()
}

#[test]
fn numbered_fields_round_trip_without_their_names() {
    let ticks = ticks(500);
    let container = rows(&mut compressor(), &ticks);
    assert_eq!(read::<Tick>(&container), ticks);
    let descriptor = &descriptors(&container)[0];
    let has = |name: &[u8]| descriptor.windows(name.len()).any(|w| w == name);
    assert!(!has(b"timestamp") && !has(b"venue"));
    assert!(has(b"price"));
    frames_decode_in_c(&container);
}

#[test]
fn a_renamed_field_keeps_reading_by_its_number() {
    #[columns]
    #[derive(Debug, PartialEq, Deserialize)]
    struct Renamed {
        #[column(id = 2)]
        place: String,
        #[column(id = 1)]
        at: u64,
        #[serde(default)]
        price: u32,
    }
    let container = rows(&mut compressor(), &ticks(3));
    let read: Vec<Renamed> = read(&container);
    assert_eq!(
        read[2],
        Renamed {
            place: "venue-2".into(),
            at: 1_700_000_002,
            price: 2
        }
    );
}

#[test]
fn fields_stored_by_name_read_into_numbered_fields_and_back() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Named {
        timestamp: u64,
        venue: String,
        price: u32,
    }
    let named: Vec<Named> = (0..4)
        .map(|i| Named {
            timestamp: i,
            venue: "v".into(),
            price: 1,
        })
        .collect();
    let old = rows(&mut compressor(), &named);
    let as_numbered: Vec<Tick> = read(&old);
    assert_eq!(as_numbered[3].timestamp, 3);
    // Numbered fields are unknown to a type without numbers.
    let new = rows(&mut compressor(), &ticks(2));
    let error = decompressor().decompress_rows::<Named>(&new).unwrap_err();
    assert!(error.to_string().contains("missing field"), "{error}");
}

#[test]
fn numbered_fields_read_through_untagged_enums_and_values() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Point {
        #[column(id = 10)]
        x: i32,
        #[column(id = 11)]
        y: i32,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum Shape {
        Point(Point),
        Label(String),
    }
    let shapes = vec![
        Shape::Point(Point { x: 1, y: -1 }),
        Shape::Label("a".into()),
        Shape::Point(Point { x: 3, y: 4 }),
    ];
    let container = rows(&mut compressor(), &shapes);
    assert_eq!(read::<Shape>(&container), shapes);
    let values: Vec<serde_json::Value> = read(&container);
    assert_eq!(values[0], serde_json::json!({"#10": 1, "#11": -1}));
}

#[test]
fn struct_variants_and_skipped_fields_take_numbers() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Event {
        Start {
            #[column(id = 1)]
            at: u64,
            #[column(id = 2)]
            #[serde(skip_serializing_if = "Option::is_none", default)]
            note: Option<String>,
        },
        Stop(#[column(codec = "store")] u32),
    }
    let events = vec![
        Event::Start { at: 5, note: None },
        Event::Stop(7),
        Event::Start {
            at: 6,
            note: Some("n".into()),
        },
    ];
    let container = rows(&mut compressor(), &events);
    assert_eq!(read::<Event>(&container), events);
    frames_decode_in_c(&container);
}

#[test]
fn other_formats_see_the_plain_type() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Row {
        #[column(id = 1, codec = "zstd")]
        name: String,
        #[column(codec = "field_lz")]
        values: Vec<u16>,
    }
    let row = Row {
        name: "a".into(),
        values: vec![1, 2],
    };
    let json = serde_json::to_string(&row).unwrap();
    assert_eq!(json, r#"{"name":"a","values":[1,2]}"#);
    assert_eq!(serde_json::from_str::<Row>(&json).unwrap(), row);
    let aliased: Row = serde_json::from_str(r##"{"#1":"b","values":[]}"##).unwrap();
    assert_eq!(aliased.name, "b");
}

#[columns]
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Coded {
    #[column(codec = "store")]
    flat: u64,
    #[column(codec = "zstd")]
    text: String,
    #[column(codec = "field_lz")]
    deltas: Vec<u32>,
    #[column(codec = "lz4")]
    wide: Option<i128>,
    plain: u64,
}

fn coded(n: u64) -> Vec<Coded> {
    (0..n)
        .map(|i| Coded {
            flat: 7,
            text: "repeated text ".repeat(4),
            deltas: vec![i as u32; 3],
            wide: (i % 2 == 0).then_some(-(i as i128)),
            plain: 7,
        })
        .collect()
}

#[test]
fn codec_columns_are_compressed_by_their_graphs() {
    let coded = coded(4000);
    let container = rows(&mut compressor(), &coded);
    assert_eq!(read::<Coded>(&container), coded);
    frames_decode_in_c(&container);
    // `store` keeps 4000 copies of 7 as 32000 raw bytes; the same column
    // without a codec compresses to almost nothing.
    #[columns]
    #[derive(Serialize)]
    struct Stored {
        #[column(codec = "store")]
        flat: u64,
    }
    #[derive(Serialize)]
    struct Plain {
        flat: u64,
    }
    let marked = rows(
        &mut compressor(),
        &(0..4000).map(|_| Stored { flat: 7 }).collect::<Vec<_>>(),
    );
    let unmarked = rows(
        &mut compressor(),
        &(0..4000).map(|_| Plain { flat: 7 }).collect::<Vec<_>>(),
    );
    assert!(marked.len() > 32_000, "{}", marked.len());
    assert!(unmarked.len() < 1_000, "{}", unmarked.len());
}

#[test]
fn a_named_graph_of_the_compressor_is_a_codec() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Series {
        #[column(codec = "deltas")]
        at: u64,
    }
    let mut builder = GraphBuilder::new();
    let deltas = builder
        .pipeline(&[StandardNode::DeltaInt.into()], StandardGraph::FieldLz)
        .unwrap();
    builder
        .parameterize_graph(deltas, GraphParams::default().with_name("deltas"))
        .unwrap();
    let graph = builder.build(StandardGraph::CompressGeneric).unwrap();
    let series: Vec<Series> = (0..5000)
        .map(|i| Series {
            at: 1_000_000 + i * 7,
        })
        .collect();
    let container = rows(&mut with_graph(graph), &series);
    assert_eq!(read::<Series>(&container), series);
    frames_decode_in_c(&container);
}

#[test]
fn codecs_the_compressor_cannot_use_are_errors() {
    #[columns]
    #[derive(Serialize)]
    struct Unknown {
        #[column(codec = "no_such_graph")]
        a: u8,
    }
    #[columns]
    #[derive(Serialize)]
    struct Mismatch {
        #[column(codec = "try_parse_int")]
        a: u64,
    }
    #[columns]
    #[derive(Serialize)]
    struct Pair {
        #[column(codec = "pair")]
        a: u64,
    }
    let codec = |error: SerdeError| match error {
        SerdeError::Codec { codec, reason } => (codec, reason),
        other => panic!("{other}"),
    };
    let unknown = compressor().compress_value(&Unknown { a: 1 }).unwrap_err();
    assert_eq!(codec(unknown).0, "no_such_graph");
    let mismatch = compressor().compress_value(&Mismatch { a: 1 }).unwrap_err();
    assert!(
        mismatch.to_string().contains("does not accept"),
        "{mismatch}"
    );

    struct Both;
    impl FunctionGraph for Both {
        fn compress(&self, cx: &mut GraphContext<'_>, inputs: &[Edge]) -> Result<(), GraphError> {
            cx.set_destination(inputs, StandardGraph::Store)
        }
    }
    let mut builder = GraphBuilder::new();
    let numeric = TypeSet::from(DataType::Numeric);
    builder
        .function_graph("pair", Both, &[numeric, numeric], false, &[], &[])
        .unwrap();
    let graph = builder.build(StandardGraph::CompressGeneric).unwrap();
    let pair = with_graph(graph)
        .compress_value(&Pair { a: 1 })
        .unwrap_err();
    assert_eq!(codec(pair).1, "the graph takes several inputs");
}

#[test]
fn blocks_route_only_the_codecs_they_hold() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sparse {
        id: u32,
        #[column(codec = "store")]
        note: Option<u32>,
        #[column(codec = "zstd")]
        label: Option<String>,
    }
    // Early blocks never reach the codec columns, later ones reach one or
    // both, so the routed graph is built, reused and rebuilt.
    let rows_: Vec<Sparse> = (0..3000u32)
        .map(|i| Sparse {
            id: i,
            note: (i >= 1000).then_some(i),
            label: (i >= 2000).then(|| "x".into()),
        })
        .collect();
    let block = BlockSize::from(2048);
    let container = compressor().compress_rows(&rows_, block).unwrap();
    assert!(descriptors(&container).len() > 3);
    assert_eq!(read::<Sparse>(&container), rows_);
    frames_decode_in_c(&container);

    #[cfg(not(feature = "no_std"))]
    {
        let mut owner = compressor();
        let mut writer = owner.rows_writer(Vec::new(), block).unwrap();
        for row in &rows_ {
            writer.write(row).unwrap();
        }
        assert_eq!(writer.finish().unwrap(), container);
    }
}

#[cfg(not(feature = "no_std"))]
#[test]
fn a_failed_row_takes_back_the_codecs_it_added() {
    #[columns]
    #[derive(Serialize)]
    struct Row {
        #[column(codec = "store")]
        a: Option<u32>,
        b: Failing,
    }
    struct Failing(bool);
    impl Serialize for Failing {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            if self.0 {
                Err(serde::ser::Error::custom("failing"))
            } else {
                serializer.serialize_unit()
            }
        }
    }
    let good = || Row {
        a: None,
        b: Failing(false),
    };
    let mut owner = compressor();
    let mut writer = owner.rows_writer(Vec::new(), BlockSize::default()).unwrap();
    writer.write(&good()).unwrap();
    let bad = Row {
        a: Some(1),
        b: Failing(true),
    };
    assert!(writer.write(&bad).is_err());
    writer.write(&good()).unwrap();
    let written = writer.finish().unwrap();
    assert_eq!(written, rows(&mut compressor(), &[good(), good()]));
}

/// Hex text, the field's own serializer that `#[columns]` keeps.
mod hex {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        serializer.serialize_str(&text)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).map_err(serde::de::Error::custom))
            .collect()
    }
}

fn as_text<S: serde::Serializer>(value: &u32, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

#[test]
fn own_serializers_and_generic_types_keep_working() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Own {
        #[serde(with = "hex")]
        #[column(id = 1, codec = "zstd")]
        digest: Vec<u8>,
        #[serde(serialize_with = "as_text", deserialize_with = "from_text")]
        #[column(codec = "zstd")]
        count: u32,
    }
    fn from_text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
    let own = vec![Own {
        digest: vec![0xab, 0x01],
        count: 12,
    }];
    let container = rows(&mut compressor(), &own);
    assert_eq!(read::<Own>(&container), own);
    let values: Vec<serde_json::Value> = read(&container);
    assert_eq!(values[0], serde_json::json!({"#1": "ab01", "count": "12"}));

    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Wrapper<T> {
        #[column(id = 1, codec = "store")]
        value: T,
    }
    let wrapped = vec![Wrapper { value: 5u16 }, Wrapper { value: 6 }];
    let container = rows(&mut compressor(), &wrapped);
    assert_eq!(read::<Wrapper<u16>>(&container), wrapped);
}

#[test]
fn a_renamed_crate_path_is_honored() {
    mod renamed {
        pub use mopenzl as zl;
    }
    #[columns(crate = "renamed::zl")]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Row {
        #[column(id = 3)]
        a: u8,
    }
    let container = rows(&mut compressor(), &[Row { a: 1 }]);
    assert_eq!(read::<Row>(&container), [Row { a: 1 }]);
}

#[test]
fn types_sharing_a_place_share_their_numbered_fields() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Before {
        #[column(id = 1)]
        x: u32,
    }
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct After {
        #[column(id = 1)]
        y: u32,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum Either {
        Before(Before),
        After(After),
    }
    let rows_ = [
        Either::Before(Before { x: 1 }),
        Either::After(After { y: 2 }),
    ];
    let container = rows(&mut compressor(), &rows_);
    let values: Vec<serde_json::Value> = read(&container);
    assert_eq!(
        values,
        [serde_json::json!({"#1": 1}), serde_json::json!({"#1": 2})]
    );
}

fn display<T: std::fmt::Display, S: serde::Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn parse<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

/// `[u16; N]` as a sequence, for const generic arrays.
mod array {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<const N: usize, S: Serializer>(
        values: &[u16; N],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(values)
    }

    pub fn deserialize<'de, const N: usize, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<[u16; N], D::Error> {
        Vec::<u16>::deserialize(deserializer)?
            .try_into()
            .map_err(|_| serde::de::Error::custom("wrong length"))
    }
}

#[test]
fn own_serializers_work_in_generic_types() {
    #[columns]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Labeled<T: std::fmt::Display + std::str::FromStr, U = u8, const N: usize = 2>
    where
        T::Err: std::fmt::Display,
    {
        #[serde(serialize_with = "display", deserialize_with = "parse")]
        #[column(id = 1, codec = "zstd")]
        label: T,
        #[serde(with = "array")]
        #[column(id = 2, codec = "store")]
        samples: [u16; N],
        plain: U,
    }
    let rows_: Vec<Labeled<u64, i8, 3>> = (0..100)
        .map(|i| Labeled {
            label: i * 1_000,
            samples: [i as u16, 1, 2],
            plain: -(i as i8),
        })
        .collect();
    let container = rows(&mut compressor(), &rows_);
    assert_eq!(read::<Labeled<u64, i8, 3>>(&container), rows_);
    frames_decode_in_c(&container);
    let values: Vec<serde_json::Value> = read(&container);
    assert_eq!(
        values[2],
        serde_json::json!({"#1": "2000", "#2": [2, 1, 2], "plain": -2})
    );
    let json = serde_json::to_string(&rows_[1]).unwrap();
    assert_eq!(json, r#"{"label":"1000","samples":[1,1,2],"plain":-1}"#);
}

#[test]
fn borrowed_fields_with_own_serializers_are_written() {
    #[columns]
    #[derive(Serialize)]
    struct Borrowed<'a, T: ?Sized + std::fmt::Display> {
        #[serde(serialize_with = "display")]
        #[column(codec = "zstd")]
        name: &'a T,
        // A field's own bound replaces the one `#[columns]` would add.
        #[serde(bound(serialize = "T: Serialize"))]
        #[column(id = 3)]
        again: &'a T,
    }
    #[columns]
    #[derive(Debug, PartialEq, Deserialize)]
    struct Owned {
        name: String,
        #[column(id = 3)]
        again: String,
    }
    #[derive(Debug)]
    struct Name;
    impl std::fmt::Display for Name {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("ann")
        }
    }
    impl Serialize for Name {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_str(self)
        }
    }
    let name = Name;
    let container = rows(
        &mut compressor(),
        &[Borrowed {
            name: &name,
            again: &name,
        }],
    );
    assert_eq!(
        read::<Owned>(&container),
        [Owned {
            name: "ann".into(),
            again: "ann".into()
        }]
    );
}
