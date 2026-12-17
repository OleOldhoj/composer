//! RustComposer: a fast, Composer-compatible `install` and `dump-autoload`.
mod autoload;
mod classmap;
mod install;
mod installed;
mod php;
mod project;
mod stamp;
mod version;

use anyhow::{bail, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

const HELP: &str = "RustComposer: fast, Composer-compatible installs

Usage:
  rustcomposer install        [options]   install vendor/ from composer.lock
  rustcomposer dump-autoload  [options]   regenerate the autoloader

Options:
  --no-dev                     skip require-dev packages
  -o, --optimize-autoloader    build a full class map
  -a, --classmap-authoritative only load classes from the class map
  --offline                    never use the network (packages must be in the store)
  --link-mode <clone|hardlink> how vendor/ gets files from the store (default: clone;
                               hardlink is faster, but in-place edits reach the store)
  -d, --working-dir <dir>      project directory (default: current)
  -q, --quiet                  no progress output
  -V, --version                print version
";

struct Args {
    cmd: String,
    dev: bool,
    optimize: bool,
    authoritative: bool,
    offline: bool,
    quiet: bool,
    dir: PathBuf,
}

fn parse_args() -> Result<Args> {
    let mut a = Args {
        cmd: String::new(),
        dev: true,
        optimize: false,
        authoritative: false,
        offline: false,
        quiet: false,
        dir: PathBuf::from("."),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--no-dev" => a.dev = false,
            "--dev" => a.dev = true,
            "-o" | "--optimize" | "--optimize-autoloader" => a.optimize = true,
            "-a" | "--classmap-authoritative" => a.authoritative = true,
            "--offline" => a.offline = true,
            "-q" | "--quiet" | "--no-progress" => a.quiet = true,
            "-n" | "--no-interaction" | "--no-scripts" | "--prefer-dist" => {}
            "-d" | "--working-dir" => a.dir = PathBuf::from(it.next().unwrap_or_default()),
            "--link-mode" => set_link_mode(&it.next().unwrap_or_default())?,
            s if s.starts_with("--link-mode=") => set_link_mode(&s[12..])?,
            "-V" | "--version" => {
                println!("RustComposer {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            s if s.starts_with("--working-dir=") => a.dir = PathBuf::from(&s[14..]),
            s if !s.starts_with('-') && a.cmd.is_empty() => a.cmd = s.to_string(),
            s => bail!("unknown option {s}\n\n{HELP}"),
        }
    }
    Ok(a)
}

fn set_link_mode(mode: &str) -> Result<()> {
    if !["clone", "hardlink"].contains(&mode) {
        bail!("--link-mode must be clone or hardlink");
    }
    // read once by install::link_mode(), before any worker starts
    unsafe { std::env::set_var("RUSTCOMPOSER_LINK_MODE", mode) };
    Ok(())
}

fn main() {
    // rayon workers clone deep directory trees recursively: give them room
    let _ = rayon::ThreadPoolBuilder::new().stack_size(8 << 20).build_global();
    if let Err(e) = run() {
        eprintln!("\x1b[31merror:\x1b[0m {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = parse_args()?;
    let t0 = Instant::now();
    let project = project::Project::load(&args.dir, args.dev)?;
    let cfg_bool = |k: &str| project.config(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let optimize = args.optimize || cfg_bool("optimize-autoloader");
    let authoritative = args.authoritative || cfg_bool("classmap-authoritative");
    let pkgs: Vec<&project::Package> = project.packages.iter().collect();
    match args.cmd.as_str() {
        "install" | "i" => {
            let previous = previous_install(&project);
            remove_stale(&project, &previous)?;
            if !args.quiet {
                eprintln!("Installing {} packages from composer.lock", pkgs.len());
            }
            let timings = install::install(&project, &previous, &install::Options { offline: args.offline, quiet: args.quiet })?;
            let unchanged = timings.iter().all(|t| t.how == "skip" || t.how == "meta");
            let stamp = stamp::compute(&project, &[args.dev, optimize, authoritative]);
            if unchanged && stamp::matches(&project, &stamp) {
                if !args.quiet {
                    eprintln!("\x1b[32m✓\x1b[0m nothing changed, vendor/ is up to date ({:.0} ms)", t0.elapsed().as_secs_f64() * 1000.0);
                }
                return Ok(());
            }
            installed::write(&project, &pkgs, args.dev)?;
            let bins = installed::write_bins(&project, &pkgs)?;
            let t_auto = Instant::now();
            let classes = autoload::dump(&project, &pkgs, &autoload::Options { dev: args.dev, optimize, authoritative, quiet: args.quiet })?;
            stamp::save(&project, &stamp::compute(&project, &[args.dev, optimize, authoritative]));
            if !args.quiet {
                let count = |h: &str| timings.iter().filter(|t| t.how == h).count();
                eprintln!(
                    "\x1b[32m✓\x1b[0m {} packages ({} downloaded, {} from store, {} unchanged), {bins} bins, autoloader with {classes} classes in {:.0} ms",
                    timings.len(),
                    count("download"),
                    count("store"),
                    count("skip"),
                    t_auto.elapsed().as_secs_f64() * 1000.0
                );
                eprintln!("  total {:.2} s", t0.elapsed().as_secs_f64());
            }
        }
        "dump-autoload" | "dumpautoload" => {
            let classes = autoload::dump(&project, &pkgs, &autoload::Options { dev: args.dev, optimize, authoritative, quiet: args.quiet })?;
            if !args.quiet {
                eprintln!("\x1b[32m✓\x1b[0m autoloader with {classes} classes in {:.0} ms", t0.elapsed().as_secs_f64() * 1000.0);
            }
        }
        "" => print!("{HELP}"),
        other => bail!("command \"{other}\" is not supported yet (use composer for it)"),
    }
    Ok(())
}

/// name -> install key of what vendor/ holds now, from installed.json.
fn previous_install(project: &project::Project) -> HashMap<String, String> {
    let path = project.vendor.join("composer/installed.json");
    let Ok(json) = project::read_json(&path) else { return HashMap::new() };
    let list = json.get("packages").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    list.into_iter()
        .filter_map(|v| {
            let data = v.as_object()?.clone();
            let name = data.get("name")?.as_str()?.to_string();
            Some((name.clone(), project::Package { name, data, dev: false }.install_key()))
        })
        .collect()
}

/// Remove packages that are no longer in the lock file.
fn remove_stale(project: &project::Project, previous: &HashMap<String, String>) -> Result<()> {
    for name in previous.keys() {
        if project.packages.iter().any(|p| &p.name == name) {
            continue;
        }
        let dir = project.vendor.join(name);
        if dir.symlink_metadata().is_ok() {
            install::remove_path(&dir)?;
        }
        if let Some(parent) = dir.parent() {
            let _ = std::fs::remove_dir(parent); // only succeeds when empty
        }
    }
    Ok(())
}
