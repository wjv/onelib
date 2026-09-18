//! zstd seekable format: independently decompressible frames plus a seek
//! table, used to compress a ONEcode data section while keeping random
//! access.
//!
//! The `zstd` crate does not expose upstream's `contrib/seekable_format`,
//! so the container is implemented here. It is small: a run of ordinary
//! zstd frames followed by a *skippable* frame holding the seek table.
//!
//! ```text
//! ┌─────────┬─────────┬─────┬──────────────────────────────────┐
//! │ frame 0 │ frame 1 │ ... │ skippable frame: the seek table  │
//! └─────────┴─────────┴─────┴──────────────────────────────────┘
//! ```
//!
//! Seek table layout (all little-endian):
//!
//! | field                   | bytes | value                     |
//! |-------------------------|-------|---------------------------|
//! | `Skippable_Magic_Number`| 4     | `0x184D2A5E`              |
//! | `Frame_Size`            | 4     | bytes that follow         |
//! | entries × N             | 8     | compressed, decompressed  |
//! | `Number_Of_Frames`      | 4     | N                         |
//! | `Seek_Table_Descriptor` | 1     | bit 7 = per-frame checksum |
//! | `Seekable_Magic_Number` | 4     | `0x8F92EAB1`              |
//!
//! # Divergence from upstream
//!
//! The spec says the seekable magic "must be the last bytes present in the
//! compressed file" so a decoder can find the table by seeking to the end.
//! In a ONEcode file it cannot be: the footer follows the data section. We
//! therefore never search from the end — the caller states the byte range
//! the seekable stream occupies, which it knows from `data_start` and the
//! footer offset, and the table is read from the end of *that range*. The
//! bytes are identical to a conforming stream; only the way we locate them
//! differs.

use std::io::{Read, Seek, SeekFrom, Write};

use crate::error::{OneError, Result};

const SKIPPABLE_MAGIC: u32 = 0x184D_2A5E;
const SEEKABLE_MAGIC: u32 = 0x8F92_EAB1;
const FOOTER_LEN: usize = 9;
const ENTRY_LEN: usize = 8;

/// Default uncompressed bytes per frame.
///
/// Larger frames compress better (more cross-record redundancy in reach)
/// but cost more to decompress for a single random access. 4 MiB holds
/// tens of thousands of short aDNA reads.
pub const DEFAULT_FRAME_SIZE: usize = 4 << 20;

fn codec_err(what: &str, e: impl std::fmt::Display) -> OneError {
    OneError::Codec(format!("zstd seekable: {what}: {e}"))
}

/// One frame's sizes, as recorded in the seek table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameEntry {
    compressed: u32,
    decompressed: u32,
}

/// Accumulates data and emits complete frames to a sink on demand.
///
/// It deliberately does **not** own its output. `OneWriter` needs to keep
/// writing to the same underlying file once the data section ends — the
/// footer follows in the clear — so the frame writer is a drainable
/// accumulator the caller flushes into whatever sink it already has.
/// Only the frame under construction is held in memory.
pub struct SeekableWriter {
    buf: Vec<u8>,
    entries: Vec<FrameEntry>,
    frame_size: usize,
    level: i32,
    /// Total compressed bytes emitted, seek table excluded.
    compressed_len: u64,
}

impl SeekableWriter {
    pub fn new(frame_size: usize, level: i32) -> Self {
        Self {
            buf: Vec::with_capacity(frame_size + (frame_size / 8)),
            entries: Vec::new(),
            frame_size,
            level,
            compressed_len: 0,
        }
    }

    /// Bytes buffered for the current frame.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    /// Tell the writer it is safe to end a frame here.
    ///
    /// Frames are cut only at boundaries the caller nominates, so a record
    /// never straddles two frames and one `goto` never needs more than one
    /// frame decompressed. Call this between records.
    pub fn boundary(&mut self, out: &mut impl Write) -> Result<()> {
        if self.buf.len() >= self.frame_size {
            self.flush_frame(out)?;
        }
        Ok(())
    }

    fn flush_frame(&mut self, out: &mut impl Write) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }

        let compressed = zstd::bulk::compress(&self.buf, self.level)
            .map_err(|e| codec_err("compressing frame", e))?;

        // The seek table's size fields are u32; a frame larger than 4 GiB
        // cannot be described. Frame sizes are ours to choose, so this is a
        // guard against a caller passing something absurd, not a real limit.
        let compressed_len = u32::try_from(compressed.len())
            .map_err(|_| codec_err("frame", "compressed frame exceeds 4 GiB"))?;
        let decompressed_len = u32::try_from(self.buf.len())
            .map_err(|_| codec_err("frame", "frame exceeds 4 GiB"))?;

        out.write_all(&compressed)
            .map_err(|e| codec_err("writing frame", e))?;

        self.entries.push(FrameEntry {
            compressed: compressed_len,
            decompressed: decompressed_len,
        });
        self.compressed_len += compressed.len() as u64;
        self.buf.clear();
        Ok(())
    }

    /// Flush the last frame and append the seek table.
    ///
    /// Returns the total number of compressed bytes written, seek table
    /// included — i.e. the length of the seekable stream, which the caller
    /// must record in order to find it again.
    pub fn finish(mut self, out: &mut impl Write) -> Result<u64> {
        self.flush_frame(out)?;

        let n = self.entries.len();
        let payload = n * ENTRY_LEN + FOOTER_LEN;

        let mut table = Vec::with_capacity(payload + 8);
        table.extend_from_slice(&SKIPPABLE_MAGIC.to_le_bytes());
        table.extend_from_slice(
            &u32::try_from(payload)
                .map_err(|_| codec_err("seek table", "too many frames"))?
                .to_le_bytes(),
        );
        for e in &self.entries {
            table.extend_from_slice(&e.compressed.to_le_bytes());
            table.extend_from_slice(&e.decompressed.to_le_bytes());
        }
        table.extend_from_slice(
            &u32::try_from(n)
                .map_err(|_| codec_err("seek table", "too many frames"))?
                .to_le_bytes(),
        );
        table.push(0); // descriptor: no per-frame checksums
        table.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());

        out.write_all(&table)
            .map_err(|e| codec_err("writing seek table", e))?;

        Ok(self.compressed_len + table.len() as u64)
    }
}

impl Write for SeekableWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    /// No-op: frames are cut at `boundary()`, never implicitly, so that a
    /// record can never be split across two of them.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The parsed seek table, with cumulative offsets for lookup.
#[derive(Debug, Clone)]
pub struct SeekTable {
    entries: Vec<FrameEntry>,
    /// `compressed_at[i]` — where frame `i` starts, relative to the stream.
    compressed_at: Vec<u64>,
    /// `decompressed_at[i]` — uncompressed offset frame `i` begins at.
    decompressed_at: Vec<u64>,
    total_decompressed: u64,
}

impl SeekTable {
    /// Total uncompressed size of the data the stream holds.
    pub fn decompressed_len(&self) -> u64 {
        self.total_decompressed
    }

    pub fn frame_count(&self) -> usize {
        self.entries.len()
    }

    /// Find the frame holding an uncompressed offset.
    ///
    /// Returns `(frame index, offset within that frame)`, or `None` past
    /// the end. This is the whole reason index entries need no format
    /// change: an ordinary uncompressed offset resolves through here.
    pub fn locate(&self, offset: u64) -> Option<(usize, usize)> {
        if offset >= self.total_decompressed {
            return None;
        }
        // Rightmost frame whose start is <= offset.
        let i = match self.decompressed_at.binary_search(&offset) {
            Ok(exact) => exact,
            Err(after) => after - 1,
        };
        Some((i, (offset - self.decompressed_at[i]) as usize))
    }
}

/// Reads a seekable stream occupying a known byte range of `inner`.
///
/// Presents the *uncompressed* data as a `Read + Seek` stream, so callers
/// that already work in uncompressed offsets need no changes.
#[derive(Debug)]
pub struct SeekableReader<R: Read + Seek> {
    inner: R,
    /// Where the seekable stream starts within `inner`.
    origin: u64,
    table: SeekTable,
    /// Index and contents of the currently decompressed frame.
    cached: Option<(usize, Vec<u8>)>,
    /// Current position, in uncompressed bytes.
    pos: u64,
}

impl<R: Read + Seek> SeekableReader<R> {
    /// Open the seekable stream occupying `origin .. origin + len`.
    ///
    /// The caller supplies the range because in a ONEcode file the seek
    /// table is not at the end of the file — see the module docs.
    pub fn new(mut inner: R, origin: u64, len: u64) -> Result<Self> {
        let table = Self::read_table(&mut inner, origin, len)?;
        Ok(Self {
            inner,
            origin,
            table,
            cached: None,
            pos: 0,
        })
    }

    pub fn table(&self) -> &SeekTable {
        &self.table
    }

    fn read_table(inner: &mut R, origin: u64, len: u64) -> Result<SeekTable> {
        if len < FOOTER_LEN as u64 {
            return Err(codec_err("seek table", "stream shorter than a footer"));
        }

        inner
            .seek(SeekFrom::Start(origin + len - FOOTER_LEN as u64))
            .map_err(|e| codec_err("seeking to footer", e))?;
        let mut footer = [0u8; FOOTER_LEN];
        inner
            .read_exact(&mut footer)
            .map_err(|e| codec_err("reading footer", e))?;

        let magic = u32::from_le_bytes(footer[5..9].try_into().unwrap());
        if magic != SEEKABLE_MAGIC {
            return Err(codec_err(
                "seek table",
                format!("bad magic {magic:#010x}, expected {SEEKABLE_MAGIC:#010x}"),
            ));
        }
        let descriptor = footer[4];
        let has_checksums = descriptor & 0x80 != 0;
        if descriptor & 0x7C != 0 {
            return Err(codec_err(
                "seek table",
                format!("reserved bits set in descriptor {descriptor:#04x}"),
            ));
        }

        let n = u32::from_le_bytes(footer[0..4].try_into().unwrap()) as usize;
        let entry_len = if has_checksums { ENTRY_LEN + 4 } else { ENTRY_LEN };
        let table_bytes = n * entry_len + FOOTER_LEN + 8; // + skippable header

        if table_bytes as u64 > len {
            return Err(codec_err(
                "seek table",
                format!("claims {n} frames, which does not fit in {len} bytes"),
            ));
        }

        inner
            .seek(SeekFrom::Start(origin + len - table_bytes as u64))
            .map_err(|e| codec_err("seeking to seek table", e))?;
        let mut head = [0u8; 8];
        inner
            .read_exact(&mut head)
            .map_err(|e| codec_err("reading seek table header", e))?;
        let skippable = u32::from_le_bytes(head[0..4].try_into().unwrap());
        if skippable != SKIPPABLE_MAGIC {
            return Err(codec_err(
                "seek table",
                format!("bad skippable magic {skippable:#010x}"),
            ));
        }

        let mut raw = vec![0u8; n * entry_len];
        inner
            .read_exact(&mut raw)
            .map_err(|e| codec_err("reading seek table entries", e))?;

        let mut entries = Vec::with_capacity(n);
        let mut compressed_at = Vec::with_capacity(n);
        let mut decompressed_at = Vec::with_capacity(n);
        let (mut c_acc, mut d_acc) = (0u64, 0u64);

        for chunk in raw.chunks_exact(entry_len) {
            let compressed = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let decompressed = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            compressed_at.push(c_acc);
            decompressed_at.push(d_acc);
            c_acc += u64::from(compressed);
            d_acc += u64::from(decompressed);
            entries.push(FrameEntry {
                compressed,
                decompressed,
            });
        }

        Ok(SeekTable {
            entries,
            compressed_at,
            decompressed_at,
            total_decompressed: d_acc,
        })
    }

    /// Decompress frame `i`, unless it is already the cached one.
    fn load_frame(&mut self, i: usize) -> Result<&[u8]> {
        if self.cached.as_ref().is_none_or(|(c, _)| *c != i) {
            let entry = self.table.entries[i];
            self.inner
                .seek(SeekFrom::Start(self.origin + self.table.compressed_at[i]))
                .map_err(|e| codec_err("seeking to frame", e))?;

            let mut raw = vec![0u8; entry.compressed as usize];
            self.inner
                .read_exact(&mut raw)
                .map_err(|e| codec_err("reading frame", e))?;

            let out = zstd::bulk::decompress(&raw, entry.decompressed as usize)
                .map_err(|e| codec_err("decompressing frame", e))?;
            self.cached = Some((i, out));
        }
        Ok(&self.cached.as_ref().unwrap().1)
    }
}

impl<R: Read + Seek> Read for SeekableReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let Some((frame, within)) = self.table.locate(self.pos) else {
            return Ok(0); // end of stream
        };

        let data = self
            .load_frame(frame)
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let n = out.len().min(data.len() - within);
        out[..n].copy_from_slice(&data[within..within + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for SeekableReader<R> {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let target = match from {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::Current(d) => self.pos as i64 + d,
            SeekFrom::End(d) => self.table.total_decompressed as i64 + d,
        };
        if target < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before start of seekable stream",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Build a seekable stream from `records`, cutting frames at record
    /// boundaries. Returns the bytes and the concatenated original.
    fn build(records: &[Vec<u8>], frame_size: usize) -> (Vec<u8>, Vec<u8>) {
        let mut w = SeekableWriter::new(frame_size, 3);
        let mut out = Vec::new();
        let mut expected = Vec::new();
        for r in records {
            w.write_all(r).unwrap();
            expected.extend_from_slice(r);
            w.boundary(&mut out).unwrap();
        }
        let len = w.finish(&mut out).unwrap();
        assert_eq!(out.len() as u64, len, "reported length must match");
        (out, expected)
    }

    fn records(n: usize, size: usize) -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| {
                let tag = format!("record{i:06}:");
                let mut r = tag.into_bytes();
                r.resize(size, b"acgt"[i % 4]);
                r
            })
            .collect()
    }

    #[test]
    fn round_trip_single_frame() {
        let recs = records(10, 100);
        let (bytes, expected) = build(&recs, 1 << 20);
        let len = bytes.len() as u64;

        let mut r = SeekableReader::new(Cursor::new(bytes), 0, len).unwrap();
        assert_eq!(r.table().frame_count(), 1);

        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, expected);
    }

    #[test]
    fn round_trip_many_frames() {
        let recs = records(500, 1000);
        // Small frames so the data spans many of them.
        let (bytes, expected) = build(&recs, 8 * 1024);
        let len = bytes.len() as u64;

        let mut r = SeekableReader::new(Cursor::new(bytes), 0, len).unwrap();
        assert!(r.table().frame_count() > 10, "expected many frames");
        assert_eq!(r.table().decompressed_len(), expected.len() as u64);

        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, expected);
    }

    #[test]
    fn compression_actually_happens() {
        // Highly redundant input: the container must not be pass-through.
        let recs = vec![vec![b'A'; 100_000]; 20];
        let (bytes, expected) = build(&recs, 64 * 1024);
        assert!(
            (bytes.len() as f64) < (expected.len() as f64) / 10.0,
            "{} bytes from {} — not compressing",
            bytes.len(),
            expected.len(),
        );
    }

    #[test]
    fn seek_to_every_record_boundary() {
        const N: usize = 300;
        const SIZE: usize = 700;
        let recs = records(N, SIZE);
        let (bytes, expected) = build(&recs, 16 * 1024);
        let len = bytes.len() as u64;
        let mut r = SeekableReader::new(Cursor::new(bytes), 0, len).unwrap();

        // Jump around rather than walking forwards, so a stale frame cache
        // would show up.
        for &i in &[0usize, N - 1, 7, N / 2, 1, N - 2, 42] {
            let at = (i * SIZE) as u64;
            r.seek(SeekFrom::Start(at)).unwrap();
            let mut got = vec![0u8; SIZE];
            r.read_exact(&mut got).unwrap();
            assert_eq!(got, expected[at as usize..at as usize + SIZE], "record {i}");
        }
    }

    #[test]
    fn locate_maps_offsets_to_frames() {
        let recs = records(100, 1000);
        let (bytes, expected) = build(&recs, 8 * 1024);
        let len = bytes.len() as u64;
        let r = SeekableReader::new(Cursor::new(bytes), 0, len).unwrap();
        let t = r.table();

        assert_eq!(t.locate(0), Some((0, 0)));
        assert_eq!(t.locate(expected.len() as u64), None, "past the end");

        // Every offset must land in a frame that actually contains it.
        for off in (0..expected.len() as u64).step_by(337) {
            let (frame, within) = t.locate(off).expect("offset within stream");
            assert!(within < t.entries[frame].decompressed as usize);
        }
    }

    /// The stream must be findable at a non-zero origin, since in a
    /// ONEcode file it is preceded by the prolog and followed by the
    /// footer.
    #[test]
    fn works_at_a_non_zero_origin() {
        let recs = records(50, 500);
        let (bytes, expected) = build(&recs, 4 * 1024);

        let prolog = b"1 3 seq 2 1\n$ 0\n";
        let mut file = prolog.to_vec();
        let origin = file.len() as u64;
        let len = bytes.len() as u64;
        file.extend_from_slice(&bytes);
        file.extend_from_slice(b"\n# S 50\n^\n"); // a footer follows

        let mut r = SeekableReader::new(Cursor::new(file), origin, len).unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, expected);
    }

    /// Our hand-rolled container must be a *conforming* zstd stream, not
    /// merely one we can read back ourselves. The reference `zstd` CLI
    /// decompresses the data frames and skips the seek table, so it should
    /// reproduce the original bytes exactly.
    ///
    /// Skipped when `zstd` is not on `$PATH`.
    #[test]
    fn reference_zstd_cli_can_decompress_our_stream() {
        let Ok(out) = std::process::Command::new("zstd").arg("--version").output()
        else {
            eprintln!("zstd not on PATH — skipping conformance check");
            return;
        };
        assert!(out.status.success(), "zstd --version failed");

        let recs = records(200, 800);
        let (bytes, expected) = build(&recs, 16 * 1024);

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("frames.zst");
        std::fs::write(&src, &bytes).unwrap();

        let out = std::process::Command::new("zstd")
            .arg("-d")
            .arg("-c")
            .arg(&src)
            .output()
            .expect("failed to run zstd -d");

        assert!(
            out.status.success(),
            "reference zstd rejected our stream:\n{}",
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(
            out.stdout, expected,
            "reference zstd decompressed to different bytes",
        );
    }

    #[test]
    fn rejects_a_stream_without_a_seek_table() {
        let junk = vec![0u8; 64];
        let len = junk.len() as u64;
        let err = SeekableReader::new(Cursor::new(junk), 0, len).unwrap_err();
        assert!(
            err.to_string().contains("bad magic"),
            "unexpected error: {err}"
        );
    }
}
