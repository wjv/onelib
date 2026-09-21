//! Writer for ONEcode files (ASCII and binary).
//!
//! Writes ONEcode files in both ASCII and binary formats, including the
//! prolog, data lines, and (for binary) the footer with indices and codecs.

use std::collections::{HashMap, HashSet};
use std::io::{Seek, SeekFrom, Write};

use crate::codec;
use crate::codec::huffman::HuffmanCodec;
use crate::error::{OneError, Result};
use crate::reader::{OneReader, VERSION_MAJOR, VERSION_MINOR};
use crate::schema::{LineInfo, SchemaEntry};
use crate::types::{FieldType, LineCounts, Provenance, Reference};

/// Default number of bytes to accumulate before building a Huffman codec.
const CODEC_TRAINING_SIZE: usize = 100_000;

/// Whether to Huffman-code STRING fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HuffmanMode {
    /// Decide from the output: on for plain binary.
    ///
    /// This is a distinct variant rather than a synonym for [`Self::On`]
    /// because it is where "off when an outer compressor is in use" will
    /// attach. Huffman output is near-maximum-entropy, so it destroys the
    /// cross-record redundancy a general-purpose compressor feeds on —
    /// measured at 8% worse at `zstd -19` on real aDNA data.
    #[default]
    Auto,
    On,
    Off,
}

/// Which first-stage codecs the writer applies.
///
/// Defaults follow measurement rather than convention; see the codec
/// comparison in the project's design notes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecOptions {
    pub huffman: HuffmanMode,
    /// Pack DNA two bits per base. Worth 7–9% even under an outer
    /// compressor, because it is structural packing rather than entropy
    /// coding — it hands the compressor less data of the same shape.
    ///
    /// Turning this off stores DNA as raw bytes, which is lossless: it
    /// preserves `N`, IUPAC ambiguity codes and letter case, all of which
    /// 2-bit packing discards.
    pub dna_2bit: bool,

    /// Permit DNA fields to contain bases that 2-bit packing cannot encode.
    ///
    /// The writer refuses them by default, because packing turns `N` and
    /// the IUPAC codes into a confident `A`. Set this when the caller
    /// records the exceptions out of band — see
    /// [`crate::codec::dna::non_acgt_runs`] — so that packing's loss is
    /// repaired on read. The line type carrying those records is a schema
    /// convention, not part of the format, which is why the library
    /// supplies the mechanism and leaves the policy to the caller.
    pub dna_exceptions: bool,

    /// Compress the data section with zstd seekable frames.
    ///
    /// The prolog and footer stay in the clear, so `head` still shows the
    /// schema and provenance and the index is still readable without
    /// decompressing anything.
    #[cfg(feature = "zstd")]
    pub zstd: Option<ZstdOptions>,
}

/// Settings for data-section framing.
#[cfg(feature = "zstd")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZstdOptions {
    /// Uncompressed bytes per frame. Larger compresses better; smaller
    /// makes a single random access cheaper.
    pub frame_size: usize,
    pub level: i32,
}

#[cfg(feature = "zstd")]
impl Default for ZstdOptions {
    fn default() -> Self {
        Self {
            frame_size: codec::zstd_frames::DEFAULT_FRAME_SIZE,
            level: 19,
        }
    }
}

impl Default for CodecOptions {
    fn default() -> Self {
        Self {
            huffman: HuffmanMode::Auto,
            dna_2bit: true,
            dna_exceptions: false,
            #[cfg(feature = "zstd")]
            zstd: None,
        }
    }
}

impl CodecOptions {
    /// Whether frames are in use — `Auto` consults this.
    fn framed(self) -> bool {
        #[cfg(feature = "zstd")]
        {
            self.zstd.is_some()
        }
        #[cfg(not(feature = "zstd"))]
        {
            false
        }
    }

    fn huffman_enabled(self) -> bool {
        match self.huffman {
            // Huffman output is near-maximum-entropy, which starves the
            // outer compressor's match finder — measured 8% worse at
            // `zstd -19` on real aDNA data. So `Auto` means "on, unless
            // something better placed is already compressing".
            HuffmanMode::Auto => !self.framed(),
            HuffmanMode::On => true,
            HuffmanMode::Off => false,
        }
    }
}

/// Where the writer's bytes currently go.
///
/// The prolog and footer are written in the clear; only the data section
/// between them is framed. Making the sink switchable — rather than
/// redirecting every write site — keeps `write_line_binary` untouched and
/// confines the compression to two transitions: on at the `$` marker, off
/// before the footer.
struct Sink<W: Write + Seek> {
    out: W,
    /// `Some` only between the `$` marker and the footer, and only when
    /// framing is enabled.
    #[cfg(feature = "zstd")]
    frames: Option<codec::zstd_frames::SeekableWriter>,
}

impl<W: Write + Seek> Sink<W> {
    fn plain(out: W) -> Self {
        Self {
            out,
            #[cfg(feature = "zstd")]
            frames: None,
        }
    }

    fn into_inner(self) -> W {
        self.out
    }

    /// True while writes are being framed.
    fn framing(&self) -> bool {
        #[cfg(feature = "zstd")]
        {
            self.frames.is_some()
        }
        #[cfg(not(feature = "zstd"))]
        {
            false
        }
    }
}

impl<W: Write + Seek> Write for Sink<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        #[cfg(feature = "zstd")]
        if let Some(frames) = &mut self.frames {
            return frames.write(data);
        }
        self.out.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // Never flushes frames: they are cut at record boundaries only, so
        // that a line can never be split across two of them.
        self.out.flush()
    }
}

impl<W: Write + Seek> Seek for Sink<W> {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        // A position inside a framed data section is an uncompressed
        // offset, tracked in `bytes_written`; the physical position is
        // meaningless there and is never wanted.
        if self.framing() {
            return Err(std::io::Error::other(
                "cannot seek while the data section is being compressed",
            ));
        }
        self.out.seek(from)
    }
}


/// A field value to be written.
#[derive(Debug, Clone)]
enum FieldSlot {
    Int(i64),
    Real(f64),
    Char(u8),
    Empty,
}

impl FieldSlot {
    fn as_int(&self) -> Result<i64> {
        match self {
            FieldSlot::Int(v) => Ok(*v),
            _ => Err(OneError::Usage(format!("expected Int field, got {self:?}"))),
        }
    }

    fn as_real(&self) -> Result<f64> {
        match self {
            FieldSlot::Real(v) => Ok(*v),
            _ => Err(OneError::Usage(format!("expected Real field, got {self:?}"))),
        }
    }

    fn as_char(&self) -> Result<u8> {
        match self {
            FieldSlot::Char(v) => Ok(*v),
            _ => Err(OneError::Usage(format!("expected Char field, got {self:?}"))),
        }
    }
}

/// Writer for ONEcode files.
///
/// Writes ONEcode files in ASCII or binary format. The prolog (header)
/// is written lazily on the first `write_line()` call (or on `close()`
/// for empty files). This allows provenance and references to be added
/// after construction but before any data is written.
pub struct OneWriter<W: Write + Seek> {
    inner: Sink<W>,
    schema_entry: SchemaEntry,
    fields: Vec<FieldSlot>,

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

    // Binary mode state.
    is_binary: bool,
    is_big_endian: bool,
    data_start: u64,
    bytes_written: u64,
    indices: HashMap<u8, Vec<i64>>,
    codecs: HashMap<u8, HuffmanCodec>,
    codec_built: HashSet<u8>,
    codec_tack: HashMap<u8, usize>,
    codec_opts: CodecOptions,
}

impl<W: Write + Seek> OneWriter<W> {
    /// Create a new writer for the given primary file type.
    ///
    /// The prolog is not written immediately — it is deferred until the
    /// first `write_line()` call (or `close()` for empty files). This
    /// allows calling `add_provenance()` and `add_reference()` after
    /// construction.
    pub fn new(
        writer: W,
        schema: &SchemaEntry,
        sub_type: Option<&str>,
        is_binary: bool,
    ) -> Result<Self> {
        let n_field_max = schema
            .info
            .values()
            .map(|li| li.field_types.len())
            .max()
            .unwrap_or(0);

        let mut codecs = HashMap::new();
        if is_binary {
            // Initialise training codecs for line types with STRING fields.
            for (&lt, li) in &schema.info {
                if let Some(idx) = li.list_field
                    && li.field_types[idx] == FieldType::String
                {
                    codecs.insert(lt, HuffmanCodec::new());
                }
            }
        }

        Ok(Self {
            inner: Sink::plain(writer),
            schema_entry: schema.clone(),
            fields: vec![FieldSlot::Empty; n_field_max],
            counts: HashMap::new(),
            prolog_written: false,
            provenance: Vec::new(),
            references: Vec::new(),
            deferred: Vec::new(),
            file_type: schema.primary.clone(),
            sub_type: sub_type.map(String::from),
            is_binary,
            is_big_endian: cfg!(target_endian = "big"),
            data_start: 0,
            bytes_written: 0,
            indices: HashMap::new(),
            codecs,
            codec_built: HashSet::new(),
            codec_tack: HashMap::new(),
            codec_opts: CodecOptions::default(),
        })
    }

    /// Create a writer inheriting schema and metadata from a reader.
    pub fn from_reader<R: std::io::Read + Seek>(
        writer: W,
        reader: &OneReader<R>,
        is_binary: bool,
    ) -> Result<Self> {
        Self::from_reader_with_provenance(writer, reader, is_binary, &[])
    }

    /// Create a writer from an existing reader, adding extra provenance.
    ///
    /// Like `from_reader`, but appends `extra_provenance` records to the
    /// provenance copied from the reader. Since prolog writing is deferred,
    /// you can also call `add_provenance()` after construction instead.
    pub fn from_reader_with_provenance<R: std::io::Read + Seek>(
        writer: W,
        reader: &OneReader<R>,
        is_binary: bool,
        extra_provenance: &[Provenance],
    ) -> Result<Self> {
        let schema = reader.schema().clone();
        let n_field_max = schema
            .info
            .values()
            .map(|li| li.field_types.len())
            .max()
            .unwrap_or(0);

        let mut codecs = HashMap::new();
        if is_binary {
            for (&lt, li) in &schema.info {
                if let Some(idx) = li.list_field
                    && li.field_types[idx] == FieldType::String
                {
                    codecs.insert(lt, HuffmanCodec::new());
                }
            }
        }

        // Copy header-declared counts from reader.
        let mut counts = HashMap::new();
        for &lt in schema.info.keys() {
            if let Some(given) = reader.given_counts(lt) {
                counts.insert(lt, given.clone());
            }
        }

        let mut provenance = reader.provenance().to_vec();
        provenance.extend_from_slice(extra_provenance);

        Ok(Self {
            inner: Sink::plain(writer),
            schema_entry: schema,
            fields: vec![FieldSlot::Empty; n_field_max],
            counts,
            prolog_written: false,
            provenance,
            references: reader.references().to_vec(),
            deferred: reader.deferred().to_vec(),
            file_type: reader.file_type.clone(),
            sub_type: reader.sub_type.clone(),
            is_binary,
            is_big_endian: cfg!(target_endian = "big"),
            data_start: 0,
            bytes_written: 0,
            indices: HashMap::new(),
            codecs,
            codec_built: HashSet::new(),
            codec_tack: HashMap::new(),
            codec_opts: CodecOptions::default(),
        })
    }

    /// Select which first-stage codecs to apply.
    ///
    /// Must be called before the first `write_line()`, since the prolog and
    /// the codec training both depend on it.
    pub fn with_codec_options(mut self, opts: CodecOptions) -> Self {
        self.codec_opts = opts;
        if !opts.huffman_enabled() {
            // No codecs means no training, so `codec_built` stays empty and
            // every STRING field is written raw.
            self.codecs.clear();
        }
        self
    }

    /// Add a provenance record. Must be called before `write_line`.
    pub fn add_provenance(&mut self, prov: Provenance) -> Result<()> {
        if self.prolog_written {
            return Err(OneError::Usage(
                "provenance must be added before writing data".to_string(),
            ));
        }
        self.provenance.push(prov);
        Ok(())
    }

    /// Add a reference record. Must be called before `write_line`.
    pub fn add_reference(&mut self, filename: &str, count: i64) -> Result<()> {
        if self.prolog_written {
            return Err(OneError::Usage(
                "references must be added before writing data".to_string(),
            ));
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
    ///
    /// The prolog is written automatically before the first data line.
    pub fn write_line(&mut self, line_type: u8, list: Option<&[u8]>) -> Result<()> {
        self.ensure_prolog()?;

        let li = self
            .schema_entry
            .info
            .get(&line_type)
            .ok_or_else(|| {
                OneError::Usage(format!("unknown line type '{}'", line_type as char))
            })?
            .clone();

        let list_len = if self.is_binary {
            self.write_line_binary(line_type, &li, list)?
        } else {
            self.write_line_ascii(line_type, &li, list)?
        };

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

    /// Write a comment on the current line (placeholder — not yet
    /// supported in either mode).
    pub fn write_comment(&mut self, _comment: &str) -> Result<()> {
        Ok(())
    }

    /// Finish writing, flush all data, and return the underlying writer.
    ///
    /// For binary mode, writes the footer (counts, indices, codecs,
    /// footer offset). ASCII header counts reflect only what was known
    /// at prolog-write time (correct for transcodes via `from_reader`,
    /// zero for fresh writes); binary footer counts are always correct.
    pub fn close(mut self) -> Result<W> {
        self.ensure_prolog()?;

        if self.is_binary {
            self.write_footer()?;
        }
        self.inner.flush().map_err(write_err)?;
        Ok(self.inner.into_inner())
    }

    /// Get the accumulated counts for a line type.
    pub fn counts(&self, line_type: u8) -> Option<&LineCounts> {
        self.counts.get(&line_type)
    }

    // --- prolog writing ---

    /// Write the prolog if it hasn't been written yet.
    fn ensure_prolog(&mut self) -> Result<()> {
        if !self.prolog_written {
            self.write_prolog()?;
        }
        Ok(())
    }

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

        // Schema lines. Reuse SchemaEntry::write_to so the dedup and
        // group-then-object emission logic lives in one place; prefix each
        // line with `~ ` and skip the leading P/S lines (the file type is
        // already on the 1-line above).
        let mut schema_text = String::new();
        self.schema_entry
            .write_to(&mut schema_text)
            .expect("writing to String cannot fail");
        for line in schema_text.lines() {
            if line.starts_with("P ") || line.starts_with("S ") {
                continue;
            }
            writeln!(self.inner, "~ {line}").map_err(write_err)?;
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

        // Count/max/total lines.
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

        if self.is_binary {
            // Compression declaration, before the binary marker so that it
            // is still part of the human-readable prolog.
            //
            // A `3`-line, not the `Z`-line first sketched: header lines must
            // be NON-alphabetic (the spec reserves letters for data lines),
            // so `Z` would be read as the start of the data section. `3`
            // continues the prolog's numeric series after `1` (primary type)
            // and `2` (subtype).
            #[cfg(feature = "zstd")]
            if let Some(z) = self.codec_opts.zstd {
                writeln!(self.inner, "3 4 zstd {}", z.frame_size)
                    .map_err(write_err)?;
            }

            // Binary marker.
            let big = if self.is_big_endian { 1 } else { 0 };
            writeln!(self.inner, "$ {big}").map_err(write_err)?;
            self.inner.flush().map_err(write_err)?;
            self.data_start = self.inner.stream_position().map_err(write_err)?;

            // From here to the footer, bytes go through the frame writer.
            //
            // Index entries stay exactly as they were: `data_start +
            // bytes_written` is an offset into the *uncompressed* view of
            // the file, which is precisely what the seek table resolves.
            // That is why framing needs no index format change.
            #[cfg(feature = "zstd")]
            if let Some(z) = self.codec_opts.zstd {
                self.inner.frames = Some(codec::zstd_frames::SeekableWriter::new(
                    z.frame_size,
                    z.level,
                ));
            }

            // Initialise index[0] for each object type.
            for (&lt, li) in &self.schema_entry.info {
                if li.is_object {
                    self.indices.insert(lt, vec![self.data_start as i64]);
                }
            }

            // Reset accumulated counts for binary — the footer will
            // contain the actual counts from writing, not the header
            // declarations.
            self.counts.clear();
        }

        self.prolog_written = true;
        Ok(())
    }

    // --- ASCII writing ---

    fn write_line_ascii(
        &mut self,
        line_type: u8,
        li: &LineInfo,
        list: Option<&[u8]>,
    ) -> Result<i64> {
        write!(self.inner, "{}", line_type as char).map_err(write_err)?;

        let mut list_len: i64 = 0;

        for (i, &ft) in li.field_types.iter().enumerate() {
            if ft.is_list() {
                let data = require_list(list)?;
                list_len = list_len_for(ft, data);
                write!(self.inner, " {list_len}").map_err(write_err)?;
                // List data is written after the field loop, per type.
                match ft {
                    FieldType::String | FieldType::Dna => {
                        write!(self.inner, " ").map_err(write_err)?;
                        self.inner.write_all(data).map_err(write_err)?;
                    }
                    FieldType::IntList => {
                        for chunk in data.chunks_exact(8) {
                            let val = i64::from_le_bytes(chunk.try_into().unwrap());
                            write!(self.inner, " {val}").map_err(write_err)?;
                        }
                    }
                    FieldType::RealList => {
                        for chunk in data.chunks_exact(8) {
                            let val = f64::from_le_bytes(chunk.try_into().unwrap());
                            write!(self.inner, " {val}").map_err(write_err)?;
                        }
                    }
                    FieldType::StringList => {
                        let strings = split_string_list(data);
                        for s in &strings {
                            write!(self.inner, " {} ", s.len()).map_err(write_err)?;
                            self.inner.write_all(s).map_err(write_err)?;
                        }
                    }
                    _ => {}
                }
            } else {
                match ft {
                    FieldType::Int => {
                        let val = self.fields[i].as_int()?;
                        write!(self.inner, " {val}").map_err(write_err)?;
                    }
                    FieldType::Real => {
                        let val = self.fields[i].as_real()?;
                        write!(self.inner, " {val}").map_err(write_err)?;
                    }
                    FieldType::Char => {
                        let val = self.fields[i].as_char()?;
                        write!(self.inner, " {}", val as char).map_err(write_err)?;
                    }
                    _ => {}
                }
            }
        }

        writeln!(self.inner).map_err(write_err)?;
        Ok(list_len)
    }

    // --- binary writing ---

    fn write_line_binary(
        &mut self,
        line_type: u8,
        li: &LineInfo,
        list: Option<&[u8]>,
    ) -> Result<i64> {
        let list_ft = li.list_field.map(|i| li.field_types[i]);
        let use_codec = match list_ft {
            Some(FieldType::Dna) => self.codec_opts.dna_2bit,
            Some(FieldType::String) => self.codec_built.contains(&line_type),
            _ => false,
        };

        // Refuse rather than corrupt: 2-bit packing maps anything outside
        // ACGT to 'A', which turns a no-call into a confident wrong base
        // call that nothing downstream can detect. A caller that records
        // the exceptions itself opts out of the check.
        if use_codec
            && list_ft == Some(FieldType::Dna)
            && !self.codec_opts.dna_exceptions
            && let Some(data) = list
            && let Some(pos) = data.iter().position(|&b| !codec::dna::is_2bit_base(b))
        {
            return Err(OneError::UnrepresentableBase {
                line_type: line_type as char,
                position: pos,
                base: data[pos] as char,
            });
        }

        // Record index entry for objects.
        if li.is_object {
            // An object starts here, so this is a legal place to end a
            // frame. Cutting only here guarantees a record never straddles
            // two frames, so one `goto` never needs more than one frame
            // decompressed.
            #[cfg(feature = "zstd")]
            if self.inner.frames.is_some() {
                let Sink { out, frames } = &mut self.inner;
                frames.as_mut().unwrap().boundary(out)?;
            }

            let pos = self.data_start + self.bytes_written;
            self.indices
                .entry(line_type)
                .or_default()
                .push(pos as i64);
        }

        // Type code byte.
        let mut type_code = binary_type_pack(line_type);
        if use_codec {
            type_code |= 0x01;
        }
        self.inner.write_all(&[type_code]).map_err(write_err)?;
        self.bytes_written += 1;

        // Write fields.
        let mut list_len: i64 = 0;
        for (i, &ft) in li.field_types.iter().enumerate() {
            if ft.is_list() {
                let data = require_list(list)?;
                list_len = list_len_for(ft, data);
                let n = codec::ltf::write(list_len, &mut self.inner)
                    .map_err(write_err)?;
                self.bytes_written += n as u64;
            } else {
                match ft {
                    FieldType::Int => {
                        let val = self.fields[i].as_int()?;
                        let n = codec::ltf::write(val, &mut self.inner)
                            .map_err(write_err)?;
                        self.bytes_written += n as u64;
                    }
                    FieldType::Real => {
                        let val = self.fields[i].as_real()?;
                        let bytes = if self.is_big_endian {
                            val.to_be_bytes()
                        } else {
                            val.to_le_bytes()
                        };
                        self.inner.write_all(&bytes).map_err(write_err)?;
                        self.bytes_written += 8;
                    }
                    FieldType::Char => {
                        let val = self.fields[i].as_char()?;
                        self.inner.write_all(&[val]).map_err(write_err)?;
                        self.bytes_written += 1;
                    }
                    _ => {}
                }
            }
        }

        // Write list data.
        if let Some(ft) = list_ft {
            let data = list.unwrap_or(&[]);
            if list_len > 0 {
                match ft {
                    FieldType::Dna => {
                        if use_codec {
                            // 2-bit DNA compression.
                            let compressed_len = data.len().div_ceil(4);
                            let mut compressed = vec![0u8; compressed_len];
                            codec::dna::compress(data, &mut compressed);
                            let n_bits = (data.len() * 2) as i64;
                            let n = codec::ltf::write(n_bits, &mut self.inner)
                                .map_err(write_err)?;
                            self.inner
                                .write_all(&compressed)
                                .map_err(write_err)?;
                            self.bytes_written +=
                                n as u64 + compressed_len as u64;
                        } else {
                            // Raw bases: lossless, so N, IUPAC codes and
                            // letter case all survive.
                            self.inner.write_all(data).map_err(write_err)?;
                            self.bytes_written += data.len() as u64;
                        }
                    }
                    FieldType::String => {
                        if use_codec {
                            // Huffman-compressed string.
                            let hc = self.codecs.get(&line_type).unwrap();
                            let mut compressed = vec![0u8; data.len() * 2];
                            let n_bits = hc.encode(data, &mut compressed);
                            let n_bytes = n_bits.div_ceil(8);
                            let n = codec::ltf::write(n_bits as i64, &mut self.inner)
                                .map_err(write_err)?;
                            self.inner
                                .write_all(&compressed[..n_bytes])
                                .map_err(write_err)?;
                            self.bytes_written += n as u64 + n_bytes as u64;
                        } else {
                            // Raw string data.
                            self.inner.write_all(data).map_err(write_err)?;
                            self.bytes_written += data.len() as u64;

                            // Accumulate histogram for codec training.
                            if let Some(hc) = self.codecs.get_mut(&line_type) {
                                hc.add_to_histogram(data);
                                let tack = self
                                    .codec_tack
                                    .entry(line_type)
                                    .or_default();
                                *tack += data.len();
                                if *tack > CODEC_TRAINING_SIZE {
                                    hc.build(true);
                                    self.codec_built.insert(line_type);
                                }
                            }
                        }
                    }
                    FieldType::IntList => {
                        // INT_LIST: first value (LTF) + compacted deltas.
                        let values: Vec<i64> = data
                            .chunks_exact(8)
                            .map(|c| i64::from_le_bytes(c.try_into().unwrap()))
                            .collect();
                        let n = codec::ltf::write(values[0], &mut self.inner)
                            .map_err(write_err)?;
                        self.bytes_written += n as u64;

                        if values.len() > 1 {
                            let mut data_copy = values;
                            let (compacted, byte_width) = codec::int_list::compact(
                                &mut data_copy,
                                self.is_big_endian,
                            );
                            self.inner
                                .write_all(&[byte_width])
                                .map_err(write_err)?;
                            self.inner
                                .write_all(&compacted)
                                .map_err(write_err)?;
                            self.bytes_written +=
                                1 + compacted.len() as u64;
                        }
                    }
                    FieldType::RealList => {
                        // Raw 8-byte values.
                        self.inner.write_all(data).map_err(write_err)?;
                        self.bytes_written += data.len() as u64;
                    }
                    FieldType::StringList => {
                        // STRING_LIST: written as ASCII (matching C).
                        let strings = split_string_list(data);
                        for s in &strings {
                            let text = format!(
                                " {} {}",
                                s.len(),
                                std::str::from_utf8(s).unwrap_or("")
                            );
                            self.inner
                                .write_all(text.as_bytes())
                                .map_err(write_err)?;
                            self.bytes_written += text.len() as u64;
                        }
                    }
                    _ => {} // non-list types already handled
                }
            }
        }

        Ok(list_len)
    }

    // --- footer writing ---

    fn write_footer(&mut self) -> Result<()> {
        // Terminate binary data section. Still framed at this point, so
        // the terminator is compressed along with the records — it is part
        // of the data section, not the footer.
        self.inner.write_all(b"\n").map_err(write_err)?;

        // Close the frame stream and hand the file back to plain writing:
        // the footer must stay readable without decompressing anything.
        #[cfg(feature = "zstd")]
        if let Some(frames) = self.inner.frames.take() {
            frames.finish(&mut self.inner.out)?;
        }

        self.inner.flush().map_err(write_err)?;

        let footer_offset = self.inner.stream_position().map_err(write_err)?;

        // ASCII count lines.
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

        // Binary index lines (&).
        let index_entries: Vec<(u8, Vec<i64>)> = self
            .indices
            .iter()
            .filter(|(_, idx)| idx.len() > 1)
            .map(|(&lt, idx)| (lt, idx.clone()))
            .collect();
        for (lt, idx) in &index_entries {
            self.write_footer_index(*lt, idx)?;
        }

        // Binary codec lines (;).
        let codec_entries: Vec<(u8, Vec<u8>)> = self
            .codecs
            .iter()
            .filter(|(lt, _)| self.codec_built.contains(lt))
            .map(|(&lt, hc)| {
                let mut buf = vec![0u8; HuffmanCodec::max_serial_size()];
                let n = hc.serialise(&mut buf);
                buf.truncate(n);
                (lt, buf)
            })
            .collect();
        for (lt, data) in &codec_entries {
            self.write_footer_codec(*lt, data)?;
        }

        // End marker.
        writeln!(self.inner, "^").map_err(write_err)?;

        // Footer offset (8 bytes, native endian).
        let offset_bytes = if self.is_big_endian {
            (footer_offset as i64).to_be_bytes()
        } else {
            (footer_offset as i64).to_le_bytes()
        };
        self.inner.write_all(&offset_bytes).map_err(write_err)?;

        Ok(())
    }

    fn write_footer_index(&mut self, lt: u8, idx: &[i64]) -> Result<()> {
        // Binary & line: type code + CHAR field + INT_LIST data.
        let type_code = binary_type_pack_special(b'&');
        self.inner.write_all(&[type_code]).map_err(write_err)?;

        // CHAR field: the line type being indexed.
        self.inner.write_all(&[lt]).map_err(write_err)?;

        // INT_LIST length.
        let len = idx.len() as i64;
        codec::ltf::write(len, &mut self.inner).map_err(write_err)?;

        // First value (LTF).
        codec::ltf::write(idx[0], &mut self.inner).map_err(write_err)?;

        // Compacted rest.
        if idx.len() > 1 {
            let mut data = idx.to_vec();
            let (compacted, byte_width) =
                codec::int_list::compact(&mut data, self.is_big_endian);
            self.inner.write_all(&[byte_width]).map_err(write_err)?;
            self.inner.write_all(&compacted).map_err(write_err)?;
        }

        Ok(())
    }

    fn write_footer_codec(&mut self, lt: u8, data: &[u8]) -> Result<()> {
        // Binary ; line: type code + CHAR field + STRING data.
        let type_code = binary_type_pack_special(b';');
        self.inner.write_all(&[type_code]).map_err(write_err)?;

        // CHAR field: the line type this codec is for.
        self.inner.write_all(&[lt]).map_err(write_err)?;

        // STRING length + raw data.
        codec::ltf::write(data.len() as i64, &mut self.inner).map_err(write_err)?;
        self.inner.write_all(data).map_err(write_err)?;

        Ok(())
    }
}

// --- helpers ---

/// Compute the binary code byte for an alphabetic line type character.
fn binary_type_pack(lt: u8) -> u8 {
    let idx = if lt.is_ascii_uppercase() {
        (lt - b'A') as u16
    } else if lt.is_ascii_lowercase() {
        (26 + lt - b'a') as u16
    } else {
        return 0;
    };
    ((idx << 1) | 0x80) as u8
}

/// Compute the binary code byte for special (non-alphabetic) line types.
fn binary_type_pack_special(ch: u8) -> u8 {
    match ch {
        b';' => 0xe8,
        b'&' => 0xea,
        b'/' => 0xec,
        b'.' => 0xee,
        _ => 0,
    }
}

/// Compute the logical list length from raw byte data.
fn list_len_for(ft: FieldType, data: &[u8]) -> i64 {
    match ft {
        FieldType::String | FieldType::Dna => data.len() as i64,
        FieldType::IntList | FieldType::RealList => (data.len() / 8) as i64,
        FieldType::StringList => split_string_list(data).len() as i64,
        _ => 0,
    }
}

/// Split null-separated byte data into individual strings.
fn split_string_list(data: &[u8]) -> Vec<&[u8]> {
    data.split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .collect()
}

fn require_list(list: Option<&[u8]>) -> Result<&[u8]> {
    list.ok_or_else(|| OneError::Usage("list field requires list data".to_string()))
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

    fn write_to_buf(
        schema: &SchemaEntry,
        is_binary: bool,
        f: impl FnOnce(&mut OneWriter<Cursor<Vec<u8>>>) -> Result<()>,
    ) -> Vec<u8> {
        let mut writer =
            OneWriter::new(Cursor::new(Vec::new()), schema, None, is_binary).unwrap();
        f(&mut writer).unwrap();
        writer.close().unwrap().into_inner()
    }

    /// As `write_to_buf`, but binary and with explicit codec options.
    #[cfg(feature = "zstd")]
    fn write_to_buf_with(
        schema: &SchemaEntry,
        opts: CodecOptions,
        f: impl FnOnce(&mut OneWriter<Cursor<Vec<u8>>>) -> Result<()>,
    ) -> Vec<u8> {
        let mut writer = OneWriter::new(Cursor::new(Vec::new()), schema, None, true)
            .unwrap()
            .with_codec_options(opts);
        f(&mut writer).unwrap();
        writer.close().unwrap().into_inner()
    }

    // --- ASCII tests ---

    #[test]
    fn write_and_read_back_seq() {
        let schema = make_seq_schema();
        let buf = write_to_buf(&schema, false, |w| {
            w.write_dna_line(b'S', "acgtacgt")?;
            w.write_string_line(b'I', "seq1")?;
            w.write_dna_line(b'S', "tgca")?;
            w.write_string_line(b'I', "seq2")?;
            Ok(())
        });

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
        let schema = Schema::from_text("P 3 foo\nO B 1 3 INT\n").unwrap();
        let entry = &schema.entries[0];
        let buf = write_to_buf(entry, false, |w| {
            w.set_int(0, 42);
            w.write_line(b'B', None)?;
            w.set_int(0, -7);
            w.write_line(b'B', None)?;
            Ok(())
        });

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
        let buf = write_to_buf(entry, false, |w| {
            w.write_dna_line(b'S', "acgt")?;
            w.set_int(0, 5);
            w.set_char(1, b'N');
            w.set_int(2, 3);
            w.write_line(b'N', None)?;
            Ok(())
        });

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
        let buf = write_to_buf(&schema, false, |w| {
            w.write_dna_line(b'S', "acgt")?;
            Ok(())
        });

        let reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert_eq!(reader.file_type, "seq");
    }

    #[test]
    fn add_provenance_after_new() {
        let schema = make_seq_schema();
        let mut w =
            OneWriter::new(Cursor::new(Vec::new()), &schema, None, false).unwrap();

        // Provenance can now be added after construction.
        w.add_provenance(Provenance {
            program: "test".into(),
            version: "1.0".into(),
            command: "test cmd".into(),
            date: "2026-01-01".into(),
        })
        .unwrap();

        w.write_dna_line(b'S', "acgt").unwrap();
        let buf = w.close().unwrap().into_inner();

        let reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert_eq!(reader.provenance().len(), 1);
        assert_eq!(reader.provenance()[0].program, "test");
        assert_eq!(reader.provenance()[0].version, "1.0");
        assert_eq!(reader.provenance()[0].command, "test cmd");
    }

    #[test]
    fn add_provenance_after_new_binary() {
        let schema = make_seq_schema();
        let mut w =
            OneWriter::new(Cursor::new(Vec::new()), &schema, None, true).unwrap();

        w.add_provenance(Provenance {
            program: "tool".into(),
            version: "2.0".into(),
            command: "tool run".into(),
            date: "2026-04-24".into(),
        })
        .unwrap();

        w.write_dna_line(b'S', "acgt").unwrap();
        let buf = w.close().unwrap().into_inner();

        let reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert!(reader.is_binary());
        assert_eq!(reader.provenance().len(), 1);
        assert_eq!(reader.provenance()[0].program, "tool");
    }

    #[test]
    fn empty_file_close() {
        // Closing without writing any lines should produce a valid file.
        let schema = make_seq_schema();
        let w =
            OneWriter::new(Cursor::new(Vec::new()), &schema, None, false).unwrap();
        let buf = w.close().unwrap().into_inner();

        let reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert_eq!(reader.file_type, "seq");
    }

    #[test]
    fn round_trip_via_from_reader() {
        let schema = make_seq_schema();
        let buf1 = write_to_buf(&schema, false, |w| {
            w.write_dna_line(b'S', "acgtacgt")?;
            w.write_string_line(b'I', "test1")?;
            Ok(())
        });

        let reader = OneReader::open(Cursor::new(&buf1), None, None).unwrap();

        let mut w =
            OneWriter::from_reader(Cursor::new(Vec::new()), &reader, false).unwrap();
        w.write_dna_line(b'S', "acgtacgt").unwrap();
        w.write_string_line(b'I', "test1").unwrap();
        let buf2 = w.close().unwrap().into_inner();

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
        let schema = Schema::from_text("P 3 foo\nO L 1 8 INT_LIST\n").unwrap();
        let entry = &schema.entries[0];
        let buf = write_to_buf(entry, false, |w| {
            w.write_int_list_line(b'L', &[10, 20, 30])?;
            Ok(())
        });

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'L'));
        assert_eq!(reader.int_list(), vec![10, 20, 30]);
    }

    #[test]
    fn accumulated_counts() {
        let schema = make_seq_schema();
        let mut w =
            OneWriter::new(Cursor::new(Vec::new()), &schema, None, false).unwrap();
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

    // --- binary tests ---

    #[test]
    fn binary_round_trip_seq() {
        let schema = make_seq_schema();
        let buf = write_to_buf(&schema, true, |w| {
            w.write_dna_line(b'S', "acgtacgt")?;
            w.write_string_line(b'I', "seq1")?;
            w.write_dna_line(b'S', "tgca")?;
            w.write_string_line(b'I', "seq2")?;
            Ok(())
        });

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert_eq!(reader.file_type, "seq");
        assert!(reader.is_binary());

        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.list_len(), 8);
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
    fn binary_footer_counts() {
        let schema = make_seq_schema();
        let buf = write_to_buf(&schema, true, |w| {
            w.write_dna_line(b'S', "acgtacgt")?;
            w.write_string_line(b'I', "seq1")?;
            w.write_dna_line(b'S', "tg")?;
            w.write_string_line(b'I', "seq2")?;
            Ok(())
        });

        let reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        let s_counts = reader.given_counts(b'S').unwrap();
        assert_eq!(s_counts.count, 2);
        assert_eq!(s_counts.max, 8);
        assert_eq!(s_counts.total, 10);

        let i_counts = reader.given_counts(b'I').unwrap();
        assert_eq!(i_counts.count, 2);
        assert_eq!(i_counts.max, 4);
        assert_eq!(i_counts.total, 8);
    }

    #[test]
    fn binary_int_list_round_trip() {
        let schema = Schema::from_text("P 3 foo\nO L 1 8 INT_LIST\n").unwrap();
        let entry = &schema.entries[0];
        let buf = write_to_buf(entry, true, |w| {
            w.write_int_list_line(b'L', &[100, 200, 300])?;
            w.write_int_list_line(b'L', &[42])?;
            w.write_int_list_line(b'L', &[-5, 0, 5, 10])?;
            Ok(())
        });

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();

        reader.read_line().unwrap();
        assert_eq!(reader.int_list(), vec![100, 200, 300]);

        reader.read_line().unwrap();
        assert_eq!(reader.int_list(), vec![42]);

        reader.read_line().unwrap();
        assert_eq!(reader.int_list(), vec![-5, 0, 5, 10]);
    }

    #[test]
    fn binary_ascii_data_match() {
        // Write the same data in ASCII and binary, read both back, compare.
        let schema = make_seq_schema();
        let write_data = |w: &mut OneWriter<Cursor<Vec<u8>>>| -> Result<()> {
            w.write_dna_line(b'S', "acgtacgtaacc")?;
            w.write_string_line(b'I', "seq1")?;
            w.write_dna_line(b'S', "tgcatgca")?;
            w.write_string_line(b'I', "seq2")?;
            w.write_dna_line(b'S', "aaaa")?;
            w.write_string_line(b'I', "seq3")?;
            Ok(())
        };

        let ascii_buf = write_to_buf(&schema, false, write_data);
        let binary_buf = write_to_buf(&schema, true, write_data);

        let mut a = OneReader::open(Cursor::new(ascii_buf), None, None).unwrap();
        let mut b = OneReader::open(Cursor::new(binary_buf), None, None).unwrap();

        assert!(!a.is_binary());
        assert!(b.is_binary());

        loop {
            let at = a.read_line().unwrap();
            let bt = b.read_line().unwrap();
            assert_eq!(at, bt, "line type mismatch");
            match (at, bt) {
                (None, None) => break,
                (Some(at), Some(_)) => {
                    let li = a.schema().info.get(&at).unwrap();
                    if li.list_field.is_some() {
                        assert_eq!(
                            a.list_len(),
                            b.list_len(),
                            "list_len mismatch on '{}'",
                            at as char
                        );
                        assert_eq!(
                            a.string(),
                            b.string(),
                            "list data mismatch on '{}'",
                            at as char
                        );
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    /// The framed data section must decompress to exactly the bytes an
    /// unframed write would have produced, and the prolog must stay
    /// readable in the clear.
    #[cfg(feature = "zstd")]
    #[test]
    fn framed_data_section_matches_the_unframed_bytes() {
        use crate::codec::zstd_frames::SeekableReader;
        use std::io::Read;

        let schema = make_seq_schema();

        let write = |zstd: Option<ZstdOptions>| {
            let mut w = OneWriter::new(Cursor::new(Vec::new()), &schema, None, true)
                .unwrap()
                .with_codec_options(CodecOptions {
                    // Hold the first-stage codecs constant so the only
                    // variable is the framing.
                    huffman: HuffmanMode::Off,
                    dna_2bit: true,
                    zstd,
                    ..Default::default()
                });
            for i in 0..2000 {
                w.write_dna_line(b'S', "acgtacgtacgtacgtacgtacgtacgtacgt").unwrap();
                w.write_string_line(b'I', &format!("read{i:08}")).unwrap();
            }
            w.close().unwrap().into_inner()
        };

        /// Split a binary ONEcode file into (prolog, data section).
        fn split(file: &[u8]) -> (&[u8], u64, u64) {
            let marker = b"$ 0\n";
            let at = file
                .windows(marker.len())
                .position(|w| w == marker)
                .expect("binary marker");
            let data_start = (at + marker.len()) as u64;
            let footer_offset = i64::from_le_bytes(
                file[file.len() - 8..].try_into().unwrap(),
            ) as u64;
            (&file[..data_start as usize], data_start, footer_offset)
        }

        let plain = write(None);
        let framed = write(Some(ZstdOptions {
            frame_size: 8 * 1024,
            level: 3,
        }));

        let (plain_prolog, p_start, p_end) = split(&plain);
        let (framed_prolog, f_start, f_end) = split(&framed);

        // The prolog is untouched apart from the added 3-line, so `head`
        // still works on a compressed file.
        let z = b"3 4 zstd 8192\n";
        assert!(
            framed_prolog.windows(z.len()).any(|w| w == z),
            "no compression line in prolog: {}",
            String::from_utf8_lossy(framed_prolog),
        );
        assert!(!plain_prolog.windows(z.len()).any(|w| w == z));

        // The framed data section must decompress to the plain one.
        let expected = &plain[p_start as usize..p_end as usize];
        let mut r = SeekableReader::new(
            Cursor::new(framed.clone()),
            f_start,
            f_end - f_start,
        )
        .unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();

        assert_eq!(got.len(), expected.len(), "data section length differs");
        assert_eq!(got, expected, "framed data section differs from unframed");

        assert!(
            framed.len() < plain.len() / 2,
            "framing saved nothing: {} vs {}",
            framed.len(),
            plain.len(),
        );
    }

    /// The whole point: a framed file must read back identically to an
    /// unframed one, including random access through `goto`.
    #[cfg(feature = "zstd")]
    #[test]
    fn framed_file_round_trips_and_supports_goto() {
        let schema = make_seq_schema();
        const N: usize = 3000;

        let dna = |i: usize| -> String {
            let bases = [b'a', b'c', b'g', b't'];
            (0..40).map(|j| bases[(i + j) % 4] as char).collect()
        };

        let buf = write_to_buf_with(
            &schema,
            CodecOptions {
                huffman: HuffmanMode::Auto, // resolves to Off when framed
                dna_2bit: true,
                zstd: Some(ZstdOptions {
                    frame_size: 16 * 1024,
                    level: 3,
                }),
                ..Default::default()
            },
            |w| {
                for i in 0..N {
                    w.write_dna_line(b'S', &dna(i))?;
                    w.write_string_line(b'I', &format!("read{i:08}"))?;
                }
                Ok(())
            },
        );

        // The prolog is still plain text in a compressed file.
        let head = String::from_utf8_lossy(&buf[..120]);
        assert!(head.starts_with("1 3 seq"), "prolog not readable: {head}");

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert!(reader.is_binary());

        // Sequential read of every record.
        for i in 0..N {
            assert_eq!(reader.read_line().unwrap(), Some(b'S'), "record {i}");
            assert_eq!(reader.dna_chars(), dna(i), "record {i} sequence");
            assert_eq!(reader.read_line().unwrap(), Some(b'I'), "record {i}");
            assert_eq!(reader.string(), format!("read{i:08}"), "record {i} id");
        }
        assert_eq!(reader.read_line().unwrap(), None, "expected end of data");

        // Random access, deliberately out of order so a stale frame cache
        // or a mis-translated offset would show up.
        for &i in &[N - 1, 0, N / 2, 3, N - 2, 1000, 17] {
            reader.goto(b'S', (i + 1) as i64).unwrap();
            assert_eq!(reader.read_line().unwrap(), Some(b'S'), "goto {i}");
            assert_eq!(reader.dna_chars(), dna(i), "goto {i} sequence");
            assert_eq!(reader.read_line().unwrap(), Some(b'I'), "goto {i}");
            assert_eq!(reader.string(), format!("read{i:08}"), "goto {i} id");
        }
    }

    /// 2-bit packing maps anything outside ACGT to 'A', turning a no-call
    /// into a confident wrong base call. The writer must refuse instead.
    #[test]
    fn dna_outside_2bit_alphabet_is_refused() {
        let schema = make_seq_schema();
        let mut writer =
            OneWriter::new(Cursor::new(Vec::new()), &schema, None, true).unwrap();

        match writer.write_dna_line(b'S', "acgtNacgt") {
            Err(OneError::UnrepresentableBase {
                line_type,
                position,
                base,
            }) => {
                assert_eq!(line_type, 'S');
                assert_eq!(position, 4);
                assert_eq!(base, 'N');
            }
            other => panic!("expected UnrepresentableBase, got {other:?}"),
        }
    }

    /// With 2-bit packing off, DNA is stored raw and is therefore lossless
    /// — `N`, IUPAC codes and letter case all survive the round trip.
    #[test]
    fn dna_2bit_off_preserves_n_and_case() {
        let schema = make_seq_schema();
        let opts = CodecOptions {
            dna_2bit: false,
            ..Default::default()
        };
        let mut writer = OneWriter::new(Cursor::new(Vec::new()), &schema, None, true)
            .unwrap()
            .with_codec_options(opts);

        writer.write_dna_line(b'S', "ACGTNRYacgtn").unwrap();
        writer.write_string_line(b'I', "read1").unwrap();
        let buf = writer.close().unwrap().into_inner();

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();
        assert_eq!(reader.read_line().unwrap(), Some(b'S'));
        assert_eq!(reader.dna_chars(), "ACGTNRYacgtn");
    }

    /// Turning Huffman off must still round-trip, and must visibly not
    /// compress — otherwise the option is silently ignored.
    #[test]
    fn huffman_off_round_trips_and_skips_the_codec() {
        let schema = make_seq_schema();

        // Many lines, not one big one: the codec is built only *after* the
        // training quota is met, so the lines that pay for training are
        // always written raw. Only later lines can show a difference.
        const LINE: usize = 1000;
        let n_lines = (CODEC_TRAINING_SIZE / LINE) * 3;
        let payload: String = std::iter::repeat_n(']', LINE).collect();

        let write_with = |huffman| {
            let mut w = OneWriter::new(Cursor::new(Vec::new()), &schema, None, true)
                .unwrap()
                .with_codec_options(CodecOptions {
                    huffman,
                    ..Default::default()
                });
            for _ in 0..n_lines {
                w.write_string_line(b'I', &payload).unwrap();
            }
            w.close().unwrap().into_inner()
        };

        let on = write_with(HuffmanMode::On);
        let off = write_with(HuffmanMode::Off);

        assert!(
            off.len() > on.len() * 2,
            "Huffman=Off produced {} bytes vs On {} — option ignored?",
            off.len(),
            on.len(),
        );

        let mut reader = OneReader::open(Cursor::new(off), None, None).unwrap();
        for i in 0..n_lines {
            assert_eq!(reader.read_line().unwrap(), Some(b'I'), "line {i}");
            assert_eq!(reader.string(), payload, "line {i}");
        }
    }

    /// A Huffman-compressed string whose encoded size lands on exactly
    /// 8 × its character count must not be mistaken for the uncompressed
    /// fallback.
    ///
    /// The reader used to infer "this is raw bytes" from `nBits == len * 8`.
    /// That never identifies a real fallback (which carries a 0xFF marker and
    /// reports `len * 8 + 8` bits), but it does fire on genuinely compressed
    /// strings that happen to land on a byte boundary — handing the caller the
    /// raw bitstream instead of the decoded text, silently.
    ///
    /// The histogram below is the real training window from an aDNA library;
    /// it yields a degenerate unary code (`]`=1 bit, `I`=2 … `V`=6), so a
    /// single `V` plus the 2-bit stream prefix encodes to exactly 8 bits.
    #[test]
    fn binary_compressed_string_on_byte_boundary() {
        const FREQS: &[(u8, usize)] = &[
            (b']', 88214), (b'I', 7309), (b'-', 1607), (b'9', 1482),
            (b'Y', 1040), (b'V', 176),  (b'=', 110),  (b'!', 47),
            (b'$', 18),   (b'1', 16),   (b'#', 4),
        ];

        // One training line, long enough to trip CODEC_TRAINING_SIZE so the
        // codec is built and every later line is compressed.
        let mut training = Vec::new();
        for &(sym, n) in FREQS {
            training.extend(std::iter::repeat_n(sym, n));
        }
        assert!(training.len() > CODEC_TRAINING_SIZE);
        let training = String::from_utf8(training).unwrap();

        let schema = Schema::from_text("P 3 seq\nO Q 1 6 STRING\n")
            .unwrap()
            .entries[0]
            .clone();

        let buf = write_to_buf(&schema, true, |w| {
            w.write_string_line(b'Q', &training)?;
            w.write_string_line(b'Q', "V")?;
            w.write_string_line(b'Q', "==")?;
            Ok(())
        });

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();

        assert_eq!(reader.read_line().unwrap(), Some(b'Q'));
        assert_eq!(reader.string(), training);

        assert_eq!(reader.read_line().unwrap(), Some(b'Q'));
        assert_eq!(reader.string(), "V", "single-symbol string corrupted");

        assert_eq!(reader.read_line().unwrap(), Some(b'Q'));
        assert_eq!(reader.string(), "==", "two-symbol string corrupted");
    }

    #[test]
    fn binary_index_and_goto() {
        let schema = make_seq_schema();
        let buf = write_to_buf(&schema, true, |w| {
            w.write_dna_line(b'S', "aaaa")?;
            w.write_string_line(b'I', "s1")?;
            w.write_dna_line(b'S', "cccc")?;
            w.write_string_line(b'I', "s2")?;
            w.write_dna_line(b'S', "gggg")?;
            w.write_string_line(b'I', "s3")?;
            Ok(())
        });

        let mut reader = OneReader::open(Cursor::new(buf), None, None).unwrap();

        // Read the third sequence via goto.
        reader.goto(b'S', 3).unwrap();
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.dna_chars(), "gggg");

        // Go back to the first sequence.
        reader.goto(b'S', 1).unwrap();
        let t = reader.read_line().unwrap();
        assert_eq!(t, Some(b'S'));
        assert_eq!(reader.dna_chars(), "aaaa");
    }
}
