use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::path::PathBuf;

use clap::Args;
use tracing::info;

use crate::error::{OnetoolsError, Result};
use crate::provenance::make_provenance;
use crate::seqio::{self, Format, SeqRecord, SeqWriter};
use crate::seqio::onecode::OneCodeWriter;

/// Extract sequences by ID or position.
///
/// Selects a subset of sequences from a single input file, optionally
/// with sub-ranges and reverse complementing. Selection by ID
/// (`--frag` / `--frag-file`) and by position (`--count` /
/// `--count-file`) may be combined.
///
/// As with `convert`, the output format is inferred from the output
/// file's extension; explicit format flags override and are required
/// when writing to stdout.
#[derive(Debug, Args)]
pub struct ExtractArgs {
    /// Input file.
    pub file: PathBuf,

    /// Fragment to extract by ID: id[:start-end[R]].
    ///
    /// Examples: -f seq1, -f seq1:R, -f seq1:10-20, -f seq1:10-20R
    #[arg(short = 'f', long = "frag", action = clap::ArgAction::Append)]
    pub frags: Vec<String>,

    /// File of fragment specs (one per line, same syntax as -f).
    #[arg(short = 'F', long = "frag-file")]
    pub frag_file: Option<PathBuf>,

    /// Fragment to extract by position (1-based): count[:start-end[R]].
    #[arg(short = 'c', long = "count", action = clap::ArgAction::Append)]
    pub counts: Vec<String>,

    /// File of count-based fragment specs (one per line, same syntax as -c).
    #[arg(short = 'C', long = "count-file")]
    pub count_file: Option<PathBuf>,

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
    #[arg(long = "one", group = "out_format")]
    pub onecode: bool,
}

/// A parsed fragment specification.
#[derive(Debug, Clone)]
struct FragSpec {
    /// Start position (0-based, inclusive).
    start: Option<u64>,
    /// End position (0-based, exclusive). None = to end of sequence.
    end: Option<u64>,
    /// Whether to reverse complement.
    revcomp: bool,
}

pub fn run(args: &ExtractArgs, _use_colour: bool) -> Result<()> {
    // Parse all fragment specs.
    let mut id_frags: HashMap<String, Vec<FragSpec>> = HashMap::new();
    let mut count_frags: HashMap<u64, Vec<FragSpec>> = HashMap::new();

    for spec in &args.frags {
        let (name, frag) = parse_id_spec(spec)?;
        id_frags.entry(name).or_default().push(frag);
    }

    if let Some(path) = &args.frag_file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| OnetoolsError::Io { path: path.clone(), source: e })?;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (name, frag) = parse_id_spec(line)?;
            id_frags.entry(name).or_default().push(frag);
        }
    }

    for spec in &args.counts {
        let (pos, frag) = parse_count_spec(spec)?;
        count_frags.entry(pos).or_default().push(frag);
    }

    if let Some(path) = &args.count_file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| OnetoolsError::Io { path: path.clone(), source: e })?;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (pos, frag) = parse_count_spec(line)?;
            count_frags.entry(pos).or_default().push(frag);
        }
    }

    if id_frags.is_empty() && count_frags.is_empty() {
        return Err(OnetoolsError::Usage(
            "no fragments specified: use -f, -F, -c, or -C".to_string(),
        ));
    }

    let out_format = seqio::resolve_output_format(
        args.fasta,
        args.fastq,
        args.bam,
        args.onecode,
        args.output.as_deref(),
    )?;

    let _prov = make_provenance("onetools extract".to_string());

    // Stream through the input, extracting matching records.
    let mut reader = seqio::open_reader(&args.file)?;
    let mut extracted: u64 = 0;
    let mut position: u64 = 0;

    match out_format {
        Format::OneCode => {
            extract_to_onecode(
                reader.as_mut(),
                args,
                &id_frags,
                &count_frags,
                &mut extracted,
                &mut position,
            )?;
        }
        _ => {
            let mut writer = match out_format {
                Format::Fasta | Format::FastaGz => {
                    seqio::open_fasta_writer(args.output.as_deref())?
                }
                Format::Fastq | Format::FastqGz => {
                    seqio::open_fastq_writer(args.output.as_deref())?
                }
                Format::Bam => seqio::open_bam_writer(args.output.as_deref())?,
                Format::OneCode => unreachable!(),
            };
            extract_records(
                reader.as_mut(),
                writer.as_mut(),
                &id_frags,
                &count_frags,
                &mut extracted,
                &mut position,
            )?;
            writer.finish()?;
        }
    }

    info!("extracted {extracted} fragments from {} sequences", position);

    Ok(())
}

fn extract_records(
    reader: &mut dyn seqio::SeqReader,
    writer: &mut dyn SeqWriter,
    id_frags: &HashMap<String, Vec<FragSpec>>,
    count_frags: &HashMap<u64, Vec<FragSpec>>,
    extracted: &mut u64,
    position: &mut u64,
) -> Result<()> {
    while let Some(record) = reader.next_record()? {
        *position += 1;

        // Check count-based fragments.
        if let Some(frags) = count_frags.get(position) {
            for frag in frags {
                let out = apply_frag(&record, frag)?;
                writer.write_record(&out)?;
                *extracted += 1;
            }
        }

        // Check ID-based fragments.
        if let Some(frags) = id_frags.get(&record.id) {
            for frag in frags {
                let out = apply_frag(&record, frag)?;
                writer.write_record(&out)?;
                *extracted += 1;
            }
        }
    }
    Ok(())
}

fn extract_to_onecode(
    reader: &mut (dyn seqio::SeqReader + '_),
    args: &ExtractArgs,
    id_frags: &HashMap<String, Vec<FragSpec>>,
    count_frags: &HashMap<u64, Vec<FragSpec>>,
    extracted: &mut u64,
    position: &mut u64,
) -> Result<()> {
    if let Some(path) = &args.output {
        let file = std::fs::File::create(path)
            .map_err(|e| OnetoolsError::Io { path: path.clone(), source: e })?;
        let writer = std::io::BufWriter::new(file);
        let mut out = OneCodeWriter::new(writer, false, None, Default::default())?;
        extract_records(reader, &mut out, id_frags, count_frags, extracted, position)?;
        out.close()?;
    } else {
        let cursor = Cursor::new(Vec::new());
        let mut out = OneCodeWriter::new(cursor, false, None, Default::default())?;
        extract_records(reader, &mut out, id_frags, count_frags, extracted, position)?;
        let cursor = out.close()?;
        std::io::stdout().write_all(cursor.get_ref())?;
    }
    Ok(())
}

/// Apply a fragment spec to a record, returning a new record with the
/// extracted (and possibly reverse-complemented) subsequence.
fn apply_frag(record: &SeqRecord, frag: &FragSpec) -> Result<SeqRecord> {
    let seq_len = record.sequence.len() as u64;
    let start = frag.start.unwrap_or(0);
    let end = frag.end.unwrap_or(seq_len);

    if start > seq_len || end > seq_len {
        return Err(OnetoolsError::Format(format!(
            "{}: range {start}-{end} exceeds sequence length {seq_len}",
            record.id,
        )));
    }
    if start > end {
        return Err(OnetoolsError::Format(format!(
            "{}: start {start} > end {end}",
            record.id,
        )));
    }

    let mut subsequence = record.sequence[start as usize..end as usize].to_vec();
    let mut quality = record.quality.as_ref().map(|q| q[start as usize..end as usize].to_vec());

    if frag.revcomp {
        revcomp_in_place(&mut subsequence);
        if let Some(ref mut q) = quality {
            q.reverse();
        }
    }

    // Build the output ID with range annotation.
    let id = if frag.start.is_some() || frag.end.is_some() || frag.revcomp {
        format!(
            "{}:{}-{}{}",
            record.id,
            start,
            end,
            if frag.revcomp { "R" } else { "" },
        )
    } else {
        record.id.clone()
    };

    Ok(SeqRecord {
        id,
        sequence: subsequence,
        quality,
    })
}

/// Parse an ID-based fragment spec: `id[:start-end[R]]` or `id[:R]`.
fn parse_id_spec(spec: &str) -> Result<(String, FragSpec)> {
    // Find the first unescaped colon.
    let mut id_end = None;
    let bytes = spec.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2; // skip escaped character
            continue;
        }
        if bytes[i] == b':' {
            id_end = Some(i);
            break;
        }
        i += 1;
    }

    let (raw_id, range_part) = match id_end {
        Some(pos) => (&spec[..pos], Some(&spec[pos + 1..])),
        None => (spec, None),
    };

    // Unescape backslashes in the ID.
    let id = raw_id.replace('\\', "");

    let frag = parse_range(range_part)?;
    Ok((id, frag))
}

/// Parse a count-based fragment spec: `count[:start-end[R]]`.
fn parse_count_spec(spec: &str) -> Result<(u64, FragSpec)> {
    let (num_str, range_part) = match spec.find(':') {
        Some(pos) => (&spec[..pos], Some(&spec[pos + 1..])),
        None => (spec, None),
    };

    let pos: u64 = num_str.parse().map_err(|_| {
        OnetoolsError::Usage(format!("invalid count: {num_str}"))
    })?;

    if pos == 0 {
        return Err(OnetoolsError::Usage(
            "count must be >= 1 (1-based)".to_string(),
        ));
    }

    let frag = parse_range(range_part)?;
    Ok((pos, frag))
}

/// Parse the range portion: `start-end[R]`, `R`, or empty.
fn parse_range(range: Option<&str>) -> Result<FragSpec> {
    let Some(range) = range else {
        return Ok(FragSpec {
            start: None,
            end: None,
            revcomp: false,
        });
    };

    if range.is_empty() {
        return Ok(FragSpec {
            start: None,
            end: None,
            revcomp: false,
        });
    }

    // Just "R" — whole sequence, reverse complemented.
    if range == "R" {
        return Ok(FragSpec {
            start: None,
            end: None,
            revcomp: true,
        });
    }

    let revcomp = range.ends_with('R');
    let range = if revcomp {
        &range[..range.len() - 1]
    } else {
        range
    };

    let parts: Vec<&str> = range.split('-').collect();
    if parts.len() != 2 {
        return Err(OnetoolsError::Usage(format!(
            "invalid range: expected start-end, got {range}"
        )));
    }

    let start: u64 = parts[0].parse().map_err(|_| {
        OnetoolsError::Usage(format!("invalid start: {}", parts[0]))
    })?;

    let end = if parts[1].is_empty() {
        None // open end = to end of sequence
    } else {
        Some(parts[1].parse::<u64>().map_err(|_| {
            OnetoolsError::Usage(format!("invalid end: {}", parts[1]))
        })?)
    };

    Ok(FragSpec {
        start: Some(start),
        end,
        revcomp,
    })
}

/// Reverse complement a DNA sequence in place.
fn revcomp_in_place(seq: &mut [u8]) {
    seq.reverse();
    for b in seq.iter_mut() {
        *b = match *b {
            b'A' => b'T',
            b'T' => b'A',
            b'C' => b'G',
            b'G' => b'C',
            b'a' => b't',
            b't' => b'a',
            b'c' => b'g',
            b'g' => b'c',
            _ => b'N',
        };
    }
}
