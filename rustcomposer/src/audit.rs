//! Runs the checks: quickly in the background during `install`, fully in
//! `check`, and the interactive `setup` that writes the settings.
use crate::checks::{self, Finding, Settings};
use crate::project::{Package, Project};
use anyhow::Result;
use serde_json::{Map, Value};
use std::io::Write;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

pub struct Audit {
    handle: JoinHandle<Vec<Finding>>,
}

fn cache_file(project: &Project) -> std::path::PathBuf {
    crate::install::store_root().with_file_name("audit").join(format!("{}.json", &project.content_hash.get(..32).unwrap_or("none")))
}

/// Advisories change slowly: reuse a result younger than 6 hours for the same lock file.
fn cached(project: &Project) -> Option<Vec<Finding>> {
    let f = cache_file(project);
    let age = SystemTime::now().duration_since(std::fs::metadata(&f).ok()?.modified().ok()?).ok()?;
    if age > Duration::from_secs(6 * 3600) {
        return None;
    }
    let v: Vec<Value> = serde_json::from_slice(&std::fs::read(&f).ok()?).ok()?;
    Some(v.into_iter().filter_map(finding_from_json).collect())
}

fn finding_from_json(v: Value) -> Option<Finding> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let severity = match v.get("severity")?.as_str()? {
        "critical" => checks::Severity::Critical,
        "high" => checks::Severity::High,
        "medium" => checks::Severity::Medium,
        "low" => checks::Severity::Low,
        _ => checks::Severity::Info,
    };
    Some(Finding { severity, category: s("category"), title: s("title"), detail: s("detail"), fix: s("fix"), location: s("location") })
}

pub fn start(project: &Project) -> Audit {
    let settings = Settings::load(project);
    let pkgs: Vec<Package> = project.packages.clone();
    let website = settings.website.clone().filter(|_| settings.wants("website"));
    let advisories = settings.wants("advisories");
    let cache = cached(project);
    let cache_path = cache_file(project);
    let handle = std::thread::spawn(move || {
        let site = website.map(|w| std::thread::spawn(move || checks::website(&w)));
        let mut out = match (advisories, cache) {
            (false, _) => vec![],
            (true, Some(c)) => c,
            (true, None) => {
                let refs: Vec<&Package> = pkgs.iter().collect();
                match checks::advisories(&refs) {
                    Ok(f) => {
                        let _ = std::fs::create_dir_all(cache_path.parent().unwrap());
                        let _ = std::fs::write(&cache_path, serde_json::to_vec(&f).unwrap_or_default());
                        f
                    }
                    Err(e) => vec![Finding {
                        severity: checks::Severity::Info,
                        category: "security".into(),
                        title: "security check skipped".into(),
                        detail: e,
                        fix: String::new(),
                        location: String::new(),
                    }],
                }
            }
        };
        if let Some(h) = site {
            out.extend(h.join().unwrap_or_default());
        }
        out.sort_by(|a, b| a.severity.cmp(&b.severity));
        out
    });
    Audit { handle }
}

impl Audit {
    pub fn finish(self, project: &Project, quiet: bool) {
        let findings = self.handle.join().unwrap_or_default();
        let settings = Settings::load(project);
        if settings.email.is_some() {
            let recs = if settings.report == "every-install" { checks::recommend(project).0 } else { vec![] };
            crate::mail::maybe_send(project, &settings, &findings, &recs, false, quiet);
        }
        let serious: Vec<&Finding> = findings.iter().filter(|f| f.severity <= checks::Severity::Medium).collect();
        if serious.is_empty() {
            if !quiet {
                eprintln!("\x1b[32m✓\x1b[0m no known security problems");
            }
            return;
        }
        // security warnings are shown even with --quiet
        eprintln!("\n\x1b[1m{} security problem(s) found:\x1b[0m", serious.len());
        let owned: Vec<Finding> = serious.into_iter().cloned().collect();
        checks::print(&owned, 8);
        eprintln!("  run \x1b[1mrustcomposer check\x1b[0m for the full report\n");
    }
}

/// Everything: advisories, website, secrets, PHPStan, recommendations, score.
pub fn check(project: &Project, quiet: bool) {
    let settings = Settings::load(project);
    let pkgs: Vec<&Package> = project.packages.iter().collect();
    let mut findings: Vec<Finding> = vec![];
    let mut sections: Vec<(&str, Result<Vec<Finding>, String>)> = vec![];
    std::thread::scope(|s| {
        let adv = settings.wants("advisories").then(|| s.spawn(|| checks::advisories(&pkgs)));
        let web = settings.website.as_ref().filter(|_| settings.wants("website")).map(|w| s.spawn(move || checks::website(w)));
        let sec = settings.wants("secrets").then(|| s.spawn(|| checks::secrets(project)));
        let stan = settings.wants("phpstan").then(|| s.spawn(|| checks::phpstan(project, quiet)));
        if let Some(h) = adv {
            sections.push(("Security advisories", h.join().unwrap()));
        }
        if let Some(h) = web {
            sections.push(("Website", Ok(h.join().unwrap())));
        }
        if let Some(h) = sec {
            sections.push(("Secrets in code", Ok(h.join().unwrap())));
        }
        if let Some(h) = stan {
            sections.push(("PHPStan", h.join().unwrap()));
        }
    });
    for (name, res) in sections {
        match res {
            Ok(list) if list.is_empty() => eprintln!("\x1b[32m✓\x1b[0m {name}: nothing found"),
            Ok(list) => {
                eprintln!("\n\x1b[1m{name}: {} finding(s)\x1b[0m", list.len());
                checks::print(&list, 5);
                findings.extend(list);
            }
            Err(e) => eprintln!("\x1b[33m!\x1b[0m {name}: {e}"),
        }
    }
    if settings.website.is_none() {
        eprintln!("\x1b[90m  tip: add \"website\" in extra.rustcomposer (rustcomposer setup) to check your live site too\x1b[0m");
    }
    let (recs, _) = checks::recommend(project);
    if !recs.is_empty() {
        eprintln!("\n\x1b[1mcomposer.json: {} recommendation(s)\x1b[0m (rustcomposer recommend)", recs.len());
        for r in &recs {
            eprintln!("  • {}", r.title);
        }
    }
    let (score, grade) = checks::score(&findings);
    eprintln!("\n\x1b[1mScore: {grade} ({score}/100)\x1b[0m");
    let report = serde_json::json!({ "score": score, "grade": grade.to_string(), "findings": findings, "recommendations": recs });
    let path = crate::install::store_root().with_file_name("reports").join(format!("{}.json", project_id(project)));
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let _ = std::fs::write(&path, serde_json::to_vec_pretty(&report).unwrap_or_default());
    crate::mail::maybe_send(project, &settings, &findings, &recs, true, quiet);
}

pub fn project_id(project: &Project) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(project.base_str().as_bytes()))[..16].to_string()
}

fn ask(q: &str, default: &str) -> String {
    eprint!("{q} [{default}]: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    let a = line.trim();
    if a.is_empty() { default.to_string() } else { a.to_string() }
}

/// Ask the questions and write extra.rustcomposer into composer.json.
pub fn setup(project: &Project) -> Result<()> {
    let current = Settings::load(project);
    eprintln!("RustComposer setup: answers are saved in composer.json under extra.rustcomposer\n");
    let email = ask("Email for reports and security alerts (empty = none)", current.email.as_deref().unwrap_or(""));
    let website = ask("Website this project runs (empty = none)", current.website.as_deref().unwrap_or(""));
    let trial = if website.is_empty() {
        false
    } else {
        ask("Free trial security scan of that website, result by email? (y/n)", if current.free_security_scan_trial { "y" } else { "n" })
            .to_lowercase()
            .starts_with('y')
    };
    let report = ask("Full report how often? (every-install/daily/weekly/monthly/off)", &current.report);
    let alerts = ask("Security alerts? (immediately/daily/weekly/off)", &current.security_alerts);
    let checks = ask("Checks (comma separated)", &current.checks.join(","));
    let mut s = Map::new();
    if !email.is_empty() {
        s.insert("email".into(), Value::String(email.clone()));
        s.insert("send-via".into(), Value::String(current.send_via.clone()));
    }
    if !website.is_empty() {
        s.insert("website".into(), Value::String(website));
        s.insert("free-security-scan-trial".into(), Value::Bool(trial));
    }
    s.insert("report".into(), Value::String(report));
    s.insert("security-alerts".into(), Value::String(alerts));
    s.insert("checks".into(), Value::Array(checks.split(',').map(|c| Value::String(c.trim().to_string())).filter(|v| v != "").collect()));
    s.insert("recommend-composer-json".into(), Value::Bool(current.recommend));
    let mut json = project.json.clone();
    let extra = json.entry("extra").or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(e) = extra {
        e.insert("rustcomposer".into(), Value::Object(s));
    }
    std::fs::write(project.base.join("composer.json"), checks::to_composer_json(&json))?;
    eprintln!("\n\x1b[32m✓\x1b[0m saved to composer.json");
    if !email.is_empty() {
        eprintln!("  The first email to {email} only asks you to confirm. Nothing else is sent before you click.");
        crate::mail::subscribe(project, &Settings::from_json(&json));
    }
    Ok(())
}
