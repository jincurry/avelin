//! Native worker payloads, little-endian. P001 is the original literal
//! format. P002 adds independently bounded zlib blocks and content references.
//! Only the validated manifest contains paths. Neither format permits a tail.
mod builder;
mod inputs;
mod packed;
use crate::{Manifest, hash_bytes, reject_reparse};
use anyhow::{Context, Result, ensure};
#[cfg(windows)]
pub use builder::PendingOutput;
pub use builder::{BuildHashes, assemble_pair};
pub use inputs::SourceReader;
pub use packed::PayloadStats;
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    fs::{File, OpenOptions},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};

pub const MAGIC: &[u8; 16] = b"AVELIN-RUST-P001";
/// The P002 reader embeds this diagnostic in both Windows executables.
/// Used only to catch accidental version skew, never to authenticate code.
pub const PACKED_READER: &str = "AVELIN_READER_P002: invalid packed version or count";
const VERSION: u32 = 1;
const HEADER_SIZE: u64 = 32;
const MAX_SIZE: u64 = 1024 * 1024 * 1024;

/// P001 only. Borrowed, fully checked payload slices in the manifest's file order.
#[derive(Debug)]
pub struct NativePayload<'a> {
    pub runtime: &'a [u8],
    pub files: Vec<&'a [u8]>,
}

#[derive(Clone, Copy)]
pub(crate) struct Entry {
    offset: u64,
    stored: u64,
    size: u64,
    blocks: bool,
    source: usize,
}

/// Verified ranges in a worker executable. The worker pins the executable
/// against writes and replacement until the transaction has finished.
pub struct NativeArchive {
    manifest: Manifest,
    file: RefCell<BufReader<File>>,
    position: Cell<Option<u64>>,
    start: u64,
    entries: Vec<Entry>,
    scratch: RefCell<Option<packed::Scratch>>,
}

impl NativeArchive {
    pub fn open(path: &Path) -> Result<Self> {
        let mut package = crate::overlay(path)?.context("native worker has no package")?;
        // The bounded metadata supplies expected lengths and digests only.
        // Do not expose it or access any paths before verifying the footer.
        package
            .file
            .seek(SeekFrom::Start(package.start + package.backend_len))?;
        let mut bytes = vec![0; package.metadata_len];
        package.file.read_exact(&mut bytes)?;
        let expected: Manifest = serde_json::from_slice(&bytes)?;
        drop(bytes);
        let (entries, manifest) =
            package.verify(|reader, length| verify_stream(reader, length, &expected))?;
        ensure!(
            expected == manifest,
            "worker manifest changed during verification"
        );
        Ok(Self {
            manifest,
            file: RefCell::new(BufReader::with_capacity(128 * 1024, package.file)),
            position: Cell::new(None),
            start: package.start,
            entries,
            scratch: RefCell::new(None),
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    pub fn runtime_length(&self) -> u64 {
        self.entries[0].size
    }

    /// The runtime has no file index. Adjacent payload entries usually share
    /// the same input buffer. Skipped components require no staging reads.
    pub fn with_entry<T>(
        &self,
        index: Option<usize>,
        consume: impl FnOnce(&mut dyn Read) -> Result<T>,
    ) -> Result<T> {
        let index = match index {
            Some(i) => i.checked_add(1).context("invalid index")?,
            None => 0,
        };
        let entry = *self.entries.get(index).context("invalid payload index")?;
        let offset = self.start + entry.offset;
        let mut file = self.file.try_borrow_mut()?;
        // Preserve read-ahead for adjacent small files. Partial reads and
        // failed consumers invalidate the cursor before the next entry.
        match self.position.take() {
            Some(previous) => file.seek_relative(offset as i64 - previous as i64)?,
            None => {
                file.seek(SeekFrom::Start(offset))?;
            }
        }
        let mut input = (&mut *file).take(entry.stored);
        let value = if entry.blocks {
            let mut scratch = self.scratch.try_borrow_mut()?;
            let mut decoder = packed::Blocks::new(
                &mut input,
                scratch.get_or_insert_with(packed::Scratch::new),
                entry.size,
            );
            let value = consume(&mut decoder)?;
            decoder.finish()?;
            value
        } else {
            consume(&mut input)?
        };
        ensure!(input.limit() == 0, "incomplete payload entry");
        self.position.set(Some(offset + entry.stored));
        Ok(value)
    }
}

// Use one parser for the worker (borrowed slices) and verification-only
// consumers (bounded memory). Both validate every entry, even optional ones.
trait PayloadReader {
    type Data;
    fn header<const N: usize>(&mut self) -> Result<[u8; N]>;
    fn checked_data(&mut self, length: u64, expected: &str) -> Result<Self::Data>;
    fn finish(self) -> Result<()>;
}

impl<'a> PayloadReader for &'a [u8] {
    type Data = &'a [u8];
    fn header<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.read_exact(&mut bytes)
            .context("truncated native payload")?;
        Ok(bytes)
    }
    fn checked_data(&mut self, length: u64, expected: &str) -> Result<Self::Data> {
        let (data, rest) = self
            .split_at_checked(usize::try_from(length)?)
            .context("truncated native payload")?;
        *self = rest;
        ensure!(
            hash_bytes(data).eq_ignore_ascii_case(expected),
            "native payload SHA-256 mismatch"
        );
        Ok(data)
    }
    fn finish(self) -> Result<()> {
        ensure!(self.is_empty(), "trailing native payload bytes");
        Ok(())
    }
}

struct Stream<R> {
    input: BufReader<R>,
    buffer: Vec<u8>,
}

impl<R: Read> PayloadReader for Stream<R> {
    type Data = u64;
    fn header<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.input
            .read_exact(&mut bytes)
            .context("truncated native payload")?;
        Ok(bytes)
    }
    fn checked_data(&mut self, length: u64, expected: &str) -> Result<u64> {
        let mut entry = (&mut self.input).take(length);
        let actual = crate::hash_reader(&mut entry, &mut self.buffer)?;
        ensure!(entry.limit() == 0, "truncated native payload");
        ensure!(
            actual.eq_ignore_ascii_case(expected),
            "native payload SHA-256 mismatch"
        );
        Ok(length)
    }
    fn finish(mut self) -> Result<()> {
        ensure!(
            self.input.read(&mut [0])? == 0,
            "trailing native payload bytes"
        );
        Ok(())
    }
}

fn parse_entries<R: PayloadReader>(
    mut reader: R,
    manifest: &Manifest,
) -> Result<(R::Data, Vec<R::Data>)> {
    let runtime_hash = manifest
        .runtime_sha256
        .as_deref()
        .context("native payload requires a runtime SHA-256")?;
    ensure!(
        &reader.header::<16>()? == MAGIC,
        "invalid native payload magic"
    );
    ensure!(
        u32::from_le_bytes(reader.header()?) == VERSION,
        "unsupported native payload version"
    );
    ensure!(
        u32::from_le_bytes(reader.header()?) as usize == manifest.files.len(),
        "native payload file count differs from manifest"
    );
    let runtime_length = u64::from_le_bytes(reader.header()?);
    ensure!(runtime_length > 0, "empty native runtime");
    let runtime = reader
        .checked_data(runtime_length, runtime_hash)
        .context("native runtime")?;
    let mut files = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        let length = u64::from_le_bytes(reader.header()?);
        ensure!(
            length == file.size,
            "native file length mismatch: {}",
            file.path
        );
        files.push(
            reader
                .checked_data(length, &file.sha256)
                .with_context(|| format!("native file: {}", file.path))?,
        );
    }
    reader.finish()?;
    Ok((runtime, files))
}

impl<'a> NativePayload<'a> {
    pub fn parse(bytes: &'a [u8], manifest: &Manifest) -> Result<Self> {
        manifest.validate()?;
        ensure!(
            bytes.len() as u64 <= MAX_SIZE,
            "native payload exceeds 1 GiB"
        );
        let (runtime, files) = parse_entries(bytes, manifest)?;
        Ok(Self { runtime, files })
    }
}

fn check_logical_size(runtime: u64, manifest: &Manifest) -> Result<()> {
    let total = manifest.files.iter().try_fold(
        HEADER_SIZE
            .checked_add(runtime)
            .context("native runtime size overflow")?,
        |total, file| {
            total
                .checked_add(8)
                .and_then(|n| n.checked_add(file.size))
                .context("native payload size overflow")
        },
    )?;
    ensure!(total <= MAX_SIZE, "logical native payload exceeds 1 GiB");
    Ok(())
}

pub(crate) fn verify_stream(
    input: impl Read,
    length: u64,
    manifest: &Manifest,
) -> Result<Vec<Entry>> {
    ensure!(length <= MAX_SIZE, "native payload exceeds 1 GiB");
    ensure!(manifest.files.len() <= 50_000, "too many native files");
    let mut reader = BufReader::with_capacity(128 * 1024, input);
    let mut magic = [0; 16];
    reader.read_exact(&mut magic)?;
    if &magic == packed::PACKED_MAGIC {
        return packed::verify(reader, length, manifest);
    }
    ensure!(&magic == MAGIC, "invalid native payload magic");
    let reader = Stream {
        input: BufReader::with_capacity(128 * 1024, magic.as_slice().chain(reader)),
        buffer: vec![0; 128 * 1024],
    };
    let (runtime, files) = parse_entries(reader, manifest)?;
    let mut entries = Vec::with_capacity(files.len() + 1);
    let mut next = HEADER_SIZE;
    for (source, size) in std::iter::once(runtime).chain(files).enumerate() {
        if source != 0 {
            next += 8;
        }
        entries.push(Entry {
            offset: next,
            stored: size,
            size,
            blocks: false,
            source,
        });
        next += size;
    }
    ensure!(next == length, "native index length mismatch");
    Ok(entries)
}

/// Write a new native payload; existing outputs are never replaced. A failed
/// copy leaves its incomplete output for the build's private staging evidence.
pub fn write_payload(
    source: &Path,
    runtime: &Path,
    manifest: &Manifest,
    output: &Path,
) -> Result<()> {
    write_with_format(source, runtime, manifest, output, false).map(|_| ())
}

/// The legacy writer is available for consumers with P001-only readers.
pub fn write_with_format(
    source: &Path,
    runtime: &Path,
    manifest: &Manifest,
    output: &Path,
    packed: bool,
) -> Result<PayloadStats> {
    reject_reparse(output)?;
    let runtime_length = validate_source(source, runtime, manifest)?;
    let mut output_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .with_context(|| format!("create new native payload {}", output.display()))?;
    let mut stats = encode(
        source,
        runtime,
        runtime_length,
        manifest,
        &mut output_file,
        packed,
    )?;
    output_file.sync_all()?;
    stats.stored_bytes = output_file.metadata()?.len();
    ensure!(
        stats.stored_bytes <= MAX_SIZE,
        "native payload exceeds 1 GiB"
    );
    Ok(stats)
}

fn validate_source(source: &Path, runtime: &Path, manifest: &Manifest) -> Result<u64> {
    manifest.validate()?;
    reject_reparse(source)?;
    reject_reparse(runtime)?;
    ensure!(source.is_dir(), "native payload source is not a directory");
    ensure!(
        manifest.runtime_sha256.is_some(),
        "native payload requires a runtime SHA-256"
    );
    let runtime_length = std::fs::metadata(runtime)?.len();
    ensure!(runtime_length > 0, "empty native runtime");
    check_logical_size(runtime_length, manifest)?;
    Ok(runtime_length)
}

fn encode(
    source: &Path,
    runtime: &Path,
    runtime_length: u64,
    manifest: &Manifest,
    output: impl Write,
    packed: bool,
) -> Result<PayloadStats> {
    let runtime_hash = manifest
        .runtime_sha256
        .as_deref()
        .context("missing runtime hash")?;
    let mut out = BufWriter::with_capacity(128 * 1024, output);
    let mut encoder = packed::Encoder::new(packed);
    out.write_all(if packed { packed::PACKED_MAGIC } else { MAGIC })?;
    out.write_all(&encoder.stats.version.to_le_bytes())?;
    out.write_all(&(manifest.files.len() as u32).to_le_bytes())?;
    out.write_all(&runtime_length.to_le_bytes())?;
    encoder.write(&mut out, 0, runtime, runtime_length, runtime_hash)?;
    inputs::write_entries(&mut encoder, &mut out, source, &manifest.files)?;
    out.flush()?;
    Ok(encoder.stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileResource, SCHEMA_VERSION};
    use std::path::PathBuf;

    fn manifest() -> Manifest {
        Manifest {
            schema_version: SCHEMA_VERSION,
            install_scope: crate::InstallScope::CurrentUser,
            prerequisites: vec![],
            updates: None,
            components: vec![],
            app_id: "dev.avelin.native-fixture".into(),
            app_name: "Native fixture".into(),
            app_version: "1.0.0".into(),
            entry: "app.exe".into(),
            directory_name: "NativeFixture".into(),
            start_menu_shortcut: false,
            desktop_shortcut: false,
            runtime_sha256: Some(hash_bytes(b"runtime")),
            presentation: None,
            files: [("app.exe", &b"app"[..]), (r"中文\empty.txt", &b""[..])]
                .into_iter()
                .map(|(path, bytes)| FileResource {
                    component_id: None,
                    path: path.into(),
                    size: bytes.len() as u64,
                    sha256: hash_bytes(bytes),
                })
                .collect(),
        }
    }

    fn encoded() -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(1_u32.to_le_bytes());
        bytes.extend(2_u32.to_le_bytes());
        bytes.extend(7_u64.to_le_bytes());
        bytes.extend(b"runtime");
        bytes.extend(3_u64.to_le_bytes());
        bytes.extend(b"app");
        bytes.extend(0_u64.to_le_bytes());
        bytes
    }

    #[test]
    fn verification_only_matches_borrowed_parser_for_damage_and_truncation() {
        let m = manifest();
        let bytes = encoded();
        let check = |slice: &[u8]| {
            assert_eq!(
                verify_stream(slice, slice.len() as u64, &m).is_ok(),
                NativePayload::parse(slice, &m).is_ok()
            );
        };
        check(&bytes);
        for i in 0..bytes.len() {
            check(&bytes[..i]);
            let mut damaged = bytes.clone();
            damaged[i] ^= 0x80;
            check(&damaged);
        }
        let mut trailing = bytes;
        trailing.push(0);
        check(&trailing);
    }

    #[test]
    fn parses_borrowed_runtime_and_ordered_files_including_empty_unicode_path() {
        let bytes = encoded();
        let parsed = NativePayload::parse(&bytes, &manifest()).unwrap();
        assert_eq!(parsed.runtime, b"runtime");
        assert_eq!(parsed.runtime.as_ptr(), bytes[32..].as_ptr());
        assert_eq!(parsed.files, [b"app".as_slice(), b"".as_slice()]);
    }

    #[test]
    fn component_selection_preserves_full_payload_offsets_and_hash_validation() {
        let mut manifest = manifest();
        manifest.schema_version = crate::MANIFEST_SCHEMA_VERSION;
        let core = crate::ComponentDefinition::core();
        let mut optional = core.clone();
        optional.id = "extra".into();
        optional.required = false;
        optional.default_selected = false;
        manifest.components = vec![core, optional];
        manifest.files[0].component_id = Some("core".into());
        manifest.files[1].component_id = Some("extra".into());
        let mut bytes = encoded();
        let parsed = NativePayload::parse(&bytes, &manifest).unwrap();
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(
            manifest
                .resolve_selection(&["core".into()])
                .unwrap()
                .files
                .len(),
            1
        );
        // Even the unselected optional file's length is checked. A reader must
        // never reinterpret a complete payload using a filtered manifest.
        let optional_length_offset = bytes.len() - 8;
        bytes[optional_length_offset] = 1;
        assert!(NativePayload::parse(&bytes, &manifest).is_err());
        bytes = encoded();
        manifest.files[1].sha256 = hash_bytes(b"different optional content");
        assert!(NativePayload::parse(&bytes, &manifest).is_err());
    }

    #[test]
    fn all_truncations_and_trailing_bytes_are_rejected() {
        let mut bytes = encoded();
        for length in 0..bytes.len() {
            assert!(
                NativePayload::parse(&bytes[..length], &manifest()).is_err(),
                "accepted truncation at {length}"
            );
        }
        bytes.push(0);
        assert!(NativePayload::parse(&bytes, &manifest()).is_err());
    }

    #[test]
    fn malformed_headers_lengths_and_hashes_are_rejected_without_panics() {
        for offset in [0, 16, 20, 24, 32, 39, 47, 50] {
            let mut bytes = encoded();
            bytes[offset] ^= 0xff;
            assert!(
                NativePayload::parse(&bytes, &manifest()).is_err(),
                "accepted corruption at {offset}"
            );
        }
        let mut bytes = encoded();
        bytes[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(NativePayload::parse(&bytes, &manifest()).is_err());
        let mut manifest = manifest();
        manifest.files[0].size = u64::MAX;
        bytes = encoded();
        bytes[39..47].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(NativePayload::parse(&bytes, &manifest).is_err());
    }

    #[test]
    fn requires_valid_manifest_and_trusted_runtime_digest() {
        let bytes = encoded();
        let mut m = manifest();
        m.runtime_sha256 = None;
        assert!(NativePayload::parse(&bytes, &m).is_err());
        m.runtime_sha256 = Some(hash_bytes(b"other runtime"));
        assert!(NativePayload::parse(&bytes, &m).is_err());
        m = manifest();
        m.files[0].sha256 = hash_bytes(b"other file");
        assert!(NativePayload::parse(&bytes, &m).is_err());
        m = manifest();
        m.files[1].path = r"..\escaped.txt".into();
        assert!(NativePayload::parse(&bytes, &m).is_err());
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "avelin-native-payload-{}-{now}-{serial}",
                std::process::id()
            ));
            std::fs::create_dir(&path).unwrap();
            std::fs::create_dir(path.join("中文")).unwrap();
            std::fs::write(path.join("runtime.exe"), b"runtime").unwrap();
            std::fs::write(path.join("app.exe"), b"app").unwrap();
            std::fs::write(path.join("中文/empty.txt"), b"").unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            for name in [
                "runtime.exe",
                "app.exe",
                "中文/empty.txt",
                "payload.bin",
                "worker.exe",
                "backend.exe",
                "setup.exe",
            ] {
                let _ = std::fs::remove_file(self.0.join(name));
            }
            let _ = std::fs::remove_dir(self.0.join("中文"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn streamed_pair_matches_individual_layers_and_digests_in_both_formats() -> Result<()> {
        // Force short writes, including in headers and hashes. A digest must
        // only account for bytes the destination actually accepted.
        #[derive(Default)]
        struct Short(Vec<u8>);
        impl Write for Short {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let n = bytes.len().min(if bytes.len() > 113 { 113 } else { 5 });
                self.0.extend_from_slice(&bytes[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for packed in [false, true] {
            let fixture = Fixture::new();
            let runtime = fixture.0.join("runtime.exe");
            let worker = fixture.0.join("worker.exe");
            let payload = fixture.0.join("payload.bin");
            let backend = fixture.0.join("backend.exe");
            let setup = fixture.0.join("setup.exe");
            let worker_bytes = b"standalone worker";
            std::fs::write(&worker, worker_bytes)?;
            let mut expected = manifest();
            // A compressed block, a raw tail and identical content at a second path.
            let bytes = vec![0x51; 256 * 1024 + 3];
            for file in &mut expected.files {
                file.sha256 = hash_bytes(&bytes);
                file.size = bytes.len() as u64;
            }
            std::fs::write(fixture.0.join("app.exe"), &bytes)?;
            std::fs::write(fixture.0.join("中文/empty.txt"), &bytes)?;
            let stats = write_with_format(&fixture.0, &runtime, &expected, &payload, packed)?;
            crate::assemble(&worker, &payload, &expected, &backend)?;
            crate::assemble(&runtime, &backend, &expected, &setup)?;
            let mut streamed_backend = Short::default();
            let mut streamed_setup = Short::default();
            let hashes = assemble_pair(
                &fixture.0,
                &runtime,
                &worker,
                &hash_bytes(worker_bytes),
                &expected,
                packed,
                (&mut streamed_backend, &mut streamed_setup),
            )?;
            assert_eq!(
                serde_json::to_value(hashes.payload)?,
                serde_json::to_value(stats)?
            );
            assert_eq!(hashes.payload.deduplicated_files, u64::from(packed));
            assert_eq!(hashes.payload.compressed_blocks, u64::from(packed));
            assert_eq!(hashes.payload.raw_blocks, u64::from(packed));
            assert_eq!(streamed_backend.0, std::fs::read(&backend)?);
            assert_eq!(streamed_setup.0, std::fs::read(&setup)?);
            assert_eq!(hashes.backend, crate::hash_file(&backend)?);
            assert_eq!(hashes.setup, crate::hash_file(&setup)?);
            assert_eq!(
                hashes.backend,
                crate::verify_native_backend_with_sha256(&backend, &expected)?
            );
            crate::verify_setup(&setup, &expected, &hashes.backend)?;
        }
        Ok(())
    }

    #[test]
    fn streamed_pair_propagates_partial_writes_and_final_flush_errors() -> Result<()> {
        struct FailingSink {
            bytes: usize,
            fail_at_flush: Option<usize>,
        }
        impl Write for FailingSink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes += bytes.len();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_at_flush == Some(self.bytes) {
                    return Err(std::io::Error::other("failed to flush final footer"));
                }
                Ok(())
            }
        }
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.exe");
        let worker = fixture.0.join("worker.exe");
        std::fs::write(&worker, b"worker")?;
        let worker_hash = hash_bytes(b"worker");
        let expected = manifest();
        let build = |backend: &mut &mut [u8], setup: &mut &mut [u8]| {
            assemble_pair(
                &fixture.0,
                &runtime,
                &worker,
                &worker_hash,
                &expected,
                true,
                (backend, setup),
            )
        };
        let mut backend = vec![0; 4096];
        let mut setup = vec![0; 4096];
        let mut backend_tail = backend.as_mut_slice();
        let mut setup_tail = setup.as_mut_slice();
        build(&mut backend_tail, &mut setup_tail)?;
        let backend_len = 4096 - backend_tail.len();
        let setup_len = 4096 - setup_tail.len();
        for (a, b) in [
            (0, setup_len),
            (backend_len, 3),
            (12, setup_len),
            (backend_len, 19),
            (backend_len - 1, setup_len),
            (backend_len, setup_len - 1),
        ] {
            let result = build(&mut &mut backend[..a], &mut &mut setup[..b]);
            let error = result.err().expect("partial output accepted");
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::WriteZero
            );
        }
        for fail_backend in [true, false] {
            let mut backend = FailingSink {
                bytes: 0,
                fail_at_flush: fail_backend.then_some(backend_len),
            };
            let mut setup = FailingSink {
                bytes: 0,
                fail_at_flush: (!fail_backend).then_some(setup_len),
            };
            let result = assemble_pair(
                &fixture.0,
                &runtime,
                &worker,
                &worker_hash,
                &expected,
                true,
                (&mut backend, &mut setup),
            );
            assert!(
                result.is_err(),
                "ignored flush error, backend = {fail_backend}"
            );
        }
        Ok(())
    }

    #[test]
    fn streamed_pair_checks_worker_runtime_and_payload_against_inventory() -> Result<()> {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.exe");
        let worker = fixture.0.join("worker.exe");
        let app = fixture.0.join("app.exe");
        std::fs::write(&worker, b"worker")?;
        for (path, changed) in [
            (&worker, b"broken".as_slice()),
            (&worker, b""),
            (&runtime, b"corrupt"),
            (&app, b"bad"),
        ] {
            let original = std::fs::read(path)?;
            std::fs::write(path, changed)?;
            assert!(
                assemble_pair(
                    &fixture.0,
                    &runtime,
                    &worker,
                    &hash_bytes(b"worker"),
                    &manifest(),
                    true,
                    (&mut std::io::sink(), &mut std::io::sink())
                )
                .is_err()
            );
            std::fs::write(path, original)?;
        }
        Ok(())
    }

    #[test]
    fn indexed_worker_reads_bounded_entries_in_any_order_and_rejects_corruption() -> Result<()> {
        let fixture = Fixture::new();
        let payload = fixture.0.join("payload.bin");
        let runtime = fixture.0.join("runtime.exe");
        let worker = fixture.0.join("worker.exe");
        let data = vec![0xab; 512 * 1024 + 3];
        std::fs::write(fixture.0.join("app.exe"), &data)?;
        let mut expected = manifest();
        expected.files[0].size = data.len() as u64;
        expected.files[0].sha256 = hash_bytes(&data);
        write_payload(&fixture.0, &runtime, &expected, &payload)?;
        crate::assemble(&runtime, &payload, &expected, &worker)?;
        let archive = NativeArchive::open(&worker)?;
        assert_eq!(archive.manifest(), &expected);
        let read = |index| {
            archive.with_entry(index, |input| {
                let mut bytes = Vec::new();
                input.read_to_end(&mut bytes)?;
                Ok(bytes)
            })
        };
        assert_eq!(read(Some(1))?, b"");
        assert_eq!(read(Some(0))?, data);
        assert_eq!(read(None)?, b"runtime");
        assert!(read(Some(2)).is_err());
        assert!(archive.with_entry(Some(0), |_| Ok(())).is_err());
        assert_eq!(read(None)?, b"runtime");
        drop(archive);
        let mut bytes = std::fs::read(&worker)?;
        bytes[512] ^= 1;
        std::fs::write(&worker, bytes)?;
        assert!(NativeArchive::open(&worker).is_err());
        Ok(())
    }

    #[test]
    fn writer_round_trips_exact_bytes_and_preserves_existing_output() {
        let fixture = Fixture::new();
        let output = fixture.0.join("payload.bin");
        let runtime = fixture.0.join("runtime.exe");
        write_payload(&fixture.0, &runtime, &manifest(), &output).unwrap();
        let bytes = std::fs::read(&output).unwrap();
        assert_eq!(bytes, encoded());
        NativePayload::parse(&bytes, &manifest()).unwrap();
        assert!(write_payload(&fixture.0, &runtime, &manifest(), &output).is_err());
        assert_eq!(std::fs::read(output).unwrap(), bytes);
    }

    #[test]
    fn writer_refuses_size_and_hash_changes_after_inventory() {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.exe");
        let output = fixture.0.join("payload.bin");
        for changed in [b"bad".as_slice(), b"longer".as_slice(), b"".as_slice()] {
            std::fs::write(fixture.0.join("app.exe"), changed).unwrap();
            assert!(write_payload(&fixture.0, &runtime, &manifest(), &output).is_err());
            std::fs::remove_file(&output).unwrap();
        }
        std::fs::write(&runtime, b"corrupt").unwrap();
        assert!(write_payload(&fixture.0, &runtime, &manifest(), &output).is_err());
    }

    #[test]
    fn writer_rejects_oversized_or_invalid_inventory_before_creating_output() {
        let fixture = Fixture::new();
        let runtime = fixture.0.join("runtime.exe");
        let output = fixture.0.join("payload.bin");
        for size in [MAX_SIZE, u64::MAX] {
            let mut m = manifest();
            m.files[0].size = size;
            assert!(write_payload(&fixture.0, &runtime, &m, &output).is_err());
            assert!(!output.exists());
        }
        let mut m = manifest();
        m.files[1].path = r"..\escape.txt".into();
        assert!(write_payload(&fixture.0, &runtime, &m, &output).is_err());
        assert!(!output.exists());
    }
}
