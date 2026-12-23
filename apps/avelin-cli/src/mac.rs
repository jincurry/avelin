//! Build macOS images from complete, prebuilt application bundles. A bundle
//! never goes through the Windows file inventory or executable assembler.
mod tools;

use crate::presentation_config::UiConfig;
use anyhow::{Context, Result, ensure};
use avelin_core::{hash_file, updates::UpdateConfig};
use avelin_macos::{Bundle, Manifest, Package, copy_bundle, tree_hash};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u32,
    app: App,
    macos: MacConfig,
    #[serde(default)]
    ui: UiConfig,
    updates: Option<UpdateConfig>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct App {
    id: String,
    name: String,
    version: String,
    // An optional Windows entry in a shared configuration.
    entry: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Installer,
    Drag,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MacConfig {
    bundle: PathBuf,
    #[serde(default)]
    mode: Mode,
    architectures: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    components: Vec<Component>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Component {
    id: String,
    label: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    default_selected: bool,
    bundle: PathBuf,
}

struct Checked {
    manifest: Manifest,
    sources: Vec<PathBuf>,
    mode: Mode,
}

fn load(config: &Path) -> Result<Checked> {
    let config = config
        .canonicalize()
        .context("locate macOS configuration")?;
    let cfg: Config = crate::platform::read_config(&config, true)?
        .try_into()
        .context("parse macOS configuration")?;
    inspect(config.parent().context("configuration directory")?, cfg)
}

fn inspect(base: &Path, cfg: Config) -> Result<Checked> {
    ensure!(cfg.schema_version == 2, "macOS requires schema_version = 2");
    let mac = cfg.macos;
    ensure!(
        mac.mode != Mode::Drag || (mac.components.is_empty() && cfg.updates.is_none()),
        "drag mode cannot install optional components or provide an update entry"
    );
    let mut sources = Vec::new();
    let mut bundles = Vec::new();
    let core = Component {
        id: "core".into(),
        label: cfg.app.name.clone(),
        description: String::new(),
        default_selected: true,
        bundle: mac.bundle,
    };
    let mut architectures = mac.architectures;
    for component in std::iter::once(core).chain(mac.components) {
        let path = base.join(component.bundle);
        let info = tools::inspect_bundle(&path)
            .with_context(|| format!("inspect macOS component {}", component.id))?;
        if bundles.is_empty() {
            ensure!(
                info.identifier == cfg.app.id && info.version == cfg.app.version,
                "[app] id and version must match CFBundleIdentifier and CFBundleShortVersionString"
            );
        }
        let required = architectures.get_or_insert_with(|| info.architectures.clone());
        tools::require_slices(required, &info.architectures, &path)?;
        let (sha256, size) = tree_hash(&path)?;
        bundles.push(Bundle {
            id: component.id,
            name: path
                .file_name()
                .and_then(|s| s.to_str())
                .context("non-Unicode .app name")?
                .into(),
            bundle_id: info.identifier,
            sha256,
            size,
            default_selected: component.default_selected,
            label: component.label,
            description: component.description,
        });
        sources.push(path);
    }
    let manifest = Manifest {
        schema_version: 1,
        app_id: cfg.app.id,
        app_name: cfg.app.name,
        app_version: cfg.app.version,
        architectures: architectures.context("missing application architecture")?,
        bundles,
        presentation: cfg.ui.load(base)?,
        updates: cfg.updates,
    };
    manifest.validate()?;
    Ok(Checked {
        manifest,
        sources,
        mode: mac.mode,
    })
}

pub fn check(config: &Path) -> Result<Manifest> {
    Ok(load(config)?.manifest)
}

/// Resolve existing parents before making any directories. In particular,
/// output below a symlink into the input app must not change its signature.
fn destination(directory: &Path) -> Result<PathBuf> {
    ensure!(
        !directory.as_os_str().is_empty(),
        "missing output directory"
    );
    let absolute = std::path::absolute(directory)?;
    let mut existing = absolute.as_path();
    while !existing.try_exists()? {
        existing = existing.parent().context("missing output parent")?;
    }
    ensure!(existing.is_dir(), "output parent must be a directory");
    let suffix = absolute.strip_prefix(existing)?;
    ensure!(
        !suffix
            .components()
            .any(|c| c == std::path::Component::ParentDir),
        "ambiguous output directory"
    );
    let resolved = existing.canonicalize()?.join(suffix);
    ensure!(
        !resolved.ancestors().any(|p| p
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))),
        "cannot write build products inside an application bundle"
    );
    fs::create_dir_all(&resolved)?;
    Ok(resolved)
}

pub fn init(
    directory: &Path,
    app_id: &str,
    name: &str,
    app_version: &str,
    bundle: &Path,
) -> Result<()> {
    #[derive(Serialize)]
    struct InitialConfig {
        schema_version: u32,
        app: App,
        macos: MacConfig,
    }

    ensure!(
        fs::symlink_metadata(bundle)?.is_dir(),
        "expected a real .app directory"
    );
    let bundle = bundle.canonicalize()?;
    let directory = destination(directory)?;
    let config = directory.join("avelin.toml");
    let initial = InitialConfig {
        schema_version: 2,
        app: App {
            id: app_id.into(),
            name: name.into(),
            version: app_version.into(),
            entry: None,
        },
        macos: MacConfig {
            bundle: bundle
                .strip_prefix(&directory)
                .unwrap_or(&bundle)
                .to_path_buf(),
            mode: Mode::Installer,
            architectures: None,
            components: Vec::new(),
        },
    };
    let text = toml::to_string_pretty(&initial)?;
    let checked = inspect(&directory, toml::from_str(&text)?)?;
    crate::build_output::write_new_file(&config, text.as_bytes())?;
    println!(
        "{}",
        serde_json::json!({
            "config": config, "platform": "macos", "mode": checked.mode,
            "architectures": checked.manifest.architectures,
        })
    );
    Ok(())
}

fn stage_installer(checked: &Checked, image: &Path, runtime: Option<PathBuf>) -> Result<()> {
    let runtime = match runtime {
        Some(path) => path,
        None => std::env::current_exe()?.with_file_name("avelin-mac"),
    };
    let runtime = std::path::absolute(runtime)?;
    let manifest = &checked.manifest;
    let slices = tools::executable_slices(&runtime).context("inspect avelin-mac runtime")?;
    tools::require_slices(&manifest.architectures, &slices, &runtime)?;
    let app = image.join("Avelin Installer.app");
    let contents = app.join("Contents");
    let resources = contents.join("Resources");
    fs::create_dir_all(contents.join("MacOS"))?;
    fs::create_dir(&resources)?;
    let executable = contents.join("MacOS/avelin-mac");
    let digest = hash_file(&runtime)?;
    fs::copy(&runtime, &executable)?;
    ensure!(
        hash_file(&executable)? == digest,
        "installer runtime changed during copy"
    );
    tools::write_plist(&contents, &manifest.app_id, &manifest.app_name)?;
    let json = serde_json::to_vec_pretty(manifest)?;
    fs::write(resources.join("manifest.json"), &json)?;
    for (source, bundle) in checked.sources.iter().zip(&manifest.bundles) {
        let directory = resources.join(&bundle.id);
        fs::create_dir(&directory)?;
        copy_bundle(source, &directory.join(&bundle.name))?;
    }
    // No --deep signing: the publisher's original app signatures are immutable.
    tools::sign_installer(&app)?;
    ensure!(
        fs::read(resources.join("manifest.json"))? == json,
        "installer manifest changed"
    );
    Package {
        root: resources,
        manifest: manifest.clone(),
    }
    .verify()?;
    Ok(())
}

pub fn build(config: &Path, output: &Path, runtime: Option<PathBuf>) -> Result<()> {
    ensure!(
        output.extension().is_some_and(|s| s == "dmg"),
        "macOS output must end in .dmg"
    );
    let checked = load(config)?;
    let absolute = std::path::absolute(output)?;
    let parent = destination(absolute.parent().context("output parent")?)?;
    let output = parent.join(absolute.file_name().context("missing output filename")?);
    ensure!(
        !output.try_exists()?,
        "output already exists: {}",
        output.display()
    );
    let stage = tools::Stage::new(&parent)?;
    let image = stage.path.join("image");
    fs::create_dir(&image)?;
    match checked.mode {
        Mode::Drag => {
            ensure!(runtime.is_none(), "drag mode does not use --runtime");
            let bundle = &checked.manifest.bundles[0];
            let destination = image.join(&bundle.name);
            copy_bundle(&checked.sources[0], &destination)?;
            let (hash, size) = tree_hash(&destination)?;
            ensure!(
                hash == bundle.sha256 && size == bundle.size,
                "staged .app changed"
            );
            tools::applications_link(&image)?;
        }
        Mode::Installer => stage_installer(&checked, &image, runtime)?,
    }
    let staged = stage.path.join("output.dmg");
    tools::make_image(&image, &staged)?;
    let sha256 = hash_file(&staged)?;
    // Same filesystem, exclusive publication. A competing creator wins safely.
    fs::hard_link(&staged, &output).context("publish verified DMG without replacing any file")?;
    println!(
        "{}",
        serde_json::json!({
            "platform": "macos", "mode": checked.mode, "setup": output, "sha256": sha256,
            "architectures": checked.manifest.architectures,
            "installer_ad_hoc": checked.mode == Mode::Installer, "notarized": false,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
        schema_version = 2
        [app]
        id = "org.example.app"
        name = "Example"
        version = "1.2.3"
        entry = "windows.exe"
        [macos]
        bundle = "test/Example.app"
    "#;

    #[test]
    fn common_config_routes_to_installer_and_rejects_misspelled_options() {
        let cfg: Config = toml::from_str(BASE).unwrap();
        assert_eq!(cfg.macos.mode, Mode::Installer);
        assert!(cfg.macos.architectures.is_none());
        assert!(toml::from_str::<Config>(&format!("{BASE} architecture = 'x86_64'")).is_err());
        assert!(toml::from_str::<Config>(&format!("{BASE} mode = 'pkg'")).is_err());
    }

    #[test]
    fn drag_mode_cannot_silently_drop_features() {
        for feature in [
            "[updates]\nfeed_url='https://example.org/feed.json'",
            "[[macos.components]]\nid='extra'\nlabel='Extra'\nbundle='Extra.app'",
        ] {
            let cfg = toml::from_str(&format!("{BASE} mode = 'drag'\n{feature}")).unwrap();
            let error = inspect(Path::new("."), cfg).err().unwrap();
            assert!(error.to_string().contains("drag mode cannot"));
        }
    }

    #[test]
    fn every_shipped_app_and_installer_must_cover_the_requested_architectures() {
        let arm = vec!["arm64".into()];
        let universal = vec!["arm64".into(), "x86_64".into()];
        let path = Path::new("Example.app");
        tools::require_slices(&arm, &universal, path).unwrap();
        tools::require_slices(&universal, &universal, path).unwrap();
        assert!(tools::require_slices(&universal, &arm, path).is_err());
        assert!(tools::require_slices(&[], &arm, path).is_err());
        assert!(tools::require_slices(&["arm64".into(), "arm64".into()], &arm, path).is_err());
        assert!(tools::require_slices(&["i386".into()], &["i386".into()], path).is_err());
    }

    #[test]
    fn output_preflight_does_not_create_directories_inside_applications() {
        let fixture = tools::Stage::new(&std::env::temp_dir()).unwrap();
        let app = fixture.path.join("Example.app");
        fs::create_dir(&app).unwrap();
        let forbidden = app.join("Contents/output");
        assert!(destination(&forbidden).is_err());
        assert!(!app.join("Contents").exists());
        #[cfg(unix)]
        {
            let link = fixture.path.join("alias");
            std::os::unix::fs::symlink(&app, &link).unwrap();
            assert!(destination(&link.join("new-directory")).is_err());
            assert!(!app.join("new-directory").exists());
        }
    }

    #[test]
    fn malformed_application_does_not_publish_config_or_image() {
        let fixture = tools::Stage::new(&std::env::temp_dir()).unwrap();
        let app = fixture.path.join("test/Example.app");
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let config = fixture.path.join("avelin.toml");
        let image = fixture.path.join("new/output.dmg");
        let sentinel = app.join("Contents/sentinel");
        fs::write(&sentinel, b"original data").unwrap();
        assert!(init(&fixture.path, "org.example.app", "Example", "1.2.3", &app).is_err());
        assert!(!config.exists());
        fs::write(&config, BASE).unwrap();
        assert!(check(&config).is_err());
        assert!(build(&config, &image, None).is_err());
        assert!(!image.parent().unwrap().exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"original data");
        assert_eq!(fs::read_to_string(&config).unwrap(), BASE);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn init_checks_real_mach_o_identity_and_never_overwrites_the_configuration() {
        let fixture = tools::Stage::new(&std::env::temp_dir()).unwrap();
        let bundle = fixture.path.join("Example.app");
        let binaries = bundle.join("Contents/MacOS");
        fs::create_dir_all(&binaries).unwrap();
        fs::copy(std::env::current_exe().unwrap(), binaries.join("Example")).unwrap();
        let plist = bundle.join("Contents/Info.plist");
        fs::write(
            &plist,
            br#"{
            "CFBundleIdentifier": "org.example.app",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": "1.2.3",
            "CFBundleVersion": "42",
            "CFBundleExecutable": "Example"
        }"#,
        )
        .unwrap();
        let config = fixture.path.join("avelin.toml");
        let create = |id, version| init(&fixture.path, id, "Example", version, &bundle);
        assert!(create("org.example.other", "1.2.3").is_err());
        assert!(create("org.example.app", "9.0.0").is_err());
        assert!(!config.exists());
        create("org.example.app", "1.2.3").unwrap();
        let manifest = check(&config).unwrap();
        assert_eq!(manifest.app_id, "org.example.app");
        assert_eq!(manifest.bundles[0].name, "Example.app");
        let original = fs::read(&config).unwrap();
        assert!(create("org.example.app", "1.2.3").is_err());
        assert_eq!(original, fs::read(&config).unwrap());
        let text = fs::read_to_string(&plist).unwrap();
        fs::write(&plist, text.replace("Example", "../Example")).unwrap();
        assert!(check(&config).is_err());
    }
}
