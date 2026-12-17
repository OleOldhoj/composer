//! Safety and quality checks: security advisories, the live website,
//! committed secrets, PHPStan, and a recommended composer.json.
use crate::project::{Package, Project};
use crate::version::normalize;
use serde::Serialize;
use serde_json::{Map, Value};
use std::time::Duration;

#[derive(Serialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

#[derive(Serialize, Clone, Debug)]
pub struct Finding {
    pub severity: Severity,
    pub category: String,
    pub title: String,
    pub detail: String,
    pub fix: String,
    pub location: String,
}

/// `extra.rustcomposer` in composer.json.
#[derive(Default, Debug)]
pub struct Settings {
    pub email: Option<String>,
    pub website: Option<String>,
    pub free_security_scan_trial: bool,
    pub report: String,
    pub security_alerts: String,
    pub checks: Vec<String>,
    pub recommend: bool,
    pub send_via: String,
}

impl Settings {
    pub fn load(project: &Project) -> Settings {
        Settings::from_json(&project.json)
    }
    pub fn from_json(json: &Map<String, Value>) -> Settings {
        let empty = Map::new();
        let s = json.get("extra").and_then(|e| e.get("rustcomposer")).and_then(Value::as_object).unwrap_or(&empty);
        let st = |k: &str| s.get(k).and_then(Value::as_str).map(String::from);
        Settings {
            email: st("email"),
            website: st("website"),
            free_security_scan_trial: s.get("free-security-scan-trial").and_then(Value::as_bool).unwrap_or(false),
            report: st("report").unwrap_or("weekly".into()),
            security_alerts: st("security-alerts").unwrap_or("immediately".into()),
            checks: s
                .get("checks")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_else(|| ["advisories", "website", "secrets", "phpstan"].map(String::from).to_vec()),
            recommend: s.get("recommend-composer-json").and_then(Value::as_bool).unwrap_or(true),
            send_via: st("send-via").unwrap_or("rustmigrate".into()),
        }
    }
    pub fn wants(&self, check: &str) -> bool {
        self.checks.iter().any(|c| c == check)
    }
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("rustcomposer/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(8))
        .build()
        .expect("http client")
}

// ---------- versions and constraints (for advisory matching) ----------

/// (numbers, stability rank, stability number); None for dev branches.
fn parse_version(v: &str) -> Option<(Vec<u64>, u8, u64)> {
    let n = normalize(v)?;
    if n.starts_with("dev-") {
        return None;
    }
    let (nums, stab) = n.split_once('-').unwrap_or((&n, ""));
    let nums: Vec<u64> = nums.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    let digits: String = stab.chars().filter(|c| c.is_ascii_digit()).collect();
    let rank = match stab.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') {
        "dev" => 0,
        "alpha" => 1,
        "beta" => 2,
        "RC" => 3,
        "" => 4,
        _ => 5, // patch
    };
    Some((nums, rank, digits.parse().unwrap_or(0)))
}

fn cmp_versions(a: &(Vec<u64>, u8, u64), b: &(Vec<u64>, u8, u64)) -> std::cmp::Ordering {
    let len = a.0.len().max(b.0.len());
    for i in 0..len {
        let o = a.0.get(i).unwrap_or(&0).cmp(b.0.get(i).unwrap_or(&0));
        if o.is_ne() {
            return o;
        }
    }
    (a.1, a.2).cmp(&(b.1, b.2))
}

/// Does `version` satisfy a constraint like ">=13.0.0,<13.46.0|<12.77.0"?
pub fn satisfies(version: &str, constraint: &str) -> bool {
    let Some(v) = parse_version(version) else { return false };
    constraint.split('|').filter(|s| !s.trim().is_empty()).any(|alt| {
        alt.split([',', ' ']).filter(|s| !s.is_empty()).all(|atom| atom_matches(&v, atom.trim()))
    })
}

fn atom_matches(v: &(Vec<u64>, u8, u64), atom: &str) -> bool {
    if atom == "*" {
        return true;
    }
    let (op, ver) = ["<=", ">=", "!=", "==", "<", ">", "=", "^", "~"]
        .iter()
        .find_map(|op| atom.strip_prefix(op).map(|r| (*op, r.trim())))
        .unwrap_or(("=", atom));
    let Some(t) = parse_version(ver) else { return false };
    let o = cmp_versions(v, &t);
    match op {
        "<" => o.is_lt(),
        "<=" => o.is_le(),
        ">" => o.is_gt(),
        ">=" => o.is_ge(),
        "!=" => o.is_ne(),
        "^" | "~" => {
            // ^1.2.3 -> <2; ~1.2.3 -> <1.3; ~1.2 -> <2
            let parts = ver.trim_start_matches('v').split('.').count();
            let mut upper = t.0.clone();
            let idx = if op == "^" { upper.iter().position(|&x| x != 0).unwrap_or(0) } else { parts.saturating_sub(2) };
            upper.truncate(idx + 1);
            upper[idx] += 1;
            o.is_ge() && cmp_versions(v, &(upper, 0, 0)).is_lt()
        }
        _ => o.is_eq(),
    }
}

// ---------- security advisories ----------

pub fn advisories(pkgs: &[&Package]) -> Result<Vec<Finding>, String> {
    // package names are [a-z0-9_.-/]: only "/" needs encoding
    let body: Vec<String> = pkgs.iter().map(|p| format!("packages%5B%5D={}", p.name.replace('/', "%2F"))).collect();
    let resp: Value = client()
        .post("https://packagist.org/api/security-advisories/")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body.join("&"))
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.bytes())
        .map_err(|e| format!("could not reach packagist.org: {e}"))
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| format!("bad answer from packagist.org: {e}")))?;
    let mut out = vec![];
    for p in pkgs {
        let list = resp.get("advisories").and_then(|a| a.get(&p.name)).and_then(Value::as_array);
        for adv in list.into_iter().flatten() {
            let affected = adv.get("affectedVersions").and_then(Value::as_str).unwrap_or("");
            if !satisfies(p.pretty_version(), affected) {
                continue;
            }
            let sev = match adv.get("severity").and_then(Value::as_str).unwrap_or("medium") {
                "critical" => Severity::Critical,
                "high" => Severity::High,
                "low" => Severity::Low,
                _ => Severity::Medium,
            };
            let title = adv.get("title").and_then(Value::as_str).unwrap_or("security advisory");
            let link = adv.get("link").and_then(Value::as_str).unwrap_or("");
            out.push(Finding {
                severity: sev,
                category: "security".into(),
                title: format!("{} {}: {title}", p.name, p.pretty_version()),
                detail: format!("Affected versions: {affected}. {link}"),
                fix: format!("composer update {} --with-dependencies", p.name),
                location: format!("composer.lock: {}", p.name),
            });
        }
        if let Some(a) = p.data.get("abandoned") {
            let repl = a.as_str().map(|r| format!(" Use {r} instead.")).unwrap_or_default();
            out.push(Finding {
                severity: Severity::Low,
                category: "maintenance".into(),
                title: format!("{} is abandoned", p.name),
                detail: format!("No more fixes, including security fixes, will be released.{repl}"),
                fix: a.as_str().map(|r| format!("composer require {r} && composer remove {}", p.name)).unwrap_or("find a maintained alternative".into()),
                location: format!("composer.lock: {}", p.name),
            });
        }
    }
    out.sort_by(|a, b| a.severity.cmp(&b.severity));
    Ok(out)
}

// ---------- the live website ----------

const NGINX_DOTFILES: &str = "location ~ /\\.(?!well-known) { deny all; }";

pub fn website(url: &str) -> Vec<Finding> {
    let base = url.trim_end_matches('/').to_string();
    let c = client();
    let get = |path: &str| -> Option<(u16, String)> {
        let r = c.get(format!("{base}{path}")).send().ok()?;
        let status = r.status().as_u16();
        let body: String = r.text().ok()?.chars().take(200_000).collect();
        Some((status, body))
    };
    let mut out = vec![];
    let mut add = |sev, title: &str, detail: &str, fix: &str, path: &str| {
        out.push(Finding {
            severity: sev,
            category: "website".into(),
            title: title.into(),
            detail: detail.into(),
            fix: fix.into(),
            location: format!("{base}{path}"),
        });
    };
    let env_re = regex::Regex::new(r"(?m)^\s*(APP_KEY|DB_PASSWORD|DB_HOST|DATABASE_URL|MAIL_PASSWORD|AWS_SECRET_ACCESS_KEY|APP_SECRET|STRIPE_SECRET)\s*=").unwrap();
    // (path, test, severity, title, detail, fix)
    type Test = fn(&str) -> bool;
    let probes: Vec<(&str, Box<dyn Fn(&str) -> bool>, Severity, &str, &str, String)> = vec![
        ("/.env", Box::new(move |b: &str| env_re.is_match(b)), Severity::Critical,
         ".env is public", "Anyone can read your database password, APP_KEY and other secrets.",
         format!("Point the web root at public/ (not the project root) and block dotfiles: {NGINX_DOTFILES}")),
        ("/.git/config", Box::new(|b: &str| b.contains("[core]")), Severity::Critical,
         ".git is public", "Your full source code and history can be downloaded.",
         format!("Block dotfiles in the web server: {NGINX_DOTFILES}")),
        ("/vendor/composer/installed.json", Box::new(|b: &str| b.contains("\"packages\"")), Severity::High,
         "vendor/ is reachable from the web", "Library files can be requested directly; some contain dangerous test scripts.",
         "Point the web root at public/ so vendor/ is outside it.".into()),
        ("/composer.lock", Box::new(|b: &str| b.contains("\"content-hash\"")), Severity::Medium,
         "composer.lock is public", "It lists every package and exact version, telling attackers which holes to try.",
         "Point the web root at public/ so project files are outside it.".into()),
        ("/storage/logs/laravel.log", Box::new(|b: &str| b.contains(".ERROR:") || b.contains(".INFO:")), Severity::High,
         "Laravel log file is public", "Logs show errors, file paths and sometimes passwords or tokens.",
         "Point the web root at public/.".into()),
        ("/phpinfo.php", Box::new(|b: &str| b.contains("phpinfo()") || b.contains("<title>PHP ")), Severity::High,
         "phpinfo() page is public", "It shows the full server configuration and environment variables.",
         "Delete phpinfo.php from the server.".into()),
        ("/_ignition/health-check", Box::new(|b: &str| b.contains("can_execute_commands")), Severity::Critical,
         "Laravel Ignition is reachable in production", "Debug mode with Ignition has allowed remote code execution (CVE-2021-3129).",
         "Set APP_DEBUG=false in production and run composer install --no-dev.".into()),
        ("/_profiler", Box::new(|b: &str| b.contains("Symfony Profiler")), Severity::High,
         "Symfony profiler is public", "It shows requests, queries, environment and secrets.",
         "Set APP_ENV=prod and install with --no-dev.".into()),
        ("/vendor/", Box::new(|b: &str| b.contains("Index of /")), Severity::Medium,
         "Directory listing is on", "Folders list their files.", "Turn off autoindex / Options -Indexes.".into()),
    ];
    let _: Option<Test> = None;
    for (path, test, sev, title, detail, fix) in probes {
        if let Some((200, body)) = get(path) {
            if test(&body) {
                add(sev, title, detail, &fix, path);
            }
        }
    }
    if let Ok(r) = c.get(&base).send() {
        let h = r.headers();
        if let Some(p) = h.get("x-powered-by").and_then(|v| v.to_str().ok()).filter(|v| v.contains("PHP/")) {
            add(Severity::Low, "PHP version is announced", &format!("X-Powered-By: {p} tells attackers your exact PHP version."),
                "Set expose_php = Off in php.ini.", "");
        }
        if base.starts_with("https://") && h.get("strict-transport-security").is_none() {
            add(Severity::Low, "No HSTS header", "Browsers may still connect over plain HTTP first.",
                "add_header Strict-Transport-Security \"max-age=31536000\" always;", "");
        }
    } else {
        add(Severity::Info, "Website not reachable", "The site in extra.rustcomposer.website did not answer.", "Check the URL.", "");
    }
    if base.starts_with("http://") {
        add(Severity::Medium, "Website uses plain HTTP", "Logins and cookies travel unencrypted.", "Use HTTPS (Let's Encrypt is free).", "");
    }
    out.sort_by(|a, b| a.severity.cmp(&b.severity));
    out
}

// ---------- secrets committed in the project ----------

pub fn secrets(project: &Project) -> Vec<Finding> {
    let pats: Vec<(&str, regex::Regex)> = [
        ("AWS access key", r"\bAKIA[0-9A-Z]{16}\b"),
        ("private key", r"-----BEGIN (?:RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----"),
        ("Stripe live secret key", r"\bsk_live_[0-9a-zA-Z]{20,}"),
        ("GitHub token", r"\bgh[pousr]_[A-Za-z0-9]{36}\b"),
        ("Slack token", r"\bxox[baprs]-[0-9A-Za-z-]{10,}"),
        ("Google API key", r"\bAIza[0-9A-Za-z_\-]{35}\b"),
        ("SendGrid key", r"\bSG\.[\w-]{22}\.[\w-]{43}\b"),
    ]
    .iter()
    .map(|(n, p)| (*n, regex::Regex::new(p).unwrap()))
    .collect();
    let mut out = vec![];
    let mut stack = vec![project.base.clone()];
    let skip = ["vendor", "node_modules", ".git", "storage", "var", "cache", "public/build"];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let rel = path.strip_prefix(&project.base).unwrap_or(&path).to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !skip.contains(&rel.as_str()) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() || e.metadata().map(|m| m.len() > 1_000_000).unwrap_or(true) || rel == ".env" {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            for (line_no, line) in text.lines().enumerate() {
                for (name, re) in &pats {
                    if let Some(m) = re.find(line) {
                        let s = m.as_str();
                        let masked = format!("{}…{}", &s[..6.min(s.len())], &s[s.len().saturating_sub(2)..]);
                        out.push(Finding {
                            severity: Severity::High,
                            category: "secrets".into(),
                            title: format!("{name} in source code"),
                            detail: format!("Found {masked}. Anyone with access to the code can use it."),
                            fix: "Revoke the key, create a new one, and load it from the environment instead.".into(),
                            location: format!("{rel}:{}", line_no + 1),
                        });
                    }
                }
            }
        }
    }
    // .env tracked by git = secrets in the repository history
    let tracked = std::process::Command::new("git")
        .args(["ls-files", "--error-unmatch", ".env"])
        .current_dir(&project.base)
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if tracked {
        out.push(Finding {
            severity: Severity::High,
            category: "secrets".into(),
            title: ".env is committed to git".into(),
            detail: "Every secret in it is in the repository history.".into(),
            fix: "git rm --cached .env, add it to .gitignore, and rotate the secrets.".into(),
            location: ".env".into(),
        });
    }
    out
}

// ---------- PHPStan ----------

pub fn phpstan(project: &Project, quiet: bool) -> Result<Vec<Finding>, String> {
    let tools = crate::install::store_root().with_file_name("tools");
    let phar = tools.join("phpstan.phar");
    if !phar.is_file() {
        if !quiet {
            eprintln!("  downloading PHPStan…");
        }
        std::fs::create_dir_all(&tools).map_err(|e| e.to_string())?;
        let bytes = reqwest::blocking::Client::builder()
            .user_agent("rustcomposer")
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap()
            .get("https://github.com/phpstan/phpstan/releases/latest/download/phpstan.phar")
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.bytes())
            .map_err(|e| format!("could not download PHPStan: {e}"))?;
        std::fs::write(&phar, &bytes).map_err(|e| e.to_string())?;
    }
    let has_config = ["phpstan.neon", "phpstan.neon.dist", "phpstan.dist.neon"].iter().any(|f| project.base.join(f).is_file());
    let mut cmd = std::process::Command::new("php");
    cmd.arg(&phar).args(["analyse", "--no-progress", "--error-format=json", "--memory-limit=1G"]).current_dir(&project.base);
    if !has_config {
        // our own psr-4 source dirs, at a level that finds real bugs without drowning you
        let dirs: Vec<String> = project
            .root
            .autoload("autoload")
            .get("psr-4")
            .and_then(Value::as_object)
            .map(|m| m.values().flat_map(|v| match v {
                Value::String(s) => vec![s.clone()],
                Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                _ => vec![],
            }).collect())
            .unwrap_or_default();
        let dirs: Vec<String> = dirs.into_iter().filter(|d| project.base.join(d).is_dir()).collect();
        if dirs.is_empty() {
            return Ok(vec![]);
        }
        cmd.args(["--level", "5"]).args(&dirs);
    }
    let out = cmd.output().map_err(|e| format!("could not run php: {e}"))?;
    let json: Value = serde_json::from_slice(&out.stdout).map_err(|_| {
        format!("PHPStan did not return a report: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or(""))
    })?;
    let mut findings = vec![];
    // normal layout: files.<path>.messages[]; layout PHPStan uses when it
    // detects an AI agent environment: error_details.<path>[]
    let mut per_file: Vec<(&String, &Vec<Value>)> = vec![];
    for (file, data) in json.get("files").and_then(Value::as_object).into_iter().flatten() {
        if let Some(m) = data.get("messages").and_then(Value::as_array) {
            per_file.push((file, m));
        }
    }
    for (file, data) in json.get("error_details").and_then(Value::as_object).into_iter().flatten() {
        if let Some(m) = data.as_array() {
            per_file.push((file, m));
        }
    }
    for (file, messages) in per_file {
        let rel = file.strip_prefix(&format!("{}/", project.base_str())).unwrap_or(file);
        for m in messages {
            findings.push(Finding {
                severity: Severity::Medium,
                category: "bug".into(),
                title: m.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                detail: "Found by PHPStan static analysis.".into(),
                fix: m.get("tip").and_then(Value::as_str).unwrap_or("").to_string(),
                location: format!("{rel}:{}", m.get("line").and_then(Value::as_u64).unwrap_or(0)),
            });
        }
    }
    Ok(findings)
}

// ---------- recommended composer.json ----------

#[derive(Serialize, Debug)]
pub struct Recommendation {
    pub title: String,
    pub why: String,
}

pub fn recommend(project: &Project) -> (Vec<Recommendation>, Map<String, Value>) {
    let mut json = project.json.clone();
    let mut recs = vec![];
    let installed: Vec<&Package> = project.packages.iter().collect();
    let root_php = project.root.links("require").into_iter().find(|(n, _)| n == "php").map(|(_, c)| c);
    let min_php = root_php.as_deref().and_then(crate::version::lower_bound);

    // 1. polyfills for PHP versions the project already requires
    if let Some((maj, min, _, _)) = min_php {
        let re = regex::Regex::new(r"^symfony/polyfill-php(\d)(\d+)$").unwrap();
        let mut dropped = vec![];
        for p in &installed {
            if let Some(c) = re.captures(&p.name) {
                let (a, b): (u64, u64) = (c[1].parse().unwrap(), c[2].parse().unwrap());
                if (a, b) <= (maj, min) {
                    dropped.push(p.name.clone());
                }
            }
        }
        // extension polyfills, only when the extension itself is required
        let required: Vec<String> = project.root.links("require").into_iter().map(|(n, _)| n).collect();
        for (ext, poly) in [("ext-mbstring", "symfony/polyfill-mbstring"), ("ext-ctype", "symfony/polyfill-ctype"), ("ext-iconv", "symfony/polyfill-iconv"), ("ext-intl", "symfony/polyfill-intl-normalizer")] {
            if required.iter().any(|r| r == ext) && installed.iter().any(|p| p.name == poly) {
                dropped.push(poly.to_string());
            }
        }
        if !dropped.is_empty() {
            let replace = json.entry("replace").or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(r) = replace {
                for d in &dropped {
                    r.insert(d.clone(), Value::String("*".into()));
                }
            }
            let files: usize = installed
                .iter()
                .filter(|p| dropped.contains(&p.name))
                .map(|p| p.autoload("autoload").get("files").and_then(Value::as_array).map_or(0, |a| a.len()))
                .sum();
            recs.push(Recommendation {
                title: format!("Drop {} polyfills you do not need", dropped.len()),
                why: format!(
                    "Your project requires PHP {} or newer, so {} do nothing. They still load {files} file(s) on every request. \"replace\" removes them (then run composer update).",
                    root_php.clone().unwrap_or_default(),
                    dropped.join(", ")
                ),
            });
        }
    }

    // 2. dev tools installed in production
    let dev_tools = ["phpunit/phpunit", "mockery/mockery", "fakerphp/faker", "squizlabs/php_codesniffer", "friendsofphp/php-cs-fixer",
        "laravel/pint", "laravel/sail", "barryvdh/laravel-debugbar", "symfony/debug-bundle", "symfony/web-profiler-bundle",
        "nunomaduro/collision", "filp/whoops", "phpstan/phpstan", "vimeo/psalm", "rector/rector", "spatie/laravel-ignition"];
    let mut moved = vec![];
    if let Some(Value::Object(req)) = json.get("require").cloned() {
        for (name, c) in &req {
            if dev_tools.contains(&name.as_str()) {
                moved.push(name.clone());
                if let Some(Value::Object(r)) = json.get_mut("require") {
                    r.remove(name);
                }
                let dev = json.entry("require-dev").or_insert_with(|| Value::Object(Map::new()));
                if let Value::Object(d) = dev {
                    // already in require-dev: keep that constraint, just drop the duplicate
                    d.entry(name.clone()).or_insert_with(|| c.clone());
                }
            }
        }
    }
    if !moved.is_empty() {
        recs.push(Recommendation {
            title: format!("Move {} dev tool(s) to require-dev", moved.len()),
            why: format!("{} are only needed while developing. In \"require\" they get installed on the production server too, where debug tools can leak data. Then run composer update.", moved.join(", ")),
        });
    }

    // 3. a faster autoloader in production
    let cfg = json.entry("config").or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(c) = cfg {
        if c.get("optimize-autoloader") != Some(&Value::Bool(true)) {
            c.insert("optimize-autoloader".into(), Value::Bool(true));
            recs.push(Recommendation {
                title: "Use the optimized autoloader".into(),
                why: "A full class map finds every class with one array lookup instead of checking the disk. Faster on every request.".into(),
            });
        }
    }

    // 4. abandoned packages
    for p in &installed {
        if let Some(Value::String(r)) = p.data.get("abandoned") {
            recs.push(Recommendation {
                title: format!("Replace abandoned {}", p.name),
                why: format!("It gets no more fixes. The maintainers recommend {r}."),
            });
        }
    }
    (recs, json)
}

/// composer.json as Composer formats it (4 spaces, unescaped slashes).
pub fn to_composer_json(v: &Map<String, Value>) -> String {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, serde_json::ser::PrettyFormatter::with_indent(b"    "));
    serde::Serialize::serialize(v, &mut ser).unwrap();
    String::from_utf8(buf).unwrap() + "\n"
}

pub fn diff(old: &str, new: &str) -> String {
    similar::TextDiff::from_lines(old, new).unified_diff().context_radius(2).header("composer.json", "composer.json (recommended)").to_string()
}

// ---------- score and printing ----------

pub fn score(findings: &[Finding]) -> (u32, char) {
    let mut s: i64 = 100;
    for f in findings {
        s -= match f.severity {
            Severity::Critical => 40,
            Severity::High => 20,
            Severity::Medium => if f.category == "bug" { 1 } else { 8 },
            Severity::Low => 2,
            Severity::Info => 0,
        };
    }
    let s = s.max(0) as u32;
    let g = match s {
        90.. => 'A',
        75..=89 => 'B',
        60..=74 => 'C',
        40..=59 => 'D',
        _ => 'F',
    };
    (s, g)
}

pub fn print(findings: &[Finding], limit: usize) {
    for f in findings.iter().take(limit) {
        let (icon, color) = match f.severity {
            Severity::Critical => ("CRITICAL", "\x1b[41;97m"),
            Severity::High => ("HIGH", "\x1b[31m"),
            Severity::Medium => ("MEDIUM", "\x1b[33m"),
            Severity::Low => ("LOW", "\x1b[36m"),
            Severity::Info => ("INFO", "\x1b[90m"),
        };
        eprintln!("  {color}{icon:<8}\x1b[0m {}", f.title);
        if !f.location.is_empty() {
            eprintln!("           \x1b[90m{}\x1b[0m", f.location);
        }
        eprintln!("           {}", f.detail);
        if !f.fix.is_empty() {
            eprintln!("           \x1b[32mfix:\x1b[0m {}", f.fix);
        }
    }
    if findings.len() > limit {
        eprintln!("  … and {} more", findings.len() - limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constraint_matching() {
        assert!(satisfies("v13.45.0", ">=13.0.0,<13.46.0|<12.77.0"));
        assert!(!satisfies("13.48.0", ">=13.0.0,<13.46.0|<12.77.0"));
        assert!(satisfies("12.1.0", ">=13.0.0,<13.46.0|<12.77.0"));
        assert!(!satisfies("8.2.2", ">=8.2.0,<8.2.2"));
        assert!(satisfies("2.0.0-beta1", "<2.0.0"));
        assert!(satisfies("1.2.5", "^1.2"));
        assert!(!satisfies("2.0.0", "^1.2"));
        assert!(!satisfies("dev-main", "<99"));
    }

    #[test]
    fn grades() {
        assert_eq!(score(&[]).1, 'A');
        let crit = Finding { severity: Severity::Critical, category: "website".into(), title: String::new(), detail: String::new(), fix: String::new(), location: String::new() };
        assert_eq!(score(&[crit.clone(), crit]).1, 'F');
    }
}
