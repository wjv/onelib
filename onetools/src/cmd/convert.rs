use std::io::{Cursor, Write};
use std::path::PathBuf;

use clap::Args;
use tracing::info;

use crate::error::{OnetoolsError, Result};
use crate::provenance::make_provenance;
use crate::seqio::{self, Format, SeqWriter};
use crate::seqio::onecode::OneCodeWriter;

/// Convert between sequence file formats.
#[derive(Debug, Args)]
pub struct ConvertArgs {
    /// Input file(s).
    #[arg(required = true)]
    pub files: Vec<PathBuf>,

    /// Output file (default: stdout).
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,

    /// Output as FASTA.
    #[arg(long = "fa", group = "out_format")]
    pub fasta: bool,

    /// Output as FASTQ.
    #[arg(long = "fq", group = "out_format")]
    pub fastq: bool,

    /// Output as ONEcode.
    #[arg(long = "one", group = "out_format")]
    pub onecode: bool,

}

pub fn run(args: &ConvertArgs, _use_colour: bool) -> Result<()> {
    let out_format = seqio::resolve_output_format(
        args.fasta,
        args.fastq,
        args.onecode,
        args.output.as_deref(),
    )?;

    let prov = make_provenance(build_command_string(args, out_format));

    let mut count: u64 = 0;
    let mut total_bases: u64 = 0;

    match out_format {
        Format::OneCode => {
            convert_to_onecode(args, prov, &mut count, &mut total_bases)?;
        }
        Format::Fasta | Format::FastaGz => {
            let mut out = seqio::open_fasta_writer(args.output.as_deref())?;
            for input in &args.files {
                stream_records(input, out.as_mut(), &mut count, &mut total_bases)?;
            }
            out.finish()?;
        }
        Format::Fastq | Format::FastqGz => {
            let mut out = seqio::open_fastq_writer(args.output.as_deref())?;
            for input in &args.files {
                stream_records(input, out.as_mut(), &mut count, &mut total_bases)?;
            }
            out.finish()?;
        }
        Format::Bam => {
            return Err(OnetoolsError::UnsupportedFormat(
                "BAM writing is not supported".to_string(),
            ));
        }
    }

    info!(
        "converted {count} sequences ({total_bases} bases) to {}",
        out_format.name(),
    );

    Ok(())
}

/// Convert input files to ONEcode, handling the seekable-writer requirement.
///
/// Known limitations:
/// - Provenance is not written.  OneWriter::new() writes the prolog
///   eagerly, before we can add provenance records.  Fix: implement
///   deferred prolog writing in onelib.
/// - Header counts are zero.  The prolog (including the `#` / `+` / `%`
///   count lines) is written before any data, so all counts are zero.
///   The C library handles this by seeking back to update counts on
///   close, which our writer also does for binary files but not for
///   ASCII.  Fix: same deferred-prolog change, or add a post-write
///   seek-and-patch for ASCII.
/// - Stdout output buffers the entire file in memory.  ONEcode requires
///   a seekable writer, so stdout output goes through a Cursor.  This
///   is fine for moderate-sized files but will not scale to very large
///   datasets.
fn convert_to_onecode(
    args: &ConvertArgs,
    _prov: onelib::types::Provenance,
    count: &mut u64,
    total_bases: &mut u64,
) -> Result<()> {
    if let Some(path) = &args.output {
        // File output — directly seekable.
        let file = std::fs::File::create(path)
            .map_err(|e| OnetoolsError::Io {
                path: path.clone(),
                source: e,
            })?;
        let writer = std::io::BufWriter::new(file);
        let mut out = OneCodeWriter::new(writer, args.binary, None)?;
        for input in &args.files {
            stream_records(input, &mut out, count, total_bases)?;
        }
        out.close()?;
    } else {
        // Stdout — buffer in a Cursor, then flush to stdout.
        let cursor = Cursor::new(Vec::new());
        let mut out = OneCodeWriter::new(cursor, args.binary, None)?;
        for input in &args.files {
            stream_records(input, &mut out, count, total_bases)?;
        }
        let cursor = out.close()?;
        std::io::stdout().write_all(cursor.get_ref())?;
    }
    Ok(())
}

/// Stream records from a single input file to a writer.
fn stream_records(
    input: &std::path::Path,
    writer: &mut dyn SeqWriter,
    count: &mut u64,
    total_bases: &mut u64,
) -> Result<()> {
    let mut reader = seqio::open_reader(input)?;
    info!("reading {} from {}", reader.format().name(), input.display());

    while let Some(record) = reader.next_record()? {
        *total_bases += record.sequence.len() as u64;
        writer.write_record(&record)?;
        *count += 1;
    }

    Ok(())
}

fn build_command_string(args: &ConvertArgs, out_format: Format) -> String {
    format!(
        "onetools convert{}{}",
        match out_format {
            Format::Fasta | Format::FastaGz => " --fa",
            Format::Fastq | Format::FastqGz => " --fq",
            Format::OneCode => " --one",
            Format::Bam => "",
        },
        args.output
            .as_ref()
            .map(|p| format!(" -o {}", p.display()))
            .unwrap_or_default(),
    )
}
