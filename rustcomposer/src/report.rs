//! `rustcomposer report`: one self-contained HTML page with the install
//! timeline, dependency graph, vendor size map, findings and recommendations.
use crate::install::Timing;
use crate::project::Project;
use anyhow::Result;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

fn reports_dir() -> std::path::PathBuf {
    crate::install::store_root().with_file_name("reports")
}

pub fn save_install(project: &Project, timings: &[Timing], total_ms: f64) {
    let data = json!({ "total_ms": total_ms, "timings": timings, "at": now() });
    let p = reports_dir().join(format!("{}-install.json", crate::audit::project_id(project)));
    let _ = fs::create_dir_all(p.parent().unwrap());
    let _ = fs::write(p, serde_json::to_vec(&data).unwrap_or_default());
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn dir_size(p: &Path) -> u64 {
    let Ok(meta) = p.symlink_metadata() else { return 0 };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    fs::read_dir(p).map(|rd| rd.flatten().map(|e| dir_size(&e.path())).sum()).unwrap_or(0)
}

pub fn write(project: &Project, quiet: bool) -> Result<()> {
    let id = crate::audit::project_id(project);
    let check_file = reports_dir().join(format!("{id}.json"));
    if !check_file.is_file() {
        crate::audit::check(project, quiet);
    }
    let read = |p: &Path| -> Value { fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null) };
    let check = read(&check_file);
    let install = read(&reports_dir().join(format!("{id}-install.json")));

    let installed: std::collections::HashSet<&str> = project.packages.iter().map(|p| p.name.as_str()).collect();
    let mut nodes = vec![json!({ "id": project.root.name, "root": true, "size": 0, "version": "" })];
    let mut links = vec![];
    for (t, _) in project.root.links("require").into_iter().chain(project.root.links("require-dev")) {
        if installed.contains(t.as_str()) {
            links.push(json!({ "source": project.root.name, "target": t }));
        }
    }
    for p in &project.packages {
        nodes.push(json!({
            "id": p.name,
            "version": p.pretty_version(),
            "dev": p.dev,
            "size": dir_size(&project.vendor.join(&p.name)),
            "description": p.str("description").unwrap_or(""),
        }));
        for (t, _) in p.links("require") {
            if installed.contains(t.as_str()) {
                links.push(json!({ "source": p.name, "target": t }));
            }
        }
    }
    let (_, recommended) = crate::checks::recommend(project);
    let old = fs::read_to_string(project.base.join("composer.json")).unwrap_or_default();
    let diff = crate::checks::diff(&old, &crate::checks::to_composer_json(&recommended));
    let data = json!({
        "project": project.root.name,
        "generated": now(),
        "version": env!("CARGO_PKG_VERSION"),
        "check": check,
        "install": install,
        "graph": { "nodes": nodes, "links": links },
        "diff": diff,
    });
    // JSON inside <script>: "</" must not close the tag
    let json_text = serde_json::to_string(&data)?.replace("</", "<\\/");
    let html = include_str!("../assets/report.html").replace("/*REPORT_DATA*/null", &json_text);
    let out = project.base.join("rustcomposer-report.html");
    fs::write(&out, html)?;
    if !quiet {
        eprintln!("\x1b[32m✓\x1b[0m report written to {}", out.display());
    }
    Ok(())
}
