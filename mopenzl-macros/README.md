# mopenzl-macros

The `#[columns]` attribute of [mopenzl](https://crates.io/crates/mopenzl)'s
columnar `serde` format. Use it through `mopenzl::framing::serde::columns`
with mopenzl's `serde` feature; this crate is not meant to be used directly.

`#[column(id = N)]` stores a field by number instead of by name, and
`#[column(codec = "graph")]` compresses the field's columns with a graph of
the compressor. See the
[mopenzl book](https://m-compressors.github.io/mopenzl/frames.html#store-serde-values).
