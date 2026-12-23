mod build_output;
#[cfg(windows)]
mod components;
#[cfg(windows)]
mod config;
#[cfg(windows)]
mod diagnose;
#[cfg(windows)]
mod init;
#[cfg(any(target_os = "macos", test))]
mod mac;
#[cfg(windows)]
mod native_builder;
mod platform;
mod presentation_config;
#[cfg(windows)]
mod update;
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::{io::Read, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "Avelin native installer builder")]
struct Args {
    /// Defaults to the current system. Use a matching native build host.
    #[arg(long, value_enum, global = true)]
    target: Option<platform::Target>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Create an HTTPS update feed from the original Setup.exe or installer DMG.
    UpdateFeed {
        #[arg(long)]
        setup: PathBuf,
        #[arg(long)]
        setup_url: String,
        #[arg(long, default_value = "stable")]
        channel: String,
        #[arg(long)]
        output: PathBuf,
        /// Windows: create a v2 feed with a patch from this previous Setup.
        #[cfg(windows)]
        #[arg(long, requires_all = ["delta_url","delta_output"])]
        delta_from: Option<PathBuf>,
        #[cfg(windows)]
        #[arg(long, requires = "delta_from")]
        delta_url: Option<String>,
        #[cfg(windows)]
        #[arg(long, requires = "delta_from")]
        delta_output: Option<PathBuf>,
    },
    /// Reconstruct a new Windows Setup offline with a trusted local feed and patch.
    #[cfg(windows)]
    UpdateApply {
        #[arg(long)]
        setup: PathBuf,
        #[arg(long)]
        feed: PathBuf,
        #[arg(long)]
        patch: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Check an installer’s update feed and optionally download a verified newer package.
    UpdateCheck {
        #[arg(long)]
        setup: PathBuf,
        #[arg(long)]
        download: Option<PathBuf>,
    },
    /// Create a checked avelin.toml for existing application files; never copy or run them.
    Init {
        /// Directory in which to create a new avelin.toml (never overwritten).
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        app_id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        app_version: String,
        /// Windows entry relative to the payload directory.
        #[arg(long, required_unless_present = "bundle", conflicts_with = "bundle")]
        entry: Option<String>,
        /// Existing payload directory; relative paths are resolved from the working directory.
        #[arg(long, required_unless_present = "bundle", conflicts_with = "bundle")]
        payload: Option<PathBuf>,
        /// macOS application bundle.
        #[arg(long)]
        bundle: Option<PathBuf>,
    },
    /// Replay decoded backend events through the shared state mapping (no installation).
    Replay {
        /// A JSON array of decoded payloads; this does not authenticate a wire capture.
        #[arg(long)]
        events: PathBuf,
        /// Observed backend exit code, compared with the final event.
        #[arg(long, allow_hyphen_values = true)]
        exit_code: i32,
        /// Treat an interrupted/truncated event stream as Unknown.
        #[arg(long)]
        incomplete_stream: bool,
    },
    /// Read Windows session and process evidence without changing the installation.
    #[cfg_attr(not(windows), command(hide = true))]
    Diagnose {
        #[arg(long)]
        session: PathBuf,
    },
    /// Inspect an interrupted Windows transaction with its original Setup.
    #[cfg_attr(not(windows), command(hide = true))]
    Recover {
        #[arg(long)]
        session: PathBuf,
        /// Original Rust Setup containing the matching runtime and payload.
        #[arg(long)]
        setup: PathBuf,
        /// Explicitly request the default read-only check.
        #[arg(long, conflicts_with = "apply")]
        check: bool,
        /// Apply the recovery decision after validating the retained session.
        #[arg(long)]
        apply: bool,
    },
    /// Validate configuration and existing payload; no compiler/runtime dependency is needed.
    Check {
        #[arg(long)]
        config: PathBuf,
    },
    /// Build a Windows Setup.exe or macOS DMG using matching native components.
    Build {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        runtime: Option<PathBuf>,
        /// Rust worker executable; otherwise resolved beside avelin-cli.exe.
        #[arg(long)]
        rust_worker: Option<PathBuf>,
        /// Windows: write a literal P001 payload for older runtime/worker pairs.
        #[cfg(windows)]
        #[arg(long)]
        legacy_payload: bool,
    },
}
fn main() -> Result<()> {
    let args = Args::parse();
    let target = args.target.unwrap_or_else(platform::Target::native);
    target.require_host()?;
    match args.command {
        #[cfg(windows)]
        Command::UpdateFeed {
            setup,
            setup_url,
            channel,
            output,
            delta_from,
            delta_url,
            delta_output,
        } => update::publish(
            &setup,
            &setup_url,
            &channel,
            &output,
            delta_from
                .as_deref()
                .zip(delta_url.as_deref())
                .zip(delta_output.as_deref())
                .map(|((base, url), path)| (base, url, path)),
        )?,
        #[cfg(windows)]
        Command::UpdateApply {
            setup,
            feed,
            patch,
            output,
        } => {
            let package = avelin_core::updates::apply_local(&setup, &feed, &patch, &output)?;
            println!(
                "{}",
                serde_json::json!({"status":"reconstructed","setup":package.path,"release":package.release})
            );
        }
        #[cfg(windows)]
        Command::UpdateCheck { setup, download } => update::check(&setup, download.as_deref())?,
        #[cfg(windows)]
        Command::Init {
            directory,
            app_id,
            name,
            app_version,
            entry,
            payload,
            bundle: _,
        } => println!(
            "{}",
            serde_json::to_string_pretty(&init::create(init::Options {
                directory,
                app_id,
                name,
                app_version,
                entry: entry.context("Windows init requires --entry and --payload")?,
                payload: payload.context("Windows init requires --payload")?,
            })?)?
        ),
        Command::Replay {
            events,
            exit_code,
            incomplete_stream,
        } => {
            let file = std::fs::File::open(&events).context("open event array")?;
            let mut bytes = Vec::new();
            const LIMIT: usize = 8 * 1024 * 1024;
            file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= LIMIT, "event replay input exceeds 8 MiB");
            let events: Vec<serde_json::Value> = serde_json::from_slice(&bytes)
                .context("events must be a JSON array of decoded backend payloads")?;
            let snapshots = avelin_core::protocol::replay_backend_events(
                &events,
                Some(exit_code),
                !incomplete_stream,
            );
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "mode": "semantic_replay_only",
                    "backend_exit_code": exit_code,
                    "stream_complete": !incomplete_stream,
                    "snapshots": snapshots,
                }))?
            );
        }
        #[cfg(windows)]
        Command::Diagnose { session } => println!(
            "{}",
            serde_json::to_string_pretty(&diagnose::inspect(&session)?)?
        ),
        #[cfg(windows)]
        Command::Recover {
            session,
            setup,
            check: _,
            apply,
        } => {
            avelin_core::reject_reparse(&setup)?;
            avelin_core::reject_reparse(&session)?;
            // Keep ordinary absolute Windows paths: canonicalize adds a verbatim
            // prefix that the Setup path contract deliberately does not accept.
            let setup = std::path::absolute(setup).context("locate original Rust Setup")?;
            let session =
                std::path::absolute(session).context("locate retained recovery session")?;
            ensure!(
                setup.is_file(),
                "--setup must name an existing Setup executable"
            );
            ensure!(
                session.is_dir(),
                "--session must name an existing session directory"
            );
            let mut command = std::process::Command::new(&setup);
            command.args(["--silent", "--operation", "recover", "--recovery-session"]);
            command.arg(&session);
            if apply {
                command.arg("--recovery-apply");
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW; all stdio remains inherited.
            }
            let status = command
                .status()
                .context("run recovery through original Setup")?;
            std::process::exit(status.code().unwrap_or(1));
        }
        #[cfg(windows)]
        Command::Check { config } => {
            let (_, manifest) = config::load(&config)?;
            println!("{}", serde_json::to_string_pretty(&manifest)?);
        }
        #[cfg(windows)]
        Command::Build {
            config,
            output,
            runtime,
            rust_worker,
            legacy_payload,
        } => native_builder::build(&config, &output, runtime, rust_worker, legacy_payload)?,
        #[cfg(target_os = "macos")]
        Command::Init {
            directory,
            app_id,
            name,
            app_version,
            bundle,
            ..
        } => mac::init(
            &directory,
            &app_id,
            &name,
            &app_version,
            &bundle.context("Mac init requires --bundle <application.app>")?,
        )?,
        #[cfg(target_os = "macos")]
        Command::Check { config } => {
            println!("{}", serde_json::to_string_pretty(&mac::check(&config)?)?)
        }
        #[cfg(target_os = "macos")]
        Command::Build {
            config,
            output,
            runtime,
            rust_worker,
        } => {
            ensure!(rust_worker.is_none(), "--rust-worker is Windows-only");
            mac::build(&config, &output, runtime)?;
        }
        #[cfg(target_os = "macos")]
        Command::UpdateFeed {
            setup,
            setup_url,
            channel,
            output,
        } => {
            let release = avelin_macos::update::publish(&setup, &setup_url, &channel)?;
            build_output::write_new_file(&output, &serde_json::to_vec_pretty(&release)?)?;
            println!(
                "{}",
                serde_json::json!({"status":"created","feed":output,"release":release})
            );
        }
        #[cfg(target_os = "macos")]
        Command::UpdateCheck { setup, download } => {
            use avelin_macos::update;
            let manifest = update::inspect_image(&setup)?;
            if let Some(release) = update::check(&manifest)? {
                if let Some(path) = download {
                    update::download(&manifest, &release, &path)?;
                    println!(
                        "{}",
                        serde_json::json!({"status":"downloaded","setup":path,"release":release})
                    );
                } else {
                    println!(
                        "{}",
                        serde_json::json!({"status":"available","release":release})
                    );
                }
            } else {
                println!("{}", serde_json::json!({"status":"up_to_date"}));
            }
        }
        #[cfg(not(windows))]
        _ => anyhow::bail!(
            "For macOS maintenance, run the packaged avelin-mac with --inspect or --silent --operation recover"
        ),
    }
    Ok(())
}

#[cfg(test)]
mod argument_tests {
    use super::*;

    #[test]
    fn build_accepts_only_current_component_options() {
        let parse = |extra: &[&str]| {
            Args::try_parse_from(
                [
                    "avelin-cli",
                    "build",
                    "--config",
                    "avelin.toml",
                    "--output",
                    "Setup.exe",
                ]
                .into_iter()
                .chain(extra.iter().copied()),
            )
        };
        assert!(matches!(
            parse(&[]).unwrap().command,
            Command::Build {
                runtime: None,
                rust_worker: None,
                ..
            }
        ));
        let Command::Build {
            runtime,
            rust_worker,
            ..
        } = parse(&["--runtime", "runtime.exe", "--rust-worker", "worker.exe"])
            .unwrap()
            .command
        else {
            panic!("expected build");
        };
        assert_eq!(runtime, Some(PathBuf::from("runtime.exe")));
        assert_eq!(rust_worker, Some(PathBuf::from("worker.exe")));
        // Removed command-line options must fail instead of silently changing behavior.
        for option in ["--engine", "--bridge", "--nsis"] {
            assert!(parse(&[option, "unused"]).is_err(), "accepted {option}");
        }
    }

    #[test]
    fn recovery_is_read_only_unless_apply_is_explicit() {
        let parse = |extra: &[&str]| {
            Args::try_parse_from(
                [
                    "avelin-cli",
                    "recover",
                    "--session",
                    "session",
                    "--setup",
                    "Setup.exe",
                ]
                .into_iter()
                .chain(extra.iter().copied()),
            )
        };
        assert!(matches!(
            parse(&[]).unwrap().command,
            Command::Recover { apply: false, .. }
        ));
        assert!(matches!(
            parse(&["--apply"]).unwrap().command,
            Command::Recover { apply: true, .. }
        ));
        assert!(parse(&["--check", "--apply"]).is_err());
    }
}
