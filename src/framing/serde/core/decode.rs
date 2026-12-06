//! Columns to rows: a [`serde::Deserializer`] that walks the block's stored
//! schema. Every value it reads reports its stored shape and kind, so the
//! type's own visitors decide what they accept: self-describing calls
//! (`deserialize_any`) see the stored value, struct fields and variants are
//! matched by name, and numbers convert as serde's primitive visitors allow.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::Range;

use ::serde::de::{self, DeserializeOwned, DeserializeSeed, Visitor};
use ::serde::forward_to_deserialize_any;

use super::{Form, Kind, LAYOUT_VERSION, MAX_DEPTH, METADATA_CODE, NONE, NUMBERED, ROOT, Shape};
use crate::DataType;
use crate::TypedOutput;
use crate::framing::DecodedResource;
use crate::framing::serde::SerdeError;

const EXHAUSTED: SerdeError = SerdeError::Layout("a column ended before the rows did");
const MALFORMED: SerdeError = SerdeError::Layout("a malformed layout descriptor");
const MISMATCH: SerdeError = SerdeError::Layout("the type does not match the stored layout");
const ABSENT: SerdeError = SerdeError::Layout("a value is absent outside a struct or tuple");
const UNREAD: SerdeError = SerdeError::Layout("the type left stored values unread");
const NO_PLACE: SerdeError = SerdeError::Layout("a value has no stored place");
const NO_SHAPE: SerdeError = SerdeError::Layout("a value has a shape its place does not");
const LIMIT: SerdeError = SerdeError::Limit("more rows, fields and elements than the output limit");

/// Read position in one column.
#[derive(Clone, Copy, Debug, Default)]
struct Cursor {
    /// Next content byte.
    at: usize,
    /// Next string length.
    string: usize,
}

/// A place in the value.
#[derive(Clone, Debug)]
struct Site {
    /// The state column, or [`NONE`] when the site always takes its only shape.
    state: u32,
    /// Its nodes, in `Schema::alts`.
    alts: Range<usize>,
}

/// A child of a node.
#[derive(Debug)]
struct Child {
    name: Box<str>,
    form: Form,
    /// The site; [`NONE`] for unit variants.
    site: u32,
    /// The site's node when it always takes its only shape, else [`NONE`].
    only: u32,
}

/// One shape of a site.
#[derive(Clone, Debug)]
struct Node {
    shape: Shape,
    column: u32,
    /// A map's key column, or [`NONE`] when every key is stored at child 0.
    keys: u32,
    /// Its children, in `Schema::children`.
    children: Range<usize>,
    /// Every child site is always present with one shape.
    stable: bool,
}

/// A block's schema, as its descriptor stores it.
#[derive(Debug, Default)]
struct Schema {
    rows: u64,
    kinds: Vec<Kind>,
    sites: Vec<Site>,
    nodes: Vec<Node>,
    alts: Vec<u32>,
    children: Vec<Child>,
}

/// Little-endian fields of a descriptor.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], SerdeError> {
        let (head, rest) = self.bytes.split_at_checked(len).ok_or(MALFORMED)?;
        self.bytes = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], SerdeError> {
        let (head, rest) = self.bytes.split_first_chunk::<N>().ok_or(MALFORMED)?;
        self.bytes = rest;
        Ok(*head)
    }

    fn u8(&mut self) -> Result<u8, SerdeError> {
        self.array::<1>().map(|[byte]| byte)
    }

    fn u32(&mut self) -> Result<u32, SerdeError> {
        self.array().map(u32::from_le_bytes)
    }

    /// A count of entries of at least `size` bytes each, checked against the
    /// bytes left so that allocations stay bounded by the descriptor.
    fn count(&mut self, size: usize) -> Result<usize, SerdeError> {
        let count = self.u32()? as usize;
        if count.saturating_mul(size) > self.bytes.len() {
            return Err(MALFORMED);
        }
        Ok(count)
    }
}

impl Schema {
    /// Parses and validates a descriptor: every column has exactly one owner
    /// (a node or a site's states), every site but the root and every node
    /// is referenced exactly once, so the reachable schema is a tree no
    /// larger than the descriptor.
    fn parse(bytes: &[u8]) -> Result<Self, SerdeError> {
        let mut reader = Reader { bytes };
        if reader.u8()? != LAYOUT_VERSION {
            return Err(SerdeError::Layout("an unsupported layout version"));
        }
        let rows = u64::from_le_bytes(reader.array()?);
        let columns = reader.u32()? as usize;
        let sites = reader.count(5)?;
        let nodes = reader.count(10)?;
        if sites == 0 || columns > sites + nodes {
            return Err(MALFORMED);
        }
        let mut schema = Self {
            rows,
            ..Self::default()
        };
        let mut kinds: Vec<Option<Kind>> = alloc::vec![None; columns];
        let mut claim = |column: u32, kind: Kind| match kinds.get_mut(column as usize) {
            Some(slot @ None) => {
                *slot = Some(kind);
                Ok(())
            }
            _ => Err(MALFORMED),
        };
        let mut node_used = alloc::vec![false; nodes];
        for _ in 0..sites {
            let state = reader.u32()?;
            let count = usize::from(reader.u8()?);
            let start = schema.alts.len();
            for _ in 0..count {
                let node = reader.u32()?;
                match node_used.get_mut(node as usize) {
                    Some(used @ false) => *used = true,
                    _ => return Err(MALFORMED),
                }
                schema.alts.push(node);
            }
            if state == NONE {
                if count > 1 {
                    return Err(MALFORMED);
                }
            } else {
                claim(state, Kind::State)?;
            }
            schema.sites.push(Site {
                state,
                alts: start..schema.alts.len(),
            });
        }
        let mut site_used = alloc::vec![false; sites];
        site_used[ROOT as usize] = true;
        for _ in 0..nodes {
            let [code, kind] = reader.array()?;
            let shape = Shape::from_bytes(code, kind).ok_or(MALFORMED)?;
            let column = reader.u32()?;
            match shape.kind() {
                Some(kind) => claim(column, kind)?,
                None if column == NONE => {}
                None => return Err(MALFORMED),
            }
            let keys = if shape == Shape::Map {
                reader.u32()?
            } else {
                NONE
            };
            if keys != NONE {
                claim(keys, Kind::Tag)?;
            }
            let count = reader.count(7)?;
            // A map's first two children are its unnamed keys and values.
            if shape.max_children().is_some_and(|max| count > max)
                || (shape == Shape::Map && count == 1)
            {
                return Err(MALFORMED);
            }
            let start = schema.children.len();
            let mut stable = true;
            for _ in 0..count {
                let len = u16::from_le_bytes(reader.array()?);
                // A numbered struct field reads as `#N`, the alias
                // `#[columns]` gives the field.
                let name: Box<str> = if len == NUMBERED {
                    if shape != Shape::Struct {
                        return Err(MALFORMED);
                    }
                    alloc::format!("#{}", reader.u32()?).into()
                } else {
                    let bytes = reader.take(usize::from(len))?;
                    core::str::from_utf8(bytes).map_err(|_| MALFORMED)?.into()
                };
                let form = Form::from_byte(reader.u8()?).ok_or(MALFORMED)?;
                let site = reader.u32()?;
                let unit = shape == Shape::Enum && form == Form::Unit;
                let mut only = NONE;
                if form != Form::Unit && shape != Shape::Enum {
                    return Err(MALFORMED);
                }
                if unit {
                    if site != NONE {
                        return Err(MALFORMED);
                    }
                } else {
                    match site_used.get_mut(site as usize) {
                        Some(used @ false) => *used = true,
                        _ => return Err(MALFORMED),
                    }
                    let entry = &schema.sites[site as usize];
                    stable &= entry.state == NONE;
                    if entry.state == NONE && entry.alts.len() == 1 {
                        only = schema.alts[entry.alts.start];
                    }
                }
                schema.children.push(Child {
                    name,
                    form,
                    site,
                    only,
                });
            }
            schema.nodes.push(Node {
                shape,
                column,
                keys,
                children: start..schema.children.len(),
                stable,
            });
        }
        if !reader.bytes.is_empty() {
            return Err(MALFORMED);
        }
        schema.kinds = kinds.into_iter().collect::<Option<_>>().ok_or(MALFORMED)?;
        Ok(schema)
    }
}

/// The struct-field order a type asked for last, and whether it matches the
/// stored children exactly.
#[derive(Clone, Copy, Debug)]
struct Plan {
    /// Address of the field list, which derived types keep in a `static`.
    fields: usize,
    len: usize,
    positional: bool,
}

/// One decoded resource, read row by row.
#[derive(Debug)]
pub(in crate::framing::serde) struct Block {
    schema: Schema,
    columns: Vec<TypedOutput>,
    cursors: Vec<Cursor>,
    /// Per node: the struct-field order seen last.
    plans: Vec<Plan>,
    rows: u64,
    /// Rows, struct fields and sequence or map elements the container may
    /// still produce.
    budget: u64,
}

impl Block {
    /// Validates a resource's descriptor and columns.
    ///
    /// `budget` bounds the rows, struct fields and sequence and map elements
    /// still to be decoded, so that zero-sized values cannot spin forever.
    ///
    /// # Errors
    ///
    /// A missing, repeated or malformed descriptor, columns that disagree with
    /// it, or more rows than `budget`.
    pub(in crate::framing::serde) fn new(
        resource: DecodedResource,
        budget: u64,
    ) -> Result<Self, SerdeError> {
        let mut descriptors = resource
            .metadata
            .iter()
            .filter(|entry| entry.code == METADATA_CODE);
        let (Some(entry), None) = (descriptors.next(), descriptors.next()) else {
            return Err(SerdeError::Layout(
                "a resource needs exactly one layout descriptor",
            ));
        };
        let schema = Schema::parse(&entry.value)?;
        let mut columns = resource.outputs;
        // The encoder stores a block without columns as one empty serial input.
        if schema.kinds.is_empty()
            && let [only] = &columns[..]
            && only.data_type() == DataType::Serial
            && only.is_empty()
        {
            columns.clear();
        }
        if columns.len() != schema.kinds.len() {
            return Err(SerdeError::Layout(
                "the resource has a different number of columns than its descriptor",
            ));
        }
        if !columns
            .iter()
            .zip(&schema.kinds)
            .all(|(output, &kind)| fits(output, kind))
        {
            return Err(SerdeError::Layout("a column does not have its kind's type"));
        }
        let plan = Plan {
            fields: 0,
            len: 0,
            positional: false,
        };
        let mut block = Self {
            cursors: alloc::vec![Cursor::default(); columns.len()],
            plans: alloc::vec![plan; schema.nodes.len()],
            rows: schema.rows,
            columns,
            schema,
            budget,
        };
        block.charge(block.rows)?;
        Ok(block)
    }

    /// Rows not read yet.
    pub(in crate::framing::serde) const fn rows(&self) -> u64 {
        self.rows
    }

    /// The budget left for later blocks.
    pub(in crate::framing::serde) const fn budget(&self) -> u64 {
        self.budget
    }

    /// Reads the next row. Call only while [`Self::rows`] is not zero.
    ///
    /// # Errors
    ///
    /// The type's own error, a type that does not match the stored values,
    /// invalid stored values, or an exhausted budget.
    pub(in crate::framing::serde) fn row<T: DeserializeOwned>(&mut self) -> Result<T, SerdeError> {
        self.rows -= 1;
        let Some(node) = self.pick(ROOT)? else {
            return Err(ABSENT);
        };
        T::deserialize(RowDeserializer {
            block: self,
            node,
            depth: 0,
        })
    }

    /// Checks, after the last row, that every column was read to its end.
    ///
    /// # Errors
    ///
    /// Columns with unread values.
    pub(in crate::framing::serde) fn finish(&self) -> Result<(), SerdeError> {
        let consumed = self
            .columns
            .iter()
            .zip(&self.cursors)
            .all(|(column, cursor)| {
                cursor.at == column.content().len() && cursor.string == column.string_lens().len()
            });
        if consumed { Ok(()) } else { Err(UNREAD) }
    }

    fn charge(&mut self, count: u64) -> Result<(), SerdeError> {
        let Some(budget) = self.budget.checked_sub(count) else {
            return Err(LIMIT);
        };
        self.budget = budget;
        Ok(())
    }

    /// The node `site` takes in its next visit, or `None` when it is absent.
    fn pick(&mut self, site: u32) -> Result<Option<u32>, SerdeError> {
        let Some(entry) = self.schema.sites.get(site as usize) else {
            return Err(NO_PLACE);
        };
        let (state, alts) = (entry.state, entry.alts.clone());
        let alt = if state == NONE {
            0
        } else {
            match self.fixed::<1>(state)? {
                [0] => return Ok(None),
                [state] => usize::from(state - 1),
            }
        };
        if alt < alts.len() {
            Ok(Some(self.schema.alts[alts.start + alt]))
        } else {
            Err(NO_SHAPE)
        }
    }

    fn node(&self, node: u32) -> &Node {
        &self.schema.nodes[node as usize]
    }

    fn child(&self, node: u32, index: usize) -> Option<&Child> {
        self.schema.children[self.node(node).children.clone()].get(index)
    }

    /// Whether a struct visit can hand `fields` over positionally: the node's
    /// children are always present and carry exactly these names in order.
    fn positional(&mut self, node: u32, fields: &'static [&'static str]) -> bool {
        let plan = &self.plans[node as usize];
        if plan.fields == fields.as_ptr().addr() && plan.len == fields.len() {
            return plan.positional;
        }
        let entry = self.node(node);
        let children = &self.schema.children[entry.children.clone()];
        let positional = entry.stable
            && children.len() == fields.len()
            && children
                .iter()
                .zip(fields)
                .all(|(child, field)| *child.name == **field);
        self.plans[node as usize] = Plan {
            fields: fields.as_ptr().addr(),
            len: fields.len(),
            positional,
        };
        positional
    }

    fn fixed<const N: usize>(&mut self, column: u32) -> Result<[u8; N], SerdeError> {
        let index = column as usize;
        let cursor = &mut self.cursors[index];
        let Some(bytes) = self.columns[index]
            .content()
            .get(cursor.at..)
            .and_then(|rest| rest.first_chunk::<N>())
        else {
            return Err(EXHAUSTED);
        };
        cursor.at += N;
        Ok(*bytes)
    }

    /// A length or variant position at the column's narrowed width.
    fn wide(&mut self, column: u32) -> Result<u64, SerdeError> {
        let index = column as usize;
        let output = &self.columns[index];
        let width = output.width();
        let cursor = &mut self.cursors[index];
        let Some(bytes) = output
            .content()
            .get(cursor.at..cursor.at.saturating_add(width))
            .filter(|bytes| !bytes.is_empty())
        else {
            return Err(EXHAUSTED);
        };
        cursor.at += width;
        let mut value = [0; 8];
        value[..width].copy_from_slice(bytes);
        Ok(u64::from_le_bytes(value))
    }

    fn string(&mut self, column: u32) -> Result<&[u8], SerdeError> {
        let index = column as usize;
        let output = &self.columns[index];
        let cursor = &mut self.cursors[index];
        let Some(&len) = output.string_lens().get(cursor.string) else {
            return Err(EXHAUSTED);
        };
        let Some(bytes) = output
            .content()
            .get(cursor.at..)
            .and_then(|rest| rest.get(..len as usize))
        else {
            return Err(EXHAUSTED);
        };
        cursor.at += len as usize;
        cursor.string += 1;
        Ok(bytes)
    }

    fn text(&mut self, column: u32) -> Result<&str, SerdeError> {
        core::str::from_utf8(self.string(column)?)
            .map_err(|_| SerdeError::Layout("a string is not UTF-8"))
    }
}

/// Whether a decoded output can hold a column of `kind`.
fn fits(output: &TypedOutput, kind: Kind) -> bool {
    let (data_type, width) = kind.layout();
    if output.data_type() != data_type {
        return false;
    }
    match width {
        Some(width) => output.width() == width || output.is_empty(),
        None => data_type == DataType::String || matches!(output.width(), 0 | 1 | 2 | 4 | 8),
    }
}

/// Deserializes one value stored as `node`.
struct RowDeserializer<'b> {
    block: &'b mut Block,
    node: u32,
    depth: usize,
}

impl<'b> RowDeserializer<'b> {
    fn shape(&self) -> Shape {
        self.block.node(self.node).shape
    }

    fn column(&self) -> u32 {
        self.block.node(self.node).column
    }

    /// The site of child `index`, or [`NONE`] when the node has none.
    fn slot(&self, index: usize) -> u32 {
        self.block
            .child(self.node, index)
            .map_or(NONE, |child| child.site)
    }

    fn scalar<'de, V: Visitor<'de>>(self, kind: Kind, visitor: V) -> Result<V::Value, SerdeError> {
        let column = self.column();
        let block = self.block;
        match kind {
            Kind::Bool => match block.fixed(column)? {
                [0] => visitor.visit_bool(false),
                [1] => visitor.visit_bool(true),
                _ => Err(SerdeError::Layout("a bool other than 0 or 1")),
            },
            Kind::U8 => visitor.visit_u8(u8::from_le_bytes(block.fixed(column)?)),
            Kind::U16 => visitor.visit_u16(u16::from_le_bytes(block.fixed(column)?)),
            Kind::U32 => visitor.visit_u32(u32::from_le_bytes(block.fixed(column)?)),
            Kind::U64 => visitor.visit_u64(u64::from_le_bytes(block.fixed(column)?)),
            Kind::U128 => visitor.visit_u128(u128::from_le_bytes(block.fixed(column)?)),
            Kind::I8 => visitor.visit_i8(i8::from_le_bytes(block.fixed(column)?)),
            Kind::I16 => visitor.visit_i16(i16::from_le_bytes(block.fixed(column)?)),
            Kind::I32 => visitor.visit_i32(i32::from_le_bytes(block.fixed(column)?)),
            Kind::I64 => visitor.visit_i64(i64::from_le_bytes(block.fixed(column)?)),
            Kind::I128 => visitor.visit_i128(i128::from_le_bytes(block.fixed(column)?)),
            Kind::F32 => {
                visitor.visit_f32(f32::from_bits(u32::from_le_bytes(block.fixed(column)?)))
            }
            Kind::F64 => {
                visitor.visit_f64(f64::from_bits(u64::from_le_bytes(block.fixed(column)?)))
            }
            Kind::Char => {
                let code = u32::from_le_bytes(block.fixed(column)?);
                let c = char::from_u32(code).ok_or(SerdeError::Layout("an invalid char"))?;
                visitor.visit_char(c)
            }
            Kind::Str => visitor.visit_str(block.text(column)?),
            Kind::Bytes => visitor.visit_bytes(block.string(column)?),
            // Unreachable: the descriptor parser gives scalars only scalar kinds.
            Kind::Len | Kind::Some | Kind::Tag | Kind::State => Err(MISMATCH),
        }
    }

    /// Reads an option flag: the value's site when it is 1.
    fn flag(&mut self) -> Result<Option<u32>, SerdeError> {
        match self.block.fixed(self.column())? {
            [0] => Ok(None),
            [1] => Ok(Some(self.slot(0))),
            _ => Err(SerdeError::Layout("an option flag other than 0 or 1")),
        }
    }

    /// Reads a sequence or map length, charged to the budget.
    fn elements(self) -> Result<Elements<'b>, SerdeError> {
        let len = self.block.wide(self.column())?;
        self.block.charge(len)?;
        let node = self.block.node(self.node);
        let (ids, children) = (node.keys, node.children.clone());
        Ok(Elements {
            keys: self.slot(0),
            values: self.slot(1),
            ids,
            named: (children.start + 2).min(children.end)..children.end,
            block: self.block,
            remaining: len,
            value: None,
            depth: self.depth,
        })
    }

    /// Starts a struct or tuple visit, charging its fields to the budget.
    fn fields(self) -> Result<Fields<'b>, SerdeError> {
        let children = self.block.node(self.node).children.clone();
        self.block.charge(children.len() as u64)?;
        Ok(Fields {
            block: self.block,
            next: children.start,
            end: children.end,
            pending: NONE,
            depth: self.depth,
        })
    }

    /// Reads a variant position.
    fn variant(self) -> Result<Variant<'b>, SerdeError> {
        let tag = self.block.wide(self.column())?;
        let children = self.block.node(self.node).children.clone();
        let Some(child) = usize::try_from(tag)
            .ok()
            .filter(|&index| index < children.len())
        else {
            return Err(SerdeError::Layout(
                "a variant position past the stored variants",
            ));
        };
        Ok(Variant {
            block: self.block,
            child: children.start + child,
            depth: self.depth,
        })
    }

    /// Hands the stored value to `visitor` as a self-describing format
    /// would: structs as maps keyed by field name, tuples as sequences, unit
    /// variants as their name and other variants as `{name: body}`.
    fn any<'de, V: Visitor<'de>>(mut self, visitor: V) -> Result<V::Value, SerdeError> {
        match self.shape() {
            Shape::Unit => visitor.visit_unit(),
            Shape::Scalar(kind) => self.scalar(kind, visitor),
            Shape::Option => match self.flag()? {
                None => visitor.visit_none(),
                Some(site) => visitor.visit_some(nested(self.block, site, self.depth)?),
            },
            Shape::Seq => {
                let mut elements = self.elements()?;
                let value = visitor.visit_seq(&mut elements)?;
                elements.end().map(|()| value)
            }
            Shape::Map => {
                let mut entries = self.elements()?;
                let value = visitor.visit_map(&mut entries)?;
                entries.end().map(|()| value)
            }
            Shape::Tuple => {
                let mut fields = self.fields()?;
                let value = visitor.visit_seq(&mut fields)?;
                fields.end().map(|()| value)
            }
            Shape::Struct => {
                let mut fields = self.fields()?;
                let value = visitor.visit_map(&mut fields)?;
                fields.end().map(|()| value)
            }
            Shape::Enum => {
                let variant = self.variant()?;
                let child = variant.child();
                if child.form == Form::Unit {
                    return visitor.visit_str(&child.name);
                }
                let mut entry = VariantMap {
                    variant,
                    state: Entry::Key,
                };
                let value = visitor.visit_map(&mut entry)?;
                if entry.state == Entry::Done {
                    Ok(value)
                } else {
                    Err(UNREAD)
                }
            }
        }
    }
}

/// A node's deserializer one level below `depth`.
fn at(block: &mut Block, node: u32, depth: usize) -> Result<RowDeserializer<'_>, SerdeError> {
    if depth >= MAX_DEPTH {
        return Err(SerdeError::Unsupported("nesting deeper than 128 levels"));
    }
    Ok(RowDeserializer {
        block,
        node,
        depth: depth + 1,
    })
}

/// The deserializer of the value `site` holds next, which must be present.
fn nested(block: &mut Block, site: u32, depth: usize) -> Result<RowDeserializer<'_>, SerdeError> {
    let Some(node) = block.pick(site)? else {
        return Err(ABSENT);
    };
    at(block, node, depth)
}

impl<'de> de::Deserializer<'de> for RowDeserializer<'_> {
    type Error = SerdeError;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, SerdeError> {
        self.any(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, SerdeError> {
        match self.shape() {
            Shape::Option => self.any(visitor),
            Shape::Unit => visitor.visit_none(),
            // A value stored without `Option` reads as present.
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, SerdeError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, SerdeError> {
        if self.shape() == Shape::Struct && self.block.positional(self.node, fields) {
            let mut fields = self.fields()?;
            let value = visitor.visit_seq(&mut fields)?;
            return fields.end().map(|()| value);
        }
        self.any(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, SerdeError> {
        match self.shape() {
            Shape::Enum => visitor.visit_enum(self.variant()?),
            // A unit variant stored as its name, as self-describing formats do.
            Shape::Scalar(Kind::Str) => {
                let column = self.column();
                let name = self.block.text(column)?;
                visitor.visit_enum(de::value::StrDeserializer::<SerdeError>::new(name))
            }
            _ => self.any(visitor),
        }
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map identifier
        ignored_any
    }
}

/// The elements of a sequence (`keys`) or the entries of a map: keys that
/// are not names at `keys` with their values at `values`, named keys
/// (`named` children) with a value site each, as the `ids` column says.
struct Elements<'b> {
    block: &'b mut Block,
    keys: u32,
    values: u32,
    /// The key column, or [`NONE`].
    ids: u32,
    /// The named keys, in `Schema::children`.
    named: Range<usize>,
    remaining: u64,
    /// The value site of a map key that was read and whose value was not.
    value: Option<u32>,
    depth: usize,
}

impl Elements<'_> {
    fn end(&self) -> Result<(), SerdeError> {
        if self.remaining == 0 && self.value.is_none() {
            Ok(())
        } else {
            Err(UNREAD)
        }
    }

    fn hint(&self) -> Option<usize> {
        usize::try_from(self.remaining).ok()
    }
}

impl<'de> de::SeqAccess<'de> for Elements<'_> {
    type Error = SerdeError;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, SerdeError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        seed.deserialize(nested(self.block, self.keys, self.depth)?)
            .map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        self.hint()
    }
}

impl<'de> de::MapAccess<'de> for Elements<'_> {
    type Error = SerdeError;

    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, SerdeError> {
        if self.value.is_some() {
            return Err(SerdeError::Layout("a map key was read without its value"));
        }
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        let id = if self.ids == NONE {
            0
        } else {
            self.block.wide(self.ids)?
        };
        if id == 0 {
            self.value = Some(self.values);
            return seed
                .deserialize(nested(self.block, self.keys, self.depth)?)
                .map(Some);
        }
        let Some(index) = usize::try_from(id - 1)
            .ok()
            .filter(|&index| index < self.named.len())
        else {
            return Err(SerdeError::Layout("a map key past the stored keys"));
        };
        let child = &self.block.schema.children[self.named.start + index];
        self.value = Some(child.site);
        seed.deserialize(Name(&child.name)).map(Some)
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<S::Value, SerdeError> {
        let Some(site) = self.value.take() else {
            return Err(SerdeError::Layout("a map value was read before its key"));
        };
        seed.deserialize(nested(self.block, site, self.depth)?)
    }

    fn size_hint(&self) -> Option<usize> {
        self.hint()
    }
}

/// A stored name handed over as a map or struct key: a string to most
/// types, a unit variant to enums, and the inner value to newtypes and
/// options.
struct Name<'a>(&'a str);

impl<'de> de::Deserializer<'de> for Name<'_> {
    type Error = SerdeError;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, SerdeError> {
        visitor.visit_str(self.0)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, SerdeError> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, SerdeError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, SerdeError> {
        visitor.visit_enum(de::value::StrDeserializer::<SerdeError>::new(self.0))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

/// The present fields of a struct (keyed by name) or tuple, in stored order.
struct Fields<'b> {
    block: &'b mut Block,
    /// The next child, in `Schema::children`.
    next: usize,
    end: usize,
    /// The node of a field whose name was read and value was not.
    pending: u32,
    depth: usize,
}

impl Fields<'_> {
    /// The next present child and its node, skipping absent ones.
    fn advance(&mut self) -> Result<Option<(usize, u32)>, SerdeError> {
        while self.next < self.end {
            let index = self.next;
            self.next += 1;
            let child = &self.block.schema.children[index];
            if child.only != NONE {
                return Ok(Some((index, child.only)));
            }
            if let Some(node) = self.block.pick(child.site)? {
                return Ok(Some((index, node)));
            }
        }
        Ok(None)
    }

    /// Checks that every present field was read.
    fn end(mut self) -> Result<(), SerdeError> {
        if self.pending == NONE && self.advance()?.is_none() {
            Ok(())
        } else {
            Err(UNREAD)
        }
    }
}

impl<'de> de::SeqAccess<'de> for Fields<'_> {
    type Error = SerdeError;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, SerdeError> {
        match self.advance()? {
            Some((_, node)) => seed
                .deserialize(at(self.block, node, self.depth)?)
                .map(Some),
            None => Ok(None),
        }
    }
}

impl<'de> de::MapAccess<'de> for Fields<'_> {
    type Error = SerdeError;

    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, SerdeError> {
        if self.pending != NONE {
            return Err(SerdeError::Layout(
                "a field name was read without its value",
            ));
        }
        let Some((index, node)) = self.advance()? else {
            return Ok(None);
        };
        self.pending = node;
        let name = &self.block.schema.children[index].name;
        seed.deserialize(Name(name)).map(Some)
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<S::Value, SerdeError> {
        if self.pending == NONE {
            return Err(SerdeError::Layout("a field value was read before its name"));
        }
        let node = core::mem::replace(&mut self.pending, NONE);
        seed.deserialize(at(self.block, node, self.depth)?)
    }
}

/// An enum whose variant position has been read.
struct Variant<'b> {
    block: &'b mut Block,
    /// The variant, in `Schema::children`.
    child: usize,
    depth: usize,
}

impl<'b> Variant<'b> {
    fn child(&self) -> &Child {
        &self.block.schema.children[self.child]
    }

    fn body(self) -> Result<RowDeserializer<'b>, SerdeError> {
        let child = self.child();
        if child.form == Form::Unit {
            return Err(MISMATCH);
        }
        let site = child.site;
        nested(self.block, site, self.depth)
    }
}

impl<'de, 'b> de::EnumAccess<'de> for Variant<'b> {
    type Error = SerdeError;
    type Variant = Self;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Self), SerdeError> {
        let name = &self.child().name;
        let value = seed.deserialize(de::value::StrDeserializer::<SerdeError>::new(name))?;
        Ok((value, self))
    }
}

impl<'de> de::VariantAccess<'de> for Variant<'_> {
    type Error = SerdeError;

    fn unit_variant(self) -> Result<(), SerdeError> {
        if self.child().form == Form::Unit {
            Ok(())
        } else {
            Err(MISMATCH)
        }
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<S::Value, SerdeError> {
        seed.deserialize(self.body()?)
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, SerdeError> {
        de::Deserializer::deserialize_tuple(self.body()?, len, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, SerdeError> {
        de::Deserializer::deserialize_struct(self.body()?, "", fields, visitor)
    }
}

/// Where a `{name: body}` variant map stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Entry {
    Key,
    Value,
    Done,
}

/// A non-unit variant handed to `deserialize_any` as a one-entry map.
struct VariantMap<'b> {
    variant: Variant<'b>,
    state: Entry,
}

impl<'de> de::MapAccess<'de> for VariantMap<'_> {
    type Error = SerdeError;

    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, SerdeError> {
        match self.state {
            Entry::Key => {
                self.state = Entry::Value;
                let name = &self.variant.child().name;
                seed.deserialize(de::value::StrDeserializer::<SerdeError>::new(name))
                    .map(Some)
            }
            Entry::Value => Err(SerdeError::Layout(
                "a variant name was read without its value",
            )),
            Entry::Done => Ok(None),
        }
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<S::Value, SerdeError> {
        if self.state != Entry::Value {
            return Err(SerdeError::Layout(
                "a variant value was read before its name",
            ));
        }
        self.state = Entry::Done;
        let site = self.variant.child().site;
        let variant = &mut self.variant;
        seed.deserialize(nested(variant.block, site, variant.depth)?)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(1)
    }
}
