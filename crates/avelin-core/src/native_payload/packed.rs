//! P002: count and runtime size follow the magic and version, as in P001.
//! Every entry (runtime first) starts with a u64 plain size or a high-bit
//! reference to an earlier, materialized entry. Small entries are literal.
//! Larger ones use independent blocks prefixed with u32 stored lengths.
//! Equal lengths mean raw bytes, shorter blocks contain exactly one zlib stream.
use super::*;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use std::{collections::HashMap, io};

pub(super) const PACKED_MAGIC: &[u8; 16] = b"AVELIN-RUST-P002";
const VERSION: u32 = 2;
const REFERENCE: u64 = 1 << 63;
const MIN_BYTES: u64 = 1024;
const BLOCK: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct PayloadStats {
    pub version: u32,
    pub logical_bytes: u64,
    pub stored_bytes: u64,
    pub compressed_blocks: u64,
    pub raw_blocks: u64,
    pub deduplicated_files: u64,
    pub deduplicated_bytes: u64,
}

pub(super) struct Encoder {
    seen: HashMap<(u64, [u8; 32]), u64>,
    compressor: Compress,
    encoded: Vec<u8>,
    input: Vec<u8>,
    pub stats: PayloadStats,
}

impl Encoder {
    pub fn new(packed: bool) -> Self {
        Self {
            seen: HashMap::new(),
            compressor: Compress::new(Compression::fast(), true),
            encoded: vec![0; BLOCK],
            input: vec![0; BLOCK],
            stats: PayloadStats {
                version: if packed { VERSION } else { 1 },
                ..Default::default()
            },
        }
    }

    pub fn write(
        &mut self,
        out: &mut impl Write,
        index: usize,
        path: &Path,
        size: u64,
        hash: &str,
    ) -> Result<()> {
        reject_reparse(path)?;
        let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() == size,
            "invalid or changed payload input: {}",
            path.display()
        );
        let packed = self.stats.version == VERSION;
        let mut expected = [0; 32];
        hex::decode_to_slice(hash, &mut expected)?;
        let mut reference = false;
        if packed {
            let first = *self.seen.entry((size, expected)).or_insert(index as u64);
            reference = first != index as u64;
            let descriptor = if reference { REFERENCE | first } else { size };
            out.write_all(&descriptor.to_le_bytes())?;
        } else if index != 0 {
            out.write_all(&size.to_le_bytes())?;
        }
        self.stats.logical_bytes += size;
        if reference {
            self.stats.deduplicated_files += 1;
            self.stats.deduplicated_bytes += size;
        }
        // The second path could have changed since inventory. Verify the
        // complete source even when no data needs to be emitted for it.
        let mut digest = Sha256::new();
        let mut left = size;
        while left != 0 {
            let n = left.min(BLOCK as u64) as usize;
            let plain = &mut self.input[..n];
            file.read_exact(plain)?;
            digest.update(&*plain);
            left -= n as u64;
            if reference {
                continue;
            }
            if !packed || size < MIN_BYTES {
                out.write_all(plain)?;
                continue;
            }
            self.compressor.reset();
            let status =
                self.compressor
                    .compress(plain, &mut self.encoded[..n], FlushCompress::Finish)?;
            let len = self.compressor.total_out() as usize;
            let data = if status == Status::StreamEnd && len < n {
                ensure!(
                    self.compressor.total_in() as usize == n,
                    "partial compression"
                );
                self.stats.compressed_blocks += 1;
                &self.encoded[..len]
            } else {
                self.stats.raw_blocks += 1;
                &*plain
            };
            out.write_all(&(data.len() as u32).to_le_bytes())?;
            out.write_all(data)?;
        }
        ensure!(
            file.read(&mut [0])? == 0 && digest.finalize()[..] == expected,
            "native input changed while copying: {}",
            path.display()
        );
        Ok(())
    }
}

pub(super) struct Scratch {
    codec: Decompress,
    encoded: Vec<u8>,
    plain: Vec<u8>,
}

impl Scratch {
    pub fn new() -> Self {
        Self {
            codec: Decompress::new(true),
            encoded: vec![0; BLOCK],
            plain: vec![0; BLOCK + 1],
        }
    }
}

// This decoder is used both for the initial full verification and for
// random access during staging. No allocation depends on the block header.
pub(super) struct Blocks<'a> {
    input: &'a mut dyn Read,
    scratch: &'a mut Scratch,
    left: u64,
    range: std::ops::Range<usize>,
    stored: u64,
}
impl<'a> Blocks<'a> {
    pub fn new(input: &'a mut dyn Read, scratch: &'a mut Scratch, left: u64) -> Self {
        Self {
            input,
            scratch,
            left,
            range: 0..0,
            stored: 0,
        }
    }
    pub fn finish(self) -> Result<u64> {
        ensure!(
            self.left == 0 && self.range.is_empty(),
            "incomplete compressed entry"
        );
        Ok(self.stored)
    }
}

impl Read for Blocks<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.range.is_empty() {
            if self.left == 0 {
                return Ok(0);
            }
            let n = self.left.min(BLOCK as u64) as usize;
            let mut bytes = [0; 4];
            self.input.read_exact(&mut bytes)?;
            let stored = u32::from_le_bytes(bytes) as usize;
            let invalid =
                || io::Error::new(io::ErrorKind::InvalidData, "invalid native zlib block");
            let Scratch {
                codec,
                encoded,
                plain,
            } = &mut *self.scratch;
            if stored == n {
                self.input.read_exact(&mut plain[..n])?;
            } else if stored > 0 && stored < n {
                self.input.read_exact(&mut encoded[..stored])?;
                codec.reset(true);
                let status = codec
                    .decompress(
                        &encoded[..stored],
                        &mut plain[..=n],
                        FlushDecompress::Finish,
                    )
                    .map_err(|_| invalid())?;
                if status != Status::StreamEnd
                    || codec.total_in() != stored as u64
                    || codec.total_out() != n as u64
                {
                    return Err(invalid());
                }
            } else {
                return Err(invalid());
            }
            self.stored += 4 + stored as u64;
            self.left -= n as u64;
            self.range = 0..n;
        }
        let count = out.len().min(self.range.len());
        out[..count]
            .copy_from_slice(&self.scratch.plain[self.range.start..self.range.start + count]);
        self.range.start += count;
        Ok(count)
    }
}

pub(super) fn verify(
    mut reader: impl Read,
    length: u64,
    manifest: &Manifest,
) -> Result<Vec<Entry>> {
    let mut header = [0; 16];
    reader.read_exact(&mut header)?;
    ensure!(
        u32::from_le_bytes(header[..4].try_into()?) == VERSION
            && u32::from_le_bytes(header[4..8].try_into()?) as usize == manifest.files.len(),
        PACKED_READER
    );
    let runtime = u64::from_le_bytes(header[8..].try_into()?);
    ensure!(runtime > 0, "empty native runtime");
    check_logical_size(runtime, manifest)?;
    let runtime_hash = manifest
        .runtime_sha256
        .as_deref()
        .context("missing runtime hash")?;
    let mut entries: Vec<Entry> = Vec::with_capacity(manifest.files.len() + 1);
    let mut scratch = Scratch::new();
    let mut buffer = vec![0; 128 * 1024];
    let mut next = HEADER_SIZE;
    let expected = |i: usize| {
        if i == 0 {
            (runtime, runtime_hash)
        } else {
            let file = &manifest.files[i - 1];
            (file.size, file.sha256.as_str())
        }
    };
    for index in 0..=manifest.files.len() {
        let (size, hash) = expected(index);
        let mut bytes = [0; 8];
        reader.read_exact(&mut bytes)?;
        next += 8;
        let descriptor = u64::from_le_bytes(bytes);
        if descriptor & REFERENCE != 0 {
            let source = usize::try_from(descriptor & !REFERENCE)?;
            let original = *entries
                .get(source)
                .context("invalid or forward native reference")?;
            ensure!(
                original.source == source
                    && original.size == size
                    && expected(source).1.eq_ignore_ascii_case(hash),
                "native reference mismatch or chain"
            );
            entries.push(original);
            continue;
        }
        ensure!(descriptor == size, "native entry size mismatch");
        let blocks = size >= MIN_BYTES;
        let (digest, stored) = if blocks {
            let mut decoder = Blocks::new(&mut reader, &mut scratch, size);
            let digest = crate::hash_reader(&mut decoder, &mut buffer)?;
            (digest, decoder.finish()?)
        } else {
            let mut bytes = (&mut reader).take(size);
            let digest = crate::hash_reader(&mut bytes, &mut buffer)?;
            ensure!(bytes.limit() == 0, "incomplete literal entry");
            (digest, size)
        };
        ensure!(
            digest.eq_ignore_ascii_case(hash),
            "native payload SHA-256 mismatch at entry {index}"
        );
        entries.push(Entry {
            offset: next,
            stored,
            size,
            blocks,
            source: index,
        });
        next += stored;
    }
    ensure!(
        next == length && reader.read(&mut [0])? == 0,
        "trailing or truncated packed bytes"
    );
    Ok(entries)
}

#[cfg(test)]
mod tests;
