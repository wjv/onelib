use std::io::{Cursor, Write};
use std::path::PathBuf;

use clap::Args;
use tracing::info;

use crate::error::{OnetoolsError, Result};
use crate::provenance::make_provenance;
use crate::seqio::{self, Format, SeqWriter};
use crate::seqio::onecode::OneCodeWriter;

/// Convert between sequence file formats.
///
/// Reads one or more sequence files (FASTA, FASTQ, BAM, or ONEcode) and
/// writes a single output stream in the chosen format. Always writes
/// binary when the output format is ONEcode — use `view` to inspect a
/// file as ASCII.
///
/// The output format is inferred from the output file's extension. An
/// explicit `--fa` / `--fq` / `--bam` / `--one` flag overrides
/// inference, and is required when output is stdout.
#[derive(Debug, Args)]
pub struct ConvertArgs {
    /// Input file(s).
    #[arg(required = true)]
    pub files: Vec<PathBuf>,

    #[command(flatten)]
    pub codec: crate::cli::CodecArgs,

    /// Output file (default: stdout).
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,

    /// Output as FASTA.
    #[arg(long = "fa", group = "out_format")]
    pub fasta: bool,

    /// Output as FASTQ.
    #[arg(long = "fq", group = "out_format")]
    pub fastq: bool,

    /// Output as BAM (unmapped).
    #[arg(long = "bam", group = "out_format")]
    pub bam: bool,

    /// Output as ONEcode.
    ///
    /// Always writes binary ONEcode. To inspect a file as ASCII, use
    /// the `view` subcommand instead.
    #[arg(long = "one", group = "out_format")]
    pub onecode: bool,

}

pub fn run(args: &ConvertArgs, _use_colour: bool) -> Result<()> {
    let out_format = seqio::resolve_output_format(
        args.fasta,
        args.fastq,
        args.bam,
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
            let mut out = seqio::open_bam_writer(args.output.as_deref())?;
            for input in &args.files {
                stream_records(input, out.as_mut(), &mut count, &mut total_bases)?;
            }
            out.finish()?;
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
/// Stdout output buffers the entire file in memory since ONEcode requires
/// a seekable writer. This is fine for moderate-sized files but will not
/// scale to very large datasets.
fn convert_to_onecode(
    args: &ConvertArgs,
    prov: onelib::types::Provenance,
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
        let mut out = OneCodeWriter::new(writer, true, Some(prov), args.codec.to_options())?;
        for input in &args.files {
            stream_records(input, &mut out, count, total_bases)?;
        }
        out.close()?;
    } else {
        // Stdout — buffer in a Cursor, then flush to stdout.
        let cursor = Cursor::new(Vec::new());
        let mut out = OneCodeWriter::new(cursor, true, Some(prov), args.codec.to_options())?;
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
            Format::Bam => " --bam",
        },
        args.output
            .as_ref()
            .map(|p| format!(" -o {}", p.display()))
            .unwrap_or_default(),
    )
}
