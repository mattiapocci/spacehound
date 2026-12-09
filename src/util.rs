use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// Lowercase extension of `name`, mirroring the Python `ext_of`.
/// `None` when there is no dot, the dot is first, or the extension is too long.
pub fn ext_of(name: &str) -> Option<String> {
    let i = name.rfind('.')?;
    if i == 0 || name[i..].chars().count() > 12 {
        return None;
    }
    Some(name[i + 1..].to_lowercase())
}

/// Valid UTF-8 is kept; each invalid byte becomes `\xNN`.
pub fn clean_name(raw: &OsStr) -> String {
    let mut out = String::new();
    for chunk in raw.as_bytes().utf8_chunks() {
        out.push_str(chunk.valid());
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// Parse sizes like `500M`, `1.5g`, `2KiB`. Empty gives `Some(0)`, invalid `None`.
pub fn parse_size(s: &str) -> Option<u64> {
    let up = s.trim().to_uppercase();
    let s = up.trim_end_matches('B').trim_end_matches('I');
    if s.is_empty() {
        return Some(0);
    }
    let (mult, num) = match s.chars().last() {
        Some('K') => (1u64 << 10, &s[..s.len() - 1]),
        Some('M') => (1 << 20, &s[..s.len() - 1]),
        Some('G') => (1 << 30, &s[..s.len() - 1]),
        Some('T') => (1 << 40, &s[..s.len() - 1]),
        _ => (1, s),
    };
    let v: f64 = num.parse().ok()?;
    let v = v * mult as f64;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(v as u64)
}

/// Percent-encode like Python's `urllib.parse.quote` (safe = "/").
fn quote(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// True when `p` is absolute and already normalized (no `.`/`..`/empty
/// components, no trailing slash), like Python's `normpath(p) == p`.
pub fn is_normalized_abs(p: &str) -> bool {
    if !p.starts_with('/') || p.contains('\0') {
        return false;
    }
    if p == "/" {
        return true;
    }
    p[1..]
        .split('/')
        .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// Python `os.path.abspath`: join a relative `p` onto `cwd`, then normalize
/// lexically (`.`, `..`, repeated slashes, trailing slash). Unlike Python a
/// leading `//` collapses to `/`, so the result satisfies `is_normalized_abs`.
pub fn abspath(p: &Path, cwd: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in cwd.join(p).components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// Same header value the Python server emits.
pub fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| match c {
            '"' | '?' => '_',
            c if c.is_ascii_control() => '_',
            c if c.is_ascii() => c,
            _ => '_',
        })
        .collect();
    format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        quote(name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_of_cases() {
        assert_eq!(ext_of("a.TAR"), Some("tar".to_string()));
        assert_eq!(ext_of(".bashrc"), None);
        assert_eq!(ext_of("noext"), None);
        assert_eq!(ext_of("x.abcdefghijklm"), None);
        assert_eq!(ext_of("x."), Some(String::new()));
    }

    #[test]
    fn clean_name_escapes_invalid_bytes() {
        assert_eq!(clean_name(OsStr::from_bytes(b"a\xffb")), "a\\xffb");
        assert_eq!(clean_name(OsStr::new("è")), "è");
    }

    #[test]
    fn parse_size_cases() {
        assert_eq!(parse_size("500M"), Some(524288000));
        assert_eq!(parse_size("1.5g"), Some(1610612736));
        assert_eq!(parse_size("2KiB"), Some(2048));
        assert_eq!(parse_size(""), Some(0));
        assert_eq!(parse_size("zz"), None);
    }

    #[test]
    fn content_disposition_matches_python() {
        assert_eq!(
            content_disposition("è \"a\".zip"),
            "attachment; filename=\"_ _a_.zip\"; filename*=UTF-8''%C3%A8%20%22a%22.zip"
        );
    }

    #[test]
    fn content_disposition_replaces_control_chars() {
        let v = content_disposition("a\nb\x7f\tc.txt");
        assert_eq!(
            v,
            "attachment; filename=\"a_b__c.txt\"; filename*=UTF-8''a%0Ab%7F%09c.txt"
        );
        assert!(axum::http::HeaderValue::from_str(&v).is_ok());
    }
}
