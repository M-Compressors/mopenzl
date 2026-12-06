#![no_main]
libfuzzer_sys::fuzz_target!(|data: &[u8]| mopenzl_afl::serde_targets::serde_roundtrip(data));
