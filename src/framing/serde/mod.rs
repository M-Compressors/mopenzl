//! Columnar compression of `serde` values (`serde` feature, which implies
//! `framed`).
//!
//! Importing `SerdeCompress` (with `compression`) and `SerdeDecompress` (with
//! `decompression`) adds methods to the framed compressor and decompressor
//! that store any `serde::Serialize` value, or a stream of rows, in a framed
//! container.
//!
//! Values are not serialized into one byte stream. Every *place* of the
//! value (a struct field, the elements of a sequence, an enum's variant, the
//! presence flag of an `Option`) gets its own typed column: integers and
//! floats become numeric inputs, strings and byte arrays string inputs, and
//! sequence lengths, variant positions and presence flags numeric inputs of
//! their own. The same field of every row lands in the same column, so a
//! `Vec<Record>` is compressed column by column, which is what OpenZL's numeric
//! and string graphs are built for. Rows are grouped into blocks of about
//! [`BlockSize`] raw bytes; each block is one resource of the container, a
//! self-contained OpenZL frame with one input per column and a layout
//! descriptor in its metadata.
//!
//! # Format
//!
//! The descriptor stores the block's schema: struct field and variant names
//! and the kind of every column. Like JSON, but column by column, the format
//! therefore describes itself:
//!
//! - fields are matched by name, so `skip_serializing_if`, `#[serde(skip)]`,
//!   added, removed or reordered fields and `deny_unknown_fields` behave as
//!   with `serde_json`;
//! - a place may hold values of different shapes (an untagged enum, a
//!   `serde_json::Value`): each shape gets its own columns, and a one-byte
//!   state column records which one every visit took, or that a struct
//!   field was left out;
//! - `deserialize_any` reports the stored value, so untagged, internally and
//!   adjacently tagged enums, `#[serde(flatten)]` and `serde_json::Value`
//!   work; structs read this way are maps keyed by field name, unit variants
//!   their name, and other variants a one-entry map `{name: body}`;
//! - numbers convert as serde's own visitors allow: a stored `u32` reads as
//!   `u64`, `i64` or `f64`, and a value that does not fit, or a float read as
//!   an integer, is an error rather than a reinterpretation.
//!
//! Maps whose keys are names (strings, unit variants, or newtypes around
//! them) are stored like records: each distinct key gets its own place, so
//! the values of `"status"` in every `serde_json::Value` object or
//! `HashMap<String, _>` share columns, and a small key column keeps every
//! map's key order and repeats. A map node names at most 256 keys per block;
//! later new keys, and keys that are not names, are stored as values in one
//! key place, with their values in one value place.
//!
//! The [`columns`] attribute tunes a type for the format: `#[column(id = N)]`
//! stores a field by number instead of by name, and
//! `#[column(codec = "graph")]` compresses a field's columns with a graph of
//! the compressor's choosing instead of its default graph.
//!
//! It cannot store nesting deeper than 128 levels, strings over 4 GiB, or
//! field and variant names of 64 KiB or more. Each column is created when its place
//! is first visited in a block, so a recursive type gets new columns for
//! every level of recursion it reaches.
//!
//! # Examples
//!
//! ```
//! # #[cfg(all(feature = "compression", feature = "decompression"))]
//! # {
//! use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress};
//! use mopenzl::framing::{FramedCompressor, FramedDecompressor};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Debug, PartialEq, Serialize, Deserialize)]
//! struct Reading {
//!     sensor: String,
//!     at: u64,
//!     value: f64,
//!     flag: Option<bool>,
//! }
//!
//! let rows: Vec<Reading> = (0..1000)
//!     .map(|i| Reading {
//!         sensor: format!("sensor-{}", i % 8),
//!         at: 1_700_000_000 + i,
//!         value: f64::from(i as u32) * 0.5,
//!         flag: (i % 3 == 0).then_some(i % 2 == 0),
//!     })
//!     .collect();
//!
//! let mut compressor = FramedCompressor::new(Default::default())?;
//! let container = compressor.compress_rows(&rows, BlockSize::default())?;
//!
//! let mut decompressor = FramedDecompressor::new(Default::default())?;
//! let decoded: Vec<Reading> = decompressor.decompress_rows(&container)?;
//! assert_eq!(decoded, rows);
//! # }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Fields are matched by name, so rows written by an older version of a type
//! read into a newer one, and skipped fields take their default:
//!
//! ```
//! # #[cfg(all(feature = "compression", feature = "decompression"))]
//! # {
//! use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress};
//! use mopenzl::framing::{FramedCompressor, FramedDecompressor};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize)]
//! struct V1 {
//!     id: u32,
//!     #[serde(skip_serializing_if = "Option::is_none")]
//!     note: Option<String>,
//! }
//!
//! #[derive(Debug, PartialEq, Deserialize)]
//! struct V2 {
//!     #[serde(default)]
//!     tags: Vec<String>,
//!     note: Option<String>,
//!     id: u64,
//! }
//!
//! let rows = [
//!     V1 { id: 1, note: None },
//!     V1 { id: 2, note: Some("checked".into()) },
//! ];
//! let container = FramedCompressor::new(Default::default())?
//!     .compress_rows(&rows, BlockSize::default())?;
//! let read: Vec<V2> = FramedDecompressor::new(Default::default())?.decompress_rows(&container)?;
//! assert_eq!(read[0], V2 { tags: vec![], note: None, id: 1 });
//! assert_eq!(read[1].note.as_deref(), Some("checked"));
//! # }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#[cfg(all(feature = "decompression", not(feature = "no_std")))]
use ::core::marker::PhantomData;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use thiserror::Error;

#[cfg(feature = "compression")]
use ::serde::Serialize;
#[cfg(feature = "decompression")]
use ::serde::de::DeserializeOwned;

use super::FramedError;
#[cfg(feature = "compression")]
use super::{
    FramedCompressor, FramedEncodeOperation, FramedEncoderSession, FramedResource, MetadataField,
    ResourceInput,
};
#[cfg(feature = "decompression")]
use super::{FramedDecoderStatus, FramedDecompressor};

mod core;

/// Gives fields a number or a codec in the columnar format; place it above
/// `#[derive(Serialize, Deserialize)]`.
///
/// On a field, `#[column(...)]` takes:
///
/// - `id = N` (`u32`): the field is stored by number instead of by name. A
///   renamed field that keeps its number still reads the rows written
///   before, and rows written before it had a number still read by name. The
///   field also accepts the key `"#N"` from any deserializer (`#[serde(alias)]`),
///   which is how the columnar decoder hands it over, so numbered fields work
///   in untagged and internally tagged enums and `#[serde(flatten)]` too.
///   Only named fields of structs and struct variants take a number, unique
///   within their struct or variant.
/// - `codec = "graph"`: the columns of the field's values (numbers, strings,
///   bytes, at any depth below the field) are compressed by the compressor's
///   graph of that name, each column on its own; lengths, presence flags and
///   variant positions stay with the compressor's graph. The name is a graph
///   registered with [`GraphParams::with_name`](crate::graph::GraphParams::with_name)
///   or a function graph's name in the
///   [`Compressor`](crate::Compressor)'s graph, or a standard graph
///   (`"zstd"`, `"field_lz"`, `"store"`, `"entropy"`, `"constant"`, ...).
///   A graph that takes only serial data (`zstd`, `lz4`, `fse`, ...)
///   receives numbers as little-endian bytes and strings as their contents,
///   with the string lengths left to the compressor's graph; this needs the
///   `conversion` codec feature. The decompressor needs nothing: frames
///   record their codecs.
///
/// The attribute does not change how other formats see the type: a marked
/// field serializes through a newtype that every serializer but the
/// columnar one passes through. `#[columns(crate = "path")]` names this
/// crate if it is renamed. A marked field cannot be skipped or flattened; its
/// own `with` or `serialize_with` is kept, except in generic types.
///
/// # Errors
///
/// Compressing returns [`SerdeError::Codec`] for a codec the compressor has
/// no graph of, one that takes several inputs, or one that does not accept a
/// column's type (for example a numeric graph on a `String` field).
///
/// # Examples
///
/// ```
/// # #[cfg(all(feature = "compression", feature = "decompression"))]
/// # {
/// use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress, columns};
/// use mopenzl::framing::{FramedCompressor, FramedDecompressor};
/// use mopenzl::graph::{GraphBuilder, GraphParams, StandardGraph, StandardNode};
/// use mopenzl::{Compressor, EncoderConfig};
/// use serde::{Deserialize, Serialize};
///
/// #[columns]
/// #[derive(Debug, PartialEq, Serialize, Deserialize)]
/// struct Tick {
///     #[column(id = 1, codec = "deltas")]
///     at: u64,
///     #[column(id = 2, codec = "zstd")]
///     venue: String,
///     #[column(id = 3)]
///     price: u32,
/// }
///
/// // Timestamps as deltas, then field LZ, under the name `deltas`.
/// let mut graphs = GraphBuilder::new();
/// let deltas = graphs.pipeline(&[StandardNode::DeltaInt.into()], StandardGraph::FieldLz)?;
/// graphs.parameterize_graph(deltas, GraphParams::default().with_name("deltas"))?;
/// let graph = graphs.build(StandardGraph::CompressGeneric)?;
/// let compressor = Compressor::builder(EncoderConfig::default()).with_graph(graph).build()?;
///
/// let ticks: Vec<Tick> = (0..1000)
///     .map(|i| Tick { at: 1_700_000_000_000 + i * 15, venue: "XNAS".into(), price: 100 + (i % 7) as u32 })
///     .collect();
/// let container = FramedCompressor::from(compressor).compress_rows(&ticks, BlockSize::default())?;
/// let read: Vec<Tick> = FramedDecompressor::new(Default::default())?.decompress_rows(&container)?;
/// assert_eq!(read, ticks);
///
/// // Other formats see plain fields.
/// assert_eq!(
///     serde_json::to_string(&ticks[0])?,
///     r#"{"at":1700000000000,"venue":"XNAS","price":100}"#,
/// );
/// # }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub use mopenzl_macros::columns;

/// Items the `#[columns]` expansion uses; not public API.
#[doc(hidden)]
pub mod __private {
    pub use ::serde::{Serialize, Serializer};

    /// Serializes `value` inside the newtype named `marker`, which the
    /// columnar encoder reads and other serializers pass through.
    ///
    /// # Errors
    ///
    /// The serializer's or the value's error.
    pub fn column<T, S>(marker: &'static str, value: &T, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: ?Sized + Serialize,
        S: Serializer,
    {
        serializer.serialize_newtype_struct(marker, value)
    }
}

#[cfg(feature = "decompression")]
use self::core::decode::Block;
#[cfg(feature = "compression")]
use self::core::encode::Shredder;
#[cfg(feature = "compression")]
use self::core::route::Routes;

/// Why a value could not be stored or read.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SerdeError {
    /// An error raised by a `Serialize` or `Deserialize` implementation.
    #[error("{0}")]
    Custom(String),
    /// A value or type the columnar format cannot represent.
    #[error("unsupported by the columnar serde format: {0}")]
    Unsupported(&'static str),
    /// The value's shape cannot be stored, for example a struct that writes
    /// one field twice.
    #[error("inconsistent value shape: {0}")]
    Shape(&'static str),
    /// The stored columns do not match the requested type, or are corrupt.
    #[error("invalid columnar layout: {0}")]
    Layout(&'static str),
    /// A decoding limit was exceeded.
    #[error("serde limit exceeded: {0}")]
    Limit(&'static str),
    /// A column codec could not be used: no graph of the compressor has its
    /// name, or the graph does not take the column.
    #[error("column codec `{codec}`: {reason}")]
    Codec {
        /// The codec's name.
        codec: String,
        /// Why it could not be used.
        reason: &'static str,
    },
    /// A container read as one value holds a different number of rows.
    #[error("expected exactly one value, the container holds {0}")]
    ValueCount(u64),
    /// The framed container or a resource's frame failed.
    #[error("framed container: {0}")]
    Framed(#[from] FramedError),
}

impl ::serde::ser::Error for SerdeError {
    fn custom<T: ::core::fmt::Display>(msg: T) -> Self {
        Self::Custom(msg.to_string())
    }
}

impl ::serde::de::Error for SerdeError {
    fn custom<T: ::core::fmt::Display>(msg: T) -> Self {
        Self::Custom(msg.to_string())
    }
}

/// The raw size at which a block of rows is closed as one resource.
///
/// The size counts column bytes, four bytes per string and one per length,
/// variant index or presence flag. A block is closed before the row that
/// would start at or past the size, so every block holds at least one row and
/// may exceed the size by one row. Larger blocks compress better and need
/// more memory on both sides; the default is 1 MiB.
///
/// # Examples
///
/// ```
/// use mopenzl::framing::serde::BlockSize;
///
/// assert_eq!(usize::from(BlockSize::default()), 1 << 20);
/// assert_eq!(usize::from(BlockSize::from(4096)), 4096);
/// ```
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct BlockSize(usize);

impl Default for BlockSize {
    fn default() -> Self {
        Self(1 << 20)
    }
}

impl From<usize> for BlockSize {
    fn from(bytes: usize) -> Self {
        Self(bytes)
    }
}

impl From<BlockSize> for usize {
    fn from(size: BlockSize) -> Self {
        size.0
    }
}

mod sealed {
    pub trait Sealed {}
}

#[cfg(feature = "compression")]
impl sealed::Sealed for FramedCompressor {}
#[cfg(feature = "decompression")]
impl sealed::Sealed for FramedDecompressor {}

/// Columnar `serde` compression for [`FramedCompressor`].
///
/// Each resource is compressed with the compressor's configured graph and
/// container limits.
#[cfg(feature = "compression")]
pub trait SerdeCompress: sealed::Sealed {
    /// Stores one value as a container of a single row.
    ///
    /// # Errors
    ///
    /// The value's own error, a value the format cannot represent (see the
    /// [module documentation](self)), or a container or codec failure.
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(feature = "decompression")]
    /// # {
    /// use mopenzl::framing::serde::{SerdeCompress, SerdeDecompress};
    /// use mopenzl::framing::{FramedCompressor, FramedDecompressor};
    /// use std::collections::BTreeMap;
    ///
    /// let value: BTreeMap<String, Vec<u32>> =
    ///     [("even".into(), vec![0, 2, 4]), ("odd".into(), vec![1, 3])].into();
    /// let container = FramedCompressor::new(Default::default())?.compress_value(&value)?;
    /// let decoded: BTreeMap<String, Vec<u32>> =
    ///     FramedDecompressor::new(Default::default())?.decompress_value(&container)?;
    /// assert_eq!(decoded, value);
    /// # }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    fn compress_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<Vec<u8>, SerdeError>;

    /// Stores rows in blocks of about `block` raw bytes, one resource each.
    /// An empty iterator gives a container without resources.
    ///
    /// # Errors
    ///
    /// As [`Self::compress_value`], for any row.
    fn compress_rows<I>(&mut self, rows: I, block: BlockSize) -> Result<Vec<u8>, SerdeError>
    where
        I: IntoIterator,
        I::Item: Serialize;

    /// Starts a container of rows on a writer. It writes the same bytes as
    /// [`Self::compress_rows`] with the same rows and block size.
    ///
    /// # Errors
    ///
    /// A framing allocation failed.
    ///
    /// # Examples
    ///
    /// ```
    /// # #[cfg(feature = "decompression")]
    /// # {
    /// use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress};
    /// use mopenzl::framing::{FramedCompressor, FramedDecompressor};
    ///
    /// let mut compressor = FramedCompressor::new(Default::default())?;
    /// let mut writer = compressor.rows_writer(Vec::new(), BlockSize::from(64))?;
    /// for i in 0..100u32 {
    ///     writer.write(&(i, i.to_string()))?;
    /// }
    /// let container = writer.finish()?;
    ///
    /// let mut decompressor = FramedDecompressor::new(Default::default())?;
    /// let rows = decompressor.rows_reader::<_, (u32, String)>(&container[..]);
    /// assert_eq!(rows.map(Result::unwrap).last(), Some((99, "99".into())));
    /// # }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[cfg(not(feature = "no_std"))]
    fn rows_writer<W: std::io::Write>(
        &mut self,
        sink: W,
        block: BlockSize,
    ) -> Result<RowWriter<'_, W>, SerdeError>;
}

/// Columnar `serde` decompression for [`FramedDecompressor`].
///
/// The decompressor's container limits apply, and its `max_output_bytes`
/// also bounds the rows plus sequence and map elements of a container, so that
/// rows of zero-sized values cannot spin forever.
#[cfg(feature = "decompression")]
pub trait SerdeDecompress: sealed::Sealed {
    /// Reads a container written by `SerdeCompress::compress_value`.
    ///
    /// # Errors
    ///
    /// [`SerdeError::ValueCount`] unless the container holds exactly one row;
    /// otherwise as [`Self::decompress_rows`].
    fn decompress_value<T: DeserializeOwned>(&mut self, src: &[u8]) -> Result<T, SerdeError>;

    /// Reads every row of a container, holding one decoded resource at a time.
    ///
    /// # Errors
    ///
    /// The type's own error, a type that does not match the stored layout or
    /// one the format cannot read, corrupt values, a limit, or a container or
    /// codec failure.
    fn decompress_rows<T: DeserializeOwned>(&mut self, src: &[u8]) -> Result<Vec<T>, SerdeError>;

    /// Reads rows from a reader, one resource at a time.
    #[cfg(not(feature = "no_std"))]
    fn rows_reader<R: std::io::Read, T: DeserializeOwned>(
        &mut self,
        source: R,
    ) -> RowReader<'_, R, T>;
}

#[cfg(feature = "compression")]
impl SerdeCompress for FramedCompressor {
    fn compress_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<Vec<u8>, SerdeError> {
        let mut shredder = Shredder::default();
        shredder.row(value)?;
        let mut routes = Routes::new(self.raw.graph());
        let mut dst = Vec::new();
        let mut session = self.start()?;
        session.append(&mut dst, FramedEncodeOperation::Process)?;
        emit_block(&mut shredder, &mut routes, &mut session, &mut dst)?;
        session.append(&mut dst, FramedEncodeOperation::Finish)?;
        Ok(dst)
    }

    fn compress_rows<I>(&mut self, rows: I, block: BlockSize) -> Result<Vec<u8>, SerdeError>
    where
        I: IntoIterator,
        I::Item: Serialize,
    {
        let mut shredder = Shredder::default();
        let mut routes = Routes::new(self.raw.graph());
        let mut dst = Vec::new();
        let mut session = self.start()?;
        session.append(&mut dst, FramedEncodeOperation::Process)?;
        for row in rows {
            if shredder.rows() > 0 && shredder.bytes() >= block.0 {
                emit_block(&mut shredder, &mut routes, &mut session, &mut dst)?;
            }
            shredder.row(&row)?;
        }
        if shredder.rows() > 0 {
            emit_block(&mut shredder, &mut routes, &mut session, &mut dst)?;
        }
        session.append(&mut dst, FramedEncodeOperation::Finish)?;
        Ok(dst)
    }

    #[cfg(not(feature = "no_std"))]
    fn rows_writer<W: std::io::Write>(
        &mut self,
        sink: W,
        block: BlockSize,
    ) -> Result<RowWriter<'_, W>, SerdeError> {
        let routes = Routes::new(self.raw.graph());
        Ok(RowWriter {
            writer: self.framed_writer(sink)?,
            shredder: Shredder::default(),
            routes,
            block,
        })
    }
}

/// Queues the shredder's block as one resource of `session`, compressed
/// with the routed graph when its columns carry codecs.
#[cfg(feature = "compression")]
fn queue_block(
    shredder: &mut Shredder,
    routes: &mut Routes,
    mut queue: impl FnMut(FramedResource<'_>) -> Result<(), FramedError>,
) -> Result<(), SerdeError> {
    shredder.flush(|block| {
        let metadata = [MetadataField {
            code: self::core::METADATA_CODE,
            value: block.descriptor,
        }];
        // A frame needs at least one input: rows without columns, such as
        // `()`, are stored as one empty serial input.
        let input = if block.inputs.is_empty() {
            ResourceInput::Serial(&[])
        } else {
            ResourceInput::Typed(block.inputs)
        };
        queue(FramedResource {
            input,
            graph: routes.graph(&block)?,
            metadata: &metadata,
        })
        .map_err(SerdeError::from)
    })
}

/// Queues the shredder's block in `session` and appends its bytes to `dst`.
#[cfg(feature = "compression")]
fn emit_block(
    shredder: &mut Shredder,
    routes: &mut Routes,
    session: &mut FramedEncoderSession<'_>,
    dst: &mut Vec<u8>,
) -> Result<(), SerdeError> {
    queue_block(shredder, routes, |resource| session.resource(resource))?;
    session.append(dst, FramedEncodeOperation::Process)?;
    Ok(())
}

#[cfg(feature = "decompression")]
impl FramedDecompressor {
    /// Calls `each` with every row of the container in `src`.
    fn for_each_row<T: DeserializeOwned>(
        &mut self,
        src: &[u8],
        mut each: impl FnMut(T),
    ) -> Result<(), SerdeError> {
        let mut budget = self.config.max_output_bytes;
        let mut session = self.start();
        let mut at = 0;
        loop {
            let progress = session
                .process(&src[at..], crate::DecodeOperation::Finish)
                .map_err(|failure| failure.error)?;
            at += progress.consumed;
            if let Some(resource) = progress.resource {
                let mut block = Block::new(resource, budget)?;
                while block.rows() > 0 {
                    each(block.row()?);
                }
                block.finish()?;
                budget = block.budget();
            }
            if progress.status == FramedDecoderStatus::Finished {
                return Ok(());
            }
        }
    }
}

#[cfg(feature = "decompression")]
impl SerdeDecompress for FramedDecompressor {
    fn decompress_value<T: DeserializeOwned>(&mut self, src: &[u8]) -> Result<T, SerdeError> {
        let mut value = None;
        let mut count = 0u64;
        self.for_each_row(src, |row: T| {
            count += 1;
            value.get_or_insert(row);
        })?;
        match value {
            Some(value) if count == 1 => Ok(value),
            _ => Err(SerdeError::ValueCount(count)),
        }
    }

    fn decompress_rows<T: DeserializeOwned>(&mut self, src: &[u8]) -> Result<Vec<T>, SerdeError> {
        let mut rows = Vec::new();
        self.for_each_row(src, |row| rows.push(row))?;
        Ok(rows)
    }

    #[cfg(not(feature = "no_std"))]
    fn rows_reader<R: std::io::Read, T: DeserializeOwned>(
        &mut self,
        source: R,
    ) -> RowReader<'_, R, T> {
        RowReader {
            budget: self.config.max_output_bytes,
            reader: self.framed_reader(source),
            block: None,
            done: false,
            row: PhantomData,
        }
    }
}

/// Writes rows to a framed container on a writer, one resource per block.
///
/// Built by [`SerdeCompress::rows_writer`]. The current block is held in
/// memory until it reaches its [`BlockSize`]; nothing is written on drop, so
/// call [`Self::finish`].
#[cfg(all(feature = "compression", not(feature = "no_std")))]
#[derive(Debug)]
pub struct RowWriter<'a, W> {
    writer: super::FramedWriter<'a, W>,
    shredder: Shredder,
    routes: Routes,
    block: BlockSize,
}

#[cfg(all(feature = "compression", not(feature = "no_std")))]
impl<W: std::io::Write> RowWriter<'_, W> {
    /// Appends one row, first queueing the current block as a resource if it
    /// has reached the block size. On error the row was not written; a
    /// transport error leaves the block queued for a retry.
    ///
    /// # Errors
    ///
    /// As [`SerdeCompress::compress_rows`], or a transport failure.
    pub fn write<T: Serialize + ?Sized>(&mut self, row: &T) -> Result<(), SerdeError> {
        if self.shredder.rows() > 0 && self.shredder.bytes() >= self.block.0 {
            self.queue()?;
        }
        self.shredder.row(row)
    }

    /// Queues the current block as a resource, even if it is below the block
    /// size, and flushes everything queued to the sink.
    ///
    /// # Errors
    ///
    /// A container or codec failure, or a transport failure; retrying keeps
    /// the unwritten bytes.
    pub fn flush(&mut self) -> Result<(), SerdeError> {
        if self.shredder.rows() > 0 {
            self.queue()?;
        }
        self.writer.flush()?;
        Ok(())
    }

    /// Writes the last block, the directory and the footer, and returns the
    /// sink.
    ///
    /// # Errors
    ///
    /// As [`Self::flush`]; the writer is consumed either way.
    pub fn finish(mut self) -> Result<W, SerdeError> {
        if self.shredder.rows() > 0 {
            self.queue()?;
        }
        self.writer.finish().map_err(|failure| failure.error.into())
    }

    fn queue(&mut self) -> Result<(), SerdeError> {
        let writer = &mut self.writer;
        queue_block(&mut self.shredder, &mut self.routes, |resource| {
            writer.resource(resource)
        })
    }
}

/// Reads rows from a framed container on a reader, one resource at a time.
///
/// Built by [`SerdeDecompress::rows_reader`]. Yields `Err` once for a failed
/// row, resource or container and then ends, except after a transport error,
/// which may be retried by calling `next` again.
#[cfg(all(feature = "decompression", not(feature = "no_std")))]
#[derive(Debug)]
pub struct RowReader<'a, R, T> {
    reader: super::FramedReader<'a, R>,
    block: Option<Block>,
    budget: u64,
    done: bool,
    row: PhantomData<fn() -> T>,
}

#[cfg(all(feature = "decompression", not(feature = "no_std")))]
impl<R: std::io::Read, T: DeserializeOwned> RowReader<'_, R, T> {
    fn advance(&mut self) -> Result<Option<T>, SerdeError> {
        loop {
            if let Some(block) = &mut self.block {
                if block.rows() > 0 {
                    return block.row().map(Some);
                }
                block.finish()?;
                self.budget = block.budget();
                self.block = None;
            }
            match self.reader.read_resource()? {
                Some(resource) => self.block = Some(Block::new(resource, self.budget)?),
                None => return Ok(None),
            }
        }
    }
}

#[cfg(all(feature = "decompression", not(feature = "no_std")))]
impl<R: std::io::Read, T: DeserializeOwned> Iterator for RowReader<'_, R, T> {
    type Item = Result<T, SerdeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = self.advance();
        match result {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(SerdeError::Framed(FramedError::Io(error))) => {
                Some(Err(SerdeError::Framed(FramedError::Io(error))))
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}
