//! Entrypoint embedded in a macOS installer. The package path is always
//! derived from the executable, never from the current directory or an URL.
mod gui;
use anyhow::{Context, Result, ensure};
use avelin_core::Operation;
use avelin_macos::{Package, engine};
use clap::Parser;

#[derive(Parser)]
#[command(about = "Avelin macOS application installer")]
struct Args {
    /// Display the current installation state without making changes.
    #[arg(long,conflicts_with_all=["silent","operation","smoke"])]
    inspect: bool,
    /// Explicit, non-interactive operation.
    #[arg(long, requires = "operation")]
    silent: bool,
    #[arg(long,value_parser=["install","upgrade","modify","repair","recover","uninstall"])]
    operation: Option<String>,
    /// Complete selection, including core (install, upgrade or modify).
    #[arg(long, value_delimiter = ',', requires = "silent")]
    components: Option<Vec<String>>,
    #[arg(long,hide=true,conflicts_with_all=["silent","operation"])]
    smoke: bool,
}

fn run(args: Args) -> Result<()> {
    ensure!(cfg!(target_os = "macos"), "this installer requires macOS");
    let exe = std::env::current_exe()?.canonicalize()?;
    let contents = exe
        .parent()
        .and_then(|p| p.parent())
        .context("missing installer bundle")?;
    let package = Package::load(&contents.join("Resources"))?;
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    ensure!(
        package.manifest.architectures.iter().any(|v| v == arch),
        "this application does not support {arch}"
    );
    let home = std::env::home_dir().context("unknown user home")?;
    ensure!(
        home.is_absolute() && home.parent().is_some(),
        "invalid user home"
    );
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid has no arguments or preconditions.
        ensure!(
            unsafe { geteuid() } != 0,
            "run this current-user installer without sudo"
        );
    }
    let operation = args
        .operation
        .map(|op| serde_json::from_value::<Operation>(op.into()))
        .transpose()?;
    if args.smoke {
        return gui::smoke(package, home);
    }
    if args.inspect {
        println!(
            "{}",
            serde_json::to_string(&engine::inspect(&package, &home)?)?
        );
    } else if args.silent {
        let status = engine::execute(
            &package,
            &home,
            operation.context("missing --operation")?,
            args.components.as_deref(),
            &mut |_, _| Ok(()),
        )?;
        println!("{}", serde_json::to_string(&status)?);
    } else {
        gui::run(package, home, operation)?;
    }
    Ok(())
}
fn main() {
    let args = Args::parse();
    let interactive = !(args.silent || args.inspect || args.smoke);
    if let Err(error) = run(args) {
        eprintln!("{error:#}");
        if interactive && cfg!(target_os = "macos") {
            // Error text is an argument to a fixed script, never script source.
            let _ = std::process::Command::new("/usr/bin/osascript")
                .args([
                    "-e",
                    "on run argv",
                    "-e",
                    "display alert \"Avelin\" message (item 1 of argv) as critical",
                    "-e",
                    "end run",
                    "--",
                ])
                .arg(format!("{error:#}"))
                .status();
        }
        std::process::exit(3);
    }
}
