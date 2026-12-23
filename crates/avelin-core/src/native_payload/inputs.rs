//! Bounded read-ahead for adjacent small source files. Descriptors, hashes,
//! compression and deduplication always run in manifest order on one writer.
use super::*;
use crate::FileResource;
use std::{path::PathBuf, sync::mpsc, thread};

/// One scan can pin the ancestors of its current input directory on Windows.
/// The leaf is always opened afresh and checked on the handle that we read.
#[derive(Default)]
pub struct SourceReader {
    #[cfg(windows)]
    parent: Option<(PathBuf, Vec<File>)>,
}

impl SourceReader {
    pub fn open(&mut self, path: &Path) -> Result<(File, u64)> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let parent = path.parent().context("input has no parent")?;
            if path.is_absolute()
                && !path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
            {
                if self
                    .parent
                    .as_ref()
                    .is_none_or(|(old, _)| old.as_os_str() != parent.as_os_str())
                {
                    let pins = crate::updates::pin_directories(parent)
                        .with_context(|| format!("pin payload directory {}", parent.display()))?;
                    self.parent = Some((parent.to_owned(), pins));
                }
            } else {
                reject_reparse(path)?;
            }
            options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        #[cfg(not(windows))]
        reject_reparse(path)?;
        let file = options
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        let meta = file.metadata()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "reparse point rejected: {}",
                path.display()
            );
        }
        ensure!(
            meta.is_file(),
            "unsupported payload entry: {}",
            path.display()
        );
        Ok((file, meta.len()))
    }
}

const SMALL: u64 = 16 * 1024;
const GROUP: usize = 16;
const MAX_READERS: usize = 4;

fn source_path(source: &Path, item: &FileResource) -> PathBuf {
    let mut path = source.to_owned();
    path.extend(item.path.split('\\'));
    path
}

fn read_small(reader: &mut SourceReader, path: &Path, size: u64) -> Result<Vec<u8>> {
    let (mut file, actual) = reader.open(path)?;
    ensure!(
        actual == size,
        "invalid or changed payload input: {}",
        path.display()
    );
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)?;
    ensure!(
        file.read(&mut [0])? == 0,
        "payload input grew: {}",
        path.display()
    );
    Ok(bytes)
}

pub(super) fn write_entries(
    encoder: &mut packed::Encoder,
    out: &mut impl Write,
    source: &Path,
    files: &[FileResource],
) -> Result<()> {
    let many_small = files
        .iter()
        .filter(|f| f.size <= SMALL)
        .nth(4 * GROUP - 1)
        .is_some();
    let workers = if many_small {
        thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_READERS)
    } else {
        1
    };
    write_with_readers(encoder, out, source, files, workers)
}

pub(super) fn write_with_readers(
    encoder: &mut packed::Encoder,
    out: &mut impl Write,
    source: &Path,
    files: &[FileResource],
    workers: usize,
) -> Result<()> {
    let mut reader = SourceReader::default();
    if workers < 2 {
        for (i, item) in files.iter().enumerate() {
            let path = source_path(source, item);
            let (input, size) = reader.open(&path)?;
            ensure!(
                size == item.size,
                "invalid or changed payload input: {}",
                path.display()
            );
            encoder.encode_entry(out, i + 1, &path, size, &item.sha256, input)?;
        }
        return Ok(());
    }
    thread::scope(|scope| {
        let mut streams = Vec::with_capacity(workers);
        for worker in 0..workers {
            // One queued group and one being filled per reader. Dropping the
            // receivers on any error releases all senders before scope joins.
            let (send, recv) = mpsc::sync_channel(1);
            streams.push(recv);
            thread::Builder::new().spawn_scoped(scope, move || {
                let mut reader = SourceReader::default();
                for group in files.chunks(GROUP).skip(worker).step_by(workers) {
                    let batch = group
                        .iter()
                        .map(|item| {
                            if item.size > SMALL {
                                return Ok(None);
                            }
                            read_small(&mut reader, &source_path(source, item), item.size).map(Some)
                        })
                        .collect::<Vec<_>>();
                    if send.send(batch).is_err() {
                        break;
                    }
                }
            })?;
        }
        for (n, group) in files.chunks(GROUP).enumerate() {
            let inputs = streams[n % workers]
                .recv()
                .context("payload reader stopped")?;
            for (i, (item, input)) in group.iter().zip(inputs).enumerate() {
                let index = n * GROUP + i + 1;
                let path = source_path(source, item);
                if let Some(bytes) = input? {
                    encoder.encode_entry(out, index, &path, item.size, &item.sha256, &bytes[..])?;
                } else {
                    let (file, size) = reader.open(&path)?;
                    ensure!(
                        size == item.size,
                        "invalid or changed payload input: {}",
                        path.display()
                    );
                    encoder.encode_entry(out, index, &path, size, &item.sha256, file)?;
                }
            }
        }
        Ok(())
    })
}
