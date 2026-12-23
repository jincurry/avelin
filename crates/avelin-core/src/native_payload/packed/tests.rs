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

#[test]
fn parallel_blocks_match_serial_bytes_stats_and_order_across_entries() -> Result<()> {
    let runtime = vec![0x5a; PARALLEL_MIN as usize];
    let mut app = vec![0; 9 * BLOCK + 7];
    let mut seed = 907u64;
    for (i, chunk) in app.chunks_mut(BLOCK).enumerate() {
        if i % 3 == 0 {
            for b in chunk {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *b = seed as u8;
            }
        } else {
            chunk.fill(17 + i as u8);
        }
    }
    let fixture = Fixture::new(
        &runtime,
        &[
            ("optional", &app),
            ("app.exe", &app),
            ("short", &[78; 1200]),
        ],
    )?;
    let write = |count: usize| -> Result<_> {
        let mut encoder = Encoder::new(true);
        encoder.pool = Some(Pool::new(count));
        let ids = |enc: &Encoder| {
            enc.pool
                .as_ref()
                .unwrap()
                .0
                .iter()
                .map(|worker| worker.handle.thread().id())
                .collect::<Vec<_>>()
        };
        let workers = ids(&encoder);
        assert_eq!(workers.len(), count.min(MAX_WORKERS));
        let mut output = Vec::new();
        encoder.write(
            &mut output,
            0,
            &fixture.path.join("runtime"),
            runtime.len() as u64,
            fixture.manifest.runtime_sha256.as_deref().unwrap(),
        )?;
        for (i, f) in fixture.manifest.files.iter().enumerate() {
            encoder.write(
                &mut output,
                i + 1,
                &fixture.path.join(&f.path),
                f.size,
                &f.sha256,
            )?;
            assert_eq!(ids(&encoder), workers);
        }
        assert!(encoder.stats.compressed_blocks > 0 && encoder.stats.raw_blocks > 0);
        assert_eq!(encoder.stats.deduplicated_files, 1);
        assert_eq!(encoder.stats.deduplicated_bytes, app.len() as u64);
        Ok((output, serde_json::to_value(encoder.stats)?))
    };
    let serial = write(0)?;
    for count in [1, 3, MAX_WORKERS + 1] {
        assert_eq!(write(count)?, serial, "workers {count}");
    }
    let stats = fixture.write()?;
    let bytes = fixture.bytes()?;
    assert_eq!(&bytes[HEADER_SIZE as usize..], serial.0);
    verify_stream(bytes.as_slice(), stats.stored_bytes, &fixture.manifest)?;
    Ok(())
}

#[test]
fn partial_output_and_changed_large_inputs_fail_without_leaving_pending_work() -> Result<()> {
    let app = vec![0x51; PARALLEL_MIN as usize + 1];
    let fixture = Fixture::new(b"run", &[("optional", &app), ("app.exe", &app)])?;
    let f = &fixture.manifest.files[0];
    let path = fixture.path.join(&f.path);
    let mut encoder = Encoder::new(true);
    encoder.pool = Some(Pool::new(3));
    let mut destination = [0; 16];
    let error = encoder
        .write(&mut destination.as_mut_slice(), 1, &path, f.size, &f.sha256)
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::WriteZero
    );
    assert!(encoder.pool.is_none());
    for changed in ["optional", "app.exe"] {
        let path = fixture.path.join(changed);
        fs::write(&path, vec![0; app.len()])?;
        let mut encoder = Encoder::new(true);
        encoder.pool = Some(Pool::new(2));
        let error = fixture
            .manifest
            .files
            .iter()
            .enumerate()
            .try_for_each(|(i, file)| {
                encoder.write(
                    &mut io::sink(),
                    i + 1,
                    &fixture.path.join(&file.path),
                    file.size,
                    &file.sha256,
                )
            })
            .unwrap_err();
        assert!(error.to_string().contains("native input changed"));
        fs::write(path, &app)?;
    }
    Ok(())
}

#[test]
fn small_file_prefetch_preserves_order_references_and_failures() -> Result<()> {
    use crate::native_payload::inputs::write_with_readers;
    let mut names: Vec<_> = (0..193).map(|i| format!("file-{i:03}.bin")).collect();
    names[1] = "app.exe".into();
    let inputs: Vec<_> = (0..names.len())
        .map(|i| {
            vec![
                (i % 19) as u8;
                match i % 23 {
                    0 => 16 * 1024 + 1,
                    1 => 0,
                    2 => 16 * 1024,
                    _ => 1024,
                }
            ]
        })
        .collect();
    let entries: Vec<_> = names
        .iter()
        .zip(&inputs)
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let fixture = Fixture::new(b"runtime", &entries)?;
    let files = &fixture.manifest.files;
    for packed in [true, false] {
        let encode = |workers| -> Result<_> {
            let mut encoder = Encoder::new(packed);
            let mut output = vec![];
            write_with_readers(&mut encoder, &mut output, &fixture.path, files, workers)?;
            Ok((output, encoder.stats))
        };
        let serial = encode(1)?;
        let parallel = encode(4)?;
        assert_eq!(serial.0, parallel.0);
        assert_eq!(
            serde_json::to_value(serial.1)?,
            serde_json::to_value(parallel.1)?
        );
        assert_eq!(parallel.1.deduplicated_files > 0, packed);
        assert!(
            write_with_readers(
                &mut Encoder::new(packed),
                &mut [0u8; 8].as_mut_slice(),
                &fixture.path,
                files,
                4
            )
            .is_err()
        );
    }
    // Report the earliest invalid entry even when another reader fails first.
    fs::write(fixture.path.join(&names[3]), [0; 1024])?;
    fs::write(fixture.path.join(&names[65]), [1])?;
    let error = write_with_readers(
        &mut Encoder::new(true),
        &mut vec![],
        &fixture.path,
        files,
        4,
    )
    .unwrap_err();
    assert!(error.to_string().contains(&names[3]), "{error:#}");
    Ok(())
}

#[test]
fn small_entries_and_legacy_payloads_do_not_start_compression_workers() -> Result<()> {
    let runtime = vec![55; PARALLEL_MIN as usize];
    let fixture = Fixture::new(&runtime, &[("optional", b"x"), ("app.exe", &[0; 8192])])?;
    let mut packed = Encoder::new(true);
    for (i, file) in fixture.manifest.files.iter().enumerate() {
        packed.write(
            &mut io::sink(),
            i + 1,
            &fixture.path.join(&file.path),
            file.size,
            &file.sha256,
        )?;
    }
    assert!(packed.pool.is_none());
    assert_eq!(packed.stats.compressed_blocks, 1);
    let mut legacy = Encoder::new(false);
    let mut bytes = vec![];
    legacy.write(
        &mut bytes,
        0,
        &fixture.path.join("runtime"),
        runtime.len() as u64,
        fixture.manifest.runtime_sha256.as_deref().unwrap(),
    )?;
    assert!(legacy.pool.is_none());
    assert_eq!(bytes, runtime);
    Ok(())
}
