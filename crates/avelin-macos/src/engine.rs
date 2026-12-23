//! Per-user bundle transactions. Every destination is derived from a validated
//! manifest. A package is never extracted into an existing application.
use crate::{Bundle, Manifest, Package, copy_bundle, tree::repair_snapshot, tree_hash};
use anyhow::{Context, Result, ensure};
use avelin_core::{
    Operation, hash_bytes, hash_file_with_buffer, model::ensure_newer_version, reject_reparse,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub installed_version: Option<String>,
    pub selected: Vec<String>,
    pub pending: bool,
    pub same_package: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    commit: String,
    manifest: Manifest,
    selected: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    task: String,
    operation: Operation,
    package_hash: String,
    before: Option<Receipt>,
    after: Option<Receipt>,
    // Repair may start with missing apps or missing files inside owned apps.
    missing: BTreeSet<String>,
    partial: BTreeMap<String, Bundle>,
}

struct Paths {
    apps: PathBuf,
    state: PathBuf,
    receipt: PathBuf,
    pending: PathBuf,
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(!meta.file_type().is_symlink(), "link at {}", path.display());
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

impl Paths {
    fn new(pkg: &Package, home: &Path) -> Result<Self> {
        pkg.manifest.validate()?;
        ensure!(
            home.is_absolute() && exists(home)? && home.is_dir(),
            "invalid user home"
        );
        // macOS temporary roots can be reached via the system /var alias.
        let home = fs::canonicalize(home)?;
        let apps = home.join("Applications");
        let state = home
            .join("Library/Application Support/Avelin")
            .join(&pkg.manifest.app_id);
        reject_reparse(&apps)?;
        reject_reparse(&state)?;
        Ok(Self {
            apps,
            receipt: state.join("receipt.json"),
            pending: state.join("pending.json"),
            state,
        })
    }

    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.state)?;
        let path = self.state.join("transaction.lock");
        reject_reparse(&path)?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        lock.try_lock().context("another installation is active")?;
        Ok(lock)
    }

    fn read_receipt(&self, app_id: &str) -> Result<Option<Receipt>> {
        let receipt: Option<Receipt> = read_json(&self.receipt)?;
        if let Some(r) = &receipt {
            r.validate(app_id)?;
        }
        Ok(receipt)
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    reject_reparse(path)?;
    if !exists(path)? {
        return Ok(None);
    }
    let meta = fs::metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() <= 16 * 1024 * 1024,
        "invalid Avelin state file"
    );
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

fn write_json(path: &Path, value: &impl Serialize, replace: bool) -> Result<()> {
    write_state(path, &serde_json::to_vec(value)?, replace)
}

fn write_state(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    ensure!(bytes.len() <= 16 * 1024 * 1024, "state exceeds size limit");
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    if replace {
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    Ok(())
}

fn hash(value: &impl Serialize) -> Result<String> {
    Ok(hash_bytes(&serde_json::to_vec(value)?))
}

impl Receipt {
    fn validate(&self, app_id: &str) -> Result<()> {
        self.manifest.validate()?;
        Uuid::parse_str(&self.commit)?;
        ensure!(
            self.manifest.app_id == app_id,
            "receipt belongs to another application"
        );
        let ids = &self.selected;
        ensure!(
            ids.iter().any(|s| s == "core")
                && ids.windows(2).all(|x| x[0] < x[1])
                && ids
                    .iter()
                    .all(|id| self.manifest.bundles.iter().any(|b| &b.id == id)),
            "invalid component selection"
        );
        Ok(())
    }
}

fn defaults(pkg: &Package) -> Vec<String> {
    let mut ids: Vec<_> = pkg
        .manifest
        .bundles
        .iter()
        .filter(|b| b.default_selected)
        .map(|b| b.id.clone())
        .collect();
    ids.sort();
    ids
}

pub fn inspect(package: &Package, home: &Path) -> Result<Status> {
    let paths = Paths::new(package, home)?;
    let receipt = paths.read_receipt(&package.manifest.app_id)?;
    let pending = exists(&paths.pending)?;
    let Some(installed) = receipt else {
        return Ok(Status {
            installed_version: None,
            selected: defaults(package),
            pending,
            same_package: false,
        });
    };
    Ok(Status {
        // Both manifests are validated, fully parsed values. Comparing them
        // directly avoids serializing the embedded logo twice just to compare.
        same_package: installed.manifest == package.manifest,
        installed_version: Some(installed.manifest.app_version),
        selected: installed.selected,
        pending,
    })
}

fn selected(receipt: &Option<Receipt>) -> BTreeMap<&str, &Bundle> {
    receipt
        .iter()
        .flat_map(|r| {
            r.manifest
                .bundles
                .iter()
                .filter(|b| r.selected.contains(&b.id))
                .map(|b| (b.name.as_str(), b))
        })
        .collect()
}

struct Change<'a> {
    name: &'a str,
    old: Option<&'a Bundle>,
    new: Option<&'a Bundle>,
}

impl Journal {
    fn plan(
        pkg: &Package,
        paths: &Paths,
        operation: Operation,
        selection: Option<&[String]>,
    ) -> Result<Self> {
        let before = paths.read_receipt(&pkg.manifest.app_id)?;
        let task = Uuid::new_v4().to_string();
        let prior = before
            .as_ref()
            .map(|r| r.selected.as_slice())
            .unwrap_or_default();
        ensure!(
            selection.is_none()
                || matches!(
                    operation,
                    Operation::Install | Operation::Modify | Operation::Upgrade
                ),
            "component selection is not valid for this operation"
        );
        ensure!(
            operation != Operation::Modify || selection.is_some(),
            "modify needs a complete selection"
        );
        let mut ids = match selection {
            Some(values) => values.to_vec(),
            None if operation == Operation::Install => defaults(pkg),
            None => pkg
                .manifest
                .bundles
                .iter()
                .filter(|b| prior.contains(&b.id))
                .map(|b| b.id.clone())
                .collect(),
        };
        ids.sort();
        let after = (operation != Operation::Uninstall).then(|| Receipt {
            commit: task.clone(),
            manifest: pkg.manifest.clone(),
            selected: ids,
        });
        let mut plan = Self {
            task,
            operation,
            before,
            after,
            missing: BTreeSet::new(),
            partial: BTreeMap::new(),
            package_hash: hash(&pkg.manifest)?,
        };
        plan.validate(pkg)?;
        for (name, bundle) in selected(&plan.before) {
            let path = paths.apps.join(name);
            if !exists(&path)? {
                ensure!(
                    matches!(operation, Operation::Repair | Operation::Uninstall),
                    "missing installed bundle {name}; repair first"
                );
                plan.missing.insert(bundle.id.clone());
            } else if operation == Operation::Repair {
                let (sha256, size) = repair_snapshot(&path)?;
                if sha256 != bundle.sha256 {
                    verify_subset(&path, &pkg.source(&bundle.id))?;
                    let snapshot = Bundle {
                        sha256,
                        size,
                        ..bundle.clone()
                    };
                    plan.partial.insert(bundle.id.clone(), snapshot);
                }
            } else {
                verify_bundle(&path, bundle)?;
            }
        }
        let old = selected(&plan.before);
        for name in selected(&plan.after).keys() {
            if !old.contains_key(name) {
                ensure!(
                    !exists(&paths.apps.join(name))?,
                    "unowned application already exists: {name}"
                );
            }
        }
        Ok(plan)
    }

    fn validate(&self, pkg: &Package) -> Result<()> {
        let id = &pkg.manifest.app_id;
        ensure!(
            Uuid::parse_str(&self.task)?.to_string() == self.task,
            "invalid transaction ID"
        );
        ensure!(
            hash(&pkg.manifest)? == self.package_hash,
            "recovery needs the original installer"
        );
        ensure!(
            self.operation != Operation::Recover
                && self.before.is_none() == (self.operation == Operation::Install)
                && self.after.is_none() == (self.operation == Operation::Uninstall),
            "operation does not match installation state"
        );
        if let Some(old) = &self.before {
            old.validate(id)?;
            ensure!(old.commit != self.task, "stale transaction");
            if self.operation == Operation::Upgrade {
                ensure_newer_version(&old.manifest.app_version, &pkg.manifest.app_version)?;
            } else {
                ensure!(
                    old.manifest == pkg.manifest,
                    "maintenance requires the original installer"
                );
            }
        }
        if let Some(new) = &self.after {
            new.validate(id)?;
            ensure!(
                new.commit == self.task && new.manifest == pkg.manifest,
                "invalid transaction target"
            );
            if self.operation == Operation::Repair {
                ensure!(
                    new.selected == self.before.as_ref().unwrap().selected,
                    "repair cannot change components"
                );
            }
        }
        ensure!(
            self.missing.is_empty()
                || (matches!(self.operation, Operation::Repair | Operation::Uninstall)
                    && self.missing.iter().all(|id| self
                        .before
                        .as_ref()
                        .unwrap()
                        .selected
                        .contains(id))),
            "invalid missing bundle list"
        );
        for (key, snapshot) in &self.partial {
            ensure!(
                self.operation == Operation::Repair
                    && !self.missing.contains(key)
                    && self.before.as_ref().unwrap().selected.contains(key),
                "invalid repair snapshot"
            );
            let original = pkg
                .manifest
                .bundles
                .iter()
                .find(|b| b.id == *key)
                .context("invalid repair snapshot ID")?;
            let mut expected = original.clone();
            expected.sha256.clone_from(&snapshot.sha256);
            expected.size = snapshot.size;
            ensure!(
                snapshot == &expected && snapshot.size <= original.size,
                "repair snapshot identity changed"
            );
        }
        Ok(())
    }

    fn previous(&self) -> BTreeMap<&str, &Bundle> {
        let mut old = selected(&self.before);
        for bundle in self.partial.values() {
            old.insert(&bundle.name, bundle);
        }
        old
    }

    fn verify_previous(&self, path: &Path, bundle: &Bundle) -> Result<()> {
        if self.partial.get(&bundle.id) == Some(bundle) {
            reject_reparse(path)?;
            let (hash, size) = repair_snapshot(path)?;
            ensure!(
                hash == bundle.sha256 && size == bundle.size,
                "incomplete application changed during repair"
            );
            Ok(())
        } else {
            verify_bundle(path, bundle)
        }
    }

    fn changes(&self) -> Vec<Change<'_>> {
        let before = self.previous();
        let after = selected(&self.after);
        before
            .keys()
            .chain(after.keys())
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|name| {
                let old = before
                    .get(name)
                    .copied()
                    .filter(|b| !self.missing.contains(&b.id));
                let new = after.get(name).copied();
                if old.map(|b| &b.sha256) == new.map(|b| &b.sha256) {
                    return None;
                }
                Some(Change { name, old, new })
            })
            .collect()
    }
}

// Only replace incomplete bundles when every remaining node still belongs to
// the original package. The pre-repair tree digest also binds the backup.
fn verify_subset(current: &Path, original: &Path) -> Result<()> {
    compare_nodes(current, original, &mut [0; 64 * 1024])
}

fn compare_nodes(current: &Path, original: &Path, scratch: &mut [u8]) -> Result<()> {
    let meta = fs::symlink_metadata(current)?;
    let expected = fs::symlink_metadata(original).context("unexpected file in application")?;
    ensure!(
        meta.file_type() == expected.file_type(),
        "application node changed type"
    );
    if meta.is_symlink() {
        ensure!(
            fs::read_link(current)?.as_os_str() == fs::read_link(original)?.as_os_str(),
            "application link changed"
        );
        return Ok(());
    }
    ensure!(
        meta.permissions() == expected.permissions(),
        "application permissions changed"
    );
    if meta.is_dir() {
        let expected_names = fs::read_dir(original)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<std::io::Result<BTreeSet<_>>>()?;
        for entry in fs::read_dir(current)? {
            let entry = entry?;
            let name = entry.file_name();
            ensure!(
                expected_names.contains(&name),
                "unexpected or renamed application file"
            );
            compare_nodes(&entry.path(), &original.join(name), scratch)?;
        }
    } else {
        ensure!(
            meta.is_file()
                && meta.len() == expected.len()
                && hash_file_with_buffer(current, scratch)?
                    == hash_file_with_buffer(original, scratch)?,
            "modified application file would be overwritten"
        );
    }
    Ok(())
}

fn verify_bundle(path: &Path, bundle: &Bundle) -> Result<()> {
    reject_reparse(path)?;
    let (digest, size) = tree_hash(path)?;
    ensure!(
        digest == bundle.sha256 && size == bundle.size,
        "application changed, preserving {}",
        path.display()
    );
    Ok(())
}

fn move_new(source: &Path, destination: &Path) -> Result<()> {
    reject_reparse(source)?;
    reject_reparse(destination)?;
    ensure!(
        !exists(destination)?,
        "move destination already exists: {}",
        destination.display()
    );
    // POSIX rename may replace a newly-created empty destination directory.
    // On macOS ask the kernel for an exclusive move, including during recovery.
    #[cfg(target_os = "macos")]
    {
        use std::{
            ffi::{CString, c_char, c_int},
            os::unix::ffi::OsStrExt,
        };
        unsafe extern "C" {
            fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> c_int;
        }
        const RENAME_EXCL: u32 = 0x4;
        let source = CString::new(source.as_os_str().as_bytes())?;
        let destination = CString::new(destination.as_os_str().as_bytes())?;
        // SAFETY: both path buffers are NUL-terminated and live through the call.
        if unsafe { renamex_np(source.as_ptr(), destination.as_ptr(), RENAME_EXCL) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(not(target_os = "macos"))]
    fs::rename(source, destination)?;
    Ok(())
}

fn verify_installed(paths: &Paths, plan: &Journal, committed: bool) -> Result<()> {
    let expected = if committed {
        selected(&plan.after)
    } else {
        plan.previous()
    };
    for (name, bundle) in expected {
        let path = paths.apps.join(name);
        if !committed && plan.missing.contains(&bundle.id) {
            ensure!(
                !exists(&path)?,
                "missing application was externally replaced"
            );
        } else if committed {
            verify_bundle(&path, bundle)?;
        } else {
            plan.verify_previous(&path, bundle)?;
        }
    }
    for change in plan.changes() {
        if (if committed { change.new } else { change.old }).is_none() {
            ensure!(
                !exists(&paths.apps.join(change.name))?,
                "external application conflict"
            );
        }
    }
    Ok(())
}

fn backup(dir: &Path, b: &Bundle) -> PathBuf {
    dir.join(format!("old-{}.app", b.id))
}
fn staged(dir: &Path, b: &Bundle) -> PathBuf {
    dir.join(format!("new-{}.app", b.id))
}

// APFS may treat two different Unicode spellings as one path. Ask the
// destination filesystem before starting the transaction. Only remove empty
// probe directories we just created, never a tree populated by another actor.
fn check_destination_names(apps: &Path, plan: &Journal) -> Result<()> {
    let selected = selected(&plan.after);
    if selected.len() < 2 {
        return Ok(());
    }
    let probe = apps.join(format!(".avelin-check-{}", plan.task));
    fs::create_dir(&probe)?;
    let mut created = Vec::new();
    let result: Result<()> = (|| {
        for name in selected.keys() {
            let path = probe.join(name);
            fs::create_dir(&path)
                .with_context(|| format!("unusable or conflicting application name: {name}"))?;
            created.push(path);
        }
        Ok(())
    })();
    reject_reparse(&probe)?;
    for path in created {
        fs::remove_dir(path)?;
    }
    fs::remove_dir(probe)?;
    result
}

// Moving a published app back into its empty staging slot makes rollback
// restartable even if interrupted just before restoring its predecessor.
fn rollback(paths: &Paths, plan: &Journal, dir: &Path) -> Result<()> {
    // Check every backup before taking even one published app offline. A
    // damaged backup or unexpected edit must not trigger a partial rollback.
    for change in plan.changes() {
        let live = paths.apps.join(change.name);
        let has_new = if let Some(new) = change.new {
            let stage = staged(dir, new);
            if exists(&stage)? {
                verify_bundle(&stage, new)?;
                false
            } else {
                verify_bundle(&live, new)?;
                true
            }
        } else {
            false
        };
        if let Some(old) = change.old {
            let saved = backup(dir, old);
            if !exists(&saved)? {
                ensure!(!has_new, "original backup missing");
                plan.verify_previous(&live, old)?;
                continue;
            }
            plan.verify_previous(&saved, old)?;
        }
        ensure!(has_new || !exists(&live)?, "external application conflict");
    }
    for change in plan.changes().into_iter().rev() {
        let live = paths.apps.join(change.name);
        if let Some(new) = change.new {
            let stage = staged(dir, new);
            if !exists(&stage)? {
                verify_bundle(&live, new)?;
                move_new(&live, &stage)?;
            }
        }
        if let Some(old) = change.old {
            let saved = backup(dir, old);
            if exists(&saved)? {
                plan.verify_previous(&saved, old)?;
                move_new(&saved, &live)?;
            }
        }
    }
    verify_installed(paths, plan, false)
}

fn discard_staged_copy(pkg: &Package, path: &Path, new: &Bundle) -> Result<()> {
    if !exists(path)? {
        return Ok(());
    }
    reject_reparse(path)?;
    if verify_bundle(path, new).is_err() {
        // An interrupted copy may contain only some of the package. Every
        // remaining file must still match the original, including link text.
        pkg.verify()?;
        verify_subset(path, &pkg.source(&new.id))?;
    }
    fs::remove_dir_all(path)?;
    Ok(())
}

fn finish(paths: &Paths, pkg: &Package) -> Result<()> {
    let plan: Journal = read_json(&paths.pending)?.context("no pending transaction")?;
    plan.validate(pkg)?;
    let dir = paths.state.join(&plan.task);
    reject_reparse(&dir)?;
    let digest = hash(&plan)?;
    let staging = read_json::<String>(&dir.join("staging"))?;
    let prepared = read_json::<String>(&dir.join("prepared"))?;
    let committed = read_json::<String>(&dir.join("committed"))?;
    let installed = paths.read_receipt(&pkg.manifest.app_id)?;
    if let Some(marker) = staging {
        // The atomic switch to 'prepared' precedes the first live rename.
        // Never apply rollback to an incomplete copy. In particular, an
        // absent stage cannot be interpreted here as a published application.
        ensure!(
            marker == digest
                && prepared.is_none()
                && committed.is_none()
                && installed == plan.before,
            "inconsistent staging transaction"
        );
        for change in plan.changes() {
            if let Some(old) = change.old {
                ensure!(!exists(&backup(&dir, old))?, "unexpected staging backup");
            }
        }
        verify_installed(paths, &plan, false)?;
        // Never delete modified or unknown files. A partial copy may be
        // removed only when all remaining nodes match a verified source.
        let mut retained = false;
        for change in plan.changes() {
            if let Some(new) = change.new {
                let path = staged(&dir, new);
                if discard_staged_copy(pkg, &path, new).is_err() {
                    // A partially written file is indistinguishable from an
                    // external edit. Retain it without blocking a later retry.
                    retained = true;
                    eprintln!("Unverified staging copy preserved at {}", path.display());
                }
            }
        }
        fs::remove_file(&paths.pending)?;
        if !retained {
            let _ = fs::remove_file(dir.join("staging"));
            let _ = fs::remove_dir(dir);
        }
        return Ok(());
    }
    ensure!(
        prepared.as_ref() == Some(&digest),
        "pending transaction was changed"
    );
    if let Some(marker) = committed {
        ensure!(marker == digest, "invalid commit record");
        verify_installed(paths, &plan, true)?;
        if installed != plan.after {
            ensure!(
                installed == plan.before,
                "installed receipt changed during commit"
            );
            match &plan.after {
                Some(next) => write_json(&paths.receipt, next, installed.is_some())?,
                None => fs::remove_file(&paths.receipt)?,
            }
        }
    } else {
        ensure!(
            installed == plan.before,
            "installed receipt changed before commit"
        );
        rollback(paths, &plan, &dir)?;
    }
    fs::remove_file(&paths.pending)?;
    // The durable outcome now stands. Clean up only the specific, verified
    // copies we created. Leave unfamiliar files in private storage untouched.
    for change in plan.changes() {
        if let Some(bundle) = change.old {
            let path = backup(&dir, bundle);
            if plan.verify_previous(&path, bundle).is_ok() {
                let _ = fs::remove_dir_all(path);
            }
        }
        if let Some(bundle) = change.new {
            let path = staged(&dir, bundle);
            if verify_bundle(&path, bundle).is_ok() {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
    for marker in ["prepared", "committed"] {
        let _ = fs::remove_file(dir.join(marker));
    }
    let _ = fs::remove_dir(dir);
    Ok(())
}

pub fn execute(
    package: &Package,
    home: &Path,
    operation: Operation,
    selection: Option<&[String]>,
    progress: &mut dyn FnMut(u64, u64) -> Result<()>,
) -> Result<Status> {
    let paths = Paths::new(package, home)?;
    let _lock = paths.lock()?;
    if operation == Operation::Recover {
        ensure!(selection.is_none(), "recovery cannot change selection");
        progress(0, 1)?;
        finish(&paths, package)?;
        let _ = progress(1, 1);
        return inspect(package, home);
    }
    ensure!(
        !exists(&paths.pending)?,
        "pending transaction requires recovery"
    );
    package.verify()?;
    let plan = Journal::plan(package, &paths, operation, selection)?;
    let changes = plan.changes();
    let total = 2 * changes.len() as u64 + 1;
    progress(0, total)?;
    fs::create_dir_all(&paths.apps)?;
    check_destination_names(&paths.apps, &plan)?;
    let dir = paths.state.join(&plan.task);
    fs::create_dir(&dir)?;
    // Bind both phase markers to the exact immutable bytes written here.
    // finish() still rereads and verifies the on-disk journal at each boundary.
    let plan_digest = {
        let bytes = serde_json::to_vec(&plan)?;
        let digest = hash_bytes(&bytes);
        write_json(&dir.join("staging"), &digest, false)?;
        write_state(&paths.pending, &bytes, false)?;
        digest
    };
    let mut prepare = || -> Result<()> {
        for (index, change) in changes.iter().enumerate() {
            if let Some(new) = change.new {
                let stage = staged(&dir, new);
                copy_bundle(&package.source(&new.id), &stage)?;
                verify_bundle(&stage, new)?;
            }
            progress(index as u64 + 1, total)?;
        }
        move_new(&dir.join("staging"), &dir.join("prepared"))
    };
    if let Err(e) = prepare() {
        finish(&paths, package).context("staging incomplete; recover with this installer")?;
        return Err(e);
    }
    let result = (|| -> Result<()> {
        for (index, change) in changes.iter().enumerate() {
            let live = paths.apps.join(change.name);
            if let Some(old) = change.old {
                plan.verify_previous(&live, old)?;
                let saved = backup(&dir, old);
                move_new(&live, &saved)?;
                plan.verify_previous(&saved, old)?;
            }
            if let Some(new) = change.new {
                move_new(&staged(&dir, new), &live)?;
            }
            progress((changes.len() + index + 1) as u64, total)?;
        }
        verify_installed(&paths, &plan, true)?;
        ensure!(
            paths.read_receipt(&package.manifest.app_id)? == plan.before,
            "receipt changed during transaction"
        );
        write_json(&dir.join("committed"), &plan_digest, false)
    })();
    #[cfg(test)]
    if result.is_ok() && tests::INTERRUPT_ON_COMMIT.replace(false) {
        std::process::exit(tests::INTERRUPTED);
    }
    finish(&paths, package).context("transaction incomplete; recover with this installer")?;
    result?;
    let _ = progress(total, total);
    inspect(package, home)
}

#[cfg(test)]
mod tests;
