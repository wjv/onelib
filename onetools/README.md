# onetools

Command-line tools for the [ONEcode][onecode] file format.

[onecode]: https://github.com/thegenemyers/ONEcode

> **Status:** early development. Interfaces and on-disk formats may shift
> without notice. Not yet recommended for production use.

## Install

```sh
cargo install onetools
```

Requires a recent stable Rust toolchain (2024 edition).

## Subcommands

| Command   | Purpose                                                          |
|-----------|------------------------------------------------------------------|
| `check`   | Validate a ONEcode file and verify its header counts.            |
| `convert` | Convert between sequence formats (FASTA, FASTQ, BAM ↔ ONEcode).  |
| `extract` | Extract sequences by ID or position, with sub-range support.     |
| `pack`    | Write a binary ONEcode file from ASCII or binary input.          |
| `stat`    | Compute sequence statistics (lengths, base composition, N50, …). |
| `view`    | Display a ONEcode file as human-readable ASCII on stdout.        |

Use `onetools <subcommand> --help` for full options.

## Conventions

- ONEcode files use the single extension `.one`, regardless of schema.
- `convert` always writes binary ONEcode; `view` is for human inspection
  (stdout only).
- Output format for `convert` and `extract` is inferred from the output
  file's extension; explicit flags (`--fa`, `--fq`, `--bam`, `--one`)
  override.
- Colour output and verbosity are controlled by `--colour {always,auto,never}`
  and `-v`/`-q` respectively.

## Sequence formats

FASTA, FASTQ, and BAM are handled via the [`noodles`][noodles] crate.
Gzipped FASTA and FASTQ are supported transparently. BAM writing produces
unmapped records with an empty header — suitable as an intermediate but
not a substitute for an aligner's output.

[noodles]: https://crates.io/crates/noodles

## Relationship to onelib

`onetools` is built on [`onelib`][onelib], the Rust ONEcode library in this
workspace. `onetools --version` reports both versions.

[onelib]: https://crates.io/crates/onelib

## Licence

BSD 3-Clause.
