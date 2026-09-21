use std::path::PathBuf;

use clap::Args;

use crate::colour::ColourHelper;
use crate::error::Result;
use crate::seqio;

/// Compute sequence statistics.
///
/// Reports counts, total bases, and length statistics (min, max, mean,
/// N50) for one or more input sequence files. Optional flags add more
/// detailed breakdowns: per-base composition, quality histograms,
/// length distributions, and per-entry listings.
#[derive(Debug, Args)]
pub struct StatArgs {
    /// Input file(s).
    #[arg(required = true)]
    pub files: Vec<PathBuf>,

    /// Show per-base counts (A/C/G/T/N/other).
    #[arg(short = 'b', long = "bases")]
    pub bases: bool,

    /// Show quality score histogram.
    ///
    /// Tallies Phred-quality bytes across all entries. Has no effect
    /// for inputs without per-base quality (e.g. FASTA).
    #[arg(short = 'Q', long = "quality")]
    pub quality: bool,

    /// Show length distribution (quadratic bins).
    #[arg(short = 'l', long = "lengths")]
    pub lengths: bool,

    /// Show per-entry listing (ID, length).
    #[arg(short = 'e', long = "entries")]
    pub entries: bool,
}

pub fn run(args: &StatArgs, use_colour: bool) -> Result<()> {
    for path in &args.files {
        stat_file(path, args, use_colour)?;
    }
    Ok(())
}

fn stat_file(
    path: &std::path::Path,
    args: &StatArgs,
    use_colour: bool,
) -> Result<()> {
    let mut reader = seqio::open_reader(path)?;
    let format = reader.format();
    let c = ColourHelper::new(use_colour);

    let mut count: u64 = 0;
    let mut total_bases: u64 = 0;
    let mut min_len: u64 = u64::MAX;
    let mut max_len: u64 = 0;
    let mut lengths: Vec<u64> = Vec::new();

    // Per-base counts (indexed by ASCII byte value).
    let mut base_counts = [0u64; 256];

    // Quality score counts (indexed by raw byte value, Phred+33).
    let mut qual_counts = [0u64; 256];
    let mut has_quality = false;

    // Length distribution bins: bin index = floor(10 * sqrt(len)).
    let mut len_bin_counts: Vec<u64> = Vec::new();
    let mut len_bin_sums: Vec<u64> = Vec::new();

    while let Some(record) = reader.next_record()? {
        let len = record.sequence.len() as u64;
        count += 1;
        total_bases += len;

        if len < min_len {
            min_len = len;
        }
        if len > max_len {
            max_len = len;
        }

        if args.entries {
            println!("{}\t{len}", record.id);
        }

        if args.bases {
            for &b in &record.sequence {
                base_counts[b as usize] += 1;
            }
        }

        if args.quality {
            if let Some(ref qual) = record.quality {
                has_quality = true;
                for &q in qual {
                    qual_counts[q as usize] += 1;
                }
            }
        }

        if args.lengths {
            let bin = (10.0 * (len as f64).sqrt()) as usize;
            if bin >= len_bin_counts.len() {
                len_bin_counts.resize(bin + 1, 0);
                len_bin_sums.resize(bin + 1, 0);
            }
            len_bin_counts[bin] += 1;
            len_bin_sums[bin] += len;
        }

        // Always collect lengths for N50 computation.
        lengths.push(len);
    }

    // In -e mode, just print entries and exit.
    if args.entries {
        return Ok(());
    }

    if count == 0 {
        eprintln!("{}: no sequences", path.display());
        return Ok(());
    }

    if min_len == u64::MAX {
        min_len = 0;
    }

    // Summary line.
    let avg = total_bases as f64 / count as f64;
    eprintln!(
        "{}  format: {}  sequences: {}  total: {} bases  avg: {:.1}  min: {}  max: {}  N50: {}",
        c.path(&path.display().to_string()),
        c.value(format.name()),
        c.value(&count.to_string()),
        c.value(&total_bases.to_string()),
        avg,
        min_len,
        max_len,
        c.value(&compute_n50(&mut lengths, total_bases).to_string()),
    );

    // Base composition.
    if args.bases {
        eprintln!("  {}", c.label("bases"));
        for &b in b"ACGTNacgtn" {
            let n = base_counts[b as usize];
            if n > 0 {
                let pct = n as f64 * 100.0 / total_bases as f64;
                eprintln!(
                    "    {}  {:>12}  {:5.1}%",
                    (b as char).to_ascii_uppercase(),
                    n,
                    pct,
                );
            }
        }
        // Report any other bytes.
        for i in 0..256u16 {
            let b = i as u8;
            if base_counts[b as usize] > 0
                && !b"ACGTNacgtn".contains(&b)
            {
                let n = base_counts[b as usize];
                let pct = n as f64 * 100.0 / total_bases as f64;
                if b.is_ascii_graphic() {
                    eprintln!("    {}  {:>12}  {:5.1}%", b as char, n, pct);
                } else {
                    eprintln!("    0x{b:02x}  {:>12}  {:5.1}%", n, pct);
                }
            }
        }
    }

    // Quality histogram.
    if args.quality && has_quality {
        eprintln!("  {}", c.label("quality scores"));
        let mut cumulative: u64 = 0;
        for i in 0..256usize {
            if qual_counts[i] > 0 {
                cumulative += qual_counts[i];
                let phred = i as i32 - 33;
                let pct = qual_counts[i] as f64 * 100.0 / total_bases as f64;
                let cum_pct = cumulative as f64 * 100.0 / total_bases as f64;
                eprintln!(
                    "    Q{phred:<3}  {:>12}  {:5.1}%  {:5.1}% cumulative",
                    qual_counts[i], pct, cum_pct,
                );
            }
        }
    }

    // Length distribution.
    if args.lengths && min_len < max_len {
        let n50 = compute_approx_n50_from_bins(&len_bin_sums, total_bases);
        eprintln!(
            "  {} (approximate N50 from bins: {})",
            c.label("length distribution"),
            n50,
        );

        let max_bin = len_bin_counts.len();
        let num_rows = 20;
        let d = max_bin / num_rows;
        let d = if d == 0 { 1 } else { d };

        let mut accumulated = 0u64;
        for (i, &cnt) in len_bin_counts.iter().enumerate() {
            accumulated += cnt;
            if accumulated > 0 && (max_bin - 1 - i) % d == 0 {
                let bin_len = (i as u64 * i as u64) / 100;
                eprintln!("    {:>10}  {:>10}", bin_len, accumulated);
                accumulated = 0;
            }
        }
        // Flush any remaining.
        if accumulated > 0 {
            let i = max_bin - 1;
            let bin_len = (i as u64 * i as u64) / 100;
            eprintln!("    {:>10}  {:>10}", bin_len, accumulated);
        }
    }

    Ok(())
}

/// Compute N50 from a sorted list of lengths.
fn compute_n50(lengths: &mut [u64], total: u64) -> u64 {
    if lengths.is_empty() {
        return 0;
    }
    lengths.sort_unstable_by(|a, b| b.cmp(a)); // descending
    let half = total / 2;
    let mut cumulative: u64 = 0;
    for &len in lengths.iter() {
        cumulative += len;
        if cumulative >= half {
            return len;
        }
    }
    *lengths.last().unwrap()
}

/// Approximate N50 from quadratic length-distribution bins.
fn compute_approx_n50_from_bins(bin_sums: &[u64], total: u64) -> u64 {
    let half = total / 2;
    let mut cumulative: u64 = 0;
    for (i, &sum) in bin_sums.iter().enumerate() {
        cumulative += sum;
        if cumulative >= half {
            return (i as u64 * (i as u64 + 1)) / 100;
        }
    }
    0
}
