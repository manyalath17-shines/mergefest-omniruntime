//! `omnirt`: create, build, run and check OmniRuntime apps.
//!
//! The commands only read arguments and print results. The work is done by the library
//! crates.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use omnirt_bundle::{Bundle, BundleFormat};
use omnirt_host::{ExecutionContext, Storage};
use omnirt_manifest::Capability;
use omnirt_runtime::{App, RunError, RunOptions, Runtime};

mod person;
mod template;

use person::TestPerson;

#[derive(Parser)]
#[command(
    name = "omnirt",
    version,
    about = "Create, build, run and check OmniRuntime apps"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new Rust app in a new folder.
    New {
        /// The app's name: lowercase letters, digits and underscores, such as `mess_menu`.
        name: String,
    },
    /// Check an app folder and pack it into a .omni bundle.
    Build {
        /// The app folder, with app.toml in it.
        #[arg(default_value = ".")]
        app: PathBuf,
        /// Where to write the bundle. Defaults to NAME-VERSION.omni in the app folder.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Bundle format: 1 for tar, 2 for Zstandard-compressed tar.
        #[arg(long, default_value = "1")]
        format: BundleFormat,
    },
    /// Run an app from a .omni bundle or an app folder.
    Run {
        /// A .omni bundle, or an app folder with app.toml in it.
        #[arg(default_value = ".")]
        app: PathBuf,
        /// Allow a capability the app asks for, e.g. `--grant storage` or
        /// `--grant person.full_name`.
        #[arg(long = "grant", value_name = "CAPABILITY")]
        grants: Vec<Capability>,
        /// Run the app as the person in this file, for testing.
        #[arg(long, value_name = "FILE", conflicts_with = "as_person")]
        person: Option<PathBuf>,
        /// Run the app as a ready-made test person.
        #[arg(long = "as", value_name = "PERSON")]
        as_person: Option<TestPerson>,
        /// Run the app this many times. Each run starts with fresh memory; only storage
        /// is kept between runs.
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// Don't print the summary after running.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Check a .omni bundle or an app folder without running it.
    Verify {
        /// A .omni bundle, or an app folder with app.toml in it.
        #[arg(default_value = ".")]
        app: PathBuf,
    },
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::New { name } => new(&name),
        Command::Build {
            app,
            output,
            format,
        } => build(&app, output, format),
        Command::Run {
            app,
            grants,
            person,
            as_person,
            repeat,
            quiet,
        } => context(person.as_deref(), as_person)
            .and_then(|context| run(&app, grants, context, repeat, quiet)),
        Command::Verify { app } => verify(&app),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn new(name: &str) -> Result<()> {
    omnirt_manifest::check_name(name).map_err(anyhow::Error::msg)?;
    template::create(Path::new(name), name)?;
    println!("Created {name}. Next:");
    println!("  cd {name}");
    println!("  cargo build --target wasm32-unknown-unknown --release");
    println!("  omnirt run");
    Ok(())
}

/// Reads an app from a bundle or a folder, then loads it. A folder goes through the same
/// checks as a bundle.
fn open(path: &Path) -> Result<(Bundle, App)> {
    let bundle = if path.is_dir() {
        Bundle::from_dir(path)
            .with_context(|| format!("couldn't read the app in {}", path.display()))?
    } else {
        Bundle::read_path(path).with_context(|| format!("couldn't read {}", path.display()))?
    };
    let app = Runtime::new()?
        .load(&bundle)
        .context("the app can't be loaded")?;
    Ok((bundle, app))
}

fn build(dir: &Path, output: Option<PathBuf>, format: BundleFormat) -> Result<()> {
    if !dir.is_dir() {
        bail!("{} is not an app folder", dir.display());
    }
    // Loading the app first means a bundle that can't run is never written.
    let (bundle, _) = open(dir)?;
    let output = output.unwrap_or_else(|| dir.join(bundle.file_name()));
    bundle.write_to_path_with_format(&output, format)?;
    println!("Built {}", output.display());
    println!("Digest {}", bundle.digest());
    Ok(())
}

/// The execution context from `--person` or `--as`: who the app runs as.
fn context(file: Option<&Path>, test_person: Option<TestPerson>) -> Result<ExecutionContext> {
    Ok(match (file, test_person) {
        (Some(file), _) => ExecutionContext::for_person(person::from_path(file)?),
        (None, Some(test_person)) => ExecutionContext::for_person(test_person.person()),
        (None, None) => ExecutionContext::default(),
    })
}

fn run(
    path: &Path,
    grants: Vec<Capability>,
    context: ExecutionContext,
    repeat: u32,
    quiet: bool,
) -> Result<()> {
    let (_, app) = open(path)?;
    let allowed: BTreeSet<Capability> = grants.into_iter().collect();
    if context.person.is_none() && allowed.iter().any(|c| c.is_data_point()) {
        eprintln!(
            "note: a data point was granted, but there is no person to read it from, so the app gets nothing. Add --person FILE or --as student."
        );
    }
    // One storage for every run, so the app can keep data from one run to the next.
    let storage = Storage::new();

    let mut fuel = 0;
    let mut elapsed = Duration::ZERO;
    let mut granted = None;
    for _ in 0..repeat {
        let options = RunOptions {
            allowed: allowed.clone(),
            storage: storage.clone(),
            context: context.clone(),
            log: Arc::new(|line: &str| println!("{line}")),
        };
        let report = match app.run(options) {
            Ok(report) => report,
            Err(RunError::CapabilityDenied(denied)) => {
                let capability = denied.capability;
                if app.manifest().capabilities.contains(&capability) {
                    bail!("{denied}\nIf you trust this app, allow it with --grant {capability}");
                }
                bail!(
                    "{denied}\nThe app doesn't ask for it: add `{}` under [capabilities] in app.toml",
                    capability.how_to_ask()
                );
            }
            Err(err) => return Err(err.into()),
        };
        fuel += report.fuel_used;
        elapsed += report.elapsed;
        granted = Some(report.granted);
    }

    if let Some(granted) = granted.filter(|_| !quiet) {
        let manifest = app.manifest();
        let person = context
            .person
            .as_ref()
            .map(|p| format!(" Ran as {} (test person).", p.full_name))
            .unwrap_or_default();
        eprintln!(
            "\n{} {} finished in {} ms, using {fuel} fuel. Granted: {granted}.{person}",
            manifest.name,
            manifest.version,
            elapsed.as_millis(),
        );
    }
    Ok(())
}

fn verify(path: &Path) -> Result<()> {
    let (bundle, app) = open(path)?;
    let manifest = app.manifest();
    println!("{} {} is ok", manifest.name, manifest.version);
    if !path.is_dir() {
        println!("Bundle format {}", bundle.format());
    }
    println!("Digest {}", bundle.digest());
    Ok(())
}
