//! E-mail through rustmigrate.com: double opt-in subscribe during `setup`, then reports and
//! security alerts when `extra.rustcomposer` says they are due. Only a summary is sent (titles,
//! where, fix, score); code never leaves the machine. The per-project key is made here and kept in
//! the cache folder, never in composer.json (which is usually committed).
use crate::checks::{self, Finding, Recommendation, Settings};
use crate::project::Project;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn base() -> String {
    std::env::var("RUSTCOMPOSER_MAIL_URL").unwrap_or_else(|_| "https://rustmigrate.com".into())
}

fn dir() -> PathBuf {
    crate::install::store_root().with_file_name("mail")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn read(p: &PathBuf) -> Value {
    std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(json!({}))
}

fn write(p: &PathBuf, v: &Value) {
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(p, serde_json::to_vec_pretty(v).unwrap_or_default());
}

/// The key for this project and address, made once (64 hex chars from /dev/urandom).
fn key(project: &Project, email: &str) -> Option<String> {
    let p = dir().join("keys.json");
    let mut keys = read(&p);
    let id = format!("{}:{email}", crate::audit::project_id(project));
    if let Some(k) = keys.get(&id).and_then(Value::as_str) {
        return Some(k.to_string());
    }
    let mut b = [0u8; 32];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").ok()?, &mut b).ok()?;
    let k = hex::encode(b);
    keys[&id] = json!(k);
    write(&p, &keys);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
    }
    Some(k)
}

fn post(path: &str, body: &Value) -> Result<Value, String> {
    let res = reqwest::blocking::Client::builder()
        .user_agent(concat!("rustcomposer/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?
        .post(format!("{}{path}", base()))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .map_err(|e| e.to_string())?;
    let code = res.status().as_u16();
    let v: Value = serde_json::from_slice(&res.bytes().map_err(|e| e.to_string())?).unwrap_or(json!({}));
    if code == 200 { Ok(v) } else { Err(v["error"].as_str().map(String::from).unwrap_or(format!("HTTP {code}"))) }
}

/// After `setup`: ask rustmigrate.com to send the confirmation mail.
pub fn subscribe(project: &Project, s: &Settings) {
    let Some(email) = s.email.as_deref().filter(|_| s.send_via == "rustmigrate") else { return };
    let Some(k) = key(project, email) else { return };
    let body = json!({
        "email": email, "project": crate::audit::project_id(project), "key": k,
        "name": project.root.name, "website": s.website.clone().unwrap_or_default(), "trial": s.free_security_scan_trial,
    });
    match post("/rc/subscribe", &body) {
        Ok(v) if v["status"] == "active" => eprintln!("\x1b[32m✓\x1b[0m {email} is already confirmed"),
        Ok(v) if v["mailed"] == false => eprintln!("  A confirmation mail went to {email} in the last 24 hours: please click it."),
        Ok(_) => eprintln!("\x1b[32m✓\x1b[0m confirmation mail sent to {email}: click it to start reports"),
        Err(e) => eprintln!("\x1b[33m!\x1b[0m could not ask for the confirmation mail: {e}"),
    }
}

fn period(word: &str) -> Option<u64> {
    match word {
        "every-install" | "immediately" => Some(0),
        "daily" => Some(86_400),
        "weekly" => Some(7 * 86_400),
        "monthly" => Some(30 * 86_400),
        _ => None, // "off" or unknown
    }
}

fn sig(f: &Finding) -> String {
    format!("{}|{}", f.title, f.location)
}

/// Sends a report and/or a security alert if they are due. `full` = all checks ran (`check`).
pub fn maybe_send(project: &Project, s: &Settings, findings: &[Finding], recs: &[Recommendation], full: bool, quiet: bool) {
    let Some(email) = s.email.as_deref().filter(|_| s.send_via == "rustmigrate") else { return };
    if std::env::var_os("RUSTCOMPOSER_NO_MAIL").is_some() {
        return;
    }
    let state_path = dir().join(format!("{}.json", crate::audit::project_id(project)));
    let mut state = read(&state_path);
    let t = now();
    let since = |k: &str| t.saturating_sub(state[k].as_u64().unwrap_or(0));
    let alerted: Vec<String> = state["alerted"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let serious: Vec<&Finding> = findings.iter().filter(|f| f.severity <= checks::Severity::High).collect();
    let new_serious = serious.iter().any(|f| !alerted.contains(&sig(f)));

    // a full report needs all checks; from `install` it is sent only when the user asked for every install
    let report_due = period(&s.report).is_some_and(|p| since("last_report") >= p) && (full || s.report == "every-install");
    let alert_due = !report_due && new_serious && period(&s.security_alerts).is_some_and(|p| since("last_alert") >= p);
    if !report_due && !alert_due {
        return;
    }
    let Some(k) = key(project, email) else { return };
    let (score, _) = checks::score(findings);
    let kind = if report_due { "report" } else { "alert" };
    let list: Vec<&Finding> = if report_due { findings.iter().collect() } else { serious.clone() };
    let body = json!({
        "key": k, "project": crate::audit::project_id(project), "kind": kind, "score": score,
        "findings": list.iter().map(|f| json!({"severity": f.severity, "title": f.title, "where": f.location, "fix": f.fix})).collect::<Vec<_>>(),
        "recommendations": if report_due { recs.iter().map(|r| json!({"title": r.title, "detail": r.why})).collect::<Vec<_>>() } else { vec![] },
    });
    match post("/rc/report", &body) {
        Ok(_) => {
            state[if report_due { "last_report" } else { "last_alert" }] = json!(t);
            let mut all = alerted;
            all.extend(serious.iter().map(|f| sig(f)));
            all.sort();
            all.dedup();
            state["alerted"] = json!(all);
            write(&state_path, &state);
            if !quiet {
                eprintln!("\x1b[32m✓\x1b[0m {kind} mailed to {email}");
            }
        }
        Err(e) if e.contains("not confirmed") => eprintln!("\x1b[90m  {kind} not mailed: click the confirmation mail sent to {email} (or run rustcomposer setup again)\x1b[0m"),
        Err(e) => eprintln!("\x1b[33m!\x1b[0m {kind} not mailed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn periods() {
        assert_eq!(period("immediately"), Some(0));
        assert_eq!(period("weekly"), Some(604_800));
        assert_eq!(period("off"), None);
    }
}
