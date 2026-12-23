use super::*;
use Operation::*;
use std::{cell::Cell, process::Command};
use tempfile::TempDir;

thread_local! {
    pub(super) static INTERRUPT_ON_COMMIT: Cell<bool> = const { Cell::new(false) };
}
pub(super) const INTERRUPTED: i32 = 86;

// Stop a separate process without unwinding, then require the parent to take
// the OS lock and recover exclusively from the retained disk evidence.
fn interrupt(pkg: &Package, home: &Path, op: Operation) -> Result<()> {
    fs::write(
        pkg.root.join("manifest.json"),
        serde_json::to_vec(&pkg.manifest)?,
    )?;
    let result = Command::new(std::env::current_exe()?)
        .args(["--exact", "engine::tests::interrupted_worker", "--ignored"])
        .current_dir(home)
        .env("AVELIN_TEST_INTERRUPTED_MAC_OPERATION", op.as_str())
        .output()?;
    ensure!(
        result.status.code() == Some(INTERRUPTED),
        "unexpected fixture exit: {result:?}"
    );
    Ok(())
}

#[test]
#[ignore = "invoked by the interrupted transaction tests"]
fn interrupted_worker() -> Result<()> {
    let home = std::env::current_dir()?;
    let (op, version) = match std::env::var("AVELIN_TEST_INTERRUPTED_MAC_OPERATION")?.as_str() {
        "upgrade" => (Upgrade, "2.0.0"),
        "install" => (Install, "1.0.0"),
        "uninstall" => (Uninstall, "1.0.0"),
        _ => anyhow::bail!("unknown fixture"),
    };
    let package = Package::load(&home.join(format!("package-{version}")))?;
    INTERRUPT_ON_COMMIT.set(op != Upgrade);
    execute(&package, &home, op, None, &mut |current, total| {
        if op == Upgrade && current + 1 == total {
            std::process::exit(INTERRUPTED);
        }
        Ok(())
    })?;
    anyhow::bail!("interruption checkpoint missed")
}

fn fixture(home: &Path, version: &str) -> Result<Package> {
    let root = home.join(format!("package-{version}"));
    let app_id = "org.example.app".to_string();
    let mut bundles = vec![];
    for (id, name, bundle_id) in [
        ("core", "Demo.app", app_id.clone()),
        ("extra", "Tool.app", format!("{app_id}.tool")),
    ] {
        let app = root.join(id).join(name);
        fs::create_dir_all(app.join("Contents"))?;
        fs::write(app.join("Contents/marker"), format!("{name} {version}"))?;
        let (sha256, size) = tree_hash(&app)?;
        bundles.push(Bundle {
            id: id.into(),
            name: name.into(),
            bundle_id,
            size,
            sha256,
            default_selected: id == "core",
            label: name.into(),
            description: String::new(),
        });
    }
    Ok(Package {
        root,
        manifest: Manifest {
            schema_version: 1,
            app_id,
            app_name: "Demo".into(),
            app_version: version.into(),
            architectures: vec!["arm64".into()],
            bundles,
            presentation: Default::default(),
            updates: None,
        },
    })
}

fn run(pkg: &Package, home: &Path, op: Operation, ids: Option<&[String]>) -> Result<Status> {
    execute(pkg, home, op, ids, &mut |_, _| Ok(()))
}

#[test]
fn version_selection_and_ownership() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let a = fixture(home, "1.0.0")?;
    let b = fixture(home, "2.0.0")?;
    let app = home.join("Applications/Demo.app");
    let extra = home.join("Applications/Tool.app");
    let both = ["core".into(), "extra".into()];
    assert!(run(&a, home, Install, Some(&["extra".into()])).is_err());
    assert!(run(&a, home, Install, Some(&["core".into(), "wrong".into()])).is_err());
    fs::create_dir_all(&app)?;
    assert!(run(&a, home, Install, None).is_err());
    fs::remove_dir(&app)?;
    assert!(run(&a, home, Install, None)?.same_package);
    assert!(!extra.exists());
    assert!(run(&a, home, Install, None).is_err());
    let mut different = a.clone();
    different.manifest.app_name = "Same version, different package".into();
    assert!(run(&different, home, Repair, None).is_err());
    assert!(run(&a, home, Modify, None).is_err());
    assert_eq!(run(&a, home, Modify, Some(&both))?.selected, both);
    assert!(extra.exists());
    assert_eq!(run(&b, home, Upgrade, None)?.selected, both);
    assert_eq!(
        fs::read_to_string(extra.join("Contents/marker"))?,
        "Tool.app 2.0.0"
    );
    assert!(run(&a, home, Upgrade, None).is_err());
    assert!(run(&b, home, Upgrade, None).is_err());
    assert!(run(&a, home, Uninstall, None).is_err());
    fs::remove_dir_all(&app)?;
    assert!(run(&b, home, Modify, Some(&["core".into()])).is_err());
    run(&b, home, Repair, None)?;
    verify_bundle(&app, &b.manifest.bundles[0])?;
    run(&b, home, Modify, Some(&["core".into()]))?;
    assert!(!extra.exists());
    fs::write(app.join("user"), "mine")?;
    assert!(run(&b, home, Uninstall, None).is_err());
    assert!(run(&b, home, Repair, None).is_err());
    assert_eq!(fs::read_to_string(app.join("user"))?, "mine");
    fs::remove_file(app.join("user"))?;
    run(&b, home, Uninstall, None)?;
    assert!(!app.exists());
    assert_eq!(inspect(&b, home)?.installed_version, None);
    Ok(())
}

#[test]
fn partial_bundle_repair_preserves_the_pretransaction_snapshot() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let a = fixture(home, "1.0.0")?;
    let app = home.join("Applications/Demo.app");
    run(&a, home, Install, None)?;
    fs::remove_file(app.join("Contents/marker"))?;
    let before = tree_hash(&app)?;
    let result = execute(&a, home, Repair, None, &mut |current, total| {
        ensure!(current + 1 != total, "user cancelled");
        Ok(())
    });
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(tree_hash(&app)?, before);
    run(&a, home, Repair, None)?;
    verify_bundle(&app, &a.manifest.bundles[0])?;
    fs::write(app.join("Contents/marker"), "external edit")?;
    assert!(run(&a, home, Repair, None).is_err());
    assert_eq!(
        fs::read_to_string(app.join("Contents/marker"))?,
        "external edit"
    );
    Ok(())
}

#[test]
fn pending_precommit_can_only_restore_exact_snapshots() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let a = fixture(home, "1.0.0")?;
    let b = fixture(home, "2.0.0")?;
    let app = home.join("Applications/Demo.app");
    run(&a, home, Install, None)?;
    interrupt(&b, home, Upgrade)?;
    verify_bundle(&app, &b.manifest.bundles[0])?;
    assert!(inspect(&b, home)?.pending);
    assert!(run(&a, home, Recover, None).is_err());
    assert!(run(&b, home, Upgrade, None).is_err());
    fs::write(app.join("user"), "preserve me")?;
    assert!(run(&b, home, Recover, None).is_err());
    assert!(inspect(&b, home)?.pending);
    fs::remove_file(app.join("user"))?;
    assert_eq!(
        run(&b, home, Recover, None)?.installed_version.as_deref(),
        Some("1.0.0")
    );
    verify_bundle(&app, &a.manifest.bundles[0])?;
    assert!(!inspect(&a, home)?.pending);
    Ok(())
}

#[test]
fn pending_postcommit_is_confirmed_without_reverting_files() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let a = fixture(home, "1.0.0")?;
    let app = home.join("Applications/Demo.app");
    for op in [Install, Uninstall] {
        interrupt(&a, home, op)?;
        let pending = Paths::new(&a, home)?.pending;
        let original = fs::read(&pending)?;
        let mut journal: Journal = serde_json::from_slice(&original)?;
        journal.task = "../outside".into();
        fs::write(&pending, serde_json::to_vec(&journal)?)?;
        assert!(run(&a, home, Recover, None).is_err());
        assert!(inspect(&a, home)?.pending);
        fs::write(&pending, original)?;
        let status = run(&a, home, Recover, None)?;
        assert!(!status.pending);
        assert_eq!(status.same_package, op == Install);
        assert_eq!(app.exists(), op == Install);
    }
    Ok(())
}

#[test]
fn cancellation_rolls_back_and_concurrent_install_refused() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let a = fixture(home, "1.0.0")?;
    let result = execute(&a, home, Install, None, &mut |current, total| {
        if current == 0 {
            assert!(run(&a, home, Install, None).is_err());
        }
        ensure!(current + 1 != total, "user cancelled");
        Ok(())
    });
    assert!(result.unwrap_err().to_string().contains("user cancelled"));
    assert!(!inspect(&a, home)?.pending);
    assert!(!home.join("Applications/Demo.app").exists());
    fs::write(a.source("core").join("tampered"), "ignored?")?;
    assert!(run(&a, home, Install, None).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinked_application_directory_is_refused() -> Result<()> {
    let home = TempDir::new()?;
    let outside = TempDir::new()?;
    let a = fixture(home.path(), "1.0.0")?;
    std::os::unix::fs::symlink(outside.path(), home.path().join("Applications"))?;
    assert!(run(&a, home.path(), Install, None).is_err());
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    Ok(())
}
