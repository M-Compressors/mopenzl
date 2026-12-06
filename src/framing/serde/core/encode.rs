//! Rows to columns: a [`serde::Serializer`] that appends every value to the
//! column of the node its site and shape select.

use alloc::borrow::Cow;
use alloc::string::ToString;
use alloc::vec::Vec;

use ::serde::ser::{self, Impossible, Serialize};

use super::{
    CODEC_SLOT, Form, Kind, LAYOUT_VERSION, MARKER, MAX_DEPTH, MAX_KEYS, NONE, NUMBERED, ROOT,
    Shape, narrow_width,
};
use crate::DataType;
use crate::framing::serde::SerdeError;
use crate::input::{Input, Numbers, Records, Strings};

/// One column under construction.
#[derive(Debug)]
struct Column {
    kind: Kind,
    /// Little-endian elements, string contents, or the narrowed `wide` values.
    bytes: Vec<u8>,
    /// String lengths of [`Kind::Str`] and [`Kind::Bytes`].
    lens: Vec<u32>,
    /// Lengths and variant positions before narrowing.
    wide: Vec<u64>,
    /// The row that last journaled this column.
    epoch: u64,
    /// The column's codec in `Shredder::codecs`, or [`NONE`].
    codec: u32,
}

impl Column {
    fn reset(&mut self, kind: Kind, epoch: u64, codec: u32) {
        self.kind = kind;
        self.bytes.clear();
        self.lens.clear();
        self.wide.clear();
        self.epoch = epoch;
        self.codec = codec;
    }
}

/// A place in the value, and the shapes it took.
#[derive(Debug)]
struct Site {
    /// Nodes, one per shape, in first-visit order.
    alts: Vec<u32>,
    /// The state column, once the site took a second shape or was absent.
    state: u32,
    /// The visit of its struct or tuple that last wrote this field; visit
    /// numbers never repeat, so a rolled-back row leaves no stale match.
    stamp: u64,
    epoch: u64,
}

/// A child site of a node.
#[derive(Clone, Debug)]
struct Child {
    /// The field, variant or map key name; empty for positional children.
    /// A numbered field keeps its name to be found by, and stores its number.
    name: Cow<'static, str>,
    /// A struct field's number, or [`NONE`] for a field stored by name.
    id: u32,
    /// The variant form; `Unit` for children of other shapes.
    form: Form,
    /// The site; `NONE` for unit variants, which have no body.
    site: u32,
}

/// One shape of a site.
#[derive(Debug)]
struct Node {
    shape: Shape,
    column: u32,
    children: Vec<Child>,
    /// A map's key column: per entry 0 for a key stored at child 0, or
    /// `k` for the named key at child `k + 1`. Created with the first named
    /// key.
    keys: u32,
    /// A map's entries so far.
    entries: u64,
    /// A map's next likely named key: the child after the last one found.
    hint: usize,
    visits: u64,
    /// The number of its current struct or tuple visit.
    stamp: u64,
    epoch: u64,
}

/// How a struct or tuple finds a field's site.
#[derive(Clone, Copy, Debug)]
enum Key {
    Index(usize),
    Name(usize, &'static str),
}

/// State of an entity before the current row first touched it.
#[derive(Clone, Copy, Debug)]
enum Mark {
    Column {
        id: u32,
        bytes: usize,
        lens: usize,
        wide: usize,
    },
    Site {
        id: u32,
        alts: usize,
        state: u32,
    },
    Node {
        id: u32,
        children: usize,
        keys: u32,
        entries: u64,
        visits: u64,
    },
}

/// The rows of one block, shredded into columns.
#[derive(Debug)]
pub(in crate::framing::serde) struct Shredder {
    sites: Vec<Site>,
    nodes: Vec<Node>,
    columns: Vec<Column>,
    /// Columns of earlier blocks, kept for their capacity.
    spare: Vec<Column>,
    /// Entities the current row touched, as they were before it.
    journal: Vec<Mark>,
    epoch: u64,
    /// Struct and tuple visits so far, across blocks.
    visit: u64,
    rows: u64,
    /// Approximate raw size of the block.
    bytes: usize,
    /// The codecs columns of the block are marked with, in first-use order.
    codecs: Vec<&'static str>,
}

impl Default for Shredder {
    fn default() -> Self {
        Self {
            sites: alloc::vec![root()],
            nodes: Vec::new(),
            columns: Vec::new(),
            spare: Vec::new(),
            journal: Vec::new(),
            epoch: 0,
            visit: 0,
            rows: 0,
            bytes: 0,
            codecs: Vec::new(),
        }
    }
}

/// A block handed to [`Shredder::flush`]'s `emit`.
pub(in crate::framing::serde) struct Emitted<'a> {
    /// The layout descriptor.
    pub(in crate::framing::serde) descriptor: &'a [u8],
    /// One input per column; a column with a codec carries its slot, `k + 1`
    /// for `codecs[k]`, as [`CODEC_SLOT`] metadata.
    pub(in crate::framing::serde) inputs: &'a [Input<'a>],
    /// The codecs of the block's columns.
    pub(in crate::framing::serde) codecs: &'a [&'static str],
    /// Each column's frame type and codec in `codecs`, or [`NONE`].
    pub(in crate::framing::serde) columns: &'a [(DataType, u32)],
}

const fn root() -> Site {
    Site {
        alts: Vec::new(),
        state: NONE,
        stamp: 0,
        epoch: 0,
    }
}

impl Shredder {
    /// Rows in the block.
    pub(in crate::framing::serde) const fn rows(&self) -> u64 {
        self.rows
    }

    /// Approximate raw size of the block: column bytes, string lengths, and
    /// one byte per length, variant position, flag or state.
    pub(in crate::framing::serde) const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Appends one row. On failure the block is left as it was before.
    ///
    /// # Errors
    ///
    /// The value's own error, a field written twice, a string longer than `u32::MAX` bytes, a name longer than
    /// 65535 bytes, or nesting deeper than [`MAX_DEPTH`].
    pub(in crate::framing::serde) fn row<T: Serialize + ?Sized>(
        &mut self,
        value: &T,
    ) -> Result<(), SerdeError> {
        self.epoch = self.epoch.wrapping_add(1);
        self.journal.clear();
        let counts = (self.sites.len(), self.nodes.len(), self.columns.len());
        let (bytes, codecs) = (self.bytes, self.codecs.len());
        let result = value.serialize(RowSerializer {
            shredder: self,
            site: ROOT,
            depth: 0,
            codec: NONE,
        });
        match result {
            Ok(()) => {
                self.rows += 1;
                Ok(())
            }
            Err(error) => {
                self.rollback(counts, bytes);
                self.codecs.truncate(codecs);
                Err(error)
            }
        }
    }

    fn rollback(&mut self, (sites, nodes, columns): (usize, usize, usize), bytes: usize) {
        self.sites.truncate(sites);
        self.nodes.truncate(nodes);
        let created = self.columns.drain(columns..);
        self.spare.extend(created);
        for &mark in &self.journal {
            match mark {
                Mark::Column {
                    id,
                    bytes,
                    lens,
                    wide,
                } => {
                    let column = &mut self.columns[id as usize];
                    column.bytes.truncate(bytes);
                    column.lens.truncate(lens);
                    column.wide.truncate(wide);
                }
                Mark::Site { id, alts, state } => {
                    let site = &mut self.sites[id as usize];
                    site.alts.truncate(alts);
                    site.state = state;
                }
                Mark::Node {
                    id,
                    children,
                    keys,
                    entries,
                    visits,
                } => {
                    let node = &mut self.nodes[id as usize];
                    node.children.truncate(children);
                    node.keys = keys;
                    node.entries = entries;
                    node.visits = visits;
                }
            }
        }
        self.bytes = bytes;
    }

    /// Narrows the length and tag columns, then hands the block's descriptor
    /// and inputs to `emit`. The block is cleared only when `emit` succeeds,
    /// so a failed emission can be retried.
    ///
    /// # Errors
    ///
    /// `emit`'s error.
    pub(in crate::framing::serde) fn flush<R>(
        &mut self,
        emit: impl FnOnce(Emitted<'_>) -> Result<R, SerdeError>,
    ) -> Result<R, SerdeError> {
        for column in &mut self.columns {
            if matches!(column.kind, Kind::Len | Kind::Tag) {
                let width = narrow_width(column.wide.iter().copied().max().unwrap_or(0));
                column.bytes.clear();
                column.bytes.reserve(column.wide.len() * width);
                for value in &column.wide {
                    column
                        .bytes
                        .extend_from_slice(&value.to_le_bytes()[..width]);
                }
            }
        }
        let descriptor = self.descriptor();
        let columns: Vec<(DataType, u32)> = self
            .columns
            .iter()
            .map(|column| (column.kind.layout().0, column.codec))
            .collect();
        let slots: Vec<[(i32, i32); 1]> = columns
            .iter()
            .map(|&(_, codec)| [(CODEC_SLOT, codec.wrapping_add(1) as i32)])
            .collect();
        let inputs = self
            .columns
            .iter()
            .zip(&slots)
            .map(|(column, slot)| {
                let input = column_input(column)?;
                Ok(if column.codec == NONE {
                    input
                } else {
                    input.with_metadata(slot)
                })
            })
            .collect::<Result<Vec<_>, SerdeError>>()?;
        let result = emit(Emitted {
            descriptor: &descriptor,
            inputs: &inputs,
            codecs: &self.codecs,
            columns: &columns,
        })?;
        drop(inputs);
        self.clear();
        Ok(result)
    }

    /// The block's schema: rows, column count, sites, then nodes.
    fn descriptor(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(LAYOUT_VERSION);
        out.extend_from_slice(&self.rows.to_le_bytes());
        for count in [self.columns.len(), self.sites.len(), self.nodes.len()] {
            out.extend_from_slice(&(count as u32).to_le_bytes());
        }
        for site in &self.sites {
            out.extend_from_slice(&site.state.to_le_bytes());
            out.push(site.alts.len() as u8);
            for node in &site.alts {
                out.extend_from_slice(&node.to_le_bytes());
            }
        }
        for node in &self.nodes {
            let (code, kind) = node.shape.bytes();
            out.extend_from_slice(&[code, kind]);
            out.extend_from_slice(&node.column.to_le_bytes());
            if node.shape == Shape::Map {
                out.extend_from_slice(&node.keys.to_le_bytes());
            }
            out.extend_from_slice(&(node.children.len() as u32).to_le_bytes());
            for child in &node.children {
                if child.id == NONE {
                    out.extend_from_slice(&(child.name.len() as u16).to_le_bytes());
                    out.extend_from_slice(child.name.as_bytes());
                } else {
                    out.extend_from_slice(&NUMBERED.to_le_bytes());
                    out.extend_from_slice(&child.id.to_le_bytes());
                }
                out.push(child.form as u8);
                out.extend_from_slice(&child.site.to_le_bytes());
            }
        }
        out
    }

    fn clear(&mut self) {
        self.sites.truncate(1);
        self.sites[0] = root();
        self.nodes.clear();
        let columns = self.columns.drain(..);
        self.spare.extend(columns);
        self.rows = 0;
        self.bytes = 0;
        self.codecs.clear();
    }

    fn touch_site(&mut self, id: u32) {
        let site = &mut self.sites[id as usize];
        if site.epoch != self.epoch {
            site.epoch = self.epoch;
            self.journal.push(Mark::Site {
                id,
                alts: site.alts.len(),
                state: site.state,
            });
        }
    }

    fn touch_node(&mut self, id: u32) {
        let node = &mut self.nodes[id as usize];
        if node.epoch != self.epoch {
            node.epoch = self.epoch;
            self.journal.push(Mark::Node {
                id,
                children: node.children.len(),
                keys: node.keys,
                entries: node.entries,
                visits: node.visits,
            });
        }
    }

    fn column(&mut self, index: u32) -> &mut Column {
        let column = &mut self.columns[index as usize];
        if column.epoch != self.epoch {
            column.epoch = self.epoch;
            self.journal.push(Mark::Column {
                id: index,
                bytes: column.bytes.len(),
                lens: column.lens.len(),
                wide: column.wide.len(),
            });
        }
        column
    }

    fn new_column(&mut self, kind: Kind, codec: u32) -> u32 {
        let mut column = self.spare.pop().unwrap_or_else(|| Column {
            kind,
            bytes: Vec::new(),
            lens: Vec::new(),
            wide: Vec::new(),
            epoch: 0,
            codec,
        });
        column.reset(kind, self.epoch, codec);
        self.columns.push(column);
        (self.columns.len() - 1) as u32
    }

    /// A state column already holding `count` copies of `state`.
    fn state_column(&mut self, count: u64, state: u8) -> u32 {
        let column = self.new_column(Kind::State, NONE);
        let count = count as usize;
        self.columns[column as usize].bytes.resize(count, state);
        self.bytes += count;
        column
    }

    /// A new site that was absent from the parent's `absent` earlier visits.
    fn new_site(&mut self, absent: u64) -> u32 {
        let state = if absent > 0 {
            self.state_column(absent, 0)
        } else {
            NONE
        };
        self.sites.push(Site {
            alts: Vec::new(),
            state,
            stamp: 0,
            epoch: self.epoch,
        });
        (self.sites.len() - 1) as u32
    }

    /// The position of `codec` in the block's codecs.
    fn codec(&mut self, codec: &'static str) -> u32 {
        let found = self.codecs.iter().position(|&known| same(known, codec));
        let index = found.unwrap_or_else(|| {
            self.codecs.push(codec);
            self.codecs.len() - 1
        });
        index as u32
    }

    /// Records a visit of `site` with `shape` and returns its node. A new
    /// scalar column is marked with `codec`.
    fn enter(&mut self, site: u32, shape: Shape, codec: u32) -> u32 {
        let entry = &self.sites[site as usize];
        // The common case: the site's only shape and no state column, which
        // changes nothing but the node's visits.
        if entry.state == NONE
            && let [node] = entry.alts[..]
            && self.nodes[node as usize].shape == shape
        {
            self.touch_node(node);
            self.nodes[node as usize].visits += 1;
            return node;
        }
        self.touch_site(site);
        let alts = &self.sites[site as usize].alts;
        let found = alts
            .iter()
            .position(|&node| self.nodes[node as usize].shape == shape);
        let alt = match found {
            Some(alt) => alt,
            None => {
                // At most 23 shapes exist, so the state byte always holds `alt + 1`.
                let column = match shape {
                    Shape::Scalar(kind) => self.new_column(kind, codec),
                    _ => shape
                        .kind()
                        .map_or(NONE, |kind| self.new_column(kind, NONE)),
                };
                self.nodes.push(Node {
                    shape,
                    column,
                    children: Vec::new(),
                    keys: NONE,
                    entries: 0,
                    hint: 0,
                    visits: 0,
                    stamp: 0,
                    epoch: self.epoch,
                });
                let node = (self.nodes.len() - 1) as u32;
                let alts = &mut self.sites[site as usize].alts;
                alts.push(node);
                alts.len() - 1
            }
        };
        let entry = &self.sites[site as usize];
        if entry.alts.len() > 1 || entry.state != NONE {
            self.record(site, alt as u8 + 1);
        }
        let node = self.sites[site as usize].alts[alt];
        self.touch_node(node);
        self.nodes[node as usize].visits += 1;
        node
    }

    /// Appends `state` to the site's state column, creating the column on
    /// the first need: until then every visit took the first shape.
    fn record(&mut self, site: u32, state: u8) {
        let entry = &self.sites[site as usize];
        if entry.state == NONE {
            let earlier = match entry.alts.first() {
                Some(&node) => self.nodes[node as usize].visits,
                None => 0,
            };
            let column = self.state_column(earlier, 1);
            self.sites[site as usize].state = column;
        }
        let column = self.sites[site as usize].state;
        self.push(column, [state]);
    }

    /// Records an absence of `site` from its struct or tuple's visit.
    fn absent(&mut self, site: u32) {
        self.touch_site(site);
        self.record(site, 0);
    }

    /// The site of a struct field or tuple element in the current visit.
    /// `number` gives a new field's number, or [`NONE`] to store its name; a
    /// numbered field shares the site of another field with its number.
    fn field(
        &mut self,
        node: u32,
        key: Key,
        number: impl FnOnce() -> u32,
    ) -> Result<u32, SerdeError> {
        let children = &self.nodes[node as usize].children;
        let mut found = match key {
            Key::Index(index) => children.get(index).map(|child| child.site),
            Key::Name(hint, name) => match children.get(hint) {
                Some(child) if same(&child.name, name) => Some(child.site),
                _ => children
                    .iter()
                    .find(|child| same(&child.name, name))
                    .map(|child| child.site),
            },
        };
        let mut id = NONE;
        if found.is_none() && matches!(key, Key::Name(..)) {
            id = number();
            if id != NONE {
                found = children
                    .iter()
                    .find(|child| child.id == id)
                    .map(|child| child.site);
            }
        }
        let entry = &self.nodes[node as usize];
        let (visits, stamp) = (entry.visits, entry.stamp);
        let site = match found {
            Some(site) if self.sites[site as usize].stamp == stamp => {
                return Err(SerdeError::Shape("a field written twice in one value"));
            }
            Some(site) => site,
            None => {
                let name = match key {
                    Key::Index(_) => "",
                    Key::Name(_, name) => checked_name(name)?,
                };
                let site = self.new_site(visits - 1);
                self.touch_node(node);
                self.nodes[node as usize].children.push(Child {
                    name: Cow::Borrowed(name),
                    id,
                    form: Form::Unit,
                    site,
                });
                site
            }
        };
        self.sites[site as usize].stamp = stamp;
        Ok(site)
    }

    /// Marks the fields of a struct or tuple the current visit left out,
    /// unless it wrote all `written` of them.
    fn end_fields(&mut self, node: u32, written: usize) {
        if written == self.nodes[node as usize].children.len() {
            return;
        }
        let stamp = self.nodes[node as usize].stamp;
        for index in 0..self.nodes[node as usize].children.len() {
            let site = self.nodes[node as usize].children[index].site;
            if self.sites[site as usize].stamp != stamp {
                self.absent(site);
            }
        }
    }

    /// The only child of an option or sequence: its value or elements.
    fn only_child(&mut self, node: u32) -> u32 {
        if let Some(child) = self.nodes[node as usize].children.first() {
            return child.site;
        }
        let site = self.new_site(0);
        self.touch_node(node);
        self.nodes[node as usize].children.push(Child {
            name: Cow::Borrowed(""),
            id: NONE,
            form: Form::Unit,
            site,
        });
        site
    }

    /// The sites of a map's keys and values that are not named (children 0
    /// and 1), created with the map's first entry.
    fn map_sites(&mut self, node: u32) -> (u32, u32) {
        if self.nodes[node as usize].children.is_empty() {
            let keys = self.new_site(0);
            let values = self.new_site(0);
            self.touch_node(node);
            for site in [keys, values] {
                self.nodes[node as usize].children.push(Child {
                    name: Cow::Borrowed(""),
                    id: NONE,
                    form: Form::Unit,
                    site,
                });
            }
        }
        let children = &self.nodes[node as usize].children;
        (children[0].site, children[1].site)
    }

    /// The child of map `node` named `key`, created while the map has fewer
    /// than [`MAX_KEYS`] names; `None` when it is full or the name too long.
    fn named(&mut self, node: u32, key: &str) -> Option<usize> {
        let entry = &self.nodes[node as usize];
        let children = &entry.children;
        let found = match children.get(entry.hint) {
            Some(child) if entry.hint >= 2 && *child.name == *key => Some(entry.hint),
            _ => children
                .iter()
                .skip(2)
                .position(|child| *child.name == *key)
                .map(|at| at + 2),
        };
        let index = match found {
            Some(index) => index,
            None => {
                if children.len() - 2 >= MAX_KEYS || key.len() >= usize::from(NUMBERED) {
                    return None;
                }
                let site = self.new_site(0);
                self.touch_node(node);
                let children = &mut self.nodes[node as usize].children;
                children.push(Child {
                    name: Cow::Owned(key.into()),
                    id: NONE,
                    form: Form::Unit,
                    site,
                });
                children.len() - 1
            }
        };
        self.nodes[node as usize].hint = index + 1;
        Some(index)
    }

    /// Records a map entry and its key: 0 for a key stored at child 0, `k`
    /// for the named key at child `k + 1`. The key column is created, with
    /// a 0 for every earlier entry, at the first named key.
    fn entry(&mut self, node: u32, key: u64) {
        self.touch_node(node);
        let entry = &mut self.nodes[node as usize];
        entry.entries += 1;
        let (mut column, earlier) = (entry.keys, entry.entries - 1);
        if column == NONE {
            if key == 0 {
                return;
            }
            column = self.new_column(Kind::Tag, NONE);
            self.columns[column as usize]
                .wide
                .resize(earlier as usize, 0);
            self.bytes += earlier as usize;
            self.nodes[node as usize].keys = column;
        }
        self.push_wide(column, key);
    }

    /// The position of a variant in its enum node and its body site.
    fn variant(
        &mut self,
        node: u32,
        name: &'static str,
        form: Form,
    ) -> Result<(u64, u32), SerdeError> {
        let children = &self.nodes[node as usize].children;
        if let Some(position) = children
            .iter()
            .position(|child| child.form == form && same(&child.name, name))
        {
            return Ok((position as u64, children[position].site));
        }
        let name = checked_name(name)?;
        let site = if form == Form::Unit {
            NONE
        } else {
            self.new_site(0)
        };
        self.touch_node(node);
        let children = &mut self.nodes[node as usize].children;
        children.push(Child {
            name: Cow::Borrowed(name),
            id: NONE,
            form,
            site,
        });
        Ok(((children.len() - 1) as u64, site))
    }

    fn push<const N: usize>(&mut self, index: u32, bytes: [u8; N]) {
        self.column(index).bytes.extend_from_slice(&bytes);
        self.bytes += N;
    }

    /// Appends a length or variant position and returns where it is.
    fn push_wide(&mut self, index: u32, value: u64) -> usize {
        self.bytes += 1;
        let wide = &mut self.column(index).wide;
        wide.push(value);
        wide.len() - 1
    }

    fn push_string(&mut self, index: u32, bytes: &[u8]) -> Result<(), SerdeError> {
        let Ok(len) = u32::try_from(bytes.len()) else {
            return Err(SerdeError::Unsupported("a string or byte array over 4 GiB"));
        };
        let column = self.column(index);
        column.bytes.extend_from_slice(bytes);
        column.lens.push(len);
        self.bytes += bytes.len() + 4;
        Ok(())
    }
}

/// Whether two names are equal; derived types pass the same `static` string
/// for every value, so the address usually decides.
fn same(a: &str, b: &str) -> bool {
    (a.as_ptr() == b.as_ptr() && a.len() == b.len()) || a == b
}

/// A field or variant name that fits the descriptor's 16-bit length, below
/// the [`NUMBERED`] mark.
fn checked_name(name: &'static str) -> Result<&'static str, SerdeError> {
    if name.len() >= usize::from(NUMBERED) {
        return Err(SerdeError::Unsupported(
            "a field or variant name over 64 KiB",
        ));
    }
    Ok(name)
}

/// The frame input of one column.
fn column_input(column: &Column) -> Result<Input<'_>, SerdeError> {
    let input = match column.kind {
        Kind::Str | Kind::Bytes => {
            Strings::try_from((&column.bytes[..], &column.lens[..])).map(Input::from)
        }
        Kind::U128 | Kind::I128 => Records::try_from((&column.bytes[..], 16)).map(Input::from),
        Kind::Len | Kind::Tag => {
            let width = column.bytes.len() / column.wide.len().max(1);
            Numbers::try_from((&column.bytes[..], width.max(1))).map(Input::from)
        }
        kind => {
            let width = kind.layout().1.unwrap_or(1);
            Numbers::try_from((&column.bytes[..], width)).map(Input::from)
        }
    };
    // Unreachable: every column is built in its kind's layout.
    input.or(Err(SerdeError::Layout(
        "a column does not fit its input type",
    )))
}

/// What a `#[columns]` marker asks of a field: its number and its codec.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Marker {
    id: Option<u32>,
    codec: Option<&'static str>,
}

/// The marker a newtype name carries: [`MARKER`], then `id=N;` and
/// `codec=NAME`, each optional, in this order. `None` for any other name.
fn marker(name: &'static str) -> Option<Marker> {
    let mut rest = name.strip_prefix(MARKER)?;
    let mut marker = Marker::default();
    if let Some(tail) = rest.strip_prefix("id=") {
        let (digits, tail) = tail.split_once(';').unwrap_or((tail, ""));
        marker.id = Some(digits.parse().ok()?);
        rest = tail;
    }
    if !rest.is_empty() {
        marker.codec = Some(rest.strip_prefix("codec=")?);
    }
    Some(marker)
}

/// Serializes one value at `site`.
struct RowSerializer<'s> {
    shredder: &'s mut Shredder,
    site: u32,
    depth: usize,
    /// The codec new scalar columns are marked with, or [`NONE`].
    codec: u32,
}

impl<'s> RowSerializer<'s> {
    fn enter(&mut self, shape: Shape) -> Result<u32, SerdeError> {
        if self.depth > MAX_DEPTH {
            return Err(SerdeError::Unsupported("nesting deeper than 128 levels"));
        }
        Ok(self.shredder.enter(self.site, shape, self.codec))
    }

    fn column(&self, node: u32) -> u32 {
        self.shredder.nodes[node as usize].column
    }

    fn scalar<const N: usize>(mut self, kind: Kind, bytes: [u8; N]) -> Result<(), SerdeError> {
        let node = self.enter(Shape::Scalar(kind))?;
        let column = self.column(node);
        self.shredder.push(column, bytes);
        Ok(())
    }

    fn string(mut self, kind: Kind, bytes: &[u8]) -> Result<(), SerdeError> {
        let node = self.enter(Shape::Scalar(kind))?;
        let column = self.column(node);
        self.shredder.push_string(column, bytes)
    }

    /// The serializer of a value at `site`, one level deeper.
    const fn at(self, site: u32) -> RowSerializer<'s> {
        RowSerializer {
            shredder: self.shredder,
            site,
            depth: self.depth + 1,
            codec: self.codec,
        }
    }

    /// Records the variant and returns its body site.
    fn variant(&mut self, name: &'static str, form: Form) -> Result<u32, SerdeError> {
        let node = self.enter(Shape::Enum)?;
        let (position, body) = self.shredder.variant(node, name, form)?;
        let column = self.column(node);
        self.shredder.push_wide(column, position);
        Ok(body)
    }

    /// A struct or tuple visit.
    fn fields(mut self, shape: Shape) -> Result<Fields<'s>, SerdeError> {
        let node = self.enter(shape)?;
        self.shredder.visit += 1;
        self.shredder.nodes[node as usize].stamp = self.shredder.visit;
        Ok(Fields {
            shredder: self.shredder,
            node,
            next: 0,
            written: 0,
            depth: self.depth + 1,
            codec: self.codec,
        })
    }

    /// A sequence or map visit with its length still to be patched.
    fn elements(mut self, shape: Shape) -> Result<Elements<'s>, SerdeError> {
        let node = self.enter(shape)?;
        let column = self.column(node);
        let at = self.shredder.push_wide(column, 0);
        Ok(Elements {
            shredder: self.shredder,
            node,
            column,
            at,
            count: 0,
            value: NONE,
            depth: self.depth + 1,
            codec: self.codec,
        })
    }
}

impl<'s> ser::Serializer for RowSerializer<'s> {
    type Ok = ();
    type Error = SerdeError;
    type SerializeSeq = Elements<'s>;
    type SerializeTuple = Fields<'s>;
    type SerializeTupleStruct = Fields<'s>;
    type SerializeTupleVariant = Fields<'s>;
    type SerializeMap = Elements<'s>;
    type SerializeStruct = Fields<'s>;
    type SerializeStructVariant = Fields<'s>;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_bool(self, v: bool) -> Result<(), SerdeError> {
        self.scalar(Kind::Bool, [u8::from(v)])
    }

    fn serialize_i8(self, v: i8) -> Result<(), SerdeError> {
        self.scalar(Kind::I8, v.to_le_bytes())
    }

    fn serialize_i16(self, v: i16) -> Result<(), SerdeError> {
        self.scalar(Kind::I16, v.to_le_bytes())
    }

    fn serialize_i32(self, v: i32) -> Result<(), SerdeError> {
        self.scalar(Kind::I32, v.to_le_bytes())
    }

    fn serialize_i64(self, v: i64) -> Result<(), SerdeError> {
        self.scalar(Kind::I64, v.to_le_bytes())
    }

    fn serialize_i128(self, v: i128) -> Result<(), SerdeError> {
        self.scalar(Kind::I128, v.to_le_bytes())
    }

    fn serialize_u8(self, v: u8) -> Result<(), SerdeError> {
        self.scalar(Kind::U8, [v])
    }

    fn serialize_u16(self, v: u16) -> Result<(), SerdeError> {
        self.scalar(Kind::U16, v.to_le_bytes())
    }

    fn serialize_u32(self, v: u32) -> Result<(), SerdeError> {
        self.scalar(Kind::U32, v.to_le_bytes())
    }

    fn serialize_u64(self, v: u64) -> Result<(), SerdeError> {
        self.scalar(Kind::U64, v.to_le_bytes())
    }

    fn serialize_u128(self, v: u128) -> Result<(), SerdeError> {
        self.scalar(Kind::U128, v.to_le_bytes())
    }

    fn serialize_f32(self, v: f32) -> Result<(), SerdeError> {
        self.scalar(Kind::F32, v.to_bits().to_le_bytes())
    }

    fn serialize_f64(self, v: f64) -> Result<(), SerdeError> {
        self.scalar(Kind::F64, v.to_bits().to_le_bytes())
    }

    fn serialize_char(self, v: char) -> Result<(), SerdeError> {
        self.scalar(Kind::Char, u32::from(v).to_le_bytes())
    }

    fn serialize_str(self, v: &str) -> Result<(), SerdeError> {
        self.string(Kind::Str, v.as_bytes())
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<(), SerdeError> {
        self.string(Kind::Bytes, v)
    }

    fn serialize_none(mut self) -> Result<(), SerdeError> {
        let node = self.enter(Shape::Option)?;
        let column = self.column(node);
        self.shredder.push(column, [0]);
        Ok(())
    }

    fn serialize_some<T: Serialize + ?Sized>(mut self, value: &T) -> Result<(), SerdeError> {
        let node = self.enter(Shape::Option)?;
        let column = self.column(node);
        self.shredder.push(column, [1]);
        let site = self.shredder.only_child(node);
        value.serialize(self.at(site))
    }

    fn serialize_unit(mut self) -> Result<(), SerdeError> {
        self.enter(Shape::Unit).map(drop)
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), SerdeError> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        mut self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<(), SerdeError> {
        self.variant(variant, Form::Unit).map(drop)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), SerdeError> {
        if let Some(Marker {
            codec: Some(codec), ..
        }) = marker(name)
        {
            self.codec = self.shredder.codec(codec);
        }
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        mut self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), SerdeError> {
        let body = self.variant(variant, Form::Newtype)?;
        value.serialize(self.at(body))
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Elements<'s>, SerdeError> {
        self.elements(Shape::Seq)
    }

    fn serialize_tuple(self, _len: usize) -> Result<Fields<'s>, SerdeError> {
        self.fields(Shape::Tuple)
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Fields<'s>, SerdeError> {
        self.fields(Shape::Tuple)
    }

    fn serialize_tuple_variant(
        mut self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Fields<'s>, SerdeError> {
        let body = self.variant(variant, Form::Tuple)?;
        self.at(body).fields(Shape::Tuple)
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Elements<'s>, SerdeError> {
        self.elements(Shape::Map)
    }

    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Fields<'s>, SerdeError> {
        self.fields(Shape::Struct)
    }

    fn serialize_struct_variant(
        mut self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Fields<'s>, SerdeError> {
        let body = self.variant(variant, Form::Struct)?;
        self.at(body).fields(Shape::Struct)
    }

    fn collect_str<T: ::core::fmt::Display + ?Sized>(self, value: &T) -> Result<(), SerdeError> {
        self.serialize_str(&value.to_string())
    }
}

/// The elements of a sequence (child 0) or the entries of a map, counted
/// into the length patched at the end. A map's string keys are named
/// children, each with its own value site; other keys go to child 0 and
/// their values to child 1.
pub(in crate::framing::serde) struct Elements<'s> {
    shredder: &'s mut Shredder,
    node: u32,
    column: u32,
    at: usize,
    count: u64,
    /// The site of the value of the key just written, or [`NONE`].
    value: u32,
    depth: usize,
    codec: u32,
}

impl Elements<'_> {
    fn element<T: Serialize + ?Sized>(&mut self, site: u32, value: &T) -> Result<(), SerdeError> {
        value.serialize(RowSerializer {
            shredder: self.shredder,
            site,
            depth: self.depth,
            codec: self.codec,
        })
    }

    fn end(self) -> Result<(), SerdeError> {
        self.shredder.column(self.column).wide[self.at] = self.count;
        Ok(())
    }
}

impl ser::SerializeSeq for Elements<'_> {
    type Ok = ();
    type Error = SerdeError;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerdeError> {
        self.count += 1;
        let site = self.shredder.only_child(self.node);
        self.element(site, value)
    }

    fn end(self) -> Result<(), SerdeError> {
        Elements::end(self)
    }
}

impl ser::SerializeMap for Elements<'_> {
    type Ok = ();
    type Error = SerdeError;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), SerdeError> {
        self.count += 1;
        let (keys, values) = self.shredder.map_sites(self.node);
        let named = key.serialize(KeyProbe {
            shredder: self.shredder,
            node: self.node,
        });
        if let Ok(index) = named {
            self.shredder.entry(self.node, index as u64 - 1);
            self.value = self.shredder.nodes[self.node as usize].children[index].site;
            return Ok(());
        }
        self.shredder.entry(self.node, 0);
        self.value = values;
        self.element(keys, key)
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerdeError> {
        let site = ::core::mem::replace(&mut self.value, NONE);
        if site == NONE {
            return Err(SerdeError::Unsupported("a map value before its key"));
        }
        self.element(site, value)
    }

    fn end(self) -> Result<(), SerdeError> {
        Elements::end(self)
    }
}

/// The fields of a struct (by name) or tuple (by position).
pub(in crate::framing::serde) struct Fields<'s> {
    shredder: &'s mut Shredder,
    node: u32,
    /// Fields written or skipped so far: the position of the next.
    next: usize,
    /// Fields written so far.
    written: usize,
    depth: usize,
    codec: u32,
}

impl Fields<'_> {
    fn field<T: Serialize + ?Sized>(&mut self, key: Key, value: &T) -> Result<(), SerdeError> {
        self.next += 1;
        // A field seen before is found by its key; only a new one is asked
        // for its `#[columns]` number.
        let site = self.shredder.field(self.node, key, || {
            value.serialize(NumberProbe).unwrap_or(NONE)
        })?;
        self.written += 1;
        value.serialize(RowSerializer {
            shredder: self.shredder,
            site,
            depth: self.depth,
            codec: self.codec,
        })
    }

    fn named<T: Serialize + ?Sized>(
        &mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), SerdeError> {
        self.field(Key::Name(self.next, name), value)
    }

    fn positional<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerdeError> {
        self.field(Key::Index(self.next), value)
    }

    /// A skipped field is simply not written; the end of the visit records
    /// it as absent.
    const fn skip(&mut self) -> Result<(), SerdeError> {
        self.next += 1;
        Ok(())
    }

    fn end(self) -> Result<(), SerdeError> {
        self.shredder.end_fields(self.node, self.written);
        Ok(())
    }
}

impl ser::SerializeTuple for Fields<'_> {
    type Ok = ();
    type Error = SerdeError;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerdeError> {
        self.positional(value)
    }

    fn end(self) -> Result<(), SerdeError> {
        Fields::end(self)
    }
}

impl ser::SerializeTupleStruct for Fields<'_> {
    type Ok = ();
    type Error = SerdeError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerdeError> {
        self.positional(value)
    }

    fn end(self) -> Result<(), SerdeError> {
        Fields::end(self)
    }
}

impl ser::SerializeTupleVariant for Fields<'_> {
    type Ok = ();
    type Error = SerdeError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), SerdeError> {
        self.positional(value)
    }

    fn end(self) -> Result<(), SerdeError> {
        Fields::end(self)
    }
}

impl ser::SerializeStruct for Fields<'_> {
    type Ok = ();
    type Error = SerdeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerdeError> {
        self.named(key, value)
    }

    fn skip_field(&mut self, _key: &'static str) -> Result<(), SerdeError> {
        self.skip()
    }

    fn end(self) -> Result<(), SerdeError> {
        Fields::end(self)
    }
}

impl ser::SerializeStructVariant for Fields<'_> {
    type Ok = ();
    type Error = SerdeError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), SerdeError> {
        self.named(key, value)
    }

    fn skip_field(&mut self, _key: &'static str) -> Result<(), SerdeError> {
        self.skip()
    }

    fn end(self) -> Result<(), SerdeError> {
        Fields::end(self)
    }
}

/// A field value without a `#[columns]` number, found by [`NumberProbe`].
#[derive(Debug, thiserror::Error)]
#[error("no field number")]
struct NoNumber;

impl ser::Error for NoNumber {
    fn custom<T: ::core::fmt::Display>(_msg: T) -> Self {
        Self
    }
}

/// Reads the number a `#[columns]` marker gives a field value; any other
/// value stops at its first call.
struct NumberProbe;

impl ser::Serializer for NumberProbe {
    type Ok = u32;
    type Error = NoNumber;
    type SerializeSeq = Impossible<u32, NoNumber>;
    type SerializeTuple = Impossible<u32, NoNumber>;
    type SerializeTupleStruct = Impossible<u32, NoNumber>;
    type SerializeTupleVariant = Impossible<u32, NoNumber>;
    type SerializeMap = Impossible<u32, NoNumber>;
    type SerializeStruct = Impossible<u32, NoNumber>;
    type SerializeStructVariant = Impossible<u32, NoNumber>;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        _value: &T,
    ) -> Result<u32, NoNumber> {
        marker(name).and_then(|marker| marker.id).ok_or(NoNumber)
    }

    fn collect_str<T: ::core::fmt::Display + ?Sized>(self, _value: &T) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_bool(self, _v: bool) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_i8(self, _v: i8) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_i16(self, _v: i16) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_i32(self, _v: i32) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_i64(self, _v: i64) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_i128(self, _v: i128) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_u8(self, _v: u8) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_u16(self, _v: u16) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_u32(self, _v: u32) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_u64(self, _v: u64) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_u128(self, _v: u128) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_f32(self, _v: f32) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_f64(self, _v: f64) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_char(self, _v: char) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_str(self, _v: &str) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_bytes(self, _v: &[u8]) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_none(self) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_some<T: Serialize + ?Sized>(self, _value: &T) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_unit(self) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
    ) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<u32, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, NoNumber> {
        Err(NoNumber)
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, NoNumber> {
        Err(NoNumber)
    }
}

/// A map key that is not a name, found by [`KeyProbe`].
#[derive(Debug, thiserror::Error)]
#[error("not a map key name")]
struct NotName;

impl ser::Error for NotName {
    fn custom<T: ::core::fmt::Display>(_msg: T) -> Self {
        Self
    }
}

/// Finds whether a map key is a name: a string, a unit variant, or a newtype
/// around one. Names become children of the map node; anything else is
/// [`NotName`] and is stored as a value at the map's key site.
struct KeyProbe<'s> {
    shredder: &'s mut Shredder,
    node: u32,
}

impl KeyProbe<'_> {
    fn name(self, name: &str) -> Result<usize, NotName> {
        self.shredder.named(self.node, name).ok_or(NotName)
    }
}

impl ser::Serializer for KeyProbe<'_> {
    type Ok = usize;
    type Error = NotName;
    type SerializeSeq = Impossible<usize, NotName>;
    type SerializeTuple = Impossible<usize, NotName>;
    type SerializeTupleStruct = Impossible<usize, NotName>;
    type SerializeTupleVariant = Impossible<usize, NotName>;
    type SerializeMap = Impossible<usize, NotName>;
    type SerializeStruct = Impossible<usize, NotName>;
    type SerializeStructVariant = Impossible<usize, NotName>;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn serialize_str(self, v: &str) -> Result<usize, NotName> {
        self.name(v)
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<usize, NotName> {
        self.name(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<usize, NotName> {
        value.serialize(self)
    }

    fn serialize_bool(self, _v: bool) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_i8(self, _v: i8) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_i16(self, _v: i16) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_i32(self, _v: i32) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_i64(self, _v: i64) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_i128(self, _v: i128) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_u8(self, _v: u8) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_u16(self, _v: u16) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_u32(self, _v: u32) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_u64(self, _v: u64) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_u128(self, _v: u128) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_f32(self, _v: f32) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_f64(self, _v: f64) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_char(self, _v: char) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_bytes(self, _v: &[u8]) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_none(self) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_some<T: Serialize + ?Sized>(self, _value: &T) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_unit(self) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<usize, NotName> {
        Err(NotName)
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, NotName> {
        Err(NotName)
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, NotName> {
        Err(NotName)
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, NotName> {
        Err(NotName)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, NotName> {
        Err(NotName)
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, NotName> {
        Err(NotName)
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, NotName> {
        Err(NotName)
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, NotName> {
        Err(NotName)
    }
}

#[cfg(test)]
mod tests {
    use ::serde::ser::{Error as _, Serializer};

    use super::*;

    #[test]
    fn markers_carry_a_number_a_codec_or_both() {
        assert_eq!(marker("Plain"), None);
        assert_eq!(
            marker("\0mopenzl:id=7;codec=zstd"),
            Some(Marker {
                id: Some(7),
                codec: Some("zstd")
            })
        );
        assert_eq!(
            marker("\0mopenzl:id=7"),
            Some(Marker {
                id: Some(7),
                codec: None
            })
        );
        assert_eq!(
            marker("\0mopenzl:codec=a;b"),
            Some(Marker {
                id: None,
                codec: Some("a;b")
            })
        );
        assert_eq!(marker("\0mopenzl:id=x"), None);
        assert_eq!(marker("\0mopenzl:level=3"), None);
    }

    #[test]
    fn the_number_probe_reads_only_markers() {
        let probe = || NumberProbe;
        assert!(!probe().is_human_readable());
        assert_eq!(
            probe()
                .serialize_newtype_struct("\0mopenzl:id=3", &1u8)
                .ok(),
            Some(3)
        );
        assert!(
            probe()
                .serialize_newtype_struct("\0mopenzl:codec=x", &1u8)
                .is_err()
        );
        assert!(probe().serialize_newtype_struct("Other", &1u8).is_err());
        assert!(probe().collect_str(&3).is_err());
        assert!(probe().serialize_bool(true).is_err());
        assert!(probe().serialize_i8(1).is_err());
        assert!(probe().serialize_i16(1).is_err());
        assert!(probe().serialize_i32(1).is_err());
        assert!(probe().serialize_i64(1).is_err());
        assert!(probe().serialize_i128(1).is_err());
        assert!(probe().serialize_u8(1).is_err());
        assert!(probe().serialize_u16(1).is_err());
        assert!(probe().serialize_u32(1).is_err());
        assert!(probe().serialize_u64(1).is_err());
        assert!(probe().serialize_u128(1).is_err());
        assert!(probe().serialize_f32(1.0).is_err());
        assert!(probe().serialize_f64(1.0).is_err());
        assert!(probe().serialize_char('a').is_err());
        assert!(probe().serialize_str("a").is_err());
        assert!(probe().serialize_bytes(b"a").is_err());
        assert!(probe().serialize_none().is_err());
        assert!(probe().serialize_some(&1u8).is_err());
        assert!(probe().serialize_unit().is_err());
        assert!(probe().serialize_unit_struct("U").is_err());
        assert!(probe().serialize_unit_variant("E", 0, "V").is_err());
        assert!(
            probe()
                .serialize_newtype_variant("E", 0, "V", &1u8)
                .is_err()
        );
        assert!(probe().serialize_seq(None).is_err());
        assert!(probe().serialize_tuple(1).is_err());
        assert!(probe().serialize_tuple_struct("T", 1).is_err());
        assert!(probe().serialize_tuple_variant("E", 0, "V", 1).is_err());
        assert!(probe().serialize_map(None).is_err());
        assert!(probe().serialize_struct("S", 1).is_err());
        assert!(probe().serialize_struct_variant("E", 0, "V", 1).is_err());
        assert_eq!(NoNumber::custom("x").to_string(), "no field number");
    }
}
