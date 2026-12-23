//! Write a native backend and its embedding Setup in one forward pass.
//! Temporary files are never launched. The CLI verifies both formats and
//! publishes the standalone Setup last.
use super::*;
use std::io;

pub struct BuildHashes {
    pub payload: PayloadStats,
    pub backend: String,
    pub setup: String,
}

// Hash exactly the bytes accepted by the next layer. The payload, worker
// (including its footer) and Setup each have their own digest boundary.
struct Sink<W> {
    out: W,
    digest: Sha256,
    bytes: u64,
}
impl<W> Sink<W> {
    fn new(out: W) -> Self {
        Self {
            out,
            digest: Sha256::new(),
            bytes: 0,
        }
    }
}
impl<W: Write> Write for Sink<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.out.write(bytes)?;
        self.digest.update(&bytes[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

struct Both<A, B>(A, B);
impl<A: Write, B: Write> Write for Both<A, B> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write_all(bytes)?;
        self.1.write_all(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()?;
        self.1.flush()
    }
}

/// The caller supplies fresh private streams. Discard both on any error.
pub fn assemble_pair(
    source: &Path,
    runtime: &Path,
    worker: &Path,
    worker_sha256: &str,
    manifest: &Manifest,
    packed: bool,
    outputs: (&mut impl Write, &mut impl Write),
) -> Result<BuildHashes> {
    let runtime_size = validate_source(source, runtime, manifest)?;
    reject_reparse(worker)?;
    let metadata = serde_json::to_vec(manifest)?;
    ensure!(
        metadata.len() <= 32 * 1024 * 1024,
        "package manifest too large"
    );
    let mut setup = Sink::new(outputs.1);
    io::copy(
        &mut io::BufReader::with_capacity(128 * 1024, File::open(runtime)?),
        &mut setup,
    )?;
    ensure!(
        setup.bytes == runtime_size
            && hex::encode(setup.digest.clone().finalize()).eq_ignore_ascii_case(
                manifest
                    .runtime_sha256
                    .as_deref()
                    .context("missing runtime digest")?
            ),
        "runtime changed while building"
    );
    let mut backend = Sink::new(Both(outputs.0, &mut setup));
    io::copy(
        &mut io::BufReader::with_capacity(128 * 1024, File::open(worker)?),
        &mut backend,
    )?;
    let worker_size = backend.bytes;
    ensure!(
        worker_size > 0
            && hex::encode(backend.digest.clone().finalize()).eq_ignore_ascii_case(worker_sha256),
        "worker changed while building"
    );

    let mut payload = Sink::new(&mut backend);
    let mut stats = encode(
        source,
        runtime,
        runtime_size,
        manifest,
        &mut payload,
        packed,
    )?;
    stats.stored_bytes = payload.bytes;
    crate::finish_layer(
        payload.out,
        worker_size,
        payload.bytes,
        &metadata,
        payload.digest,
    )?;
    backend.flush()?;
    let backend_size = backend.bytes;
    let backend_hash = hex::encode(backend.digest.clone().finalize());
    crate::finish_layer(
        backend.out.1,
        runtime_size,
        backend_size,
        &metadata,
        backend.digest,
    )?;
    setup.flush()?;
    Ok(BuildHashes {
        payload: stats,
        backend: backend_hash,
        setup: hex::encode(setup.digest.finalize()),
    })
}

/// Same-directory publication via an open handle. A racing destination is
/// never overwritten. Parts not yet published remain for diagnostics.
#[cfg(windows)]
pub struct PendingOutput {
    file: File,
    path: std::path::PathBuf,
    destination: std::path::PathBuf,
    directories: Vec<File>,
}

#[cfg(windows)]
impl PendingOutput {
    pub fn create(destination: &Path, token: &str) -> Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        let destination = std::path::absolute(destination)?;
        let parent = destination.parent().context("missing output parent")?;
        let name = destination
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid output filename")?;
        crate::relative_path(name)?;
        ensure!(
            token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid build token"
        );
        let directories = crate::updates::pin_directories(parent)?;
        let path = parent.join(format!(".avelin-{token}.part"));
        ensure!(
            !crate::same_windows_name(
                path.to_str().context("build path")?,
                destination.to_str().context("output path")?
            ) && !destination.try_exists()?,
            "build output already exists or overlaps"
        );
        // GENERIC_READ | GENERIC_WRITE | DELETE. Retain write/delete exclusivity
        // while permitting read-only verification of this exact output.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(0xc001_0000)
            .share_mode(1)
            .open(&path)?;
        Ok(Self {
            file,
            path,
            destination,
            directories,
        })
    }
    pub fn writer(&mut self) -> &mut File {
        &mut self.file
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    // Keep the published bytes and parent chain pinned while the caller
    // publishes and verifies the other members of the build.
    pub fn publish(self) -> Result<(File, Vec<File>)> {
        crate::updates::publish_open_file(
            &self.file,
            &self.path,
            &self.destination,
            self.directories.last(),
        )?;
        Ok((self.file, self.directories))
    }
}
