# onelib workspace

A Rust workspace for working with the [ONEcode][onecode] file format —
a general-purpose scientific data format by Gene Myers and Richard Durbin,
originally designed for the Vertebrate Genomes Project.

[onecode]: https://github.com/thegenemyers/ONEcode

The workspace contains two crates:

- **[`onelib`](onelib/)** — Rust library implementing the ONEcode format,
  fully cross-compatible with the C reference library.
  ([README](onelib/README.md))
- **[`onetools`](onetools/)** — command-line utilities built on `onelib`:
  viewing, packing, format conversion (FASTA / FASTQ / BAM ↔ ONEcode),
  extraction, and statistics. ([README](onetools/README.md))

## Status

**Early development.** Both crates are published on crates.io but are not
yet recommended for production use. APIs and on-disk conventions may shift
without notice.

## Building

```sh
cargo build                # whole workspace
cargo test --workspace     # all tests
```

## Licence

BSD 3-Clause.
