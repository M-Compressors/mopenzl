# Framing containers

Package independent resources with metadata and a checked seek index. Each
resource contains one ordinary OpenZL frame, with its own graph and serial,
typed or multiple inputs. The outer format belongs to mopenzl; an ordinary
OpenZL decoder reads an extracted frame rather than the complete container.

## Enable framing

```toml
mopenzl = { version = "0.2", features = ["framed"] }
```

The book follows the repository's `main` branch; use this checkout or a Git
dependency for features not yet in a crates.io release. `framed` is opt-in,
outside `default` and `all-codecs`. With `compression` it exposes the framed
encoder; with `decompression`, the framed decoder. Owned results and borrowed
native sessions work with alloc; std adds writer, sequential reader and seek
reader adapters. `no_std` removes those transport adapters.

The container has one resource profile and a mandatory directory/footer.
Resource commands take complete borrowed inputs; there are no byte-oriented
resource writers, hidden resources, padding or repeated metadata. Split large
input into resources explicitly. See [format and lifecycle](../architecture/framing.md).

## One container, two resources

Use the default graph for text and Store for already encoded binary data.
Graph overrides apply only to their resource and are restored after failure.

```rust
use mopenzl::framing::{FramedCompressor, FramedDecompressor, FramedResource};
use mopenzl::graph::{CompressorGraph, StandardGraph};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let text = b"notes for a compressed resource\n".repeat(200);
    let binary = [1, 2, 3, 4, 5];
    let store = CompressorGraph::standard(StandardGraph::Store);
    let resources = [
        FramedResource::from(text.as_slice()),
        FramedResource { graph: Some(&store), ..FramedResource::from(&binary[..]) },
    ];
    let mut encoder = FramedCompressor::new(Default::default())?;
    let container = encoder.compress(resources.as_slice().into())?;
    let mut decoder = FramedDecompressor::new(Default::default())?;
    let decoded = decoder.decompress(&container)?;
    assert_eq!(decoded.resources.len(), 2);
    assert_eq!(decoded.resources[0].outputs[0].content(), text);
    assert_eq!(decoded.resources[1].outputs[0].content(), binary);
    Ok(())
}
```

`compress_into` appends transactionally to a reusable Vec and returns the
container's range. Raw slice/uninitialized output methods belong to the ordinary
codec; framed output uses Vec, a native output session or a writer.
`FramedResource::from(&inputs[..])` accepts typed/multiple `Input` values.
See [graphs and typed resources](framing.md).

## Write resources and metadata

Use a writer when complete resources arrive one after another. Attach borrowed
metadata directly to each resource command, then finish the enclosing container.
Metadata codes are uppercase ASCII pairs, `id` (unique UTF-8 name within one
resource's fields), or `mt` (unique eight-byte signed little-endian timestamp).

```rust
use mopenzl::framing::{
    FramedCompressor, FramedDecompressor, FramedEncodeConfig, FramedResource,
    FramingConfig, MetadataField,
};
use mopenzl::graph::{CompressorGraph, StandardGraph};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = FramedEncodeConfig {
        framing: FramingConfig { max_resources: 16, ..Default::default() },
        ..Default::default()
    };
    let fields = [MetadataField { code: *b"id", value: b"notes.txt" }];
    let store = CompressorGraph::standard(StandardGraph::Store);
    let mut encoder = FramedCompressor::new(config)?;
    let mut writer = encoder.framed_writer(Vec::new())?;
    writer.resource(FramedResource {
        metadata: &fields,
        ..FramedResource::from(&b"first part\nsecond part\n"[..])
    })?;
    writer.resource(FramedResource {
        graph: Some(&store),
        ..FramedResource::from(&[1, 2, 3, 4][..])
    })?;
    let container = writer.finish().map_err(|failure| failure.error)?;
    let decoded = FramedDecompressor::new(Default::default())?.decompress(&container)?;
    assert_eq!(decoded.resources[0].outputs[0].content(), b"first part\nsecond part\n");
    assert_eq!(decoded.resources[0].metadata[0].value, b"notes.txt");
    assert_eq!(decoded.resources[1].outputs[0].content(), [1, 2, 3, 4]);
    Ok(())
}
```

No Drop performs I/O. `resource` drains older output before accepting its
command; an error means this resource was not accepted, so retrying that command
does not duplicate it. `try_finish` retains the writer after an I/O error;
consuming `finish` returns `FramedFinishError` with `writer` and `error` fields.
See the [retry state machine](../architecture/framing.md#encoder-lifecycle-and-retries).

`id` is a name, not an extraction path or a globally unique lookup key.
Framing computes/verifies metadata and directory XXH3 checksums, while inner
OpenZL checksums follow encoder/decoder configuration. These detect damage and
do not authenticate content.

## Indexed resource reads

Open the footer and directory on a `Read + Seek` source, then decode only a
selected whole resource. A `File` can replace this example's `Cursor`.

```rust
use mopenzl::framing::{FramedCompressor, FramedDecompressor, FramedResource};
use std::io::Cursor;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let resources = [
        FramedResource::from(&b"first"[..]),
        FramedResource::from(&b"second"[..]),
    ];
    let container = FramedCompressor::new(Default::default())?
        .compress(resources.as_slice().into())?;
    let mut decoder = FramedDecompressor::new(Default::default())?;
    let mut reader = decoder.framed_seek_reader(Cursor::new(container))?;
    assert_eq!(reader.resources().len(), 2);
    let selected = reader.read_resource(1)?;
    assert_eq!(selected.outputs[0].content(), b"second");
    Ok(())
}
```

Indices are zero-based `usize` values, independent of metadata names.
Opening validates the directory; reading validates that resource's header,
metadata, size and inner frame. It returns owned typed outputs rather than a
`Read` adapter. The container extends from the source's current position to EOF;
offsets remain relative for a container embedded after a prefix. External
dictionary bundles come from the decoder's configured `BundleStore`.
The reader borrows the decoder; `framed_index` and `read_indexed_resource`
offer the same reads through a detached `FramedIndex` that a caller can own
next to the decoder and the source ([framed resources](framing.md)).
See [indexed decoder mechanics](../architecture/framing.md#seek-and-dispatch).

## Limits and streaming decoding

`FramingConfig` bounds resources, metadata per resource, encoded frame bytes,
aggregate decoded content and total wire bytes. `FramedDecodeConfig::decoder`
adds raw decoder input/output limits and checksum policy for each frame.

For arriving input, `FramedDecompressor::start` yields owned whole-resource
events; `framed_reader` adapts a `Read` source through `read_resource`.
Continue until Finished or None to validate the directory, footer and EOF.
Earlier resources remain tentative until then. There is no automatic raw-frame
detection or dictionary reference to an earlier resource.
See [Sans I/O decoding](sans-io-decompression.md#decode-a-framing-container-as-events)
and [dictionary bundles](dictionaries.md).

## Store serde values

This is the shortest path from Rust values to compressed bytes: derive
`Serialize` and `Deserialize`, and mopenzl becomes a compact, fast,
self-describing serialization format for any type, structs, enums, maps,
options, nested collections and `serde_json::Value` alike.

| Corpus (`benches/framed_serde.rs`) | Row-major → OpenZL | mopenzl `serde` |
| --- | --- | --- |
| 100k structured log rows, 6.68 MB | 5.69x | **9.51x** |
| 200k numeric samples, 4.20 MB | 3.96x | **11.50x** |
| 100k JSON log lines as `serde_json::Value`, 13.90 MB of JSON | 8.76x | **15.12x** |

Rows encode at about 170 MB/s and decode at 350 to 650 MB/s of row-major
size (Apple M-series, default level).

The `serde` feature implies `framed` and adds `framing::serde`. Importing its
`SerdeCompress` and `SerdeDecompress` traits gives `FramedCompressor` and
`FramedDecompressor` methods that store any `Serialize` value or a stream of
rows in a container:

```toml
mopenzl = { version = "0.2", features = ["serde"] }
```

Values are stored column by column: each struct field, sequence element,
enum variant index and `Option` flag gets its own typed input, so a numeric
field of every row is one numeric stream and a string field one string
stream. Rows are grouped into blocks of about `BlockSize` raw bytes, one
resource per block.

```rust
use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress};
use mopenzl::framing::{FramedCompressor, FramedDecompressor};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Level {
    Info,
    Error { code: u16 },
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Event {
    at: u64,
    host: String,
    level: Level,
    tags: Vec<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let events: Vec<Event> = (0..10_000u64)
        .map(|i| Event {
            at: 1_700_000_000 + i,
            host: format!("web-{}", i % 4),
            level: if i % 100 == 0 { Level::Error { code: 500 } } else { Level::Info },
            tags: vec!["http".into(); (i % 3) as usize],
        })
        .collect();

    let mut encoder = FramedCompressor::new(Default::default())?;
    let container = encoder.compress_rows(&events, BlockSize::default())?;
    let mut decoder = FramedDecompressor::new(Default::default())?;
    let decoded: Vec<Event> = decoder.decompress_rows(&container)?;
    assert_eq!(decoded, events);

    // Streaming, one block in memory at a time.
    let mut writer = encoder.rows_writer(Vec::new(), BlockSize::from(64 << 10))?;
    for event in &events {
        writer.write(event)?;
    }
    let streamed = writer.finish()?;
    let mut count = 0;
    for event in decoder.rows_reader::<_, Event>(&streamed[..]) {
        assert_eq!(event?, events[count]);
        count += 1;
    }
    assert_eq!(count, events.len());
    Ok(())
}
```

`compress_value` and `decompress_value` store and read a single value. Each
block stores its schema, with field and variant names, so the format
describes itself like JSON: fields are matched by name (skipped, added and
removed fields behave as with `serde_json`), untagged, internally and
adjacently tagged enums, `#[serde(flatten)]` and `serde_json::Value` work,
and numbers convert only without loss. Maps with string keys are stored
like records, one set of columns per key, so JSON objects compress like
structs. The decoder's `max_output_bytes` also
bounds the rows, struct fields and sequence elements of one container. See the
[columnar serde layout](../architecture/serde.md).

### Number fields and choose codecs

`#[columns]`, placed above the derives, reads `#[column(...)]` on fields.
`id = N` stores the field by number instead of by name: the schema shrinks,
and a renamed field that keeps its number reads the rows written before it.
`codec = "name"` compresses the columns of the field's values with the
compressor's graph of that name: a standard graph, or one registered under
a name. Serial-only graphs such as `zstd` and `lz4` receive numbers as
little-endian bytes and strings as their contents. Other columns, and every
column of a block without codecs, keep the compressor's graph. JSON and other
formats see the type unchanged.

```rust
use mopenzl::framing::serde::{BlockSize, SerdeCompress, SerdeDecompress, columns};
use mopenzl::framing::{FramedCompressor, FramedDecompressor};
use mopenzl::graph::{GraphBuilder, GraphParams, StandardGraph, StandardNode};
use mopenzl::{Compressor, EncoderConfig};
use serde::{Deserialize, Serialize};

#[columns]
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Trade {
    #[column(id = 1, codec = "timestamps")]
    at: u64,
    #[column(id = 2, codec = "zstd")]
    venue: String,
    #[column(id = 3)]
    price: u32,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A named graph: deltas of the timestamps, then field LZ.
    let mut graphs = GraphBuilder::new();
    let deltas = graphs.pipeline(&[StandardNode::DeltaInt.into()], StandardGraph::FieldLz)?;
    graphs.parameterize_graph(deltas, GraphParams::default().with_name("timestamps"))?;
    let graph = graphs.build(StandardGraph::CompressGeneric)?;
    let compressor = Compressor::builder(EncoderConfig::default()).with_graph(graph).build()?;

    let trades: Vec<Trade> = (0..10_000u64)
        .map(|i| Trade {
            at: 1_700_000_000_000 + i * 3,
            venue: ["XNAS", "XNYS", "BATS"][i as usize % 3].into(),
            price: 10_000 + (i % 25) as u32,
        })
        .collect();
    let container = FramedCompressor::from(compressor).compress_rows(&trades, BlockSize::default())?;
    let read: Vec<Trade> = FramedDecompressor::new(Default::default())?.decompress_rows(&container)?;
    assert_eq!(read, trades);
    Ok(())
}
```

A numbered field also accepts the key `"#N"`, which is how the decoder hands
it over, so numbered structs read through untagged and internally tagged
enums, `#[serde(flatten)]` and `serde_json::Value` (where they appear as
`"#N"` keys). A codec the compressor has no graph of, a graph with several
inputs, or one that does not take the column's type fails with
`SerdeError::Codec`. Only named fields take numbers; skipped and flattened
fields cannot be marked. See [field numbers and codecs](../architecture/serde.md#field-numbers-and-codecs).
