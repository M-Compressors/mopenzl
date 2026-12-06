//! Columnar layout shared by the row encoder and decoder.
//!
//! A value is walked as a tree of *sites* and *nodes*. A site is a place in
//! the value: the root of a row, a struct field (keyed by name), a tuple
//! element (by position), an `Option`'s value, a sequence's elements, a map's
//! keys or values, an enum variant's body (by variant name and form). A node
//! is one shape a site took: the first visit with a shape creates the node,
//! and every later visit with that shape (the same field of the next row,
//! the next element of the same sequence) appends to the node's column.
//!
//! A site that took several shapes, or that a struct or tuple left out of
//! some of its visits, gets a *state* column: one byte per visit, 0 for
//! absent and `k` for its `k`-th shape. The block's schema (sites, nodes,
//! names and column kinds) is stored in its descriptor, so the decoder can
//! report what a value holds (`deserialize_any`) and match fields and
//! variants by name.

#[cfg(feature = "decompression")]
pub(super) mod decode;
#[cfg(feature = "compression")]
pub(super) mod encode;
#[cfg(feature = "compression")]
pub(super) mod route;

use crate::DataType;

/// Resource metadata code of the layout descriptor.
pub(super) const METADATA_CODE: [u8; 2] = *b"SD";
/// Descriptor version written by this encoder.
const LAYOUT_VERSION: u8 = 2;
/// Deepest nesting of values, as in `serde_json`'s recursion limit.
pub(super) const MAX_DEPTH: usize = 128;
/// Most named keys one map node takes in a block; later new keys are stored
/// as values at the map's key site, so a map keyed by identifiers cannot
/// create a column per identifier.
#[cfg(feature = "compression")]
pub(super) const MAX_KEYS: usize = 256;
/// The prefix of the newtype names `#[columns]` wraps marked fields in; the
/// encoder reads a field's number and codec from the rest of the name.
#[cfg(feature = "compression")]
pub(super) const MARKER: &str = "\0mopenzl:";
/// A child name length that announces a field number in its place.
pub(super) const NUMBERED: u16 = u16::MAX;
/// The integer metadata of a column input that names its codec: `k + 1`
/// for the block's `k`-th codec.
#[cfg(feature = "compression")]
pub(super) const CODEC_SLOT: i32 = 0x6d7a_6c63;
/// A missing column, site or node.
pub(super) const NONE: u32 = u32::MAX;
/// The site every row is written at.
pub(super) const ROOT: u32 = 0;

/// What one column stores.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Bool,
    U8,
    U16,
    U32,
    U64,
    U128,
    I8,
    I16,
    I32,
    I64,
    I128,
    F32,
    F64,
    Char,
    Str,
    Bytes,
    /// Sequence and map lengths, narrowed to the block's widest value.
    Len,
    /// Option presence flags, 0 or 1.
    Some,
    /// Variant positions in their enum node, narrowed like lengths.
    Tag,
    /// Site states: 0 absent, `k` the site's `k`-th shape.
    State,
}

impl Kind {
    /// Kinds a scalar node may hold, in descriptor order.
    #[cfg(feature = "decompression")]
    const SCALARS: [Self; 16] = [
        Self::Bool,
        Self::U8,
        Self::U16,
        Self::U32,
        Self::U64,
        Self::U128,
        Self::I8,
        Self::I16,
        Self::I32,
        Self::I64,
        Self::I128,
        Self::F32,
        Self::F64,
        Self::Char,
        Self::Str,
        Self::Bytes,
    ];

    /// The descriptor byte of a scalar kind.
    #[cfg(feature = "compression")]
    const fn byte(self) -> u8 {
        self as u8
    }

    /// The scalar kind a descriptor byte names.
    #[cfg(feature = "decompression")]
    fn scalar(byte: u8) -> Option<Self> {
        Self::SCALARS.get(usize::from(byte)).copied()
    }

    /// The frame type of the column and its element width; `None` for the
    /// narrowed kinds, whose width is any of 1, 2, 4 or 8.
    const fn layout(self) -> (DataType, Option<usize>) {
        match self {
            Self::Bool | Self::U8 | Self::I8 | Self::Some | Self::State => {
                (DataType::Numeric, Some(1))
            }
            Self::U16 | Self::I16 => (DataType::Numeric, Some(2)),
            Self::U32 | Self::I32 | Self::F32 | Self::Char => (DataType::Numeric, Some(4)),
            Self::U64 | Self::I64 | Self::F64 => (DataType::Numeric, Some(8)),
            Self::U128 | Self::I128 => (DataType::Struct, Some(16)),
            Self::Str | Self::Bytes => (DataType::String, None),
            Self::Len | Self::Tag => (DataType::Numeric, None),
        }
    }
}

/// One shape a site took.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Shape {
    /// `()`, unit structs: no column, no children.
    Unit,
    /// One scalar column.
    Scalar(Kind),
    /// A presence column; the value is child 0.
    Option,
    /// A length column; every element is child 0.
    Seq,
    /// A length column and a key column; keys that are not names are
    /// child 0 and their values child 1, named keys children 2 and up.
    Map,
    /// A tag column; children are the variants seen, keyed by name and form.
    Enum,
    /// Tuples and tuple structs: children by position.
    Tuple,
    /// Structs: children by field name.
    Struct,
}

impl Shape {
    /// The kind of the node's own column, if it has one.
    pub(super) const fn kind(self) -> Option<Kind> {
        match self {
            Self::Unit | Self::Tuple | Self::Struct => None,
            Self::Scalar(kind) => Some(kind),
            Self::Option => Some(Kind::Some),
            Self::Seq | Self::Map => Some(Kind::Len),
            Self::Enum => Some(Kind::Tag),
        }
    }

    /// The descriptor bytes: a code, and the kind of a scalar.
    #[cfg(feature = "compression")]
    const fn bytes(self) -> (u8, u8) {
        match self {
            Self::Unit => (0, 0),
            Self::Scalar(kind) => (1, kind.byte()),
            Self::Option => (2, 0),
            Self::Seq => (3, 0),
            Self::Map => (4, 0),
            Self::Enum => (5, 0),
            Self::Tuple => (6, 0),
            Self::Struct => (7, 0),
        }
    }

    /// The shape descriptor bytes name.
    #[cfg(feature = "decompression")]
    fn from_bytes(code: u8, kind: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Unit,
            1 => Self::Scalar(Kind::scalar(kind)?),
            2 => Self::Option,
            3 => Self::Seq,
            4 => Self::Map,
            5 => Self::Enum,
            6 => Self::Tuple,
            7 => Self::Struct,
            _ => return None,
        })
    }

    /// The most children a node of this shape has; `None` for any number.
    #[cfg(feature = "decompression")]
    const fn max_children(self) -> Option<usize> {
        match self {
            Self::Unit | Self::Scalar(_) => Some(0),
            Self::Option | Self::Seq => Some(1),
            Self::Map | Self::Enum | Self::Tuple | Self::Struct => None,
        }
    }
}

/// How a variant carries its data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Form {
    Unit,
    Newtype,
    Tuple,
    Struct,
}

impl Form {
    #[cfg(feature = "decompression")]
    fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => Self::Unit,
            1 => Self::Newtype,
            2 => Self::Tuple,
            3 => Self::Struct,
            _ => return None,
        })
    }
}

/// The smallest numeric width that holds `max`.
#[cfg(feature = "compression")]
pub(super) const fn narrow_width(max: u64) -> usize {
    if max <= u8::MAX as u64 {
        1
    } else if max <= u16::MAX as u64 {
        2
    } else if max <= u32::MAX as u64 {
        4
    } else {
        8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "compression", feature = "decompression"))]
    #[test]
    fn shapes_and_kinds_round_trip_through_their_bytes() {
        for kind in Kind::SCALARS {
            assert_eq!(Kind::scalar(kind.byte()), Some(kind));
        }
        assert_eq!(Kind::scalar(Kind::Len.byte()), None);
        for shape in [
            Shape::Unit,
            Shape::Scalar(Kind::Char),
            Shape::Option,
            Shape::Seq,
            Shape::Map,
            Shape::Enum,
            Shape::Tuple,
            Shape::Struct,
        ] {
            let (code, kind) = shape.bytes();
            assert_eq!(Shape::from_bytes(code, kind), Some(shape));
        }
        assert_eq!(Shape::from_bytes(8, 0), None);
        assert_eq!(Shape::from_bytes(1, 16), None);
    }

    #[cfg(feature = "decompression")]
    #[test]
    fn forms_and_child_counts_follow_the_shapes() {
        assert_eq!(Form::from_byte(3), Some(Form::Struct));
        assert_eq!(Form::from_byte(4), None);
        assert_eq!(Shape::Scalar(Kind::U8).max_children(), Some(0));
        assert_eq!(Shape::Seq.max_children(), Some(1));
        assert_eq!(Shape::Map.max_children(), None);
        assert_eq!(Shape::Struct.max_children(), None);
    }

    #[test]
    fn kind_layouts_follow_the_frame_types() {
        assert_eq!(Kind::State.layout(), (DataType::Numeric, Some(1)));
        assert_eq!(Kind::I16.layout(), (DataType::Numeric, Some(2)));
        assert_eq!(Kind::Char.layout(), (DataType::Numeric, Some(4)));
        assert_eq!(Kind::F64.layout(), (DataType::Numeric, Some(8)));
        assert_eq!(Kind::I128.layout(), (DataType::Struct, Some(16)));
        assert_eq!(Kind::Bytes.layout(), (DataType::String, None));
        assert_eq!(Kind::Tag.layout(), (DataType::Numeric, None));
    }

    #[test]
    fn shapes_without_a_column_have_no_kind() {
        assert_eq!(Shape::Unit.kind(), None);
        assert_eq!(Shape::Tuple.kind(), None);
        assert_eq!(Shape::Struct.kind(), None);
        assert_eq!(Shape::Map.kind(), Some(Kind::Len));
        assert_eq!(Shape::Enum.kind(), Some(Kind::Tag));
        assert_eq!(Shape::Option.kind(), Some(Kind::Some));
    }

    #[cfg(feature = "compression")]
    #[test]
    fn narrow_widths_fit_the_maximum() {
        assert_eq!(narrow_width(0), 1);
        assert_eq!(narrow_width(255), 1);
        assert_eq!(narrow_width(256), 2);
        assert_eq!(narrow_width(65_536), 4);
        assert_eq!(narrow_width(u64::from(u32::MAX) + 1), 8);
    }
}
