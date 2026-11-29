//! Test helpers of the entropy family (`shim/entropy.c`).

mod sys {
    use core::ffi::{c_short, c_void};

    unsafe extern "C" {
        pub fn mzl_fse_read_ncount(
            counts: *mut c_short,
            nb_counts: *mut usize,
            src: *const c_void,
            src_size: usize,
        ) -> usize;
    }
}

/// Reads the normalised-count header `src` with `FSE_readNCount`, as
/// `DI_fse_ncount` does (at most 256 symbols): the counts and the header's
/// length in bytes, or `None` when C rejects the header.
#[must_use]
pub fn fse_read_ncount(src: &[u8]) -> Option<(Vec<i16>, usize)> {
    let mut counts = [0i16; 256];
    let mut nb_counts = 0usize;
    // SAFETY: `counts` is writable for the 256 entries the shim may fill,
    // `nb_counts` is a valid `usize`, and `src` is readable for its length.
    let used = unsafe {
        sys::mzl_fse_read_ncount(
            counts.as_mut_ptr(),
            &raw mut nb_counts,
            src.as_ptr().cast(),
            src.len(),
        )
    };
    (used != 0).then(|| (counts[..nb_counts].to_vec(), used))
}
