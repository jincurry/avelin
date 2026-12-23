//! Publish build outputs with exclusive creation; never replace an existing file.
use anyhow::{Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
};

fn create_output(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create new build output {}", path.display()))
}

pub(crate) fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut output = create_output(path)?;
    output.write_all(bytes)?;
    output.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct OutputFixture(PathBuf);
    impl OutputFixture {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!(
                "avelin-build-output-test-{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }
    impl Drop for OutputFixture {
        fn drop(&mut self) {
            // Only remove the exact files created by this isolated fixture.
            for name in [
                "output.bin",
                "written.json",
                ".avelin-0123456789abcdef0123456789abcdef.part",
            ] {
                let _ = fs::remove_file(self.path(name));
            }
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn sidecar_writers_preserve_outputs_created_before_exclusive_open() {
        let fixture = OutputFixture::new();
        let output = fixture.path("output.bin");
        fs::write(&output, b"existing output must survive").unwrap();
        assert!(write_new_file(&output, b"replacement metadata").is_err());
        assert_eq!(fs::read(&output).unwrap(), b"existing output must survive");
    }

    #[cfg(windows)]
    #[test]
    fn publish_does_not_replace_a_destination_created_during_build() {
        let fixture = OutputFixture::new();
        let output = fixture.path("output.bin");
        let mut pending = avelin_core::native_payload::PendingOutput::create(
            &output,
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        pending.writer().write_all(b"new build bytes").unwrap();
        fs::write(&output, b"existing").unwrap();
        assert!(pending.publish().is_err());
        assert_eq!(fs::read(output).unwrap(), b"existing");
    }

    #[test]
    fn sidecar_writers_create_new_outputs_with_exact_contents() {
        let fixture = OutputFixture::new();
        write_new_file(&fixture.path("written.json"), br#"{"schema_version":1}"#).unwrap();
        assert_eq!(
            fs::read(fixture.path("written.json")).unwrap(),
            br#"{"schema_version":1}"#
        );
    }
}
