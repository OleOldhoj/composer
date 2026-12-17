//! Small ports of the PHP and Composer helpers the generated files depend on,
//! so our output is byte-identical to Composer's.

/// PHP `var_export()` of a string.
pub fn export_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    // var_export renders NUL bytes as '' . "\0" . ''
    if s.contains('\0') {
        out = out.replace('\0', "' . \"\\0\" . '");
    }
    out
}

/// A PHP value, enough to mirror var_export() of nested arrays.
#[derive(Clone, Debug)]
pub enum Val {
    Str(String),
    Int(i64),
    /// ordered PHP array; keys are strings or ints
    Arr(Vec<(Key, Val)>),
}

#[derive(Clone, Debug)]
pub enum Key {
    S(String),
    I(i64),
}

impl Key {
    fn export(&self) -> String {
        match self {
            Key::S(s) => export_str(s),
            Key::I(i) => i.to_string(),
        }
    }
}

/// PHP `var_export($val, true)` (PHP >= 7.3 layout).
pub fn var_export(v: &Val) -> String {
    let mut out = String::new();
    export_into(v, 0, &mut out);
    out
}

fn export_into(v: &Val, indent: usize, out: &mut String) {
    match v {
        Val::Str(s) => out.push_str(&export_str(s)),
        Val::Int(i) => out.push_str(&i.to_string()),
        Val::Arr(items) => {
            out.push_str("array (\n");
            for (k, val) in items {
                out.push_str(&" ".repeat(indent + 2));
                out.push_str(&k.export());
                out.push_str(" => ");
                if let Val::Arr(_) = val {
                    out.push('\n');
                    out.push_str(&" ".repeat(indent + 2));
                }
                export_into(val, indent + 2, out);
                out.push_str(",\n");
            }
            out.push_str(&" ".repeat(indent));
            out.push(')');
        }
    }
}

/// Composer `Filesystem::normalizePath` (unix paths only).
pub fn normalize_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let (absolute, rest) = if let Some(r) = path.strip_prefix('/') {
        ("/", r)
    } else {
        ("", path.as_str())
    };
    let mut parts: Vec<&str> = Vec::new();
    let mut up = false;
    for chunk in rest.split('/') {
        if chunk == ".." && (!absolute.is_empty() || up) {
            parts.pop();
            up = !(parts.is_empty() || parts.last() == Some(&".."));
        } else if chunk != "." && !chunk.is_empty() {
            parts.push(chunk);
            up = chunk != "..";
        }
    }
    format!("{}{}", absolute, parts.join("/"))
}

fn dirname(p: &str) -> String {
    match p.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
        None => ".".to_string(),
    }
}

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// Composer `Filesystem::findShortestPath($from, $to, $directories)`.
pub fn find_shortest_path(from: &str, to: &str, directories: bool) -> String {
    let mut from = normalize_path(from);
    let to = normalize_path(to);
    if directories {
        from = format!("{}/dummy_file", from.trim_end_matches('/'));
    }
    if dirname(&from) == dirname(&to) {
        return format!("./{}", basename(&to));
    }
    let mut common = to.clone();
    while !format!("{}/", from).starts_with(&format!("{}/", common)) && common != "/" {
        common = dirname(&common);
    }
    if !from.starts_with(&common) {
        return to;
    }
    let common = format!("{}/", common.trim_end_matches('/'));
    let depth = from[common.len()..].matches('/').count();
    if common == "/" && depth > 1 {
        return to;
    }
    let result = format!("{}{}", "../".repeat(depth), &to[common.len().min(to.len())..]);
    if result.is_empty() {
        "./".to_string()
    } else {
        result
    }
}

/// Composer `Filesystem::findShortestPathCode($from, $to, $directories, $staticCode)`.
pub fn find_shortest_path_code(from: &str, to: &str, directories: bool, static_code: bool) -> String {
    let from = normalize_path(from);
    let to = normalize_path(to);
    if from == to {
        return if directories { "__DIR__".into() } else { "__FILE__".into() };
    }
    let mut common = to.clone();
    while !format!("{}/", from).starts_with(&format!("{}/", common)) && common != "/" && common != "." {
        common = dirname(&common);
    }
    if !from.starts_with(&common) || common == "." {
        return export_str(&to);
    }
    let common = format!("{}/", common.trim_end_matches('/'));
    if to.starts_with(&format!("{}/", from)) {
        return format!("__DIR__ . {}", export_str(&to[from.len()..]));
    }
    let depth = from[common.len()..].matches('/').count() + directories as usize;
    if common == "/" && depth > 1 {
        return export_str(&to);
    }
    let code = if static_code {
        format!("__DIR__ . '{}'", "/..".repeat(depth))
    } else {
        format!("{}__DIR__{}", "dirname(".repeat(depth), ")".repeat(depth))
    };
    let rel = &to[common.len().min(to.len())..];
    if rel.is_empty() {
        code
    } else {
        format!("{}.{}", code, export_str(&format!("/{}", rel)))
    }
}

/// Composer `AutoloadGenerator::getPathCode`.
pub fn path_code(base: &str, vendor: &str, path: &str) -> String {
    // fast path: an already-normal path inside vendor/ (most class map entries)
    if let Some(rest) = path.strip_prefix(vendor) {
        if rest.starts_with('/') && !rest.contains("/.") && !rest.contains("//") && !rest.ends_with('/') && !rest.contains(".phar") {
            return format!("$vendorDir . {}", export_str(rest));
        }
    }
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{}/{}", base, path)
    };
    let mut path = normalize_path(&path);
    let mut base_dir = "";
    if format!("{}/", path).starts_with(&format!("{}/", vendor)) {
        path = path[vendor.len()..].to_string();
        base_dir = "$vendorDir . ";
    } else {
        path = normalize_path(&find_shortest_path(base, &path, true));
        if !path.starts_with('/') {
            base_dir = "$baseDir . ";
            path = format!("/{}", path);
        }
    }
    static PHAR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\.phar([\\/]|$)").unwrap());
    let prefix = if PHAR.is_match(&path) { "'phar://' . " } else { "" };
    format!("{}{}{}", prefix, base_dir, export_str(&path))
}

/// PHP `strnatcasecmp`, used by Composer's package sorter.
pub fn strnatcasecmp(a: &str, b: &str) -> std::cmp::Ordering {
    strnat(&a.to_ascii_lowercase(), &b.to_ascii_lowercase())
}

/// PHP `strnatcmp` (sort() with SORT_NATURAL): only leading whitespace is skipped.
pub fn strnatcmp(a: &str, b: &str) -> std::cmp::Ordering {
    strnat(a, b)
}

fn strnat(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let a = a.trim_start().as_bytes();
    let b = b.trim_start().as_bytes();
    let (mut i, mut j) = (0, 0);
    loop {
        if i >= a.len() || j >= b.len() {
            return (a.len() - i).cmp(&(b.len() - j));
        }
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let si = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let na = std::str::from_utf8(&a[si..i]).unwrap().trim_start_matches('0');
            let nb = std::str::from_utf8(&b[sj..j]).unwrap().trim_start_matches('0');
            let o = na.len().cmp(&nb.len()).then(na.cmp(nb));
            if o != Equal {
                return o;
            }
            continue;
        }
        if a[i] != b[j] {
            return a[i].cmp(&b[j]);
        }
        i += 1;
        j += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortest_paths() {
        assert_eq!(find_shortest_path("/p", "/p/app", true), "./app");
        assert_eq!(find_shortest_path("/p", "/p", true), "./");
        assert_eq!(find_shortest_path("/p/vendor/composer", "/p/vendor/a/b", true), "../a/b");
        assert_eq!(find_shortest_path("/var/www/p", "/var/www/lib", true), "../lib");
    }

    #[test]
    fn path_code_static() {
        assert_eq!(
            find_shortest_path_code("/p/vendor/bin/phpunit", "/p/vendor/phpunit/phpunit/phpunit", false, true),
            "__DIR__ . '/..'.'/phpunit/phpunit/phpunit'"
        );
        assert_eq!(find_shortest_path_code("/p/vendor/composer", "/p/vendor", true, false), "dirname(__DIR__)");
        assert_eq!(find_shortest_path_code("/p/vendor/composer", "/p", true, true), "__DIR__ . '/../..'");
    }

    #[test]
    fn path_codes() {
        assert_eq!(path_code("/p", "/p/vendor", "vendor/a/b/src"), "$vendorDir . '/a/b/src'");
        assert_eq!(path_code("/p", "/p/vendor", "app/"), "$baseDir . '/app'");
        assert_eq!(path_code("/p", "/p/vendor", "."), "$baseDir . '/'");
    }

    #[test]
    fn natural_sort() {
        assert!(strnatcmp("1.0 || 2.0", "1.0|2.0").is_lt());
        assert!(strnatcmp("v2", "v10").is_lt());
    }

    #[test]
    fn exports() {
        assert_eq!(export_str("App\\"), "'App\\\\'");
        let v = Val::Arr(vec![(Key::S("A".into()), Val::Arr(vec![(Key::I(0), Val::Int(3))]))]);
        assert_eq!(var_export(&v), "array (\n  'A' => \n  array (\n    0 => 3,\n  ),\n)");
    }
}
