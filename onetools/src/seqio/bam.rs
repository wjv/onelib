use std::fs::File;

use noodles::bam;
use noodles::bgzf;

use super::{Format, SeqReader, SeqRecord};
use crate::error::Result;

/// BAM sequence reader wrapping noodles.
pub struct BamReader {
    inner: bam::io::Reader<bgzf::io::reader::Reader<File>>,
}

impl BamReader {
    pub fn new(file: File) -> Result<Self> {
        let mut inner = bam::io::Reader::new(file);
        // Read and discard the header (required before reading records).
        let _ = inner.read_header()?;
        Ok(Self { inner })
    }
}

impl SeqReader for BamReader {
    fn next_record(&mut self) -> Result<Option<SeqRecord>> {
        let mut record = bam::Record::default();

        loop {
            match self.inner.read_record(&mut record) {
                Ok(0) => return Ok(None),
                Ok(_) => {}
                Err(e) => return Err(e.into()),
            }

            // Skip secondary and supplementary alignments.
            let flags = record.flags();
            if flags.is_secondary() || flags.is_supplementary() {
                continue;
            }

            let id = record
                .name()
                .map(|n| String::from_utf8_lossy(n.as_ref()).to_string())
                .unwrap_or_default();

            let mut sequence: Vec<u8> = record.sequence().iter().collect();

            // BAM quality scores are raw Phred; convert to Phred+33 ASCII.
            let qual_scores = record.quality_scores();
            let qual_bytes: &[u8] = qual_scores.as_ref();
            let mut quality: Option<Vec<u8>> = if qual_bytes.iter().all(|&q| q == 0xff) {
                None
            } else {
                Some(qual_bytes.iter().map(|&q| q + 33).collect())
            };

            // If the read is reverse complemented in the BAM, un-reverse it
            // so we store the original forward sequence.
            if flags.is_reverse_complemented() {
                revcomp_in_place(&mut sequence);
                if let Some(ref mut q) = quality {
                    q.reverse();
                }
            }

            return Ok(Some(SeqRecord {
                id,
                sequence,
                quality,
            }));
        }
    }

    fn format(&self) -> Format {
        Format::Bam
    }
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
