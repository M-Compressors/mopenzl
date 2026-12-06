//! Arbitrary columnar serde containers read as rows.
fn main() {
    afl::fuzz!(|data: &[u8]| mopenzl_afl::serde_targets::serde_decode(data));
}
