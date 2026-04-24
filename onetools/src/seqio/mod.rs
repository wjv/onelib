//! Format-agnostic sequence I/O.
//!
//! Provides a unified interface for reading and writing sequence records
//! across FASTA, FASTQ, BAM, and ONEcode formats.

mod bam;
mod fasta;
mod fastq;
pub mod onecode;

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::error::{IoResultExt, OnetoolsError, Result};

/// A sequence record with optional quality scores.
pub struct SeqRecord {
    /// Sequence identifier (no leading `>` or `@`).
    pub id: String,
    /// DNA sequence as uppercase ASCII bytes.
    pub sequence: Vec<u8>,
    /// Quality scores as raw Phred+33 ASCII bytes, if available.
    pub quality: Option<Vec<u8>>,
}

/// Supported sequence formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Fasta,
    FastaGz,
    Fastq,
    FastqGz,
    Bam,
    OneCode,
}

impl Format {
    /// Short name for display.
    pub fn name(self) -> &'static str {
        match self {
            Self::Fasta => "FASTA",
            Self::FastaGz => "FASTA (gzip)",
            Self::Fastq => "FASTQ",
            Self::FastqGz => "FASTQ (gzip)",
            Self::Bam => "BAM",
            Self::OneCode => "ONEcode",
        }
    }
}

/// Trait for reading sequence records.
pub trait SeqReader {
    /// Read the next record. Returns `None` at end of input.
    fn next_record(&mut self) -> Result<Option<SeqRecord>>;

    /// Detected format.
    fn format(&self) -> Format;
}

/// Trait for writing sequence records.
pub trait SeqWriter {
    /// Write a single record.
    fn write_record(&mut self, record: &SeqRecord) -> Result<()>;

    /// Flush and finalise output.
    fn finish(&mut self) -> Result<()>;
}

/// Detect the sequence format of a file by inspecting magic bytes.
///
/// Falls back to extension-based detection if magic bytes are ambiguous.
pub fn detect_format(path: &Path) -> Result<Format> {
    let mut file = File::open(path).with_path(path)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic).with_path(path)?;

    if n == 0 {
        return Err(OnetoolsError::Format(format!(
            "{}: empty file",
            path.display()
        )));
    }

    // Gzip: decompress the first bytes to distinguish FASTA/FASTQ/BAM.
    if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        return detect_gzip_inner(path);
    }

    // ONEcode binary: starts with the byte 0x01 (binary marker).
    if magic[0] == 0x01 {
        return Ok(Format::OneCode);
    }

    // ONEcode ASCII: first line starts with '1 ' (schema version).
    if n >= 2 && magic[0] == b'1' && magic[1] == b' ' {
        return Ok(Format::OneCode);
    }

    // Plain text formats.
    if magic[0] == b'>' {
        return Ok(Format::Fasta);
    }
    if magic[0] == b'@' {
        return Ok(Format::Fastq);
    }

    // Fall back to extension.
    detect_by_extension(path)
}

/// Detect format inside a gzip stream.
fn detect_gzip_inner(path: &Path) -> Result<Format> {
    let file = File::open(path).with_path(path)?;
    let decoder = flate2::read::MultiGzDecoder::new(file);
    let mut reader = BufReader::new(decoder);

    let mut first_bytes = [0u8; 4];
    let n = reader.read(&mut first_bytes).with_path(path)?;

    if n >= 4 && &first_bytes[..4] == b"BAM\x01" {
        return Ok(Format::Bam);
    }
    if n >= 1 && first_bytes[0] == b'>' {
        return Ok(Format::FastaGz);
    }
    if n >= 1 && first_bytes[0] == b'@' {
        return Ok(Format::FastqGz);
    }

    Err(OnetoolsError::Format(format!(
        "{}: cannot determine format inside gzip stream",
        path.display()
    )))
}

/// Guess format from file extension.
pub fn detect_by_extension(path: &Path) -> Result<Format> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();

    if name.ends_with(".fa.gz") || name.ends_with(".fasta.gz") || name.ends_with(".fna.gz") {
        return Ok(Format::FastaGz);
    }
    if name.ends_with(".fq.gz") || name.ends_with(".fastq.gz") {
        return Ok(Format::FastqGz);
    }
    if name.ends_with(".fa") || name.ends_with(".fasta") || name.ends_with(".fna") {
        return Ok(Format::Fasta);
    }
    if name.ends_with(".fq") || name.ends_with(".fastq") {
        return Ok(Format::Fastq);
    }
    if name.ends_with(".bam") {
        return Ok(Format::Bam);
    }
    if name.ends_with(".1seq") || name.ends_with(".one") {
        return Ok(Format::OneCode);
    }

    Err(OnetoolsError::UnsupportedFormat(format!(
        "{}: cannot determine format",
        path.display()
    )))
}

/// Open a sequence reader for the given file, auto-detecting the format.
pub fn open_reader(path: &Path) -> Result<Box<dyn SeqReader>> {
    let format = detect_format(path)?;
    open_reader_with_format(path, format)
}

/// Open a sequence reader for a known format.
pub fn open_reader_with_format(path: &Path, format: Format) -> Result<Box<dyn SeqReader>> {
    match format {
        Format::Fasta => {
            let file = File::open(path).with_path(path)?;
            Ok(Box::new(fasta::FastaReader::new(BufReader::new(file))))
        }
        Format::FastaGz => {
            let file = File::open(path).with_path(path)?;
            let decoder = flate2::read::MultiGzDecoder::new(file);
            Ok(Box::new(fasta::FastaReader::new(BufReader::new(decoder))))
        }
        Format::Fastq => {
            let file = File::open(path).with_path(path)?;
            Ok(Box::new(fastq::FastqReader::new(BufReader::new(file))))
        }
        Format::FastqGz => {
            let file = File::open(path).with_path(path)?;
            let decoder = flate2::read::MultiGzDecoder::new(file);
            Ok(Box::new(fastq::FastqReader::new(BufReader::new(decoder))))
        }
        Format::Bam => {
            let file = File::open(path).with_path(path)?;
            Ok(Box::new(bam::BamReader::new(file)?))
        }
        Format::OneCode => {
            let file = File::open(path).with_path(path)?;
            Ok(Box::new(onecode::OneCodeReader::new(BufReader::new(file))?))
        }
    }
}

/// Determine the output format from explicit flags, or fall back to extension.
pub fn resolve_output_format(
    fa: bool,
    fq: bool,
    bam: bool,
    one: bool,
    output: Option<&Path>,
) -> Result<Format> {
    let count = fa as u8 + fq as u8 + bam as u8 + one as u8;
    if count > 1 {
        return Err(OnetoolsError::Usage(
            "specify at most one of --fa, --fq, --bam, --one".to_string(),
        ));
    }

    if fa {
        return Ok(Format::Fasta);
    }
    if fq {
        return Ok(Format::Fastq);
    }
    if bam {
        return Ok(Format::Bam);
    }
    if one {
        return Ok(Format::OneCode);
    }

    // Infer from output extension.
    if let Some(path) = output {
        return detect_by_extension(path);
    }

    Err(OnetoolsError::Usage(
        "cannot determine output format: specify --fa, --fq, --bam, or --one, \
         or use -o with a recognised extension"
            .to_string(),
    ))
}

/// Open a BAM sequence writer (unmapped records).
pub fn open_bam_writer(path: Option<&Path>) -> Result<Box<dyn SeqWriter>> {
    let writer = open_output_writer(path)?;
    Ok(Box::new(bam::BamWriter::new(writer)?))
}

/// Open a FASTA sequence writer.
pub fn open_fasta_writer(path: Option<&Path>) -> Result<Box<dyn SeqWriter>> {
    let writer = open_output_writer(path)?;
    Ok(Box::new(fasta::FastaWriter::new(writer)))
}

/// Open a FASTQ sequence writer.
pub fn open_fastq_writer(path: Option<&Path>) -> Result<Box<dyn SeqWriter>> {
    let writer = open_output_writer(path)?;
    Ok(Box::new(fastq::FastqWriter::new(writer)))
}

/// Open an output writer — file or stdout.
fn open_output_writer(path: Option<&Path>) -> Result<Box<dyn std::io::Write>> {
    match path {
        Some(p) => {
            let file = File::create(p).with_path(p)?;
            Ok(Box::new(std::io::BufWriter::new(file)))
        }
        None => Ok(Box::new(std::io::BufWriter::new(std::io::stdout().lock()))),
    }
}
