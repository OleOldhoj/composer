//! Port of Composer's AutoloadGenerator: writes vendor/autoload.php and the
//! vendor/composer/autoload_*.php files, byte-identical to Composer 2.
use crate::classmap;
use crate::php::{self, export_str, find_shortest_path_code, path_code, Key, Val};
use crate::project::{Package, Project};
use anyhow::{Context, Result};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

pub struct Options {
    pub dev: bool,
    pub optimize: bool,
    pub authoritative: bool,
    pub quiet: bool,
}

/// An ordered PHP-style map.
#[derive(Default)]
struct OMap<V> {
    keys: Vec<String>,
    map: HashMap<String, V>,
}

impl<V> OMap<V> {
    fn entry(&mut self, k: &str, default: impl FnOnce() -> V) -> &mut V {
        if !self.map.contains_key(k) {
            self.keys.push(k.to_string());
            self.map.insert(k.to_string(), default());
        }
        self.map.get_mut(k).unwrap()
    }
    /// PHP `$a[$k] = $v`: a new key goes last, an existing key keeps its place
    fn set(&mut self, k: &str, v: V) {
        if !self.map.contains_key(k) {
            self.keys.push(k.to_string());
        }
        self.map.insert(k.to_string(), v);
    }
    fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.keys.iter().map(|k| (k, &self.map[k]))
    }
    /// PHP krsort for non-numeric string keys
    fn krsort(&mut self) {
        self.keys.sort_by(|a, b| b.as_bytes().cmp(a.as_bytes()));
    }
}

struct Autoloads {
    psr0: OMap<Vec<String>>,
    psr4: OMap<Vec<String>>,
    classmap: Vec<String>,
    files: OMap<String>,
    exclude: Vec<String>,
}

/// Composer's PackageSorter::sortPackages: most depended-upon packages first.
fn sort_packages(pkgs: &[&Package]) -> Vec<usize> {
    let mut usage: HashMap<String, Vec<String>> = HashMap::new();
    for p in pkgs {
        for (target, _) in p.links("require") {
            usage.entry(target).or_default().push(p.name.clone());
        }
    }
    fn importance(
        name: &str,
        usage: &HashMap<String, Vec<String>>,
        computing: &mut HashSet<String>,
        computed: &mut HashMap<String, i64>,
    ) -> i64 {
        if let Some(w) = computed.get(name) {
            return *w;
        }
        if computing.contains(name) {
            return 0;
        }
        computing.insert(name.to_string());
        let mut weight = 0;
        if let Some(users) = usage.get(name) {
            for u in users {
                weight -= 1 - importance(u, usage, computing, computed);
            }
        }
        computing.remove(name);
        computed.insert(name.to_string(), weight);
        weight
    }
    let (mut computing, mut computed) = (HashSet::new(), HashMap::new());
    let mut weighted: Vec<(i64, usize)> =
        pkgs.iter().enumerate().map(|(i, p)| (importance(&p.name, &usage, &mut computing, &mut computed), i)).collect();
    weighted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| php::strnatcasecmp(&pkgs[a.1].name, &pkgs[b.1].name)));
    weighted.into_iter().map(|(_, i)| i).collect()
}

fn as_paths(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    }
}

/// Merge root autoload-dev into autoload the way PHP's array_merge_recursive does.
fn root_autoload(root: &Package, dev: bool) -> serde_json::Map<String, Value> {
    let mut a = root.autoload("autoload");
    if dev {
        for (ty, v) in root.autoload("autoload-dev") {
            match (a.get_mut(&ty), v) {
                (Some(Value::Object(dst)), Value::Object(src)) => {
                    for (k, val) in src {
                        match dst.get_mut(&k) {
                            Some(existing) => {
                                let mut merged = as_paths(existing);
                                merged.extend(as_paths(&val));
                                *existing = Value::Array(merged.into_iter().map(Value::String).collect());
                            }
                            None => {
                                dst.insert(k, val);
                            }
                        }
                    }
                }
                (Some(Value::Array(dst)), Value::Array(src)) => dst.extend(src),
                (_, v) => {
                    a.insert(ty, v);
                }
            }
        }
    }
    a
}

fn parse_autoloads(project: &Project, pkgs: &[&Package], dev: bool) -> Autoloads {
    let vendor = project.vendor_str();
    // metapackages still count for the sort order, but have no install path,
    // so no autoload (Composer skips them the same way)
    let order = sort_packages(pkgs);
    // (package, install path, autoload section), root last
    let mut sorted: Vec<(&Package, String, serde_json::Map<String, Value>)> = order
        .iter()
        .filter(|&&i| pkgs[i].has_files())
        .map(|&i| (pkgs[i], format!("{}/{}", vendor, pkgs[i].name), pkgs[i].autoload("autoload")))
        .collect();
    sorted.push((&project.root, String::new(), root_autoload(&project.root, dev)));
    let reversed: Vec<_> = sorted.iter().rev().collect();

    let rel = |install: &str, path: &str| -> String {
        if install.is_empty() {
            if path.is_empty() { ".".to_string() } else { path.to_string() }
        } else {
            format!("{install}/{path}")
        }
    };
    let mut out = Autoloads { psr0: OMap::default(), psr4: OMap::default(), classmap: vec![], files: OMap::default(), exclude: vec![] };
    for (ty, target) in [("psr-0", 0), ("psr-4", 1)] {
        for (_, install, al) in &reversed {
            if let Some(Value::Object(m)) = al.get(ty) {
                for (ns, paths) in m {
                    let ns = ns.trim_start_matches('\\');
                    let map = if target == 0 { &mut out.psr0 } else { &mut out.psr4 };
                    for p in as_paths(paths) {
                        map.entry(ns, Vec::new).push(rel(install, &p));
                    }
                }
            }
        }
    }
    for (_, install, al) in &reversed {
        if let Some(v) = al.get("classmap") {
            for p in iter_values(v) {
                out.classmap.push(rel(install, &p));
            }
        }
    }
    for (pkg, install, al) in &sorted {
        if let Some(v) = al.get("files") {
            for p in iter_values(v) {
                let id = hex::encode(<md5::Md5 as md5::Digest>::digest(format!("{}:{}", pkg.name, p)));
                out.files.set(&id, rel(install, &p));
            }
        }
        if let Some(v) = al.get("exclude-from-classmap") {
            for p in iter_values(v) {
                if let Some(re) = exclude_pattern(project, install, &p) {
                    out.exclude.push(re);
                }
            }
        }
    }
    out.psr0.krsort();
    out.psr4.krsort();
    out
}

/// Values of a JSON list or object, in order (PHP arrays are both).
fn iter_values(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        Value::Object(o) => o.values().filter_map(|x| x.as_str().map(String::from)).collect(),
        Value::String(s) => vec![s.clone()],
        _ => vec![],
    }
}

fn exclude_pattern(project: &Project, install: &str, path: &str) -> Option<String> {
    let collapsed = regex::Regex::new("/+").unwrap().replace_all(&path.replace('\\', "/"), "/").to_string();
    let mut p = regex::escape(collapsed.trim_matches('/'));
    p = p.replace(r"\*\*", ".+?").replace(r"\*", "[^/]+?");
    let mut updir = String::new();
    if let Some(m) = regex::Regex::new(r"^((?:(?:\\\.){1,2}/)+)").unwrap().find(&p) {
        updir = m.as_str().replace(r"\.", ".");
        p = p[m.end()..].to_string();
    }
    let install = if install.is_empty() { project.base_str() } else { install.to_string() };
    let resolved = Path::new(&format!("{install}/{updir}")).canonicalize().ok()?;
    Some(format!("{}/{}($|/)", regex::escape(&resolved.to_string_lossy()), p))
}

/// Classes found per file, kept between runs. Files cloned from the store
/// never change, so they are keyed by package version + path + size and hit
/// even in a fresh vendor/; other files are keyed by path + mtime + size.
#[derive(Default)]
struct ClassCache {
    entries: HashMap<String, Vec<String>>,
    fresh: Vec<(String, Vec<String>)>,
    /// ("/abs/vendor/name/", "name@version@ref")
    packages: Vec<(String, String)>,
}

impl ClassCache {
    fn path() -> std::path::PathBuf {
        crate::install::store_root().with_file_name("classes.json")
    }
    fn load(project: &Project, pkgs: &[&Package]) -> ClassCache {
        let entries = fs::read(Self::path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let packages = pkgs
            .iter()
            .filter(|p| !project.vendor.join(&p.name).symlink_metadata().is_ok_and(|m| m.is_symlink()))
            .map(|p| (format!("{}/{}/", project.vendor_str(), p.name), format!("{}@{}", p.name, p.install_key())))
            .collect();
        ClassCache { entries, fresh: vec![], packages }
    }
    /// File inside a package that was unpacked from an archive (not a
    /// symlinked path repository), so its path is already the real path.
    fn is_plain(&self, file: &str) -> bool {
        self.packages.iter().any(|(prefix, _)| file.starts_with(prefix.as_str()))
    }

    fn key(&self, file: &str) -> Option<String> {
        let meta = fs::metadata(file).ok()?;
        for (prefix, key) in &self.packages {
            if let Some(rel) = file.strip_prefix(prefix.as_str()) {
                // shortcut: a vendor file patched in place with the same size keeps its old entry
                return Some(format!("{key}:{rel}:{}", meta.len()));
            }
        }
        let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
        Some(format!("{file}:{mtime}:{}", meta.len()))
    }
    fn save(mut self) {
        if self.fresh.is_empty() {
            return;
        }
        // shortcut: the cache only grows; delete classes.json to reset it
        self.entries.extend(self.fresh.drain(..));
        let path = Self::path();
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if let Ok(b) = serde_json::to_vec(&self.entries) {
            let _ = fs::create_dir_all(path.parent().unwrap());
            if fs::write(&tmp, b).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
    }
}

struct ClassMap {
    cache: ClassCache,
    map: HashMap<String, String>,
    order: Vec<String>,
    scanned: HashSet<String>,
    ambiguous: Vec<(String, String)>,
    violations: Vec<String>,
}

fn php_files(dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let path = e.path();
        // follow links, like Composer's Finder
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.is_dir() {
            php_files(&path, out);
        } else if matches!(path.extension().and_then(|x| x.to_str()), Some("php" | "inc" | "hh")) {
            out.push(path.to_string_lossy().into_owned());
        }
    }
}

impl ClassMap {
    fn scan(&mut self, project: &Project, path: &str, exclude: Option<&regex::Regex>, psr: Option<(&str, &str)>) {
        let abs = if path.starts_with('/') { path.to_string() } else { format!("{}/{}", project.base_str(), path) };
        let abs = php::normalize_path(&abs);
        let p = Path::new(&abs);
        let mut files = Vec::new();
        if p.is_file() {
            files.push(abs.clone());
        } else if p.is_dir() {
            php_files(p, &mut files);
        } else {
            if psr.is_none() {
                eprintln!("warning: could not scan for classes inside \"{path}\" which does not appear to be a file nor a folder");
            }
            return;
        }
        let files: Vec<(String, String)> = files
            .into_iter()
            .filter_map(|f| {
                let f = php::normalize_path(&f);
                // store clones hold no symlinks: skip realpath() for them
                let real = if self.cache.is_plain(&f) { f.clone() } else { fs::canonicalize(&f).ok()?.to_string_lossy().into_owned() };
                if self.scanned.contains(&real) {
                    return None;
                }
                if let Some(re) = exclude {
                    if re.is_match(&real) || re.is_match(&f) {
                        return None;
                    }
                }
                Some((f, real))
            })
            .collect();
        // parsing is the expensive part: do it on all cores, merge in order
        let cache = &self.cache;
        let parsed: Vec<(Option<String>, bool, Vec<String>)> = files
            .par_iter()
            .map(|(f, _)| {
                let key = cache.key(f);
                if let Some(hit) = key.as_ref().and_then(|k| cache.entries.get(k)) {
                    return (key, false, hit.clone());
                }
                (key, true, fs::read(f).map(|src| classmap::find_classes(&src)).unwrap_or_default())
            })
            .collect();
        let parsed: Vec<Vec<String>> = parsed
            .into_iter()
            .map(|(key, is_new, classes)| {
                if let (Some(k), true) = (key, is_new) {
                    self.cache.fresh.push((k, classes.clone()));
                }
                classes
            })
            .collect();
        for ((file, real), mut classes) in files.into_iter().zip(parsed) {
            if let Some((ns, ty)) = psr {
                classes = self.filter_by_namespace(project, classes, &file, ns, ty, &abs);
                if !classes.is_empty() {
                    self.scanned.insert(real);
                }
            } else {
                self.scanned.insert(real);
            }
            for c in classes {
                match self.map.get(&c) {
                    None => {
                        self.order.push(c.clone());
                        self.map.insert(c, file.clone());
                    }
                    Some(existing) if existing != &file => self.ambiguous.push((c, file.clone())),
                    _ => {}
                }
            }
        }
    }

    fn filter_by_namespace(&mut self, project: &Project, classes: Vec<String>, file: &str, ns: &str, ty: &str, base: &str) -> Vec<String> {
        let sub = &file[base.len() + 1..];
        let real_sub = match sub.rfind('.') {
            Some(i) => &sub[..i],
            None => sub,
        };
        let (mut valid, mut rejected) = (vec![], vec![]);
        for class in classes {
            let sub_path = if ty == "psr-0" {
                if !ns.is_empty() && !class.starts_with(ns) {
                    rejected.push(class);
                    continue;
                }
                match class.rfind('\\') {
                    Some(i) => format!("{}{}", class[..=i].replace('\\', "/"), class[i + 1..].replace('_', "/")),
                    None => class.replace('_', "/"),
                }
            } else {
                let rest = if ns.is_empty() { class.as_str() } else { class.get(ns.len()..).unwrap_or("") };
                rest.replace('\\', "/")
            };
            if sub_path == real_sub { valid.push(class) } else { rejected.push(class) }
        }
        if valid.is_empty() && !file.starts_with(&format!("{}/", project.vendor_str())) {
            let short = file.replacen(&project.base_str(), ".", 1);
            let short_base = base.replacen(&project.base_str(), ".", 1);
            for c in rejected {
                self.violations.push(format!(
                    "Class {c} located in {short} does not comply with {ty} autoloading standard (rule: {ns} => {short_base}). Skipping."
                ));
            }
        }
        valid
    }
}

pub fn dump(project: &Project, pkgs: &[&Package], opts: &Options) -> Result<usize> {
    let base = project.base_str();
    let vendor = project.vendor_str();
    let target = format!("{vendor}/composer");
    fs::create_dir_all(&target)?;
    let optimize = opts.optimize || opts.authoritative;

    // --no-dev: Composer drops packages only reachable through require-dev
    let trace = std::env::var_os("RUSTCOMPOSER_TRACE").is_some();
    let t0 = std::time::Instant::now();
    let tr = |what: &str| if trace { eprintln!("  [{:>6.1} ms] {what}", t0.elapsed().as_secs_f64() * 1000.0) };
    let autoloads = parse_autoloads(project, pkgs, opts.dev);
    tr("parsed autoload rules");
    let vendor_code = find_shortest_path_code(&target, &vendor, true, false);
    let base_code = find_shortest_path_code(&vendor, &base, true, false).replace("__DIR__", "$vendorDir");
    let header = |name: &str| {
        format!("<?php\n\n// {name} @generated by Composer\n\n$vendorDir = {vendor_code};\n$baseDir = {base_code};\n\nreturn array(\n")
    };
    let pc = |p: &str| path_code(&base, &vendor, p);
    // absolute value of a path code, as PHP would evaluate it
    let eval = |code: &str| -> String {
        let lit = |s: &str| s.trim_matches('\'').replace("\\\\", "\\").replace("\\'", "'");
        if let Some(r) = code.strip_prefix("$vendorDir . ") {
            format!("{vendor}{}", lit(r))
        } else if let Some(r) = code.strip_prefix("$baseDir . ") {
            format!("{base}{}", lit(r))
        } else {
            lit(code)
        }
    };

    let mut namespaces = header("autoload_namespaces.php");
    let mut psr0_static: Vec<(String, Vec<String>)> = vec![];
    for (ns, paths) in autoloads.psr0.iter() {
        let codes: Vec<String> = paths.iter().map(|p| pc(p)).collect();
        namespaces.push_str(&format!("    {} => array({}),\n", export_str(ns), codes.join(", ")));
        psr0_static.push((ns.clone(), codes.iter().map(|c| eval(c)).collect()));
    }
    namespaces.push_str(");\n");
    let mut psr4 = header("autoload_psr4.php");
    let mut psr4_static: Vec<(String, Vec<String>)> = vec![];
    for (ns, paths) in autoloads.psr4.iter() {
        let codes: Vec<String> = paths.iter().map(|p| pc(p)).collect();
        psr4.push_str(&format!("    {} => array({}),\n", export_str(ns), codes.join(", ")));
        psr4_static.push((ns.clone(), codes.iter().map(|c| eval(c)).collect()));
    }
    psr4.push_str(");\n");

    // class map
    let exclude = if autoloads.exclude.is_empty() {
        None
    } else {
        Some(regex::Regex::new(&format!("({})", autoloads.exclude.join("|"))).context("bad exclude-from-classmap")?)
    };
    let mut cm = ClassMap { cache: ClassCache::load(project, pkgs), map: HashMap::new(), order: vec![], scanned: HashSet::new(), ambiguous: vec![], violations: vec![] };
    tr("psr files built");
    for dir in &autoloads.classmap {
        let t = std::time::Instant::now();
        cm.scan(project, dir, exclude.as_ref(), None);
        if trace {
            eprintln!("    {:>6.1} ms {dir}", t.elapsed().as_secs_f64() * 1000.0);
        }
    }
    if optimize {
        let mut groups: OMap<Vec<(Vec<String>, &str)>> = OMap::default();
        for (ty, map) in [("psr-4", &autoloads.psr4), ("psr-0", &autoloads.psr0)] {
            for (ns, paths) in map.iter() {
                groups.entry(ns, Vec::new).push((paths.clone(), ty));
            }
        }
        groups.krsort();
        let vendor_excl = format!("{}/", regex::escape(&vendor));
        for (ns, list) in groups.iter() {
            for (paths, ty) in list {
                for dir in paths {
                    let d = php::normalize_path(&if dir.starts_with('/') { dir.clone() } else { format!("{base}/{dir}") });
                    if !Path::new(&d).is_dir() {
                        continue;
                    }
                    let re = if vendor.contains(&format!("{d}/")) {
                        let mut pats = autoloads.exclude.clone();
                        pats.push(vendor_excl.clone());
                        Some(regex::Regex::new(&format!("({})", pats.join("|")))?)
                    } else {
                        exclude.clone()
                    };
                    cm.scan(project, &d, re.as_ref(), Some((ns, ty)));
                }
            }
        }
    }
    if !opts.quiet {
        let noise = regex::Regex::new(r"(?i)/(test|fixture|example|stub)s?/").unwrap();
        for (class, path) in &cm.ambiguous {
            if !noise.is_match(path) {
                eprintln!(
                    "warning: ambiguous class resolution, \"{class}\" was found in both \"{}\" and \"{path}\", the first will be used.",
                    cm.map[class]
                );
            }
        }
        for v in &cm.violations {
            eprintln!("warning: {v}");
        }
    }
    cm.map.insert("Composer\\InstalledVersions".into(), format!("{vendor}/composer/InstalledVersions.php"));
    tr("class map scanned");
    std::mem::take(&mut cm.cache).save();
    let mut classes: Vec<&String> = cm.map.keys().collect();
    classes.sort_by_cached_key(|c| classmap::to_raw_bytes(c));
    let mut classmap_file = header("autoload_classmap.php");
    let mut classmap_static = vec![];
    for c in &classes {
        let code = pc(&cm.map[*c]);
        classmap_file.push_str(&format!("    {} => {},\n", export_str(c), code));
        classmap_static.push(((*c).clone(), eval(&code)));
    }
    classmap_file.push_str(");\n");

    let mut files_static = vec![];
    let files_file = if autoloads.files.keys.is_empty() {
        None
    } else {
        let mut f = header("autoload_files.php");
        let mut seen = HashSet::new();
        for (id, path) in autoloads.files.iter() {
            let code = pc(path);
            if !seen.insert(code.clone()) && !opts.quiet {
                eprintln!("warning: the \"files\" autoload rule {code} is included multiple times");
            }
            f.push_str(&format!("    {} => {},\n", export_str(id), code));
            files_static.push((id.clone(), eval(&code)));
        }
        f.push_str(");\n");
        Some(f)
    };

    // suffix: keep the existing one so the autoloader class name stays stable
    let suffix = fs::read_to_string(format!("{vendor}/autoload.php"))
        .ok()
        .and_then(|c| regex::Regex::new(r"ComposerAutoloaderInit([^:\s]+)::").unwrap().captures(&c).map(|m| m[1].to_string()))
        .or_else(|| project.config("autoloader-suffix").and_then(Value::as_str).map(String::from))
        .unwrap_or_else(|| {
            if project.content_hash.is_empty() {
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(base.as_bytes()))[..32].to_string()
            } else {
                project.content_hash.clone()
            }
        });

    write_if_changed(&format!("{target}/autoload_namespaces.php"), &namespaces)?;
    write_if_changed(&format!("{target}/autoload_psr4.php"), &psr4)?;
    write_if_changed(&format!("{target}/autoload_classmap.php"), &classmap_file)?;
    let _ = fs::remove_file(format!("{target}/include_paths.php"));
    match &files_file {
        Some(f) => write_if_changed(&format!("{target}/autoload_files.php"), f)?,
        None => {
            let _ = fs::remove_file(format!("{target}/autoload_files.php"));
        }
    }
    let statics = Statics { psr0: psr0_static, psr4: psr4_static, classmap: classmap_static, files: files_static };
    tr("classmap file written");
    write_if_changed(&format!("{target}/autoload_static.php"), &static_file(&suffix, &vendor, &base, &statics))?;
    tr("static file written");
    let platform = platform_check(project, pkgs);
    match &platform {
        Some(c) => write_if_changed(&format!("{target}/platform_check.php"), c)?,
        None => {
            let _ = fs::remove_file(format!("{target}/platform_check.php"));
        }
    }
    let to_real = find_shortest_path_code(&vendor, &target, true, false);
    write_if_changed(&format!("{vendor}/autoload.php"), &autoload_file(&to_real, &suffix))?;
    let prepend = if project.config("prepend-autoloader") == Some(&Value::Bool(false)) { "false" } else { "true" };
    let real = autoload_real(&suffix, platform.is_some(), files_file.is_some(), opts.authoritative, prepend);
    write_if_changed(&format!("{target}/autoload_real.php"), &real)?;
    write_if_changed(&format!("{target}/ClassLoader.php"), include_str!("../assets/ClassLoader.php"))?;
    write_if_changed(&format!("{target}/LICENSE"), include_str!("../assets/LICENSE"))?;
    Ok(classes.len())
}

struct Statics {
    psr0: Vec<(String, Vec<String>)>,
    psr4: Vec<(String, Vec<String>)>,
    classmap: Vec<(String, String)>,
    files: Vec<(String, String)>,
}

fn list(paths: &[String]) -> Val {
    Val::Arr(paths.iter().enumerate().map(|(i, p)| (Key::I(i as i64), Val::Str(p.clone()))).collect())
}

/// Group entries by first character, keeping first-seen order (ClassLoader layout).
fn by_first_char(entries: Vec<(String, Val)>) -> Val {
    let mut groups: OMap<Vec<(Key, Val)>> = OMap::default();
    for (k, v) in entries {
        let first = k.chars().next().unwrap().to_string();
        groups.entry(&first, Vec::new).push((Key::S(k), v));
    }
    Val::Arr(groups.keys.iter().map(|g| (Key::S(g.clone()), Val::Arr(groups.map[g].clone()))).collect())
}

fn static_file(suffix: &str, vendor: &str, base: &str, s: &Statics) -> String {
    let mut maps: Vec<(&str, Val)> = vec![];
    if !s.files.is_empty() {
        maps.push(("files", Val::Arr(s.files.iter().map(|(k, v)| (Key::S(k.clone()), Val::Str(v.clone()))).collect())));
    }
    let (fallback4, prefixed4): (Vec<_>, Vec<_>) = s.psr4.iter().partition(|(ns, _)| ns.is_empty());
    if !prefixed4.is_empty() {
        maps.push(("prefixLengthsPsr4", by_first_char(prefixed4.iter().map(|(ns, _)| (ns.clone(), Val::Int(ns.len() as i64))).collect())));
        maps.push(("prefixDirsPsr4", Val::Arr(prefixed4.iter().map(|(ns, p)| (Key::S(ns.clone()), list(p))).collect())));
    }
    if let Some((_, p)) = fallback4.first() {
        maps.push(("fallbackDirsPsr4", list(p)));
    }
    let (fallback0, prefixed0): (Vec<_>, Vec<_>) = s.psr0.iter().partition(|(ns, _)| ns.is_empty());
    if !prefixed0.is_empty() {
        maps.push(("prefixesPsr0", by_first_char(prefixed0.iter().map(|(ns, p)| (ns.clone(), list(p))).collect())));
    }
    if let Some((_, p)) = fallback0.first() {
        maps.push(("fallbackDirsPsr0", list(p)));
    }
    maps.push(("classMap", Val::Arr(s.classmap.iter().map(|(k, v)| (Key::S(k.clone()), Val::Str(v.clone()))).collect())));

    let mut out = format!("<?php\n\n// autoload_static.php @generated by Composer\n\nnamespace Composer\\Autoload;\n\nclass ComposerStaticInit{suffix}\n{{\n");
    let mut init = String::new();
    let vendor_key = format!(" => {}", &export_str(&format!("{vendor}/"))[..vendor.len() + 2]);
    let base_key = format!(" => {}", &export_str(&format!("{base}/"))[..base.len() + 2]);
    let lead = regex::Regex::new(r"(?m)^ *").unwrap();
    let trail = regex::Regex::new(r"(?m) +$").unwrap();
    for (prop, val) in maps {
        // vendor first: it is the longer key, as in PHP's strtr()
        let text = php::var_export(&val)
            .replace(&vendor_key, " => __DIR__ . '/..' . '/")
            .replace(&base_key, " => __DIR__ . '/../..' . '/");
        let text = lead.replace_all(&text, |c: &regex::Captures| format!("    {}{}", &c[0], &c[0]));
        let text = trail.replace_all(text.trim_start(), "");
        out.push_str(&format!("    public static ${prop} = {text};\n\n"));
        if prop != "files" {
            init.push_str(&format!("            $loader->{prop} = ComposerStaticInit{suffix}::${prop};\n"));
        }
    }
    out.push_str(&format!(
        "    public static function getInitializer(ClassLoader $loader)\n    {{\n        return \\Closure::bind(function () use ($loader) {{\n{init}\n        }}, null, ClassLoader::class);\n    }}\n}}\n"
    ));
    out
}

fn autoload_file(to_real: &str, suffix: &str) -> String {
    let last = to_real.chars().last().unwrap();
    let path = if last == '\'' || last == '"' {
        format!("{}/autoload_real.php{}", &to_real[..to_real.len() - 1], last)
    } else {
        format!("{to_real} . '/autoload_real.php'")
    };
    format!(
        r#"<?php

// autoload.php @generated by Composer

if (PHP_VERSION_ID < 50600) {{
    if (!headers_sent()) {{
        header('HTTP/1.1 500 Internal Server Error');
    }}
    $err = 'Composer 2.3.0 dropped support for autoloading on PHP <5.6 and you are running '.PHP_VERSION.', please upgrade PHP or use Composer 2.2 LTS via "composer self-update --2.2". Aborting.'.PHP_EOL;
    if (!ini_get('display_errors')) {{
        if (PHP_SAPI === 'cli' || PHP_SAPI === 'phpdbg') {{
            fwrite(STDERR, $err);
        }} elseif (!headers_sent()) {{
            echo $err;
        }}
    }}
    throw new RuntimeException($err);
}}

require_once {path};

return ComposerAutoloaderInit{suffix}::getLoader();
"#
    )
}

fn autoload_real(suffix: &str, platform: bool, files: bool, authoritative: bool, prepend: &str) -> String {
    let mut f = format!(
        r#"<?php

// autoload_real.php @generated by Composer

class ComposerAutoloaderInit{suffix}
{{
    private static $loader;

    public static function loadClassLoader($class)
    {{
        if ('Composer\Autoload\ClassLoader' === $class) {{
            require __DIR__ . '/ClassLoader.php';
        }}
    }}

    /**
     * @return \Composer\Autoload\ClassLoader
     */
    public static function getLoader()
    {{
        if (null !== self::$loader) {{
            return self::$loader;
        }}

"#
    );
    if platform {
        f.push_str("        require __DIR__ . '/platform_check.php';\n\n");
    }
    f.push_str(&format!(
        r#"        spl_autoload_register(array('ComposerAutoloaderInit{suffix}', 'loadClassLoader'), true, {prepend});
        self::$loader = $loader = new \Composer\Autoload\ClassLoader(\dirname(__DIR__));
        spl_autoload_unregister(array('ComposerAutoloaderInit{suffix}', 'loadClassLoader'));

        require __DIR__ . '/autoload_static.php';
        call_user_func(\Composer\Autoload\ComposerStaticInit{suffix}::getInitializer($loader));

"#
    ));
    if authoritative {
        f.push_str("        $loader->setClassMapAuthoritative(true);\n");
    }
    f.push_str(&format!("        $loader->register({prepend});\n\n"));
    if files {
        f.push_str(&format!(
            r#"        $filesToLoad = \Composer\Autoload\ComposerStaticInit{suffix}::$files;
        $requireFile = \Closure::bind(static function ($fileIdentifier, $file) {{
            if (empty($GLOBALS['__composer_autoload_files'][$fileIdentifier])) {{
                $GLOBALS['__composer_autoload_files'][$fileIdentifier] = true;

                require $file;
            }}
        }}, null, null);
        foreach ($filesToLoad as $fileIdentifier => $file) {{
            $requireFile($fileIdentifier, $file);
        }}

"#
        ));
    }
    f.push_str("        return $loader;\n    }\n}\n");
    f
}

/// platform_check.php with Composer's default "php-only" setting.
fn platform_check(project: &Project, pkgs: &[&Package]) -> Option<String> {
    let mode = project.config("platform-check");
    if mode == Some(&Value::Bool(false)) {
        return None;
    }
    let check_ext = mode == Some(&Value::Bool(true));
    let mut lowest: Option<(u64, u64, u64, bool)> = None;
    let mut need64 = false;
    let mut exts: std::collections::BTreeMap<String, String> = Default::default();
    let mut provided: HashSet<String> = HashSet::new();
    let all: Vec<&Package> = std::iter::once(&project.root).chain(pkgs.iter().copied()).collect();
    for p in &all {
        for (t, _) in p.links("replace").into_iter().chain(p.links("provide")) {
            if let Some(e) = t.strip_prefix("ext-") {
                provided.insert(e.to_string());
            }
        }
    }
    for p in &all {
        if p.dev {
            continue;
        }
        for (target, constraint) in p.links("require") {
            if target == "php" || target == "php-64bit" {
                if let Some(b) = crate::version::lower_bound(&constraint) {
                    if lowest.is_none_or(|l| (b.0, b.1, b.2, !b.3) > (l.0, l.1, l.2, !l.3)) {
                        lowest = Some(b);
                    }
                }
            }
            if target == "php-64bit" {
                need64 = true;
            }
            if check_ext {
                if let Some(e) = target.strip_prefix("ext-") {
                    if provided.contains(e) {
                        continue;
                    }
                    let e = if e == "zend-opcache" { "zend opcache" } else { e };
                    let x = export_str(e);
                    let line = if e == "pcntl" || e == "readline" {
                        format!("PHP_SAPI !== 'cli' || extension_loaded({x}) || $missingExtensions[] = {x};\n")
                    } else {
                        format!("extension_loaded({x}) || $missingExtensions[] = {x};\n")
                    };
                    exts.insert(x, line);
                }
            }
        }
    }
    let mut php = String::new();
    if let Some((a, b, c, incl)) = lowest {
        if (a, b, c) != (0, 0, 0) || !incl {
            let op = if incl { ">=" } else { ">" };
            php = format!(
                "if (!(PHP_VERSION_ID {op} {})) {{\n    $issues[] = 'Your Composer dependencies require a PHP version \"{op} {a}.{b}.{c}\". You are running ' . PHP_VERSION . '.';\n}}\n",
                a * 10000 + b * 100 + c
            );
        }
    }
    if need64 {
        php.push_str("if (PHP_INT_SIZE !== 8) {\n    $issues[] = 'Your Composer dependencies require a 64-bit build of PHP.';\n}\n");
    }
    let mut ext = String::new();
    if !exts.is_empty() {
        ext = format!(
            "$missingExtensions = array();\n{}\nif ($missingExtensions) {{\n    $issues[] = 'Your Composer dependencies require the following PHP extensions to be installed: ' . implode(', ', $missingExtensions) . '.';\n}}\n",
            exts.values().cloned().collect::<String>()
        );
    }
    if php.is_empty() && ext.is_empty() {
        return None;
    }
    Some(format!(
        r#"<?php

// platform_check.php @generated by Composer

$issues = array();

{php}{ext}
if ($issues) {{
    if (!headers_sent()) {{
        header('HTTP/1.1 500 Internal Server Error');
    }}
    if (!ini_get('display_errors')) {{
        if (PHP_SAPI === 'cli' || PHP_SAPI === 'phpdbg') {{
            fwrite(STDERR, 'Composer detected issues in your platform:' . PHP_EOL.PHP_EOL . implode(PHP_EOL, $issues) . PHP_EOL.PHP_EOL);
        }} elseif (!headers_sent()) {{
            echo 'Composer detected issues in your platform:' . PHP_EOL.PHP_EOL . str_replace('You are running '.PHP_VERSION.'.', '', implode(PHP_EOL, $issues)) . PHP_EOL.PHP_EOL;
        }}
    }}
    throw new \RuntimeException(
        'Composer detected issues in your platform: ' . implode(' ', $issues)
    );
}}
"#
    ))
}

pub fn write_if_changed(path: &str, content: &str) -> Result<()> {
    let bytes = classmap::to_raw_bytes(content);
    if fs::read(path).ok().as_deref() == Some(&bytes[..]) {
        return Ok(());
    }
    fs::write(path, bytes).with_context(|| format!("writing {path}"))
}
