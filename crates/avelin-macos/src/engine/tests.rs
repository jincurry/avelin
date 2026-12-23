use super::*;
use Operation::*;
use std::{cell::Cell, process::Command};
use tempfile::TempDir;

thread_local! {
    pub(super) static INTERRUPT_ON_COMMIT: Cell<bool> = const { Cell::new(false) };
}
pub(super) const INTERRUPTED: i32 = 86;

// /var on macOS is a symlink. Use the same resolved root as Paths::new
// when verifying individual live bundles with the no-link guard.
fn test_home() -> Result<TempDir> {
    Ok(TempDir::new_in(std::env::temp_dir().canonicalize()?)?)
}

// Stop a separate process without unwinding, then require the parent to take
// the OS lock and recover exclusively from the retained disk evidence.
fn interrupt(pkg: &Package, home: &Path, op: Operation) -> Result<()> {
    interrupt_at(pkg, home, op, "publish")
}

fn interrupt_at(pkg: &Package, home: &Path, op: Operation, point: &str) -> Result<()> {
    fs::write(
        pkg.root.join("manifest.json"),
        serde_json::to_vec(&pkg.manifest)?,
    )?;
    let result = Command::new(std::env::current_exe()?)
        .args(["--exact", "engine::tests::interrupted_worker", "--ignored"])
        .current_dir(home)
        .env("AVELIN_TEST_INTERRUPTED_MAC_OPERATION", op.as_str())
        .env("AVELIN_TEST_MAC_POINT", point)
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
        "repair" => (Repair, "1.0.0"),
        _ => anyhow::bail!("unknown fixture"),
    };
    let package = Package::load(&home.join(format!("package-{version}")))?;
    let staging = std::env::var("AVELIN_TEST_MAC_POINT")? == "staging";
    INTERRUPT_ON_COMMIT.set(!staging && !matches!(op, Upgrade | Repair));
    execute(&package, &home, op, None, &mut |current, total| {
        if (staging && current == 1) || (matches!(op, Upgrade | Repair) && current + 1 == total) {
            std::process::exit(INTERRUPTED);
        }
        Ok(())
    })?;
    anyhow::bail!("interruption checkpoint missed")
}

#[test]
fn interrupted_staging_is_discoverable_and_preserves_unknown_data() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let mut pkg = fixture(home, "1.0.0")?;
    pkg.manifest.bundles[1].default_selected = true;
    let paths = Paths::new(&pkg, home)?;
    for with_edit in [false, true] {
        interrupt_at(&pkg, home, Install, "staging")?;
        assert!(inspect(&pkg, home)?.pending);
        assert!(run(&pkg, home, Install, None).is_err());
        let plan: Journal = read_json(&paths.pending)?.unwrap();
        let dir = paths.state.join(&plan.task);
        let copy = staged(&dir, &pkg.manifest.bundles[0]);
        assert!(copy.is_dir());
        assert!(!staged(&dir, &pkg.manifest.bundles[1]).exists());
        // Simulate interruption during the first app's copy, leaving only
        // known files or an unrecognized extra that must not be removed.
        fs::remove_file(copy.join("Contents/marker"))?;
        if with_edit {
            fs::write(copy.join("unrelated"), "mine")?;
        }
        let status = run(&pkg, home, Recover, None)?;
        assert!(!status.pending && status.installed_version.is_none());
        assert!(!paths.apps.join("Demo.app").exists());
        if with_edit {
            assert_eq!(fs::read_to_string(copy.join("unrelated"))?, "mine");
        } else {
            assert!(!dir.exists());
        }
    }
    assert!(run(&pkg, home, Install, None)?.same_package);
    Ok(())
}

#[cfg(unix)]
#[test]
fn missing_framework_target_can_be_repaired_and_rolled_back() -> Result<()> {
    use std::os::unix::fs::symlink;
    let tmp = test_home()?;
    let home = tmp.path();
    let mut pkg = fixture(home, "1.0.0")?;
    let source = pkg.source("core");
    let framework = source.join("Contents/Frameworks/Tool.framework");
    fs::create_dir_all(framework.join("Versions/A"))?;
    fs::write(framework.join("Versions/A/Tool"), "executable")?;
    symlink("A", framework.join("Versions/Current"))?;
    symlink("Versions/Current/Tool", framework.join("Tool"))?;
    let (sha256, size) = tree_hash(&source)?;
    pkg.manifest.bundles[0].sha256 = sha256;
    pkg.manifest.bundles[0].size = size;
    run(&pkg, home, Install, None)?;
    let app = home.join("Applications/Demo.app");
    let live = app.join("Contents/Frameworks/Tool.framework");
    fs::remove_file(live.join("Versions/A/Tool"))?;
    assert!(tree_hash(&app).is_err());
    let partial = repair_snapshot(&app)?;
    interrupt(&pkg, home, Repair)?;
    assert_eq!(fs::read_to_string(live.join("Tool"))?, "executable");
    run(&pkg, home, Recover, None)?;
    assert_eq!(repair_snapshot(&app)?, partial);
    assert!(tree_hash(&app).is_err());
    fs::remove_file(live.join("Tool"))?;
    symlink("Versions/Current/Modified", live.join("Tool"))?;
    assert!(run(&pkg, home, Repair, None).is_err());
    assert_eq!(
        fs::read_link(live.join("Tool"))?,
        Path::new("Versions/Current/Modified")
    );
    fs::remove_file(live.join("Tool"))?;
    symlink("Versions/Current/Tool", live.join("Tool"))?;
    run(&pkg, home, Repair, None)?;
    verify_bundle(&app, &pkg.manifest.bundles[0])?;
    Ok(())
}

#[test]
fn destination_filesystem_decides_unicode_alias_conflicts_before_publication() -> Result<()> {
    let tmp = TempDir::new()?;
    let home = tmp.path();
    let mut pkg = fixture(home, "1.0.0")?;
    let names = ["Café.app", "Cafe\u{301}.app"];
    for (bundle, name) in pkg.manifest.bundles.iter_mut().zip(names) {
        let dir = pkg.root.join(&bundle.id);
        fs::rename(dir.join(&bundle.name), dir.join(name))?;
        bundle.name = name.into();
        bundle.default_selected = true;
    }
    let apps = home.join("Applications");
    fs::create_dir(&apps)?;
    fs::create_dir(apps.join(names[0]))?;
    let aliases = apps.join(names[1]).exists();
    fs::remove_dir(apps.join(names[0]))?;
    let result = run(&pkg, home, Install, None);
    if aliases {
        assert!(result.is_err());
        assert_eq!(fs::read_dir(&apps)?.count(), 0);
    } else {
        assert!(result?.same_package);
        assert_eq!(fs::read_dir(&apps)?.count(), 2);
    }
    assert!(!inspect(&pkg, home)?.pending);
    Ok(())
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
    let tmp = test_home()?;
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
    let tmp = test_home()?;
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
    let tmp = test_home()?;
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
