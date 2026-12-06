//! Column codecs: the graph a block whose columns carry codecs is
//! compressed with.
//!
//! A `#[columns]` codec names a graph of the compressor. A block with such
//! columns is compressed with a copy of the compressor's graph that starts at
//! a router: each marked column goes alone to its codec's graph, and the
//! other columns go together to the compressor's start graph, as they would
//! without codecs.

use alloc::string::ToString;
use alloc::vec::Vec;

use super::NONE;
use super::encode::Emitted;
use crate::framing::serde::SerdeError;
use crate::graph::{ColumnGraph, CompressorGraph};

/// The routed graph of the last block, reused while the codecs repeat.
#[derive(Debug)]
pub(in crate::framing::serde) struct Routes {
    /// The compressor's graph, or the default one.
    base: CompressorGraph,
    /// The codecs `graph` routes, in slot order.
    codecs: Vec<&'static str>,
    resolved: Vec<ColumnGraph>,
    graph: Option<CompressorGraph>,
}

impl Routes {
    /// Routes over `base`, the compressor's graph (`None` for the default).
    pub(in crate::framing::serde) fn new(base: Option<&CompressorGraph>) -> Self {
        Self {
            base: base.cloned().unwrap_or_default(),
            codecs: Vec::new(),
            resolved: Vec::new(),
            graph: None,
        }
    }

    /// The graph to compress `block` with: `None` when no column has a
    /// codec, so the compressor's own graph applies.
    ///
    /// # Errors
    ///
    /// [`SerdeError::Codec`] for a codec no graph of the compressor is
    /// called, one that takes several inputs, or one that does not accept a
    /// column's type.
    pub(in crate::framing::serde) fn graph(
        &mut self,
        block: &Emitted<'_>,
    ) -> Result<Option<&CompressorGraph>, SerdeError> {
        if block.codecs.is_empty() {
            return Ok(None);
        }
        if self.graph.is_none() || self.codecs != block.codecs {
            self.graph = None;
            self.resolved.clear();
            for &codec in block.codecs {
                let graph = self
                    .base
                    .column_graph(codec)
                    .ok_or_else(|| error(codec, "the compressor has no graph of this name"))?;
                if !graph.single {
                    return Err(error(codec, "the graph takes several inputs"));
                }
                self.resolved.push(graph);
            }
            self.codecs.clear();
            self.codecs.extend_from_slice(block.codecs);
            self.graph = Some(self.base.routed(super::CODEC_SLOT, self.resolved.clone()));
        }
        for &(ty, codec) in block.columns {
            if codec != NONE && !self.resolved[codec as usize].takes(ty) {
                return Err(error(
                    self.codecs[codec as usize],
                    "the graph does not accept the column's type",
                ));
            }
        }
        Ok(self.graph.as_ref())
    }
}

fn error(codec: &str, reason: &'static str) -> SerdeError {
    SerdeError::Codec {
        codec: codec.to_string(),
        reason,
    }
}
