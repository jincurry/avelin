//! P002: count and runtime size follow the magic and version, as in P001.
//! Every entry (runtime first) starts with a u64 plain size or a high-bit
//! reference to an earlier, materialized entry. Small entries are literal.
//! Larger ones use independent blocks prefixed with u32 stored lengths.
//! Equal lengths mean raw bytes, shorter blocks contain exactly one zlib stream.
use super::*;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use std::{collections::HashMap, io, sync::mpsc, thread};

pub(super) const PACKED_MAGIC: &[u8; 16] = b"AVELIN-RUST-P002";
const VERSION: u32 = 2;
const REFERENCE: u64 = 1 << 63;
const MIN_BYTES: u64 = 1024;
const BLOCK: usize = 256 * 1024;
const PARALLEL_MIN: u64 = 8 * BLOCK as u64;
const MAX_WORKERS: usize = 4;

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

// A block moves between the reader, one compressor and the ordered writer.
// Whichever path is taken, the codec sees precisely the same input and output
// limits and starts with a clean dictionary for every P002 block.
struct Block {
    plain: Vec<u8>,
    encoded: Vec<u8>,
    len: usize,
    stored: usize,
}

impl Block {
    fn new() -> Self {
        Self {
            plain: vec![0; BLOCK],
            encoded: vec![0; BLOCK],
            len: 0,
            stored: 0,
        }
    }

    fn read(&mut self, input: &mut impl Read, left: &mut u64, digest: &mut Sha256) -> Result<()> {
        self.len = (*left).min(BLOCK as u64) as usize;
        input.read_exact(&mut self.plain[..self.len])?;
        digest.update(&self.plain[..self.len]);
        *left -= self.len as u64;
        Ok(())
    }

    fn compress(&mut self, codec: &mut Compress) -> Result<()> {
        codec.reset();
        let status = codec.compress(
            &self.plain[..self.len],
            &mut self.encoded[..self.len],
            FlushCompress::Finish,
        )?;
        let stored = codec.total_out() as usize;
        self.stored = if status == Status::StreamEnd && stored < self.len {
            ensure!(codec.total_in() as usize == self.len, "partial compression");
            stored
        } else {
            self.len
        };
        Ok(())
    }

    fn emit(&self, out: &mut impl Write, stats: &mut PayloadStats) -> Result<()> {
        let data = if self.stored < self.len {
            stats.compressed_blocks += 1;
            &self.encoded[..self.stored]
        } else {
            stats.raw_blocks += 1;
            &self.plain[..self.len]
        };
        out.write_all(&(data.len() as u32).to_le_bytes())?;
        out.write_all(data)?;
        Ok(())
    }
}

struct Worker {
    send: mpsc::SyncSender<Block>,
    done: mpsc::Receiver<Result<Block>>,
    handle: thread::JoinHandle<()>,
    spare: Option<Block>,
}

impl Worker {
    fn spawn() -> io::Result<Self> {
        let (send, jobs) = mpsc::sync_channel::<Block>(1);
        let (results, done) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("avelin-zlib".into())
            .spawn(move || {
                let mut codec = Compress::new(Compression::fast(), true);
                for mut block in jobs {
                    let result = block.compress(&mut codec).map(|()| block);
                    if results.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            send,
            done,
            handle,
            spare: Some(Block::new()),
        })
    }

    fn finish(&mut self, out: &mut impl Write, stats: &mut PayloadStats) -> Result<Block> {
        let block = self.done.recv().context("compression worker stopped")??;
        block.emit(out, stats)?;
        Ok(block)
    }
}

// Only one block per worker can be in flight. The main thread alone reads,
// hashes, emits and accounts for bytes. Its round-robin order is independent
// of which compression finishes first.
struct Pool(Vec<Worker>);

impl Pool {
    fn new(count: usize) -> Self {
        let mut workers = Vec::new();
        for _ in 0..count.min(MAX_WORKERS) {
            // Thread creation is optional. Keep any workers already started
            // or use the serial path for the rest of this package.
            let Ok(worker) = Worker::spawn() else { break };
            workers.push(worker);
        }
        Self(workers)
    }

    fn automatic() -> Self {
        let cores = thread::available_parallelism().map_or(1, usize::from);
        Self::new(cores - 1)
    }

    fn encode(
        &mut self,
        input: &mut impl Read,
        left: &mut u64,
        digest: &mut Sha256,
        next: &mut Block,
        out: &mut impl Write,
        stats: &mut PayloadStats,
    ) -> Result<()> {
        let count = self.0.len();
        if count == 0 {
            return Ok(());
        }
        let mut sent = 0usize;
        while *left != 0 {
            // Overlap I/O and hashing with the previous compression, even
            // when only one background worker was available.
            next.read(input, left, digest)?;
            let worker = &mut self.0[sent % count];
            let spare = match worker.spare.take() {
                Some(block) => block,
                None => worker.finish(out, stats)?,
            };
            let block = std::mem::replace(next, spare);
            worker
                .send
                .send(block)
                .map_err(|_| anyhow::anyhow!("compression worker stopped"))?;
            sent += 1;
        }
        for i in sent.saturating_sub(count)..sent {
            let worker = &mut self.0[i % count];
            worker.spare = Some(worker.finish(out, stats)?);
        }
        Ok(())
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Disconnect both channels before joining, including on read/write
        // errors with blocks still in flight. No worker outlives the encoder.
        for worker in self.0.drain(..) {
            drop(worker.send);
            drop(worker.done);
            let _ = worker.handle.join();
        }
    }
}

pub(super) struct Encoder {
    seen: HashMap<(u64, [u8; 32]), u64>,
    compressor: Compress,
    serial: Block,
    pool: Option<Pool>,
    pub stats: PayloadStats,
}

impl Encoder {
    pub fn new(packed: bool) -> Self {
        Self {
            seen: HashMap::new(),
            compressor: Compress::new(Compression::fast(), true),
            serial: Block::new(),
            pool: None,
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
        let (file, actual) = SourceReader::default().open(path)?;
        ensure!(
            actual == size,
            "invalid or changed payload input: {}",
            path.display()
        );
        self.encode_entry(out, index, path, size, hash, file)
    }

    pub(super) fn encode_entry(
        &mut self,
        out: &mut impl Write,
        index: usize,
        path: &Path,
        size: u64,
        hash: &str,
        mut file: impl Read,
    ) -> Result<()> {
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
        if packed && !reference && size >= PARALLEL_MIN {
            let mut pool = self.pool.take().unwrap_or_else(Pool::automatic);
            pool.encode(
                &mut file,
                &mut left,
                &mut digest,
                &mut self.serial,
                out,
                &mut self.stats,
            )?;
            self.pool = Some(pool);
        }
        while left != 0 {
            self.serial.read(&mut file, &mut left, &mut digest)?;
            if reference {
                continue;
            }
            if !packed || size < MIN_BYTES {
                out.write_all(&self.serial.plain[..self.serial.len])?;
                continue;
            }
            self.serial.compress(&mut self.compressor)?;
            self.serial.emit(out, &mut self.stats)?;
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
