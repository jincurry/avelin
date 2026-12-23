//! Cross-process compensation for schema-2/3 native transactions. The journal is
//! evidence, never an arbitrary list of filesystem commands. All destinations
//! are reconstructed from the package and original ownership receipt.
use crate::{
    EngineObserver, EngineOutcome, EngineRequest, RecoveryReport, RecoveryRequest,
    owned_files as owned, system,
    transaction::{
        Backup, MARKER, Resource, Staged, confirm, digest, inside, key, read, reuse_candidates,
        text,
    },
};
use anyhow::{Context, Result, ensure};
use avelin_core::{
    InstallPlan, InstallScope, Manifest, Operation, RECEIPT_NAME, Receipt, WindowsPath, hash_bytes,
    session::{SessionRecord, running_process},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::c_void,
    fs,
    path::{Path, PathBuf},
    ptr,
};

type Handle = *mut c_void;
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(attributes: *const c_void, owner: i32, name: *const u16) -> Handle;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn ReleaseMutex(handle: Handle) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn LocalFree(memory: Handle) -> Handle;
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        data: *mut c_void,
        size: u32,
        required: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *const c_void, text: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
}
pub(crate) fn current_user_sid() -> Result<String> {
    unsafe {
        let mut token = ptr::null_mut();
        ensure!(
            OpenProcessToken(GetCurrentProcess(), 8, &mut token) != 0,
            "cannot inspect current user"
        );
        struct Token(Handle);
        impl Drop for Token {
            fn drop(&mut self) {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
        let token = Token(token);
        let mut size = 0;
        GetTokenInformation(token.0, 1, ptr::null_mut(), 0, &mut size);
        ensure!(size > 0 && size < 65536, "invalid user token size");
        let mut data = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        ensure!(
            GetTokenInformation(token.0, 1, data.as_mut_ptr().cast(), size, &mut size) != 0,
            "cannot read current user"
        );
        let sid = *(data.as_ptr().cast::<*const c_void>());
        let mut raw = ptr::null_mut();
        ensure!(
            ConvertSidToStringSidW(sid, &mut raw) != 0,
            "cannot format current user"
        );
        let mut length = 0;
        while *raw.add(length) != 0 {
            length += 1;
        }
        let result = String::from_utf16(std::slice::from_raw_parts(raw, length));
        LocalFree(raw.cast());
        Ok(result?)
    }
}

/// Kernel lifetime, unlike a PID text file, releases after abrupt termination.
/// Every native transaction and recovery uses the same per-user product mutex.
pub(crate) struct ProductLock(Handle);
impl ProductLock {
    pub(crate) fn acquire(scope: InstallScope, product: &str, sid: &str) -> Result<Self> {
        avelin_core::scope::require_elevation(scope)?;
        let owner = if scope == InstallScope::AllUsers {
            "machine"
        } else {
            sid
        };
        let key = hash_bytes(format!("{owner}\n{product}").as_bytes());
        let name: Vec<u16> = format!("Global\\Avelin-Rust-{key}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // Machine transactions share one mutex across elevated administrator accounts.
        // Its ACL is independent of whichever administrator created it first.
        #[repr(C)]
        struct Attributes {
            length: u32,
            descriptor: *mut c_void,
            inherit: i32,
        }
        let mut descriptor = ptr::null_mut();
        if scope == InstallScope::AllUsers {
            let security: Vec<u16> = "D:P(A;;GA;;;SY)(A;;GA;;;BA)"
                .encode_utf16()
                .chain(Some(0))
                .collect();
            ensure!(
                unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        security.as_ptr(),
                        1,
                        &mut descriptor,
                        ptr::null_mut(),
                    )
                } != 0,
                "cannot build machine mutex security"
            );
        }
        let attributes = Attributes {
            length: std::mem::size_of::<Attributes>() as u32,
            descriptor,
            inherit: 0,
        };
        let pointer = if descriptor.is_null() {
            ptr::null()
        } else {
            (&attributes as *const Attributes).cast()
        };
        let handle = unsafe { CreateMutexW(pointer, 0, name.as_ptr()) };
        if !descriptor.is_null() {
            unsafe {
                LocalFree(descriptor);
            }
        }
        ensure!(!handle.is_null(), "cannot acquire native product mutex");
        let status = unsafe { WaitForSingleObject(handle, 0) };
        if !matches!(status, 0 | 0x80) {
            unsafe {
                CloseHandle(handle);
            };
            anyhow::bail!("another native transaction is active for this product");
        }
        Ok(Self(handle))
    }
}
impl Drop for ProductLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryRecord {
    schema_version: u32,
    commit_protocol: String,
    plan: InstallPlan,
    receipt: Receipt,
    original_manifest: Option<Manifest>,
    session_sha256: Option<String>,
    plan_sha256: Option<String>,
    product_lock_sha256: Option<String>,
    stage: Vec<Staged>,
    backup: Vec<Backup>,
    preserved: Vec<Resource>,
    absent_directories: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    absent_resources: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modify_snapshot: Option<crate::ModifySnapshot>,
    registration: system::RegistrationSnapshot,
    next_registration: system::RegistrationSnapshot,
}

pub(crate) fn make_record(
    request: &EngineRequest<'_>,
    stage: &[Staged],
    backup: &[Backup],
    preserved: &[Resource],
    absent_resources: &[PathBuf],
    modify_snapshot: Option<&crate::ModifySnapshot>,
    before: Option<&system::Registration>,
    after: Option<&system::Registration>,
) -> Result<RecoveryRecord> {
    let session_path = request.session_dir.join("session.json");
    let (session_sha256, product_lock_sha256) = if session_path.try_exists()? {
        let bytes = read(&session_path)?;
        let record: SessionRecord = serde_json::from_slice(&bytes)?;
        (
            Some(hash_bytes(&bytes)),
            Some(digest(&record.product_lock)?),
        )
    } else {
        (None, None)
    };
    let plan_path = request.session_dir.join("install-plan.json");
    let plan_sha256 = if plan_path.try_exists()? {
        Some(digest(&plan_path)?)
    } else {
        None
    };
    let mut directories = BTreeSet::new();
    for path in stage
        .iter()
        .map(|v| v.resource.path.clone())
        .chain(Some(request.plan.install_dir.join(MARKER)))
    {
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|v| inside(v, &request.plan.install_dir))
        {
            avelin_core::reject_reparse(parent)?;
            if !parent.try_exists()? {
                directories.insert(parent.to_path_buf());
            }
        }
    }
    let original_manifest = if matches!(
        request.plan.operation,
        Operation::Upgrade | Operation::Modify
    ) {
        Some(serde_json::from_slice(&read(
            &request.session_dir.join("previous-manifest.json"),
        )?)?)
    } else {
        None
    };
    Ok(RecoveryRecord {
        schema_version: if request.plan.schema_version >= 2 {
            3
        } else {
            2
        },
        commit_protocol: "durable_commit_seal_v1".into(),
        plan: request.plan.clone(),
        receipt: request.receipt.clone(),
        original_manifest,
        session_sha256,
        plan_sha256,
        product_lock_sha256,
        stage: stage.to_vec(),
        backup: backup.to_vec(),
        preserved: preserved.to_vec(),
        absent_directories: directories.into_iter().collect(),
        absent_resources: absent_resources.to_vec(),
        modify_snapshot: modify_snapshot.cloned(),
        registration: system::registration_expected(before),
        next_registration: system::registration_expected(after),
    })
}
// The GUI dependency graph can enable serde_json/preserve_order even when
// the separately built worker uses sorted keys. Write a stable field order,
// and accept only the two exact byte sequences previously produced by v1/v2.
struct Seal {
    ordered: Vec<u8>,
    sorted: Vec<u8>,
}

impl Seal {
    fn encode(value: impl Serialize) -> Result<Self> {
        let ordered = serde_json::to_vec_pretty(&value)?;
        let fields: BTreeMap<String, serde_json::Value> = serde_json::from_slice(&ordered)?;
        Ok(Self {
            ordered,
            sorted: serde_json::to_vec_pretty(&fields)?,
        })
    }

    fn matches(&self, digest: &str) -> bool {
        hash_bytes(&self.ordered) == digest || hash_bytes(&self.sorted) == digest
    }

    fn check(&self, path: &Path) -> Result<()> {
        ensure!(
            self.matches(&digest(path)?),
            "invalid recovery seal: {}",
            path.display()
        );
        Ok(())
    }
}

pub(crate) fn marker_bytes(request: &EngineRequest<'_>, record_hash: &str) -> Result<Vec<u8>> {
    Ok(marker_for(
        request.plan,
        request.receipt,
        request.session_dir,
        record_hash,
    )?
    .ordered)
}
fn marker_for(
    plan: &InstallPlan,
    receipt: &Receipt,
    session: &Path,
    record_hash: &str,
) -> Result<Seal> {
    #[derive(Serialize)]
    struct Marker<'a> {
        schema_version: u32,
        engine: &'static str,
        task_id: &'a str,
        app_id: &'a str,
        operation: Operation,
        installation_id: &'a str,
        session_dir: &'a Path,
        recovery_sha256: &'a str,
        notice: &'static str,
    }
    Seal::encode(Marker {
        schema_version: 2,
        engine: "rust",
        task_id: &plan.task_id,
        app_id: &plan.app_id,
        operation: plan.operation,
        installation_id: &receipt.installation_id,
        session_dir: session,
        recovery_sha256: record_hash,
        notice: "Unfinished native transaction. Use recovery with the original package and retained session.",
    })
}

fn decision_seal(task: &str, hash: &str, decision: &str) -> Result<Seal> {
    #[derive(Serialize)]
    struct Decision<'a> {
        schema_version: u32,
        task_id: &'a str,
        recovery_sha256: &'a str,
        decision: &'a str,
    }
    Seal::encode(Decision {
        schema_version: 1,
        task_id: task,
        recovery_sha256: hash,
        decision,
    })
}
pub(crate) fn commit_bytes(task: &str, record_hash: &str) -> Result<Vec<u8>> {
    Ok(decision_seal(task, record_hash, "committed")?.ordered)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegistryStep {
    before: system::RegistrationSnapshot,
    after: system::RegistrationSnapshot,
    complete: bool,
}
pub(crate) fn registry_observer(
    session: &Path,
) -> Box<dyn FnMut(&system::RegistrationSnapshot, &system::RegistrationSnapshot, bool) -> Result<()>>
{
    let path = session.join("engine-registry.jsonl");
    Box::new(move |before, after, complete| {
        let mut bytes = serde_json::to_vec(&RegistryStep {
            before: before.clone(),
            after: after.clone(),
            complete,
        })?;
        bytes.push(b'\n');
        owned::append_durable_bytes(text(&path)?, &bytes)
    })
}

#[derive(Deserialize)]
struct JournalRow {
    schema_version: u32,
    task_id: String,
    event: String,
    path: PathBuf,
    sha256: String,
}

// A path alone does not authorize a mutation. Keep each intent paired with
// its exact digest, and only the first nonempty identity for each directory.
#[derive(Default)]
struct JournalEvidence {
    publish: BTreeSet<(WindowsPath, String)>,
    delete: BTreeSet<(WindowsPath, String)>,
    directories: BTreeMap<WindowsPath, String>,
}
impl JournalEvidence {
    fn index(&mut self, row: JournalRow) {
        match row.event.as_str() {
            "publish_intent" => {
                self.publish.insert((key(&row.path), row.sha256));
            }
            "delete_intent" => {
                self.delete.insert((key(&row.path), row.sha256));
            }
            "directory_created" if !row.sha256.is_empty() => {
                self.directories.entry(key(&row.path)).or_insert(row.sha256);
            }
            _ => {}
        }
    }
}

struct Loaded {
    record: RecoveryRecord,
    record_hash: String,
    marker_hash: Option<String>,
    session: SessionRecord,
    evidence: JournalEvidence,
    committed: bool,
    finished: bool,
}
fn validate_resources(record: &RecoveryRecord, manifest: &Manifest, session: &Path) -> Result<()> {
    let root = &record.plan.install_dir;
    let mut allowed = BTreeSet::new();
    record.receipt.validate_manifest(manifest)?;
    let previous = match record.plan.operation {
        Operation::Upgrade | Operation::Modify => {
            let bytes = read(&session.join("previous-receipt.json"))?;
            let receipt: Receipt = serde_json::from_slice(&bytes)?;
            let old = record
                .original_manifest
                .as_ref()
                .context("original manifest missing")?;
            receipt.validate_manifest(old)?;
            Some(receipt)
        }
        Operation::Repair => Some(serde_json::from_slice::<Receipt>(&read(
            &session.join("prior-receipt.json"),
        )?)?),
        Operation::Uninstall => Some(record.receipt.clone()),
        _ => None,
    };
    for file in record
        .receipt
        .files
        .iter()
        .chain(previous.as_ref().into_iter().flat_map(|r| &r.files))
    {
        allowed.insert(key(&root.join(&file.path)));
    }
    let next_files: BTreeMap<_, _> = record
        .receipt
        .files
        .iter()
        .map(|f| (key(&root.join(&f.path)), f))
        .collect();
    let previous_files: BTreeSet<_> = previous
        .as_ref()
        .into_iter()
        .flat_map(|r| &r.files)
        .map(|f| key(&root.join(&f.path)))
        .collect();
    for name in [
        RECEIPT_NAME,
        ".avelin/manifest.json",
        ".avelin/avelin-app.exe",
        "uninstall.exe",
    ] {
        allowed.insert(key(&root.join(name)));
    }
    for kind in [
        avelin_core::ShortcutKind::Desktop,
        avelin_core::ShortcutKind::StartMenu,
    ] {
        allowed.insert(key(&system::shortcut_path(
            manifest.install_scope,
            &manifest.app_id,
            kind,
        )?));
    }
    let check = |resource: &Resource| -> Result<WindowsPath> {
        let name = key(&resource.path);
        ensure!(
            allowed.contains(&name),
            "recovery destination is outside package ownership"
        );
        avelin_core::reject_reparse(&resource.path)?;
        ensure!(
            resource.sha256.len() == 64 && resource.sha256.bytes().all(|v| v.is_ascii_hexdigit()),
            "invalid recovery resource digest"
        );
        Ok(name)
    };
    let receipt_key = key(&root.join(RECEIPT_NAME));
    let staging_dir = session.join("staging");
    let mut stages = BTreeSet::new();
    for item in &record.stage {
        let name = check(&item.resource)?;
        if let Some(file) = next_files.get(&name) {
            ensure!(
                item.resource.sha256 == file.sha256 && item.resource.size == file.size,
                "staged component resource differs from selected manifest baseline"
            );
            ensure!(
                record.plan.operation != Operation::Modify || !previous_files.contains(&name),
                "component change attempted to rewrite an unchanged resource"
            );
        } else {
            ensure!(
                !previous_files.contains(&name),
                "retired component was staged for deployment"
            );
            ensure!(
                record.plan.operation != Operation::Modify || name == receipt_key,
                "component change recovery cannot replace internal resources or shortcuts"
            );
        }
        let is_receipt = name == receipt_key;
        ensure!(
            stages.insert(name) && item.source.parent() == Some(staging_dir.as_path()),
            "invalid or duplicate staged resource"
        );
        confirm(&item.source, &item.resource.sha256)?;
        ensure!(
            fs::metadata(&item.source)?.len() == item.resource.size,
            "staging size mismatch"
        );
        if is_receipt {
            let staged: Receipt = serde_json::from_slice(&read(&item.source)?)?;
            staged.validate_manifest(manifest)?;
            let mut expected = record.receipt.clone();
            expected.uninstaller_sha256 = staged.uninstaller_sha256.clone();
            expected.shortcuts = staged.shortcuts.clone();
            ensure!(
                serde_json::to_value(&staged)? == serde_json::to_value(&expected)?,
                "recovery receipt publication differs from frozen component intent"
            );
            let worker_key = key(&root.join("uninstall.exe"));
            let worker_hash = record
                .stage
                .iter()
                .find(|v| key(&v.resource.path) == worker_key)
                .map(|v| v.resource.sha256.as_str())
                .or_else(|| {
                    previous
                        .as_ref()
                        .and_then(|r| r.uninstaller_sha256.as_deref())
                });
            ensure!(
                staged.uninstaller_sha256.as_deref() == worker_hash && worker_hash.is_some(),
                "recovery receipt worker digest differs from maintenance resources"
            );
            let mut kinds = BTreeSet::new();
            for shortcut in &staged.shortcuts {
                ensure!(
                    kinds.insert(shortcut.kind)
                        && key(Path::new(&shortcut.path))
                            == key(&system::shortcut_path(
                                manifest.install_scope,
                                &manifest.app_id,
                                shortcut.kind
                            )?)
                        && key(Path::new(&shortcut.target)) == key(&root.join(&manifest.entry)),
                    "recovery receipt shortcut ownership differs"
                );
                let resource = record
                    .stage
                    .iter()
                    .map(|s| &s.resource)
                    .chain(record.preserved.iter())
                    .find(|r| key(&r.path) == key(Path::new(&shortcut.path)));
                ensure!(
                    resource.is_some_and(|r| r.sha256 == shortcut.sha256)
                        || (record.plan.operation == Operation::Repair
                            && previous
                                .as_ref()
                                .is_some_and(|r| r.shortcuts.contains(shortcut))),
                    "recovery receipt shortcut digest differs from staged or preserved resources"
                );
            }
            ensure!(
                kinds.contains(&avelin_core::ShortcutKind::Desktop) == record.plan.desktop_shortcut
                    && kinds.contains(&avelin_core::ShortcutKind::StartMenu)
                        == record.plan.start_menu_shortcut,
                "recovery receipt shortcut choices differ from plan"
            );
        }
    }
    let backup_dir = session.join("backup");
    let mut backups = BTreeSet::new();
    for (index, item) in record.backup.iter().enumerate() {
        let name = check(&item.resource)?;
        ensure!(
            backups.insert(name) && item.source == backup_dir.join(format!("old-{index}.bin")),
            "invalid or duplicate backup resource"
        );
        confirm(&item.source, &item.resource.sha256)?;
        ensure!(
            fs::metadata(&item.source)?.len() == item.resource.size,
            "backup size mismatch"
        );
    }
    let mut preserved = BTreeMap::new();
    for item in &record.preserved {
        let name = check(item)?;
        ensure!(
            !stages.contains(&name)
                && !backups.contains(&name)
                && preserved.insert(name, item).is_none(),
            "preserved resource overlaps mutation"
        );
        confirm(&item.path, &item.sha256)?;
    }
    if matches!(
        record.plan.operation,
        Operation::Install | Operation::Upgrade | Operation::Modify
    ) {
        // Full upgrades (including legacy records) stage every selected file.
        // An incremental upgrade may instead bind an untouched copy to both
        // manifests, the original and selected receipts, and its live bytes.
        let runtime = key(&root.join(".avelin/avelin-app.exe"));
        let upgrading = record.plan.operation == Operation::Upgrade;
        let eligible = if upgrading {
            reuse_candidates(
                &record.plan,
                record
                    .original_manifest
                    .as_ref()
                    .context("original manifest missing")?,
                manifest,
            )?
        } else {
            BTreeMap::new()
        };
        for name in next_files.keys().chain(upgrading.then_some(&runtime)) {
            if stages.contains(name)
                || (record.plan.operation == Operation::Modify && previous_files.contains(name))
            {
                continue;
            }
            let reuse = eligible.get(name).zip(preserved.get(name));
            ensure!(
                reuse.is_some_and(|((hash, size), item)| {
                    item.sha256 == *hash && size.is_none_or(|value| value == item.size)
                }),
                "recovery omits a selected component deployment or has invalid reuse evidence"
            );
        }
    }
    let mut absent = BTreeSet::new();
    for path in &record.absent_resources {
        let name = key(path);
        ensure!(
            record.plan.operation == Operation::Modify
                && allowed.contains(&name)
                && !stages.contains(&name)
                && !backups.contains(&name)
                && !preserved.contains_key(&name)
                && absent.insert(name),
            "invalid missing component state"
        );
        avelin_core::reject_reparse(path)?;
        ensure!(
            !path.try_exists()?,
            "missing component resource appeared during recovery"
        );
    }
    for dir in &record.absent_directories {
        ensure!(inside(dir, root), "directory evidence escapes installation");
        avelin_core::reject_reparse(dir)?;
    }
    Ok(())
}
fn dead(identity: &avelin_core::session::ProcessIdentity) -> Result<()> {
    ensure!(
        running_process(identity.pid)?.as_ref() != Some(identity),
        "original task process is still running"
    );
    Ok(())
}
fn load(request: &RecoveryRequest<'_>) -> Result<Loaded> {
    ensure!(
        current_user_sid()? == request.user_sid,
        "recovery requested for another Windows user"
    );
    request.manifest.validate()?;
    avelin_core::install_root(request.target)?;
    avelin_core::scope::require_elevation(request.manifest.install_scope)?;
    avelin_core::scope::validate_target(request.manifest.install_scope, request.target)?;
    avelin_core::scope::validate_session(request.manifest.install_scope, request.session)?;
    ensure!(
        request.session.is_absolute()
            && !inside(request.session, request.target)
            && !inside(request.target, request.session),
        "recovery session and installation overlap"
    );
    avelin_core::reject_reparse(request.session)?;
    let bytes = read(&request.session.join("engine-recovery.json"))?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        value["schema_version"] == 2 || value["schema_version"] == 3,
        "legacy recovery evidence is insufficient; keep it for manual inspection"
    );
    let record: RecoveryRecord = serde_json::from_slice(&bytes)?;
    let record_hash = hash_bytes(&bytes);
    ensure!(
        matches!(record.schema_version, 2 | 3)
            && record.commit_protocol == "durable_commit_seal_v1",
        "unsupported recovery protocol"
    );
    ensure!(
        record.schema_version != 2
            || (record.plan.schema_version == 1
                && record.modify_snapshot.is_none()
                && record.absent_resources.is_empty()),
        "legacy recovery cannot carry component transaction state"
    );
    record.plan.validate(request.manifest)?;
    record.receipt.validate_manifest(request.manifest)?;
    ensure!(
        record.receipt.files
            == avelin_core::resolve_selection(request.manifest, &record.plan.selected_components)?
                .files,
        "recovery receipt differs from the frozen component selection"
    );
    ensure!(
        record.plan.install_scope == request.manifest.install_scope
            && key(&record.plan.install_dir) == key(request.target)
            && !matches!(record.plan.operation, Operation::Recover),
        "recovery identity mismatch"
    );
    ensure!(
        record.receipt.app_id == request.manifest.app_id
            && record.receipt.app_version == request.manifest.app_version
            && record.receipt.manifest_sha256 == record.plan.manifest_sha256
            && record.receipt.install_scope == record.plan.install_scope
            && key(Path::new(&record.receipt.install_dir)) == key(request.target),
        "recovery receipt identity mismatch"
    );
    avelin_core::scope::validate_owned_installation(
        request.manifest.install_scope,
        request.target,
        &record.plan.user_sid,
        request.user_sid,
    )?;
    avelin_core::scope::validate_owned_installation(
        request.manifest.install_scope,
        request.target,
        &record.receipt.user_sid,
        request.user_sid,
    )?;
    for id in [
        &record.receipt.installation_id,
        &record.receipt.task_id,
        &record.receipt.commit_id,
    ] {
        avelin_core::safe_id(id)?;
    }
    ensure!(
        record.plan.operation == Operation::Uninstall
            || record.receipt.task_id == record.plan.task_id,
        "recovery receipt belongs to another task"
    );
    ensure!(
        if record.plan.operation == Operation::Uninstall {
            record.next_registration == system::registration_expected(None)
        } else {
            system::snapshot_matches_product(
                &record.next_registration,
                request.manifest,
                request.target,
            )
        },
        "recovery registration target differs from package"
    );
    let expected_before = match record.plan.operation {
        Operation::Install => record.registration == system::registration_expected(None),
        Operation::Upgrade => {
            let previous = read(&request.session.join("previous-receipt.json"))?;
            let receipt: Receipt = serde_json::from_slice(&previous)?;
            let old = record
                .original_manifest
                .as_ref()
                .context("previous manifest missing")?;
            record.plan.validate_upgrade(
                request.manifest,
                old,
                &receipt,
                &hash_bytes(&previous),
            )?;
            ensure!(
                record.receipt.installation_id == receipt.installation_id
                    && record.receipt.previous_commit_id.as_deref()
                        == Some(receipt.commit_id.as_str()),
                "recovery upgrade receipt lost previous installation identity"
            );
            system::snapshot_matches_product(&record.registration, old, request.target)
        }
        Operation::Modify => {
            let previous = read(&request.session.join("previous-receipt.json"))?;
            let receipt: Receipt = serde_json::from_slice(&previous)?;
            record
                .plan
                .validate_modify(request.manifest, &receipt, &hash_bytes(&previous))?;
            ensure!(
                record.receipt.installation_id == receipt.installation_id
                    && record.receipt.previous_commit_id.as_deref()
                        == Some(receipt.commit_id.as_str()),
                "component recovery lost previous installation identity"
            );
            let snapshot = crate::modify::load_snapshot(&record.plan, &receipt, request.session)?;
            ensure!(
                record.modify_snapshot.as_ref() == Some(&snapshot),
                "component recovery snapshot differs from frozen plan"
            );
            let (removed, preserved, absent) =
                crate::modify::classify(&snapshot, &receipt, &record.receipt, request.target)?;
            ensure!(
                record.absent_resources == absent,
                "component recovery missing-state snapshot changed"
            );
            let backups: BTreeMap<_, _> = record
                .backup
                .iter()
                .map(|b| (key(&b.resource.path), &b.resource))
                .collect();
            for item in removed {
                ensure!(
                    backups
                        .get(&key(&item.path))
                        .is_some_and(|b| b.sha256 == item.sha256 && b.size == item.size),
                    "component recovery removed-file backup missing"
                );
            }
            let untouched: BTreeMap<_, _> =
                record.preserved.iter().map(|p| (key(&p.path), p)).collect();
            for item in preserved {
                ensure!(
                    untouched
                        .get(&key(&item.path))
                        .is_some_and(|p| p.sha256 == item.sha256 && p.size == item.size),
                    "component recovery untouched-file snapshot missing"
                );
            }
            ensure!(
                backups
                    .get(&key(&request.target.join(RECEIPT_NAME)))
                    .is_some_and(|b| b.sha256 == hash_bytes(&previous)),
                "component recovery original receipt backup missing"
            );
            system::snapshot_matches_product(&record.registration, request.manifest, request.target)
        }
        Operation::Repair => {
            let previous = read(&request.session.join("prior-receipt.json"))?;
            let receipt: Receipt = serde_json::from_slice(&previous)?;
            crate::transaction::validate_repair_candidate(&receipt, &record.receipt, &record.plan)?;
            ensure!(
                record.backup.iter().any(|v| key(&v.resource.path)
                    == key(&request.target.join(RECEIPT_NAME))
                    && v.resource.sha256 == hash_bytes(&previous)),
                "repair recovery lacks its original receipt backup"
            );
            system::snapshot_matches_product(&record.registration, request.manifest, request.target)
                || record.registration == system::registration_expected(None)
        }
        _ => {
            system::snapshot_matches_product(&record.registration, request.manifest, request.target)
        }
    };
    ensure!(
        expected_before,
        "recovery registration source differs from original ownership"
    );
    if matches!(record.plan.operation, Operation::Modify | Operation::Repair)
        && record.registration != system::registration_expected(None)
    {
        ensure!(
            record.registration == record.next_registration,
            "maintenance recovery must retain the original registration shape"
        );
    }
    confirm(
        &request.session.join("install-plan.json"),
        record
            .plan_sha256
            .as_deref()
            .context("missing persistent plan identity")?,
    )?;
    let original_plan: InstallPlan =
        serde_json::from_slice(&read(&request.session.join("install-plan.json"))?)?;
    ensure!(original_plan == record.plan, "recovery plan changed");
    let session_bytes = read(&request.session.join("session.json"))?;
    ensure!(
        Some(hash_bytes(&session_bytes)).as_ref() == record.session_sha256.as_ref(),
        "session identity changed"
    );
    let session: SessionRecord = serde_json::from_slice(&session_bytes)?;
    ensure!(
        session.schema_version == 1
            && session.install_scope == record.plan.install_scope
            && session.task_id == record.plan.task_id
            && session.app_id == record.plan.app_id
            && session.operation == record.plan.operation.as_str()
            && session.manifest_sha256 == record.plan.manifest_sha256
            && key(&session.install_dir) == key(request.target),
        "original session does not match transaction"
    );
    dead(&session.backend)?;
    dead(&session.coordinator)?;
    let expected_lock = avelin_core::scope::product_lock_path(
        request.manifest.install_scope,
        &request.manifest.app_id,
        &record.plan.user_sid,
    )?;
    ensure!(
        key(&session.product_lock) == key(&expected_lock),
        "retained lock path is outside this installation scope"
    );
    if session.product_lock.try_exists()? {
        confirm(
            &session.product_lock,
            record
                .product_lock_sha256
                .as_deref()
                .context("missing retained lock evidence")?,
        )?;
        let pid = String::from_utf8(read(&session.product_lock)?)?
            .lines()
            .next()
            .context("retained lock owner is missing")?
            .trim()
            .parse::<u32>()?;
        ensure!(
            pid == session.coordinator.pid,
            "retained lock owner differs from original task"
        );
    }
    validate_resources(&record, request.manifest, request.session)?;
    let journal = request
        .session
        .join(if record.plan.operation == Operation::Upgrade {
            "upgrade-journal.jsonl"
        } else {
            "engine-journal.jsonl"
        });
    let bytes = read(&journal)?;
    ensure!(
        bytes.ends_with(b"\n"),
        "transaction journal has an incomplete record; preserve evidence"
    );
    let marker = request.target.join(MARKER);
    let seal = marker_for(&record.plan, &record.receipt, request.session, &record_hash)?;
    let mut marker_hash = None;
    let mut evidence = JournalEvidence::default();
    let mut started = false;
    let mut saw_commit = false;
    for line in bytes.split(|v| *v == b'\n').filter(|v| !v.is_empty()) {
        let row: JournalRow = serde_json::from_slice(line)?;
        ensure!(
            row.schema_version == 1 && row.task_id == record.plan.task_id,
            "journal task identity mismatch"
        );
        ensure!(
            started || row.event == "begin",
            "transaction begin evidence missing"
        );
        started = true;
        if matches!(row.event.as_str(), "marker_intent" | "marker_created") {
            ensure!(
                key(&row.path) == key(&marker)
                    && seal.matches(&row.sha256)
                    && marker_hash
                        .as_ref()
                        .is_none_or(|previous| previous == &row.sha256),
                "recovery descriptor differs from original durable marker intent"
            );
            marker_hash = Some(row.sha256.clone());
        }
        saw_commit |= row.event == "committed";
        evidence.index(row);
    }
    ensure!(started, "transaction begin evidence missing");
    let committed_path = request.session.join("engine-commit.json");
    let committed = committed_path.try_exists()?;
    if committed {
        decision_seal(&record.plan.task_id, &record_hash, "committed")?.check(&committed_path)?;
    }
    ensure!(
        committed || !saw_commit,
        "commit seal disappeared; preserve evidence"
    );
    if marker.try_exists()? {
        confirm(
            &marker,
            marker_hash.as_deref().context("missing marker intent")?,
        )?;
    }
    let done = request.session.join("recovery-complete.json");
    let finished = done.try_exists()?;
    if finished {
        completion_seal(&record.plan.task_id, &record_hash, committed)?.check(&done)?;
    }
    let loaded = Loaded {
        record,
        record_hash,
        marker_hash,
        session,
        evidence,
        committed,
        finished,
    };
    check_disk(&loaded)?;
    Ok(loaded)
}
fn registry_current_allowed(
    loaded: &Loaded,
    session: &Path,
) -> Result<system::RegistrationSnapshot> {
    let current = system::registration_snapshot(
        loaded.record.plan.install_scope,
        &loaded.record.plan.app_id,
    )?;
    if loaded.committed {
        ensure!(
            current == loaded.record.next_registration,
            "committed registration changed"
        );
        return Ok(current);
    }
    let mut allowed = vec![loaded.record.registration.clone()];
    let path = session.join("engine-registry.jsonl");
    if path.try_exists()? {
        let bytes = read(&path)?;
        ensure!(
            bytes.ends_with(b"\n"),
            "partial registry evidence; preserve registration"
        );
        let mut pending: Option<RegistryStep> = None;
        for line in bytes.split(|v| *v == b'\n').filter(|v| !v.is_empty()) {
            let step: RegistryStep = serde_json::from_slice(line)?;
            validate_registry_step(
                &step,
                &loaded.record.registration,
                &loaded.record.next_registration,
            )?;
            if step.complete {
                ensure!(
                    pending
                        .as_ref()
                        .is_some_and(|v| v.before == step.before && v.after == step.after),
                    "registry completion has no matching durable intent"
                );
                allowed = vec![step.after];
                pending = None;
            } else {
                ensure!(
                    allowed.contains(&step.before),
                    "registry evidence is not linked to an owned prior state"
                );
                allowed = vec![step.before.clone(), step.after.clone()];
                pending = Some(step);
            }
        }
    }
    ensure!(
        allowed.contains(&current),
        "registration changed outside the interrupted transaction"
    );
    Ok(current)
}
fn validate_registry_step(
    step: &RegistryStep,
    before: &system::RegistrationSnapshot,
    after: &system::RegistrationSnapshot,
) -> Result<()> {
    for snapshot in [&step.before, &step.after] {
        if let Some(values) = &snapshot.values {
            for (name, value) in values {
                ensure!(
                    before.values.as_ref().and_then(|v| v.get(name)) == Some(value)
                        || after.values.as_ref().and_then(|v| v.get(name)) == Some(value),
                    "registry evidence contains an unrelated field or value"
                );
            }
        }
    }
    match (&step.before.values, &step.after.values) {
        (None, Some(values)) => ensure!(
            values.is_empty(),
            "registry creation must begin with an empty key"
        ),
        (Some(_), None) => {} // An owned key is deleted as one Windows operation.
        (Some(left), Some(right)) => {
            let names: BTreeSet<_> = left.keys().chain(right.keys()).collect();
            ensure!(
                names
                    .into_iter()
                    .filter(|name| left.get(*name) != right.get(*name))
                    .count()
                    == 1,
                "registry evidence must describe exactly one value mutation"
            );
        }
        _ => anyhow::bail!("registry evidence has no mutation"),
    }
    Ok(())
}
fn check_disk(loaded: &Loaded) -> Result<()> {
    let record = &loaded.record;
    let old: BTreeMap<_, _> = record
        .backup
        .iter()
        .map(|v| (key(&v.resource.path), &v.resource))
        .collect();
    let new: BTreeMap<_, _> = record
        .stage
        .iter()
        .map(|v| (key(&v.resource.path), &v.resource))
        .collect();
    for item in &record.stage {
        let path = &item.resource.path;
        if loaded.committed {
            confirm(path, &item.resource.sha256)?;
            continue;
        }
        if path.try_exists()? {
            let hash = digest(path)?;
            let before = old.get(&key(path));
            ensure!(
                before.is_some_and(|v| v.sha256 == hash)
                    || (hash == item.resource.sha256
                        && loaded.evidence.publish.contains(&(key(path), hash))),
                "resource was modified after interruption; preserve it: {}",
                path.display()
            );
        } else if let Some(before) = old.get(&key(path)) {
            ensure!(
                loaded
                    .evidence
                    .delete
                    .contains(&(key(path), before.sha256.clone())),
                "owned original disappeared without a recorded mutation"
            );
        }
    }
    for item in &record.backup {
        if loaded.committed {
            if !new.contains_key(&key(&item.resource.path)) {
                ensure!(
                    !item.resource.path.try_exists()?,
                    "committed retired resource reappeared"
                );
            }
        } else if item.resource.path.try_exists()? {
            let hash = digest(&item.resource.path)?;
            ensure!(
                hash == item.resource.sha256
                    || new
                        .get(&key(&item.resource.path))
                        .is_some_and(|v| v.sha256 == hash
                            && loaded.evidence.publish.contains(&(key(&v.path), hash))),
                "original resource conflicts with recovery"
            );
        } else {
            ensure!(
                loaded
                    .evidence
                    .delete
                    .contains(&(key(&item.resource.path), item.resource.sha256.clone())),
                "original resource vanished without mutation intent"
            );
        }
    }
    confirm_untouched(record)?;
    Ok(())
}
fn confirm_untouched(record: &RecoveryRecord) -> Result<()> {
    for item in &record.preserved {
        confirm(&item.path, &item.sha256)?;
        ensure!(
            fs::metadata(&item.path)?.len() == item.size,
            "preserved resource size changed"
        );
    }
    for path in &record.absent_resources {
        avelin_core::reject_reparse(path)?;
        ensure!(
            !path.try_exists()?,
            "missing component resource appeared during recovery"
        );
    }
    Ok(())
}
fn completion_seal(task: &str, hash: &str, committed: bool) -> Result<Seal> {
    decision_seal(
        task,
        hash,
        if committed {
            "confirm_committed"
        } else {
            "rollback"
        },
    )
}
fn report(loaded: &Loaded, apply: bool) -> RecoveryReport {
    RecoveryReport {
        schema_version: 1,
        original_task_id: loaded.record.plan.task_id.clone(),
        decision: if loaded.finished {
            "already_recovered"
        } else if loaded.committed {
            "confirm_committed"
        } else {
            "rollback"
        }
        .into(),
        applied: apply,
        verified: true,
        restored: if apply && !loaded.committed && !loaded.finished {
            loaded
                .record
                .backup
                .iter()
                .map(|v| v.resource.path.to_string_lossy().into_owned())
                .collect()
        } else {
            vec![]
        },
        preserved: loaded
            .record
            .preserved
            .iter()
            .map(|v| v.path.to_string_lossy().into_owned())
            .collect(),
    }
}
pub(crate) fn inspect(request: &RecoveryRequest<'_>) -> Result<RecoveryReport> {
    let _lock = ProductLock::acquire(
        request.manifest.install_scope,
        &request.manifest.app_id,
        request.user_sid,
    )?;
    let loaded = load(request)?;
    registry_current_allowed(&loaded, request.session)?;
    Ok(report(&loaded, false))
}
pub(crate) fn recover(
    request: RecoveryRequest<'_>,
    observer: &mut impl EngineObserver,
    pause: Option<(&Path, &str, &str)>,
) -> Result<RecoveryReport> {
    let _lock = ProductLock::acquire(
        request.manifest.install_scope,
        &request.manifest.app_id,
        request.user_sid,
    )?;
    let loaded = load(&request)?;
    let current_registry = registry_current_allowed(&loaded, request.session)?;
    if !request.apply {
        return Ok(report(&loaded, false));
    }
    ensure!(
        !observer.checkpoint()?,
        "recovery cancelled before mutation"
    );
    let mut changed = false;
    let mut checkpoint = || -> Result<()> {
        ensure!(
            !observer.checkpoint()?,
            "recovery interrupted; repeat recovery with the same evidence"
        );
        if !changed {
            changed = true;
            if let Some((session, task, "recovery-after-first-mutation")) = pause {
                owned::write_new_bytes(
                    text(&session.join("engine-pause.json"))?,
                    &serde_json::to_vec_pretty(
                        &serde_json::json!({"schema_version":1,"task_id":task,"original_task_id":loaded.record.plan.task_id,"point":"recovery-after-first-mutation","backend_pid":std::process::id()}),
                    )?,
                )?;
                let until = std::time::Instant::now();
                while until.elapsed() < std::time::Duration::from_secs(30) {
                    ensure!(
                        !observer.checkpoint()?,
                        "recovery interrupted during acceptance checkpoint"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
        Ok(())
    };
    if !loaded.committed {
        let old: BTreeMap<_, _> = loaded
            .record
            .backup
            .iter()
            .map(|v| (key(&v.resource.path), v))
            .collect();
        for item in loaded.record.stage.iter().rev() {
            if item.resource.path.try_exists()? {
                let actual = digest(&item.resource.path)?;
                if old
                    .get(&key(&item.resource.path))
                    .is_some_and(|v| v.resource.sha256 == actual)
                {
                    continue;
                }
                ensure!(
                    actual == item.resource.sha256,
                    "new resource changed during recovery"
                );
                ensure!(
                    owned::delete(text(&item.resource.path)?, &actual)? == "deleted",
                    "new resource changed during deletion"
                );
                checkpoint()?;
            }
        }
        for item in loaded.record.backup.iter().rev() {
            if item.resource.path.try_exists()? {
                confirm(&item.resource.path, &item.resource.sha256)?;
            } else {
                owned::publish_managed(
                    loaded.record.plan.install_scope,
                    text(&item.source)?,
                    text(&item.resource.path)?,
                    &item.resource.sha256,
                )?;
                checkpoint()?;
            }
        }
        system::restore_registration_snapshot(
            loaded.record.plan.install_scope,
            &loaded.record.plan.app_id,
            &current_registry,
            &loaded.record.registration,
            Some(registry_observer(request.session)),
        )?;
        for item in &loaded.record.backup {
            confirm(&item.resource.path, &item.resource.sha256)?;
        }
        for item in &loaded.record.stage {
            if !old.contains_key(&key(&item.resource.path)) {
                ensure!(
                    !item.resource.path.try_exists()?,
                    "new resource remains after recovery"
                );
            }
        }
    }
    confirm_untouched(&loaded.record)?;
    let expected = if loaded.committed {
        &loaded.record.next_registration
    } else {
        &loaded.record.registration
    };
    ensure!(
        system::registration_snapshot(
            loaded.record.plan.install_scope,
            &loaded.record.plan.app_id
        )? == *expected,
        "registration recovery verification failed"
    );
    let done = request.session.join("recovery-complete.json");
    if !done.try_exists()? {
        owned::write_new_bytes(
            text(&done)?,
            &completion_seal(
                &loaded.record.plan.task_id,
                &loaded.record_hash,
                loaded.committed,
            )?
            .ordered,
        )?;
    }
    let marker = request.target.join(MARKER);
    if marker.try_exists()? {
        ensure!(
            owned::delete(
                text(&marker)?,
                loaded
                    .marker_hash
                    .as_deref()
                    .context("missing marker intent")?
            )? == "deleted",
            "transaction marker changed"
        );
    }
    if !loaded.committed {
        let mut dirs = loaded.record.absent_directories.clone();
        dirs.sort_by_key(|v| std::cmp::Reverse(v.components().count()));
        for path in dirs {
            if let Some(identity) = loaded.evidence.directories.get(&key(&path)) {
                let _ = owned::remove_empty_directory_owned(text(&path)?, identity);
            }
        }
    }
    if loaded.session.product_lock.try_exists()? {
        ensure!(
            owned::delete(
                text(&loaded.session.product_lock)?,
                loaded
                    .record
                    .product_lock_sha256
                    .as_deref()
                    .context("retained lock identity missing")?
            )? == "deleted",
            "retained product lock changed"
        );
    }
    observer.progress("finalizing", 1, 1)?;
    Ok(report(&loaded, true))
}
pub(crate) fn execute(
    request: EngineRequest<'_>,
    observer: &mut impl EngineObserver,
) -> Result<EngineOutcome> {
    let recovery = RecoveryRequest {
        manifest: request.manifest,
        target: &request.plan.install_dir,
        session: request
            .recovery_session
            .context("recovery session is required")?,
        user_sid: &request.plan.user_sid,
        apply: request.recovery_apply,
    };
    // Preflight errors imply no recovery mutation. Errors after apply starts are
    // conservatively Unknown, so the original evidence remains actionable.
    inspect(&recovery)?;
    let result = recover(
        recovery,
        observer,
        request
            .pause_point
            .map(|v| (request.session_dir, request.plan.task_id.as_str(), v)),
    );
    match result {
        Ok(report) => {
            if let Err(error) = owned::write_new_bytes(
                text(&request.session_dir.join("recovery-report.json"))?,
                &serde_json::to_vec_pretty(&report)?,
            ) {
                return Ok(EngineOutcome {
                    exit_code: if report.applied { 4 } else { 3 },
                    detail: format!("Recovery report could not be persisted: {error:#}"),
                });
            }
            Ok(EngineOutcome {
                exit_code: 0,
                detail: format!(
                    "Recovery {}: {}",
                    if report.applied {
                        "completed"
                    } else {
                        "checked"
                    },
                    report.decision
                ),
            })
        }
        Err(error) => Ok(EngineOutcome {
            exit_code: if request.recovery_apply { 4 } else { 3 },
            detail: format!("{error:#}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_seals_accept_only_exact_legacy_encodings() -> Result<()> {
        let seal = decision_seal("task", "digest", "committed")?;
        let ordered = "{\n  \"schema_version\": 1,\n  \"task_id\": \"task\",\n  \"recovery_sha256\": \"digest\",\n  \"decision\": \"committed\"\n}";
        let sorted = "{\n  \"decision\": \"committed\",\n  \"recovery_sha256\": \"digest\",\n  \"schema_version\": 1,\n  \"task_id\": \"task\"\n}";
        assert_eq!(seal.ordered, ordered.as_bytes());
        for bytes in [ordered.as_bytes(), sorted.as_bytes()] {
            assert!(seal.matches(&hash_bytes(bytes)));
        }
        assert!(!seal.matches(&hash_bytes(format!("{sorted}\n").as_bytes())));
        assert!(!seal.matches(&hash_bytes(
            &completion_seal("task", "digest", false)?.ordered
        )));
        Ok(())
    }
    #[test]
    fn evidence_keeps_intent_digest_and_first_directory_identity_bound_to_path() {
        let mut evidence = JournalEvidence::default();
        let row = |event: &str, hash: &str| JournalRow {
            schema_version: 1,
            task_id: "task".into(),
            event: event.into(),
            path: PathBuf::from(r"C:\Apps\Straße"),
            sha256: hash.into(),
        };
        for (event, hash) in [
            ("publish_intent", "incoming"),
            ("publish_intent", "other"),
            ("delete_intent", "original"),
            ("deleted", "unrelated"),
            ("directory_created", ""),
            ("directory_created", "first"),
            ("directory_created", "second"),
        ] {
            evidence.index(row(event, hash));
        }
        let name = key(Path::new("c:/apps/straße"));
        assert!(
            evidence
                .publish
                .contains(&(name.clone(), "incoming".into()))
        );
        assert!(evidence.publish.contains(&(name.clone(), "other".into())));
        assert!(
            !evidence
                .publish
                .contains(&(name.clone(), "original".into()))
        );
        assert!(evidence.delete.contains(&(name.clone(), "original".into())));
        assert!(
            !evidence
                .delete
                .contains(&(name.clone(), "unrelated".into()))
        );
        assert_eq!(evidence.directories[&name], "first");
        assert!(
            !evidence
                .delete
                .contains(&(key(Path::new("c:/apps/strasse")), "original".into()))
        );
    }

    #[test]
    fn product_mutex_excludes_another_transaction_and_releases_with_its_owner() {
        let id = format!("org.avelin.mutex-test.{}", uuid::Uuid::new_v4().simple());
        let sid = current_user_sid().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let (peer_id, peer_sid) = (id.clone(), sid.clone());
        let peer = std::thread::spawn(move || {
            let _guard =
                ProductLock::acquire(InstallScope::CurrentUser, &peer_id, &peer_sid).unwrap();
            ready_tx.send(()).unwrap();
            stop_rx.recv().unwrap();
        });
        ready_rx.recv().unwrap();
        assert!(ProductLock::acquire(InstallScope::CurrentUser, &id, &sid).is_err());
        stop_tx.send(()).unwrap();
        peer.join().unwrap();
        assert!(ProductLock::acquire(InstallScope::CurrentUser, &id, &sid).is_ok());
    }
}
