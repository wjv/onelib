# onelib

A Rust implementation of the [ONEcode][onecode] file format by Gene Myers
and Richard Durbin.

[onecode]: https://github.com/thegenemyers/ONEcode

ONEcode is a general-purpose scientific data format supporting dual
ASCII/binary representation, per-field compression (2-bit DNA, Huffman
strings, delta-encoded integer lists), built-in indexing, and self-describing
schemas. It was originally designed for the Vertebrate Genomes Project.

## Status

**Early release — not yet intended for production use.** The API may change
without notice.

Feature-complete for single-threaded read/write of ASCII and binary ONEcode
files, fully cross-compatible with the C reference library in both
directions.

## Install

```toml
[dependencies]
onelib = "0.3"
```

Requires a recent stable Rust toolchain (2024 edition). Minimal dependency
footprint: `thiserror` for error types and `tracing` for logging — no
`anyhow`, no `serde`, no `byteorder`.

## Usage

```rust
use std::io::Cursor;
use onelib::reader::OneReader;
use onelib::schema::Schema;
use onelib::writer::OneWriter;

// Define a schema.
let schema = Schema::from_text("P 3 seq\nO S 1 3 DNA\nD I 1 6 STRING\n")
    .expect("valid schema");
let entry = &schema.entries[0];

// Write a binary ONEcode file.
let mut buf = Cursor::new(Vec::new());
let mut writer = OneWriter::new(&mut buf, entry, None, true).unwrap();
writer.write_dna_line(b'S', "acgtacgt").unwrap();
writer.write_string_line(b'I', "seq1").unwrap();
writer.close().unwrap();

// Read it back.
buf.set_position(0);
let mut reader = OneReader::open(buf, None, None).unwrap();
assert!(reader.is_binary());

let line = reader.read_line().unwrap();
assert_eq!(line, Some(b'S'));
assert_eq!(reader.dna_chars(), "acgtacgt");
```

## What's included

- `OneReader<R: Read + Seek>` — reads ASCII or binary ONEcode files,
  auto-detecting format.
- `OneWriter<W: Write + Seek>` — writes either format from the same API.
- `Schema` parsing and writing.
- Compression codecs: LTF integer encoding, 2-bit DNA, length-limited
  Huffman, INT_LIST delta encoding — all bit-compatible with the C library.
- Provenance and reference tracking via the prolog.

## What's deferred

- Threading (`nthreads`-style parallel read/write).
- Lazy decompression of list data.
- `noodles` trait integration for bioinformatics formats.

See [`FUTURE.md`](../.claude/FUTURE.md) for design notes on possible future
directions, including data-section compression.

## Companion CLI

The [`onetools`][onetools] crate in this workspace provides command-line
utilities built on `onelib`: viewing, packing, format conversion (FASTA /
FASTQ / BAM ↔ ONEcode), extraction, and statistics.

[onetools]: https://crates.io/crates/onetools

## Licence

BSD 3-Clause.
