//! Fetch packages into a global content store, then clone them into vendor/.
//!
//! The store holds each package version unpacked once. vendor/ is filled with
//! copy-on-write clones (reflinks) of those files, so a second project or a
//! re-install never downloads or unzips again and uses no extra disk.
use crate::project::{Package, Project};
use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Serialize, Clone, Debug)]
pub struct Timing {
    pub name: String,
    pub version: String,
    /// "skip" (already installed), "store" (cloned from store), "download", "path", "git"
    pub how: String,
    pub start_ms: f64,
    pub fetched_ms: f64,
    pub unpacked_ms: f64,
    pub done_ms: f64,
    pub bytes: u64,
}

pub struct Options {
    pub offline: bool,
    pub quiet: bool,
}

pub fn store_root() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTCOMPOSER_HOME") {
        return PathBuf::from(p).join("store");
    }
    let home = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or("/tmp".into())).join(".cache"));
    home.join("rustcomposer").join("store")
}

fn store_dir(p: &Package) -> PathBuf {
    let key: String = p
        .install_key()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    store_root().join(&p.name).join(key)
}

/// GitHub's API zipball URL redirects to codeload and counts against the
/// 60 requests/hour anonymous limit; codeload itself has no such limit.
fn download_url(url: &str) -> String {
    let re = regex::Regex::new(r"^https://api\.github\.com/repos/([^/]+)/([^/]+)/zipball/(.+)$").unwrap();
    match re.captures(url) {
        Some(c) => format!("https://codeload.github.com/{}/{}/legacy.zip/{}", &c[1], &c[2], &c[3]),
        None => url.to_string(),
    }
}

/// Install every package of the lock file into vendor/. `previous` maps
/// package name to the install key already present in vendor/.
pub fn install(project: &Project, previous: &HashMap<String, String>, opts: &Options) -> Result<Vec<Timing>> {
    let t0 = Instant::now();
    let ms = |t: Instant| t.duration_since(t0).as_secs_f64() * 1000.0;
    let client = reqwest::blocking::Client::builder()
        .user_agent("rustcomposer/0.1")
        .build()?;
    let timings = Mutex::new(Vec::new());
    let total = project.packages.len();
    let done = std::sync::atomic::AtomicUsize::new(0);

    project.packages.par_iter().try_for_each(|p| -> Result<()> {
        let start = Instant::now();
        let target = project.vendor.join(&p.name);
        let mut t = Timing {
            name: p.name.clone(),
            version: p.pretty_version().to_string(),
            how: String::new(),
            start_ms: ms(start),
            fetched_ms: 0.0,
            unpacked_ms: 0.0,
            done_ms: 0.0,
            bytes: 0,
        };
        let present = target.symlink_metadata().is_ok();
        if !p.has_files() {
            // metapackages only carry requirements, Composer installs no files
            t.how = "meta".into();
        } else if present && previous.get(&p.name) == Some(&p.install_key()) {
            t.how = "skip".into();
        } else {
            if present {
                remove_path(&target)?;
            }
            fs::create_dir_all(target.parent().unwrap())?;
            let dist_type = p.dist().and_then(|d| d.get("type")).and_then(|v| v.as_str()).unwrap_or("");
            if dist_type == "path" {
                link_path_package(project, p, &target)?;
                t.how = "path".into();
            } else if p.dist().is_none() {
                git_install(p, &target, opts)?;
                t.how = "git".into();
            } else {
                let store = store_dir(p);
                if store.is_dir() {
                    t.how = "store".into();
                } else {
                    if opts.offline {
                        bail!("{} {} is not in the local store and --offline is set", p.name, p.pretty_version());
                    }
                    let bytes = fetch_into_store(&client, p, &store, &mut t, &|| ms(Instant::now()))?;
                    t.bytes = bytes;
                    t.how = "download".into();
                }
                t.unpacked_ms = ms(Instant::now());
                clone_tree(&store, &target).with_context(|| format!("cloning {} into vendor", p.name))?;
            }
        }
        t.done_ms = ms(Instant::now());
        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if !opts.quiet {
            progress_line(n, total, &t);
        }
        timings.lock().unwrap().push(t);
        Ok(())
    })?;
    if !opts.quiet && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        eprint!("\r\x1b[2K");
    }
    let mut out = timings.into_inner().unwrap();
    out.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
    Ok(out)
}

fn progress_line(n: usize, total: usize, t: &Timing) {
    let width = 30;
    let filled = n * width / total.max(1);
    let label = match t.how.as_str() {
        "skip" => "\x1b[90munchanged\x1b[0m",
        "store" => "\x1b[36mfrom store\x1b[0m",
        "download" => "\x1b[32mdownloaded\x1b[0m",
        "path" => "\x1b[35mlinked path\x1b[0m",
        _ => "\x1b[33mgit clone\x1b[0m",
    };
    let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    if t.how != "skip" && t.how != "meta" {
        eprintln!(
            "\r\x1b[2K  {label:<22} {} \x1b[90m{} ({:.0} ms)\x1b[0m",
            t.name,
            t.version,
            t.done_ms - t.start_ms
        );
    }
    if tty {
        eprint!("\r\x1b[2K  [{}{}] {n}/{total}", "█".repeat(filled), "░".repeat(width - filled));
        let _ = std::io::stderr().flush();
    }
}

fn fetch_into_store(
    client: &reqwest::blocking::Client,
    p: &Package,
    store: &Path,
    t: &mut Timing,
    now: &dyn Fn() -> f64,
) -> Result<u64> {
    let dist = p.dist().unwrap();
    let url = dist.get("url").and_then(|v| v.as_str()).context("dist without url")?;
    let kind = dist.get("type").and_then(|v| v.as_str()).unwrap_or("zip");
    let mut body = Vec::new();
    let mut last_err = None;
    for attempt in 0..3 {
        match client.get(download_url(url)).send().and_then(|r| r.error_for_status()) {
            Ok(mut r) => {
                body.clear();
                r.read_to_end(&mut body)?;
                last_err = None;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(300 << attempt));
            }
        }
    }
    if let Some(e) = last_err {
        return Err(anyhow!("downloading {} from {url}: {e}", p.name));
    }
    t.fetched_ms = now();
    if let Some(sum) = dist.get("shasum").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        let got = hex::encode(Sha1::digest(&body));
        if !got.eq_ignore_ascii_case(sum) {
            bail!("checksum mismatch for {}: lock says {sum}, download is {got}", p.name);
        }
    }
    let tmp = store.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    match kind {
        "zip" => unzip(&body, &tmp)?,
        "tar" | "tgz" | "tar.gz" => untar(&body, &tmp)?,
        other => bail!("{}: dist type \"{other}\" is not supported", p.name),
    }
    // Composer: an archive holding one single directory is unpacked from inside it
    let entries: Vec<_> = fs::read_dir(&tmp)?.collect::<std::io::Result<_>>()?;
    let content = if entries.len() == 1 && entries[0].file_type()?.is_dir() { entries[0].path() } else { tmp.clone() };
    fs::create_dir_all(store.parent().unwrap())?;
    match fs::rename(&content, store) {
        Ok(()) => {}
        Err(_) if store.is_dir() => {} // another process stored it first
        Err(e) => return Err(e.into()),
    }
    let _ = fs::remove_dir_all(&tmp);
    Ok(body.len() as u64)
}

fn unzip(body: &[u8], dest: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(body))?;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i)?;
        let Some(rel) = f.enclosed_name() else { continue }; // refuses ../ paths
        let out = dest.join(rel);
        let mode = f.unix_mode();
        if f.is_dir() {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        if mode.is_some_and(|m| m & 0o170000 == 0o120000) {
            let mut target = String::new();
            f.read_to_string(&mut target)?;
            let _ = std::os::unix::fs::symlink(target, &out);
            continue;
        }
        let mut w = fs::File::create(&out)?;
        std::io::copy(&mut f, &mut w)?;
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            if m & 0o111 != 0 {
                fs::set_permissions(&out, fs::Permissions::from_mode(0o755))?;
            }
        }
    }
    Ok(())
}

fn untar(body: &[u8], dest: &Path) -> Result<()> {
    let reader: Box<dyn Read> = if body.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::GzDecoder::new(body))
    } else {
        Box::new(body)
    };
    tar::Archive::new(reader).unpack(dest)?;
    Ok(())
}

/// Copy a directory tree using copy-on-write clones where the filesystem
/// supports them (XFS, Btrfs, APFS), plain copies elsewhere.
pub fn clone_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let dst = to.join(entry.file_name());
        if ft.is_dir() {
            clone_tree(&entry.path(), &dst)?;
        } else if ft.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &dst)?;
        } else {
            reflink_copy::reflink_or_copy(entry.path(), &dst)?;
            fs::set_permissions(&dst, entry.metadata()?.permissions())?;
        }
    }
    Ok(())
}

fn link_path_package(project: &Project, p: &Package, target: &Path) -> Result<()> {
    let url = p.dist().and_then(|d| d.get("url")).and_then(|v| v.as_str()).context("path dist without url")?;
    let abs = project.base.join(url).canonicalize().with_context(|| format!("path repository {url} not found"))?;
    let rel = crate::php::find_shortest_path(&target.parent().unwrap().to_string_lossy(), &abs.to_string_lossy(), true);
    std::os::unix::fs::symlink(rel.trim_start_matches("./"), target)?;
    Ok(())
}

fn git_install(p: &Package, target: &Path, opts: &Options) -> Result<()> {
    let src = p.source().context(format!("{} has neither dist nor source", p.name))?;
    let url = src.get("url").and_then(|v| v.as_str()).context("source without url")?;
    let reference = src.get("reference").and_then(|v| v.as_str()).unwrap_or("HEAD");
    if opts.offline {
        bail!("{} needs a git clone and --offline is set", p.name);
    }
    let run = |args: &[&str], dir: Option<&Path>| -> Result<()> {
        let mut c = std::process::Command::new("git");
        c.args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if let Some(d) = dir {
            c.current_dir(d);
        }
        if !c.status()?.success() {
            bail!("git {} failed for {}", args.join(" "), p.name);
        }
        Ok(())
    };
    run(&["clone", "--no-checkout", "--quiet", url, &target.to_string_lossy()], None)?;
    run(&["checkout", "--quiet", reference], Some(target))?;
    Ok(())
}

pub fn remove_path(p: &Path) -> Result<()> {
    let meta = p.symlink_metadata()?;
    if meta.is_dir() {
        fs::remove_dir_all(p)?;
    } else {
        fs::remove_file(p)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn rewrites_github_api_urls() {
        assert_eq!(
            super::download_url("https://api.github.com/repos/brick/math/zipball/2eff"),
            "https://codeload.github.com/brick/math/legacy.zip/2eff"
        );
        assert_eq!(super::download_url("https://example.com/a.zip"), "https://example.com/a.zip");
    }
}
