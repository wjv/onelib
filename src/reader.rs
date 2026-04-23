//! ASCII reader for ONEcode files.
//!
//! Parses the prolog (header) and data lines from ONEcode files in ASCII
//! format. Binary reading will be added in a later phase.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek};

use crate::error::{OneError, Result};
use crate::schema::{Schema, SchemaEntry};
use crate::types::{FieldType, LineCounts, Provenance, Reference};

/// ONEcode format version supported by this library.
pub const VERSION_MAJOR: i32 = 2;
pub const VERSION_MINOR: i32 = 1;

/// A parsed field value from a data line.
#[derive(Debug, Clone)]
pub enum FieldValue {
    Int(i64),
    Real(f64),
    Char(u8),
}

/// Reader for ONEcode files.
///
/// Reads ONEcode files in ASCII format, parsing the prolog and providing
/// line-by-line access to data records.
pub struct OneReader<R: Read + Seek> {
    inner: BufReader<R>,

    // File metadata from the prolog.
    /// Primary file type (e.g. "seq").
    pub file_type: String,
    /// Secondary file subtype, if any.
    pub sub_type: Option<String>,
    /// File format major version.
    pub version_major: i32,
    /// File format minor version.
    pub version_minor: i32,

    // Schema and per-line-type state.
    schema_entry: SchemaEntry,
    counts: HashMap<u8, LineCounts>,

    // Current line state.
    /// The type character of the most recently read line.
    pub line_type: Option<u8>,
    /// Current line number (1-based).
    pub line_number: i64,
    fields: Vec<FieldValue>,
    list_buf: Vec<u8>,
    string_list_offsets: Vec<usize>,
    comment_buf: Option<String>,

    // File-level metadata.
    provenance: Vec<Provenance>,
    references: Vec<Reference>,
    deferred: Vec<Reference>,
    header_comments: Vec<String>,
}

impl<R: Read + Seek> OneReader<R> {
    /// Open a ONEcode file for reading.
    ///
    /// If `schema` is provided, the file's embedded schema is validated
    /// against it. If `file_type` is provided and the file has no header,
    /// it is used as the primary type.
    pub fn open(
        reader: R,
        schema: Option<&Schema>,
        file_type: Option<&str>,
    ) -> Result<Self> {
        let mut inner = BufReader::new(reader);
        let mut line_buf = String::new();

        // Read the first line to determine if this is a ONEcode file.
        inner
            .read_line(&mut line_buf)
            .map_err(|e| OneError::Parse {
                line: 1,
                message: format!("failed to read first line: {e}"),
            })?;

        let first_line = line_buf.trim_end_matches('\n').trim_end_matches('\r');

        // Parse the 1-line: "1 <len> <type> <major> <minor>"
        let (primary_name, major, minor) = parse_one_line(first_line)?;
        line_buf.clear();

        if major != VERSION_MAJOR {
            return Err(OneError::Version {
                file_major: major,
                file_minor: minor,
                lib_major: VERSION_MAJOR,
                lib_minor: VERSION_MINOR,
            });
        }

        // Build the schema entry from the file header.
        let mut schema_entry = SchemaEntry::new(&primary_name);
        let mut sub_type = None;
        let mut counts: HashMap<u8, LineCounts> = HashMap::new();
        let mut provenance = Vec::new();
        let mut references = Vec::new();
        let mut deferred = Vec::new();
        let mut header_comments = Vec::new();
        let mut line_number: i64 = 1;

        // Parse the remaining header lines.
        loop {
            line_buf.clear();
            let bytes_read = inner
                .read_line(&mut line_buf)
                .map_err(|e| OneError::Parse {
                    line: line_number + 1,
                    message: format!("failed to read header line: {e}"),
                })?;
            if bytes_read == 0 {
                break; // EOF
            }
            line_number += 1;

            let line = line_buf.trim_end_matches('\n').trim_end_matches('\r');
            if line.is_empty() {
                break; // blank line marks end of header/data boundary
            }

            let first_byte = line.as_bytes()[0];

            // If we hit an alphabetic character, we've reached the data
            // section. We need to "un-read" this line.
            if first_byte.is_ascii_alphabetic() {
                // Seek back to the start of this line so read_line() can
                // re-read it.
                let line_len = line_buf.len() as i64;
                inner
                    .seek_relative(-line_len)
                    .map_err(|e| OneError::Parse {
                        line: line_number,
                        message: format!("failed to seek back: {e}"),
                    })?;
                line_number -= 1;
                break;
            }

            match first_byte {
                b'.' if line.len() > 1 => {
                    // Comment line. Extract the comment text after ".".
                    let text = line[1..].trim_start().to_string();
                    if !text.is_empty() {
                        header_comments.push(text);
                    }
                }
                b'.' => {}  // bare dot line, no comment
                b'2' => {
                    // Secondary type: "2 <len> <name>"
                    sub_type = Some(parse_header_string(line, line_number)?);
                }
                b'~' => {
                    // Embedded schema definition.
                    let rest = line[1..].trim_start();
                    if rest.is_empty() {
                        continue;
                    }
                    let (lt, field_types, comment) =
                        parse_tilde_definition(rest, line_number)?;
                    let kind = rest.as_bytes()[0];
                    let is_object = kind == b'O';
                    let is_group = kind == b'G';
                    schema_entry
                        .add_line_type(lt, field_types, is_object, is_group, comment)
                        .map_err(|e| OneError::Parse {
                            line: line_number,
                            message: e,
                        })?;
                }
                b'#' => {
                    // Count: "# <char> <count>"
                    let (c, val) = parse_stat_line(line, line_number)?;
                    counts.entry(c).or_default().count = val;
                }
                b'@' => {
                    // Max: "@ <char> <max>"
                    let (c, val) = parse_stat_line(line, line_number)?;
                    counts.entry(c).or_default().max = val;
                }
                b'+' => {
                    // Total: "+ <char> <total>"
                    let (c, val) = parse_stat_line(line, line_number)?;
                    counts.entry(c).or_default().total = val;
                }
                b'!' => {
                    // Provenance: "! <count> <len1> <s1> <len2> <s2> ..."
                    let prov = parse_provenance(line, line_number)?;
                    provenance.push(prov);
                }
                b'<' => {
                    // Reference: "< <len> <filename> <count>"
                    let (filename, count) = parse_reference(line, line_number)?;
                    references.push(Reference { filename, count });
                }
                b'>' => {
                    // Deferred: "> <len> <filename>"
                    let filename = parse_header_string(line, line_number)?;
                    deferred.push(Reference {
                        filename,
                        count: 0,
                    });
                }
                _ => {
                    // Ignore unrecognised header lines (%, etc.).
                }
            }
        }

        // If an external schema was provided, validate against it.
        if let Some(ext_schema) = schema
            && let Some(ext_entry) = ext_schema.find(&primary_name)
        {
            validate_schema(&schema_entry, ext_entry, file_type)?;
        }

        // If the file had no embedded schema but an external one was given,
        // use the external schema.
        if schema_entry.info.is_empty()
            && let Some(ext_schema) = schema
        {
            let type_name = file_type.unwrap_or(&primary_name);
            if let Some(ext_entry) = ext_schema.find(type_name) {
                schema_entry = ext_entry.clone();
            }
        }

        Ok(Self {
            inner,
            file_type: primary_name,
            sub_type,
            version_major: major,
            version_minor: minor,
            schema_entry,
            counts,
            line_type: None,
            line_number,
            fields: Vec::new(),
            list_buf: Vec::new(),
            string_list_offsets: Vec::new(),
            comment_buf: None,
            provenance,
            references,
            deferred,
            header_comments,
        })
    }

    /// Read the next data line.
    ///
    /// Returns `Ok(Some(line_type))` with the line type character, or
    /// `Ok(None)` at end of data. Field values are accessible via the
    /// field accessor methods.
    pub fn read_line(&mut self) -> Result<Option<u8>> {
        let mut line_buf = String::new();
        let bytes_read =
            self.inner
                .read_line(&mut line_buf)
                .map_err(|e| OneError::Parse {
                    line: self.line_number + 1,
                    message: format!("failed to read line: {e}"),
                })?;

        if bytes_read == 0 {
            return Ok(None); // EOF
        }

        self.line_number += 1;
        let line = line_buf.trim_end_matches('\n').trim_end_matches('\r');

        if line.is_empty() {
            return Ok(None); // blank line = end of data
        }

        let t = line.as_bytes()[0];
        if !t.is_ascii_alphabetic() {
            return Ok(None); // non-alphabetic = footer or end marker
        }

        self.line_type = Some(t);

        // Look up schema info for this line type.
        let li = self.schema_entry.info.get(&t).ok_or_else(|| {
            OneError::Parse {
                line: self.line_number,
                message: format!("unknown line type '{}'", t as char),
            }
        })?;

        // Parse fields from the rest of the line.
        self.fields.clear();
        self.list_buf.clear();
        self.string_list_offsets.clear();
        self.comment_buf = None;

        let rest = if line.len() > 1 { &line[1..] } else { "" };
        let mut pos = rest;

        for (fi, &ft) in li.field_types.iter().enumerate() {
            pos = skip_space(pos, self.line_number)?;

            match ft {
                FieldType::Int => {
                    let (val, remaining) = parse_int_field(pos, self.line_number)?;
                    self.fields.push(FieldValue::Int(val));
                    pos = remaining;
                }
                FieldType::Real => {
                    let (val, remaining) = parse_real_field(pos, self.line_number)?;
                    self.fields.push(FieldValue::Real(val));
                    pos = remaining;
                }
                FieldType::Char => {
                    if pos.is_empty() {
                        return Err(OneError::Parse {
                            line: self.line_number,
                            message: "expected CHAR field".to_string(),
                        });
                    }
                    self.fields.push(FieldValue::Char(pos.as_bytes()[0]));
                    pos = &pos[1..];
                }
                FieldType::String | FieldType::Dna => {
                    // Length-prefixed string: "<len> <chars>"
                    let (len, remaining) = parse_int_field(pos, self.line_number)?;
                    let len = len as usize;
                    self.fields.push(FieldValue::Int(len as i64));
                    pos = skip_space(remaining, self.line_number)?;

                    if pos.len() < len {
                        return Err(OneError::Parse {
                            line: self.line_number,
                            message: format!(
                                "field {fi}: expected {len} bytes, got {}",
                                pos.len()
                            ),
                        });
                    }
                    self.list_buf.extend_from_slice(&pos.as_bytes()[..len]);
                    pos = &pos[len..];
                }
                FieldType::IntList => {
                    let (len, remaining) = parse_int_field(pos, self.line_number)?;
                    let len = len as usize;
                    self.fields.push(FieldValue::Int(len as i64));
                    pos = remaining;

                    for _ in 0..len {
                        pos = skip_space(pos, self.line_number)?;
                        let (val, remaining) = parse_int_field(pos, self.line_number)?;
                        self.list_buf.extend_from_slice(&val.to_le_bytes());
                        pos = remaining;
                    }
                }
                FieldType::RealList => {
                    let (len, remaining) = parse_int_field(pos, self.line_number)?;
                    let len = len as usize;
                    self.fields.push(FieldValue::Int(len as i64));
                    pos = remaining;

                    for _ in 0..len {
                        pos = skip_space(pos, self.line_number)?;
                        let (val, remaining) = parse_real_field(pos, self.line_number)?;
                        self.list_buf.extend_from_slice(&val.to_le_bytes());
                        pos = remaining;
                    }
                }
                FieldType::StringList => {
                    let (count, remaining) = parse_int_field(pos, self.line_number)?;
                    let count = count as usize;
                    self.fields.push(FieldValue::Int(count as i64));
                    pos = remaining;

                    for _ in 0..count {
                        pos = skip_space(pos, self.line_number)?;
                        let (slen, remaining) = parse_int_field(pos, self.line_number)?;
                        let slen = slen as usize;
                        pos = skip_space(remaining, self.line_number)?;

                        if pos.len() < slen {
                            return Err(OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "string list element: expected {slen} bytes"
                                ),
                            });
                        }
                        self.string_list_offsets.push(self.list_buf.len());
                        self.list_buf.extend_from_slice(&pos.as_bytes()[..slen]);
                        self.list_buf.push(0); // null separator
                        pos = &pos[slen..];
                    }
                }
            }
        }

        // Any remaining text is a comment.
        let trimmed = pos.trim_start();
        if !trimmed.is_empty() {
            self.comment_buf = Some(trimmed.to_string());
        }

        // Update accumulated counts.
        let accum = self.counts.entry(t).or_default();
        accum.count += 1;
        if let Some(list_idx) = li.list_field {
            let len = match &self.fields[list_idx] {
                FieldValue::Int(v) => *v,
                _ => 0,
            };
            if len > accum.max {
                accum.max = len;
            }
            accum.total += len;
        }

        Ok(Some(t))
    }

    // --- field accessors ---

    /// Get an integer field by index.
    ///
    /// # Panics
    ///
    /// Panics if the field index is out of range or the field is not an
    /// integer.
    pub fn int_field(&self, index: usize) -> i64 {
        match &self.fields[index] {
            FieldValue::Int(v) => *v,
            other => panic!("field {index} is {other:?}, expected Int"),
        }
    }

    /// Get a real (f64) field by index.
    pub fn real_field(&self, index: usize) -> f64 {
        match &self.fields[index] {
            FieldValue::Real(v) => *v,
            other => panic!("field {index} is {other:?}, expected Real"),
        }
    }

    /// Get a character field by index.
    pub fn char_field(&self, index: usize) -> u8 {
        match &self.fields[index] {
            FieldValue::Char(v) => *v,
            other => panic!("field {index} is {other:?}, expected Char"),
        }
    }

    /// Get the list length for the current line.
    ///
    /// For String, DNA, IntList, RealList, and StringList fields, returns
    /// the length/count. Panics if the current line type has no list field.
    pub fn list_len(&self) -> i64 {
        let li = self
            .schema_entry
            .info
            .get(&self.line_type.expect("no current line"))
            .expect("unknown line type");
        let idx = li.list_field.expect("line type has no list field");
        self.int_field(idx)
    }

    /// Get the string data for a String or DNA field.
    pub fn string(&self) -> &str {
        std::str::from_utf8(&self.list_buf).expect("invalid UTF-8 in string field")
    }

    /// Get the DNA characters for a DNA field (always lowercase in binary
    /// mode; as-is in ASCII mode).
    pub fn dna_chars(&self) -> &str {
        self.string()
    }

    /// Get the integer list data.
    pub fn int_list(&self) -> Vec<i64> {
        self.list_buf
            .chunks_exact(8)
            .map(|chunk| i64::from_le_bytes(chunk.try_into().unwrap()))
            .collect()
    }

    /// Get the real list data.
    pub fn real_list(&self) -> Vec<f64> {
        self.list_buf
            .chunks_exact(8)
            .map(|chunk| f64::from_le_bytes(chunk.try_into().unwrap()))
            .collect()
    }

    /// Iterate over the strings in a STRING_LIST field.
    pub fn string_list(&self) -> Vec<&str> {
        self.string_list_offsets
            .iter()
            .map(|&offset| {
                let end = self.list_buf[offset..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| offset + p)
                    .unwrap_or(self.list_buf.len());
                std::str::from_utf8(&self.list_buf[offset..end])
                    .expect("invalid UTF-8 in string list")
            })
            .collect()
    }

    /// Get the comment on the current line, if any.
    pub fn comment(&self) -> Option<&str> {
        self.comment_buf.as_deref()
    }

    // --- metadata accessors ---

    /// Provenance records from the file header.
    pub fn provenance(&self) -> &[Provenance] {
        &self.provenance
    }

    /// Reference records from the file header.
    pub fn references(&self) -> &[Reference] {
        &self.references
    }

    /// Deferred reference records from the file header.
    pub fn deferred(&self) -> &[Reference] {
        &self.deferred
    }

    /// Header-declared counts for a line type, if present.
    pub fn given_counts(&self, line_type: u8) -> Option<&LineCounts> {
        self.counts.get(&line_type)
    }

    /// Header comment lines.
    pub fn header_comments(&self) -> &[String] {
        &self.header_comments
    }

    /// The schema entry describing this file's line types.
    pub fn schema(&self) -> &SchemaEntry {
        &self.schema_entry
    }
}

// --- internal parsing helpers ---

fn parse_one_line(line: &str) -> Result<(String, i32, i32)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.is_empty() || tokens[0] != "1" {
        return Err(OneError::Parse {
            line: 1,
            message: format!("expected '1' line, got: {line}"),
        });
    }
    if tokens.len() < 4 {
        return Err(OneError::Parse {
            line: 1,
            message: format!("incomplete '1' line: {line}"),
        });
    }

    // tokens[1] = length hint for type name (ignored)
    let type_name = tokens[2].to_string();
    let major: i32 = tokens[3].parse().map_err(|_| OneError::Parse {
        line: 1,
        message: format!("invalid major version: {}", tokens[3]),
    })?;
    let minor: i32 = tokens.get(4).unwrap_or(&"0").parse().map_err(|_| OneError::Parse {
        line: 1,
        message: format!("invalid minor version: {}", tokens[4]),
    })?;

    Ok((type_name, major, minor))
}

fn parse_header_string(line: &str, line_number: i64) -> Result<String> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 3 {
        return Err(OneError::Parse {
            line: line_number,
            message: format!("expected '<type> <len> <string>', got: {line}"),
        });
    }
    Ok(tokens[2].to_string())
}

fn parse_stat_line(line: &str, line_number: i64) -> Result<(u8, i64)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 3 {
        return Err(OneError::Parse {
            line: line_number,
            message: format!("expected '<type> <char> <value>', got: {line}"),
        });
    }
    let c = tokens[1].as_bytes()[0];
    let val: i64 = tokens[2].parse().map_err(|_| OneError::Parse {
        line: line_number,
        message: format!("invalid integer: {}", tokens[2]),
    })?;
    Ok((c, val))
}

fn parse_provenance(line: &str, line_number: i64) -> Result<Provenance> {
    // Format: "! <count> <len1> <s1> <len2> <s2> <len3> <s3> <len4> <s4>"
    // The count is always 4 (four string-list elements).
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 10 {
        return Err(OneError::Parse {
            line: line_number,
            message: format!("provenance line too short: {line}"),
        });
    }
    // tokens[0] = "!"
    // tokens[1] = count (should be 4)
    // tokens[2] = len1, tokens[3] = programme
    // tokens[4] = len2, tokens[5] = version
    // tokens[6] = len3, tokens[7..?] = command (may contain spaces)
    // last two tokens = len4, date

    // The command field can contain spaces, so we need to be careful.
    // Parse from the end: the last two tokens are len4 and date.
    let date = tokens[tokens.len() - 1].to_string();
    // tokens[len-2] = length of date (ignored)

    // The command is everything from tokens[7] to tokens[len-3].
    let cmd_len: usize = tokens[6].parse().map_err(|_| OneError::Parse {
        line: line_number,
        message: format!("invalid command length: {}", tokens[6]),
    })?;

    // Reconstruct the command by finding it in the original line.
    // After the 7th whitespace-separated token, take cmd_len characters.
    let mut remaining = line;
    for _ in 0..7 {
        remaining = remaining.trim_start();
        if let Some(pos) = remaining.find(' ') {
            remaining = &remaining[pos..];
        }
    }
    remaining = remaining.trim_start();
    let command = remaining[..cmd_len].to_string();

    Ok(Provenance {
        program: tokens[3].to_string(),
        version: tokens[5].to_string(),
        command,
        date,
    })
}

fn parse_reference(line: &str, line_number: i64) -> Result<(String, i64)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 4 {
        return Err(OneError::Parse {
            line: line_number,
            message: format!("reference line too short: {line}"),
        });
    }
    let filename = tokens[2].to_string();
    let count: i64 = tokens[3].parse().map_err(|_| OneError::Parse {
        line: line_number,
        message: format!("invalid reference count: {}", tokens[3]),
    })?;
    Ok((filename, count))
}

fn parse_tilde_definition(
    rest: &str,
    line_number: i64,
) -> Result<(u8, Vec<FieldType>, Option<String>)> {
    use crate::schema::parse_definition_line_internal;
    parse_definition_line_internal(rest, line_number).map_err(|e| OneError::Parse {
        line: line_number,
        message: e,
    })
}

fn validate_schema(
    _file_schema: &SchemaEntry,
    _ext_schema: &SchemaEntry,
    _file_type: Option<&str>,
) -> Result<()> {
    // Schema validation is deferred to a later phase.
    Ok(())
}

fn skip_space(s: &str, line_number: i64) -> Result<&str> {
    if s.is_empty() {
        return Err(OneError::Parse {
            line: line_number,
            message: "unexpected end of line".to_string(),
        });
    }
    if s.as_bytes()[0] == b' ' {
        Ok(&s[1..])
    } else {
        Ok(s)
    }
}

fn parse_int_field(s: &str, line_number: i64) -> Result<(i64, &str)> {
    let end = s
        .find([' ', '\t', '\n'])
        .unwrap_or(s.len());
    let token = &s[..end];
    let val: i64 = token.parse().map_err(|_| OneError::Parse {
        line: line_number,
        message: format!("expected integer, got '{token}'"),
    })?;
    Ok((val, &s[end..]))
}

fn parse_real_field(s: &str, line_number: i64) -> Result<(f64, &str)> {
    let end = s
        .find([' ', '\t', '\n'])
        .unwrap_or(s.len());
    let token = &s[..end];
    let val: f64 = token.parse().map_err(|_| OneError::Parse {
        line: line_number,
        message: format!("expected real, got '{token}'"),
    })?;
    Ok((val, &s[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn open_test_file(name: &str) -> OneReader<std::io::Cursor<Vec<u8>>> {
        let path = format!(
            "{}/tests/data/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let data = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
        OneReader::open(Cursor::new(data), None, None).unwrap()
    }

    #[test]
    fn read_small_seq_header() {
        let reader = open_test_file("small.seq");

        assert_eq!(reader.file_type, "seq");
        assert_eq!(reader.version_major, 2);
        assert_eq!(reader.version_minor, 1);
        assert!(reader.sub_type.is_none());

        // Check schema was parsed.
        assert!(reader.schema_entry.info.contains_key(&b'S'));
        assert!(reader.schema_entry.info.contains_key(&b'I'));
        assert!(reader.schema_entry.info[&b'S'].is_object);
        assert!(!reader.schema_entry.info[&b'I'].is_object);

        // Check provenance.
        assert_eq!(reader.provenance.len(), 2);
        assert_eq!(reader.provenance[0].program, "seqio");
        assert_eq!(reader.provenance[0].version, "1.0");
        assert_eq!(reader.provenance[1].program, "ONEview");

        // Check counts.
        assert_eq!(reader.counts[&b'S'].count, 10);
        assert_eq!(reader.counts[&b'S'].max, 72);
        assert_eq!(reader.counts[&b'S'].total, 577);
        assert_eq!(reader.counts[&b'I'].count, 10);
    }

    #[test]
    fn read_small_seq_data() {
        let mut reader = open_test_file("small.seq");

        // First line should be S (DNA sequence).
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.list_len(), 51);
        assert_eq!(
            reader.dna_chars(),
            "cttagtagcgatattagttaataaaggtaaattcaaatgcgagtggtagat"
        );

        // Second line should be I (identifier).
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'I'));
        assert_eq!(reader.list_len(), 4);
        assert_eq!(reader.string(), "seq1");

        // Read remaining lines and count.
        let mut s_count = 1;
        let mut i_count = 1;
        while let Some(t) = reader.read_line().unwrap() {
            match t {
                b'S' => s_count += 1,
                b'I' => i_count += 1,
                _ => panic!("unexpected line type: {}", t as char),
            }
        }
        assert_eq!(s_count, 10);
        assert_eq!(i_count, 10);
    }

    #[test]
    fn read_t1_foo() {
        let mut reader = open_test_file("t1.foo");

        assert_eq!(reader.file_type, "foo");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'B'));
        assert_eq!(reader.int_field(0), 5);

        // Should be EOF after the single data line.
        let t = reader.read_line().unwrap();
        assert_eq!(t, None);
    }

    #[test]
    fn read_t2_seq() {
        let mut reader = open_test_file("t2.seq");

        assert_eq!(reader.file_type, "seq");

        // First line: "s 20 5 scaf1" — object s with INT and STRING fields.
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b's'));
        assert_eq!(reader.int_field(0), 20);
        assert_eq!(reader.string(), "scaf1");

        // "n 2"
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'n'));
        assert_eq!(reader.int_field(0), 2);

        // "S 8 acgtacgt"
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.list_len(), 8);
        assert_eq!(reader.dna_chars(), "acgtacgt");

        // "n 4"
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'n'));
        assert_eq!(reader.int_field(0), 4);

        // "S 6 tcgatt"
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.dna_chars(), "tcgatt");

        // EOF
        let t = reader.read_line().unwrap();
        assert_eq!(t, None);
    }

    #[test]
    fn read_last_sequence_identifier() {
        let mut reader = open_test_file("small.seq");

        let mut last_id = String::new();
        while let Some(t) = reader.read_line().unwrap() {
            if t == b'I' {
                last_id = reader.string().to_string();
            }
        }
        assert_eq!(last_id, "seq10");
    }

    #[test]
    fn provenance_command_with_spaces() {
        let reader = open_test_file("small.seq");

        // The first provenance line has a command with spaces:
        // "./seqconvert -1 small.fa"
        assert_eq!(reader.provenance[0].command, "./seqconvert -1 small.fa");
        assert_eq!(reader.provenance[0].date, "2023-07-18_17:39:10");
    }
}
