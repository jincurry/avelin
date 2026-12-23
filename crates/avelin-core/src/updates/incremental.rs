//! Optional Windows deltas. A signed Setup can have a modified PE checksum
//! and certificate directory. Leave the first page out of the base and take
//! the complete target (including its exact headers and signature) literally
//! wherever chunks do not match. The original Setup is not needed by the GUI.
use super::*;
use std::io::{self, SeekFrom};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    pub from_version: String,
    pub base_sha256: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}
pub(super) fn present_patch<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Patch>, D::Error> {
    Patch::deserialize(d).map(Some)
}
impl Patch {
    pub(super) fn validate(&self, release: &UpdateRelease) -> Result<()> {
        crate::model::ensure_newer_version(&self.from_version, &release.version)?;
        HttpsUrl::parse(&self.url)?;
        ensure!(
            self.url != release.setup_url && self.size >= 21 && self.size < release.size,
            "invalid delta URL or size"
        );
        for hash in [&self.sha256, &self.base_sha256] {
            ensure!(
                hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid delta digest"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum Base<'a> {
    Setup(&'a Path),
    Installed {
        root: &'a Path,
        manifest: &'a crate::Manifest,
    },
}

// A read-only seekable view over two immutable file ranges. Never concatenate
// the installed media into a second temporary full installer.
struct Media {
    files: [File; 2],
    _dirs: Vec<File>,
    first: u64,
    split: u64,
    worker_offset: u64,
    len: u64,
    pos: u64,
}

impl Media {
    fn open(base: Base<'_>, release: &UpdateRelease) -> Result<(Self, crate::Manifest)> {
        let (files, dirs, runtime, worker, manifest) = match base {
            Base::Setup(path) => {
                let path = std::path::absolute(path)?;
                let dirs = pin_directories(path.parent().context("base parent")?)?;
                let file = open_pinned(&path)?;
                ensure!(
                    file.metadata()?.len() <= MAX_SETUP_BYTES,
                    "oversized base Setup"
                );
                let mut pkg = crate::overlay(&path)?.context("missing base Setup overlay")?;
                let (_, manifest) = pkg.verify(crate::discard_backend)?;
                ([file, pkg.file], dirs, pkg.start, pkg.backend_len, manifest)
            }
            Base::Installed { root, manifest } => {
                let dir = std::path::absolute(root)?.join(".avelin");
                let dirs = pin_directories(&dir)?;
                let runtime = open_pinned(&dir.join("avelin-app.exe"))?;
                let worker = open_pinned(&dir.parent().unwrap().join("uninstall.exe"))?;
                let a = runtime.metadata()?.len();
                let b = worker.metadata()?.len();
                ([runtime, worker], dirs, a, b, manifest.clone())
            }
        };
        ensure!(manifest.app_id == release.app_id, "wrong base application");
        crate::model::ensure_newer_version(&manifest.app_version, &release.version)?;
        if let Some(config) = &manifest.updates {
            ensure!(config.channel == release.channel, "base channel mismatch");
        }
        let first = runtime.min(4096);
        let split = runtime - first;
        let len = split
            .checked_add(worker)
            .filter(|n| *n <= MAX_SETUP_BYTES)
            .context("base length")?;
        let worker_offset = if matches!(base, Base::Setup(_)) {
            runtime
        } else {
            0
        };
        let mut media = Self {
            worker_offset,
            files,
            _dirs: dirs,
            first,
            split,
            len,
            pos: 0,
        };
        media.rewind()?;
        Ok((media, manifest))
    }

    fn digest(&mut self, cancel: &AtomicBool) -> Result<String> {
        self.rewind()?;
        let mut hash = Sha256::new();
        let mut buf = vec![0; 128 * 1024];
        while self.pos < self.len {
            ensure!(!cancel.load(Ordering::Acquire), "delta cancelled");
            let n = self.read(&mut buf)?;
            ensure!(n != 0, "truncated delta base");
            hash.update(&buf[..n]);
        }
        self.rewind()?;
        Ok(hex::encode(hash.finalize()))
    }
    fn checked(
        base: Base<'_>,
        release: &UpdateRelease,
        patch: &Patch,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let (mut media, manifest) = Self::open(base, release)?;
        ensure!(
            manifest.app_version == patch.from_version
                && media
                    .digest(cancel)?
                    .eq_ignore_ascii_case(&patch.base_sha256),
            "delta base mismatch"
        );
        Ok(media)
    }
}
impl Seek for Media {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
        }
        .filter(|n| *n <= self.len)
        .ok_or(io::ErrorKind::InvalidInput)?;
        if position < self.split {
            self.files[0].seek(SeekFrom::Start(self.first + position))?;
        } else {
            // Setup uses a second handle on the same file; installed media
            // uses a standalone worker starting at byte zero.
            self.files[1].seek(SeekFrom::Start(
                self.worker_offset + (position - self.split),
            ))?;
        }
        self.pos = position;
        Ok(position)
    }
}
impl Read for Media {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.len || buf.is_empty() {
            return Ok(0);
        }
        let first = self.pos < self.split;
        let remaining = if first {
            self.split - self.pos
        } else {
            self.len - self.pos
        };
        let count = buf.len().min(remaining as usize);
        let n = self.files[usize::from(!first)].read(&mut buf[..count])?;
        self.pos += n as u64;
        if first && self.pos == self.split {
            self.seek(SeekFrom::Start(self.split))?;
        }
        Ok(n)
    }
}

fn fresh(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.access_mode(0xc001_0000).share_mode(1);
    }
    Ok(options.open(path)?)
}

struct DigestSink(Sha256);
impl Write for DigestSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Build, replay and check the patch before publishing it. A full feed is
/// retained when a patch would not reduce transfer size.
pub fn publish_delta(
    release: &mut UpdateRelease,
    previous: &Path,
    target: &Path,
    url: &str,
    output: &Path,
) -> Result<()> {
    release.validate()?;
    HttpsUrl::parse(url)?;
    ensure!(url != release.setup_url, "patch URL must differ from Setup");
    let output = std::path::absolute(output)?;
    crate::install_root(&output)?;
    let dirs = pin_directories(output.parent().context("delta output parent")?)?;
    ensure!(!output.try_exists()?, "delta output already exists");
    let (mut media, old) = Media::open(Base::Setup(previous), release)?;
    let target = std::path::absolute(target)?;
    let _pins = pin_directories(target.parent().context("Setup parent")?)?;
    let mut file = open_pinned(&target)?;
    let new = verify_setup(&file, release)?;
    ensure!(
        new.install_scope == old.install_scope && new.updates == old.updates,
        "delta cannot change scope or configured update source"
    );
    file.rewind()?;
    let temp = output.with_extension(format!(
        "avdelta-{}-{}.part",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let opened = fresh(&temp)?;
    let _cleanup = StagingFile(temp.clone());
    let mut patch = opened;
    // The chunk indexer already reads the whole base in order.
    let mut indexed = crate::DigestReader::new(&mut media);
    crate::delta::create(&mut indexed, &mut file, &mut patch)?;
    let base_sha256 = hex::encode(indexed.digest.finalize());
    ensure!(media.pos == media.len, "truncated delta base");
    let size = patch.metadata()?.len();
    if size >= release.size {
        return Ok(());
    }
    patch.sync_all()?;
    patch.rewind()?;
    let mut replay = DigestSink(Sha256::new());
    let mut checked = crate::DigestReader::new(&mut patch);
    crate::delta::apply(
        media,
        &mut checked,
        &mut replay,
        release.size,
        &NEVER_CANCEL,
    )?;
    ensure!(
        hex::encode(replay.0.finalize()).eq_ignore_ascii_case(&release.sha256),
        "delta self-check failed"
    );
    let mut v2 = release.clone();
    v2.schema_version = 2;
    v2.delta = Some(Patch {
        from_version: old.app_version,
        base_sha256,
        url: url.to_owned(),
        size,
        sha256: hex::encode(checked.digest.finalize()),
    });
    v2.validate()?;
    ensure!(
        serde_json::to_vec_pretty(&v2)?.len() < MAX_FEED_BYTES as usize,
        "delta feed too large"
    );
    publish_open_file(&patch, &temp, &output, dirs.last())?;
    *release = v2;
    Ok(())
}

pub fn download_using(
    release: &UpdateRelease,
    destination: &Path,
    base: Base<'_>,
    cancel: &AtomicBool,
) -> Result<DownloadedUpdate> {
    fetch(&NativeTransport, release, destination, cancel, Some(base))
}

pub(super) fn reconstruct(
    transport: &impl Transport,
    release: &UpdateRelease,
    delta: &Patch,
    base: Base<'_>,
    writer: &mut File,
    path: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    let media = Media::checked(base, release, delta, cancel)?;
    let temp = path.with_extension("delta.part");
    let opened = fresh(&temp)?;
    let _cleanup = StagingFile(temp);
    let mut patch = opened;
    let hash = transfer_cancel(
        transport,
        &delta.url,
        delta.size,
        Some(delta.size),
        &mut patch,
        cancel,
    )?;
    ensure!(
        hash.eq_ignore_ascii_case(&delta.sha256),
        "delta checksum mismatch"
    );
    patch.rewind()?;
    crate::delta::apply(media, patch, writer, release.size, cancel)
}

/// Reconstruct offline for publisher testing or distribution. The caller
/// supplies trusted feed metadata. Never execute the result or use the network.
pub fn apply_local(
    previous: &Path,
    feed: &Path,
    patch: &Path,
    output: &Path,
) -> Result<DownloadedUpdate> {
    let mut bytes = Vec::new();
    open_pinned(feed)?
        .take(MAX_FEED_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_FEED_BYTES as usize, "oversized feed");
    let release: UpdateRelease = serde_json::from_slice(&bytes)?;
    release.validate()?;
    let delta = release
        .delta
        .as_ref()
        .context("local apply requires a delta feed")?;
    let media = Media::checked(Base::Setup(previous), &release, delta, &NEVER_CANCEL)?;
    let mut file = open_pinned(patch)?;
    ensure!(
        file.metadata()?.len() == delta.size
            && crate::hash_reader(&mut file, &mut [0; 64 * 1024])?
                .eq_ignore_ascii_case(&delta.sha256),
        "wrong local patch"
    );
    file.rewind()?;
    publish_verified(&release, output, &NEVER_CANCEL, "delta", |writer, _| {
        crate::delta::apply(media, file, writer, release.size, &NEVER_CANCEL)
    })
}
