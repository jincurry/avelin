//! Hash names, node kinds, executable permissions, link targets and contents.
//! Never descend through links. Framework aliases must resolve in this bundle.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

fn field(hash: &mut Sha256, data: &[u8]) {
    hash.update((data.len() as u64).to_le_bytes());
    hash.update(data);
}

fn visit(
    base: &Path,
    path: &mut PathBuf,
    depth: usize,
    hash: &mut Sha256,
    size: &mut u64,
    partial: bool,
    scratch: &mut [u8],
) -> Result<()> {
    ensure!(depth <= 128, "bundle nesting exceeds limit");
    let meta = fs::symlink_metadata(&*path)?;
    let rel = path.strip_prefix(base)?;
    field(
        hash,
        rel.to_str().context("non-Unicode bundle path")?.as_bytes(),
    );
    if meta.is_symlink() {
        let target = fs::read_link(&*path)?;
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
        // DirEntry::file_name returns an owned string. Extract each name
        // once, release the directory handle, and keep the v1 OsStr order.
        let mut names = fs::read_dir(&*path)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        names.sort_unstable();
        for name in names {
            path.push(name);
            visit(base, path, depth + 1, hash, size, partial, scratch)?;
            path.pop();
        }
    } else {
        ensure!(meta.is_file(), "unsupported node: {}", rel.display());
        hash.update(b"F");
        *size = size
            .checked_add(meta.len())
            .context("application too large")?;
        hash.update(meta.len().to_le_bytes());
        field(
            hash,
            avelin_core::hash_file_with_buffer(path, scratch)?.as_bytes(),
        );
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
    // Only storage is reused. Every traversal still hashes every file from
    // disk, including the checks on either side of the transaction boundary.
    visit(
        &base,
        &mut base.clone(),
        0,
        &mut hash,
        &mut bytes,
        partial,
        &mut [0; 64 * 1024],
    )?;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn v1_digest_is_stable_across_nested_paths_and_read_boundaries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let app = tmp.path().join("Test.app");
        fs::create_dir_all(app.join("last/sub"))?;
        fs::create_dir(app.join("A"))?;
        fs::write(app.join("last/sub/content"), b"test")?;
        fs::write(app.join("b"), b"")?;
        fs::write(app.join("A/zeta"), b"3")?;
        fs::write(app.join("A/Z"), b"2")?;
        fs::write(app.join("A/B"), vec![b'x'; 65537])?;
        // The v1 format includes Unix modes and native path separators.
        #[cfg(unix)]
        {
            for name in ["", "A", "last", "last/sub"] {
                fs::set_permissions(app.join(name), fs::Permissions::from_mode(0o755))?;
            }
            for name in ["A/B", "A/Z", "A/zeta", "b", "last/sub/content"] {
                fs::set_permissions(app.join(name), fs::Permissions::from_mode(0o644))?;
            }
        }
        let digest = if cfg!(unix) {
            "f7d5136771b4b5af38e6c419ab1f7d42638450514c1f880c6fa8c6094b42e04c"
        } else {
            "e9d8b1a1b85d140f66d3c50db7dec523f81c146a855667439a6e4edfb3694552"
        };
        let original = tree_hash(&app)?;
        assert_eq!(original, (digest.to_owned(), 65543));
        assert_eq!(repair_snapshot(&app)?, original);
        fs::write(app.join("A/Z"), b"4")?;
        assert_ne!(tree_hash(&app)?, original);
        Ok(())
    }

    #[cfg(unix)]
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
