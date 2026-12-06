#![cfg(all(feature = "serde", feature = "compression", feature = "decompression"))]

use std::collections::BTreeMap;
#[cfg(not(feature = "no_std"))]
use std::io::Cursor;

use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress, SerdeError};
use mopenzl::framing::{
    FramedCompressor, FramedDecodeConfig, FramedDecompressor, FramedError, FramedResource,
    FramingConfig, MetadataField, ResourceInput,
};
use mopenzl::input::{Input, Numbers};
use serde::de::{self, DeserializeOwned, Deserializer, Visitor};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};

fn compressor() -> FramedCompressor {
    FramedCompressor::new(Default::default()).unwrap()
}

fn decompressor() -> FramedDecompressor {
    FramedDecompressor::new(Default::default()).unwrap()
}

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(value: &T) {
    let container = compressor().compress_value(value).unwrap();
    let decoded: T = decompressor().decompress_value(&container).unwrap();
    assert_eq!(&decoded, value);
}

/// Bytes through `serialize_bytes` and `deserialize_byte_buf`.
#[derive(Debug, PartialEq)]
struct Blob(Vec<u8>);

impl Serialize for Blob {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for Blob {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BlobVisitor;
        impl Visitor<'_> for BlobVisitor {
            type Value = Blob;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Blob, E> {
                Ok(Blob(v.to_vec()))
            }
        }
        deserializer.deserialize_byte_buf(BlobVisitor)
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct UnitStruct;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Newtype(u16);

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Pair(i8, char);

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Shape {
    Empty,
    Circle(f32),
    Line(i64, i64),
    Rect { w: u32, h: u32 },
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Everything {
    flag: bool,
    small: (i8, i16, i32, i64, i128),
    unsigned: (u8, u16, u32, u64, u128),
    floats: (f32, f64),
    letter: char,
    name: String,
    blob: Blob,
    nothing: (),
    unit: UnitStruct,
    newtype: Newtype,
    pair: Pair,
    maybe: Option<Option<u8>>,
    list: Vec<Vec<String>>,
    map: BTreeMap<String, Shape>,
    shapes: Vec<Shape>,
    array: [u8; 3],
}

fn everything(i: u32) -> Everything {
    Everything {
        flag: i.is_multiple_of(2),
        small: (
            (i as i8).wrapping_neg(),
            -300,
            i as i32 * -7,
            i64::MIN + i64::from(i),
            -1,
        ),
        unsigned: (
            i as u8,
            60_000,
            i,
            u64::MAX - u64::from(i),
            u128::MAX - u128::from(i),
        ),
        floats: (i as f32 * 0.25, f64::from(i).sqrt()),
        letter: char::from_u32(0x1F600 + i % 16).unwrap(),
        name: format!("name {i} ✓"),
        blob: Blob((0..i % 7).map(|b| b as u8).collect()),
        nothing: (),
        unit: UnitStruct,
        newtype: Newtype(i as u16),
        pair: Pair(i as i8, 'x'),
        maybe: match i % 3 {
            0 => None,
            1 => Some(None),
            _ => Some(Some(i as u8)),
        },
        list: (0..i % 4)
            .map(|n| (0..n).map(|m| m.to_string()).collect())
            .collect(),
        map: (0..i % 5)
            .map(|k| {
                let shape = match k % 4 {
                    0 => Shape::Empty,
                    1 => Shape::Circle(k as f32),
                    2 => Shape::Line(-i64::from(k), i64::from(k)),
                    _ => Shape::Rect { w: k, h: i },
                };
                (format!("k{k}"), shape)
            })
            .collect(),
        shapes: vec![Shape::Empty, Shape::Rect { w: i, h: 1 }],
        array: [1, 2, i as u8],
    }
}

#[test]
fn every_data_model_type_round_trips_as_one_value() {
    round_trip(&everything(5));
}

#[test]
fn many_rows_round_trip_in_one_block_and_in_many() {
    let rows: Vec<Everything> = (0..500).map(everything).collect();
    for block in [
        BlockSize::default(),
        BlockSize::from(1024),
        BlockSize::from(0),
    ] {
        let container = compressor().compress_rows(&rows, block).unwrap();
        let decoded: Vec<Everything> = decompressor().decompress_rows(&container).unwrap();
        assert_eq!(decoded, rows);
    }
}

#[test]
fn small_blocks_become_separate_resources() {
    let rows: Vec<u64> = (0..1000).collect();
    let container = compressor()
        .compress_rows(&rows, BlockSize::from(800))
        .unwrap();
    let resources = decompressor().decompress(&container).unwrap().resources;
    // 800 bytes of u64 is 100 rows; the block closes before the 101st.
    assert_eq!(resources.len(), 10);
    assert!(resources.iter().all(|r| r.outputs.len() == 1));
}

#[test]
fn rows_of_a_struct_become_one_typed_column_per_field() {
    #[derive(Serialize)]
    struct Row {
        id: u32,
        name: String,
        score: Option<f64>,
    }
    let rows = (0..10).map(|i| Row {
        id: i,
        name: i.to_string(),
        score: (i % 2 == 0).then_some(1.5),
    });
    let container = compressor()
        .compress_rows(rows, BlockSize::default())
        .unwrap();
    let resource = &decompressor().decompress(&container).unwrap().resources[0];
    let outputs: Vec<_> = resource
        .outputs
        .iter()
        .map(|o| (o.data_type(), o.width(), o.len()))
        .collect();
    use mopenzl::DataType::{Numeric, String as Text};
    assert_eq!(
        outputs,
        [
            (Numeric, 4, 10),
            (Text, 1, 10),
            (Numeric, 1, 10),
            (Numeric, 8, 5)
        ]
    );
    assert_eq!(resource.metadata[0].code, *b"SD");
}

#[test]
fn lengths_and_variant_indices_use_the_narrowest_width() {
    let rows = [vec![0u8; 300], vec![]];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let resource = &decompressor().decompress(&container).unwrap().resources[0];
    assert_eq!(resource.outputs[0].width(), 2);
    assert_eq!(resource.outputs[0].content(), [44, 1, 0, 0]);
    let decoded: Vec<Vec<u8>> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);
}

#[test]
fn values_without_columns_round_trip() {
    round_trip(&());
    round_trip(&UnitStruct);
    let rows = vec![(); 5];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    assert_eq!(
        decompressor().decompress_rows::<()>(&container).unwrap(),
        rows
    );
}

#[test]
fn an_empty_row_stream_is_a_container_without_resources() {
    let container = compressor()
        .compress_rows(std::iter::empty::<u8>(), BlockSize::default())
        .unwrap();
    assert!(
        decompressor()
            .decompress(&container)
            .unwrap()
            .resources
            .is_empty()
    );
    assert!(
        decompressor()
            .decompress_rows::<u8>(&container)
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        decompressor().decompress_value::<u8>(&container),
        Err(SerdeError::ValueCount(0))
    ));
}

#[test]
fn reading_several_rows_as_one_value_fails() {
    let container = compressor()
        .compress_rows([1u8, 2, 3], BlockSize::default())
        .unwrap();
    assert!(matches!(
        decompressor().decompress_value::<u8>(&container),
        Err(SerdeError::ValueCount(3))
    ));
}

#[cfg(not(feature = "no_std"))]
#[test]
fn the_writer_matches_compress_rows_and_the_reader_streams_rows() {
    let rows: Vec<Everything> = (0..300).map(everything).collect();
    let block = BlockSize::from(2048);
    let expected = compressor().compress_rows(&rows, block).unwrap();
    let mut owner = compressor();
    let mut writer = owner.rows_writer(Vec::new(), block).unwrap();
    for (i, row) in rows.iter().enumerate() {
        writer.write(row).unwrap();
        if i == 10 {
            // Closes a short block, so the resources differ from `expected`.
            writer.flush().unwrap();
        }
    }
    let container = writer.finish().unwrap();
    assert_ne!(container, expected);
    let mut owner = compressor();
    let mut writer = owner.rows_writer(Vec::new(), block).unwrap();
    for row in &rows {
        writer.write(row).unwrap();
    }
    assert_eq!(writer.finish().unwrap(), expected);

    let mut decoder = decompressor();
    let streamed: Vec<Everything> = decoder
        .rows_reader(Cursor::new(&container))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(streamed, rows);
}

#[cfg(not(feature = "no_std"))]
#[test]
fn a_failed_row_leaves_the_writer_usable() {
    #[derive(Serialize)]
    enum Value {
        Text(String),
    }
    use serde::ser::SerializeStruct;
    /// Touches existing columns, creates new ones, then fails.
    struct Fails;
    impl Serialize for Fails {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut state = serializer.serialize_struct("Fails", 3)?;
            state.serialize_field("a", &9u32)?;
            state.serialize_field("b", &vec![1u8, 2])?;
            state.serialize_field("c", &Value::Text("partial".into()))?;
            Err(serde::ser::Error::custom("refused"))
        }
    }
    /// Writes one field twice, after a skipped one.
    struct Twice;
    impl Serialize for Twice {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut state = serializer.serialize_struct("Twice", 2)?;
            state.skip_field("b")?;
            state.serialize_field("a", &1u32)?;
            state.serialize_field("a", &2u32)?;
            state.end()
        }
    }
    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct Good {
        a: u32,
        b: Vec<u8>,
    }
    let mut owner = compressor();
    let mut writer = owner.rows_writer(Vec::new(), BlockSize::default()).unwrap();
    writer.write(&Good { a: 1, b: vec![3] }).unwrap();
    let error = writer.write(&Fails).unwrap_err();
    assert_eq!(error.to_string(), "refused");
    let error = writer.write(&Twice).unwrap_err();
    assert!(matches!(error, SerdeError::Shape(_)), "{error}");
    writer.write(&Good { a: 2, b: vec![] }).unwrap();
    let container = writer.finish().unwrap();
    let rows: Vec<Good> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(rows, [Good { a: 1, b: vec![3] }, Good { a: 2, b: vec![] }]);
}

#[test]
fn rows_of_different_shapes_share_a_block() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum Loose {
        Number(u32),
        Pair(u8, u8),
        Text(String),
    }
    let rows = vec![
        Loose::Number(1),
        Loose::Text("x".into()),
        Loose::Pair(2, 3),
        Loose::Number(4),
    ];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let resources = decompressor().decompress(&container).unwrap().resources;
    assert_eq!(resources.len(), 1);
    // A state column, one per shape: u32, str, and the pair's two u8.
    assert_eq!(resources[0].outputs.len(), 5);
    let decoded: Vec<Loose> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);
}

#[test]
fn unconditionally_skipped_fields_take_their_default() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Cached {
        id: u32,
        #[serde(skip)]
        cache: Vec<u8>,
        #[serde(skip_serializing, default)]
        derived: u8,
    }
    let container = compressor()
        .compress_value(&Cached {
            id: 5,
            cache: vec![1],
            derived: 9,
        })
        .unwrap();
    assert_eq!(
        decompressor()
            .decompress_value::<Cached>(&container)
            .unwrap(),
        Cached {
            id: 5,
            cache: vec![],
            derived: 0,
        }
    );
}

#[test]
fn ignored_values_and_identifiers_read_the_stored_value() {
    #[derive(Debug)]
    struct Ignored;
    impl<'de> Deserialize<'de> for Ignored {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_ignored_any(de::IgnoredAny).map(|_| Ignored)
        }
    }
    let container = compressor()
        .compress_value(&(1u32, vec!["a", "b"], Some(Shape::Line(1, 2))))
        .unwrap();
    decompressor()
        .decompress_value::<Ignored>(&container)
        .unwrap();

    /// Reads a string through `deserialize_identifier`.
    #[derive(Debug, PartialEq)]
    struct Identifier(String);
    impl<'de> Deserialize<'de> for Identifier {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            String::deserialize(d).map(Identifier)
        }
    }
    let container = compressor().compress_value("name").unwrap();
    assert_eq!(
        decompressor()
            .decompress_value::<Identifier>(&container)
            .unwrap(),
        Identifier("name".into())
    );
}

#[test]
fn a_different_type_is_reported() {
    let container = compressor().compress_value(&(u32::MAX, "a")).unwrap();
    for error in [
        decompressor()
            .decompress_value::<(i32, String)>(&container)
            .unwrap_err(),
        decompressor()
            .decompress_value::<(u32, String, u8)>(&container)
            .unwrap_err(),
        decompressor()
            .decompress_value::<(u32, u8)>(&container)
            .unwrap_err(),
        decompressor()
            .decompress_value::<Shape>(&container)
            .unwrap_err(),
    ] {
        assert!(matches!(error, SerdeError::Custom(_)), "{error}");
    }
    let error = decompressor()
        .decompress_value::<(u32,)>(&container)
        .unwrap_err();
    assert!(matches!(error, SerdeError::Layout(_)), "{error}");
}

#[test]
fn deep_nesting_is_rejected_on_both_sides() {
    #[derive(Serialize, Deserialize, Debug, PartialEq)]
    struct Node(Option<Box<Node>>);
    let mut deep = Node(None);
    for _ in 0..200 {
        deep = Node(Some(Box::new(deep)));
    }
    let error = compressor().compress_value(&deep).unwrap_err();
    assert!(matches!(error, SerdeError::Unsupported(_)), "{error}");
    let mut shallow = Node(None);
    for _ in 0..60 {
        shallow = Node(Some(Box::new(shallow)));
    }
    round_trip(&shallow);
}

#[test]
fn the_output_limit_bounds_zero_sized_elements() {
    let container = compressor().compress_value(&vec![(); 1000]).unwrap();
    let framing = FramingConfig {
        max_output_bytes: 999,
        ..FramingConfig::default()
    };
    let mut decoder = FramedDecompressor::new(FramedDecodeConfig {
        framing,
        ..Default::default()
    })
    .unwrap();
    let error = decoder.decompress_value::<Vec<()>>(&container).unwrap_err();
    assert!(matches!(error, SerdeError::Limit(_)), "{error}");
    let rows = compressor()
        .compress_rows(vec![(); 1000], BlockSize::default())
        .unwrap();
    let error = decoder.decompress_rows::<()>(&rows).unwrap_err();
    assert!(matches!(error, SerdeError::Limit(_)), "{error}");
}

/// A container of one resource with hand-built columns and descriptor.
fn forged(descriptor: &[u8], inputs: &[Input<'_>]) -> Vec<u8> {
    let metadata = [MetadataField {
        code: *b"SD",
        value: descriptor,
    }];
    let input = if inputs.is_empty() {
        ResourceInput::Serial(&[])
    } else {
        ResourceInput::Typed(inputs)
    };
    let resource = FramedResource {
        input,
        graph: None,
        metadata: &metadata,
    };
    compressor().compress((&[resource][..]).into()).unwrap()
}

/// A hand-built layout descriptor: sites as (state column, nodes), nodes
/// as (shape code, scalar kind, column, children), children as (name, form,
/// site).
struct Layout {
    columns: u32,
    sites: Vec<(u32, Vec<u32>)>,
    nodes: Vec<ForgedNode>,
}

/// A forged child: name, form, site.
type ForgedChild = (&'static [u8], u8, u32);
/// A forged node: shape code, scalar kind, column, children.
type ForgedNode = (u8, u8, u32, Vec<ForgedChild>);

impl Layout {
    fn bytes(&self, rows: u64) -> Vec<u8> {
        let mut out = vec![2];
        out.extend_from_slice(&rows.to_le_bytes());
        for count in [
            self.columns,
            self.sites.len() as u32,
            self.nodes.len() as u32,
        ] {
            out.extend_from_slice(&count.to_le_bytes());
        }
        for (state, alts) in &self.sites {
            out.extend_from_slice(&state.to_le_bytes());
            out.push(alts.len() as u8);
            for alt in alts {
                out.extend_from_slice(&alt.to_le_bytes());
            }
        }
        for (code, kind, column, children) in &self.nodes {
            out.extend_from_slice(&[*code, *kind]);
            out.extend_from_slice(&column.to_le_bytes());
            // A map's key column rides in its kind byte: 0 for none, else
            // the column plus one.
            if *code == MAP {
                let keys = if *kind == 0 { NO } else { u32::from(*kind) - 1 };
                out.extend_from_slice(&keys.to_le_bytes());
            }
            out.extend_from_slice(&(children.len() as u32).to_le_bytes());
            for (name, form, site) in children {
                out.extend_from_slice(&(name.len() as u16).to_le_bytes());
                out.extend_from_slice(name);
                out.push(*form);
                out.extend_from_slice(&site.to_le_bytes());
            }
        }
        out
    }
}

/// Rows of one scalar of `kind`, in column 0.
fn scalar(rows: u64, kind: u8) -> Vec<u8> {
    Layout {
        columns: 1,
        sites: vec![(NO, vec![0])],
        nodes: vec![(SCALAR, kind, 0, vec![])],
    }
    .bytes(rows)
}

/// A column, site or node that does not exist.
const NO: u32 = u32::MAX;
const SCALAR: u8 = 1;
const OPTION: u8 = 2;
const SEQ: u8 = 3;
const MAP: u8 = 4;
const ENUM: u8 = 5;
const STRUCT: u8 = 7;

const BOOL: u8 = 0;
const U8: u8 = 1;
const U32: u8 = 3;
const CHAR: u8 = 13;
const STR: u8 = 14;

fn numbers(bytes: &[u8], width: usize) -> Input<'_> {
    Input::from(Numbers::try_from((bytes, width)).unwrap())
}

fn layout_error<T: DeserializeOwned + std::fmt::Debug>(container: &[u8]) -> &'static str {
    match decompressor().decompress_rows::<T>(container) {
        Err(SerdeError::Layout(reason)) => reason,
        other => panic!("expected a layout error, got {other:?}"),
    }
}

#[test]
fn corrupt_stored_values_are_rejected() {
    let bools = forged(&scalar(1, BOOL), &[numbers(&[2], 1)]);
    assert!(layout_error::<bool>(&bools).contains("bool"));
    let option = Layout {
        columns: 2,
        sites: vec![(NO, vec![0]), (NO, vec![1])],
        nodes: vec![(OPTION, 0, 0, vec![(b"", 0, 1)]), (SCALAR, U8, 1, vec![])],
    };
    let flags = forged(&option.bytes(1), &[numbers(&[2], 1), numbers(&[], 1)]);
    assert!(layout_error::<Option<u8>>(&flags).contains("option"));
    let chars = forged(&scalar(1, CHAR), &[numbers(&0xD800u32.to_le_bytes(), 4)]);
    assert!(layout_error::<char>(&chars).contains("char"));
    let text = [0xFFu8];
    let lens = [1u32];
    let strings = Input::from(mopenzl::input::Strings::try_from((&text[..], &lens[..])).unwrap());
    let utf8 = forged(&scalar(1, STR), &[strings]);
    assert!(layout_error::<String>(&utf8).contains("UTF-8"));
    let variants = Layout {
        columns: 1,
        sites: vec![(NO, vec![0])],
        nodes: vec![(ENUM, 0, 0, vec![])],
    };
    let tags = forged(&variants.bytes(1), &[numbers(&u64::MAX.to_le_bytes(), 8)]);
    assert!(layout_error::<Shape>(&tags).contains("variant"));
    let states = Layout {
        columns: 2,
        sites: vec![(1, vec![0])],
        nodes: vec![(SCALAR, U8, 0, vec![])],
    };
    let shapes = forged(&states.bytes(1), &[numbers(&[7], 1), numbers(&[5], 1)]);
    assert!(layout_error::<u8>(&shapes).contains("shape"));
    let absent = forged(&states.bytes(1), &[numbers(&[], 1), numbers(&[0], 1)]);
    assert!(layout_error::<u8>(&absent).contains("absent"));
}

#[test]
fn malformed_descriptors_are_rejected() {
    let one = |code: u8, kind: u8, children: Vec<ForgedChild>| Layout {
        columns: 1,
        sites: vec![(NO, vec![0]), (NO, vec![])],
        nodes: vec![(code, kind, 0, children)],
    };
    let cases = [
        // No sites at all.
        Layout {
            columns: 0,
            sites: vec![],
            nodes: vec![],
        },
        // More columns than owners could claim.
        Layout {
            columns: 3,
            sites: vec![(NO, vec![0])],
            nodes: vec![(SCALAR, U8, 0, vec![])],
        },
        // A column nobody claims.
        Layout {
            columns: 2,
            sites: vec![(NO, vec![0])],
            nodes: vec![(SCALAR, U8, 0, vec![])],
        },
        // A column claimed twice.
        Layout {
            columns: 1,
            sites: vec![(0, vec![0])],
            nodes: vec![(SCALAR, U8, 0, vec![])],
        },
        // A node referenced twice, and one that does not exist.
        Layout {
            columns: 1,
            sites: vec![(NO, vec![0]), (NO, vec![0])],
            nodes: vec![(SCALAR, U8, 0, vec![])],
        },
        Layout {
            columns: 0,
            sites: vec![(NO, vec![4])],
            nodes: vec![],
        },
        // Two shapes without a state column.
        Layout {
            columns: 1,
            sites: vec![(NO, vec![0, 1])],
            nodes: vec![(SCALAR, U8, 0, vec![]), (0, 0, NO, vec![])],
        },
        one(9, 0, vec![]),
        one(SCALAR, 30, vec![]),
        // A shape without a column that names one.
        one(STRUCT, 0, vec![]),
        one(SCALAR, U8, vec![(b"", 0, 1)]),
        one(STRUCT, 0, vec![(b"\xFF", 0, 1)]),
        one(ENUM, 0, vec![(b"v", 9, 1)]),
        one(SEQ, 0, vec![(b"", 1, 1)]),
        one(ENUM, 0, vec![(b"unit", 0, 1)]),
        one(ENUM, 0, vec![(b"body", 1, NO)]),
        // The root, and a site referenced twice.
        one(SEQ, 0, vec![(b"", 0, 0)]),
        one(ENUM, 0, vec![(b"a", 1, 1), (b"b", 1, 1)]),
    ];
    for (i, layout) in cases.iter().enumerate() {
        let container = forged(&layout.bytes(1), &[numbers(&[0], 1)]);
        let reason = layout_error::<u8>(&container);
        assert!(
            reason.contains("malformed") || reason.contains("number of columns"),
            "case {i}: {reason}"
        );
    }
    let mut trailing = scalar(1, U8);
    trailing.push(0);
    let mut huge = scalar(1, U8);
    huge[17..21].copy_from_slice(&u32::MAX.to_le_bytes());
    for bytes in [&[2, 0][..], &trailing, &huge] {
        let container = forged(bytes, &[numbers(&[0], 1)]);
        assert!(layout_error::<u8>(&container).contains("malformed"));
    }
    let container = forged(&[1], &[]);
    assert!(layout_error::<u8>(&container).contains("version"));
}

#[test]
fn columns_that_disagree_with_the_descriptor_are_rejected() {
    let wrong_width = forged(&scalar(1, U32), &[numbers(&[1, 0], 2)]);
    assert!(layout_error::<u32>(&wrong_width).contains("kind"));
    let extra = forged(
        &scalar(1, U32),
        &[numbers(&[1, 0, 0, 0], 4), numbers(&[1, 0, 0, 0], 4)],
    );
    assert!(layout_error::<u32>(&extra).contains("number of columns"));
    let short = forged(&scalar(2, U32), &[numbers(&[1, 0, 0, 0], 4)]);
    assert!(layout_error::<u32>(&short).contains("ended"));
    let unread = forged(&scalar(1, U32), &[numbers(&[1, 0, 0, 0, 2, 0, 0, 0], 4)]);
    assert!(layout_error::<u32>(&unread).contains("unread"));
    // A node no site reaches keeps its values unread.
    let unreachable = Layout {
        columns: 2,
        sites: vec![(NO, vec![0])],
        nodes: vec![(SCALAR, U8, 0, vec![]), (SCALAR, U8, 1, vec![])],
    };
    let unvisited = forged(&unreachable.bytes(1), &[numbers(&[1], 1), numbers(&[2], 1)]);
    assert!(layout_error::<u8>(&unvisited).contains("unread"));
    // An element place that does not exist.
    let lonely = Layout {
        columns: 1,
        sites: vec![(NO, vec![0])],
        nodes: vec![(SEQ, 0, 0, vec![])],
    };
    let orphans = forged(&lonely.bytes(1), &[numbers(&[1], 1)]);
    assert!(layout_error::<Vec<u8>>(&orphans).contains("no stored place"));
}

#[test]
fn sequences_that_are_not_read_to_their_end_are_rejected() {
    /// Reads only the first element of a sequence.
    #[derive(Debug)]
    struct First;
    impl<'de> Deserialize<'de> for First {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = First;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a sequence")
                }
                fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<First, A::Error> {
                    assert_eq!(seq.size_hint(), Some(2));
                    seq.next_element::<u8>()?;
                    Ok(First)
                }
                fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<First, A::Error> {
                    assert_eq!(map.size_hint(), Some(2));
                    map.next_entry::<u8, u8>()?;
                    Ok(First)
                }
            }
            if d.is_human_readable() {
                unreachable!("the columnar format is binary");
            }
            d.deserialize_seq(V)
        }
    }
    let container = compressor().compress_value(&[1u8, 2][..]).unwrap();
    assert!(layout_error::<First>(&container).contains("unread"));

    #[derive(Debug)]
    struct FirstEntry;
    impl<'de> Deserialize<'de> for FirstEntry {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = FirstEntry;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a map")
                }
                fn visit_map<A: de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<FirstEntry, A::Error> {
                    assert_eq!(map.size_hint(), Some(2));
                    map.next_entry::<u8, u8>()?;
                    Ok(FirstEntry)
                }
            }
            d.deserialize_map(V)
        }
    }
    let map: BTreeMap<u8, u8> = [(1, 2), (3, 4)].into();
    let container = compressor().compress_value(&map).unwrap();
    assert!(layout_error::<FirstEntry>(&container).contains("unread"));

    #[derive(Debug)]
    struct HalfPair;
    impl<'de> Deserialize<'de> for HalfPair {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = HalfPair;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a pair")
                }
                fn visit_seq<A: de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<HalfPair, A::Error> {
                    seq.next_element::<u8>()?;
                    Ok(HalfPair)
                }
            }
            d.deserialize_tuple(2, V)
        }
    }
    let container = compressor().compress_value(&(1u8, 2u8)).unwrap();
    assert!(layout_error::<HalfPair>(&container).contains("unread"));
}

#[test]
fn resources_need_exactly_one_descriptor() {
    let none = compressor()
        .compress((&[FramedResource::from(&b"plain"[..])][..]).into())
        .unwrap();
    assert!(layout_error::<u8>(&none).contains("exactly one"));
    let d = scalar(0, U8);
    let metadata = [
        MetadataField {
            code: *b"SD",
            value: &d,
        },
        MetadataField {
            code: *b"SD",
            value: &d,
        },
    ];
    let twice = compressor()
        .compress(
            (&[FramedResource {
                input: ResourceInput::Serial(&[]),
                graph: None,
                metadata: &metadata,
            }][..])
                .into(),
        )
        .unwrap();
    assert!(layout_error::<u8>(&twice).contains("exactly one"));
}

#[test]
fn a_length_column_of_another_type_is_rejected() {
    let content = [1u8, 2];
    let lens = [2u32];
    let strings =
        Input::from(mopenzl::input::Strings::try_from((&content[..], &lens[..])).unwrap());
    let layout = Layout {
        columns: 2,
        sites: vec![(NO, vec![0]), (NO, vec![1])],
        nodes: vec![(SEQ, 0, 0, vec![(b"", 0, 1)]), (SCALAR, U8, 1, vec![])],
    };
    let container = forged(&layout.bytes(1), &[strings, numbers(&[], 1)]);
    assert!(layout_error::<Vec<u8>>(&container).contains("kind"));
}

#[cfg(not(feature = "no_std"))]
#[test]
fn the_reader_reports_errors_once_and_retries_transport_errors() {
    let mut decoder = decompressor();
    let mut rows = decoder.rows_reader::<_, u8>(Cursor::new(b"not a container".to_vec()));
    assert!(matches!(rows.next(), Some(Err(SerdeError::Framed(_)))));
    assert!(rows.next().is_none());

    let container = compressor()
        .compress_rows([1u32, 2], BlockSize::default())
        .unwrap();
    let mut decoder = decompressor();
    let mut rows = decoder.rows_reader::<_, String>(Cursor::new(&container));
    assert!(matches!(rows.next(), Some(Err(SerdeError::Custom(_)))));
    assert!(rows.next().is_none());

    let unread = forged(&scalar(1, U32), &[numbers(&[1, 0, 0, 0, 2, 0, 0, 0], 4)]);
    let mut decoder = decompressor();
    let mut rows = decoder.rows_reader::<_, u32>(Cursor::new(&unread));
    assert_eq!(rows.next().unwrap().unwrap(), 1);
    assert!(matches!(rows.next(), Some(Err(SerdeError::Layout(_)))));
    assert!(rows.next().is_none());

    /// Fails its first read with `Interrupted`-free `WouldBlock`.
    struct Flaky<'a> {
        inner: Cursor<&'a [u8]>,
        fail: bool,
    }
    impl std::io::Read for Flaky<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if std::mem::take(&mut self.fail) {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.inner.read(buf)
        }
    }
    let mut decoder = decompressor();
    let mut rows = decoder.rows_reader::<_, u32>(Flaky {
        inner: Cursor::new(&container),
        fail: true,
    });
    assert!(matches!(
        rows.next(),
        Some(Err(SerdeError::Framed(FramedError::Io(_))))
    ));
    assert_eq!(rows.collect::<Result<Vec<_>, _>>().unwrap(), [1, 2]);
}

#[cfg(not(feature = "no_std"))]
#[test]
fn a_failing_sink_keeps_the_block_for_a_retry() {
    /// Refuses writes while `fail` is set.
    struct Gate {
        out: Vec<u8>,
        fail: bool,
    }
    impl std::io::Write for Gate {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut owner = compressor();
    let mut writer = owner
        .rows_writer(
            Gate {
                out: Vec::new(),
                fail: true,
            },
            BlockSize::from(0),
        )
        .unwrap();
    writer.write(&1u8).unwrap();
    // The header cannot be delivered, so the first block stays pending.
    assert!(writer.write(&2u8).is_err());
    assert!(writer.flush().is_err());
    let Err(error) = writer.finish() else {
        panic!("the sink refuses every write");
    };
    assert!(matches!(error, SerdeError::Framed(FramedError::Io(_))));
}

#[test]
fn error_messages_carry_their_context() {
    assert_eq!(
        SerdeError::Unsupported("x").to_string(),
        "unsupported by the columnar serde format: x"
    );
    assert_eq!(
        SerdeError::Shape("x").to_string(),
        "inconsistent value shape: x"
    );
    assert_eq!(
        SerdeError::Layout("x").to_string(),
        "invalid columnar layout: x"
    );
    assert_eq!(
        SerdeError::Limit("x").to_string(),
        "serde limit exceeded: x"
    );
    assert_eq!(
        SerdeError::ValueCount(2).to_string(),
        "expected exactly one value, the container holds 2"
    );
    let framed = SerdeError::from(FramedError::InvalidState);
    assert_eq!(
        framed.to_string(),
        "framed container: invalid framed session state"
    );
    assert!(std::error::Error::source(&framed).is_some());
    let custom: SerdeError = de::Error::custom("from a visitor");
    assert_eq!(custom.to_string(), "from a visitor");
}

#[test]
fn display_values_are_stored_as_strings() {
    struct Shown(u32);
    impl Serialize for Shown {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_str(&self.0)
        }
    }
    let container = compressor().compress_value(&Shown(42)).unwrap();
    assert_eq!(
        decompressor()
            .decompress_value::<String>(&container)
            .unwrap(),
        "42"
    );
}

/// The C reference's parameters for the default encoder configuration.
fn reference_params() -> Vec<(i32, i32)> {
    use openzl_ffi::graph::cparam;
    let config = mopenzl::EncoderConfig::default();
    vec![
        (cparam::LEVEL, config.level().get()),
        (
            cparam::FORMAT_VERSION,
            u32::from(config.format_version()) as i32,
        ),
        (
            cparam::CONTENT_CHECKSUM,
            1 + i32::from(!config.content_checksum()),
        ),
        (
            cparam::COMPRESSED_CHECKSUM,
            1 + i32::from(!config.compressed_checksum()),
        ),
    ]
}

#[test]
fn each_resource_frame_matches_the_reference_on_the_same_columns() {
    use mopenzl::DataType;
    use openzl_ffi::graph::{self, Graph, Input as CInput};
    const GRAPH_COMPRESS_GENERIC: u32 = 13;

    let rows: Vec<Everything> = (0..2000).map(everything).collect();
    let container = compressor()
        .compress_rows(&rows, BlockSize::from(64 << 10))
        .unwrap();
    let resources = decompressor().decompress(&container).unwrap().resources;
    assert!(resources.len() > 1);
    for resource in &resources {
        let inputs: Vec<CInput<'_>> = resource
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
            .collect();
        let reference = graph::compress(
            &inputs,
            &Graph::Id(GRAPH_COMPRESS_GENERIC),
            &reference_params(),
        )
        .unwrap();
        let start = resource.info.offset as usize;
        let meta = u32::from_le_bytes(container[start + 4..start + 8].try_into().unwrap()) as usize;
        let frame = &container[start + 28 + meta..start + resource.info.length as usize];
        assert_eq!(frame, reference);
        let decoded = graph::decompress(&reference).unwrap();
        assert_eq!(decoded.len(), resource.outputs.len());
        for (c, rust) in decoded.iter().zip(&resource.outputs) {
            assert_eq!(c.bytes, rust.content());
            assert_eq!(c.lens, rust.string_lens());
        }
    }
}

#[test]
fn block_sizes_convert_from_and_to_bytes() {
    assert_eq!(usize::from(BlockSize::default()), 1 << 20);
    assert_eq!(usize::from(BlockSize::from(77)), 77);
    assert!(BlockSize::from(1) < BlockSize::default());
}

#[test]
fn both_sides_report_a_binary_format() {
    /// Stores whether the serializer and deserializer are human readable.
    #[derive(Debug, PartialEq)]
    struct Readable(bool);
    impl Serialize for Readable {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let readable = serializer.is_human_readable();
            serializer.serialize_bool(readable)
        }
    }
    impl<'de> Deserialize<'de> for Readable {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            assert!(!d.is_human_readable());
            bool::deserialize(d).map(Readable)
        }
    }
    round_trip(&Readable(false));
}

#[test]
fn reading_fields_past_the_end_yields_none() {
    /// Reads a tuple's elements until the access runs out.
    #[derive(Debug, PartialEq)]
    struct All(Vec<u8>);
    impl<'de> Deserialize<'de> for All {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = All;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a pair")
                }
                fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<All, A::Error> {
                    let mut all = Vec::new();
                    while let Some(byte) = seq.next_element()? {
                        all.push(byte);
                    }
                    Ok(All(all))
                }
            }
            d.deserialize_tuple(2, V)
        }
    }
    let container = compressor().compress_value(&(1u8, 2u8)).unwrap();
    assert_eq!(
        decompressor().decompress_value::<All>(&container).unwrap(),
        All(vec![1, 2])
    );
}

#[test]
fn the_decoder_bounds_nesting_of_forged_containers() {
    #[derive(Debug, PartialEq, Deserialize)]
    struct Node(Option<Box<Node>>);
    // 200 nested `Some`s, each level its own presence column, deeper than the
    // encoder would ever write.
    let layout = Layout {
        columns: 200,
        sites: (0..=200)
            .map(|i| (NO, if i < 200 { vec![i] } else { vec![] }))
            .collect(),
        nodes: (0..200)
            .map(|i| (OPTION, 0, i, vec![(&b""[..], 0, i + 1)]))
            .collect(),
    };
    let flag = [1u8];
    let inputs: Vec<Input<'_>> = (0..200).map(|_| numbers(&flag, 1)).collect();
    let container = forged(&layout.bytes(1), &inputs);
    let error = decompressor()
        .decompress_value::<Node>(&container)
        .unwrap_err();
    assert!(matches!(error, SerdeError::Unsupported(_)), "{error}");
}

#[test]
fn a_malformed_container_fails_before_any_row() {
    let error = decompressor()
        .decompress_rows::<u8>(b"not a container")
        .unwrap_err();
    assert!(matches!(error, SerdeError::Framed(_)), "{error}");
}

#[cfg(not(feature = "no_std"))]
#[test]
fn a_sink_failing_at_the_end_fails_finish() {
    /// Accepts writes but fails every flush.
    struct Unflushable(Vec<u8>);
    impl std::io::Write for Unflushable {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }
    let mut owner = compressor();
    let mut writer = owner
        .rows_writer(Unflushable(Vec::new()), BlockSize::default())
        .unwrap();
    writer.write(&1u8).unwrap();
    let Err(error) = writer.finish() else {
        panic!("the sink cannot be flushed");
    };
    assert!(
        matches!(error, SerdeError::Framed(FramedError::Io(_))),
        "{error}"
    );
}

#[test]
fn skipped_fields_round_trip_by_name() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Sparse {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        a: Option<u8>,
        b: u8,
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        c: Vec<u16>,
    }
    let rows = vec![
        Sparse {
            a: None,
            b: 1,
            c: vec![],
        },
        Sparse {
            a: Some(2),
            b: 3,
            c: vec![4, 5],
        },
        Sparse {
            a: None,
            b: 6,
            c: vec![7],
        },
        Sparse {
            a: Some(8),
            b: 9,
            c: vec![],
        },
    ];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let decoded: Vec<Sparse> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Variant {
        V {
            #[serde(skip_serializing_if = "Option::is_none", default)]
            a: Option<u8>,
            b: bool,
        },
    }
    round_trip(&vec![
        Variant::V { a: None, b: true },
        Variant::V {
            a: Some(1),
            b: false,
        },
    ]);
}

#[test]
fn fields_are_matched_by_name_across_type_versions() {
    #[derive(Serialize)]
    struct Old {
        id: u32,
        gone: String,
        score: f32,
    }
    #[derive(Debug, PartialEq, Deserialize)]
    struct New {
        score: f64,
        id: u64,
        #[serde(default)]
        added: Option<bool>,
    }
    let container = compressor()
        .compress_rows(
            [
                Old {
                    id: 1,
                    gone: "x".into(),
                    score: 0.5,
                },
                Old {
                    id: 2,
                    gone: "y".into(),
                    score: 1.5,
                },
            ],
            BlockSize::default(),
        )
        .unwrap();
    let rows: Vec<New> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(
        rows,
        [
            New {
                score: 0.5,
                id: 1,
                added: None
            },
            New {
                score: 1.5,
                id: 2,
                added: None
            },
        ]
    );
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[expect(dead_code, reason = "only the error is inspected")]
    struct Strict {
        id: u32,
        score: f32,
    }
    let error = decompressor()
        .decompress_rows::<Strict>(&container)
        .unwrap_err();
    assert!(error.to_string().contains("gone"), "{error}");
}

#[test]
fn numbers_convert_only_without_loss() {
    let container = compressor()
        .compress_value(&(7u8, -3i16, 300u32, 2.5f32))
        .unwrap();
    assert_eq!(
        decompressor()
            .decompress_value::<(u64, i64, i32, f64)>(&container)
            .unwrap(),
        (7, -3, 300, 2.5)
    );
    for error in [
        decompressor()
            .decompress_value::<(u8, i16, u8, f32)>(&container)
            .unwrap_err(),
        decompressor()
            .decompress_value::<(u8, u16, u32, f32)>(&container)
            .unwrap_err(),
        decompressor()
            .decompress_value::<(u8, i16, u32, u32)>(&container)
            .unwrap_err(),
    ] {
        assert!(matches!(error, SerdeError::Custom(_)), "{error}");
    }
}

#[test]
fn untagged_and_internally_tagged_enums_round_trip() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum Loose {
        Number(u32),
        Text(String),
        Pair { x: i8, y: i8 },
        List(Vec<Loose>),
    }
    let rows = vec![
        Loose::Number(1),
        Loose::Text("two".into()),
        Loose::Pair { x: -3, y: 4 },
        Loose::List(vec![Loose::Number(5), Loose::Text("six".into())]),
        Loose::Number(7),
    ];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let decoded: Vec<Loose> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type")]
    enum Event {
        Start { at: u64 },
        Stop { at: u64, code: i32 },
        Ping,
    }
    round_trip(&vec![
        Event::Start { at: 1 },
        Event::Ping,
        Event::Stop { at: 2, code: -1 },
    ]);

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "t", content = "c")]
    enum Adjacent {
        Number(u32),
        Text(String),
        Unit,
    }
    round_trip(&vec![
        Adjacent::Number(1),
        Adjacent::Text("x".into()),
        Adjacent::Unit,
    ]);
}

#[test]
fn flattened_structs_round_trip() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Meta {
        host: String,
        port: u16,
    }
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Line {
        id: u32,
        #[serde(flatten)]
        meta: Meta,
        #[serde(flatten)]
        extra: BTreeMap<String, String>,
    }
    let rows: Vec<Line> = (0..3)
        .map(|i| Line {
            id: i,
            meta: Meta {
                host: format!("web-{i}"),
                port: 8000 + i as u16,
            },
            extra: [("k".to_string(), i.to_string())].into(),
        })
        .collect();
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let decoded: Vec<Line> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);
}

#[test]
fn json_values_round_trip() {
    use serde_json::{Value, json};
    let rows = vec![
        json!({"id": 1, "name": "a", "tags": ["x", "y"], "ok": true}),
        json!({"id": -2, "score": 1.5, "nested": {"deep": [1, null, "z"]}}),
        json!(null),
        json!([1, 2.5, "three", false, {"k": []}]),
        json!("plain"),
    ];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let decoded: Vec<Value> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);
}

#[test]
fn typed_values_read_as_json() {
    #[derive(Serialize)]
    struct Typed {
        flag: bool,
        maybe: Option<u8>,
        pair: Pair,
        shapes: Vec<Shape>,
        nothing: (),
    }
    let container = compressor()
        .compress_value(&Typed {
            flag: true,
            maybe: None,
            pair: Pair(-1, 'c'),
            shapes: vec![Shape::Empty, Shape::Rect { w: 3, h: 4 }, Shape::Line(1, 2)],
            nothing: (),
        })
        .unwrap();
    let value: serde_json::Value = decompressor().decompress_value(&container).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "flag": true,
            "maybe": null,
            "pair": [-1, "c"],
            "shapes": ["Empty", {"Rect": {"w": 3, "h": 4}}, {"Line": [1, 2]}],
            "nothing": null,
        })
    );
}

#[test]
fn options_and_enums_read_values_stored_without_them() {
    let unit = compressor().compress_value(&()).unwrap();
    assert_eq!(
        decompressor()
            .decompress_value::<Option<u8>>(&unit)
            .unwrap(),
        None
    );
    let plain = compressor().compress_value(&5u8).unwrap();
    assert_eq!(
        decompressor()
            .decompress_value::<Option<u16>>(&plain)
            .unwrap(),
        Some(5)
    );
    let name = compressor().compress_value("Empty").unwrap();
    assert_eq!(
        decompressor().decompress_value::<Shape>(&name).unwrap(),
        Shape::Empty
    );
    let number = compressor().compress_value(&5u8).unwrap();
    let error = decompressor()
        .decompress_value::<Shape>(&number)
        .unwrap_err();
    assert!(matches!(error, SerdeError::Custom(_)), "{error}");
}

#[test]
fn variants_of_another_form_are_rejected() {
    #[derive(Debug, Deserialize)]
    #[expect(dead_code, reason = "only the error is inspected")]
    enum Changed {
        Empty(u8),
        Circle,
    }
    for value in [Shape::Empty, Shape::Circle(1.0)] {
        let container = compressor().compress_value(&value).unwrap();
        assert!(
            layout_error::<Changed>(&container).contains("does not match"),
            "{value:?}"
        );
    }
}

/// Drives a map access out of order: a value first, then two keys in a row.
#[derive(Debug)]
struct Misused;

impl<'de> Deserialize<'de> for Misused {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Misused;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Misused, A::Error> {
                let early = map.next_value::<de::IgnoredAny>().unwrap_err();
                assert!(early.to_string().contains("before"), "{early}");
                assert!(map.size_hint().is_none_or(|hint| hint >= 1));
                map.next_key::<de::IgnoredAny>()?;
                map.next_key::<de::IgnoredAny>()
                    .map(|_| Misused)
                    .map_err(|error| {
                        assert!(error.to_string().contains("without"), "{error}");
                        error
                    })
            }
        }
        d.deserialize_any(V)
    }
}

#[test]
fn map_accesses_used_out_of_order_fail() {
    let map: BTreeMap<u8, u8> = [(1, 2), (3, 4)].into();
    #[derive(Serialize)]
    struct Fields {
        a: u8,
        b: u8,
    }
    for container in [
        compressor().compress_value(&map).unwrap(),
        compressor().compress_value(&Fields { a: 1, b: 2 }).unwrap(),
        compressor().compress_value(&Shape::Circle(1.0)).unwrap(),
    ] {
        let error = decompressor()
            .decompress_value::<Misused>(&container)
            .unwrap_err();
        assert!(matches!(error, SerdeError::Layout(_)), "{error}");
    }
}

#[test]
fn a_variant_read_as_a_map_must_be_read_whole() {
    /// Reads only the variant name of `{name: body}`.
    #[derive(Debug)]
    struct NameOnly;
    impl<'de> Deserialize<'de> for NameOnly {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = NameOnly;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a variant")
                }
                fn visit_map<A: de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<NameOnly, A::Error> {
                    assert_eq!(map.size_hint(), Some(1));
                    map.next_key::<String>()?;
                    Ok(NameOnly)
                }
            }
            d.deserialize_any(V)
        }
    }
    let container = compressor().compress_value(&Shape::Circle(1.0)).unwrap();
    assert!(layout_error::<NameOnly>(&container).contains("unread"));
}

#[test]
fn malformed_maps_and_names_are_rejected_on_encode() {
    use serde::ser::{SerializeMap, SerializeStruct};
    /// Writes a map value before any key.
    struct ValueFirst;
    impl Serialize for ValueFirst {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            map.serialize_value(&1u8)?;
            map.end()
        }
    }
    let error = compressor().compress_value(&ValueFirst).unwrap_err();
    assert!(matches!(error, SerdeError::Unsupported(_)), "{error}");

    /// A field whose name does not fit the descriptor.
    struct LongName;
    impl Serialize for LongName {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let name: &'static str = Box::leak("n".repeat(70_000).into_boxed_str());
            let mut state = serializer.serialize_struct("LongName", 1)?;
            state.serialize_field(name, &1u8)?;
            state.end()
        }
    }
    let error = compressor().compress_value(&LongName).unwrap_err();
    assert!(matches!(error, SerdeError::Unsupported(_)), "{error}");
}

/// Entries of a map in stored order, keys and values as they were written.
#[derive(Debug, PartialEq)]
struct Entries<K, V>(Vec<(K, V)>);

impl<K: Serialize, V: Serialize> Serialize for Entries<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de, K: Deserialize<'de>, V: Deserialize<'de>> Deserialize<'de> for Entries<K, V> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<K, W>(std::marker::PhantomData<(K, W)>);
        impl<'de, K: Deserialize<'de>, W: Deserialize<'de>> Visitor<'de> for V<K, W> {
            type Value = Entries<K, W>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Entries(entries))
            }
        }
        d.deserialize_map(V(std::marker::PhantomData))
    }
}

#[test]
fn string_keyed_maps_get_a_column_per_key() {
    let rows: Vec<BTreeMap<String, u32>> = (0..100)
        .map(|i| [("a".to_string(), i), ("b".to_string(), i * 2)].into())
        .collect();
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let resources = decompressor().decompress(&container).unwrap().resources;
    // Lengths, key positions, and the values of `a` and of `b`.
    assert_eq!(resources[0].outputs.len(), 4);
    assert_eq!(resources[0].outputs[2].content().len(), 400);
    let decoded: Vec<BTreeMap<String, u32>> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);

    // Keys that are not names keep one key column and one value column.
    let numbers: Vec<BTreeMap<u8, u32>> = (0..100).map(|i| [(1, i), (2, i)].into()).collect();
    let container = compressor()
        .compress_rows(&numbers, BlockSize::default())
        .unwrap();
    let resources = decompressor().decompress(&container).unwrap().resources;
    assert_eq!(resources[0].outputs.len(), 3);
}

#[test]
fn map_entries_keep_their_order_and_repeats() {
    let rows = vec![
        Entries(vec![("b".to_string(), 1u8), ("a".to_string(), 2)]),
        Entries(vec![
            ("a".to_string(), 3),
            ("b".to_string(), 4),
            ("a".to_string(), 5),
        ]),
        Entries(vec![]),
        Entries(vec![("c".to_string(), 6)]),
    ];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let decoded: Vec<Entries<String, u8>> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);
}

#[test]
fn names_and_other_keys_mix_in_one_map() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum Key {
        Number(u64),
        Text(String),
        Pair(u8, u8),
    }
    let rows = vec![
        Entries(vec![(Key::Number(1), 1u8), (Key::Pair(2, 3), 2)]),
        Entries(vec![(Key::Text("x".into()), 3), (Key::Number(4), 4)]),
        Entries(vec![(Key::Text("y".into()), 5), (Key::Text("x".into()), 6)]),
    ];
    let container = compressor()
        .compress_rows(&rows, BlockSize::default())
        .unwrap();
    let decoded: Vec<Entries<Key, u8>> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(decoded, rows);
}

#[test]
fn maps_with_many_distinct_keys_stop_naming_them() {
    let row: BTreeMap<String, u16> = (0..300u16).map(|i| (format!("key-{i:03}"), i)).collect();
    let container = compressor().compress_value(&row).unwrap();
    let resources = decompressor().decompress(&container).unwrap().resources;
    // Length, key positions, 256 named value columns, and the unnamed keys
    // and their values.
    assert_eq!(resources[0].outputs.len(), 2 + 256 + 2);
    assert_eq!(
        decompressor()
            .decompress_value::<BTreeMap<String, u16>>(&container)
            .unwrap(),
        row
    );
    let long = BTreeMap::from([("k".repeat(70_000), 1u8), ("short".into(), 2)]);
    round_trip(&long);
}

#[test]
fn named_keys_read_as_enums_newtypes_and_options() {
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    enum Level {
        Info,
        Warn,
    }
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    struct Host(String);
    let levels = BTreeMap::from([(Level::Info, 1u8), (Level::Warn, 2)]);
    round_trip(&levels);
    let hosts = BTreeMap::from([(Host("a".into()), 1u8), (Host("b".into()), 2)]);
    round_trip(&hosts);
    let container = compressor()
        .compress_value(&BTreeMap::from([("a".to_string(), 1u8)]))
        .unwrap();
    assert_eq!(
        decompressor()
            .decompress_value::<BTreeMap<Option<String>, u8>>(&container)
            .unwrap(),
        BTreeMap::from([(Some("a".to_string()), 1)])
    );

    /// A key that records whether its deserializer is human readable.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct Readable(bool);
    impl<'de> Deserialize<'de> for Readable {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            let readable = d.is_human_readable();
            String::deserialize(d).map(|_| Readable(readable))
        }
    }
    assert_eq!(
        decompressor()
            .decompress_value::<BTreeMap<Readable, u8>>(&container)
            .unwrap(),
        BTreeMap::from([(Readable(false), 1)])
    );
}

#[test]
fn keys_of_every_other_form_are_stored_as_values() {
    use serde::ser::{
        SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
        SerializeTupleStruct, SerializeTupleVariant,
    };
    /// A key written through serializer call `0`.
    struct AnyKey(u8);
    impl Serialize for AnyKey {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            assert!(!s.is_human_readable());
            match self.0 {
                0 => s.serialize_bool(true),
                1 => s.serialize_i8(-1),
                2 => s.serialize_i16(-2),
                3 => s.serialize_i32(-3),
                4 => s.serialize_i64(-4),
                5 => s.serialize_i128(-5),
                6 => s.serialize_u8(6),
                7 => s.serialize_u16(7),
                8 => s.serialize_u32(8),
                9 => s.serialize_u64(9),
                10 => s.serialize_u128(10),
                11 => s.serialize_f32(1.5),
                12 => s.serialize_f64(2.5),
                13 => s.serialize_char('c'),
                14 => s.serialize_bytes(b"b"),
                15 => s.serialize_none(),
                16 => s.serialize_some(&1u8),
                17 => s.serialize_unit(),
                18 => s.serialize_unit_struct("U"),
                19 => s.serialize_newtype_variant("E", 0, "N", &1u8),
                20 => {
                    let mut seq = s.serialize_seq(Some(1))?;
                    seq.serialize_element(&1u8)?;
                    seq.end()
                }
                21 => {
                    let mut tuple = s.serialize_tuple(1)?;
                    tuple.serialize_element(&1u8)?;
                    tuple.end()
                }
                22 => {
                    let mut tuple = s.serialize_tuple_struct("T", 1)?;
                    tuple.serialize_field(&1u8)?;
                    tuple.end()
                }
                23 => {
                    let mut tuple = s.serialize_tuple_variant("E", 1, "T", 1)?;
                    tuple.serialize_field(&1u8)?;
                    tuple.end()
                }
                24 => {
                    let mut map = s.serialize_map(Some(1))?;
                    map.serialize_entry(&1u8, &1u8)?;
                    map.end()
                }
                25 => {
                    let mut fields = s.serialize_struct("S", 1)?;
                    fields.serialize_field("f", &1u8)?;
                    fields.end()
                }
                _ => {
                    let mut fields = s.serialize_struct_variant("E", 2, "S", 1)?;
                    fields.serialize_field("f", &1u8)?;
                    fields.end()
                }
            }
        }
    }
    let row = Entries((0..27).map(|i| (AnyKey(i), i)).collect());
    let container = compressor().compress_value(&row).unwrap();
    decompressor()
        .decompress_value::<de::IgnoredAny>(&container)
        .unwrap();
}

#[cfg(not(feature = "no_std"))]
#[test]
fn a_failed_row_forgets_the_map_keys_it_named() {
    /// A map that names a key, then fails in its value.
    struct Fails;
    impl Serialize for Fails {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let mut map = serializer.serialize_map(None)?;
            map.serialize_entry("kept", &1u8)?;
            map.serialize_key("lost")?;
            Err(serde::ser::Error::custom("refused"))
        }
    }
    let mut owner = compressor();
    let mut writer = owner.rows_writer(Vec::new(), BlockSize::default()).unwrap();
    writer.write(&Entries(vec![(7u8, 1u8)])).unwrap();
    assert!(writer.write(&Fails).is_err());
    writer.write(&Entries(vec![(8u8, 2u8)])).unwrap();
    let container = writer.finish().unwrap();
    let resources = decompressor().decompress(&container).unwrap().resources;
    // Lengths, unnamed keys and values: no key column, no named value column.
    assert_eq!(resources[0].outputs.len(), 3);
    let rows: Vec<Entries<u8, u8>> = decompressor().decompress_rows(&container).unwrap();
    assert_eq!(rows, [Entries(vec![(7, 1)]), Entries(vec![(8, 2)])]);
}

#[test]
fn forged_map_keys_are_rejected() {
    // A map with one entry whose key position names a third named key.
    let layout = Layout {
        columns: 3,
        sites: vec![(NO, vec![0]), (NO, vec![]), (NO, vec![]), (NO, vec![1])],
        nodes: vec![
            (MAP, 2, 0, vec![(b"", 0, 1), (b"", 0, 2), (b"k", 0, 3)]),
            (SCALAR, U8, 2, vec![]),
        ],
    };
    let past = forged(
        &layout.bytes(1),
        &[numbers(&[1], 1), numbers(&[3], 1), numbers(&[], 1)],
    );
    assert!(layout_error::<BTreeMap<String, u8>>(&past).contains("past the stored keys"));
    let named = forged(
        &layout.bytes(1),
        &[numbers(&[1], 1), numbers(&[1], 1), numbers(&[9], 1)],
    );
    assert_eq!(
        decompressor()
            .decompress_value::<BTreeMap<String, u8>>(&named)
            .unwrap(),
        BTreeMap::from([("k".to_string(), 9)])
    );
    let lonely = Layout {
        columns: 1,
        sites: vec![(NO, vec![0]), (NO, vec![])],
        nodes: vec![(MAP, 0, 0, vec![(b"", 0, 1)])],
    };
    let one_child = forged(&lonely.bytes(1), &[numbers(&[0], 1)]);
    assert!(layout_error::<BTreeMap<String, u8>>(&one_child).contains("malformed"));
}

#[test]
fn a_failing_key_reports_its_own_error() {
    /// A key whose `Serialize` always fails.
    struct Broken;
    impl Serialize for Broken {
        fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("broken key"))
        }
    }
    let error = compressor()
        .compress_value(&Entries(vec![(Broken, 1u8)]))
        .unwrap_err();
    assert_eq!(error.to_string(), "broken key");
}
