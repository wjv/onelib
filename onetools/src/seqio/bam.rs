use std::fs::File;
use std::io::Write;

use noodles::bam;
use noodles::bgzf;
use noodles::sam;
use noodles::sam::alignment::io::Write as AlnWrite;
use noodles::sam::alignment::record::Flags;
use noodles::sam::alignment::record_buf::{QualityScores, RecordBuf, Sequence};

use super::{Format, SeqReader, SeqRecord, SeqWriter};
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

/// BAM sequence writer wrapping noodles.
///
/// Writes unmapped BAM records from `SeqRecord` values. Quality scores
/// are converted from Phred+33 ASCII back to raw Phred for BAM encoding.
pub struct BamWriter {
    header: sam::Header,
    inner: bam::io::Writer<bgzf::io::Writer<Box<dyn Write>>>,
}

impl BamWriter {
    pub fn new(output: Box<dyn Write>) -> Result<Self> {
        let header = sam::Header::default();

        // bam::io::Writer::new wraps the inner writer in BGZF internally.
        let mut inner = bam::io::Writer::new(output);
        inner.write_header(&header)?;

        Ok(Self { header, inner })
    }
}

impl SeqWriter for BamWriter {
    fn write_record(&mut self, record: &SeqRecord) -> Result<()> {
        let seq = Sequence::from(record.sequence.as_slice());

        // Convert Phred+33 ASCII back to raw Phred for BAM.
        let qual = match &record.quality {
            Some(q) => q.iter().map(|&b| b.saturating_sub(33)).collect(),
            None => QualityScores::default(),
        };

        let mut builder = RecordBuf::builder()
            .set_flags(Flags::UNMAPPED)
            .set_sequence(seq)
            .set_quality_scores(qual);

        if !record.id.is_empty() {
            builder = builder.set_name(record.id.as_str());
        }

        let rec = builder.build();
        self.inner.write_alignment_record(&self.header, &rec)?;

        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        AlnWrite::finish(&mut self.inner, &self.header)?;
        Ok(())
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
