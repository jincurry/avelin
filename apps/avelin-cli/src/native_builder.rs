//! Assemble the Rust worker, payload and runtime into a self-contained installer.
use anyhow::{Context, Result, ensure};
#[cfg(test)]
use avelin_core::native_payload::NativePayload;
use avelin_core::{
    Manifest, hash_file,
    native_payload::{PendingOutput, assemble_pair},
    reject_reparse,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub fn build(
    config: &Path,
    output: &Path,
    runtime: Option<PathBuf>,
    worker: Option<PathBuf>,
    legacy_payload: bool,
) -> Result<()> {
    let (source, manifest) = crate::config::load(config)?;
    let components = crate::components::resolve(runtime, worker)?;
    let report = build_resolved(&source, manifest, output, &components, !legacy_payload)?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

fn verify_hash(path: &Path, expected: &str, label: &str) -> Result<()> {
    ensure!(
        hash_file(path)? == expected,
        "{label} changed while building"
    );
    Ok(())
}

// Scan while hashing the input. Assembly checks the bytes it actually emits
// against the same digest. Include a small overlap so
// an arbitrary file read boundary cannot split a capability marker.
fn component_hash(path: &Path, label: &str, packed: bool) -> Result<String> {
    if !packed {
        return hash_file(path);
    }
    struct Probe {
        tail: Vec<u8>,
        found: bool,
    }
    impl std::io::Write for Probe {
        fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
            let marker = avelin_core::native_payload::PACKED_READER.as_bytes();
            if !self.found {
                self.tail.extend_from_slice(chunk);
                self.found = memchr::memmem::find(&self.tail, marker).is_some();
                let keep = self.tail.len().saturating_sub(marker.len() - 1);
                self.tail.drain(..keep);
            }
            Ok(chunk.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut probe = Probe {
        tail: Vec::with_capacity(128 * 1024 + 128),
        found: false,
    };
    let digest = avelin_core::copy_hashed(
        &mut fs::File::open(path)?,
        &mut probe,
        &mut vec![0; 128 * 1024],
    )?;
    ensure!(
        probe.found,
        "{label} lacks P002 support. Use the matching developer kit or --legacy-payload for P001 readers"
    );
    Ok(digest)
}

// Overlap independent full-file passes. Both checks must succeed before the
// next stage, and a thread never outlives the files it reads.
fn paired<A: Send, B>(
    background: impl FnOnce() -> Result<A> + Send,
    foreground: impl FnOnce() -> Result<B>,
) -> Result<(A, B)> {
    std::thread::scope(|scope| {
        let task = std::thread::Builder::new().spawn_scoped(scope, background)?;
        let result = foreground();
        let first = task
            .join()
            .map_err(|_| anyhow::anyhow!("build check thread panicked"))??;
        Ok((first, result?))
    })
}

fn build_resolved(
    source: &Path,
    mut manifest: Manifest,
    output: &Path,
    components: &crate::components::Resolved,
    packed: bool,
) -> Result<serde_json::Value> {
    let (runtime_hash, worker_hash) = paired(
        || component_hash(&components.runtime, "runtime", packed),
        || component_hash(&components.worker, "Rust worker", packed),
    )?;
    manifest.runtime_sha256 = Some(runtime_hash);
    ensure!(
        fs::metadata(&components.worker)?.len() > 0,
        "empty Rust worker"
    );
    let output = std::path::absolute(output)?;
    let backend = output.with_extension("backend.exe");
    let metadata = output.with_extension("manifest.json");
    let parent = output.parent().context("output parent")?;
    reject_reparse(parent)?;
    fs::create_dir_all(parent)?;
    reject_reparse(parent)?;
    for path in [&output, &backend, &metadata] {
        reject_reparse(path)?;
        ensure!(
            !path.try_exists()?,
            "build output already exists: {}",
            path.display()
        );
    }
    ensure!(
        ![&backend, &metadata]
            .iter()
            .any(|path| avelin_core::same_windows_name(
                &output.to_string_lossy(),
                &path.to_string_lossy()
            )),
        "build output paths overlap"
    );
    let stage = parent.join(format!("avelin-build-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir(&stage)?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_hash = avelin_core::hash_bytes(&manifest_bytes);
    let part =
        |path: &Path| PendingOutput::create(path, &uuid::Uuid::new_v4().simple().to_string());
    let mut staged_backend = part(&backend)?;
    let mut staged_setup = part(&output)?;
    let mut staged_metadata = part(&metadata)?;
    // Keep a small, explicit diagnostic instead of independent executable copies.
    crate::build_output::write_new_file(
        &stage.join("build.json"),
        &serde_json::to_vec(&serde_json::json!({
            "backend_part": staged_backend.path(), "setup_part": staged_setup.path(), "manifest_part": staged_metadata.path(),
            "manifest_sha256": manifest_hash, "worker_sha256": worker_hash,
        }))?,
    )?;
    staged_metadata.writer().write_all(&manifest_bytes)?;
    staged_metadata.writer().sync_all()?;
    verify_hash(staged_metadata.path(), &manifest_hash, "staged manifest")?;
    let hashes = assemble_pair(
        source,
        &components.runtime,
        &components.worker,
        &worker_hash,
        &manifest,
        packed,
        (staged_backend.writer(), staged_setup.writer()),
    )?;
    staged_backend.writer().sync_all()?;
    staged_setup.writer().sync_all()?;
    paired(
        || {
            let raw =
                avelin_core::verify_native_backend_with_sha256(staged_backend.path(), &manifest)?;
            ensure!(raw == hashes.backend, "staged worker changed");
            Ok(())
        },
        || avelin_core::verify_setup(staged_setup.path(), &manifest, &hashes.backend),
    )?;
    // Keep the public Setup absent until the sidecars are ready. Each rename
    // operates on the original handle, even if a competing filename appeared.
    let _backend_lock = staged_backend.publish()?;
    let _manifest_lock = staged_metadata.publish()?;
    verify_hash(&metadata, &manifest_hash, "published manifest")?;
    let _setup_lock = staged_setup.publish()?;
    paired(
        || verify_hash(&backend, &hashes.backend, "published backend"),
        || verify_hash(&output, &hashes.setup, "published setup"),
    )?;
    Ok(serde_json::json!({
        "engine": "rust", "setup": output, "backend": backend, "manifest": metadata,
        "payload": hashes.payload,
        "stage": stage, "signed": false, "files": manifest.files.len(),
        "runtime_path": components.runtime, "rust_worker_path": components.worker,
        "tool_version": env!("CARGO_PKG_VERSION"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use avelin_core::{FileResource, SCHEMA_VERSION, hash_bytes};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("avelin-native-build-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join("payload")).unwrap();
            fs::write(root.join("payload/app.exe"), b"application bytes").unwrap();
            // Reader fixtures need no executable PE header and are never run.
            fs::write(root.join("runtime.exe"), b"runtime fixture bytes").unwrap();
            fs::write(root.join("worker.exe"), b"worker fixture bytes").unwrap();
            Self(root)
        }
        fn components(&self) -> crate::components::Resolved {
            crate::components::Resolved {
                runtime: self.0.join("runtime.exe"),
                worker: self.0.join("worker.exe"),
            }
        }
        fn manifest(&self) -> Manifest {
            Manifest {
                schema_version: SCHEMA_VERSION,
                install_scope: avelin_core::InstallScope::CurrentUser,
                prerequisites: vec![],
                updates: None,
                components: vec![],
                app_id: "dev.avelin.native-build-test".into(),
                app_name: "Native Build".into(),
                app_version: "1.0.0".into(),
                entry: "app.exe".into(),
                directory_name: "NativeBuild".into(),
                start_menu_shortcut: false,
                desktop_shortcut: false,
                runtime_sha256: None,
                presentation: None,
                files: vec![FileResource {
                    component_id: None,
                    path: "app.exe".into(),
                    size: 17,
                    sha256: hash_bytes(b"application bytes"),
                }],
            }
        }
        fn build(&self) -> Result<serde_json::Value> {
            build_resolved(
                &self.0.join("payload"),
                self.manifest(),
                &self.0.join("Setup.exe"),
                &self.components(),
                false,
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // This UUID-named root is created exclusively by the fixture.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn packed_build_requires_paired_readers_even_across_buffer_boundaries() -> Result<()> {
        let f = Fixture::new();
        let build = || {
            build_resolved(
                &f.0.join("payload"),
                f.manifest(),
                &f.0.join("Setup.exe"),
                &f.components(),
                true,
            )
        };
        let mut marker = vec![0; 128 * 1024 - 7];
        marker.extend(avelin_core::native_payload::PACKED_READER.as_bytes());
        for name in ["runtime.exe", "worker.exe"] {
            assert!(
                build()
                    .unwrap_err()
                    .to_string()
                    .contains("--legacy-payload")
            );
            assert!(!f.0.join("Setup.exe").exists());
            fs::write(f.0.join(name), &marker)?;
        }
        assert_eq!(build()?["payload"]["version"], 2);
        Ok(())
    }

    #[test]
    fn builds_two_verified_layers_and_matching_manifest() {
        let fixture = Fixture::new();
        let report = fixture.build().unwrap();
        assert_eq!(report["engine"], "rust");
        let stage = Path::new(report["stage"].as_str().unwrap());
        assert_eq!(fs::read_dir(stage).unwrap().count(), 1);
        let trace: serde_json::Value =
            serde_json::from_slice(&fs::read(stage.join("build.json")).unwrap()).unwrap();
        for field in ["backend_part", "setup_part", "manifest_part"] {
            assert!(
                !Path::new(trace[field].as_str().unwrap())
                    .try_exists()
                    .unwrap()
            );
        }
        let (backend, setup_manifest) = avelin_core::embedded(&fixture.0.join("Setup.exe"))
            .unwrap()
            .unwrap();
        assert_eq!(
            backend,
            fs::read(fixture.0.join("Setup.backend.exe")).unwrap()
        );
        let (bytes, backend_manifest) = avelin_core::embedded(&fixture.0.join("Setup.backend.exe"))
            .unwrap()
            .unwrap();
        let sidecar: Manifest =
            serde_json::from_slice(&fs::read(fixture.0.join("Setup.manifest.json")).unwrap())
                .unwrap();
        for candidate in [&setup_manifest, &backend_manifest] {
            assert_eq!(
                serde_json::to_value(candidate).unwrap(),
                serde_json::to_value(&sidecar).unwrap()
            );
        }
        let parsed = NativePayload::parse(&bytes, &sidecar).unwrap();
        assert_eq!(parsed.runtime, b"runtime fixture bytes");
        assert_eq!(parsed.files, [b"application bytes".as_slice()]);
    }

    #[test]
    fn refuses_each_existing_output_without_changing_it_or_creating_a_stage() {
        for name in ["Setup.exe", "Setup.backend.exe", "Setup.manifest.json"] {
            let fixture = Fixture::new();
            fs::write(fixture.0.join(name), b"preserve existing output").unwrap();
            assert!(fixture.build().is_err());
            assert_eq!(
                fs::read(fixture.0.join(name)).unwrap(),
                b"preserve existing output"
            );
            assert!(!fs::read_dir(&fixture.0).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("avelin-build-")
            }));
        }
    }

    #[test]
    fn changed_payload_never_produces_final_outputs() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("payload/app.exe"), b"different payload").unwrap();
        assert!(fixture.build().is_err());
        for name in ["Setup.exe", "Setup.backend.exe", "Setup.manifest.json"] {
            assert!(!fixture.0.join(name).exists());
        }
    }
}
