//! vendor/composer/installed.json, installed.php, InstalledVersions.php and
//! vendor/bin proxies, as Composer writes them.
use crate::php::{export_str, find_shortest_path, find_shortest_path_code, strnatcmp};
use crate::project::{Package, Project};
use crate::version::normalize;
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;

const KEY_ORDER: &[&str] = &[
    "name", "version", "version_normalized", "target-dir", "source", "dist", "require", "conflict", "provide",
    "replace", "require-dev", "suggest", "time", "default-branch", "bin", "type", "extra", "installation-source",
    "autoload", "autoload-dev", "notification-url", "include-path", "php-ext", "archive", "scripts", "license",
    "authors", "description", "homepage", "keywords", "repositories", "support", "funding", "abandoned",
    "transport-options",
];

/// install path relative to vendor/composer, as Composer records it
fn rel_install_path(project: &Project, p: &Package) -> String {
    find_shortest_path(&format!("{}/composer", project.vendor_str()), &format!("{}/{}", project.vendor_str(), p.name), true)
}

fn installed_entry(project: &Project, p: &Package) -> Map<String, Value> {
    let mut src = p.data.clone();
    src.insert("version_normalized".into(), Value::String(normalize(p.pretty_version()).unwrap_or_default()));
    src.insert("installation-source".into(), Value::String(if p.dist().is_some() { "dist" } else { "source" }.into()));
    let mut out = Map::new();
    for k in KEY_ORDER {
        if let Some(v) = src.remove(*k) {
            out.insert((*k).into(), v);
        }
    }
    out.extend(src);
    let path = if !p.has_files() { Value::Null } else { Value::String(rel_install_path(project, p)) };
    out.insert("install-path".into(), path);
    out
}

pub fn write(project: &Project, pkgs: &[&Package], dev: bool) -> Result<()> {
    let dir = project.vendor.join("composer");
    fs::create_dir_all(&dir)?;
    let mut sorted: Vec<&&Package> = pkgs.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut dev_names: Vec<&str> = pkgs.iter().filter(|p| p.dev).map(|p| p.name.as_str()).collect();
    dev_names.sort();
    let json = serde_json::json!({
        "packages": sorted.iter().map(|p| Value::Object(installed_entry(project, p))).collect::<Vec<_>>(),
        "dev": dev,
        "dev-package-names": dev_names,
    });
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, serde_json::ser::PrettyFormatter::with_indent(b"    "));
    serde::Serialize::serialize(&json, &mut ser)?;
    buf.push(b'\n');
    crate::autoload::write_if_changed(&dir.join("installed.json").to_string_lossy(), &String::from_utf8(buf)?)?;
    crate::autoload::write_if_changed(&dir.join("installed.php").to_string_lossy(), &installed_php(project, pkgs, dev))?;
    crate::autoload::write_if_changed(&dir.join("InstalledVersions.php").to_string_lossy(), include_str!("../assets/InstalledVersions.php"))?;
    Ok(())
}

/// Root version the way Composer guesses it: composer.json "version", else the
/// git branch, else "1.0.0+no-version-set".
fn root_version(project: &Project) -> (String, Option<String>) {
    if let Some(v) = project.json.get("version").and_then(Value::as_str) {
        return (v.to_string(), None);
    }
    let git = |args: &[&str]| -> Option<String> {
        let o = std::process::Command::new("git").args(args).current_dir(&project.base).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty())
    };
    // shortcut: Composer also maps tags and branch aliases; plain branches cover most apps
    if git(&["rev-parse", "--show-toplevel"]).map(std::path::PathBuf::from) == Some(project.base.clone()) {
        if let (Some(branch), Some(sha)) = (git(&["symbolic-ref", "--short", "HEAD"]), git(&["rev-parse", "HEAD"])) {
            return (format!("dev-{branch}"), Some(sha));
        }
    }
    ("1.0.0+no-version-set".into(), None)
}

#[derive(Default)]
struct Entry {
    fields: Vec<(String, String)>, // already-exported PHP values
    dev: Option<bool>,
    replaced: Vec<String>,
    provided: Vec<String>,
}

fn is_platform(name: &str) -> bool {
    regex::Regex::new(r"(?i)^(?:php(?:-64bit|-ipv6|-zts|-debug)?|hhvm|(?:ext|lib)-[a-z0-9](?:[_.-]?[a-z0-9]+)*|composer(?:-(?:plugin|runtime)-api)?)$")
        .unwrap()
        .is_match(name)
}

fn installed_php(project: &Project, pkgs: &[&Package], dev: bool) -> String {
    let (root_pretty, root_ref) = root_version(project);
    let root_norm = normalize(&root_pretty).unwrap_or_else(|| root_pretty.clone());
    let opt = |v: &Option<String>| v.as_ref().map(|s| export_str(s)).unwrap_or("null".into());
    let root_ref_code = opt(&root_ref);
    let mut versions: BTreeMap<String, Entry> = BTreeMap::new();
    let mut all: Vec<&Package> = pkgs.to_vec();
    all.push(&project.root);
    for p in &all {
        let is_root = p.name == project.root.name && std::ptr::eq(*p, &project.root);
        let (pretty, norm, reference, path) = if is_root {
            (root_pretty.clone(), root_norm.clone(), root_ref_code.clone(), "__DIR__ . '/../../'".to_string())
        } else {
            (
                p.pretty_version().to_string(),
                normalize(p.pretty_version()).unwrap_or_default(),
                opt(&p.reference()),
                if !p.has_files() { "null".into() } else { format!("__DIR__ . {}", export_str(&format!("/{}", rel_install_path(project, p)))) },
            )
        };
        let e = versions.entry(p.name.clone()).or_default();
        e.fields = vec![
            ("pretty_version".into(), export_str(&pretty)),
            ("version".into(), export_str(&norm)),
            ("reference".into(), reference),
            ("type".into(), export_str(p.kind())),
            ("install_path".into(), path),
            ("aliases".into(), "array()".into()),
            ("dev_requirement".into(), if p.dev { "true" } else { "false" }.into()),
        ];
    }
    for p in &all {
        for (kind, links) in [("replaced", p.links("replace")), ("provided", p.links("provide"))] {
            for (target, constraint) in links {
                if is_platform(&target) {
                    continue;
                }
                let e = versions.entry(target).or_default();
                if e.fields.is_empty() {
                    e.dev = Some(match e.dev {
                        None => p.dev,
                        Some(d) => d && p.dev,
                    });
                }
                let c = if constraint == "self.version" { p.pretty_version().to_string() } else { constraint };
                let list = if kind == "replaced" { &mut e.replaced } else { &mut e.provided };
                if !list.contains(&c) {
                    list.push(c);
                }
            }
        }
    }
    let mut out = String::from("<?php return array(\n    'root' => array(\n");
    for (k, v) in [
        ("name", export_str(&project.root.name)),
        ("pretty_version", export_str(&root_pretty)),
        ("version", export_str(&root_norm)),
        ("reference", root_ref_code.clone()),
        ("type", export_str(project.root.kind())),
        ("install_path", "__DIR__ . '/../../'".into()),
        ("aliases", "array()".into()),
        ("dev", if dev { "true" } else { "false" }.into()),
    ] {
        out.push_str(&format!("        '{k}' => {v},\n"));
    }
    out.push_str("    ),\n    'versions' => array(\n");
    // ksort: byte order of package names
    let mut names: Vec<&String> = versions.keys().collect();
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    for name in names {
        let e = &versions[name];
        out.push_str(&format!("        {} => array(\n", export_str(name)));
        for (k, v) in &e.fields {
            out.push_str(&format!("            '{k}' => {v},\n"));
        }
        if e.fields.is_empty() {
            out.push_str(&format!("            'dev_requirement' => {},\n", if e.dev == Some(true) { "true" } else { "false" }));
        }
        for (k, list) in [("replaced", &e.replaced), ("provided", &e.provided)] {
            if list.is_empty() {
                continue;
            }
            let mut l = list.clone();
            l.sort_by(|a, b| strnatcmp(a, b));
            out.push_str(&format!("            '{k}' => array(\n"));
            for (i, c) in l.iter().enumerate() {
                out.push_str(&format!("                {i} => {},\n", export_str(c)));
            }
            out.push_str("            ),\n");
        }
        out.push_str("        ),\n");
    }
    out.push_str("    ),\n);\n");
    out
}

/// vendor/bin proxies for every package binary (Composer's "auto" bin-compat on Linux).
pub fn write_bins(project: &Project, pkgs: &[&Package]) -> Result<usize> {
    let vendor = project.vendor_str();
    let bin_dir = format!("{vendor}/bin");
    let mut count = 0;
    let mut wanted: HashMap<String, ()> = HashMap::new();
    for p in pkgs {
        for bin in p.bins() {
            let bin_path = format!("{vendor}/{}/{bin}", p.name);
            let meta = match fs::metadata(&bin_path) {
                Ok(m) if m.is_file() => m,
                _ => {
                    eprintln!("warning: skipped bin {bin} of {}: file not found in package", p.name);
                    continue;
                }
            };
            fs::create_dir_all(&bin_dir)?;
            let base = bin.rsplit('/').next().unwrap().to_string();
            let link = format!("{bin_dir}/{base}");
            crate::autoload::write_if_changed(&link, &proxy_code(&vendor, &bin_path, &link)?)?;
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&link, fs::Permissions::from_mode(0o755))?;
            let mut perm = meta.permissions();
            perm.set_mode(0o755);
            fs::set_permissions(&bin_path, perm)?;
            wanted.insert(base, ());
            count += 1;
        }
    }
    Ok(count)
}

fn proxy_code(vendor: &str, bin: &str, link: &str) -> Result<String> {
    let bin_path = find_shortest_path(link, bin, false);
    let head: Vec<u8> = fs::read(bin)?.into_iter().take(500).collect();
    let head = String::from_utf8_lossy(&head);
    let re = regex::Regex::new(r"^(#!.*\r?\n)?[\r\n\t ]*<\?php").unwrap();
    if let Some(m) = re.captures(&head) {
        let shebang = m.get(1).map(|s| s.as_str().trim().to_string()).unwrap_or("#!/usr/bin/env php".into());
        let exported = find_shortest_path_code(link, bin, false, true);
        let mut globals = String::from("$GLOBALS['_composer_bin_dir'] = __DIR__;\n");
        globals.push_str(&format!(
            "$GLOBALS['_composer_autoload_path'] = {};\n",
            find_shortest_path_code(link, &format!("{vendor}/autoload.php"), false, true)
        ));
        let is_phpunit = crate::php::normalize_path(bin) == crate::php::normalize_path(&format!("{vendor}/phpunit/phpunit/phpunit"));
        let (mut hack1, mut hack2) = ("", "");
        if is_phpunit {
            globals.push_str(&format!(
                "$GLOBALS['__PHPUNIT_ISOLATION_EXCLUDE_LIST'] = $GLOBALS['__PHPUNIT_ISOLATION_BLACKLIST'] = array(realpath({exported}));\n"
            ));
            hack1 = "'phpvfscomposer://'.";
            hack2 = "\n                $data = str_replace('__DIR__', var_export(dirname($this->realpath), true), $data);\n                $data = str_replace('__FILE__', var_export($this->realpath, true), $data);";
        }
        let (stream, hint) = if m[0].trim() != "<?php" {
            (
                include_str!("../assets/bin_stream_proxy.tpl")
                    .replace("{{HACK1}}", hack1)
                    .replace("{{HACK2}}", hack2)
                    .replace("{{EXPORTED}}", &exported),
                " using a stream wrapper to prevent the shebang from being output on PHP<8\n *".to_string(),
            )
        } else {
            ("\n".to_string(), String::new())
        };
        return Ok(include_str!("../assets/bin_proxy_php.tpl")
            .replace("{{SHEBANG}}", &shebang)
            .replace("{{BINPATH}}", &bin_path)
            .replace("{{STREAMHINT}}", &hint)
            .replace("{{GLOBALS}}", &globals)
            .replace("{{STREAMPROXY}}", &stream)
            .replace("{{EXPORTED}}", &exported));
    }
    let bin_dir = bin_path.rsplit_once('/').map(|x| x.0).unwrap_or(".");
    let bin_file = bin_path.rsplit('/').next().unwrap();
    Ok(include_str!("../assets/bin_proxy_sh.tpl").replace("{{BINDIR}}", &shell_escape(bin_dir)).replace("{{BINFILE}}", bin_file))
}

fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
