//! composer.json + composer.lock reading.
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Package {
    pub name: String,
    pub data: Map<String, Value>,
    pub dev: bool,
}

impl Package {
    pub fn str(&self, key: &str) -> Option<&str> {
        self.data.get(key).and_then(Value::as_str)
    }
    pub fn pretty_version(&self) -> &str {
        self.str("version").unwrap_or("")
    }
    pub fn kind(&self) -> &str {
        self.str("type").unwrap_or("library")
    }
    pub fn dist(&self) -> Option<&Map<String, Value>> {
        self.data.get("dist").and_then(Value::as_object)
    }
    pub fn source(&self) -> Option<&Map<String, Value>> {
        self.data.get("source").and_then(Value::as_object)
    }
    /// The reference Composer records: dist reference for dist installs.
    pub fn reference(&self) -> Option<String> {
        let r = |m: Option<&Map<String, Value>>| m.and_then(|m| m.get("reference")).and_then(Value::as_str).map(String::from);
        if self.dist().is_some() {
            r(self.dist()).or_else(|| r(self.source()))
        } else {
            r(self.source())
        }
    }
    pub fn links(&self, key: &str) -> Vec<(String, String)> {
        match self.data.get(key).and_then(Value::as_object) {
            Some(m) => m.iter().map(|(k, v)| (k.to_lowercase(), v.as_str().unwrap_or("").to_string())).collect(),
            None => vec![],
        }
    }
    pub fn autoload(&self, key: &str) -> Map<String, Value> {
        self.data.get(key).and_then(Value::as_object).cloned().unwrap_or_default()
    }
    pub fn bins(&self) -> Vec<String> {
        match self.data.get("bin") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
            _ => vec![],
        }
    }
    /// Metapackages (and Symfony Flex packs, which the Flex plugin installs
    /// the same way) only carry requirements: no files, no install path.
    pub fn has_files(&self) -> bool {
        !matches!(self.kind(), "metapackage" | "symfony-pack")
    }

    /// Key that changes whenever the installed files would change.
    pub fn install_key(&self) -> String {
        format!("{}@{}", self.pretty_version(), self.reference().unwrap_or_default())
    }
}

pub struct Project {
    pub base: PathBuf,
    pub vendor: PathBuf,
    pub json: Map<String, Value>,
    pub root: Package,
    pub packages: Vec<Package>,
    pub content_hash: String,
}

impl Project {
    pub fn load(dir: &Path, dev: bool) -> Result<Project> {
        let base = dir.canonicalize().with_context(|| format!("no such directory {}", dir.display()))?;
        let json: Map<String, Value> = read_json(&base.join("composer.json"))?;
        let lock: Map<String, Value> = read_json(&base.join("composer.lock"))
            .context("composer.lock is required: run `composer update` once to create it")?;
        let config = json.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(v) = config.get("vendor-dir").and_then(Value::as_str) {
            if v.trim_end_matches('/') != "vendor" {
                // shortcut: only the default vendor-dir is supported, add when someone needs it
                bail!("custom vendor-dir \"{v}\" is not supported yet");
            }
        }
        if lock.get("aliases").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            eprintln!("warning: inline aliases in composer.lock are ignored");
        }
        let mut packages = Vec::new();
        for (key, is_dev) in [("packages", false), ("packages-dev", true)] {
            if is_dev && !dev {
                continue;
            }
            for p in lock.get(key).and_then(Value::as_array).into_iter().flatten() {
                let data = p.as_object().cloned().context("bad package entry in composer.lock")?;
                let name = data.get("name").and_then(Value::as_str).context("package without name")?.to_string();
                if data.contains_key("target-dir") {
                    // shortcut: legacy PSR-0 target-dir is not supported
                    bail!("{name} uses target-dir, which is not supported yet");
                }
                packages.push(Package { name, data, dev: is_dev });
            }
        }
        let mut root_data = json.clone();
        let name = json.get("name").and_then(Value::as_str).unwrap_or("__root__").to_string();
        root_data.insert("name".into(), Value::String(name.clone()));
        let root = Package { name, data: root_data, dev: false };
        let content_hash = lock.get("content-hash").and_then(Value::as_str).unwrap_or("").to_string();
        let vendor = base.join("vendor");
        Ok(Project { base, vendor, json, root, packages, content_hash })
    }

    pub fn config(&self, key: &str) -> Option<&Value> {
        self.json.get("config").and_then(|c| c.get(key))
    }

    pub fn base_str(&self) -> String {
        self.base.to_string_lossy().into_owned()
    }
    pub fn vendor_str(&self) -> String {
        self.vendor.to_string_lossy().into_owned()
    }
}

pub fn read_json(path: &Path) -> Result<Map<String, Value>> {
    let raw = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_slice(&raw).with_context(|| format!("invalid JSON in {}", path.display()))
}
