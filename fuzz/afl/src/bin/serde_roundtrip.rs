//! Rows built from the input, written and read back.
fn main() {
    afl::fuzz!(|data: &[u8]| mopenzl_afl::serde_targets::serde_roundtrip(data));
}
