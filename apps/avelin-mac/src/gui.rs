//! macOS uses the shared GPUI renderer on the main thread. Package inspection
//! determines the initial action; only explicit commands may mutate an install.

use anyhow::{Context, Result, ensure};
use avelin_core::{Operation, model::ensure_newer_version, presentation::ThemeMode};
use avelin_macos::{
    Package,
    engine::{self, Status},
    update,
};
use avelin_ui::{UiBridge, UiCommand, UiComponent, UiOptions, UiPhase, UiResponse, UiSnapshot};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

fn initial_operation(
    status: &Status,
    version: &str,
    requested: Option<Operation>,
) -> Result<Operation> {
    let expected = if status.pending {
        Operation::Recover
    } else if let Some(previous) = &status.installed_version {
        if status.same_package {
            Operation::Repair
        } else {
            ensure_newer_version(previous, version).context(
                "Open the matching installer for maintenance or a newer version for upgrade",
            )?;
            Operation::Upgrade
        }
    } else {
        Operation::Install
    };
    let action = requested.unwrap_or(expected);
    ensure!(
        action == expected
            || (expected == Operation::Repair
                && matches!(action, Operation::Modify | Operation::Uninstall)),
        "The installation state requires {}",
        expected.as_str()
    );
    Ok(action)
}

fn system_locale() -> Option<String> {
    // Finder-launched programs may have no LANG. Use the user's primary
    // preferred language before falling back to the process environment.
    #[cfg(target_os = "macos")]
    if let Ok(output) = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
    {
        if output.status.success() {
            let languages = String::from_utf8_lossy(&output.stdout);
            if let Some(first) = languages.trim().trim_matches(['(', ')']).split(',').next() {
                let first = first.trim().trim_matches('"');
                if !first.is_empty() {
                    return Some(first.to_owned());
                }
            }
        }
    }
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|s| !s.is_empty()))
}

fn options(
    package: &Package,
    home: &Path,
    status: &Status,
    action: Operation,
) -> Result<UiOptions> {
    let manifest = &package.manifest;
    let components: Vec<_> = manifest
        .bundles
        .iter()
        .map(|bundle| {
            // A fresh inspection reports the package defaults, even when
            // there is no installation receipt yet.
            let installed =
                status.installed_version.is_some() && status.selected.contains(&bundle.id);
            let required = bundle.id == "core";
            let label = if bundle.label.trim().is_empty() {
                &bundle.name
            } else {
                &bundle.label
            };
            let description = if bundle.description.is_empty() {
                bundle.name.clone()
            } else {
                format!("{} · {}", bundle.name, bundle.description)
            };
            UiComponent {
                id: bundle.id.clone(),
                name: (label.clone(), label.clone()),
                description: (description.clone(), description),
                size: bundle.size,
                required,
                selected: required
                    || if action == Operation::Install {
                        bundle.default_selected
                    } else {
                        installed
                    },
                installed,
            }
        })
        .collect();
    let allow_modify = status.same_package && components.iter().any(|c| !c.required);
    ensure!(
        action != Operation::Modify || allow_modify,
        "No optional apps to change"
    );
    let presentation = &manifest.presentation;
    let removed: Vec<_> = status
        .selected
        .iter()
        .filter(|id| !manifest.bundles.iter().any(|bundle| &bundle.id == *id))
        .cloned()
        .collect();
    let migration_details = if action == Operation::Upgrade && !removed.is_empty() {
        let ids = removed.join(", ");
        vec![(
            format!("新版本不再提供以下组件，升级将移除它们：{ids}。"),
            format!(
                "The new version no longer includes these components. Upgrading removes them: {ids}."
            ),
        )]
    } else {
        Vec::new()
    };
    Ok(UiOptions {
        app_name: manifest.app_name.clone(),
        app_version: manifest.app_version.clone(),
        install_dir: home.join("Applications"),
        operation: action,
        previous_version: status.installed_version.clone(),
        desktop_shortcut: false,
        start_menu_shortcut: false,
        allow_updates: status.same_package && manifest.updates.is_some(),
        components,
        allow_modify,
        migration_details,
        presentation: presentation.clone(),
        locale: presentation.resolve_locale(system_locale().as_deref()),
        dark: presentation.theme == ThemeMode::Dark,
        ..UiOptions::default()
    })
}

pub fn smoke(package: Package, home: PathBuf) -> Result<()> {
    package.verify()?;
    let status = Status {
        installed_version: None,
        selected: vec![],
        pending: false,
        same_package: false,
    };
    let ui = options(&package, &home, &status, Operation::Install)?;
    avelin_ui::run_macos_smoke(ui, Duration::from_secs(3))?;
    Ok(())
}

pub fn run(package: Package, home: PathBuf, operation: Option<Operation>) -> Result<()> {
    let status = engine::inspect(&package, &home)?;
    let action = initial_operation(&status, &package.manifest.app_version, operation)?;
    let ui = options(&package, &home, &status, action)?;
    let (commands, receiver) = mpsc::channel();
    let (progress, snapshots) = mpsc::channel();
    let (feedback, responses) = mpsc::channel();
    let closing = Arc::new(AtomicBool::new(false));
    // GPUI's platform window may retain a channel after the event loop exits.
    // A bounded receive lets the idle worker stop even in that case.
    thread::scope(|scope| {
        let worker = scope
            .spawn(|| coordinate(&package, &home, &ui, receiver, progress, feedback, &closing));
        let result = avelin_ui::run_macos_connected(
            ui.clone(),
            UiBridge {
                commands,
                snapshots,
                responses,
            },
            closing.clone(),
        );
        closing.store(true, Ordering::Release);
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("Mac deployment thread stopped unexpectedly"))?;
        result?;
        Ok(())
    })
}

fn coordinate(
    package: &Package,
    home: &Path,
    ui: &UiOptions,
    receiver: Receiver<UiCommand>,
    progress: Sender<UiSnapshot>,
    feedback: Sender<UiResponse>,
    closing: &AtomicBool,
) {
    let maintenance = matches!(
        ui.operation,
        Operation::Repair | Operation::Modify | Operation::Uninstall
    );
    let mut available = None;
    let mut handed_off = false;
    while !closing.load(Ordering::Acquire) {
        let command = match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if handed_off || closing.load(Ordering::Acquire) {
            break;
        }
        match command {
            UiCommand::Start {
                install_dir,
                operation: Some(action),
                selected_components,
                desktop_shortcut: false,
                start_menu_shortcut: false,
                migration_confirmed: false,
            } if install_dir == ui.install_dir
                && (action == ui.operation
                    || (maintenance
                        && match action {
                            Operation::Repair | Operation::Uninstall => true,
                            Operation::Modify => ui.allow_modify,
                            _ => false,
                        })) =>
            {
                deploy(
                    package,
                    home,
                    action,
                    selected_components.as_deref(),
                    &progress,
                );
                break;
            }
            UiCommand::CheckForUpdates if ui.allow_updates && maintenance => {
                available = None;
                let lookup = verify_update_source(package, home)
                    .and_then(|()| update::check_cancel(&package.manifest, closing));
                let detail = match lookup {
                    Ok(Some(release)) => {
                        available = Some(release);
                        String::new()
                    }
                    Ok(None) => "当前已是最新版本。 / You’re up to date.".into(),
                    Err(_) => {
                        "无法检查更新，请稍后重试。 / Unable to check for updates. Please try again.".into()
                    }
                };
                let _ = feedback.send(UiResponse::UpdateStatus {
                    available_version: available.as_ref().map(|release| release.version.clone()),
                    detail,
                    launched: false,
                });
            }
            UiCommand::DownloadUpdate if ui.allow_updates && maintenance => {
                let Some(release) = available.as_ref() else {
                    break;
                };
                let launched = verify_update_source(package, home)
                    .and_then(|()| update::open_upgrade(&package.manifest, release, closing))
                    .is_ok();
                let detail = if launched {
                    String::new()
                } else {
                    "无法下载、验证或打开更新，请重试。 / Could not download, verify or open the update. Please try again.".into()
                };
                let _ = feedback.send(UiResponse::UpdateStatus {
                    available_version: (!launched).then(|| release.version.clone()),
                    detail,
                    launched,
                });
                // Keep the snapshot channel open while the window displays
                // the handoff. Losing it would indicate an unknown outcome.
                handed_off = launched;
            }
            _ => break,
        }
    }
}

fn verify_update_source(package: &Package, home: &Path) -> Result<()> {
    let status = engine::inspect(package, home)?;
    ensure!(
        status.same_package && !status.pending,
        "The installed application changed"
    );
    Ok(())
}

fn deploy(
    package: &Package,
    home: &Path,
    action: Operation,
    selection: Option<&[String]>,
    progress: &Sender<UiSnapshot>,
) {
    if progress
        .send(UiSnapshot {
            phase: UiPhase::Preparing,
            ..Default::default()
        })
        .is_err()
    {
        return;
    }
    let mut last = None::<Instant>;
    let result = engine::execute(package, home, action, selection, &mut |completed, total| {
        if completed == total || last.is_none_or(|at| at.elapsed() >= Duration::from_millis(50)) {
            let _ = progress.send(UiSnapshot {
                phase: UiPhase::Installing,
                completed,
                total: (total > 0).then_some(total),
                ..Default::default()
            });
            last = Some(Instant::now());
        }
        Ok(())
    });
    let (phase, detail) = match result {
        Ok(status) if !status.pending => (UiPhase::Succeeded, String::new()),
        Ok(_) => (
            UiPhase::Unknown,
            "需要恢复未完成的操作。 / Recovery required.".into(),
        ),
        Err(error) => {
            let phase = match engine::inspect(package, home) {
                Ok(status) if !status.pending => UiPhase::Failed,
                _ => UiPhase::Unknown,
            };
            (phase, format!("{error:#}"))
        }
    };
    let _ = progress.send(UiSnapshot {
        phase,
        detail,
        ..Default::default()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_only_deploys_confirmed_actions_in_the_current_home() -> Result<()> {
        use avelin_macos::{Bundle, Manifest, tree_hash};
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().canonicalize()?;
        let root = home.join("image");
        let source = root.join("core/Demo.app");
        std::fs::create_dir_all(source.join("Contents"))?;
        std::fs::write(source.join("Contents/test"), b"sample")?;
        let (sha256, size) = tree_hash(&source)?;
        let package = Package {
            root,
            manifest: Manifest {
                schema_version: 1,
                app_id: "org.avelin.demo".into(),
                app_name: "Demo".into(),
                app_version: "1.0.0".into(),
                architectures: vec!["arm64".into()],
                presentation: Default::default(),
                updates: None,
                bundles: vec![Bundle {
                    id: "core".into(),
                    label: "Demo".into(),
                    description: String::new(),
                    name: "Demo.app".into(),
                    bundle_id: "org.avelin.demo".into(),
                    default_selected: true,
                    size,
                    sha256,
                }],
            },
        };
        let start = |action, dir: PathBuf| -> Result<Vec<UiSnapshot>> {
            let status = engine::inspect(&package, &home)?;
            let initial = initial_operation(&status, &package.manifest.app_version, None)?;
            let ui = options(&package, &home, &status, initial)?;
            let (sender, commands) = mpsc::channel();
            let (progress, snapshots) = mpsc::channel();
            let (feedback, _responses) = mpsc::channel();
            sender.send(UiCommand::Start {
                install_dir: dir,
                operation: Some(action),
                selected_components: (action == Operation::Install).then(|| vec!["core".into()]),
                desktop_shortcut: false,
                start_menu_shortcut: false,
                migration_confirmed: false,
            })?;
            drop(sender);
            coordinate(
                &package,
                &home,
                &ui,
                commands,
                progress,
                feedback,
                &AtomicBool::new(false),
            );
            Ok(snapshots.into_iter().collect())
        };
        let apps = home.join("Applications");
        let installed = apps.join("Demo.app/Contents/test");
        assert!(start(Operation::Install, home.join("Elsewhere"))?.is_empty());
        assert!(start(Operation::Uninstall, apps.clone())?.is_empty());
        assert!(!apps.exists());
        for action in [Operation::Install, Operation::Repair, Operation::Uninstall] {
            if action == Operation::Repair {
                std::fs::remove_file(&installed)?;
            }
            let results = start(action, apps.clone())?;
            assert_eq!(results.first().unwrap().phase, UiPhase::Preparing);
            assert_eq!(results.last().unwrap().phase, UiPhase::Succeeded);
            assert_eq!(installed.exists(), action != Operation::Uninstall);
        }
        Ok(())
    }

    #[test]
    fn never_apply_maintenance_to_a_different_build_or_over_a_pending_transaction() {
        let mut status = Status {
            installed_version: Some("1.2.0".into()),
            selected: vec!["core".into()],
            pending: false,
            same_package: false,
        };
        assert!(initial_operation(&status, "1.2.0", None).is_err());
        assert!(initial_operation(&status, "1.2.0", Some(Operation::Uninstall)).is_err());
        assert!(initial_operation(&status, "1.1.0", None).is_err());
        assert_eq!(
            initial_operation(&status, "1.3.0", None).unwrap(),
            Operation::Upgrade
        );
        status.same_package = true;
        assert_eq!(
            initial_operation(&status, "1.2.0", None).unwrap(),
            Operation::Repair
        );
        status.pending = true;
        assert_eq!(
            initial_operation(&status, "1.2.0", None).unwrap(),
            Operation::Recover
        );
        assert!(initial_operation(&status, "1.2.0", Some(Operation::Uninstall)).is_err());
        status.installed_version = None;
        status.same_package = false;
        assert_eq!(
            initial_operation(&status, "1.2.0", None).unwrap(),
            Operation::Recover
        );
        status.pending = false;
        assert_eq!(
            initial_operation(&status, "1.2.0", None).unwrap(),
            Operation::Install
        );
    }
}
