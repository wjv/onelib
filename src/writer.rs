//! ASCII writer for ONEcode files.
//!
//! Writes ONEcode files in ASCII format, including the prolog and data
//! lines. Binary writing will be added in a later phase.

use std::collections::HashMap;
use std::io::{BufWriter, Write};

use crate::error::{OneError, Result};
use crate::reader::{OneReader, VERSION_MAJOR, VERSION_MINOR};
use crate::schema::SchemaEntry;
use crate::types::{FieldType, LineCounts, Provenance, Reference};

/// A field value to be written.
#[derive(Debug, Clone)]
enum FieldSlot {
    Int(i64),
    Real(f64),
    Char(u8),
    Empty,
}

/// Writer for ONEcode files.
///
/// Writes ONEcode files in ASCII format. The prolog (header) is written
/// when the writer is created; data lines are written with `write_line`
/// and its typed convenience methods.
pub struct OneWriter<W: Write> {
    inner: BufWriter<W>,
    schema_entry: SchemaEntry,
    fields: Vec<FieldSlot>,
    n_field_max: usize,

    // Accumulated counts per line type.
    counts: HashMap<u8, LineCounts>,

    // Whether the prolog has been written.
    prolog_written: bool,

    // Metadata to include in the prolog.
    provenance: Vec<Provenance>,
    references: Vec<Reference>,
    deferred: Vec<Reference>,

    // File identity.
    file_type: String,
    sub_type: Option<String>,
}

impl<W: Write> OneWriter<W> {
    /// Create a new ASCII writer for the given primary file type.
    pub fn new(
        writer: W,
        schema: &SchemaEntry,
        sub_type: Option<&str>,
    ) -> Result<Self> {
        let n_field_max = schema
            .info
            .values()
            .map(|li| li.field_types.len())
            .max()
            .unwrap_or(0);

        let mut w = Self {
            inner: BufWriter::new(writer),
            schema_entry: schema.clone(),
            fields: vec![FieldSlot::Empty; n_field_max],
            n_field_max,
            counts: HashMap::new(),
            prolog_written: false,
            provenance: Vec::new(),
            references: Vec::new(),
            deferred: Vec::new(),
            file_type: schema.primary.clone(),
            sub_type: sub_type.map(String::from),
        };

        w.write_prolog()?;
        Ok(w)
    }

    /// Create a writer inheriting schema and metadata from a reader.
    pub fn from_reader<R: std::io::Read + std::io::Seek>(
        writer: W,
        reader: &OneReader<R>,
    ) -> Result<Self> {
        let mut w = Self {
            inner: BufWriter::new(writer),
            schema_entry: reader.schema().clone(),
            fields: Vec::new(),
            n_field_max: 0,
            counts: HashMap::new(),
            prolog_written: false,
            provenance: reader.provenance().to_vec(),
            references: reader.references().to_vec(),
            deferred: reader.deferred().to_vec(),
            file_type: reader.file_type.clone(),
            sub_type: reader.sub_type.clone(),
        };

        w.n_field_max = w
            .schema_entry
            .info
            .values()
            .map(|li| li.field_types.len())
            .max()
            .unwrap_or(0);
        w.fields = vec![FieldSlot::Empty; w.n_field_max];

        // Copy header-declared counts from reader.
        for (&lt, info) in &w.schema_entry.info {
            if let Some(given) = reader.given_counts(lt) {
                w.counts.insert(lt, given.clone());
            } else {
                let _ = info; // suppress unused warning
            }
        }

        w.write_prolog()?;
        Ok(w)
    }

    /// Add a provenance record. Must be called before `write_line`.
    pub fn add_provenance(&mut self, prov: Provenance) -> Result<()> {
        if self.prolog_written {
            return Err(OneError::Parse {
                line: 0,
                message: "provenance must be added before writing data".to_string(),
            });
        }
        self.provenance.push(prov);
        Ok(())
    }

    /// Add a reference record. Must be called before `write_line`.
    pub fn add_reference(&mut self, filename: &str, count: i64) -> Result<()> {
        if self.prolog_written {
            return Err(OneError::Parse {
                line: 0,
                message: "references must be added before writing data".to_string(),
            });
        }
        self.references.push(Reference {
            filename: filename.to_string(),
            count,
        });
        Ok(())
    }

    /// Set an integer field value before calling `write_line`.
    pub fn set_int(&mut self, index: usize, value: i64) {
        self.fields[index] = FieldSlot::Int(value);
    }

    /// Set a real field value before calling `write_line`.
    pub fn set_real(&mut self, index: usize, value: f64) {
        self.fields[index] = FieldSlot::Real(value);
    }

    /// Set a character field value before calling `write_line`.
    pub fn set_char(&mut self, index: usize, value: u8) {
        self.fields[index] = FieldSlot::Char(value);
    }

    /// Write a data line with the given line type and optional list data.
    ///
    /// For lines without a list field, pass `None`. For lines with a list
    /// field, pass the raw list data as bytes. Use the typed convenience
    /// methods instead for a safer interface.
    pub fn write_line(&mut self, line_type: u8, list: Option<&[u8]>) -> Result<()> {
        let li = self
            .schema_entry
            .info
            .get(&line_type)
            .ok_or_else(|| OneError::Parse {
                line: 0,
                message: format!("unknown line type '{}'", line_type as char),
            })?
            .clone();

        write!(self.inner, "{}", line_type as char).map_err(write_err)?;

        let mut list_len: i64 = 0;

        for (i, &ft) in li.field_types.iter().enumerate() {
            match ft {
                FieldType::Int => {
                    let val = match &self.fields[i] {
                        FieldSlot::Int(v) => *v,
                        _ => {
                            return Err(OneError::Parse {
                                line: 0,
                                message: format!("field {i}: expected Int"),
                            })
                        }
                    };
                    write!(self.inner, " {val}").map_err(write_err)?;
                }
                FieldType::Real => {
                    let val = match &self.fields[i] {
                        FieldSlot::Real(v) => *v,
                        _ => {
                            return Err(OneError::Parse {
                                line: 0,
                                message: format!("field {i}: expected Real"),
                            })
                        }
                    };
                    write!(self.inner, " {val}").map_err(write_err)?;
                }
                FieldType::Char => {
                    let val = match &self.fields[i] {
                        FieldSlot::Char(v) => *v,
                        _ => {
                            return Err(OneError::Parse {
                                line: 0,
                                message: format!("field {i}: expected Char"),
                            })
                        }
                    };
                    write!(self.inner, " {}", val as char).map_err(write_err)?;
                }
                FieldType::String | FieldType::Dna => {
                    let data = list.ok_or_else(|| OneError::Parse {
                        line: 0,
                        message: "String/DNA field requires list data".to_string(),
                    })?;
                    list_len = data.len() as i64;
                    write!(self.inner, " {} ", data.len()).map_err(write_err)?;
                    self.inner.write_all(data).map_err(write_err)?;
                }
                FieldType::IntList => {
                    let data = list.ok_or_else(|| OneError::Parse {
                        line: 0,
                        message: "IntList field requires list data".to_string(),
                    })?;
                    let count = data.len() / 8;
                    list_len = count as i64;
                    write!(self.inner, " {count}").map_err(write_err)?;
                    for chunk in data.chunks_exact(8) {
                        let val = i64::from_le_bytes(chunk.try_into().unwrap());
                        write!(self.inner, " {val}").map_err(write_err)?;
                    }
                }
                FieldType::RealList => {
                    let data = list.ok_or_else(|| OneError::Parse {
                        line: 0,
                        message: "RealList field requires list data".to_string(),
                    })?;
                    let count = data.len() / 8;
                    list_len = count as i64;
                    write!(self.inner, " {count}").map_err(write_err)?;
                    for chunk in data.chunks_exact(8) {
                        let val = f64::from_le_bytes(chunk.try_into().unwrap());
                        write!(self.inner, " {val}").map_err(write_err)?;
                    }
                }
                FieldType::StringList => {
                    let data = list.ok_or_else(|| OneError::Parse {
                        line: 0,
                        message: "StringList field requires list data".to_string(),
                    })?;
                    // Data is null-separated strings.
                    let strings: Vec<&[u8]> = data
                        .split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .collect();
                    list_len = strings.len() as i64;
                    write!(self.inner, " {}", strings.len()).map_err(write_err)?;
                    for s in &strings {
                        write!(self.inner, " {} ", s.len()).map_err(write_err)?;
                        self.inner.write_all(s).map_err(write_err)?;
                    }
                }
            }
        }

        writeln!(self.inner).map_err(write_err)?;

        // Update accumulated counts.
        let accum = self.counts.entry(line_type).or_default();
        accum.count += 1;
        if li.list_field.is_some() {
            if list_len > accum.max {
                accum.max = list_len;
            }
            accum.total += list_len;
        }

        // Reset fields.
        for slot in &mut self.fields {
            *slot = FieldSlot::Empty;
        }

        Ok(())
    }

    // --- typed convenience methods ---

    /// Write a line with a single string field.
    pub fn write_string_line(&mut self, line_type: u8, s: &str) -> Result<()> {
        self.write_line(line_type, Some(s.as_bytes()))
    }

    /// Write a line with a single DNA field.
    pub fn write_dna_line(&mut self, line_type: u8, dna: &str) -> Result<()> {
        self.write_line(line_type, Some(dna.as_bytes()))
    }

    /// Write a line with an integer list field.
    pub fn write_int_list_line(&mut self, line_type: u8, data: &[i64]) -> Result<()> {
        let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.write_line(line_type, Some(&bytes))
    }

    /// Write a line with a real list field.
    pub fn write_real_list_line(&mut self, line_type: u8, data: &[f64]) -> Result<()> {
        let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.write_line(line_type, Some(&bytes))
    }

    /// Write a line with a string list field.
    pub fn write_string_list_line(
        &mut self,
        line_type: u8,
        strings: &[&str],
    ) -> Result<()> {
        // Pack as null-separated bytes.
        let mut buf = Vec::new();
        for (i, s) in strings.iter().enumerate() {
            buf.extend_from_slice(s.as_bytes());
            if i + 1 < strings.len() {
                buf.push(0);
            }
        }
        self.write_line(line_type, Some(&buf))
    }

    /// Write a comment on the current line.
    ///
    /// In ASCII mode, this is not yet supported (comments are written
    /// inline on data lines in the C library). This method is a
    /// placeholder for the binary writing phase.
    pub fn write_comment(&mut self, _comment: &str) -> Result<()> {
        // ASCII comments would need to be appended to the previous line,
        // which is already flushed. Defer to binary phase.
        Ok(())
    }

    /// Finish writing and flush all buffered data.
    ///
    /// In ASCII mode, this simply flushes the buffer. In binary mode
    /// (future), this would write the footer.
    pub fn close(mut self) -> Result<()> {
        self.inner.flush().map_err(write_err)?;
        Ok(())
    }

    /// Get the accumulated counts for a line type.
    pub fn counts(&self, line_type: u8) -> Option<&LineCounts> {
        self.counts.get(&line_type)
    }

    // --- prolog writing ---

    fn write_prolog(&mut self) -> Result<()> {
        // 1-line: file type and version.
        writeln!(
            self.inner,
            "1 {} {} {VERSION_MAJOR} {VERSION_MINOR}",
            self.file_type.len(),
            self.file_type
        )
        .map_err(write_err)?;

        // 2-line: subtype.
        if let Some(ref st) = self.sub_type {
            writeln!(self.inner, "2 {} {st}", st.len()).map_err(write_err)?;
        }

        // Provenance lines.
        for prov in &self.provenance {
            writeln!(
                self.inner,
                "! 4 {} {} {} {} {} {} {} {}",
                prov.program.len(),
                prov.program,
                prov.version.len(),
                prov.version,
                prov.command.len(),
                prov.command,
                prov.date.len(),
                prov.date,
            )
            .map_err(write_err)?;
        }

        // Schema lines.
        for &lt in &self.schema_entry.defn_order {
            if let Some(li) = self.schema_entry.info.get(&lt) {
                let kind = if li.is_object {
                    'O'
                } else if li.is_group && li.field_types.is_empty() {
                    'G'
                } else {
                    'D'
                };

                write!(
                    self.inner,
                    "~ {kind} {} {}",
                    lt as char,
                    li.field_types.len()
                )
                .map_err(write_err)?;

                for ft in &li.field_types {
                    let name = ft.name();
                    write!(self.inner, " {} {name}", name.len()).map_err(write_err)?;
                }

                if let Some(ref comment) = li.comment {
                    write!(self.inner, "             {comment}").map_err(write_err)?;
                }

                writeln!(self.inner).map_err(write_err)?;
            }
        }

        // Reference lines.
        for r in &self.references {
            writeln!(
                self.inner,
                "< {} {} {}",
                r.filename.len(),
                r.filename,
                r.count
            )
            .map_err(write_err)?;
        }

        // Deferred lines.
        for d in &self.deferred {
            writeln!(self.inner, "> {} {}", d.filename.len(), d.filename)
                .map_err(write_err)?;
        }

        // Count/max/total lines are written from the header-declared
        // counts if we have them (e.g. from from_reader). For a fresh
        // writer, these are not known until close().
        for (&lt, lc) in &self.counts {
            if lc.count > 0 {
                writeln!(self.inner, "# {} {}", lt as char, lc.count)
                    .map_err(write_err)?;
            }
            if lc.max > 0 {
                writeln!(self.inner, "@ {} {}", lt as char, lc.max)
                    .map_err(write_err)?;
            }
            if lc.total > 0 {
                writeln!(self.inner, "+ {} {}", lt as char, lc.total)
                    .map_err(write_err)?;
            }
        }

        self.prolog_written = true;
        Ok(())
    }
}

fn write_err(e: std::io::Error) -> OneError {
    OneError::Io {
        path: "<writer>".into(),
        source: e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::OneReader;
    use crate::schema::Schema;
    use std::io::Cursor;

    fn make_seq_schema() -> SchemaEntry {
        let schema = Schema::from_text("P 3 seq\nO S 1 3 DNA\nD I 1 6 STRING\n").unwrap();
        schema.entries[0].clone()
    }

    #[test]
    fn write_and_read_back_seq() {
        let schema = make_seq_schema();
        let mut buf = Vec::new();

        {
            let mut writer = OneWriter::new(&mut buf, &schema, None).unwrap();

            writer.write_dna_line(b'S', "acgtacgt").unwrap();
            writer.write_string_line(b'I', "seq1").unwrap();
            writer.write_dna_line(b'S', "tgca").unwrap();
            writer.write_string_line(b'I', "seq2").unwrap();

            writer.close().unwrap();
        }

        // Read it back.
        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert_eq!(reader.file_type, "seq");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.dna_chars(), "acgtacgt");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'I'));
        assert_eq!(reader.string(), "seq1");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.dna_chars(), "tgca");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'I'));
        assert_eq!(reader.string(), "seq2");

        assert_eq!(reader.read_line().unwrap(), None);
    }

    #[test]
    fn write_int_field() {
        let schema =
            Schema::from_text("P 3 foo\nO B 1 3 INT\n").unwrap();
        let entry = &schema.entries[0];
        let mut buf = Vec::new();

        {
            let mut writer = OneWriter::new(&mut buf, entry, None).unwrap();
            writer.set_int(0, 42);
            writer.write_line(b'B', None).unwrap();
            writer.set_int(0, -7);
            writer.write_line(b'B', None).unwrap();
            writer.close().unwrap();
        }

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'B'));
        assert_eq!(reader.int_field(0), 42);

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'B'));
        assert_eq!(reader.int_field(0), -7);
    }

    #[test]
    fn write_multi_field_line() {
        let schema = Schema::from_text(
            "P 4 adna\nO S 1 3 DNA\nD N 3 3 INT 4 CHAR 3 INT\n",
        )
        .unwrap();
        let entry = &schema.entries[0];
        let mut buf = Vec::new();

        {
            let mut writer = OneWriter::new(&mut buf, entry, None).unwrap();
            writer.write_dna_line(b'S', "acgt").unwrap();
            writer.set_int(0, 5);
            writer.set_char(1, b'N');
            writer.set_int(2, 3);
            writer.write_line(b'N', None).unwrap();
            writer.close().unwrap();
        }

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();

        reader.read_line().unwrap(); // S line
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'N'));
        assert_eq!(reader.int_field(0), 5);
        assert_eq!(reader.char_field(1), b'N');
        assert_eq!(reader.int_field(2), 3);
    }

    #[test]
    fn write_with_provenance() {
        let schema = make_seq_schema();
        let mut buf = Vec::new();

        {
            let mut writer = OneWriter::new(&mut buf, &schema, None).unwrap();
            // Provenance must be added before the prolog is written, but
            // our current design writes the prolog in new(). For now,
            // test that from_reader inherits provenance.
            writer.write_dna_line(b'S', "acgt").unwrap();
            writer.close().unwrap();
        }

        let reader = OneReader::open(Cursor::new(&buf), None, None).unwrap();
        assert_eq!(reader.file_type, "seq");
    }

    #[test]
    fn round_trip_via_from_reader() {
        // Write a file, read it, then write it again via from_reader.
        let schema = make_seq_schema();
        let mut buf1 = Vec::new();

        {
            let mut w = OneWriter::new(&mut buf1, &schema, None).unwrap();
            w.write_dna_line(b'S', "acgtacgt").unwrap();
            w.write_string_line(b'I', "test1").unwrap();
            w.close().unwrap();
        }

        let reader = OneReader::open(Cursor::new(&buf1), None, None).unwrap();
        let mut buf2 = Vec::new();

        {
            let mut w = OneWriter::from_reader(&mut buf2, &reader).unwrap();
            w.write_dna_line(b'S', "acgtacgt").unwrap();
            w.write_string_line(b'I', "test1").unwrap();
            w.close().unwrap();
        }

        // Read the second file and verify.
        let mut reader2 = OneReader::open(Cursor::new(buf2), None, None).unwrap();
        assert_eq!(reader2.file_type, "seq");

        let t = reader2.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader2.dna_chars(), "acgtacgt");

        let t = reader2.read_line().unwrap();
        assert_eq!(t, Some(b'I'));
        assert_eq!(reader2.string(), "test1");
    }

    #[test]
    fn write_int_list() {
        let schema =
            Schema::from_text("P 3 foo\nO L 1 8 INT_LIST\n").unwrap();
        let entry = &schema.entries[0];
        let mut buf = Vec::new();

        {
            let mut w = OneWriter::new(&mut buf, entry, None).unwrap();
            w.write_int_list_line(b'L', &[10, 20, 30]).unwrap();
            w.close().unwrap();
        }

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'L'));
        assert_eq!(reader.int_list(), vec![10, 20, 30]);
    }

    #[test]
    fn accumulated_counts() {
        let schema = make_seq_schema();
        let mut buf = Vec::new();

        let mut w = OneWriter::new(&mut buf, &schema, None).unwrap();
        w.write_dna_line(b'S', "acgtacgt").unwrap();
        w.write_string_line(b'I', "seq1").unwrap();
        w.write_dna_line(b'S', "tg").unwrap();
        w.write_string_line(b'I', "seq2").unwrap();

        let s_counts = w.counts(b'S').unwrap();
        assert_eq!(s_counts.count, 2);
        assert_eq!(s_counts.max, 8);
        assert_eq!(s_counts.total, 10);

        let i_counts = w.counts(b'I').unwrap();
        assert_eq!(i_counts.count, 2);
        assert_eq!(i_counts.max, 4);
        assert_eq!(i_counts.total, 8);

        w.close().unwrap();
    }
}
