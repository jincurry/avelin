//! Hash names, node kinds, executable permissions, link targets and contents.
//! Never descend through links. Framework aliases must resolve in this bundle.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Component, Path},
};

fn field(hash: &mut Sha256, data: &[u8]) {
    hash.update((data.len() as u64).to_le_bytes());
    hash.update(data);
}

fn visit(
    base: &Path,
    path: &Path,
    depth: usize,
    hash: &mut Sha256,
    size: &mut u64,
    partial: bool,
) -> Result<()> {
    ensure!(depth <= 128, "bundle nesting exceeds limit");
    let meta = fs::symlink_metadata(path)?;
    let rel = path.strip_prefix(base)?;
    field(
        hash,
        rel.to_str().context("non-Unicode bundle path")?.as_bytes(),
    );
    if meta.is_symlink() {
        let target = fs::read_link(path)?;
        let mut level = depth - 1;
        for part in target.components() {
            match part {
                Component::CurDir => {}
                Component::Normal(_) => level += 1,
                Component::ParentDir if level > 0 => level -= 1,
                _ => anyhow::bail!("unsafe link in bundle: {}", rel.display()),
            }
        }
        match path.canonicalize() {
            Ok(resolved) => ensure!(resolved.starts_with(base), "link escapes the application"),
            // A removed file may leave an unchanged framework alias dangling.
            // This exception never applies to a package or newly installed app.
            Err(e) if partial && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        hash.update(b"L");
        field(
            hash,
            target
                .to_str()
                .context("non-Unicode link target")?
                .as_bytes(),
        );
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        ensure!(mode & 0o6000 == 0, "set-ID files are not supported");
        hash.update((mode & 0o777).to_le_bytes());
    }
    if meta.is_dir() {
        hash.update(b"D");
        let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            visit(base, &entry.path(), depth + 1, hash, size, partial)?;
        }
    } else {
        ensure!(meta.is_file(), "unsupported node: {}", rel.display());
        hash.update(b"F");
        *size = size
            .checked_add(meta.len())
            .context("application too large")?;
        hash.update(meta.len().to_le_bytes());
        field(hash, avelin_core::hash_file(path)?.as_bytes());
    }
    Ok(())
}

pub fn tree_hash(path: &Path) -> Result<(String, u64)> {
    hash_tree(path, false)
}

/// Only for incomplete pre-repair snapshots. The engine also compares every
/// remaining entry with the original package before accepting this digest.
pub(super) fn repair_snapshot(path: &Path) -> Result<(String, u64)> {
    hash_tree(path, true)
}

fn hash_tree(path: &Path, partial: bool) -> Result<(String, u64)> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "expected a real application directory"
    );
    let base = path.canonicalize()?;
    let mut hash = Sha256::new();
    hash.update(b"avelin-macos-tree-v1");
    let mut bytes = 0;
    visit(&base, &base, 0, &mut hash, &mut bytes, partial)?;
    Ok((format!("{:x}", hash.finalize()), bytes))
}

pub fn copy_bundle(source: &Path, destination: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(source)?.is_dir(),
        "expected real source directory"
    );
    // Only stage into a private directory. Never merge with an existing app.
    fs::create_dir(destination)?;
    #[cfg(target_os = "macos")]
    {
        let result = std::process::Command::new("/usr/bin/ditto")
            .args(["--rsrc", "--extattr"])
            .arg(std::path::absolute(source)?)
            .arg(std::path::absolute(destination)?)
            .status()?;
        ensure!(result.success(), "ditto failed copying application");
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Portable transaction fixtures only. The real CLI requires a Mac.
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let to = destination.join(entry.file_name());
            #[cfg(unix)]
            if entry.file_type()?.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(entry.path())?, to)?;
                continue;
            }
            if entry.file_type()?.is_dir() {
                copy_bundle(&entry.path(), &to)?;
            } else {
                ensure!(entry.file_type()?.is_file(), "unsupported fixture entry");
                fs::copy(entry.path(), to)?;
            }
        }
    }
    fs::set_permissions(destination, fs::metadata(source)?.permissions())?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    #[test]
    fn framework_aliases_are_bound_and_cannot_escape() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let app = tmp.path().join("Test.app");
        let versions = app.join("Framework/Versions");
        fs::create_dir_all(versions.join("A"))?;
        let exe = versions.join("A/Tool");
        fs::write(&exe, b"launch")?;
        symlink("A", versions.join("Current"))?;
        symlink("Versions/Current/Tool", app.join("Framework/Tool"))?;
        let original = tree_hash(&app)?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        assert_ne!(original, tree_hash(&app)?);
        symlink("../Test.app", app.join("outside"))?;
        assert!(tree_hash(&app).is_err());
        Ok(())
    }
}
