//! Host selection is explicit. Windows never packages an .app as a PE payload.
use anyhow::{Context, Result, ensure};
#[cfg(any(target_os = "macos", test))]
use std::path::Path;

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Windows,
    Macos,
}

impl Target {
    pub fn native() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Windows
        }
    }
    pub fn require_host(self) -> Result<()> {
        ensure!(
            matches!(self, Self::Windows) && cfg!(windows)
                || matches!(self, Self::Macos) && cfg!(target_os = "macos"),
            "{self:?} packaging requires a native {self:?} host"
        );
        Ok(())
    }
}

/// Common application and brand settings can be shared. Only remove known
/// sections belonging to the other target; typos on this target stay errors.
pub fn select_config(text: &str, macos: bool) -> Result<toml::Value> {
    let mut value = toml::from_str::<toml::Value>(text).context("parse avelin.toml")?;
    let table = value
        .as_table_mut()
        .context("expected a configuration table")?;
    if table.contains_key("macos") {
        ensure!(
            table.get("schema_version").and_then(|v| v.as_integer()) == Some(2),
            "macos requires config schema 2"
        );
        ensure!(table["macos"].is_table(), "macos must be a table");
    }
    if macos {
        for key in ["payload", "install", "components", "prerequisites"] {
            table.remove(key);
        }
        // A platform feed can override the Windows feed in a shared TOML.
        if let Some(updates) = table
            .get_mut("macos")
            .and_then(|v| v.as_table_mut())
            .and_then(|m| m.remove("updates"))
        {
            table.insert("updates".into(), updates);
        }
    } else {
        table.remove("macos");
    }
    Ok(value)
}

#[cfg(any(target_os = "macos", test))]
pub fn read_config(path: &Path, macos: bool) -> Result<toml::Value> {
    select_config(&std::fs::read_to_string(path)?, macos)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_preserves_unknown_keys_and_isolates_update_channels() {
        let text = r#"schema_version=2
typo=true
[app]
name="Example"
[install]
directory_name="Example"
[updates]
feed_url="https://example.org/windows"
[macos]
bundle="Example.app"
[macos.updates]
feed_url="https://example.org/mac"
"#;
        let windows = select_config(text, false).unwrap();
        let mac = select_config(text, true).unwrap();
        assert!(windows.get("macos").is_none() && mac.get("install").is_none());
        assert_eq!(
            windows["updates"]["feed_url"].as_str(),
            Some("https://example.org/windows")
        );
        assert_eq!(
            mac["updates"]["feed_url"].as_str(),
            Some("https://example.org/mac")
        );
        assert!(windows.get("typo").is_some() && mac.get("typo").is_some());
        assert!(select_config("schema_version=1\n[macos]", false).is_err());
    }
}
