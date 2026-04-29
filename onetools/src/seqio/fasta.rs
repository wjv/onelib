use std::io::{BufRead, Write};

use noodles::fasta;

use super::{Format, SeqReader, SeqRecord, SeqWriter};
use crate::error::Result;

/// FASTA sequence reader wrapping noodles.
pub struct FastaReader<R> {
    inner: fasta::io::Reader<R>,
}

impl<R: BufRead> FastaReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            inner: fasta::io::Reader::new(reader),
        }
    }
}

impl<R: BufRead> SeqReader for FastaReader<R> {
    fn next_record(&mut self) -> Result<Option<SeqRecord>> {
        let mut def_buf = String::new();
        match self.inner.read_definition(&mut def_buf) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(e) => return Err(e.into()),
        }

        // Parse the definition line to extract the name.
        let id = def_buf
            .trim_start_matches('>')
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();

        let mut sequence = Vec::new();
        self.inner.read_sequence(&mut sequence)?;
        sequence.make_ascii_uppercase();

        Ok(Some(SeqRecord {
            id,
            sequence,
            quality: None,
        }))
    }

    fn format(&self) -> Format {
        Format::Fasta
    }
}

/// FASTA sequence writer wrapping noodles.
pub struct FastaWriter<W> {
    inner: fasta::io::Writer<W>,
}

impl<W: Write> FastaWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            inner: fasta::io::Writer::new(writer),
        }
    }
}

impl<W: Write> SeqWriter for FastaWriter<W> {
    fn write_record(&mut self, record: &SeqRecord) -> Result<()> {
        let definition =
            fasta::record::Definition::new(record.id.as_str(), None::<bstr::BString>);
        let sequence = fasta::record::Sequence::from(record.sequence.clone());
        let fasta_record = fasta::Record::new(definition, sequence);
        self.inner.write_record(&fasta_record)?;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.inner.get_mut().flush()?;
        Ok(())
    }
}
