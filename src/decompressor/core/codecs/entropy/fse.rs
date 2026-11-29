//! OpenZL's multi-state FSE (`fse/decompress/fse_decompress.c`,
//! `fse/common/entropy_common.c`).
//!
//! The table build and the state machine are Zstandard's, but the stream
//! layout differs: two or four interleaved states read one backward stream
//! (see [`decode`] for the tail), and the normalised counts travel in their
//! own stream.

use alloc::boxed::Box;
use alloc::vec::Vec;

use fearless_simd::{Level, dispatch};

use super::bits::{Reverse, refill};
use crate::decompressor::core::data::corrupt;
use crate::decompressor::error::DecodeError;

/// `FSE_MIN_TABLELOG`.
const MIN_LOG: u32 = 5;
/// `FSE_MAX_TABLELOG`: the largest table the binding builds.
const MAX_LOG: u32 = 12;
/// `FSE_TABLELOG_ABSOLUTE_MAX`: the largest log a count header may name.
const ABSOLUTE_MAX_LOG: u32 = 15;
/// The cells of the largest table: a constant so that indexing with a masked
/// state needs no bounds check.
const CELLS: usize = 1 << MAX_LOG;
/// `FSE_MAX_SYMBOL_VALUE + 1`.
pub(super) const MAX_SYMBOLS: usize = 256;

/// One decoding cell (`FSE_decode_t`).
#[derive(Copy, Clone, Debug, Default)]
struct Cell {
    symbol: u8,
    bits: u8,
    next: u16,
}

/// A decoding table (`FSE_DTable`).
#[derive(Debug)]
pub(super) struct Table {
    log: u32,
    /// Whether every cell reads at least one bit, i.e. no symbol owns more
    /// than half of the table (the reference's `FSE_decompress_usingDTable_fast`
    /// condition).
    fast: bool,
    cells: Box<[Cell; CELLS]>,
}

/// The index of the highest set bit (`ZSTD_highbit32`); `value` is not 0.
const fn high_bit(value: u32) -> u32 {
    31 - value.leading_zeros()
}

impl Table {
    /// Builds the table of normalised counts `counts` as the binding does
    /// (`buildFSEDTable` + `FSE_buildDTable`): at least two and at most 256
    /// symbols, counts of -1 (one cell) or more that add up to a power of
    /// two between 32 and 4096.
    ///
    /// # Errors
    ///
    /// A corrupted stream for counts that break those rules.
    pub(super) fn new(counts: &[i16]) -> Result<Self, DecodeError> {
        if counts.len() < 2 || counts.len() > MAX_SYMBOLS {
            return Err(corrupt());
        }
        let mut sum = 0u32;
        let mut largest = 0u32;
        for &count in counts {
            if count < -1 {
                return Err(corrupt());
            }
            sum += if count == -1 { 1 } else { count as u32 };
            largest = largest.max(count.max(0) as u32);
        }
        if sum == 0 || !sum.is_power_of_two() {
            return Err(corrupt());
        }
        let log = high_bit(sum);
        if !(MIN_LOG..=MAX_LOG).contains(&log) {
            return Err(corrupt());
        }
        let size = 1usize << log;
        let mask = size - 1;
        let step = (size >> 1) + (size >> 3) + 3;
        let mut cells: Box<[Cell; CELLS]> = crate::shared::fixed::fixed_table(Cell::default());
        let mut next = [0u32; MAX_SYMBOLS];
        // Symbols of probability below one cell go to the top of the table.
        let mut high = size;
        for (symbol, &count) in counts.iter().enumerate() {
            if count == -1 {
                high -= 1;
                cells[high].symbol = symbol as u8;
                next[symbol] = 1;
            } else {
                next[symbol] = count as u32;
            }
        }
        // Spread the others with the golden step, skipping the top.
        let mut position = 0usize;
        if high == size {
            // No symbol of low probability: the symbols laid down in order,
            // each owning a run, are scattered by the step with no cell to
            // skip (`FSE_buildDTable_internal`'s fast spread, which writes
            // the same cells).
            let mut spread = [0u8; CELLS];
            let mut at = 0usize;
            for (symbol, &count) in counts.iter().enumerate() {
                let run = count.max(0) as usize;
                spread[at..at + run].fill(symbol as u8);
                at += run;
            }
            for &symbol in &spread[..size] {
                cells[position].symbol = symbol;
                position = (position + step) & mask;
            }
        } else {
            for (symbol, &count) in counts.iter().enumerate() {
                for _ in 0..count.max(0) {
                    cells[position].symbol = symbol as u8;
                    position = (position + step) & mask;
                    while position >= high {
                        position = (position + step) & mask;
                    }
                }
            }
        }
        if position != 0 {
            return Err(corrupt());
        }
        for cell in &mut cells[..size] {
            let state = next[usize::from(cell.symbol)];
            next[usize::from(cell.symbol)] += 1;
            let bits = log - high_bit(state);
            cell.bits = bits as u8;
            cell.next = ((state << bits) - size as u32) as u16;
        }
        // A symbol with more than half of the cells reaches states past the
        // table, which then read no bits.
        let fast = 2 * largest <= size as u32;
        Ok(Self { log, fast, cells })
    }
}

/// Decodes `count` bytes from `src` with `states` interleaved states
/// (`FSE_decompress_usingDTable`), appending them to `out`.
///
/// `states` is 2 or 4 and `count` at least 2. The states read their initial
/// values in order, then decode round-robin until the stream is exhausted;
/// the tail then drains the states that no longer need bits and finally
/// emits the last symbol of each remaining state without reading.
///
/// While at least 56 bits remain and four symbols are due, one 64-bit
/// refill feeds four symbols (a state reads at most 12 bits per step); the
/// last few symbols take the bit-exact path of [`Reverse`].
///
/// # Errors
///
/// A corrupted stream for a stream that is empty, ends without its mark,
/// runs out of bits early or has bits left over, or does not hold exactly
/// `count` symbols.
pub(super) fn decode(
    level: Level,
    table: &Table,
    src: &[u8],
    states: usize,
    count: usize,
    out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    // The kernel is inlined into the dispatch target, so it is compiled with
    // the features of `level` (BMI2 shifts on x86-64-v3).
    dispatch!(level, _simd => decode_kernel(table, src, states, count, out))
}

/// [`decode`] under the dispatched level.
#[inline(always)]
fn decode_kernel(
    table: &Table,
    src: &[u8],
    states: usize,
    count: usize,
    out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    let start = out.len();
    out.resize(start + count, 0);
    let dst = &mut out[start..];
    let mut bits = Reverse::new(src)?;
    let mut state = [0usize; 4];
    for slot in &mut state[..states] {
        *slot = bits.read(table.log) as usize;
    }
    let mut pos = bits.remaining();
    // Four symbols per refill: states 0..4 in turn, or 0, 1, 0, 1.
    let mut written = if !table.fast {
        generic_quads(table, src, dst, &mut state, states, &mut pos)
    } else if states == 4 {
        fast_quads::<4>(table, src, dst, &mut state, &mut pos)
    } else {
        fast_quads::<2>(table, src, dst, &mut state, &mut pos)
    };
    let mut bits = Reverse::at(src, pos);
    let mut index = 0usize;
    // Decode while the stream has bits and the output room.
    while bits.remaining() > 0 && written < count {
        let cell = table.cells[state[index]];
        dst[written] = cell.symbol;
        written += 1;
        state[index] = usize::from(cell.next) + bits.read(u32::from(cell.bits)) as usize;
        index = (index + 1) % states;
    }
    // An over-read is corruption; bits left with the output full mean the
    // output is too small.
    if bits.remaining() != 0 {
        return Err(corrupt());
    }
    // The tail: keep emitting while states need no bits.
    while written < count {
        let cell = table.cells[state[index]];
        dst[written] = cell.symbol;
        written += 1;
        state[index] = usize::from(cell.next);
        index = (index + 1) % states;
        if cell.bits != 0 {
            break;
        }
    }
    // Every other state still holds a symbol to flush.
    if count - written < states - 1 {
        return Err(corrupt());
    }
    for _ in 1..states {
        dst[written] = table.cells[state[index]].symbol;
        written += 1;
        index = (index + 1) % states;
    }
    if written != count {
        return Err(corrupt());
    }
    Ok(())
}

/// Decodes quads of symbols while at least 56 bits remain, for a table where
/// a state may read no bits: a masked read (`rotate` then mask) that is also
/// right for zero bits. Returns the symbols written; `state` and `pos` advance.
#[inline(always)]
fn generic_quads(
    table: &Table,
    src: &[u8],
    dst: &mut [u8],
    state: &mut [usize; 4],
    states: usize,
    pos: &mut i64,
) -> usize {
    let lanes = if states == 4 {
        [0, 1, 2, 3]
    } else {
        [0, 1, 0, 1]
    };
    let mut written = 0usize;
    for out in dst.as_chunks_mut::<4>().0 {
        let Some(mut word) = refill(src, *pos) else {
            break;
        };
        for (symbol, &lane) in out.iter_mut().zip(&lanes) {
            let cell = table.cells[state[lane] & (CELLS - 1)];
            let nb_bits = u32::from(cell.bits);
            let value = word.rotate_left(nb_bits) & ((1u64 << nb_bits) - 1);
            word <<= nb_bits;
            *pos -= i64::from(nb_bits);
            state[lane] = usize::from(cell.next) + value as usize;
            *symbol = cell.symbol;
        }
        written += 4;
    }
    written
}

/// [`generic_quads`] for a table where every state reads at least one bit
/// (`FSE_decompress_usingDTable_fast`), with `STATES` (2 or 4) states kept in
/// locals: the bits of a state are the top `bits` of the word, which a single
/// shift extracts.
#[inline(always)]
fn fast_quads<const STATES: usize>(
    table: &Table,
    src: &[u8],
    dst: &mut [u8],
    state: &mut [usize; 4],
    pos: &mut i64,
) -> usize {
    let cells = &*table.cells;
    let [mut s0, mut s1, mut s2, mut s3] = *state;
    let mut cursor = *pos;
    let mut written = 0usize;
    for out in dst.as_chunks_mut::<4>().0 {
        // At least 56 bits remain, so the offset is not negative.
        if cursor < 56 {
            break;
        }
        let Some(chunk) = src
            .get((cursor >> 3) as usize - 7..)
            .and_then(<[u8]>::first_chunk::<8>)
        else {
            break;
        };
        let mut word = u64::from_le_bytes(*chunk) << (8 - (cursor & 7));
        let mut used = 0u32;
        // One symbol of state `$state`; the last of a quad leaves the word.
        macro_rules! step {
            ($state:ident, $index:expr, $nb:ident => $after:block) => {
                let cell = cells[$state & (CELLS - 1)];
                let $nb = u32::from(cell.bits);
                let low = word.wrapping_shr(64 - $nb);
                used += $nb;
                $state = usize::from(cell.next) + low as usize;
                out[$index] = cell.symbol;
                $after
            };
            ($state:ident, $index:expr) => {
                step!($state, $index, nb => { word = word.wrapping_shl(nb); });
            };
            (last $state:ident, $index:expr) => {
                step!($state, $index, nb => {});
            };
        }
        if STATES == 4 {
            step!(s0, 0);
            step!(s1, 1);
            step!(s2, 2);
            step!(last s3, 3);
        } else {
            step!(s0, 0);
            step!(s1, 1);
            step!(s0, 2);
            step!(last s1, 3);
        }
        cursor -= i64::from(used);
        written += 4;
    }
    *state = [s0, s1, s2, s3];
    *pos = cursor;
    written
}

/// Reads a normalised-count header (`FSE_readNCount`) of up to 256
/// symbols and returns the counts and the header's length in bytes.
///
/// The header is a little-endian bit stream: the table log minus 5 in four
/// bits, then one variable-width count per symbol, where a zero count is
/// followed by a run length of the zero symbols after it.
///
/// The reference reads a header shorter than 8 bytes from a zero-padded
/// 8-byte copy and rejects it only if the parse ends past the real length.
///
/// # Errors
///
/// A corrupted stream for a log above 15, counts that do not add up to the
/// table, more than 256 symbols, or a header longer than `src`.
pub(super) fn read_ncount(src: &[u8]) -> Result<(Vec<i16>, usize), DecodeError> {
    if src.len() >= 8 {
        return read_ncount_body(src);
    }
    let mut padded = [0u8; 8];
    padded[..src.len()].copy_from_slice(src);
    let (counts, used) = read_ncount_body(&padded)?;
    if used > src.len() {
        return Err(corrupt());
    }
    Ok((counts, used))
}

/// The four bytes at `at` as a little-endian word; bytes past the end of
/// `src` read as zero (the caller keeps `at + 4 <= src.len()`).
fn read_le32(src: &[u8], at: usize) -> u32 {
    let mut word = [0u8; 4];
    if let Some(bytes) = src.get(at..).and_then(|tail| tail.first_chunk::<4>()) {
        word = *bytes;
    }
    u32::from_le_bytes(word)
}

/// `FSE_readNCount_body` for a header of at least 8 bytes.
///
/// A line-for-line port of the reference's state machine, end-of-buffer
/// handling included: the reader keeps a 4-byte window that never starts
/// past `src.len() - 4`, and once pinned there it folds the bit offset
/// back into 0..32 (`bitCount &= 31`). A header that runs off its end
/// therefore re-reads bits of its last word rather than failing, and the
/// reference accepts what that yields; so must this decoder.
fn read_ncount_body(src: &[u8]) -> Result<(Vec<i16>, usize), DecodeError> {
    let end = src.len();
    debug_assert!(end >= 8);
    // `ip` never exceeds `end - 4`: it advances only while it stays within
    // that bound, and is pinned to it otherwise.
    let last_word = end - 4;
    let fast_limit = end - 7;
    let mut ip = 0usize;
    let mut bit_stream = read_le32(src, ip);
    let log = (bit_stream & 0xf) + MIN_LOG;
    if log > ABSOLUTE_MAX_LOG {
        return Err(corrupt());
    }
    bit_stream >>= 4;
    let mut bit_count = 4u32;
    let mut remaining = (1i32 << log) + 1;
    let mut threshold = 1i32 << log;
    let mut width = log + 1;
    let mut counts = Vec::new();
    let mut symbols = 0usize;
    let mut after_zero = false;
    // Moves the window to the bits not yet consumed.
    let advance = |ip: &mut usize, bit_count: &mut u32| {
        let step = (*bit_count >> 3) as usize;
        if *ip <= fast_limit || *ip + step <= last_word {
            *ip += step;
            *bit_count &= 7;
        } else {
            *bit_count = bit_count.wrapping_sub(8 * (last_word - *ip) as u32) & 31;
            *ip = last_word;
        }
    };
    loop {
        if after_zero {
            // Runs of zero counts: 2-bit codes, 3 meaning "three more".
            let mut repeats = (!bit_stream | 0x8000_0000).trailing_zeros() >> 1;
            while repeats >= 12 {
                symbols += 3 * 12;
                if ip <= fast_limit {
                    ip += 3;
                } else {
                    bit_count = (bit_count + 8 * (ip - fast_limit) as u32) & 31;
                    ip = last_word;
                }
                bit_stream = read_le32(src, ip) >> bit_count;
                repeats = (!bit_stream | 0x8000_0000).trailing_zeros() >> 1;
            }
            symbols += 3 * repeats as usize;
            bit_stream >>= 2 * repeats;
            bit_count += 2 * repeats;
            symbols += (bit_stream & 3) as usize;
            bit_count += 2;
            if symbols >= MAX_SYMBOLS {
                break;
            }
            advance(&mut ip, &mut bit_count);
            bit_stream = read_le32(src, ip) >> bit_count;
        }
        let max = (2 * threshold - 1) - remaining;
        let low = bit_stream as i32;
        let mut count;
        if (low & (threshold - 1)) < max {
            count = low & (threshold - 1);
            bit_count += width - 1;
        } else {
            count = low & (2 * threshold - 1);
            if count >= threshold {
                count -= max;
            }
            bit_count += width;
        }
        count -= 1;
        remaining -= count.abs();
        counts.resize(symbols, 0);
        counts.push(count as i16);
        symbols += 1;
        after_zero = count == 0;
        if remaining < threshold {
            if remaining <= 1 {
                break;
            }
            width = high_bit(remaining as u32) + 1;
            threshold = 1 << (width - 1);
        }
        if symbols >= MAX_SYMBOLS {
            break;
        }
        advance(&mut ip, &mut bit_count);
        bit_stream = read_le32(src, ip) >> bit_count;
    }
    if remaining != 1 || symbols > MAX_SYMBOLS || bit_count > 32 {
        return Err(corrupt());
    }
    Ok((counts, ip + (bit_count as usize).div_ceil(8)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Backend;
    use alloc::vec;

    fn level() -> Level {
        Backend::default().0
    }

    /// Counts for a 32-cell table over four symbols.
    const COUNTS: [i16; 4] = [16, 8, 7, -1];

    #[test]
    fn tables_validate_their_counts() {
        let table = Table::new(&COUNTS).unwrap();
        assert_eq!(table.log, 5);
        // The low-probability symbol sits in the last cell and resets fully.
        assert_eq!(table.cells[31].symbol, 3);
        assert_eq!((table.cells[31].bits, table.cells[31].next), (5, 0));
        for bad in [
            &[32][..],
            &[16, 15][..],
            &[-2, 33][..],
            &[0, 0][..],
            &[8, 8][..],
            &[4096, 1][..],
        ] {
            assert_eq!(Table::new(bad).unwrap_err(), corrupt());
        }
        assert_eq!(Table::new(&[0i16; 257]).unwrap_err(), corrupt());
        // A table made only of low-probability cells, and one symbol that
        // owns the whole table.
        assert!(Table::new(&[-1i16; 32]).is_ok());
        assert!(Table::new(&[32, 0]).is_ok());
    }

    #[test]
    fn a_table_that_never_needs_bits_leaves_no_room_to_flush() {
        // Symbol 0 owns every cell, so no state ever reads: the tail emits
        // every requested symbol and has none left for the other states.
        let table = Table::new(&[32, 0]).unwrap();
        let mut out = Vec::new();
        assert!(decode(level(), &table, &[0, 0b100], 2, 5, &mut out).is_err());
        assert_eq!(out, [0; 5]);
    }

    #[test]
    fn streams_with_the_wrong_length_are_rejected() {
        let table = Table::new(&[32, 0]).unwrap();
        let mut out = Vec::new();
        // Leftover payload: 18 bits for 2 states of 5 bits cannot be drained.
        assert!(decode(level(), &table, &[0, 0, 0b100], 2, 4, &mut out).is_err());
        // An over-read: one payload byte but two 5-bit states.
        assert!(decode(level(), &table, &[0b1], 2, 4, &mut out).is_err());
        // No mark.
        assert!(decode(level(), &table, &[0], 2, 2, &mut out).is_err());
        assert!(decode(level(), &table, &[], 2, 2, &mut out).is_err());
        // Too small an output for the flush.
        assert!(decode(level(), &table, &[0, 0b100], 2, 1, &mut out).is_err());
    }

    #[test]
    fn count_headers_decode_hand_encoded_examples() {
        // Log 5, one symbol owning the table: the 6-bit code 63 reads as 32.
        assert_eq!(read_ncount(&[0xf0, 0x03]), Ok((vec![32], 2)));
        // All-zero bits read as 32 low-probability symbols of a 32-cell table.
        assert_eq!(read_ncount(&[0; 64]), Ok((vec![-1; 32], 15)));
        // Two halves: a 5-bit code, then a 5-bit code in the larger range.
        assert_eq!(read_ncount(&[0x10, 0x3f]), Ok((vec![16, 16], 2)));
        // A zero count followed by a repeat code for one more zero.
        assert_eq!(
            read_ncount(&[0x10, 0xa3, 0x0f]),
            Ok((vec![16, 0, 0, 16], 3))
        );
    }

    #[test]
    fn count_headers_that_run_off_their_end_reread_their_last_word() {
        // ClusterFuzzLite (`decompress`, run 46262875131): the reader of this
        // 7-byte header pins its window at the last word and folds its bit
        // offset back, so it re-reads bits and ends within the 7 bytes. The
        // reference accepts it; a linear bit reader runs past the end.
        let header = [0xf9, 0x90, 0xc2, 0x00, 0xcc, 0x1b, 0x2b];
        let mut expected = vec![
            10510, 47, 3887, 1272, -1, -1, 282, 20, -1, 338, 5, 5, 4, -1, -1, -1, 3,
        ];
        expected.resize(29, 0);
        expected.extend_from_slice(&[3, 1, -1]);
        assert_eq!(read_ncount(&header), Ok((expected.clone(), 7)));
        // The same parse from a header of 8 bytes or more takes the reader
        // without the padded copy.
        let mut long = header.to_vec();
        long.push(0);
        assert_eq!(read_ncount(&long), Ok((expected, 7)));
    }

    /// Headers of every length up to 24 bytes and a few long ones, random
    /// and near-valid, so that both readers reach the pinned window, its
    /// zero runs and its errors.
    #[cfg(not(miri))]
    fn ncount_headers() -> Vec<Vec<u8>> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut headers = Vec::new();
        for len in (0..=24).chain([31, 64, 200]) {
            for _ in 0..2000 {
                let mut header: Vec<u8> = (0..len).map(|_| next() as u8).collect();
                match next() % 5 {
                    // Small table logs end sooner, inside short headers.
                    0 if len > 0 => header[0] &= 0xf0,
                    // Dense zero-count codes.
                    1 => header.iter_mut().skip(1).for_each(|byte| *byte |= 0xcc),
                    // Runs of twelve and more "three more zeros" codes, from
                    // a random byte to the end, which pin the window inside
                    // the run loop.
                    2 if len > 1 => {
                        let start = 1 + next() as usize % (len - 1);
                        header[start..].fill(0xff);
                    }
                    _ => {}
                }
                headers.push(header);
            }
        }
        headers
    }

    #[cfg(not(miri))]
    #[test]
    fn count_headers_parse_as_the_reference_does() {
        let mut accepted = 0;
        for header in ncount_headers() {
            let ours = read_ncount(&header).ok();
            assert_eq!(
                ours,
                openzl_ffi::entropy::fse_read_ncount(&header),
                "{header:02x?}"
            );
            accepted += usize::from(ours.is_some());
        }
        assert!(accepted > 100, "only {accepted} headers parsed");
    }

    #[test]
    fn count_headers_reject_malformed_input() {
        // A table log of 20 is beyond 15.
        assert!(read_ncount(&[0x0f]).is_err());
        // Empty input parses as zeros and runs out of bits.
        assert!(read_ncount(&[]).is_err());
        // Counts that never add up: ones keep asking for more than remains.
        assert!(read_ncount(&[0xff; 64]).is_err());
        // A header cut short of its last bits.
        assert!(read_ncount(&[0x10]).is_err());
        // A zero count followed by repeat codes that run past 256 symbols.
        let mut endless = vec![0x10, 0xfe];
        endless.resize(120, 0xff);
        assert!(read_ncount(&endless).is_err());
        // More than 256 symbols of counts: 257 symbols of weight 1 never
        // reach the end of the table.
        let mut many = vec![0x1f];
        many.resize(200, 0x55);
        assert!(read_ncount(&many).is_err());
    }

    #[test]
    fn only_tables_without_a_dominant_symbol_take_the_fast_loop() {
        // Half of the table is the most a symbol can own.
        assert!(Table::new(&[16, 8, 4, 4]).unwrap().fast);
        assert!(Table::new(&[-1i16; 32]).unwrap().fast);
        assert!(!Table::new(&[17, 8, 4, 3]).unwrap().fast);
        assert!(!Table::new(&[32, 0]).unwrap().fast);
    }

    #[cfg(feature = "compression")]
    #[test]
    fn the_fast_and_the_generic_loop_decode_alike() {
        use crate::shared::entropy::fse as encoder;
        let lengths: &[usize] = if cfg!(miri) {
            &[5, 77, 300]
        } else {
            &[5, 6, 77, 1000, 4099, 20_000]
        };
        // Counts with no dominant symbol (fast), with one at exactly half
        // (fast) and with one above half (generic only).
        for counts in [
            &[8i16, 8, 8, 8][..],
            &[16, 8, 4, 4][..],
            &[20, 6, 4, 2][..],
            &[-1, -1, 15, 15][..],
        ] {
            let max = counts.len() as u32 - 1;
            let log = 5;
            let ctable = encoder::CTable::build(counts, max, log).unwrap();
            let fast_table = Table::new(counts).unwrap();
            let expect_fast = counts.iter().all(|&count| 2 * i32::from(count) <= 32);
            assert_eq!(fast_table.fast, expect_fast, "{counts:?}");
            let mut generic_table = Table::new(counts).unwrap();
            generic_table.fast = false;
            for &len in lengths {
                let mut seed = len as u64 | 1;
                let src: Vec<u8> = (0..len)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        // Skewed towards the low symbols, but all of them.
                        ((seed >> 33) % (max as u64 + 1)).min((seed >> 45) % (max as u64 + 1)) as u8
                    })
                    .collect();
                for states in [2usize, 4] {
                    let Some(payload) = encoder::compress_using_ctable(
                        level(),
                        &src,
                        &ctable,
                        states,
                        encoder::compress_bound(len),
                    ) else {
                        continue;
                    };
                    for backend in Backend::available() {
                        for table in [&fast_table, &generic_table] {
                            let mut out = Vec::new();
                            decode(backend.0, table, &payload, states, len, &mut out).unwrap();
                            assert_eq!(out, src, "{counts:?}, {len} symbols, {states} states");
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "compression")]
    #[test]
    fn decoding_inverts_the_encoder_with_two_and_four_states_on_every_level() {
        use crate::shared::entropy::fse as encoder;
        let lengths: &[usize] = if cfg!(miri) {
            &[5, 40, 700]
        } else {
            &[5, 6, 7, 40, 1000, 4097, 60_000]
        };
        for &len in lengths {
            let mut state = len as u64 | 1;
            let src: Vec<u8> = (0..len)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state.trailing_zeros() as u8) * 5 + (state >> 40) as u8 % 3
                })
                .collect();
            let mut count = vec![0u32; 256];
            for &byte in &src {
                count[usize::from(byte)] += 1;
            }
            let max = count.iter().rposition(|&c| c != 0).unwrap() as u32;
            let log = encoder::optimal_table_log(encoder::DEFAULT_TABLELOG, len, max);
            let mut norm = vec![0i16; max as usize + 1];
            encoder::normalize_count(&mut norm, log, &count, len, max, true).unwrap();
            let ctable = encoder::CTable::build(&norm, max, log).unwrap();
            let table = Table::new(&norm).unwrap();
            for states in [2usize, 4] {
                let Some(payload) = encoder::compress_using_ctable(
                    level(),
                    &src,
                    &ctable,
                    states,
                    encoder::compress_bound(len),
                ) else {
                    continue;
                };
                for backend in Backend::available() {
                    let mut out = Vec::new();
                    decode(backend.0, &table, &payload, states, len, &mut out).unwrap();
                    assert_eq!(out, src, "{backend}, {len} symbols, {states} states");
                }
            }
        }
    }
}
