//! Bundle-based deployment for the current macOS user.
pub mod engine;
pub mod plist;
mod tree;
pub mod update;
pub use tree::{copy_bundle, tree_hash};

use anyhow::{Context, Result, ensure};
use avelin_core::{presentation::Presentation, updates::UpdateConfig};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub id: String,
    pub name: String,
    pub bundle_id: String,
    pub sha256: String,
    pub size: u64,
    pub default_selected: bool,
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub app_id: String,
    pub app_name: String,
    pub app_version: String,
    pub architectures: Vec<String>,
    pub bundles: Vec<Bundle>,
    pub presentation: Presentation,
    pub updates: Option<UpdateConfig>,
}

fn apple_identifier(value: &str) -> bool {
    value.len() <= 180
        && value.contains('.')
        && value.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1 && apple_identifier(&self.app_id),
            "invalid Mac product identity"
        );
        ensure!(
            !self.app_name.trim().is_empty()
                && self.app_name.len() <= 256
                && !self.app_name.contains(char::is_control),
            "invalid product name"
        );
        semver::Version::parse(&self.app_version)?;
        validate_architectures(&self.architectures)?;
        self.presentation.validate()?;
        if let Some(config) = &self.updates {
            config.validate()?;
        }
        ensure!(
            (1..=32).contains(&self.bundles.len()),
            "expected 1 to 32 application bundles"
        );
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut identifiers = BTreeSet::new();
        for (index, b) in self.bundles.iter().enumerate() {
            ensure!(
                b.id.len() <= 64
                    && b.id.starts_with(|c: char| c.is_ascii_lowercase())
                    && b.id.bytes().all(|c| c.is_ascii_lowercase()
                        || c.is_ascii_digit()
                        || matches!(c, b'-' | b'_'))
                    && ids.insert(&b.id),
                "invalid or duplicate component ID"
            );
            ensure!(
                (index == 0) == (b.id == "core")
                    && (index != 0 || (b.default_selected && b.bundle_id == self.app_id)),
                "missing or mismatched core"
            );
            ensure!(
                apple_identifier(&b.bundle_id)
                    && identifiers.insert(b.bundle_id.to_ascii_lowercase()),
                "invalid or duplicate bundle identifier"
            );
            ensure!(
                b.name.len() <= 255
                    && b.name.ends_with(".app")
                    && !b.name.starts_with('.')
                    && b.name.trim() == b.name
                    && !b.name.contains(['/', '\\', ':'])
                    && !b.name.contains(char::is_control)
                    && names.insert(b.name.to_lowercase()),
                "invalid or duplicate .app name"
            );
            ensure!(
                !b.label.trim().is_empty()
                    && b.label.len() <= 256
                    && b.description.len() <= 1024
                    && !b.label.contains(char::is_control)
                    && !b.description.contains(char::is_control),
                "invalid component text"
            );
            ensure!(
                b.size > 0
                    && b.sha256.len() == 64
                    && b.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid application digest"
            );
        }
        self.bundles
            .iter()
            .try_fold(0u64, |n, b| n.checked_add(b.size))
            .context("total size overflow")?;
        Ok(())
    }
}

fn validate_architectures(values: &[String]) -> Result<()> {
    ensure!(
        !values.is_empty()
            && values.len() <= 2
            && values
                .iter()
                .enumerate()
                .all(|(i, a)| matches!(a.as_str(), "arm64" | "x86_64") && !values[..i].contains(a)),
        "invalid macOS architectures"
    );
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Package {
    pub root: PathBuf,
    pub manifest: Manifest,
}

impl Package {
    pub fn load(resources: &Path) -> Result<Self> {
        let path = resources.join("manifest.json");
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && meta.len() <= 8 * 1024 * 1024,
            "invalid Mac manifest file"
        );
        let manifest: Manifest = serde_json::from_slice(&fs::read(path)?)?;
        manifest.validate()?;
        Ok(Self {
            root: resources.to_owned(),
            manifest,
        })
    }

    pub fn source(&self, id: &str) -> PathBuf {
        let bundle = self
            .manifest
            .bundles
            .iter()
            .find(|b| b.id == id)
            .expect("selected component validated");
        self.root.join(id).join(&bundle.name)
    }

    pub fn verify(&self) -> Result<()> {
        self.manifest.validate()?;
        ensure!(
            fs::symlink_metadata(&self.root)?.is_dir(),
            "invalid resource directory"
        );
        for b in &self.manifest.bundles {
            let container = self.root.join(&b.id);
            ensure!(
                fs::symlink_metadata(&container)?.is_dir(),
                "invalid bundle container"
            );
            let (digest, size) = tree_hash(&container.join(&b.name))?;
            ensure!(
                digest == b.sha256 && size == b.size,
                "{} failed package verification",
                b.name
            );
        }
        Ok(())
    }
}
