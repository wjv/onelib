use std::io::{Read, Seek, Write};

use onelib::reader::OneReader;
use onelib::schema::Schema;
use onelib::types::Provenance;
use onelib::writer::OneWriter;

use super::{Format, SeqReader, SeqRecord, SeqWriter};
use crate::error::Result;

/// ONEcode schema text for sequence files.
/// The `N` line spelling matches the C reference exactly
/// (`SEQUENCE_UTILITIES/seqconvert.c`); the files stop being mutually
/// readable otherwise. Fields are `(start, character, run length)`, one
/// record per run of identical bases that 2-bit packing cannot encode.
const SEQ_SCHEMA: &str = "\
P 3 seq
O S 1 3 DNA          sequence
D I 1 6 STRING       identifier
D Q 1 6 STRING       quality
D N 3 3 INT 4 CHAR 3 INT  non-acgt base: pos (0-indexed), base, number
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
        let mut exceptions: Vec<(usize, u8, usize)> = Vec::new();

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
                Some(b'N') => {
                    // Restore what 2-bit packing discarded. The correction
                    // arrives after the sequence it corrects, which is why
                    // it is applied here rather than in the reader: this
                    // loop already holds the record open until the next
                    // object starts.
                    exceptions.push((
                        self.inner.int_field(0) as usize,
                        self.inner.char_field(1),
                        self.inner.int_field(2) as usize,
                    ));
                }
                Some(_) => {}
            }
        }

        let mut sequence = sequence;
        for (start, base, len) in exceptions {
            let end = (start + len).min(sequence.len());
            if start < sequence.len() {
                sequence[start..end].fill(base);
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
    pub fn new(
        writer: W,
        binary: bool,
        provenance: Option<Provenance>,
        codec: onelib::writer::CodecOptions,
    ) -> Result<Self> {
        let schema = seq_schema();
        let entry = schema
            .entries
            .first()
            .expect("built-in seq schema must have an entry");

        // We record non-ACGT bases on N-lines ourselves, so the writer's
        // refusal to pack them is not wanted here.
        let codec = onelib::writer::CodecOptions {
            dna_exceptions: true,
            ..codec
        };
        let mut inner = OneWriter::new(writer, entry, None, binary)?
            .with_codec_options(codec);
        if let Some(prov) = provenance {
            inner.add_provenance(prov)?;
        }
        Ok(Self {
            inner: Some(inner),
        })
    }

    /// Write a record to the ONEcode output.
    pub fn write_seq_record(&mut self, record: &SeqRecord) -> Result<()> {
        let writer = self.inner.as_mut().expect("writer already closed");

        writer.write_line(b'S', Some(&record.sequence))?;

        if !record.id.is_empty() {
            writer.write_line(b'I', Some(record.id.as_bytes()))?;
        }

        if let Some(quality) = &record.quality {
            writer.write_line(b'Q', Some(quality))?;
        }

        // Record what 2-bit packing cannot carry. Emitted after S (and Q)
        // to match the C reference's ordering.
        for (start, base, len) in onelib::codec::dna::non_acgt_runs(&record.sequence) {
            writer.set_int(0, start as i64);
            writer.set_char(1, base);
            writer.set_int(2, len as i64);
            writer.write_line(b'N', None)?;
        }

        Ok(())
    }

    /// Close the writer and return the underlying output.
    pub fn close(mut self) -> Result<W> {
        if let Some(writer) = self.inner.take() {
            Ok(writer.close()?)
        } else {
            panic!("writer already closed");
        }
    }
}

impl<W: Write + Seek> SeqWriter for OneCodeWriter<W> {
    fn write_record(&mut self, record: &SeqRecord) -> Result<()> {
        self.write_seq_record(record)
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(writer) = self.inner.take() {
            writer.close()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Round-trip records with 2-bit packing on, which is lossless only
    /// because the non-ACGT bases are recorded on N-lines.
    ///
    /// The `NR` and `NNRR` cases are the ones the C reference loses
    /// (upstream issue U2): its writer steps over a non-ACGT byte that
    /// immediately follows a *different* non-ACGT run, so `ACGTNRACGT`
    /// comes back from the C tools as `acgtNaacgt`. These assertions are
    /// here so we notice if we ever regress into the same behaviour —
    /// detection is covered in `codec::dna`, this covers emission and
    /// application.
    #[test]
    fn non_acgt_survives_2bit_packing() {
        const CASES: &[&str] = &[
            "ACGTACGT",     // no exceptions at all
            "ACGTNNNACGT",  // a plain run
            "ACGTNRACGT",   // U2: distinct codes, adjacent
            "ACGTNNRRACGT", // U2: distinct runs, adjacent
            "ACGTNRY",      // three distinct, running to the end
            "NRY",          // every base an exception
            "NNNN",         // nothing but one run
            "ACGTN",        // exception at the very end
            "NACGT",        // exception at the very start
        ];

        let records: Vec<SeqRecord> = CASES
            .iter()
            .enumerate()
            .map(|(i, s)| SeqRecord {
                id: format!("read{i}"),
                sequence: s.as_bytes().to_vec(),
                quality: Some(vec![b'I'; s.len()]),
            })
            .collect();

        let mut w = OneCodeWriter::new(
            Cursor::new(Vec::new()),
            true,
            None,
            onelib::writer::CodecOptions::default(),
        )
        .unwrap();
        for r in &records {
            w.write_seq_record(r).unwrap();
        }
        let buf = w.close().unwrap().into_inner();

        let mut r = OneCodeReader::new(Cursor::new(buf)).unwrap();
        for (i, expected) in records.iter().enumerate() {
            let got = r
                .next_record()
                .unwrap()
                .unwrap_or_else(|| panic!("record {i} missing"));

            // Case is not recoverable through 2-bit packing: it is not an
            // exception, so nothing records it. Everything else must match.
            assert_eq!(
                String::from_utf8_lossy(&got.sequence).to_uppercase(),
                CASES[i],
                "record {i} ({})",
                CASES[i],
            );
            assert_eq!(got.id, expected.id, "record {i} id");
            assert_eq!(got.quality, expected.quality, "record {i} quality");
        }
        assert!(r.next_record().unwrap().is_none(), "expected end of file");
    }
}
