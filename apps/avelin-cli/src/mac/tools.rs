//! Only fixed macOS system tools are run, never the packaged executables.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let tool = command.get_program().to_string_lossy().into_owned();
    let output = command.output().with_context(|| format!("start {tool}"))?;
    ensure!(
        output.status.success(),
        "{tool} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

pub(super) struct Stage {
    pub path: PathBuf,
}

impl Stage {
    pub fn new(parent: &Path) -> Result<Self> {
        let path = parent.join(format!(".avelin-dmg-{}", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&path)?;
        Ok(Self { path })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            eprintln!(
                "failed to remove private staging {}: {error}",
                self.path.display()
            );
        }
    }
}

pub(super) fn require_slices(required: &[String], available: &[String], path: &Path) -> Result<()> {
    ensure!(!required.is_empty(), "empty architectures list");
    for (i, arch) in required.iter().enumerate() {
        ensure!(
            matches!(arch.as_str(), "arm64" | "x86_64") && !required[..i].contains(arch),
            "unsupported or duplicate architecture: {arch}"
        );
        ensure!(
            available.contains(arch),
            "{} has no {arch} slice",
            path.display()
        );
    }
    Ok(())
}

pub(super) fn executable_slices(path: &Path) -> Result<Vec<String>> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect executable {}", path.display()))?;
    ensure!(metadata.is_file(), "executable must be a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o111 != 0,
            "missing execute permission on {}",
            path.display()
        );
    }
    let output = run(Command::new("/usr/bin/lipo").arg("-archs").arg(path))?;
    let slices: Vec<String> = std::str::from_utf8(&output)?
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    require_slices(&slices, &slices, path)?;
    // lipo alone also accepts object files, archives and dynamic libraries.
    for arch in &slices {
        let header = run(Command::new("/usr/bin/otool")
            .args(["-arch", arch, "-hv"])
            .arg(path))?;
        ensure!(
            std::str::from_utf8(&header)?.lines().any(|line| {
                let mut fields = line.split_whitespace();
                fields.next() == Some("MH_MAGIC_64") && fields.any(|word| word == "EXECUTE")
            }),
            "expected a Mach-O executable for {arch}: {}",
            path.display()
        );
    }
    Ok(slices)
}

pub(super) struct BundleInfo {
    pub identifier: String,
    pub version: String,
    pub architectures: Vec<String>,
}

fn field(plist: &Path, key: &str) -> Result<String> {
    let bytes = run(Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-expect", "string", "-o", "-", "--"])
        .arg(plist))
    .with_context(|| format!("read {key} from {}", plist.display()))?;
    let raw = std::str::from_utf8(&bytes)?;
    let text = raw.strip_suffix('\n').unwrap_or(raw);
    ensure!(
        !text.trim().is_empty() && !text.contains(char::is_control),
        "invalid {key}"
    );
    Ok(text.to_owned())
}

pub(super) fn inspect_bundle(bundle: &Path) -> Result<BundleInfo> {
    ensure!(
        bundle.extension().is_some_and(|ext| ext == "app")
            && fs::symlink_metadata(bundle)?.is_dir(),
        "expected a real .app directory"
    );
    let contents = bundle.join("Contents");
    let plist = contents.join("Info.plist");
    let binaries = contents.join("MacOS");
    ensure!(
        fs::symlink_metadata(&contents)?.is_dir()
            && fs::symlink_metadata(&binaries)?.is_dir()
            && fs::symlink_metadata(&plist)?.is_file(),
        "invalid .app directory structure"
    );
    ensure!(
        field(&plist, "CFBundlePackageType")? == "APPL",
        "expected APPL bundle"
    );
    let identifier = field(&plist, "CFBundleIdentifier")?;
    let version = field(&plist, "CFBundleShortVersionString")?;
    field(&plist, "CFBundleVersion")?;
    let name = field(&plist, "CFBundleExecutable")?;
    ensure!(
        !name.contains(['/', '\\', ':']) && name != "." && name != "..",
        "CFBundleExecutable must name a file inside Contents/MacOS"
    );
    let architectures = executable_slices(&binaries.join(&name))?;
    Ok(BundleInfo {
        identifier,
        version,
        architectures,
    })
}

pub(super) fn write_plist(contents: &Path, app_id: &str, app_name: &str) -> Result<()> {
    // Serialize with plutil, so arbitrary display names aren't interpreted as XML.
    let input = serde_json::to_vec(&serde_json::json!({
        "CFBundleExecutable": "avelin-mac",
        "CFBundleIdentifier": format!("{app_id}.avelin-installer"),
        "CFBundleName": "Avelin Installer",
        "CFBundleDisplayName": format!("{app_name} Installer"),
        "CFBundleVersion": "1",
        "CFBundleShortVersionString": "1.0.0",
        "CFBundlePackageType": "APPL",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleDevelopmentRegion": "en",
        "NSHighResolutionCapable": true,
    }))?;
    let plist = contents.join("Info.plist");
    fs::write(&plist, input)?;
    run(Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "--"])
        .arg(&plist))?;
    Ok(())
}

pub(super) fn sign_installer(app: &Path) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--timestamp=none"])
        .arg(app))?;
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(app))?;
    Ok(())
}

#[cfg(unix)]
pub(super) fn applications_link(image: &Path) -> Result<()> {
    std::os::unix::fs::symlink("/Applications", image.join("Applications"))?;
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn applications_link(_: &Path) -> Result<()> {
    anyhow::bail!("drag images must be built on macOS")
}

pub(super) fn make_image(folder: &Path, staged: &Path) -> Result<()> {
    // APFS preserves the spelling of Unicode names used in the bundle hashes.
    run(Command::new("/usr/bin/hdiutil")
        .args([
            "create",
            "-format",
            "UDZO",
            "-fs",
            "APFS",
            "-volname",
            "Avelin",
            "-srcfolder",
        ])
        .arg(folder)
        .arg(staged))?;
    run(Command::new("/usr/bin/hdiutil").arg("verify").arg(staged))?;
    Ok(())
}
