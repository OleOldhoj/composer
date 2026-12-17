//! Port of the parts of composer/semver that the install step needs:
//! version normalization (installed.php / installed.json) and the lowest PHP
//! version a constraint allows (platform_check.php).
use regex::Regex;
use std::sync::LazyLock;

const MODIFIER: &str = r"[._-]?(?:(stable|beta|b|RC|alpha|a|patch|pl|p)((?:[.-]?\d+)*)?)?([.-]?dev)?";

static CLASSIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)^v?(\d{{1,5}})(\.\d+)?(\.\d+)?(\.\d+)?{MODIFIER}$")).unwrap());
static DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)^v?(\d{{4}}(?:[.:-]?\d{{2}}){{1,6}}(?:[.:-]?\d{{1,3}}){{0,2}}){MODIFIER}$")).unwrap()
});

fn expand_stability(s: &str) -> String {
    match s.to_ascii_lowercase().as_str() {
        "a" => "alpha".into(),
        "b" => "beta".into(),
        "p" | "pl" => "patch".into(),
        "rc" => "RC".into(),
        o => o.into(),
    }
}

/// `VersionParser::normalize`. Returns None for strings Composer would reject.
pub fn normalize(version: &str) -> Option<String> {
    let mut v = version.trim().to_string();
    if let Some(c) = Regex::new(r"^([^,\s]+) +as +([^,\s]+)$").unwrap().captures(&v) {
        v = c[1].to_string();
    }
    if let Some(m) = Regex::new(r"(?i)@(?:stable|RC|beta|alpha|dev)$").unwrap().find(&v) {
        v.truncate(m.start());
    }
    if ["master", "trunk", "default"].contains(&v.as_str()) {
        v = format!("dev-{v}");
    }
    if v.len() >= 4 && v[..4].eq_ignore_ascii_case("dev-") {
        return Some(format!("dev-{}", &v[4..]));
    }
    if let Some(c) = Regex::new(r"^([^,\s+]+)\+[^\s]+$").unwrap().captures(&v) {
        v = c[1].to_string();
    }
    let (mut out, caps, idx) = if let Some(c) = CLASSIC.captures(&v) {
        let g = |i: usize| c.get(i).map(|m| m.as_str()).filter(|s| !s.is_empty()).unwrap_or(".0");
        (format!("{}{}{}{}", &c[1], g(2), g(3), g(4)), c, 5)
    } else if let Some(c) = DATE.captures(&v) {
        (Regex::new(r"\D").unwrap().replace_all(&c[1], ".").to_string(), c, 2)
    } else {
        if let Some(c) = Regex::new(r"(?i)^(.*?)[.-]?dev$").unwrap().captures(&v) {
            if let Some(n) = normalize_branch(&c[1]) {
                if !n.contains("dev-") {
                    return Some(n);
                }
            }
        }
        return None;
    };
    if let Some(m) = caps.get(idx).filter(|m| !m.as_str().is_empty()) {
        if m.as_str() == "stable" {
            return Some(out);
        }
        let num = caps.get(idx + 1).map(|m| m.as_str().trim_start_matches(['.', '-'])).unwrap_or("");
        out = format!("{out}-{}{num}", expand_stability(m.as_str()));
    }
    if caps.get(idx + 2).is_some_and(|m| !m.as_str().is_empty()) {
        out.push_str("-dev");
    }
    Some(out)
}

/// `VersionParser::normalizeBranch`.
pub fn normalize_branch(name: &str) -> Option<String> {
    let name = name.trim();
    if let Some(c) = Regex::new(r"(?i)^v?(\d+)(\.(?:\d+|[xX*]))?(\.(?:\d+|[xX*]))?(\.(?:\d+|[xX*]))?$")
        .unwrap()
        .captures(name)
    {
        let mut version = String::new();
        for i in 1..5 {
            let part = c.get(i).map(|m| m.as_str()).unwrap_or(".x");
            version.push_str(&part.replace(['*', 'X'], "x"));
        }
        return Some(format!("{}-dev", version.replace('x', "9999999")));
    }
    Some(format!("dev-{name}"))
}

/// Lowest version a constraint accepts, as (major, minor, patch, inclusive).
/// None when the constraint has no lower bound (e.g. "*" or "<8").
/// Covers the forms real composer.json files use for "php".
pub fn lower_bound(constraint: &str) -> Option<(u64, u64, u64, bool)> {
    let mut best: Option<(u64, u64, u64, bool)> = None;
    // "||" picks the lowest of the alternatives; a missing bound wins (zero)
    for alt in Regex::new(r"\s*\|\|?\s*").unwrap().split(constraint.trim()) {
        let mut alt_low: Option<(u64, u64, u64, bool)> = None;
        // hyphen range "8.1 - 8.6": the left side is the lower bound
        let alt = Regex::new(r"(\S+)\s+-\s+\S+").unwrap().replace_all(alt.trim(), ">=$1").to_string();
        // AND parts: the highest lower bound wins
        for part in Regex::new(r"\s*,\s*|\s+").unwrap().split(alt.trim()) {
            if let Some(b) = part_lower(part) {
                if alt_low.is_none_or(|a| cmp_bound(b, a).is_gt()) {
                    alt_low = Some(b);
                }
            }
        }
        match alt_low {
            None => return None,
            Some(b) => {
                if best.is_none_or(|x| cmp_bound(b, x).is_lt()) {
                    best = Some(b);
                }
            }
        }
    }
    best
}

fn cmp_bound(a: (u64, u64, u64, bool), b: (u64, u64, u64, bool)) -> std::cmp::Ordering {
    // exclusive bound sits just above the same inclusive one
    (a.0, a.1, a.2, !a.3).cmp(&(b.0, b.1, b.2, !b.3))
}

fn part_lower(p: &str) -> Option<(u64, u64, u64, bool)> {
    let p = p.trim();
    let nums = |s: &str| -> Option<(u64, u64, u64)> {
        let s = s.trim_start_matches('v');
        let s = s.split(['-', '@', '+']).next()?;
        let mut it = s.split('.').map(|x| if x == "*" || x.eq_ignore_ascii_case("x") { Some(0) } else { x.parse::<u64>().ok() });
        Some((it.next()??, it.next().flatten().unwrap_or(0), it.next().flatten().unwrap_or(0)))
    };
    if p.is_empty() || p == "*" || p.starts_with('<') || p.starts_with("!=") {
        return None;
    }
    if let Some(r) = p.strip_prefix(">=") {
        return nums(r).map(|(a, b, c)| (a, b, c, true));
    }
    if let Some(r) = p.strip_prefix('>') {
        return nums(r).map(|(a, b, c)| (a, b, c, false));
    }
    let r = p.trim_start_matches(['^', '~', '=']);
    nums(r).map(|(a, b, c)| (a, b, c, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes() {
        assert_eq!(normalize("1.0.0").unwrap(), "1.0.0.0");
        assert_eq!(normalize("v6.4.1").unwrap(), "6.4.1.0");
        assert_eq!(normalize("2.0.0-beta3").unwrap(), "2.0.0.0-beta3");
        assert_eq!(normalize("1.0.0-RC1").unwrap(), "1.0.0.0-RC1");
        assert_eq!(normalize("dev-main").unwrap(), "dev-main");
        assert_eq!(normalize("1.x-dev").unwrap(), "1.9999999.9999999.9999999-dev");
        assert_eq!(normalize("1.0.0+no-version-set").unwrap(), "1.0.0.0");
    }

    #[test]
    fn bounds() {
        assert_eq!(lower_bound("^8.2"), Some((8, 2, 0, true)));
        assert_eq!(lower_bound("^7.4 || ^8.0"), Some((7, 4, 0, true)));
        assert_eq!(lower_bound(">=8.1 <9"), Some((8, 1, 0, true)));
        assert_eq!(lower_bound("*"), None);
        assert_eq!(lower_bound("8.2 - 8.6"), Some((8, 2, 0, true)));
        assert_eq!(lower_bound(">8.4.0"), Some((8, 4, 0, false)));
    }
}
