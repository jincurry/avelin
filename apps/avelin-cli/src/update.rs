//! Publisher feed generation and explicit read-only update discovery.
use anyhow::{Context, Result, ensure};
use avelin_core::{reject_reparse, updates};
use std::path::Path;

pub fn publish(
    setup: &Path,
    setup_url: &str,
    channel: &str,
    output: &Path,
    delta: Option<(&Path, &str, &Path)>,
) -> Result<()> {
    let mut release = updates::release_for_setup(setup, setup_url, channel)?;
    let output = std::path::absolute(output)?;
    reject_reparse(&output)?;
    ensure!(
        output.parent().is_some_and(Path::is_dir),
        "feed output parent must exist"
    );
    ensure!(!output.try_exists()?, "feed already exists");
    if let Some((previous, url, patch)) = delta {
        ensure!(
            !avelin_core::same_windows_name(
                &std::path::absolute(patch)?.to_string_lossy(),
                &output.to_string_lossy()
            ),
            "feed and patch outputs overlap"
        );
        updates::publish_delta(&mut release, previous, setup, url, patch)?;
    }
    let mut bytes = serde_json::to_vec_pretty(&release)?;
    bytes.push(b'\n');
    crate::build_output::write_new_file(&output, &bytes)?;
    println!(
        "{}",
        serde_json::json!({ "status": "created", "feed": output, "release": release })
    );
    Ok(())
}

/// `setup` is a local, publisher-supplied package whose embedded configuration
/// binds the feed and product. A URL from the command line cannot replace it.
pub fn check(setup: &Path, download: Option<&Path>) -> Result<()> {
    reject_reparse(setup)?;
    let manifest =
        avelin_core::embedded_manifest(setup)?.context("Setup has no embedded Avelin package")?;
    let config = manifest
        .updates
        .as_ref()
        .context("this package has no online update feed")?;
    let release = updates::check(config, &manifest.app_id, &manifest.app_version)?;
    match (release, download) {
        (Some(release), Some(destination)) => {
            let package = updates::download_using(
                &release,
                destination,
                updates::Base::Setup(setup),
                &std::sync::atomic::AtomicBool::new(false),
            )?;
            println!(
                "{}",
                serde_json::json!({ "status": "downloaded", "transfer":package.transfer,"setup": package.path, "release": package.release })
            );
        }
        (Some(release), None) => println!(
            "{}",
            serde_json::json!({ "status": "available", "release": release })
        ),
        (None, _) => println!("{}", serde_json::json!({ "status": "up_to_date" })),
    }
    Ok(())
}
