use std::io::{Read, Seek, Write};

use onelib::reader::OneReader;
use onelib::schema::Schema;
use onelib::types::Provenance;
use onelib::writer::OneWriter;

use super::{Format, SeqReader, SeqRecord, SeqWriter};
use crate::error::Result;

/// ONEcode schema text for sequence files.
const SEQ_SCHEMA: &str = "\
P 3 seq
O S 1 3 DNA          sequence
D I 1 6 STRING       identifier
D Q 1 6 STRING       quality
";

/// Parse the sequence schema and return the entry for "seq".
pub fn seq_schema() -> Schema {
    Schema::from_text(SEQ_SCHEMA).expect("built-in seq schema must parse")
}

/// ONEcode sequence reader.
pub struct OneCodeReader<R: Read + Seek> {
    inner: OneReader<R>,
    /// Pending sequence data from a lookahead S line.
    pending_seq: Option<Vec<u8>>,
}

impl<R: Read + Seek> OneCodeReader<R> {
    pub fn new(reader: R) -> Result<Self> {
        let schema = seq_schema();
        let inner = OneReader::open(reader, Some(&schema), None)?;
        Ok(Self {
            inner,
            pending_seq: None,
        })
    }
}

impl<R: Read + Seek> SeqReader for OneCodeReader<R> {
    fn next_record(&mut self) -> Result<Option<SeqRecord>> {
        let mut id = String::new();
        let mut quality: Option<Vec<u8>> = None;

        // Use a pending sequence from the previous call's lookahead, if any.
        let sequence = match self.pending_seq.take() {
            Some(seq) => seq,
            None => {
                // Read until we find the first S line.
                loop {
                    match self.inner.read_line()? {
                        None => return Ok(None),
                        Some(b'S') => break self.inner.list_bytes().to_vec(),
                        Some(_) => continue,
                    }
                }
            }
        };

        // Read data lines (I, Q) until the next S line or end of file.
        loop {
            match self.inner.read_line()? {
                None => break,
                Some(b'S') => {
                    // We've hit the next object. Save its sequence for the
                    // next call and return the current record.
                    self.pending_seq = Some(self.inner.list_bytes().to_vec());
                    break;
                }
                Some(b'I') => {
                    let bytes = self.inner.list_bytes();
                    id = String::from_utf8_lossy(bytes).to_string();
                }
                Some(b'Q') => {
                    quality = Some(self.inner.list_bytes().to_vec());
                }
                Some(_) => {}
            }
        }

        Ok(Some(SeqRecord {
            id,
            sequence,
            quality,
        }))
    }

    fn format(&self) -> Format {
        Format::OneCode
    }
}

/// ONEcode sequence writer.
pub struct OneCodeWriter<W: Write + Seek> {
    inner: Option<OneWriter<W>>,
}

impl<W: Write + Seek> OneCodeWriter<W> {
    pub fn new(writer: W, binary: bool, provenance: Option<Provenance>) -> Result<Self> {
        let schema = seq_schema();
        let entry = schema
            .entries
            .first()
            .expect("built-in seq schema must have an entry");

        // TODO: OneWriter::new() writes the prolog eagerly, so provenance
        // added afterwards won't appear.  For now, provenance is only
        // supported via from_reader_with_provenance.  Once deferred prolog
        // writing lands in onelib, we can use add_provenance() here.
        let _ = provenance;

        let inner = OneWriter::new(writer, entry, None, binary)?;
        Ok(Self {
            inner: Some(inner),
        })
    }
}

impl<W: Write + Seek> SeqWriter for OneCodeWriter<W> {
    fn write_record(&mut self, record: &SeqRecord) -> Result<()> {
        let writer = self.inner.as_mut().expect("writer already closed");

        // Write the S (sequence) line.
        writer.write_line(b'S', Some(&record.sequence))?;

        // Write the I (identifier) line if non-empty.
        if !record.id.is_empty() {
            writer.write_line(b'I', Some(record.id.as_bytes()))?;
        }

        // Write the Q (quality) line if present.
        if let Some(quality) = &record.quality {
            writer.write_line(b'Q', Some(quality))?;
        }

        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(writer) = self.inner.take() {
            writer.close()?;
        }
        Ok(())
    }
}
