use std::io::{BufRead, Write};

use noodles::fastq;

use super::{Format, SeqReader, SeqRecord, SeqWriter};
use crate::error::Result;

/// FASTQ sequence reader wrapping noodles.
pub struct FastqReader<R> {
    inner: fastq::io::Reader<R>,
}

impl<R: BufRead> FastqReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            inner: fastq::io::Reader::new(reader),
        }
    }
}

impl<R: BufRead> SeqReader for FastqReader<R> {
    fn next_record(&mut self) -> Result<Option<SeqRecord>> {
        let mut record = fastq::Record::default();
        match self.inner.read_record(&mut record) {
            Ok(0) => Ok(None),
            Ok(_) => {
                let id = String::from_utf8_lossy(record.name()).to_string();
                let sequence = record.sequence().to_ascii_uppercase();
                let quality = Some(record.quality_scores().to_vec());
                Ok(Some(SeqRecord {
                    id,
                    sequence,
                    quality,
                }))
            }
            Err(e) => Err(e.into()),
        }
    }

    fn format(&self) -> Format {
        Format::Fastq
    }
}

/// FASTQ sequence writer wrapping noodles.
pub struct FastqWriter<W> {
    inner: fastq::io::Writer<W>,
}

impl<W: Write> FastqWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: fastq::io::Writer::new(writer),
        }
    }
}

impl<W: Write> SeqWriter for FastqWriter<W> {
    fn write_record(&mut self, record: &SeqRecord) -> Result<()> {
        // Default quality: Phred 30 (ASCII '?') if not present.
        let default_qual;
        let quality = match &record.quality {
            Some(q) => q.as_slice(),
            None => {
                default_qual = vec![b'?' ; record.sequence.len()];
                &default_qual
            }
        };
        let definition =
            fastq::record::Definition::new(record.id.as_str(), "");
        let fq_record = fastq::Record::new(
            definition,
            record.sequence.clone(),
            quality.to_vec(),
        );
        self.inner.write_record(&fq_record)?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.inner.get_mut().flush()?;
        Ok(())
    }
}
