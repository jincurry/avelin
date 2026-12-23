//! Upgrade preflight and evidence. The Rust worker owns deployment and restoration.
use crate::{
    execution_files::{PinnedFile, PinnedReadBatch},
    resources,
};
use anyhow::{Context, Result, ensure};
use avelin_core::{
    FileResource, Manifest, RECEIPT_NAME, Receipt, ShortcutKind, ShortcutRecord, WindowsPath,
    reject_reparse,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::c_void,
    path::{Path, PathBuf},
    ptr,
};

pub const MARKER: &str = ".avelin/upgrade-state.json";

#[derive(Debug, Clone, Serialize)]
pub struct Registration {
    pub display_name: String,
    pub display_version: String,
    pub install_location: String,
    pub uninstall_string: String,
    pub quiet_uninstall_string: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modify_path: Option<String>,
    pub no_modify: u32,
    pub no_repair: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnedResource {
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
}

pub struct PreviousInstallation {
    pub manifest: Manifest,
    pub manifest_file_sha256: String,
    pub receipt: Receipt,
    pub receipt_sha256: String,
    pub registration: Registration,
    pub backup: Vec<OwnedResource>,
    pub reused: Vec<OwnedResource>,
    pub reused_runtime: Option<OwnedResource>,
    pub preserved: Vec<OwnedResource>,
    pub shortcuts: Vec<ShortcutRecord>,
    pub previously_absent: Vec<PathBuf>,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(
        key: *mut c_void,
        name: *const u16,
        options: u32,
        access: u32,
        output: *mut *mut c_void,
    ) -> i32;
    fn RegQueryValueExW(
        key: *mut c_void,
        name: *const u16,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        length: *mut u32,
    ) -> i32;
    fn RegCloseKey(key: *mut c_void) -> i32;
}

struct Key(*mut c_void);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn registry_value(key: &Key, name: &str) -> Result<(u32, Vec<u8>)> {
    let name = wide(name);
    let (mut kind, mut size) = (0, 0);
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null_mut(),
            &mut kind,
            ptr::null_mut(),
            &mut size,
        )
    };
    ensure!(
        status == 0 && size <= 65536,
        "cannot read installed product registration ({status})"
    );
    let mut bytes = vec![0u8; size as usize];
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null_mut(),
            &mut kind,
            bytes.as_mut_ptr(),
            &mut size,
        )
    };
    ensure!(
        status == 0 && size as usize <= bytes.len(),
        "registration changed during inspection ({status})"
    );
    bytes.truncate(size as usize);
    Ok((kind, bytes))
}

fn optional_registry_string(key: &Key, name: &str) -> Result<Option<String>> {
    let mut size = 0;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            wide(name).as_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut size,
        )
    };
    if status == 2 {
        return Ok(None);
    }
    ensure!(
        status == 0,
        "cannot inspect installed registration {name} ({status})"
    );
    registry_string(key, name).map(Some)
}

fn registry_string(key: &Key, name: &str) -> Result<String> {
    let (kind, bytes) = registry_value(key, name)?;
    ensure!(
        kind == 1 && bytes.len() >= 2 && bytes.len() % 2 == 0,
        "invalid string registration {name}"
    );
    let mut units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    ensure!(
        units.pop() == Some(0) && !units.contains(&0),
        "invalid terminated registration {name}"
    );
    let text = String::from_utf16(&units)?;
    ensure!(
        !text.chars().any(char::is_control),
        "control character in registration {name}"
    );
    Ok(text)
}

fn registry_dword(key: &Key, name: &str) -> Result<u32> {
    let (kind, bytes) = registry_value(key, name)?;
    ensure!(
        kind == 4 && bytes.len() == 4,
        "invalid DWORD registration {name}"
    );
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

pub fn registration(
    scope: avelin_core::InstallScope,
    app_id: &str,
) -> Result<Option<Registration>> {
    avelin_core::safe_id(app_id)?;
    let name = wide(&format!(
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Avelin.M0.{app_id}"
    ));
    let mut raw = ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            match scope {
                avelin_core::InstallScope::CurrentUser => 0x80000001u32,
                avelin_core::InstallScope::AllUsers => 0x80000002u32,
            } as i32 as isize as *mut c_void,
            name.as_ptr(),
            0,
            0x0001 | 0x0100,
            &mut raw,
        )
    };
    if status == 2 {
        return Ok(None);
    }
    ensure!(
        status == 0,
        "cannot establish installed product identity ({status})"
    );
    let key = Key(raw);
    Ok(Some(Registration {
        display_name: registry_string(&key, "DisplayName")?,
        display_version: registry_string(&key, "DisplayVersion")?,
        install_location: registry_string(&key, "InstallLocation")?,
        uninstall_string: registry_string(&key, "UninstallString")?,
        quiet_uninstall_string: registry_string(&key, "QuietUninstallString")?,
        modify_path: optional_registry_string(&key, "ModifyPath")?,
        no_modify: registry_dword(&key, "NoModify")?,
        no_repair: registry_dword(&key, "NoRepair")?,
    }))
}

pub fn ensure_no_pending(target: &Path) -> Result<()> {
    let marker = target.join(MARKER);
    reject_reparse(&marker)?;
    ensure!(
        !marker.exists(),
        "unfinished upgrade requires inspection; no new operation was started: {} (read the recorded session with avelin-cli diagnose)",
        marker.display()
    );
    Ok(())
}

pub fn previous_version(target: &Path) -> Result<String> {
    let file = PinnedFile::open(&target.join(".avelin/manifest.json"))?;
    let manifest: Manifest = serde_json::from_slice(&file.read_bytes()?)?;
    manifest.validate()?;
    Ok(manifest.app_version)
}

fn command(target: &Path, silent: bool) -> String {
    format!(
        "\"{}\" --{} --operation uninstall --backend \"{}\" --manifest \"{}\" --install-dir \"{}\"",
        target.join(".avelin").join("avelin-app.exe").display(),
        if silent { "silent" } else { "gui" },
        target.join("uninstall.exe").display(),
        target.join(".avelin").join("manifest.json").display(),
        target.display()
    )
}

fn maintenance_command(target: &Path) -> String {
    format!(
        "\"{}\" --gui --maintenance --install-dir \"{}\"",
        target.join(".avelin").join("avelin-app.exe").display(),
        target.display()
    )
}

pub fn verify_registration(value: &Registration, manifest: &Manifest, target: &Path) -> Result<()> {
    ensure!(
        resources::same_path(Path::new(&value.install_location), target)
            && value.display_name == manifest.app_name
            && value.display_version == manifest.app_version
            && value.uninstall_string == command(target, false)
            && value.quiet_uninstall_string == command(target, true)
            && ((value.no_modify == 1 && value.modify_path.is_none())
                || (value.no_modify == 0
                    && value.modify_path.as_deref() == Some(maintenance_command(target).as_str())))
            && value.no_repair == 1,
        "installation registration does not match the recorded product, version, directory or uninstall commands"
    );
    Ok(())
}

/// Only for independent reads within one verification barrier. Keep each
/// reader on adjacent paths and join in input order so the first error and
/// inventory numbering do not depend on the scheduler.
fn read_batch<T: Send>(
    count: usize,
    inspect: impl Fn(&mut PinnedReadBatch, usize) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let scan = |range: std::ops::Range<usize>| {
        let mut reader = PinnedReadBatch::new();
        range
            .map(|i| inspect(&mut reader, i))
            .collect::<Result<Vec<_>>>()
    };
    // Even short backup lists can include both an entire offline worker and
    // large application files. Split those across two readers too.
    let workers = if (4..=16).contains(&count) {
        2
    } else {
        count.div_ceil(16).min(4)
    };
    if workers < 2 {
        return scan(0..count);
    }
    let workers = workers.min(std::thread::available_parallelism().map_or(1, usize::from));
    if workers == 1 {
        return scan(0..count);
    }
    std::thread::scope(|scope| {
        let mut jobs = Vec::with_capacity(workers);
        let step = count.div_ceil(workers);
        for start in (0..count).step_by(step) {
            let end = count.min(start + step);
            let scan = &scan;
            jobs.push(std::thread::Builder::new().spawn_scoped(scope, move || scan(start..end))?);
        }
        let mut values = Vec::with_capacity(count);
        for job in jobs {
            values.extend(
                job.join()
                    .map_err(|_| anyhow::anyhow!("upgrade reader panicked"))??,
            );
        }
        Ok(values)
    })
}

pub(crate) fn verify_hashes<'a>(
    count: usize,
    resource: impl Fn(usize) -> (PathBuf, &'a str) + Sync,
) -> Result<()> {
    read_batch(count, |reader, i| {
        let (path, expected) = resource(i);
        ensure!(
            reader.digest(&path)?.0.eq_ignore_ascii_case(expected),
            "owned resource changed after verification: {}",
            path.display()
        );
        Ok(())
    })?;
    Ok(())
}

fn observe(reader: &mut PinnedReadBatch, path: &Path) -> Result<Option<OwnedResource>> {
    reject_reparse(path)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    let (sha256, size) = reader.digest(path)?;
    Ok(Some(OwnedResource {
        path: path.into(),
        sha256,
        size,
    }))
}

fn file_paths(files: &[FileResource]) -> BTreeSet<WindowsPath> {
    files
        .iter()
        .map(|file| WindowsPath::new(&file.path))
        .collect()
}

fn resource_paths(resources: &[OwnedResource]) -> BTreeSet<WindowsPath> {
    resources
        .iter()
        .map(|item| WindowsPath::new(&item.path.to_string_lossy()))
        .collect()
}

/// Refuse new destinations whose parent is a file. File/directory shape changes
/// are deliberately rejected before any resource mutation.
fn check_destination(path: &Path, target: &Path) -> Result<()> {
    reject_reparse(path)?;
    ensure!(
        path.to_string_lossy().encode_utf16().count() < 240,
        "upgrade destination exceeds the supported path limit: {}",
        path.display()
    );
    for ancestor in path.ancestors().skip(1).take_while(|p| *p != target) {
        ensure!(
            !ancestor.exists() || ancestor.is_dir(),
            "upgrade parent is an existing file: {}",
            ancestor.display()
        );
    }
    Ok(())
}

pub fn prepare(
    manifest: &Manifest,
    target: &Path,
    sid: &str,
    desktop: bool,
    start_menu: bool,
    selected: &[String],
    modify: bool,
) -> Result<PreviousInstallation> {
    manifest.validate()?;
    avelin_core::install_root(target)?;
    ensure_no_pending(target)?;
    let input = PinnedFile::open(&target.join(".avelin/manifest.json"))
        .context("upgrade requires the existing installed manifest")?;
    let bytes = input.read_bytes()?;
    let old: Manifest = serde_json::from_slice(&bytes)?;
    old.validate()?;
    let manifest_file_sha256 = avelin_core::hash_bytes(&bytes);
    drop(bytes);
    let receipt_input =
        PinnedFile::open(&target.join(RECEIPT_NAME)).context("no readable installation receipt")?;
    let (receipt, receipt_sha256) =
        resources::read_pinned_receipt(&receipt_input, &old, target, sid)?;
    let worker = PinnedFile::open(&target.join("uninstall.exe"))?;
    ensure!(
        manifest.app_id == old.app_id && manifest.install_scope == old.install_scope,
        "upgrade product identity conflicts with the existing installation"
    );
    // Semantic precedence deliberately ignores build metadata.
    if modify {
        ensure!(
            avelin_core::hash_bytes(&serde_json::to_vec(&old)?)
                == avelin_core::hash_bytes(&serde_json::to_vec(manifest)?),
            "modify requires the original matching package"
        );
    } else {
        avelin_core::model::ensure_newer_version(&old.app_version, &manifest.app_version)?;
    }
    let selected_files = avelin_core::resolve_selection(manifest, selected)?.files;
    let registration = registration(old.install_scope, &old.app_id)?
        .context("upgrade requires the existing product registration")?;
    verify_registration(&registration, &old, target)?;
    let mut backup = Vec::new();
    let mut reused = Vec::new();
    let mut reused_runtime = None;
    let mut preserved = Vec::new();
    let mut previously_absent = Vec::new();
    // Machine publication also establishes protected file ACLs. A matching
    // digest alone cannot establish that a machine file still has those ACLs.
    let incremental = !modify && manifest.install_scope.is_current_user();
    // Modify may keep a changed file that was already installed. Upgrade
    // must reject a modified file if the incoming payload would replace it.
    let compared: BTreeMap<_, _> = (if modify {
        &receipt.files
    } else {
        &selected_files
    })
    .iter()
    .map(|file| (WindowsPath::new(&file.path), file))
    .collect();
    enum State {
        Reuse(OwnedResource),
        Backup(OwnedResource),
        Preserve(OwnedResource),
        Absent(PathBuf),
    }
    let scan_installed = || {
        read_batch(receipt.files.len(), |reader, i| {
            let file = &receipt.files[i];
            let path = target.join(&file.path);
            if let Some(current) = observe(reader, &path)? {
                let incoming = compared.get(&WindowsPath::new(&file.path));
                if current.sha256 == file.sha256 && current.size == file.size {
                    if incremental && incoming.copied() == Some(file) {
                        return Ok(State::Reuse(current));
                    }
                    Ok(State::Backup(current))
                } else {
                    ensure!(
                        modify || incoming.is_none(),
                        "upgrade would overwrite a modified installed file: {}",
                        path.display()
                    );
                    Ok(State::Preserve(current))
                }
            } else {
                Ok(State::Absent(path))
            }
        })
    };
    // Both inputs are read-only here. Keep the worker pinned while its
    // archive is verified alongside the independent installed file scan.
    let (worker_sha256, states) = std::thread::scope(|scope| -> Result<_> {
        let verification = std::thread::Builder::new().spawn_scoped(scope, || {
            resources::validate_backend_with_sha256(&worker, &old)
                .context("upgrade requires an existing Rust installation; uninstall the older product with its original installer first")
        })?;
        let states = scan_installed();
        let hash = verification
            .join()
            .map_err(|_| anyhow::anyhow!("worker verifier panicked"))??;
        Ok((hash, states?))
    })?;
    for state in states {
        match state {
            State::Reuse(item) => reused.push(item),
            State::Backup(item) => backup.push(item),
            State::Preserve(item) => preserved.push(item),
            State::Absent(path) => previously_absent.push(path),
        }
    }
    let mut owned = resource_paths(&backup);
    owned.extend(resource_paths(&reused));
    let missing = read_batch(selected_files.len(), |_, i| {
        let file = &selected_files[i];
        let path = target.join(&file.path);
        check_destination(&path, target)?;
        if path.try_exists()? {
            ensure!(
                (modify && compared.contains_key(&WindowsPath::new(&file.path)))
                    || owned.contains(&WindowsPath::new(&path.to_string_lossy())),
                "upgrade destination conflicts with an unknown or modified resource: {}",
                path.display()
            );
            Ok(None)
        } else {
            Ok(Some(path))
        }
    })?;
    previously_absent.extend(missing.into_iter().flatten());
    // The receipt, manifest and worker are still pinned against writes and
    // replacement. Bind the original digests to the same checked handles.
    for (relative, file, sha256) in [
        (RECEIPT_NAME, &receipt_input, &receipt_sha256),
        (".avelin/manifest.json", &input, &manifest_file_sha256),
    ] {
        reject_reparse(&target.join(relative))?;
        backup.push(OwnedResource {
            path: target.join(relative),
            sha256: sha256.clone(),
            size: file.checked_size()?,
        });
    }
    let mut reader = PinnedReadBatch::new();
    let runtime = target.join(".avelin/avelin-app.exe");
    let item = observe(&mut reader, &runtime)?
        .with_context(|| format!("missing installed component: {}", runtime.display()))?;
    let expected = old
        .runtime_sha256
        .as_deref()
        .context("old runtime hash missing")?;
    ensure!(
        item.sha256.eq_ignore_ascii_case(expected),
        "installed component changed: {}",
        item.path.display()
    );
    if incremental && old.runtime_sha256 == manifest.runtime_sha256 {
        reused_runtime = Some(item);
    } else {
        backup.push(item);
    }
    let expected = receipt
        .uninstaller_sha256
        .as_deref()
        .context("old uninstaller hash missing; use its original runtime")?;
    ensure!(
        worker_sha256.eq_ignore_ascii_case(expected),
        "installed component changed: {}",
        worker.path().display()
    );
    reject_reparse(worker.path())?;
    backup.push(OwnedResource {
        path: target.join("uninstall.exe"),
        sha256: worker_sha256,
        size: worker.checked_size()?,
    });
    let mut shortcuts = Vec::new();
    for (kind, selected) in [
        (ShortcutKind::Desktop, desktop),
        (ShortcutKind::StartMenu, start_menu),
    ] {
        let path = resources::shortcut_path(manifest.install_scope, &manifest.app_id, kind)?;
        let old_record = receipt.shortcuts.iter().find(|item| item.kind == kind);
        if let Some(current) = observe(&mut reader, &path)? {
            match old_record {
                Some(record) if current.sha256.eq_ignore_ascii_case(&record.sha256) => {
                    backup.push(current)
                }
                _ => {
                    ensure!(
                        !selected,
                        "upgrade shortcut destination is unknown or modified: {}",
                        path.display()
                    );
                    if old_record.is_some() {
                        preserved.push(current);
                    }
                }
            }
        } else if selected {
            previously_absent.push(path.clone());
        }
        if selected {
            shortcuts.push(ShortcutRecord {
                kind,
                path: path.to_string_lossy().into_owned(),
                target: target.join(&manifest.entry).to_string_lossy().into_owned(),
                sha256: String::new(),
            });
        }
    }
    if modify {
        shortcuts = receipt.shortcuts.clone();
    }
    Ok(PreviousInstallation {
        manifest: old,
        manifest_file_sha256,
        receipt,
        receipt_sha256,
        registration,
        backup,
        reused,
        reused_runtime,
        preserved,
        shortcuts,
        previously_absent,
    })
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        path: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
}

pub fn check_space(
    target: &Path,
    session: &Path,
    target_bytes: u64,
    temporary_bytes: u64,
) -> Result<()> {
    fn available(path: &Path) -> Result<u64> {
        let (mut free, mut total, mut total_free) = (0, 0, 0);
        ensure!(
            unsafe {
                GetDiskFreeSpaceExW(
                    wide(&path.to_string_lossy()).as_ptr(),
                    &mut free,
                    &mut total,
                    &mut total_free,
                )
            } != 0,
            "cannot determine space available for upgrade: {}",
            std::io::Error::last_os_error()
        );
        Ok(free)
    }
    let sum = target_bytes
        .checked_add(temporary_bytes)
        .context("upgrade space requirement overflow")?;
    let same_drive =
        target.to_string_lossy()[..2].eq_ignore_ascii_case(&session.to_string_lossy()[..2]);
    ensure!(
        available(target)? >= if same_drive { sum } else { target_bytes },
        "insufficient available space on the upgrade target volume"
    );
    ensure!(
        available(session)? >= if same_drive { sum } else { temporary_bytes },
        "insufficient available space on the upgrade temporary volume"
    );
    Ok(())
}

pub fn verify_preserved(previous: &PreviousInstallation) -> Result<()> {
    read_batch(previous.preserved.len(), |reader, i| {
        let item = &previous.preserved[i];
        let current = observe(reader, &item.path)?
            .context("preserved user resource is missing after upgrade")?;
        ensure!(
            current.sha256 == item.sha256 && current.size == item.size,
            "preserved resource changed: {}",
            item.path.display()
        );
        Ok(())
    })?;
    Ok(())
}

pub fn verify_removed(
    previous: &PreviousInstallation,
    selected_files: &[FileResource],
    target: &Path,
) -> Result<()> {
    let selected = file_paths(selected_files);
    let preserved = resource_paths(&previous.preserved);
    for old in &previous.receipt.files {
        if selected.contains(&WindowsPath::new(&old.path)) {
            continue;
        }
        let path = target.join(&old.path);
        if preserved.contains(&WindowsPath::new(&path.to_string_lossy())) {
            continue;
        }
        ensure!(
            !path.try_exists()?,
            "obsolete owned file remains after upgrade: {}",
            path.display()
        );
    }
    for shortcut in &previous.receipt.shortcuts {
        let path = Path::new(&shortcut.path);
        if previous
            .shortcuts
            .iter()
            .any(|item| item.kind == shortcut.kind)
            || preserved.contains(&WindowsPath::new(&shortcut.path))
        {
            continue;
        }
        ensure!(
            !path.try_exists()?,
            "obsolete owned shortcut remains after upgrade: {}",
            path.display()
        );
    }
    verify_preserved(previous)
}

pub fn verify_rollback(previous: &PreviousInstallation, target: &Path) -> Result<()> {
    for items in [&previous.backup, &previous.reused] {
        verify_hashes(items.len(), |i| (items[i].path.clone(), &items[i].sha256))?;
    }
    if let Some(item) = &previous.reused_runtime {
        resources::confirm_owned_hash(&item.path, &item.sha256)?;
    }
    for path in &previous.previously_absent {
        ensure!(
            !path.try_exists()?,
            "upgrade rollback left a newly created resource: {}",
            path.display()
        );
    }
    verify_preserved(previous)?;
    verify_registration(
        &registration(previous.manifest.install_scope, &previous.manifest.app_id)?
            .context("old registration missing after failed upgrade")?,
        &previous.manifest,
        target,
    )?;
    ensure_no_pending(target)
}

pub fn verify_journal(path: &Path, task_id: &str, terminal: &str) -> Result<()> {
    use std::io::{BufRead, BufReader};
    reject_reparse(path)?;
    ensure!(
        std::fs::metadata(path)?.len() <= 512 * 1024 * 1024,
        "upgrade journal exceeds its supported size"
    );
    let mut last_terminal = None;
    let mut started = false;
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        ensure!(
            line.ends_with('\n'),
            "upgrade journal has a truncated final record"
        );
        ensure!(
            line.len() <= 65536,
            "upgrade journal record exceeds its bound"
        );
        let record: Value = serde_json::from_str(&line)?;
        ensure!(
            last_terminal.is_none(),
            "upgrade journal contains records after its terminal event"
        );
        ensure!(
            record["schema_version"] == 1 && record["task_id"] == task_id,
            "upgrade journal task identity mismatch"
        );
        let event = record["event"]
            .as_str()
            .context("upgrade journal event missing")?;
        if !started {
            ensure!(event == "begin", "upgrade journal has no beginning");
            started = true;
        }
        if matches!(event, "committed" | "rolled_back" | "rollback_incomplete") {
            if event == "committed" {
                ensure!(
                    record["result"] == "verified",
                    "upgrade commit was not verified"
                );
            }
            ensure!(
                last_terminal.is_none(),
                "upgrade journal has conflicting terminal records"
            );
            last_terminal = Some(event.to_owned());
        }
    }
    ensure!(
        started && last_terminal.as_deref() == Some(terminal),
        "upgrade journal does not confirm {terminal}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_batches_preserve_inventory_order_and_report_earliest_failure() {
        for count in [0, 1, 16, 17, 65, 1025] {
            let values = read_batch(count, |_, i| Ok(i)).unwrap();
            assert_eq!(values, (0..count).collect::<Vec<_>>());
        }
        let error = read_batch(128, |_, i| {
            if i == 3 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            ensure!(!matches!(i, 3 | 65 | 101), "mismatch at {i}");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "mismatch at 3");
    }

    #[test]
    fn batch_verification_honours_each_expected_digest_and_each_new_phase() {
        let fixture = Fixture::new();
        let path = fixture.0.join("parent-file");
        std::fs::write(&path, b"old").unwrap();
        let expected = avelin_core::hash_bytes(b"old");
        let invalid = avelin_core::hash_bytes(b"new");
        verify_hashes(67, |_| (path.clone(), &expected)).unwrap();
        assert!(
            verify_hashes(67, |i| (
                path.clone(),
                if i == 31 { &invalid } else { &expected }
            ))
            .is_err()
        );
        std::fs::write(&path, b"new").unwrap();
        assert!(verify_hashes(67, |_| (path.clone(), &expected)).is_err());
        verify_hashes(67, |_| (path.clone(), &invalid)).unwrap();
    }

    #[test]
    fn indexed_paths_match_windows_aliases_without_overlapping_distinct_resources() {
        let files = vec![FileResource {
            path: "lib/Straße.dll".into(),
            sha256: "a".repeat(64),
            size: 2,
            component_id: None,
        }];
        let resources = vec![OwnedResource {
            path: PathBuf::from(r"C:\App\LIB\Straße.dll"),
            sha256: files[0].sha256.clone(),
            size: files[0].size,
        }];
        let selected = file_paths(&files);
        let preserved = resource_paths(&resources);
        assert!(selected.contains(&WindowsPath::new(r"LIB\straße.DLL")));
        assert!(!selected.contains(&WindowsPath::new("lib/strasse.dll")));
        for candidate in [
            "c:/app/lib/Straße.dll",
            "c:/app/lib/strasse.dll",
            "c:/app/lib/Straße.dll.old",
            "c:/other/lib/Straße.dll",
        ] {
            assert_eq!(
                preserved.contains(&WindowsPath::new(candidate)),
                resources::same_path(&resources[0].path, Path::new(candidate)),
            );
        }
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("avelin-m3-preflight-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // Only the exact names created by this fixture; never recursive cleanup.
            for name in ["journal.jsonl", "parent-file", MARKER] {
                let _ = std::fs::remove_file(self.0.join(name));
            }
            let _ = std::fs::remove_dir(self.0.join(".avelin"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn pending_upgrade_blocks_new_operations_without_touching_evidence() {
        let fixture = Fixture::new();
        ensure_no_pending(&fixture.0).unwrap();
        std::fs::create_dir(fixture.0.join(".avelin")).unwrap();
        let path = fixture.0.join(MARKER);
        std::fs::write(&path, b"preserve partial upgrade evidence").unwrap();
        assert!(
            ensure_no_pending(&fixture.0)
                .unwrap_err()
                .to_string()
                .contains("unfinished upgrade")
        );
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"preserve partial upgrade evidence"
        );
    }

    #[test]
    fn journal_requires_one_task_and_unambiguous_terminal_evidence() {
        let fixture = Fixture::new();
        let path = fixture.0.join("journal.jsonl");
        let record = |task: &str, event: &str| {
            format!(
                "{}\n",
                serde_json::json!({"schema_version":1,"task_id":task,"event":event,"result":"verified"})
            )
        };
        let good = record("task", "begin") + &record("task", "committed");
        std::fs::write(&path, good.trim_end_matches('\n')).unwrap();
        assert!(verify_journal(&path, "task", "committed").is_err());
        std::fs::write(&path, &good).unwrap();
        verify_journal(&path, "task", "committed").unwrap();
        assert!(verify_journal(&path, "other", "committed").is_err());
        assert!(verify_journal(&path, "task", "rolled_back").is_err());
        std::fs::write(&path, good + &record("task", "rolled_back")).unwrap();
        assert!(verify_journal(&path, "task", "committed").is_err());
        std::fs::write(
            &path,
            record("task", "begin") + &record("task", "committed") + &record("task", "published"),
        )
        .unwrap();
        assert!(verify_journal(&path, "task", "committed").is_err());
        std::fs::write(&path, record("task", "committed")).unwrap();
        assert!(verify_journal(&path, "task", "committed").is_err());
    }

    #[test]
    fn file_to_directory_shape_change_is_refused_before_mutation() {
        let fixture = Fixture::new();
        let parent = fixture.0.join("parent-file");
        std::fs::write(&parent, b"old application bytes").unwrap();
        assert!(check_destination(&parent.join("new.txt"), &fixture.0).is_err());
        assert_eq!(std::fs::read(parent).unwrap(), b"old application bytes");
    }

    #[test]
    fn registration_commands_use_native_windows_path_spelling() {
        let target = Path::new(r"C:\Apps\Nimbus 笔记");
        assert_eq!(
            command(target, false),
            r#""C:\Apps\Nimbus 笔记\.avelin\avelin-app.exe" --gui --operation uninstall --backend "C:\Apps\Nimbus 笔记\uninstall.exe" --manifest "C:\Apps\Nimbus 笔记\.avelin\manifest.json" --install-dir "C:\Apps\Nimbus 笔记""#
        );
        assert!(command(target, true).contains(" --silent --operation uninstall "));
    }

    #[test]
    fn maintenance_registration_requires_the_exact_command_or_complete_legacy_shape() {
        let manifest: Manifest =
            serde_json::from_str(include_str!("../../../docs/schemas/examples/manifest.json"))
                .unwrap();
        let target = Path::new(r"C:\Apps\示例应用");
        let mut value = Registration {
            display_name: manifest.app_name.clone(),
            display_version: manifest.app_version.clone(),
            install_location: target.to_string_lossy().into_owned(),
            uninstall_string: command(target, false),
            quiet_uninstall_string: command(target, true),
            modify_path: Some(maintenance_command(target)),
            no_modify: 0,
            no_repair: 1,
        };
        verify_registration(&value, &manifest, target).unwrap();
        value.modify_path = None;
        assert!(verify_registration(&value, &manifest, target).is_err());
        value.no_modify = 1;
        verify_registration(&value, &manifest, target).unwrap();
        value.modify_path = Some("unrelated.exe --maintenance".into());
        assert!(verify_registration(&value, &manifest, target).is_err());
        value.modify_path = Some(maintenance_command(target));
        assert!(verify_registration(&value, &manifest, target).is_err());
    }
}
