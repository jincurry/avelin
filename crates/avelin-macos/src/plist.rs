//! Read typed bundle properties in one plutil invocation when possible.
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

pub struct BundleProperties<'a> {
    path: &'a Path,
    json: Option<Value>,
}

impl<'a> BundleProperties<'a> {
    pub fn read(path: &'a Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "invalid property list");
        // Some valid binary/XML property lists include dates or data, which
        // cannot be represented as JSON. Keep native typed extraction for
        // these and avoid converting large unrelated fields into memory.
        let json = if meta.len() <= 1024 * 1024 {
            let output = Command::new("/usr/bin/plutil")
                .args(["-convert", "json", "-o", "-", "--"])
                .arg(path)
                .output()?;
            if output.status.success() {
                serde_json::from_slice(&output.stdout).ok()
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self { path, json })
    }

    pub fn string(&self, key: &str) -> Result<String> {
        let text = if let Some(json) = &self.json {
            json.get(key)
                .and_then(Value::as_str)
                .with_context(|| format!("missing or non-string {key}"))?
                .to_owned()
        } else {
            let output = Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-expect", "string", "-o", "-", "--"])
                .arg(self.path)
                .output()?;
            ensure!(
                output.status.success(),
                "cannot read string {key} from Info.plist"
            );
            let raw = std::str::from_utf8(&output.stdout)?;
            raw.strip_suffix('\n').unwrap_or(raw).to_owned()
        };
        ensure!(
            !text.trim().is_empty() && !text.contains(char::is_control),
            "invalid {key}"
        );
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converted_properties_still_require_nonempty_string_fields() -> Result<()> {
        let fields = BundleProperties {
            path: Path::new("unused"),
            json: Some(serde_json::json!({
                "CFBundleVersion": 1.25,
                "CFBundleExecutable": "App",
                "CFBundlePackageType": "APPL\n",
                "CFBundleIdentifier": "   ",
                "other": true,
                "array": ["App"]
            })),
        };
        assert_eq!(fields.string("CFBundleExecutable")?, "App");
        for key in [
            "CFBundleVersion",
            "CFBundlePackageType",
            "CFBundleIdentifier",
            "other",
            "array",
            "missing",
        ] {
            assert!(fields.string(key).is_err());
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn non_json_plist_keeps_native_typed_extraction() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Info.plist");
        fs::write(
            &path,
            r#"<plist version="1.0"><dict>
            <key>CFBundleExecutable</key><string>Demo</string>
            <key>CFBundleVersion</key><real>1.25</real>
            <key>CFBundleIdentifier</key><array><string>org.example.app</string></array>
            <key>UnrelatedData</key><data>AAAA</data>
            <key>UnrelatedDate</key><date>2025-01-01T00:00:00Z</date>
        </dict></plist>"#,
        )?;
        let fields = BundleProperties::read(&path)?;
        assert_eq!(fields.string("CFBundleExecutable")?, "Demo");
        assert!(fields.string("CFBundleVersion").is_err());
        assert!(fields.string("CFBundleIdentifier").is_err());
        assert!(fields.string("UnrelatedData").is_err());
        assert!(fields.string("UnrelatedDate").is_err());
        Ok(())
    }
}
