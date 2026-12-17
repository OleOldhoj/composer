//! Port of composer/class-map-generator: find the classes declared in PHP files.
use regex::bytes::Regex;
use std::sync::LazyLock;

static DECL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?xi-u)
        \b(?P<type>class|interface|trait|enum) \s+ (?P<name>[a-zA-Z_\x7f-\xff:][a-zA-Z0-9_\x7f-\xff:\-]*)
      | \b(?P<ns>namespace) (?P<nsname>\s+[a-zA-Z_\x7f-\xff][a-zA-Z0-9_\x7f-\xff]*(?:\s*\\\s*[a-zA-Z_\x7f-\xff][a-zA-Z0-9_\x7f-\xff]*)*)? \s* [\{;]",
    )
    .unwrap()
});
static QUICK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i-u)\b(?:class|interface|trait|enum)\s").unwrap());
static HEREDOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?-u)^<<<[ \t]*(['"]?)([a-zA-Z_\x80-\xff][a-zA-Z0-9_\x80-\xff]*)(['"]?)(?:\r\n|\n|\r)"#).unwrap()
});

/// Class names may hold bytes that are not UTF-8 (PHP allows \x7f-\xff).
/// Valid UTF-8 stays as is; each invalid byte b becomes U+F700+b, which
/// `to_raw_bytes` turns back into the original byte when the file is written.
pub fn bytes_to_string(b: &[u8]) -> String {
    let mut out = String::new();
    for chunk in b.utf8_chunks() {
        out.push_str(chunk.valid());
        for &x in chunk.invalid() {
            out.push(char::from_u32(0xF700 + x as u32).unwrap());
        }
    }
    out
}

pub fn to_raw_bytes(s: &str) -> Vec<u8> {
    // U+F780..U+F7FF encode as EF 9E xx / EF 9F xx: without such bytes, nothing to do
    if !s.as_bytes().windows(2).any(|w| w[0] == 0xEF && (w[1] == 0x9E || w[1] == 0x9F)) {
        return s.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        let u = c as u32;
        if (0xF780..=0xF7FF).contains(&u) {
            out.push((u - 0xF700) as u8);
        } else {
            let mut buf = [0; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    out
}

/// Classes, interfaces, traits and enums declared in a PHP source, in order.
pub fn find_classes(src: &[u8]) -> Vec<String> {
    if !QUICK.is_match(src) {
        return vec![];
    }
    let clean = clean(src);
    let mut classes = Vec::new();
    let mut namespace = String::new();
    let mut pos = 0;
    // find() runs on the fast DFA; captures only on the short match itself
    while let Some(m) = DECL.find_at(&clean, pos) {
        // emulate PCRE's (?<![\\$:>]) lookbehind: reject and retry one byte later
        if m.start() > 0 && matches!(clean[m.start() - 1], b'\\' | b'$' | b':' | b'>') {
            pos = m.start() + 1;
            continue;
        }
        pos = m.end();
        let c = DECL.captures(&clean[m.start()..m.end()]).unwrap();
        if c.name("ns").is_some() {
            let raw = c.name("nsname").map(|m| m.as_bytes()).unwrap_or(b"");
            let ns: Vec<u8> = raw.iter().copied().filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n')).collect();
            namespace = format!("{}\\", bytes_to_string(&ns));
            continue;
        }
        let mut name = bytes_to_string(c.name("name").unwrap().as_bytes());
        if name == "extends" || name == "implements" {
            continue;
        }
        let ty = String::from_utf8_lossy(c.name("type").unwrap().as_bytes()).to_ascii_lowercase();
        if let Some(rest) = name.strip_prefix(':') {
            name = format!("xhp{}", rest.replace('-', "_").replace(':', "__"));
        } else if ty == "enum" {
            if let Some(i) = name.rfind(':') {
                name.truncate(i);
            }
        }
        classes.push(format!("{namespace}{name}").trim_start_matches('\\').to_string());
    }
    classes
}

/// Port of PhpFileCleaner: blank out strings, heredocs and comments so
/// "class Foo" inside them is not picked up. Composer runs php_strip_whitespace
/// first; we instead also skip `#` comments here, which is what it removes.
fn clean(s: &[u8]) -> Vec<u8> {
    let len = s.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    let peek = |i: usize, c: u8| i + 1 < len && s[i + 1] == c;
    while i < len {
        // skip to <?
        while i < len {
            if s[i] == b'<' && peek(i, b'?') {
                i += 2;
                break;
            }
            i += 1;
        }
        out.extend_from_slice(b"<?");
        while i < len {
            let c = s[i];
            if c == b'?' && peek(i, b'>') {
                out.extend_from_slice(b"?>");
                i += 2;
                break;
            }
            if c == b'"' || c == b'\'' {
                i += 1;
                while i < len {
                    if s[i] == b'\\' && i + 1 < len && (s[i + 1] == b'\\' || s[i + 1] == c) {
                        i += 2;
                        continue;
                    }
                    if s[i] == c {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                out.extend_from_slice(b"null");
                continue;
            }
            if c == b'<' && peek(i, b'<') {
                if let Some(h) = HEREDOC.captures(&s[i..]) {
                    if h[1] == h[3] {
                        i += h[0].len();
                        i = skip_heredoc(s, i, &h[2]);
                        out.extend_from_slice(b"null");
                        continue;
                    }
                }
            }
            if c == b'/' && peek(i, b'/') || c == b'#' && !peek(i, b'[') {
                while i < len && s[i] != b'\n' && s[i] != b'\r' {
                    // a line comment ends at ?> too
                    if s[i] == b'?' && peek(i, b'>') {
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            if c == b'/' && peek(i, b'*') {
                i += 2;
                while i < len && !(s[i] == b'*' && peek(i, b'/')) {
                    i += 1;
                }
                i = (i + 2).min(len);
                out.push(b' ');
                continue;
            }
            out.push(c);
            i += 1;
        }
    }
    out
}

fn skip_heredoc(s: &[u8], mut i: usize, delim: &[u8]) -> usize {
    let len = s.len();
    while i < len {
        match s[i] {
            b'\t' | b' ' => {
                i += 1;
                continue;
            }
            _ if s[i..].starts_with(delim) => {
                let after = s.get(i + delim.len()).copied();
                if !after.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80) {
                    return i + delim.len();
                }
            }
            _ => {}
        }
        while i < len && s[i] != b'\n' && s[i] != b'\r' {
            i += 1;
        }
        while i < len && (s[i] == b'\n' || s[i] == b'\r') {
            i += 1;
        }
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_classes() {
        let src = br#"<?php
namespace App\Models;
// class Fake {}
# class Fake2 {}
/* class Fake3 */
$x = "class Fake4 ";
$y = <<<EOT
class Fake5 {}
EOT;
#[Attribute]
final class User extends Model implements Foo {}
interface Bar {}
enum Suit: string {}
$c = Foo::class;
new class {};
"#;
        assert_eq!(find_classes(src), vec!["App\\Models\\User", "App\\Models\\Bar", "App\\Models\\Suit"]);
    }

    #[test]
    fn keeps_raw_bytes() {
        let src = b"<?php class \x80 {}";
        let c = find_classes(src);
        assert_eq!(to_raw_bytes(&c[0]), b"\x80");
    }

    #[test]
    fn global_namespace_blocks() {
        let src = b"<?php namespace A { class X {} } namespace { class Y {} }";
        assert_eq!(find_classes(src), vec!["A\\X", "Y"]);
    }
}
