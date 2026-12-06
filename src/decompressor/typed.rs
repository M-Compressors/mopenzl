//! Typed outputs of [`Decompressor::decompress_typed`](super::Decompressor::decompress_typed).

use alloc::vec::Vec;

use crate::DataType;

/// One decoded output of a frame, with its type.
///
/// # Examples
///
/// ```
/// use mopenzl::{Compressor, DataType, Decompressor};
///
/// let frame = Compressor::default().compress(b"bytes")?;
/// let outputs = Decompressor::default().decompress_typed(&frame)?;
/// assert_eq!(outputs.len(), 1);
/// assert_eq!(outputs[0].data_type(), DataType::Serial);
/// assert_eq!(outputs[0].content(), b"bytes");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TypedOutput {
    data_type: DataType,
    width: usize,
    content: Vec<u8>,
    string_lens: Vec<u32>,
}

impl TypedOutput {
    /// An empty output of type `data_type`.
    pub(crate) fn new(data_type: DataType) -> Self {
        let mut output = Self::default();
        output.reset(data_type);
        output
    }

    /// Empties the output as a fresh one of type `data_type`, keeping the
    /// capacity of its buffers for the next content.
    pub(crate) fn reset(&mut self, data_type: DataType) {
        self.data_type = data_type;
        self.width = usize::from(matches!(data_type, DataType::Serial | DataType::String));
        self.content.clear();
        self.string_lens.clear();
    }

    /// Appends one chunk's content: `width`-byte elements, plus string
    /// lengths for strings. Fails when the width changes between chunks.
    pub(crate) fn append(&mut self, width: usize, bytes: &[u8], lens: &[u32]) -> Result<(), ()> {
        if self.content.is_empty() && self.string_lens.is_empty() && self.width == 0 {
            self.width = width;
        }
        if width != self.width && !bytes.is_empty() {
            return Err(());
        }
        self.content.extend_from_slice(bytes);
        self.string_lens.extend_from_slice(lens);
        Ok(())
    }

    /// Whether no content and no string lengths have been appended yet.
    pub(crate) fn has_no_content(&self) -> bool {
        self.content.is_empty() && self.string_lens.is_empty()
    }

    /// As [`Self::append`] into an output that [`Self::has_no_content`],
    /// taking the buffers instead of copying them, and returns the output's
    /// former (empty) buffers, whose capacity the caller may reuse. Fails,
    /// leaving the output unchanged, on the same width mismatch as
    /// [`Self::append`].
    pub(crate) fn adopt(
        &mut self,
        width: usize,
        bytes: Vec<u8>,
        lens: Vec<u32>,
    ) -> Result<(Vec<u8>, Vec<u32>), ()> {
        if self.width == 0 {
            self.width = width;
        }
        if width != self.width && !bytes.is_empty() {
            return Err(());
        }
        Ok((
            core::mem::replace(&mut self.content, bytes),
            core::mem::replace(&mut self.string_lens, lens),
        ))
    }

    /// The output's type.
    #[must_use]
    pub const fn data_type(&self) -> DataType {
        self.data_type
    }

    /// Bytes per element: the record width of structs, the integer width
    /// of numbers, 1 for serial data and strings, 0 for an empty struct or
    /// numeric output whose width the frame never recorded.
    #[must_use]
    pub const fn width(&self) -> usize {
        self.width
    }

    /// The content: bytes, concatenated records, little-endian integers or
    /// concatenated strings.
    #[must_use]
    pub fn content(&self) -> &[u8] {
        &self.content
    }

    /// The length of each string; empty for other types.
    #[must_use]
    pub fn string_lens(&self) -> &[u32] {
        &self.string_lens
    }

    /// Number of elements: strings for strings, otherwise
    /// `content().len() / width()`.
    #[must_use]
    pub fn len(&self) -> usize {
        match self.data_type {
            DataType::String => self.string_lens.len(),
            _ if self.width == 0 => 0,
            _ => self.content.len() / self.width,
        }
    }

    /// Whether the output has no elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The content, consuming the output.
    #[must_use]
    pub fn into_content(self) -> Vec<u8> {
        self.content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_are_fixed_by_the_first_chunk() {
        let mut numbers = TypedOutput::new(DataType::Numeric);
        assert_eq!(
            (numbers.width(), numbers.len(), numbers.is_empty()),
            (0, 0, true)
        );
        numbers.append(4, &[1, 0, 0, 0], &[]).unwrap();
        assert_eq!(numbers.append(2, &[1, 0], &[]), Err(()));
        numbers.append(2, &[], &[]).unwrap();
        assert_eq!((numbers.width(), numbers.len()), (4, 1));
        let mut strings = TypedOutput::new(DataType::String);
        strings.append(1, b"abc", &[1, 2]).unwrap();
        assert_eq!((strings.len(), strings.string_lens()), (2, &[1u32, 2][..]));
        assert_eq!(strings.clone().into_content(), b"abc");
        assert_eq!(strings.content(), b"abc");
    }

    #[test]
    fn adopting_takes_buffers_with_append_width_rules() {
        let mut strings = TypedOutput::new(DataType::String);
        assert!(strings.has_no_content());
        strings
            .adopt(1, b"abc".to_vec(), alloc::vec![1, 2])
            .unwrap();
        assert!(!strings.has_no_content());
        assert_eq!((strings.width(), strings.content()), (1, &b"abc"[..]));
        assert_eq!(strings.string_lens(), &[1u32, 2]);
        let mut numbers = TypedOutput::new(DataType::Numeric);
        numbers.append(4, &[], &[]).unwrap();
        assert!(numbers.has_no_content());
        assert_eq!(numbers.adopt(2, alloc::vec![1, 0], alloc::vec![]), Err(()));
        assert!(
            numbers.has_no_content(),
            "a refused adoption changes nothing"
        );
        numbers
            .adopt(4, alloc::vec![1, 0, 0, 0], alloc::vec![])
            .unwrap();
        assert_eq!((numbers.width(), numbers.len()), (4, 1));
    }

    #[test]
    fn adopting_returns_the_former_buffers() {
        let mut output = TypedOutput::new(DataType::Numeric);
        output.append(4, &[0; 64], &[]).unwrap();
        let at = output.content().as_ptr();
        output.reset(DataType::Numeric);
        let (spare, lens) = output
            .adopt(4, alloc::vec![1, 0, 0, 0], alloc::vec![])
            .unwrap();
        assert_eq!((spare.as_ptr(), spare.capacity() >= 64), (at, true));
        assert!(spare.is_empty() && lens.is_empty());
        assert_eq!(output.content(), [1, 0, 0, 0]);
    }

    #[test]
    fn resetting_empties_an_output_but_keeps_its_buffers() {
        let mut output = TypedOutput::new(DataType::Numeric);
        output.append(4, &[0; 64], &[]).unwrap();
        let at = output.content().as_ptr();
        output.reset(DataType::String);
        assert_eq!(output, TypedOutput::new(DataType::String));
        output.append(1, b"ab", &[2]).unwrap();
        assert_eq!(
            output.content().as_ptr(),
            at,
            "the buffer is refilled in place"
        );
        assert_eq!((output.width(), output.len()), (1, 1));
    }
}
