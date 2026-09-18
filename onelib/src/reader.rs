//! Reader for ONEcode files (ASCII and binary).
//!
//! Parses the prolog (header) and data lines from ONEcode files.
//! Transparently handles both ASCII and binary formats.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

use crate::codec;
use crate::codec::huffman::HuffmanCodec;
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
/// Reads ONEcode files in both ASCII and binary formats, parsing the prolog
/// and providing line-by-line access to data records.
/// Where the reader's bytes come from.
///
/// The prolog and footer are read in the clear; only the data section
/// between them is framed. Mirrors `Sink` on the writer side.
enum Source<R: Read + Seek> {
    Plain(BufReader<R>),
    /// Presents the data section's *uncompressed* bytes, so every offset
    /// the reader works in means the same thing either way.
    #[cfg(feature = "zstd")]
    Framed(Box<codec::zstd_frames::SeekableReader<BufReader<R>>>),
}

impl<R: Read + Seek> Read for Source<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Source::Plain(r) => r.read(out),
            #[cfg(feature = "zstd")]
            Source::Framed(r) => r.read(out),
        }
    }
}

impl<R: Read + Seek> Seek for Source<R> {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        match self {
            Source::Plain(r) => r.seek(from),
            #[cfg(feature = "zstd")]
            Source::Framed(r) => r.seek(from),
        }
    }
}

impl<R: Read + Seek> std::io::BufRead for Source<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            Source::Plain(r) => r.fill_buf(),
            // Unreachable in practice: only a binary data section is ever
            // framed, and binary lines are read through `Read`.
            #[cfg(feature = "zstd")]
            Source::Framed(_) => Err(std::io::Error::other(
                "line-oriented reads are not available on a framed data section",
            )),
        }
    }

    fn consume(&mut self, n: usize) {
        match self {
            Source::Plain(r) => r.consume(n),
            #[cfg(feature = "zstd")]
            Source::Framed(_) => {}
        }
    }
}

pub struct OneReader<R: Read + Seek> {
    inner: Source<R>,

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
    /// Header-declared counts (from #/@/+ lines), frozen after open().
    given_counts: HashMap<u8, LineCounts>,
    /// Accumulated counts, updated as lines are read.
    accum_counts: HashMap<u8, LineCounts>,

    // Binary format state.
    is_binary: bool,
    is_big_endian: bool,
    /// Lookup table: binary code byte → ASCII line type character.
    binary_type_unpack: [u8; 256],
    /// Byte-offset indices per object type (from footer).
    indices: HashMap<u8, Vec<i64>>,
    /// Huffman codecs per line type (from footer `;` lines).
    codecs: HashMap<u8, HuffmanCodec>,
    /// Position of the data section start (after `$` line).
    data_start: u64,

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
    /// Transparently handles both ASCII and binary formats. If `schema` is
    /// provided, the file's embedded schema is validated against it. If
    /// `file_type` is provided and the file has no header, it is used as
    /// the primary type.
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
        let mut is_binary = false;
        let mut is_big_endian = false;
        let mut binary_type_unpack = [0u8; 256];
        let mut indices: HashMap<u8, Vec<i64>> = HashMap::new();
        let mut codecs: HashMap<u8, HuffmanCodec> = HashMap::new();
        let mut data_start: u64 = 0;
        let mut footer_offset: u64 = 0;
        // Frame size from a `Z`-line, present only on a framed file.
        let mut zstd_frame_size: Option<usize> = None;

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
            // section (ASCII mode). Seek back to re-read it.
            if first_byte.is_ascii_alphabetic() {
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
                    let text = line[1..].trim_start().to_string();
                    if !text.is_empty() {
                        header_comments.push(text);
                    }
                }
                b'.' => {}
                b'2' => {
                    sub_type = Some(parse_header_string(line, line_number)?);
                }
                b'~' => {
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
                    let (c, val) = parse_stat_line(line, line_number)?;
                    counts.entry(c).or_default().count = val;
                }
                b'@' => {
                    let (c, val) = parse_stat_line(line, line_number)?;
                    counts.entry(c).or_default().max = val;
                }
                b'+' => {
                    let (c, val) = parse_stat_line(line, line_number)?;
                    counts.entry(c).or_default().total = val;
                }
                b'!' => {
                    let prov = parse_provenance(line, line_number)?;
                    provenance.push(prov);
                }
                b'<' => {
                    let (filename, count) = parse_reference(line, line_number)?;
                    references.push(Reference { filename, count });
                }
                b'>' => {
                    let filename = parse_header_string(line, line_number)?;
                    deferred.push(Reference {
                        filename,
                        count: 0,
                    });
                }
                b'3' => {
                    // Compression declaration: `3 <len> <codec> <frame size>`.
                    // Its presence is what marks the data section as framed.
                    // Non-alphabetic by necessity — letters are data lines.
                    let tokens: Vec<&str> = line.split_whitespace().collect();
                    let codec_name = tokens.get(2).copied().unwrap_or("");
                    if codec_name != "zstd" {
                        return Err(OneError::Codec(format!(
                            "unsupported data-section codec {codec_name:?} \
                             on line {line_number}"
                        )));
                    }
                    // Informational only — the seek table carries the real
                    // per-frame sizes, so the reader never relies on this.
                    zstd_frame_size =
                        Some(tokens.get(3).and_then(|s| s.parse().ok()).unwrap_or(0));
                }
                b'$' => {
                    // Binary marker. Parse endianness and read footer.
                    is_binary = true;
                    let tokens: Vec<&str> = line.split_whitespace().collect();
                    let endian_val: i64 = tokens
                        .get(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    is_big_endian = endian_val != 0;

                    // Build the binary type unpack table from the schema.
                    build_unpack_table(&schema_entry, &mut binary_type_unpack);

                    // Record position of data start (right after this line).
                    data_start = inner.stream_position().map_err(|e| {
                        OneError::Parse {
                            line: line_number,
                            message: format!("failed to get position: {e}"),
                        }
                    })?;

                    // Seek to footer: read offset from last 8 bytes.
                    inner
                        .seek(SeekFrom::End(-8))
                        .map_err(|e| OneError::Parse {
                            line: line_number,
                            message: format!("failed to seek to footer offset: {e}"),
                        })?;

                    let mut offset_buf = [0u8; 8];
                    inner.read_exact(&mut offset_buf).map_err(|e| {
                        OneError::Parse {
                            line: line_number,
                            message: format!("failed to read footer offset: {e}"),
                        }
                    })?;
                    footer_offset = if is_big_endian {
                        i64::from_be_bytes(offset_buf)
                    } else {
                        i64::from_le_bytes(offset_buf)
                    } as u64;

                    // Seek to footer start and parse it.
                    inner
                        .seek(SeekFrom::Start(footer_offset))
                        .map_err(|e| OneError::Parse {
                            line: line_number,
                            message: format!("failed to seek to footer: {e}"),
                        })?;

                    parse_footer(
                        &mut inner,
                        is_big_endian,
                        &mut counts,
                        &mut indices,
                        &mut codecs,
                        line_number,
                    )?;

                    // Seek back to data start.
                    inner
                        .seek(SeekFrom::Start(data_start))
                        .map_err(|e| OneError::Parse {
                            line: line_number,
                            message: format!("failed to seek to data: {e}"),
                        })?;

                    break; // done with header parsing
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

        // Hand the data section to the frame reader, if the prolog said so.
        // `data_start` and `footer_offset` bound it exactly, which is how we
        // avoid the zstd convention of finding the seek table at end-of-file
        // — here the ONEcode footer sits after it.
        let inner = match zstd_frame_size {
            None => Source::Plain(inner),
            #[cfg(feature = "zstd")]
            Some(_) => Source::Framed(Box::new(
                codec::zstd_frames::SeekableReader::new(
                    inner,
                    data_start,
                    footer_offset.saturating_sub(data_start),
                )?,
            )),
            #[cfg(not(feature = "zstd"))]
            Some(_) => {
                return Err(OneError::Codec(
                    "file has a zstd-compressed data section, but onelib was \
                     built without the `zstd` feature"
                        .to_string(),
                ));
            }
        };

        Ok(Self {
            inner,
            file_type: primary_name,
            sub_type,
            version_major: major,
            version_minor: minor,
            schema_entry,
            given_counts: counts,
            accum_counts: HashMap::new(),
            is_binary,
            is_big_endian,
            binary_type_unpack,
            indices,
            codecs,
            data_start,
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
        if self.is_binary {
            self.read_line_binary()
        } else {
            self.read_line_ascii()
        }
    }

    /// Whether this file is in binary format.
    pub fn is_binary(&self) -> bool {
        self.is_binary
    }

    /// Seek to the *i*-th object of the given line type (1-indexed).
    /// Only works on binary files with indices.
    ///
    /// Pass `i = 0` to seek to the start of the data section.
    pub fn goto(&mut self, line_type: u8, i: i64) -> Result<()> {
        if !self.is_binary {
            return Err(OneError::NotBinary {
                operation: "goto".to_string(),
            });
        }

        if i == 0 {
            let at = self.data_offset(self.data_start);
            self.inner
                .seek(SeekFrom::Start(at))
                .map_err(|e| OneError::Parse {
                    line: 0,
                    message: format!("goto: seek failed: {e}"),
                })?;
            return Ok(());
        }

        let idx = self.indices.get(&line_type).ok_or_else(|| {
            OneError::Parse {
                line: 0,
                message: format!(
                    "goto: no index for line type '{}'",
                    line_type as char
                ),
            }
        })?;

        let pos = *idx.get(i as usize).ok_or_else(|| OneError::Parse {
            line: 0,
            message: format!(
                "goto: index {i} out of range (max {})",
                idx.len() - 1
            ),
        })?;

        let at = self.data_offset(pos as u64);
        self.inner
            .seek(SeekFrom::Start(at))
            .map_err(|e| OneError::Parse {
                line: 0,
                message: format!("goto: seek failed: {e}"),
            })?;

        Ok(())
    }

    /// Translate a file offset into a position in the current source.
    ///
    /// Index entries are offsets into the *uncompressed* view of the file.
    /// On a plain file that is the physical position; on a framed one the
    /// frame reader's coordinates start at the data section, so the
    /// prolog's length comes off. This is the whole of what framing costs
    /// the index — no format change, one subtraction.
    fn data_offset(&self, absolute: u64) -> u64 {
        #[cfg(feature = "zstd")]
        if matches!(self.inner, Source::Framed(_)) {
            return absolute.saturating_sub(self.data_start);
        }
        absolute
    }

    // --- ASCII reading ---

    fn read_line_ascii(&mut self) -> Result<Option<u8>> {
        let mut line_buf = String::new();
        let bytes_read =
            self.inner
                .read_line(&mut line_buf)
                .map_err(|e| OneError::Parse {
                    line: self.line_number + 1,
                    message: format!("failed to read line: {e}"),
                })?;

        if bytes_read == 0 {
            return Ok(None);
        }

        self.line_number += 1;
        let line = line_buf.trim_end_matches('\n').trim_end_matches('\r');

        if line.is_empty() {
            return Ok(None);
        }

        let t = line.as_bytes()[0];
        if !t.is_ascii_alphabetic() {
            return Ok(None);
        }

        self.line_type = Some(t);

        let li = self.schema_entry.info.get(&t).ok_or_else(|| {
            OneError::Parse {
                line: self.line_number,
                message: format!("unknown line type '{}'", t as char),
            }
        })?;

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
                        self.list_buf.push(0);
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

        let list_field = li.list_field;
        self.update_counts(t, list_field);
        Ok(Some(t))
    }

    // --- binary reading ---

    fn read_line_binary(&mut self) -> Result<Option<u8>> {
        // Read the code byte.
        let mut code_buf = [0u8; 1];
        match self.inner.read_exact(&mut code_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(None);
            }
            Err(e) => {
                return Err(OneError::Parse {
                    line: self.line_number + 1,
                    message: format!("failed to read binary code byte: {e}"),
                });
            }
        }

        let code = code_buf[0];

        // Check for end-of-data markers.
        if code == b'\n' || code == 0 {
            return Ok(None);
        }

        // ASCII line in binary file (footer count lines are ASCII).
        if code < 0x80 {
            // Put it back and let the ASCII path handle it.
            // This handles footer lines like "# S 10" that appear in the
            // data stream (shouldn't happen if we're reading correctly,
            // but be defensive).
            return Ok(None);
        }

        self.line_number += 1;

        // Decode the line type from the code byte.
        let compressed = code & 0x01 != 0;
        let t = self.binary_type_unpack[code as usize];
        if t == 0 {
            return Err(OneError::Parse {
                line: self.line_number,
                message: format!("unknown binary code byte: {code:#04x}"),
            });
        }

        self.line_type = Some(t);

        let li = self.schema_entry.info.get(&t).ok_or_else(|| {
            OneError::Parse {
                line: self.line_number,
                message: format!(
                    "no schema for line type '{}' (code {code:#04x})",
                    t as char
                ),
            }
        })?;

        // Clone what we need to avoid holding a borrow on self.
        let field_types = li.field_types.clone();
        let list_field = li.list_field;
        let list_ft = list_field.map(|i| field_types[i]);

        self.fields.clear();
        self.list_buf.clear();
        self.string_list_offsets.clear();
        self.comment_buf = None;

        // Read fields according to schema.
        let mut list_len: i64 = 0;

        for &ft in &field_types {
            match ft {
                FieldType::Int => {
                    let val = codec::ltf::read(&mut self.inner).map_err(|e| {
                        OneError::Parse {
                            line: self.line_number,
                            message: format!("failed to read INT field: {e}"),
                        }
                    })?;
                    self.fields.push(FieldValue::Int(val));
                }
                FieldType::Real => {
                    let mut buf = [0u8; 8];
                    self.inner.read_exact(&mut buf).map_err(|e| {
                        OneError::Parse {
                            line: self.line_number,
                            message: format!("failed to read REAL field: {e}"),
                        }
                    })?;
                    let val = f64::from_le_bytes(buf);
                    self.fields.push(FieldValue::Real(val));
                }
                FieldType::Char => {
                    let mut buf = [0u8; 1];
                    self.inner.read_exact(&mut buf).map_err(|e| {
                        OneError::Parse {
                            line: self.line_number,
                            message: format!("failed to read CHAR field: {e}"),
                        }
                    })?;
                    self.fields.push(FieldValue::Char(buf[0]));
                }
                FieldType::String
                | FieldType::Dna
                | FieldType::IntList
                | FieldType::RealList
                | FieldType::StringList => {
                    // List length is LTF-encoded.
                    let raw_len =
                        codec::ltf::read(&mut self.inner).map_err(|e| {
                            OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "failed to read list length: {e}"
                                ),
                            }
                        })?;
                    // For INT_LIST, the top 8 bits encode the excess bytes.
                    list_len = raw_len & 0x00ff_ffff_ffff_ffff;
                    self.fields.push(FieldValue::Int(list_len));
                }
            }
        }

        // Read list data if present.
        if let Some(ft) = list_ft {

            match ft {
                FieldType::Dna => {
                    if compressed {
                        // Compressed DNA: read nBits, then compressed data.
                        let n_bits =
                            codec::ltf::read(&mut self.inner).map_err(|e| {
                                OneError::Parse {
                                    line: self.line_number,
                                    message: format!(
                                        "failed to read DNA nBits: {e}"
                                    ),
                                }
                            })?;
                        let n_bytes = ((n_bits + 7) / 8) as usize;
                        let mut compressed_buf = vec![0u8; n_bytes];
                        self.inner
                            .read_exact(&mut compressed_buf)
                            .map_err(|e| OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "failed to read compressed DNA: {e}"
                                ),
                            })?;

                        // Decompress 2-bit DNA.
                        self.list_buf.resize(list_len as usize, 0);
                        codec::dna::decompress(
                            &compressed_buf,
                            list_len as usize,
                            &mut self.list_buf,
                        );
                    } else {
                        // Uncompressed DNA: raw characters.
                        self.list_buf.resize(list_len as usize, 0);
                        self.inner
                            .read_exact(&mut self.list_buf)
                            .map_err(|e| OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "failed to read DNA data: {e}"
                                ),
                            })?;
                    }
                }
                FieldType::String => {
                    if compressed {
                        let n_bits =
                            codec::ltf::read(&mut self.inner).map_err(|e| {
                                OneError::Parse {
                                    line: self.line_number,
                                    message: format!(
                                        "failed to read string nBits: {e}"
                                    ),
                                }
                            })? as usize;
                        let n_bytes = n_bits.div_ceil(8);
                        let mut compressed_buf = vec![0u8; n_bytes];
                        self.inner
                            .read_exact(&mut compressed_buf)
                            .map_err(|e| OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "failed to read compressed string: {e}"
                                ),
                            })?;

                        // Do not try to detect the uncompressed fallback from
                        // the bit count: a genuinely compressed string can land
                        // on any length, and mistaking one for raw bytes
                        // silently corrupts it. The fallback carries an
                        // explicit 0xFF marker byte, which `decode` handles —
                        // the 2-bit endianness prefix guarantees compressed
                        // data never starts with 0xFF.
                        if let Some(hc) = self.codecs.get(&t) {
                            self.list_buf.resize(list_len as usize, 0);
                            hc.decode(
                                n_bits,
                                &compressed_buf,
                                &mut self.list_buf,
                            );
                        } else {
                            return Err(OneError::Codec(format!(
                                "compressed string on line type '{}' \
                                 but no codec in footer",
                                t as char
                            )));
                        }
                    } else {
                        self.list_buf.resize(list_len as usize, 0);
                        self.inner
                            .read_exact(&mut self.list_buf)
                            .map_err(|e| OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "failed to read string data: {e}"
                                ),
                            })?;
                    }
                }
                FieldType::IntList if list_len > 0 => {
                        // First element is LTF-encoded.
                        let first =
                            codec::ltf::read(&mut self.inner).map_err(|e| {
                                OneError::Parse {
                                    line: self.line_number,
                                    message: format!(
                                        "failed to read INT_LIST first: {e}"
                                    ),
                                }
                            })?;

                        if list_len == 1 {
                            self.list_buf
                                .extend_from_slice(&first.to_le_bytes());
                        } else {
                            // Read byte width and compacted differences.
                            let mut bw_buf = [0u8; 1];
                            self.inner.read_exact(&mut bw_buf).map_err(
                                |e| OneError::Parse {
                                    line: self.line_number,
                                    message: format!(
                                        "failed to read INT_LIST byte width: {e}"
                                    ),
                                },
                            )?;
                            let byte_width = bw_buf[0];
                            let n_compacted =
                                (list_len as usize - 1) * byte_width as usize;
                            let mut compacted = vec![0u8; n_compacted];
                            self.inner.read_exact(&mut compacted).map_err(
                                |e| OneError::Parse {
                                    line: self.line_number,
                                    message: format!(
                                    "failed to read INT_LIST compacted: {e}"
                                ),
                                },
                            )?;

                            let values = codec::int_list::decompact(
                                first,
                                &compacted,
                                byte_width,
                                list_len as usize,
                                self.is_big_endian,
                            );
                            for v in &values {
                                self.list_buf
                                    .extend_from_slice(&v.to_le_bytes());
                            }
                        }
                }
                FieldType::IntList => {} // list_len == 0, nothing to read
                FieldType::RealList => {
                    let n_bytes = list_len as usize * 8;
                    self.list_buf.resize(n_bytes, 0);
                    self.inner.read_exact(&mut self.list_buf).map_err(
                        |e| OneError::Parse {
                            line: self.line_number,
                            message: format!(
                                "failed to read REAL_LIST data: {e}"
                            ),
                        },
                    )?;
                }
                FieldType::StringList => {
                    // Binary STRING_LIST: each string is length-prefixed.
                    for _ in 0..list_len {
                        let slen = codec::ltf::read(&mut self.inner)
                            .map_err(|e| OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "failed to read STRING_LIST len: {e}"
                                ),
                            })?
                            as usize;
                        self.string_list_offsets.push(self.list_buf.len());
                        let start = self.list_buf.len();
                        self.list_buf.resize(start + slen, 0);
                        self.inner
                            .read_exact(&mut self.list_buf[start..])
                            .map_err(|e| OneError::Parse {
                                line: self.line_number,
                                message: format!(
                                    "failed to read STRING_LIST data: {e}"
                                ),
                            })?;
                        self.list_buf.push(0); // null separator
                    }
                }
                _ => {} // non-list types handled above
            }
        }

        let list_field = li.list_field;
        self.update_counts(t, list_field);
        Ok(Some(t))
    }

    // --- shared helpers ---

    fn update_counts(&mut self, t: u8, list_field: Option<usize>) {
        let accum = self.accum_counts.entry(t).or_default();
        accum.count += 1;
        if let Some(list_idx) = list_field {
            let len = match &self.fields[list_idx] {
                FieldValue::Int(v) => *v,
                _ => 0,
            };
            if len > accum.max {
                accum.max = len;
            }
            accum.total += len;
        }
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
    pub fn list_len(&self) -> i64 {
        let li = self
            .schema_entry
            .info
            .get(&self.line_type.expect("no current line"))
            .expect("unknown line type");
        let idx = li.list_field.expect("line type has no list field");
        self.int_field(idx)
    }

    /// Get the raw list buffer bytes for the current line.
    pub fn list_bytes(&self) -> &[u8] {
        &self.list_buf
    }

    /// Get the string data for a String or DNA field.
    pub fn string(&self) -> &str {
        std::str::from_utf8(&self.list_buf).expect("invalid UTF-8 in string field")
    }

    /// Get the DNA characters for a DNA field.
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
        self.given_counts.get(&line_type)
    }

    /// Accumulated counts for a line type (updated as lines are read).
    pub fn accum_counts(&self, line_type: u8) -> Option<&LineCounts> {
        self.accum_counts.get(&line_type)
    }

    /// Header comment lines.
    pub fn header_comments(&self) -> &[String] {
        &self.header_comments
    }

    /// The schema entry describing this file's line types.
    pub fn schema(&self) -> &SchemaEntry {
        &self.schema_entry
    }

    /// Object indices for a line type (binary files only).
    pub fn index(&self, line_type: u8) -> Option<&[i64]> {
        self.indices.get(&line_type).map(|v| v.as_slice())
    }
}

// --- binary type table ---

/// Build the binary code byte → ASCII line type lookup table.
fn build_unpack_table(schema: &SchemaEntry, table: &mut [u8; 256]) {
    table.fill(0);

    for &lt in schema.info.keys() {
        let code = binary_type_pack(lt);
        // Two entries: one without compression flag, one with.
        table[code as usize] = lt;
        table[(code | 0x01) as usize] = lt;
    }
}

/// Compute the binary code byte for an ASCII line type character.
fn binary_type_pack(lt: u8) -> u8 {
    let idx = if lt.is_ascii_uppercase() {
        (lt - b'A') as u16
    } else if lt.is_ascii_lowercase() {
        (26 + lt - b'a') as u16
    } else {
        // Special characters — shouldn't appear as data line types.
        return 0;
    };
    ((idx << 1) | 0x80) as u8
}

// --- footer parsing ---

/// Parse the binary footer (count lines, index lines, codec lines).
///
/// The footer contains a mix of ASCII lines (counts, stats) and binary
/// lines (indices, codecs). We read byte-by-byte to handle this.
fn parse_footer<R: Read + Seek>(
    reader: &mut BufReader<R>,
    is_big_endian: bool,
    counts: &mut HashMap<u8, LineCounts>,
    indices: &mut HashMap<u8, Vec<i64>>,
    codecs: &mut HashMap<u8, HuffmanCodec>,
    base_line: i64,
) -> Result<()> {
    loop {
        // Peek at the first byte to determine line type.
        let mut first = [0u8; 1];
        match reader.read_exact(&mut first) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                return Err(OneError::Parse {
                    line: base_line,
                    message: format!("failed to read footer byte: {e}"),
                });
            }
        }

        let b = first[0];

        if b == b'^' {
            // End of footer marker. Consume the newline and stop.
            let mut nl = [0u8; 1];
            let _ = reader.read_exact(&mut nl);
            break;
        }

        if b >= 0x80 {
            // Binary footer line (index or codec).
            // Determine what kind based on the code byte.
            // The & (index) binary code is 0xea (or 0xeb with compression).
            // The ; (codec) binary code is 0xa4 (or 0xa5).
            // For now, we parse index lines and skip codec lines.
            let line_kind = b & 0xfe; // strip compression bit

            if line_kind == binary_type_pack_special(b'&') {
                // Index line: CHAR field (1 byte) + INT_LIST.
                let mut lt_buf = [0u8; 1];
                reader.read_exact(&mut lt_buf).map_err(|e| {
                    OneError::Parse {
                        line: base_line,
                        message: format!("failed to read index line type: {e}"),
                    }
                })?;
                let lt_byte = lt_buf[0];

                // Read list length.
                let len = codec::ltf::read(reader).map_err(|e| {
                    OneError::Parse {
                        line: base_line,
                        message: format!("failed to read index length: {e}"),
                    }
                })? as usize;

                // Read the index data: first element + compacted rest.
                let mut idx = Vec::with_capacity(len);
                if len > 0 {
                    let first_val =
                        codec::ltf::read(reader).map_err(|e| {
                            OneError::Parse {
                                line: base_line,
                                message: format!(
                                    "failed to read index first: {e}"
                                ),
                            }
                        })?;
                    idx.push(first_val);

                    if len > 1 {
                        let mut bw_buf = [0u8; 1];
                        reader.read_exact(&mut bw_buf).map_err(|e| {
                            OneError::Parse {
                                line: base_line,
                                message: format!(
                                    "failed to read index byte width: {e}"
                                ),
                            }
                        })?;
                        let byte_width = bw_buf[0];
                        let n_compacted = (len - 1) * byte_width as usize;
                        let mut compacted = vec![0u8; n_compacted];
                        reader.read_exact(&mut compacted).map_err(|e| {
                            OneError::Parse {
                                line: base_line,
                                message: format!(
                                    "failed to read index data: {e}"
                                ),
                            }
                        })?;

                        idx = codec::int_list::decompact(
                            first_val,
                            &compacted,
                            byte_width,
                            len,
                            is_big_endian,
                        );
                    }
                }

                indices.insert(lt_byte, idx);
            } else if line_kind == binary_type_pack_special(b';') {
                // Codec line: CHAR (line type) + STRING (serialised codec).
                let mut lt_buf = [0u8; 1];
                reader.read_exact(&mut lt_buf).map_err(|e| {
                    OneError::Parse {
                        line: base_line,
                        message: format!("failed to read codec line type: {e}"),
                    }
                })?;
                let lt_byte = lt_buf[0];

                let str_len =
                    codec::ltf::read(reader).map_err(|e| {
                        OneError::Parse {
                            line: base_line,
                            message: format!(
                                "failed to read codec string len: {e}"
                            ),
                        }
                    })? as usize;
                let mut codec_data = vec![0u8; str_len];
                reader.read_exact(&mut codec_data).map_err(|e| {
                    OneError::Parse {
                        line: base_line,
                        message: format!(
                            "failed to read codec data: {e}"
                        ),
                    }
                })?;

                let hc = HuffmanCodec::deserialise(&codec_data);
                codecs.insert(lt_byte, hc);
            } else {
                // Unknown binary footer line — log a warning.
                tracing::warn!(
                    "unknown binary footer code byte: {b:#04x}"
                );
            }
        } else {
            // ASCII footer line — read until newline.
            let mut line_bytes = vec![b];
            loop {
                let mut next = [0u8; 1];
                match reader.read_exact(&mut next) {
                    Ok(()) => {
                        if next[0] == b'\n' {
                            break;
                        }
                        line_bytes.push(next[0]);
                    }
                    Err(_) => break,
                }
            }

            let line = String::from_utf8_lossy(&line_bytes);

            match b {
                b'#' => {
                    let (c, val) = parse_stat_line(&line, base_line)?;
                    counts.entry(c).or_default().count = val;
                }
                b'@' => {
                    let (c, val) = parse_stat_line(&line, base_line)?;
                    counts.entry(c).or_default().max = val;
                }
                b'+' => {
                    let (c, val) = parse_stat_line(&line, base_line)?;
                    counts.entry(c).or_default().total = val;
                }
                b'%' | b'.' => {
                    // Group stats or comment — ignore for now.
                }
                _ => {
                    // Other ASCII footer line — ignore.
                }
            }
        }
    }

    Ok(())
}

/// Compute binary code byte for special (non-alphabetic) line types.
///
/// From ONElib.c lines 196–199:
/// - `;` → (52 << 1) | 0x80 = 0xe8
/// - `&` → (53 << 1) | 0x80 = 0xea
/// - `/` → (54 << 1) | 0x80 = 0xec
/// - `.` → (55 << 1) | 0x80 = 0xee
fn binary_type_pack_special(ch: u8) -> u8 {
    match ch {
        b';' => 0xe8,
        b'&' => 0xea,
        b'/' => 0xec,
        b'.' => 0xee,
        _ => 0,
    }
}

// --- internal ASCII parsing helpers ---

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

    let type_name = tokens[2].to_string();
    let major: i32 = tokens[3].parse().map_err(|_| OneError::Parse {
        line: 1,
        message: format!("invalid major version: {}", tokens[3]),
    })?;
    let minor: i32 = tokens
        .get(4)
        .unwrap_or(&"0")
        .parse()
        .map_err(|_| OneError::Parse {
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
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 10 {
        return Err(OneError::Parse {
            line: line_number,
            message: format!("provenance line too short: {line}"),
        });
    }

    let date = tokens[tokens.len() - 1].to_string();

    let cmd_len: usize = tokens[6].parse().map_err(|_| OneError::Parse {
        line: line_number,
        message: format!("invalid command length: {}", tokens[6]),
    })?;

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

/// Check that the file's embedded schema is compatible with an external schema.
///
/// Every line type defined in the file must also exist in the external schema
/// with the same field types in the same order. The external schema may define
/// additional line types that the file does not use — that is fine.
fn validate_schema(
    file_schema: &SchemaEntry,
    ext_schema: &SchemaEntry,
    _file_type: Option<&str>,
) -> Result<()> {
    for (&lt, file_li) in &file_schema.info {
        let Some(ext_li) = ext_schema.info.get(&lt) else {
            return Err(OneError::Schema(format!(
                "file defines line type '{}' not present in external schema",
                lt as char,
            )));
        };
        if file_li.field_types != ext_li.field_types {
            return Err(OneError::Schema(format!(
                "field type mismatch for line type '{}': file has {:?}, schema has {:?}",
                lt as char,
                file_li.field_types,
                ext_li.field_types,
            )));
        }
        if file_li.is_object != ext_li.is_object {
            return Err(OneError::Schema(format!(
                "line type '{}' is {} in file but {} in schema",
                lt as char,
                if file_li.is_object { "object" } else { "data" },
                if ext_li.is_object { "object" } else { "data" },
            )));
        }
    }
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
    let end = s.find([' ', '\t', '\n']).unwrap_or(s.len());
    let token = &s[..end];
    let val: i64 = token.parse().map_err(|_| OneError::Parse {
        line: line_number,
        message: format!("expected integer, got '{token}'"),
    })?;
    Ok((val, &s[end..]))
}

fn parse_real_field(s: &str, line_number: i64) -> Result<(f64, &str)> {
    let end = s.find([' ', '\t', '\n']).unwrap_or(s.len());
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
    use crate::writer::OneWriter;
    use std::io::Cursor;

    fn open_test_file(name: &str) -> OneReader<std::io::Cursor<Vec<u8>>> {
        let path = format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"));
        let data = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
        OneReader::open(Cursor::new(data), None, None).unwrap()
    }

    /// Read the ASCII small.seq fixture and rewrite it as binary in memory.
    fn make_binary_small_seq() -> OneReader<Cursor<Vec<u8>>> {
        let mut ascii = open_test_file("small.seq");
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer =
                OneWriter::from_reader(&mut buf, &ascii, true).unwrap();
            while let Some(t) = ascii.read_line().unwrap() {
                let li = ascii.schema().info.get(&t).unwrap();
                for (i, ft) in li.field_types.iter().enumerate() {
                    if !ft.is_list() {
                        match ft {
                            FieldType::Int => writer.set_int(i, ascii.int_field(i)),
                            FieldType::Real => writer.set_real(i, ascii.real_field(i)),
                            FieldType::Char => writer.set_char(i, ascii.char_field(i)),
                            _ => {}
                        }
                    }
                }
                let list_data = if li.list_field.is_some() {
                    Some(ascii.list_buf.as_slice())
                } else {
                    None
                };
                writer.write_line(t, list_data).unwrap();
            }
            writer.close().unwrap();
        }
        buf.set_position(0);
        OneReader::open(buf, None, None).unwrap()
    }

    // --- ASCII tests ---

    #[test]
    fn read_small_seq_header() {
        let reader = open_test_file("small.seq");

        assert_eq!(reader.file_type, "seq");
        assert_eq!(reader.version_major, 2);
        assert_eq!(reader.version_minor, 1);
        assert!(reader.sub_type.is_none());
        assert!(!reader.is_binary);

        assert!(reader.schema_entry.info.contains_key(&b'S'));
        assert!(reader.schema_entry.info.contains_key(&b'I'));
        assert!(reader.schema_entry.info[&b'S'].is_object);
        assert!(!reader.schema_entry.info[&b'I'].is_object);

        assert_eq!(reader.provenance.len(), 2);
        assert_eq!(reader.provenance[0].program, "seqio");
        assert_eq!(reader.provenance[0].version, "1.0");
        assert_eq!(reader.provenance[1].program, "ONEview");

        assert_eq!(reader.given_counts(b'S').unwrap().count, 10);
        assert_eq!(reader.given_counts(b'S').unwrap().max, 72);
        assert_eq!(reader.given_counts(b'S').unwrap().total, 577);
        assert_eq!(reader.given_counts(b'I').unwrap().count, 10);
    }

    #[test]
    fn read_small_seq_data() {
        let mut reader = open_test_file("small.seq");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.list_len(), 51);
        assert_eq!(
            reader.dna_chars(),
            "cttagtagcgatattagttaataaaggtaaattcaaatgcgagtggtagat"
        );

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'I'));
        assert_eq!(reader.list_len(), 4);
        assert_eq!(reader.string(), "seq1");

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

        let t = reader.read_line().unwrap();
        assert_eq!(t, None);
    }

    #[test]
    fn read_t2_seq() {
        let mut reader = open_test_file("t2.seq");
        assert_eq!(reader.file_type, "seq");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b's'));
        assert_eq!(reader.int_field(0), 20);
        assert_eq!(reader.string(), "scaf1");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'n'));
        assert_eq!(reader.int_field(0), 2);

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.list_len(), 8);
        assert_eq!(reader.dna_chars(), "acgtacgt");

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'n'));
        assert_eq!(reader.int_field(0), 4);

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.dna_chars(), "tcgatt");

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
        assert_eq!(reader.provenance[0].command, "./seqconvert -1 small.fa");
        assert_eq!(reader.provenance[0].date, "2023-07-18_17:39:10");
    }

    // --- binary tests (generated from ASCII fixture) ---

    #[test]
    fn read_binary_header() {
        let reader = make_binary_small_seq();

        assert_eq!(reader.file_type, "seq");
        assert_eq!(reader.version_major, 2);
        assert_eq!(reader.version_minor, 1);
        assert!(reader.is_binary);

        assert!(reader.schema_entry.info.contains_key(&b'S'));
        assert!(reader.schema_entry.info.contains_key(&b'I'));

        // Footer counts should be present.
        assert_eq!(reader.given_counts(b'S').unwrap().count, 10);
        assert_eq!(reader.given_counts(b'S').unwrap().max, 72);
        assert_eq!(reader.given_counts(b'S').unwrap().total, 577);
        assert_eq!(reader.given_counts(b'I').unwrap().count, 10);
    }

    #[test]
    fn read_binary_data() {
        let mut reader = make_binary_small_seq();

        // First line: S (DNA sequence) — should match the ASCII version.
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.list_len(), 51);
        assert_eq!(
            reader.dna_chars(),
            "cttagtagcgatattagttaataaaggtaaattcaaatgcgagtggtagat"
        );

        // Second line: I (identifier).
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'I'));
        assert_eq!(reader.string(), "seq1");

        // Read all lines and count.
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

    // --- schema validation tests ---

    #[test]
    fn validate_matching_schema_succeeds() {
        let schema = Schema::from_text("P 3 seq\nO S 1 3 DNA\nD I 1 6 STRING\n").unwrap();
        let path = format!("{}/tests/data/small.seq", env!("CARGO_MANIFEST_DIR"));
        let data = std::fs::read(&path).unwrap();
        let reader = OneReader::open(Cursor::new(data), Some(&schema), None);
        assert!(reader.is_ok());
    }

    #[test]
    fn validate_mismatched_field_type_fails() {
        // External schema says I has INT, but file has STRING.
        let schema = Schema::from_text("P 3 seq\nO S 1 3 DNA\nD I 1 3 INT\n").unwrap();
        let path = format!("{}/tests/data/small.seq", env!("CARGO_MANIFEST_DIR"));
        let data = std::fs::read(&path).unwrap();
        let err = OneReader::open(Cursor::new(data), Some(&schema), None).err().unwrap();
        let msg = format!("{err}");
        assert!(msg.contains("field type mismatch"), "got: {msg}");
    }

    #[test]
    fn validate_missing_line_type_fails() {
        // External schema has S but not I — file defines I.
        let schema = Schema::from_text("P 3 seq\nO S 1 3 DNA\n").unwrap();
        let path = format!("{}/tests/data/small.seq", env!("CARGO_MANIFEST_DIR"));
        let data = std::fs::read(&path).unwrap();
        let err = OneReader::open(Cursor::new(data), Some(&schema), None).err().unwrap();
        let msg = format!("{err}");
        assert!(msg.contains("not present in external schema"), "got: {msg}");
    }

    #[test]
    fn validate_extra_ext_line_type_ok() {
        // External schema has S, I, and an extra Q — that's fine.
        let schema =
            Schema::from_text("P 3 seq\nO S 1 3 DNA\nD I 1 6 STRING\nD Q 1 6 STRING\n")
                .unwrap();
        let path = format!("{}/tests/data/small.seq", env!("CARGO_MANIFEST_DIR"));
        let data = std::fs::read(&path).unwrap();
        let reader = OneReader::open(Cursor::new(data), Some(&schema), None);
        assert!(reader.is_ok());
    }

    #[test]
    fn binary_ascii_data_match() {
        // Verify that binary and ASCII files produce identical data.
        let mut ascii_reader = open_test_file("small.seq");
        let mut binary_reader = make_binary_small_seq();

        loop {
            let a = ascii_reader.read_line().unwrap();
            let b = binary_reader.read_line().unwrap();
            assert_eq!(a, b, "line type mismatch");

            match (a, b) {
                (None, None) => break,
                (Some(at), Some(bt)) => {
                    assert_eq!(at, bt);
                    let li = ascii_reader.schema_entry.info.get(&at).unwrap();
                    if li.list_field.is_some() {
                        assert_eq!(
                            ascii_reader.list_len(),
                            binary_reader.list_len(),
                            "list_len mismatch on line type '{}'",
                            at as char
                        );
                        // Compare actual list data.
                        assert_eq!(
                            ascii_reader.list_buf,
                            binary_reader.list_buf,
                            "list data mismatch on line type '{}'",
                            at as char
                        );
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}
