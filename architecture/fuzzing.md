# Fuzzing

`fuzz/afl` holds the target bodies (`src/targets.rs`), thin AFL adapters,
the committed regression corpus replayed by `cargo afl test`, the seed
generators (`examples/prepare_seeds.rs`, `examples/codec_seeds.rs`) and
`campaign.sh`; `fuzz/libfuzzer` wraps the same bodies for ClusterFuzzLite
(`.clusterfuzzlite/`). Both packages are outside the workspace and link the C
oracle (`openzl-ffi`).

```mermaid
flowchart LR
    I[fuzz input] --> DC[decompress: serial bytes, one-shot == session == slice, agrees with ZL_decompress]
    I --> DT[decompress_typed: frame_info == outputs, typed outputs agree with C]
    I --> DI[decompress_typed_into: refilled outputs == decompress_typed]
    I --> H[decode_config: 2-byte header]
    H --> RT[roundtrip: Rust frame == C frame, decodes back]
    H --> PC[parallel: caller-scheduled batch, source and streaming equality; C decode]
    H --> SC[stream_compress: random splits, flushes and windows]
    I --> TR[typed_roundtrip: 1-4 typed inputs, standard graph, decodes to the inputs]
    I --> GC[graph_configs: bundle, ML and clustering CBOR, SDDL, SDDL2, then a compressor from it]
    I --> CC[custom_codec: application XOR codec and mutated frames]
    I --> NR[node_roundtrip: one standard node with parameters, Rust frame == C frame]
    I --> FD[framed_decode: bounded arbitrary containers, one-shot == split input]
    I --> FR[framed_roundtrip: resource boundaries, graph overrides, backpressure, C decode]
```

| Target | Oracle |
| --- | --- |
| `framed_decode` | Bounded arbitrary outer wire input: one-shot and incremental acceptance and typed resources agree. Resource metadata, lengths, checksums, mandatory directory/footer and aggregate limits are exercised. |
| `framed_roundtrip` | Up to 64 serial resources from 64 KiB input, default or Store graph per resource, randomized output windows; native bytes equal one-shot, split-input decoding restores the resources and C decodes every embedded frame. |
| `custom_codec` | Four-byte little-endian custom ID, version byte modulo 7, payload up to 256 KiB. XOR frames match C byte-for-byte and round-trip through both decoders; arbitrary payload and mutated frames reach a registered Rust decoder under an output limit. |
| `decompress` | Arbitrary bytes never panic; one-shot, session and slice decoding agree; content decoded by either mopenzl or `ZL_decompress` is decoded identically by the other unless mopenzl reports `Unsupported`, a limit or a size mismatch. |
| `decompress_typed` | Arbitrary bytes never panic `decompress_typed` or `frame_info`, under input (1 MiB) and output (16 MiB) limits. Where both succeed the header's output count, types and element counts match the decoded outputs; the typed outputs equal `openzl_ffi::graph::decompress` under the same out-of-scope exemptions as `decompress`. |
| `decompress_typed_into` | Up to eight length-prefixed frames, decoded in sequence (once or twice) by one decoder into one reused `Vec<TypedOutput>` that may start with stale outputs: each call succeeds with the outputs `decompress_typed` gives on a second decoder, or both fail. A failed call leaves the vector holding unspecified outputs, and the next frame must still decode into it. |
| `typed_roundtrip` | One to four typed inputs (serial, struct, numeric 1/2/4/8 bytes, strings with empty ones) go through one of 24 standard graphs at a chosen level and format version. Compression may fail; a frame it writes decodes with `decompress_typed`, and with C, to exactly the inputs (type, content, width, string lengths). |
| `graph_configs` | Selector byte `% 5`: `DictBundle::try_from` (then `BundleStore::insert` and a Zstandard node with the first dictionary), `MlSelectorConfig::try_from`, `ClusteringConfig::try_from`, `GraphBuilder::sddl`, `GraphBuilder::sddl2`. No parser panics; whatever parses is built into a compressor that compresses three fixed input sets, and each frame it writes decodes to them. |
| `node_roundtrip` | Any of the 75 standard node IDs, 0 to 3 integer parameters (the node's own IDs or raw ones) and an optional copy parameter, over a typed input (usually the node's type, sometimes a mismatched one), at a chosen level and format version 21 to 27. Both libraries run the node in a function graph that stores all outputs: both succeed or both fail, frames are equal bytes, and the frame decodes (mopenzl and C) to the inputs. |
| `roundtrip` | Byte identity with `ZL_CCtx_compress` for the header's level, version, checksums and chunking; round trip through one-shot and pieces. |
| `parallel` | Two-byte encoder header, control byte and up to 32 KiB payload repeated 1–8 times. Varies fallback, owned/slice input, 1–4 tasks, task order and explicit standard/parameterized graphs (byte 1 bits 2–4); batch bytes equal streaming bytes and both C/Rust decoders restore input. |
| `stream_compress` | Sessions finish, never over-report progress and write frames that decode to the payload; without a chunk-cutting flush the frame equals the one-shot frame. |

## What the targets reach

```mermaid
flowchart LR
    T1[decompress] --> D["frame, chunk layout, every standard codec decoder (serial output), budget"]
    T2[decompress_typed] --> D2["typed and multi-output frames, frame_info, every decoder"]
    T2b[decompress_typed_into] --> D2b["reused outputs and buffers exchanged with the streams"]
    T3[node_roundtrip] --> E1["every standard node encoder, local parameters, function-graph runner"]
    T4[typed_roundtrip] --> E2["standard graphs over typed inputs, compress_inputs"]
    T5[graph_configs] --> E3["fat bundle and dictionary parsers, CBOR decoders, SDDL and SDDL2 loaders, ML selector, clustering"]
    T6[roundtrip] --> E4["default graph: specialized writer and chunking"]
    T8[parallel] --> E6[parallel graph builder, planner, tasks, sources, staging, stream assembly]
    T7[stream_compress] --> E5[sessions and flush schedules]
    S1["seeds/codec_frames: a C frame per node and graph"] -.-> T1
    S1 -.-> T2
    S2["seeds/node_params: a default and a parameterized input per node"] -.-> T3
```

The decoders are reached through frames that name their codec, which mutation
rarely invents, so `examples/codec_seeds.rs` asks the C reference
(`openzl_ffi::structure::compress` with `Run::RawNode`, and
`openzl_ffi::graph::compress` with `Graph::Id`) for one small frame per
standard node (format versions 27 and 24 plus other widths) and per standard
graph over serial, numeric 1/2/4/8, struct, string and digit inputs. Frames
the reference refuses for the generated input (a node that needs a
specific configuration) are skipped. `prepare-seeds.sh` runs the generator;
with `REGRESSIONS_DIR=fuzz/afl/regressions` it also commits the frames under
4 KiB to `regressions/decompress_typed/codec-*.bin` and the node inputs to
`regressions/node_roundtrip/seed-n*.bin`.

Reach is measured by replaying a corpus through the target bodies under
`cargo llvm-cov`: `FUZZ_REPLAY=<target>=<dir>,... cargo llvm-cov test
--no-default-features --test regressions replays_corpora_named_by_the_environment`
in `fuzz/afl`.

## Running without AFL

AFL++ needs SysV shared memory; on macOS `shmget()` fails until `cargo afl
system-config` raises the limits (it needs `sudo`). The libFuzzer adapters run
the same bodies with AddressSanitizer
(`cargo +nightly fuzz run --fuzz-dir fuzz/libfuzzer ...`, see
`fuzz/libfuzzer/README.md`) and need no system change. `fuzz/afl` and
`fuzz/libfuzzer` form their own workspaces with their own lock files, so a
`[patch.crates-io]` added to the root manifest during development does not
reach them; pass it as `--config 'patch.crates-io.<crate>.path=...'`.

## Measured reach

Corpora replayed under `rust-cov` (`-Cinstrument-coverage`, release): the grown
libFuzzer corpora of `decompress` (2174 inputs), `decompress_typed` (1188),
`node_roundtrip` (11 468), `typed_roundtrip` (5171) and `graph_configs` (1307),
plus `seeds/codec_frames`, `seeds/frames`, `seeds/params`, `seeds/stream` and the
committed regressions. Of the 594 functions under `compressor/core/codecs` and
`decompressor/core/codecs` 551 run (92.8 %); the whole `src/` tree has 1629 of
2237 functions covered (these corpora alone, no unit tests).

```mermaid
flowchart LR
    C[corpora] --> DEC["decompressor/core/codecs: every codec decode entry runs"]
    C --> ENC["compressor/core/codecs: every node encode entry runs"]
    DEC --> U1["not run: monomorphizations (bitunpack pack 2/4/8, partition fill 1/8, range_pack widen, tokenize each_index widths), State::release, closures"]
    ENC --> U2["not run: Legacy and Disabled encoders, merge_sorted count_runs and within_run_limit, sparse_num dominant_fits, structure util width_for, lz4 fast hash5, lz_common hash load 3, closures"]
```

Per codec family, functions run / functions (decoder files, then encoder files):

| Family | Decoder | Encoder |
| --- | --- | --- |
| zstd | 1/1 | 2/2 |
| entropy (fse, huffman, ncount), pivco huffman | 28/28, 11/13 + 11/11 | 18/18, 27/27 |
| lz, lz4, field_lz | 5/6, 5/5, 6/7 | lz 5/6 + 16/16, lz4 3/3 + 9/9 + 18/18 + 3/4 + 6/6, field_lz 13/13 + 5/5 + 14/14 |
| bitpack, bitunpack, flatpack, constant | 12/12, 2/5, 3/3, 2/2 | 2/2, 1/1, 3/3, 3/3 |
| delta, zigzag, divide_by, range_pack, bitsplit, float_deconstruct | 9/9, 9/9, 10/10, 15/16, 3/3, 1/1 | 2/2, 2/2, 4/5, 3/3, 11/11, 7/7 |
| sparse_num, sentinel, partition, merge_sorted, quantize, mux_lengths | 5/5, 2/3, 10/13, 3/4, 8/8, 9/9 | 8/10, 4/4, 18/18, 6/8, 6/6, 8/8 |
| conversion, split, split_by_struct, dispatch, concat, dedup, interleave | 6/7, 2/2, 2/2, 7/7, 5/5, 2/2, 1/1 | 19/20, 12/12, 2/3, 7/10, 2/2, 3/3, 3/3 |
| prefix, tokenize, parse_int, transpose | 4/4, 11/20, 4/4, 9/9 | 2/2, 7/7, 1/2, 2/2 |

Every uncovered function is a closure, a monomorphization of a covered generic
at another width, a helper behind a limit the corpora do not hit (the
`merge_sorted` run limit, `sparse_num` dominant value that does not fit,
`dispatchN_byTag` closures, `dispatch_string` tag errors), the `Legacy` and
`Disabled` encoders (unreachable by design at format versions 21 to 27 and with
all features) or `const fn conversion`, which runs at compile time. No codec is
unreached. Nodes the C reference refused to build a seed for (48 `partition`,
57 `set_string_lens`, 60 `huffman_struct_v2` at some widths, 61 `fse_ncount`,
75 `bit_split` and graph 19 `try_parse_int`, which need a specific
configuration) were reached by `node_roundtrip` mutation instead.


## Findings

The first libFuzzer runs (300 s each, ASan) found no crash in `roundtrip` and
`stream_compress`. `decompress` found decoder divergences from the reference:
frames without chunks and unused output-type bits were accepted (fixed, with
regression tests in `tests/public_api.rs`), and 19 frames whose mutated
Zstandard payload zstd 1.5.7 decodes but `mzstd` rejects with `HuffmanStream`.
The last class is fixed in `mzstd` 0.2.12 (its decoder now takes the
reference's verdict on Huffman stream ends).

The campaigns of the typed and configuration targets (libFuzzer, ASan, 300 s
each, 600 s for `decompress` and `node_roundtrip`) found:

- `decompress_typed`, `typed_roundtrip`, `graph_configs`: no crash (3.3 M, 0.7 M
  and 3.7 M executions).
- `decompress`: a 43-byte frame that `ZL_decompress` decodes to 65536 bytes and
  mopenzl rejected with `InvalidData { kind: Graph }`
  (`regressions/decompress/finding-reference-decodes-graph-rejected.bin`). The
  reference keeps a codec's variable-input and regenerated-stream counts in 32
  bits (`(uint32_t)varint + 1` / `+ 2`), so a huge count wraps to a valid one;
  the chunk parser now does the same. Fixed, with a regression test in
  `tests/public_api.rs`.
- `node_roundtrip`: `partition` (node 48) with a custom partition (copy
  parameter 121) holding a size above `2^63`: `size.next_power_of_two()` in
  `Partition::bits` (`src/compressor/core/codecs/numeric/partition.rs:137`)
  panics with `attempt to add with overflow` in a debug build (`cargo afl
  test`, libFuzzer) and wraps in release. Fixed: the widths follow
  `ZL_nextPow2` (64 above `2^63`); the input is
  `regressions/node_roundtrip/finding-partition-bits-add-overflow.bin`.
- `node_roundtrip`: `dispatch_string` (node 32) with a copy parameter of fewer
  than `2 * strings` bytes. The C encoder reads one `u16` per string without
  checking the parameter's size, so it succeeded on a read past the buffer where
  mopenzl returns an error. A harness artifact: the target pads the indices.
  The input stays as
  `regressions/node_roundtrip/finding-node32-dispatch-string-209-outputs.bin`.
  Trusted deduplication (`dedup_num_trusted`, `dedup_num` with
  `TRUST_IDENTICAL`) is lossy for unequal inputs by design, so the target
  feeds it equal inputs.

The scheduled ClusterFuzzLite batch run of 2026-11-13 (run 43417569790)
reported four targets:

- `graph_configs`: a clustering CBOR blob naming successor or codec index
  `usize::MAX`. `ClusteringConfig::needs` added one to it and panicked with
  `attempt to add with overflow` (`src/graph/config.rs`). Fixed: the count
  saturates, so `clustering_with_codecs` still rejects the index. The input is
  `regressions/graph_configs/finding-clustering-index-usize-max.bin`, and
  `tests/encode_ml.rs` has the regression test.
- `decompress` and `decompress_typed`: frames with a corrupted compressed
  checksum that the reference decoded and mopenzl rejected with
  `CompressedChecksumMismatch`. `node_roundtrip`: a level 6 node 52 frame that
  differed from the reference's. None of these was a mopenzl bug. The image's
  `CFLAGS` define `FUZZING_BUILD_MODE_UNSAFE_FOR_PRODUCTION`, and the oracle
  was built with it (see below). Built that way it skips checksums and caps LZ
  match lengths at 1024. The inputs stay as
  `regressions/{decompress,decompress_typed}/finding-corrupt-compressed-checksum.bin`
  and `regressions/node_roundtrip/finding-reference-fuzzing-mode-lz-length.bin`.
  They pass against the conforming oracle.

The scheduled batch run of 2026-11-15 (run 43709071038) was the first against
the conforming oracle. It found three divergences, all frames the reference
decodes and mopenzl rejected:

- `decompress_typed`: frames without chunks (`InvalidData { EmptyFrame }`).
  The first fuzz campaign had added that rule from frames the reference
  rejected for other reasons: they were shorter than the five bytes
  `DFH_decodeNbOutputs` wants after the inputs token, and the serial
  `ZL_DCtx_decompress` never types its output. `ZL_DCtx_decompressMultiTBuffer`
  decodes a longer frame without chunks to empty outputs. Fixed in
  `Engine::decode_typed`; the byte paths still reject such frames, as the
  reference does. The inputs are
  `regressions/decompress_typed/finding-typed-frame-without-chunks{,-struct,-numeric}.bin`.
  For struct and numeric outputs the reference reports `ZL_Type_unassigned`,
  which `assert_same_as_reference` accepts for empty outputs of width 0.
- `decompress`: a Zstandard stream holding one 15-byte magicless frame
  followed by 64 bytes of empty frames (`CodecStream`). `DI_zstd` decodes the
  stream with `ZSTD_decompress_usingDDict`, which reads frame after frame;
  `mzstd` ran in `FrameMode::Single` and saw trailing data. Fixed: the decoder
  runs in `FrameMode::Concatenated`
  (`regressions/decompress/finding-zstd-concatenated-frames.bin`).
- `decompress`: `convert_serial_to_struct` regenerating the output from a
  stored, so serial, stream (`Graph`). The reference does not run that codec
  (or `splitn`) when it regenerates a chunk output: it appends the inputs
  without checking their types (`ZL_AppendToOutputOptimization`). Fixed with
  the same path in `Engine::run_node`
  (`regressions/decompress/finding-append-to-output-serial-input.bin`).

`tests/reference_decoding_paths.rs` holds the regression tests for all three.

The scheduled batch run of 2026-11-20 (run 44520833376) reported out-of-memory
aborts in `decompress` and `decompress_typed`. None was an allocation in
mopenzl: mutated `pivco_huffman` headers and `sparse_num` distance streams
claimed 4.8 to 16.4 GB inside 62-byte to 1 MiB frames, which mopenzl rejected
through its stream budget before allocating and then handed to the C oracle.
Removing `FUZZING_BUILD_MODE_UNSAFE_FOR_PRODUCTION` from `CFLAGS` had also
disabled `allocation.c`'s 100 MB cap in `ZL_malloc` and `ZL_calloc`, so
`ZL_malloc` passed the multi-gigabyte requests to `malloc` and the C codecs
faulted them in past libFuzzer's 2560 MB RSS limit. Fixed in `openzl-ffi`:
`shim/alloc.c` wraps `allocation.c` alone with that define and implements
`ZS2_malloc_should_fail`, capping each allocation at 100 MiB (or `32 * dsize +
4 MiB` during `mzl_decompress` and `mzl_decode_typed`) and each decompression
call at 512 MiB in total. `Engine::decode_typed` also counts four bytes per
declared string toward `max_output_bytes`. The inputs are
`regressions/decompress/finding-pivco-huffman-oversized-stream.bin` and
`regressions/decompress_typed/finding-sparse-num-oversized-stream.bin`, with
regression tests in `tests/reference_decoding_paths.rs`.

The `v0.2.5` CI fuzz run (run 44731741289) reported a `decompress` content
mismatch. A stored serial stream, converted to 16-bit numbers (codec 10), fed
`bitunpack` (codec 34) with 15-bit fields, and several numbers set bit 15.
mopenzl masked each number to its field. `ZS_bitpackEncode16_generic` ORs the
whole number in, so the extra bit lands in the next field. The fix ports every
portable kernel of `ZS_bitpackEncode`, including its handling of numbers wider
than their field: they are OR-ed in for 8- and 16-bit numbers, summed by
`bit1pack32`, truncated by `ZS_bitpackEncode32_generic`'s 64-bit
accumulator, and masked for byte-aligned fields and 64-bit numbers. A unit
test compares every width, bit count and a range of counts against the C
kernel through `openzl_ffi::enc_backends::bitpack_encode`. The input is
`regressions/decompress/finding-bitunpack-unmasked-numbers.bin`, with a
regression test in `tests/reference_decoding_paths.rs`.

The `fuzz` job of CI then failed on that input the other way round. Under
`cargo afl`, which builds with `-Ctarget-cpu=native`, the C oracle on the
x86 runner was compiled with `__AVX2__` and `__BMI2__`, which select
`common_bitpack_kernel.c`'s fast kernels. Those mask most wide numbers and
spill the bits of only the last few. The reference's answer for these frames
is therefore host-dependent. `openzl-ffi` now compiles that file through
`shim/bitpack_kernel.c` with `__BMI2__` undefined, so every build of the
oracle runs the portable kernels. Reproduced and verified on x86_64 under
Rosetta with `CFLAGS_x86_64_apple_darwin="-mavx2 -mbmi2"`.

## The C oracle under ClusterFuzzLite

OSS-Fuzz images export `CFLAGS` and `CXXFLAGS` with sanitizer and coverage
flags and `-DFUZZING_BUILD_MODE_UNSAFE_FOR_PRODUCTION`. The `cc` crate appends
those flags after its own, so a `-U` in `openzl-ffi/build.rs` could not undo
them. With the define, the vendored OpenZL changes behavior:

- It skips the compressed and content checksums.
- It accepts trailing bytes after a frame.
- It caps LZ literal and match lengths at 1024.
- It fails allocations above 100 MB.

zstd and lz4 change as well. At that point the oracle no longer conforms to
the reference, and every differential target would report false findings.
`.clusterfuzzlite/build.sh` therefore removes only that define and keeps the
instrumentation, which also reaches the C code.
`openzl-ffi/build.rs` (`reject_fuzzing_mode`) panics if the define reaches it
through `CFLAGS`, `CFLAGS_<target>`, `TARGET_CFLAGS` or `HOST_CFLAGS`, while
`shim/alloc.c` enables it for `allocation.c` alone so damaged frames still fail
oversized allocations in C instead of exhausting memory. The seed generator in
`build.sh` already runs with these variables unset.

```mermaid
flowchart TD
    E[image CFLAGS: sanitizer + coverage + FUZZING_BUILD_MODE define] --> S[build.sh without_fuzzing_mode]
    S -->|define removed| B[cargo fuzz build]
    B --> R{openzl-ffi build.rs: define in any CFLAGS variant?}
    R -->|yes| P[panic: non-conforming reference]
    R -->|no| C[cc compiles OpenZL, zstd, lz4 as the reference, instrumented]
    C --> T[libFuzzer targets compare mopenzl against it]
```

## Known gaps

- The graph engine is reached through standard graphs and a single function
  graph (`node_roundtrip`); user-written graph shapes, selectors and segmenters
  are not fuzzed beyond the fixed shapes of `graph_configs`.
- `typed_roundtrip` does not compare frames with C; byte identity is covered by
  `node_roundtrip` per node and by the tests per graph.
- Dictionary frames reach the decoders only through `graph_configs` round trips,
  not through `decompress`.
- AFL itself was not run on the development host (shared memory limits);
  libFuzzer ran the same bodies.


## Custom codec smoke run

The `custom_codec` target's committed seeds cover an empty payload, custom ID
22 (the standard Zstandard ID in the other namespace), and `u32::MAX`.
The target builds with `cargo afl build --release --bin custom_codec`; replay
runs through `cargo afl test --no-default-features`. CI runs it as an additional
`ci-fuzz.yml` matrix entry and ClusterFuzzLite discovers its adapter automatically.
It uses its committed regression seeds, so it needs no generated seed directory.

On macOS with a 4 MiB System V shared-memory limit, the ordinary AFL launch
cannot allocate its default map or CmpLog segment. A smoke run can use the
supported reduced-map and CmpLog-off options without changing system settings:

```sh
AFL_MAP_SIZE=1048576 AFL_HANG_TMOUT=20000 AFL_SKIP_CPUFREQ=1 AFL_NO_UI=1 \
AFL_I_DONT_CARE_ABOUT_MISSING_CRASHES=1 cargo afl fuzz -c - -V 30 -t 20000 \
    -i regressions/custom_codec -o findings/custom-codec-smoke \
    target/release/custom_codec
```

An initial 30-second run on `aarch64-apple-darwin` (cargo-afl 0.18.2, AFL++
4.40c, Rust 1.99.1 release) completed 169313 executions with no crashes and
one saved timeout while other checks were running. That input replayed five
times successfully in 2.7–10.6 ms. Findings remain local and are not committed;
this did not reproduce a library hang.

A second 30-second run with `AFL_HANG_TMOUT=20000` completed 729863 executions
with zero crashes and zero saved timeouts (99.93% reported stability).

Parallel seeds are committed in `regressions/parallel`; the campaign includes
`parallel` and ClusterFuzzLite uses its adapter and parameter seed inputs. On
macOS with a small SysV shared-memory limit, `AFL_MAP_SIZE=262144` lets the
60-second smoke campaign run without changing system configuration.
