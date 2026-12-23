use super::*;

const PATCH_URL: &str = "https://cdn.example.com/v2.avdelta";

fn build(f: &Fixture) -> Result<(UpdateRelease, crate::Manifest, Vec<u8>)> {
    let _ = f.setup();
    let mut manifest = crate::embedded_manifest(&f.0.join("source.exe"))?.unwrap();
    let mut runtime = fs::read(f.0.join("runtime.bin"))?;
    let mut x = 987654321u64;
    let mut gen_bytes = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) as u8
    };
    runtime.extend((0..375_000).map(|_| gen_bytes()));
    let mut backend: Vec<_> = (0..350_000).map(|_| gen_bytes()).collect();
    let runtime_file = f.0.join("runtime.bin");
    let backend_file = f.0.join("backend.bin");
    let old = f.0.join("old.exe");
    let new = f.0.join("new.exe");
    manifest.app_version = "1.0.0".into();
    manifest.runtime_sha256 = Some(crate::hash_bytes(&runtime));
    fs::write(&runtime_file, &runtime)?;
    fs::write(&backend_file, &backend)?;
    crate::assemble(&runtime_file, &backend_file, &manifest, &old)?;
    let mut next = manifest.clone();
    next.app_version = "2.0.0".into();
    backend.splice(1024..1025, [1, 2, 3, 4]);
    let changed = f.0.join("changed.bin");
    fs::write(&changed, &backend)?;
    crate::assemble(&runtime_file, &changed, &next, &new)?;
    let mut release = release_for_setup(&new, "https://cdn.example.com/new.exe", "stable")?;
    let patch = f.0.join("patch");
    publish_delta(&mut release, &old, &new, PATCH_URL, &patch)?;
    ensure!(
        release.schema_version == 2 && release.delta.is_some(),
        "patch should be smaller"
    );
    let bytes = fs::read(patch)?;
    ensure!(
        bytes.len() as u64 == release.delta.as_ref().unwrap().size,
        "patch length"
    );
    fs::write(f.0.join("feed.json"), serde_json::to_vec(&release)?)?;
    Ok((release, manifest, bytes))
}

#[test]
fn reconstructs_exact_exe_from_old_setup_and_from_installed_media() -> Result<()> {
    let f = Fixture::new();
    let (release, manifest, bytes) = build(&f)?;
    let expected = fs::read(f.0.join("new.exe"))?;
    let output = f.0.join("out.exe");
    let apply = || {
        apply_local(
            &f.0.join("old.exe"),
            &f.0.join("feed.json"),
            &f.0.join("patch"),
            &output,
        )
    };
    let package = apply()?;
    assert_eq!(package.transfer, "delta");
    assert_eq!(fs::read(&output)?, expected);
    drop(package);
    assert!(apply().is_err());
    let dir = f.0.join(".avelin");
    fs::create_dir(&dir)?;
    let runtime = dir.join("avelin-app.exe");
    let mut modified = fs::read(f.0.join("runtime.bin"))?;
    modified[170] ^= 1; // PE signing metadata inside first page.
    fs::write(&runtime, modified)?;
    fs::copy(f.0.join("backend.bin"), f.0.join("uninstall.exe"))?;
    let server = MockTransport::bytes(bytes);
    let gui = fetch(
        &server,
        &release,
        &f.0.join("gui.exe"),
        &NEVER_CANCEL,
        Some(Base::Installed {
            root: &f.0,
            manifest: &manifest,
        }),
    )?;
    assert_eq!(gui.transfer, "delta");
    assert_eq!(server.1.borrow().as_slice(), [HttpsUrl::parse(PATCH_URL)?]);
    assert_eq!(fs::read(gui.path)?, expected);
    fs::remove_file(runtime)?;
    fs::remove_dir(dir)?;
    Ok(())
}

#[test]
fn rejects_bad_patches_and_falls_back_only_to_verified_full_setup() -> Result<()> {
    let f = Fixture::new();
    let (mut release, _, mut bytes) = build(&f)?;
    let full = fs::read(f.0.join("new.exe"))?;
    let old = f.0.join("old.exe");
    let base = Some(Base::Setup(&old));
    bytes[0] ^= 1;
    fs::write(f.0.join("patch"), &bytes)?;
    let out = f.0.join("offline.exe");
    assert!(apply_local(&old, &f.0.join("feed.json"), &f.0.join("patch"), &out).is_err());
    assert!(!out.exists());
    for i in 0..3 {
        let server = MockTransport::new(vec![
            response(200, None, None, &bytes),
            response(200, None, None, &full),
        ]);
        if i == 1 {
            release.delta.as_mut().unwrap().sha256 = crate::hash_bytes(&bytes);
        }
        if i == 2 {
            release.sha256 = "0".repeat(64);
        }
        let output = f.0.join(format!("try{i}.exe"));
        let result = fetch(&server, &release, &output, &NEVER_CANCEL, base);
        assert_eq!(server.1.borrow().len(), 2);
        if i == 2 {
            assert!(result.is_err() && !output.exists());
        } else {
            assert_eq!(result?.transfer, "full");
            assert_eq!(fs::read(output)?, full);
        }
    }
    release.sha256 = crate::hash_bytes(&full);
    release.delta.as_mut().unwrap().base_sha256 = "0".repeat(64);
    let server = MockTransport::bytes(full);
    let pkg = fetch(
        &server,
        &release,
        &f.0.join("full.exe"),
        &NEVER_CANCEL,
        base,
    )?;
    assert_eq!(pkg.transfer, "full");
    assert_eq!(
        server.1.borrow().as_slice(),
        [HttpsUrl::parse(&release.setup_url)?]
    );
    assert!(
        !fs::read_dir(&f.0)?
            .flatten()
            .any(|e| e.path().extension().is_some_and(|p| p == "part"))
    );
    Ok(())
}

#[test]
fn cancelled_transfer_never_retries_or_publishes() -> Result<()> {
    let f = Fixture::new();
    let (release, _, bytes) = build(&f)?;
    let cancelled = std::sync::Arc::new(AtomicBool::new(false));
    struct Cancel(std::sync::Arc<AtomicBool>);
    impl Read for Cancel {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            self.0.store(true, Ordering::SeqCst);
            Ok(0)
        }
    }
    let server = MockTransport::new(vec![Response {
        status: 200,
        location: None,
        length: Some(bytes.len() as u64),
        body: Box::new(Cancel(cancelled.clone())),
    }]);
    let output = f.0.join("cancelled.exe");
    assert!(
        fetch(
            &server,
            &release,
            &output,
            &cancelled,
            Some(Base::Setup(&f.0.join("old.exe")))
        )
        .is_err()
    );
    assert_eq!(server.1.borrow().len(), 1);
    assert!(!output.exists());
    Ok(())
}

#[test]
fn invalid_metadata_fails_before_network_and_no_savings_retains_v1() -> Result<()> {
    let f = Fixture::new();
    let (release, _, _) = build(&f)?;
    let valid = serde_json::to_value(&release)?;
    for (field, bad) in [
        ("url", serde_json::json!("http://example.org/p")),
        ("from_version", serde_json::json!("2.0.0")),
        ("size", serde_json::json!(release.size)),
        ("sha256", serde_json::json!("abc")),
        ("base_sha256", serde_json::json!("b".repeat(63))),
    ] {
        let mut value = valid.clone();
        value["delta"][field] = bad;
        assert!(
            serde_json::from_value::<UpdateRelease>(value)?
                .validate()
                .is_err()
        );
    }
    let mut old = release.clone();
    old.schema_version = 1;
    assert!(old.validate().is_err());
    let mut full = release;
    full.delta = None;
    assert!(full.validate().is_err());
    let mut tiny = release_for_setup(
        &f.0.join("source.exe"),
        "https://cdn.example.com/other.exe",
        "stable",
    )?;
    let output = f.0.join("larger-patch");
    publish_delta(
        &mut tiny,
        &f.0.join("old.exe"),
        &f.0.join("source.exe"),
        PATCH_URL,
        &output,
    )?;
    assert!(tiny.delta.is_none() && tiny.schema_version == 1 && !output.exists());
    Ok(())
}
