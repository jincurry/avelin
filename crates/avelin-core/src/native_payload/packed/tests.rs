use super::*;
use crate::{ComponentDefinition, FileResource, MANIFEST_SCHEMA_VERSION};
use flate2::write::ZlibEncoder;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture {
    path: PathBuf,
    manifest: Manifest,
}

impl Fixture {
    // First entry belongs to the optional component. It can supply bytes for
    // the required app even when it isn't part of the installation selection.
    fn new(runtime: &[u8], files: &[(&str, &[u8])]) -> Result<Self> {
        static ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "avelin-packed-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
            ID.fetch_add(1, Ordering::Relaxed),
        ));
        let core = ComponentDefinition::core();
        let extra = ComponentDefinition {
            id: "extra".into(),
            required: false,
            default_selected: false,
            ..core.clone()
        };
        let manifest = Manifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            install_scope: crate::InstallScope::CurrentUser,
            prerequisites: vec![],
            updates: None,
            components: vec![core, extra],
            app_id: "dev.avelin.packed".into(),
            app_name: "Packed".into(),
            app_version: "1.0.0".into(),
            entry: "app.exe".into(),
            directory_name: "Packed".into(),
            start_menu_shortcut: false,
            desktop_shortcut: false,
            runtime_sha256: Some(hash_bytes(runtime)),
            presentation: None,
            files: files
                .iter()
                .enumerate()
                .map(|(index, (path, bytes))| FileResource {
                    path: (*path).into(),
                    component_id: Some(if index == 0 { "extra" } else { "core" }.into()),
                    size: bytes.len() as u64,
                    sha256: hash_bytes(bytes),
                })
                .collect(),
        };
        manifest.validate()?;
        fs::create_dir(&path)?;
        let fixture = Self { path, manifest };
        fs::write(fixture.path.join("runtime"), runtime)?;
        for (name, bytes) in files {
            fs::write(fixture.path.join(name), bytes)?;
        }
        Ok(fixture)
    }

    fn write(&self) -> Result<PayloadStats> {
        write_with_format(
            &self.path,
            &self.path.join("runtime"),
            &self.manifest,
            &self.path.join("packed"),
            true,
        )
    }

    fn bytes(&self) -> Result<Vec<u8>> {
        fs::read(self.path.join("packed")).map_err(Into::into)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for name in self
            .manifest
            .files
            .iter()
            .map(|file| file.path.as_str())
            .chain(["runtime", "packed", "worker"])
        {
            let _ = fs::remove_file(self.path.join(name));
        }
        let _ = fs::remove_dir(&self.path);
    }
}

#[test]
fn indexed_reads_reuse_omitted_component_and_runtime_across_mixed_blocks() -> Result<()> {
    let runtime = vec![18; 1024];
    let mut app = vec![0; BLOCK];
    // Deterministic incompressible block followed by a tiny raw tail.
    for i in 0..(BLOCK / 32) {
        app.extend(Sha256::digest((i as u32).to_le_bytes()));
    }
    app.extend(b"end");
    let tiny = vec![b'a'; 1023];
    let fixture = Fixture::new(
        &runtime,
        &[
            ("optional.bin", &app),
            ("app.exe", &app),
            ("empty", b""),
            ("空", b""),
            ("small", &tiny),
            ("copy", &runtime),
        ],
    )?;
    let stats = fixture.write()?;
    let bytes = fixture.bytes()?;
    assert_eq!(stats.version, 2);
    assert_eq!(stats.compressed_blocks, 2);
    assert_eq!(stats.raw_blocks, 2);
    assert_eq!(stats.deduplicated_files, 3);
    assert_eq!(stats.deduplicated_bytes, (app.len() + runtime.len()) as u64);
    assert_eq!(
        stats.logical_bytes,
        2 * stats.deduplicated_bytes + tiny.len() as u64
    );
    assert_eq!(stats.stored_bytes, bytes.len() as u64);
    assert!(stats.stored_bytes < stats.logical_bytes - stats.deduplicated_bytes);
    assert!(fixture.write().is_err());
    assert_eq!(fixture.bytes()?, bytes);

    let worker = fixture.path.join("worker");
    let manifest = &fixture.manifest;
    crate::assemble(
        &fixture.path.join("runtime"),
        &fixture.path.join("packed"),
        manifest,
        &worker,
    )?;
    crate::verify_native_backend(&worker, manifest)?;
    let archive = NativeArchive::open(&worker)?;
    assert_eq!(archive.manifest(), manifest);
    assert_eq!(archive.runtime_length(), runtime.len() as u64);
    let selected = manifest.resolve_selection(&manifest.default_selection())?;
    assert_eq!(selected.files, manifest.files[1..]);
    assert_eq!(
        selected.payload_bytes,
        stats.logical_bytes - stats.deduplicated_bytes
    );
    let read = |index| {
        archive.with_entry(index, |entry| {
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            Ok(data)
        })
    };
    assert_eq!(read(Some(1))?, app);
    assert_eq!(read(Some(5))?, runtime);
    assert_eq!(read(Some(3))?, b"");
    assert_eq!(read(Some(4))?, tiny);
    assert_eq!(read(Some(2))?, b"");
    // A caller reading just one byte still leaves a partially decoded block.
    assert!(
        archive
            .with_entry(None, |entry| entry.read_exact(&mut [0]).map_err(Into::into))
            .is_err()
    );
    assert_eq!(read(Some(0))?, app);
    assert_eq!(read(None)?, runtime);
    assert!(read(Some(usize::MAX)).is_err());
    Ok(())
}

#[test]
fn references_require_exact_identity_and_direct_backward_targets() -> Result<()> {
    let fixture = Fixture::new(
        b"old",
        &[("optional", b"app"), ("app.exe", b"app"), ("copy", b"app")],
    )?;
    fixture.write()?;
    let bytes = fixture.bytes()?;
    // Construct the expected wire format independently, including both references.
    let mut expected = b"AVELIN-RUST-P002".to_vec();
    expected.extend(2u32.to_le_bytes());
    expected.extend(3u32.to_le_bytes());
    expected.extend(3u64.to_le_bytes());
    for literal in [b"old", b"app"] {
        expected.extend(3u64.to_le_bytes());
        expected.extend(literal);
    }
    let first = expected.len();
    for _ in 0..2 {
        expected.extend((1u64 << 63 | 1).to_le_bytes());
    }
    assert_eq!(bytes, expected);
    let manifest = &fixture.manifest;
    let check = |data: &[u8]| verify_stream(data, data.len() as u64, manifest);
    check(&bytes)?;
    for (offset, source) in [
        (32, 0),
        (first, 0),
        (first, 2),
        (first, 3),
        (first + 8, 2),
        (first, u64::MAX),
    ] {
        let mut forged = bytes.clone();
        forged[offset..offset + 8].copy_from_slice(&(REFERENCE | source).to_le_bytes());
        assert!(check(&forged).is_err(), "offset {offset}, source {source}");
    }
    for size in [4, MAX_SIZE, u64::MAX] {
        let mut forged = manifest.clone();
        forged.files[1].size = size;
        assert!(verify_stream(bytes.as_slice(), bytes.len() as u64, &forged).is_err());
    }
    let mut forged = manifest.clone();
    forged.files[2].sha256 = hash_bytes(b"bad");
    assert!(verify_stream(bytes.as_slice(), bytes.len() as u64, &forged).is_err());
    Ok(())
}

#[test]
fn corruption_and_truncation_fail_even_in_an_unselected_component() -> Result<()> {
    let fixture = Fixture::new(b"run", &[("optional", &[42; 1024]), ("app.exe", b"app")])?;
    fixture.write()?;
    let mut bytes = fixture.bytes()?;
    let check = |data: &[u8]| verify_stream(data, data.len() as u64, &fixture.manifest);
    check(&bytes)?;
    for end in 0..bytes.len() {
        assert!(check(&bytes[..end]).is_err(), "truncated at {end}");
    }
    let block = 32 + 8 + 3 + 8;
    let size = u32::from_le_bytes(bytes[block..block + 4].try_into()?) as usize;
    assert!(size < 1024);
    for index in [
        0,
        16,
        20,
        24,
        32,
        40,
        43,
        block + 4,
        block + 4 + size - 1,
        bytes.len() - 1,
    ] {
        bytes[index] ^= 1;
        assert!(check(&bytes).is_err(), "corruption at {index}");
        bytes[index] ^= 1;
    }
    for size in [0, 1025, u32::MAX] {
        let mut invalid = bytes.clone();
        invalid[block..block + 4].copy_from_slice(&size.to_le_bytes());
        assert!(check(&invalid).is_err());
    }
    assert!(verify_stream(bytes.as_slice(), bytes.len() as u64 - 1, &fixture.manifest).is_err());
    bytes.push(0);
    assert!(check(&bytes).is_err());
    Ok(())
}

#[test]
fn each_block_requires_one_complete_zlib_stream_with_exact_output_length() -> Result<()> {
    fn compress(n: usize) -> Result<Vec<u8>> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(&vec![0; n])?;
        Ok(encoder.finish()?)
    }
    let mut scratch = Scratch::new();
    let mut decode = |data: &[u8]| -> Result<u64> {
        let header = (data.len() as u32).to_le_bytes();
        let mut input = header.as_slice().chain(data);
        let mut decoder = Blocks::new(&mut input, &mut scratch, 1024);
        std::io::copy(&mut decoder, &mut std::io::sink())?;
        decoder.finish()
    };
    let good = compress(1024)?;
    assert_eq!(decode(&good)?, 4 + good.len() as u64);
    for n in [1023, 1025, 512 * 1024] {
        let bad = compress(n)?;
        assert!(bad.len() < 1024);
        assert!(decode(&bad).is_err());
    }
    assert!(decode(&good[..good.len() - 1]).is_err());
    assert!(decode(&[good.as_slice(), &[0]].concat()).is_err());
    assert!(decode(&[good.as_slice(), good.as_slice()].concat()).is_err());
    Ok(())
}

#[test]
fn writer_rechecks_duplicate_path_even_if_no_bytes_would_be_emitted() -> Result<()> {
    for changed in [b"bad".as_slice(), b"", b"longer"] {
        let fixture = Fixture::new(b"run", &[("optional", b"app"), ("app.exe", b"app")])?;
        fs::write(fixture.path.join("app.exe"), changed)?;
        assert!(fixture.write().is_err());
    }
    Ok(())
}
