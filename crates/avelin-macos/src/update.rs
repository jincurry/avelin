//! Full-disk-image updates. Only an installed application's configured feed
//! selects the product, channel and content digest. Signing is a separate step.
use crate::{Manifest, Package, validate_architectures};
use anyhow::{Context, Result, ensure};
use avelin_core::{
    hash_file,
    updates::{MAX_FEED_BYTES, MAX_SETUP_BYTES, UpdateConfig},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub schema_version: u32,
    pub app_id: String,
    pub version: String,
    pub platform: String,
    pub architectures: Vec<String>,
    pub channel: String,
    pub size: u64,
    pub sha256: String,
    pub setup_url: String,
}

fn native_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    }
}

impl Release {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1 && self.platform == "macos",
            "not a macOS update"
        );
        ensure!(
            super::apple_identifier(&self.app_id),
            "invalid application identifier"
        );
        validate_architectures(&self.architectures)?;
        UpdateConfig {
            feed_url: self.setup_url.clone(),
            channel: self.channel.clone(),
        }
        .validate()?;
        let v = semver::Version::parse(&self.version)?;
        ensure!(
            self.channel != "stable" || v.pre.is_empty(),
            "stable feed cannot publish a prerelease"
        );
        ensure!(
            self.size > 0
                && self.size <= MAX_SETUP_BYTES
                && self.sha256.len() == 64
                && self.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid DMG length or digest"
        );
        Ok(())
    }
    fn available(&self, base: &Manifest) -> Result<bool> {
        self.validate()?;
        let source = base.updates.as_ref().context("no update feed")?;
        source.validate()?;
        ensure!(
            self.app_id == base.app_id
                && self.channel == source.channel
                && self.architectures.iter().any(|a| a == native_arch()),
            "incompatible product, channel or architecture"
        );
        Ok(semver::Version::parse(&self.version)?
            .cmp_precedence(&semver::Version::parse(&base.app_version)?)
            .is_gt())
    }
}

struct Mounted {
    root: PathBuf,
}
impl Mounted {
    fn open(image: &Path) -> Result<Self> {
        ensure!(cfg!(target_os = "macos"), "disk images require macOS");
        ensure!(
            fs::symlink_metadata(image)?.is_file(),
            "expected a regular disk image"
        );
        let root = tempfile::Builder::new()
            .prefix("avelin-verify-")
            .tempdir()?
            .keep()
            .canonicalize()?;
        let result = Command::new("/usr/bin/hdiutil")
            .args([
                "attach",
                "-readonly",
                "-nobrowse",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(&root)
            .arg(image.canonicalize()?)
            .output();
        if !matches!(&result,Ok(o) if o.status.success()) {
            let _ = fs::remove_dir(&root);
            anyhow::bail!("failed to mount update image read-only");
        }
        Ok(Self { root })
    }
    fn app(&self) -> PathBuf {
        self.root.join("Avelin Installer.app")
    }
    fn manifest(&self) -> Result<Manifest> {
        let app = self.app();
        for relative in ["", "Contents", "Contents/Resources", "Contents/MacOS"] {
            ensure!(
                fs::symlink_metadata(app.join(relative))?.is_dir(),
                "invalid installer bundle"
            );
        }
        ensure!(
            fs::symlink_metadata(app.join("Contents/MacOS/avelin-mac"))?.is_file(),
            "missing installer runtime"
        );
        ensure!(
            Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict"])
                .arg(&app)
                .output()?
                .status
                .success(),
            "installer signature check failed"
        );
        let pkg = Package::load(&app.join("Contents/Resources"))?;
        let plist = app.join("Contents/Info.plist");
        ensure!(
            fs::symlink_metadata(&plist)?.is_file(),
            "missing installer property list"
        );
        let identifier = format!("{}.avelin-installer", pkg.manifest.app_id);
        for (key, expected) in [
            ("CFBundleExecutable", "avelin-mac"),
            ("CFBundlePackageType", "APPL"),
            ("CFBundleIdentifier", identifier.as_str()),
        ] {
            let value = Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-expect", "string", "-o", "-", "--"])
                .arg(&plist)
                .output()?;
            ensure!(
                value.status.success()
                    && std::str::from_utf8(&value.stdout)?.trim_end_matches('\n') == expected,
                "unexpected installer {key}"
            );
        }
        pkg.verify()?;
        Ok(pkg.manifest)
    }
}
impl Drop for Mounted {
    fn drop(&mut self) {
        if self.root.as_os_str().is_empty() {
            return;
        }
        for _ in 0..3 {
            if Command::new("/usr/bin/hdiutil")
                .arg("detach")
                .arg(&self.root)
                .output()
                .is_ok_and(|o| o.status.success())
            {
                let _ = fs::remove_dir(&self.root);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        eprintln!(
            "Update disk still mounted at {}. Eject it in Finder.",
            self.root.display()
        );
    }
}

pub fn inspect_image(image: &Path) -> Result<Manifest> {
    Mounted::open(image)?.manifest()
}

pub fn publish(image: &Path, url: &str, channel: &str) -> Result<Release> {
    let sha256 = hash_file(image)?;
    let manifest = inspect_image(image)?;
    ensure!(
        manifest
            .updates
            .as_ref()
            .is_some_and(|c| c.channel == channel),
        "image has no matching update channel"
    );
    ensure!(
        hash_file(image)? == sha256,
        "image changed during verification"
    );
    let release = Release {
        schema_version: 1,
        app_id: manifest.app_id,
        version: manifest.app_version,
        platform: "macos".into(),
        architectures: manifest.architectures,
        channel: channel.into(),
        size: fs::metadata(image)?.len(),
        sha256,
        setup_url: url.into(),
    };
    release.validate()?;
    Ok(release)
}

// No curl config, URL globbing, credential forwarding, redirects or HTTP fallback.
// Bound bytes on the receiving side even for a missing or incorrect Content-Length.
fn fetch(url: &str, limit: u64, to: &mut dyn Write, closing: &AtomicBool) -> Result<()> {
    ensure!(
        cfg!(target_os = "macos"),
        "online Mac updates require macOS"
    );
    let mut command = Command::new("/usr/bin/curl");
    command.args([
        "-q",
        "--fail",
        "--silent",
        "--globoff",
        "--write-out",
        "%{stderr}%{http_code}",
        "--proto",
        "=https",
        "--connect-timeout",
        "10",
        "--max-time",
        "300",
        "--speed-limit",
        "1",
        "--speed-time",
        "15",
        "--url",
        url,
    ]);
    #[cfg(test)]
    if let Some(ca) = std::env::var_os("AVELIN_MAC_TLS_CA") {
        ensure!(
            url.starts_with("https://127.0.0.1:"),
            "test CA is only scoped to localhost"
        );
        command
            .arg("--cacert")
            .arg(ca)
            .args(["--noproxy", "127.0.0.1"]);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()?;
    let mut input = child.stdout.take().context("missing download stream")?;
    let mut status_pipe = child.stderr.take().context("missing response status")?;
    std::thread::scope(|scope| -> Result<()> {
        let (stop, done) = std::sync::mpsc::channel::<()>();
        let watcher = scope.spawn(move || -> Result<_> {
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                if closing.load(Ordering::Acquire)
                    || !matches!(
                        done.recv_timeout(std::time::Duration::from_millis(100)),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    )
                {
                    let _ = child.kill();
                    return Ok(child.wait()?);
                }
            }
        });
        let result = (|| -> Result<()> {
            let mut block = [0; 64 * 1024];
            let mut left = limit;
            loop {
                ensure!(!closing.load(Ordering::Acquire), "download cancelled");
                let n = input.read(&mut block)?;
                if n == 0 {
                    break;
                }
                left = left
                    .checked_sub(n as u64)
                    .context("download exceeds limit")?;
                to.write_all(&block[..n])?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = stop.send(());
        }
        let status = watcher
            .join()
            .map_err(|_| anyhow::anyhow!("download monitor stopped"))??;
        result?;
        let mut code = String::new();
        status_pipe.read_to_string(&mut code)?;
        ensure!(
            status.success() && code == "200" && !closing.load(Ordering::Acquire),
            "HTTPS request failed or cancelled"
        );
        Ok(())
    })
}

fn parse_feed(base: &Manifest, content: &[u8]) -> Result<Option<Release>> {
    ensure!(content.len() as u64 <= MAX_FEED_BYTES, "oversized feed");
    let release: Release = serde_json::from_slice(content)?;
    Ok(release.available(base)?.then_some(release))
}

pub fn check(base: &Manifest) -> Result<Option<Release>> {
    check_cancel(base, &AtomicBool::new(false))
}
pub fn check_cancel(base: &Manifest, closing: &AtomicBool) -> Result<Option<Release>> {
    let feed = base.updates.as_ref().context("missing update feed")?;
    feed.validate()?;
    let mut bytes = Vec::new();
    fetch(&feed.feed_url, MAX_FEED_BYTES, &mut bytes, closing)?;
    parse_feed(base, &bytes)
}

fn verify_target(base: &Manifest, release: &Release, manifest: &Manifest) -> Result<()> {
    ensure!(
        manifest.app_id == base.app_id
            && manifest.app_version == release.version
            && manifest.architectures == release.architectures
            && manifest.updates == base.updates,
        "downloaded installer does not match the configured update"
    );
    Ok(())
}

fn download_with(
    base: &Manifest,
    release: &Release,
    output: &Path,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    ensure!(release.available(base)?, "expected a newer version");
    let output = std::path::absolute(output)?;
    ensure!(
        output.extension().is_some_and(|s| s == "dmg") && !output.try_exists()?,
        "expected a new .dmg destination"
    );
    let mut file = tempfile::Builder::new()
        .suffix(".dmg")
        .tempfile_in(output.parent().context("no output directory")?)?;
    write(file.as_file_mut())?;
    file.as_file().sync_all()?;
    let temp = file.into_temp_path();
    let path: &Path = temp.as_ref();
    ensure!(
        fs::metadata(path)?.len() == release.size
            && hash_file(path)? == release.sha256.to_ascii_lowercase(),
        "downloaded DMG length or digest mismatch"
    );
    verify_target(base, release, &inspect_image(path)?)?;
    // Mark network content as downloaded so macOS can apply its normal checks.
    #[cfg(target_os = "macos")]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let stamp = format!("0081;{now:x};Avelin;{}", uuid::Uuid::new_v4());
        ensure!(
            Command::new("/usr/bin/xattr")
                .args(["-w", "com.apple.quarantine", &stamp])
                .arg(path)
                .status()?
                .success(),
            "cannot mark downloaded DMG"
        );
    }
    temp.persist_noclobber(output)?;
    Ok(())
}

pub fn download(base: &Manifest, release: &Release, output: &Path) -> Result<()> {
    download_with(base, release, output, |file| {
        fetch(
            &release.setup_url,
            release.size,
            file,
            &AtomicBool::new(false),
        )
    })
}

/// Keep the verified update in Downloads for future maintenance. Finder and
/// Launch Services own the new window. No silent install is performed.
pub fn open_upgrade(base: &Manifest, release: &Release, closing: &AtomicBool) -> Result<()> {
    let home = std::env::home_dir().context("missing home directory")?;
    let output = home.join("Downloads").join(format!(
        "{}-{}-{}.dmg",
        base.app_id,
        release.version,
        uuid::Uuid::new_v4().simple()
    ));
    download_with(base, release, &output, |file| {
        fetch(&release.setup_url, release.size, file, closing)
    })?;
    ensure!(!closing.load(Ordering::Acquire), "update cancelled");
    let image = Mounted::open(&output)?;
    verify_target(base, release, &image.manifest()?)?;
    ensure!(
        hash_file(&output)? == release.sha256.to_ascii_lowercase()
            && !closing.load(Ordering::Acquire),
        "update changed or cancelled"
    );
    // Launch Services waits in a separate process, so closing the old window
    // doesn't unmount resources while the new installer is using them.
    // No downloaded text is evaluated. Both paths are local positional arguments.
    let mut helper = Command::new("/bin/sh");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        helper.process_group(0);
    }
    let mut waiter = helper
        .current_dir("/")
        .args([
            "-c",
            r#"
            /usr/bin/open -n -W "$1"
            result=$?
            for delay in 0 1 2 4; do
                /bin/sleep "$delay"
                if /usr/bin/hdiutil detach "$2"; then
                    /bin/rmdir "$2"
                    break
                fi
            done
            exit "$result"
        "#,
            "avelin-update",
        ])
        .arg(image.app())
        .arg(&image.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Ownership of this private mount has moved to the helper.
    let mut image = image;
    image.root.clear();
    for _ in 0..10 {
        if let Some(status) = waiter.try_wait()? {
            ensure!(status.success(), "failed to open upgrade");
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::spawn(move || {
        let _ = waiter.wait();
    });
    Ok(())
}
#[cfg(test)]
mod tests;
