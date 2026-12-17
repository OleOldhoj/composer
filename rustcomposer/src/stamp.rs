//! Fingerprint of everything the generated vendor/composer files depend on.
//! When it matches the last run and no package changed, `install` has
//! nothing to do. Composer regenerates the autoloader every time.
use crate::project::Project;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

fn stamp_file(project: &Project) -> PathBuf {
    let id = hex::encode(Sha256::digest(project.base_str().as_bytes()));
    crate::install::store_root().with_file_name("stamps").join(&id[..32])
}

/// mtimes of every file and directory below `p` (new, removed or edited
/// files all change one of them).
fn walk_mtimes(p: &Path, h: &mut Sha256) {
    let Ok(meta) = fs::metadata(p) else { return };
    if let Ok(m) = meta.modified() {
        h.update(p.to_string_lossy().as_bytes());
        h.update(format!("{m:?}{}", meta.len()).as_bytes());
    }
    if meta.is_dir() {
        if let Ok(rd) = fs::read_dir(p) {
            let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for e in entries {
                walk_mtimes(&e, h);
            }
        }
    }
}

pub fn compute(project: &Project, flags: &[bool]) -> String {
    let mut h = Sha256::new();
    h.update(env!("CARGO_PKG_VERSION"));
    h.update(format!("{flags:?}"));
    for f in ["composer.json", "composer.lock"] {
        h.update(fs::read(project.base.join(f)).unwrap_or_default());
    }
    // the generated files themselves: catches another tool rewriting them
    for f in ["autoload.php", "composer/autoload_static.php", "composer/autoload_classmap.php", "composer/installed.php"] {
        h.update(fs::read(project.vendor.join(f)).unwrap_or_default());
    }
    // source trees that are scanned or can change under us: the root package
    // and symlinked path packages
    let mut roots: Vec<(PathBuf, serde_json::Value)> = vec![];
    for key in ["autoload", "autoload-dev"] {
        if let Some(a) = project.json.get(key) {
            roots.push((project.base.clone(), a.clone()));
        }
    }
    for p in &project.packages {
        let dir = project.vendor.join(&p.name);
        if dir.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            if let Some(a) = p.data.get("autoload") {
                roots.push((dir, a.clone()));
            }
        }
    }
    for (base, autoload) in roots {
        for (_, rules) in autoload.as_object().into_iter().flatten() {
            let paths: Vec<String> = match rules {
                serde_json::Value::Object(m) => m.values().flat_map(strings).collect(),
                other => strings(other),
            };
            for p in paths {
                walk_mtimes(&base.join(p), &mut h);
            }
        }
    }
    hex::encode(h.finalize())
}

fn strings(v: &serde_json::Value) -> Vec<String> {
    match v {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    }
}

pub fn matches(project: &Project, stamp: &str) -> bool {
    project.vendor.join("autoload.php").is_file() && fs::read_to_string(stamp_file(project)).is_ok_and(|s| s == stamp)
}

pub fn save(project: &Project, stamp: &str) {
    let f = stamp_file(project);
    let _ = fs::create_dir_all(f.parent().unwrap());
    let _ = fs::write(f, stamp);
}
