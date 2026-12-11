//! Static checks on the embedded web UI (`assets/index.html`): the i18n
//! dictionary is complete and consistent, and no Italian text is left
//! hard-coded outside it.

use serde_json::{Map, Value};
use spacehound::suggest::suggestions;
use std::collections::BTreeSet;
use std::path::Path;

const HTML: &str = include_str!("../assets/index.html");
const OPEN: &str = r#"<script type="application/json" id="i18n">"#;
const CLOSE: &str = "</script>";

const ERROR_CODES: [&str; 11] = [
    "not_ready",
    "not_found",
    "not_a_dir",
    "not_a_file",
    "invalid_path",
    "protected",
    "contains_index",
    "gone",
    "partial",
    "host_denied",
    "internal",
];

/// (start, end) byte range of the whole i18n `<script>` element.
fn i18n_span() -> (usize, usize) {
    let start = HTML.find(OPEN).expect("i18n JSON block missing");
    let body = start + OPEN.len();
    let end = body + HTML[body..].find(CLOSE).expect("unterminated i18n block");
    (start, end + CLOSE.len())
}

fn i18n() -> Map<String, Value> {
    let (start, end) = i18n_span();
    let json = &HTML[start + OPEN.len()..end - CLOSE.len()];
    match serde_json::from_str(json).expect("i18n block is not valid JSON") {
        Value::Object(m) => m,
        _ => panic!("i18n block is not a JSON object"),
    }
}

fn lang(l: &str) -> Map<String, Value> {
    match i18n().get(l) {
        Some(Value::Object(m)) => m.clone(),
        _ => panic!("missing language {l}"),
    }
}

/// Every key path (`a.b.c`) in a nested object.
fn key_paths(v: &Value, prefix: &str, out: &mut BTreeSet<String>) {
    if let Value::Object(m) = v {
        for (k, child) in m {
            let p = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            out.insert(p.clone());
            key_paths(child, &p, out);
        }
    }
}

fn section(l: &str, name: &str) -> Map<String, Value> {
    match lang(l).get(name) {
        Some(Value::Object(m)) => m.clone(),
        _ => panic!("{l}.{name} missing"),
    }
}

#[test]
fn ui_keys_parity() {
    let all = i18n();
    assert_eq!(all.keys().collect::<Vec<_>>(), ["en", "it"]);
    let (mut en, mut it) = (BTreeSet::new(), BTreeSet::new());
    key_paths(&all["en"], "", &mut en);
    key_paths(&all["it"], "", &mut it);
    assert!(en.contains("sugg") && en.contains("err"));
    let only_en: Vec<_> = en.difference(&it).collect();
    let only_it: Vec<_> = it.difference(&en).collect();
    assert!(
        only_en.is_empty() && only_it.is_empty(),
        "only en: {only_en:?}\nonly it: {only_it:?}"
    );
    // Leaves are strings (or {one, other} plural objects of strings) and never empty
    // except suggestion hints, which may legitimately be "".
    for l in ["en", "it"] {
        let mut paths = BTreeSet::new();
        key_paths(&all[l], "", &mut paths);
        for p in paths {
            let v = p.split('.').fold(&all[l], |v, k| &v[k]);
            match v {
                Value::String(s) => {
                    assert!(!s.is_empty() || p.ends_with(".hint"), "{l}.{p} is empty")
                }
                Value::Object(_) => {}
                _ => panic!("{l}.{p} is not a string"),
            }
        }
    }
}

#[test]
fn ui_has_all_suggestion_keys() {
    for l in ["en", "it"] {
        let sugg = section(l, "sugg");
        for s in suggestions(Path::new("/home/u")) {
            let e = sugg
                .get(s.key)
                .unwrap_or_else(|| panic!("{l}.sugg.{} missing", s.key));
            assert!(
                e["label"].is_string() && e["hint"].is_string(),
                "{l}.sugg.{}",
                s.key
            );
        }
    }
    // Italian copy is the API text, with "Thunar" generalized to "file manager".
    let it = section("it", "sugg");
    for s in suggestions(Path::new("/home/u")) {
        assert_eq!(it[s.key]["label"], s.label_it, "it.sugg.{}.label", s.key);
        let hint = s.hint_it.replace("in Thunar", "nel file manager");
        assert_eq!(it[s.key]["hint"], hint, "it.sugg.{}.hint", s.key);
    }
}

#[test]
fn ui_has_all_error_codes() {
    for l in ["en", "it"] {
        let err = section(l, "err");
        for c in ERROR_CODES {
            assert!(
                err.get(c).is_some_and(Value::is_string),
                "{l}.err.{c} missing"
            );
        }
    }
}

#[test]
fn ui_no_untranslated_italian() {
    let (start, end) = i18n_span();
    let outside = format!("{}{}", &HTML[..start], &HTML[end..]).to_lowercase();
    for w in ["cerca", "esplora", "elimina", "cartella", "file più grandi"] {
        assert!(!outside.contains(w), "{w:?} found outside the i18n block");
    }
}

#[test]
fn ui_branding_and_selector() {
    assert!(HTML.contains("<title>spacehound</title>"));
    assert!(HTML.contains(r#"id="lang""#));
    for w in ["DiskWatch", "Thunar"] {
        assert!(!HTML.contains(w), "{w} still in the UI");
    }
}

/// `{var}` placeholders in a string (JSON hint text like `{print $1, $3}` is not one).
fn placeholders(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = s;
    while let Some(i) = rest.find('{') {
        rest = &rest[i + 1..];
        if let Some(j) = rest.find('}') {
            let name = &rest[..j];
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                out.insert(name.to_string());
            }
        }
    }
    out
}

/// Value at a dotted key path, resolved like the JS `t()` lookup.
fn at<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |v, k| v.get(k))
}

#[test]
fn ui_placeholders_match() {
    let all = i18n();
    let mut paths = BTreeSet::new();
    key_paths(&all["en"], "", &mut paths);
    for p in paths {
        let (en, it) = (at(&all["en"], &p).unwrap(), at(&all["it"], &p).unwrap());
        if let (Value::String(en), Value::String(it)) = (en, it) {
            assert_eq!(
                placeholders(en),
                placeholders(it),
                "placeholders differ at {p}"
            );
        }
    }
}

/// Keys built at runtime (`t('err.'+code)`): only their prefix appears literally.
const DYNAMIC_PREFIXES: [&str; 1] = ["err."];

#[test]
fn ui_used_keys_exist() {
    let (start, end) = i18n_span();
    let outside = format!("{}{}", &HTML[..start], &HTML[end..]);
    let b = outside.as_bytes();
    let mut keys = BTreeSet::new();
    let mut dynamic = BTreeSet::new();
    // t('key' / t("key"), with `t` not part of a longer identifier.
    for (i, _) in outside.match_indices("t(") {
        if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'.') {
            continue;
        }
        let line_start = outside[..i].rfind('\n').map_or(0, |n| n + 1);
        if outside[line_start..i].trim_start().starts_with("//") {
            continue; // usage examples in JS comments
        }
        let q = b[i + 2];
        if q != b'\'' && q != b'"' {
            continue;
        }
        let body = &outside[i + 3..];
        let close = body.find(q as char).expect("unterminated t() key");
        let key = &body[..close];
        let next = body[close + 1..].trim_start().chars().next();
        if next == Some('+') {
            dynamic.insert(key.to_string());
        } else {
            keys.insert(key.to_string());
        }
    }
    // data-i18n="key", data-i18n-title="key", ...
    for (i, _) in outside.match_indices("data-i18n") {
        let rest = &outside[i..];
        let Some(eq) = rest.find("=\"") else { continue };
        if rest[..eq].contains(char::is_whitespace) {
            continue; // e.g. `[data-i18n]` selectors in the JS
        }
        let val = &rest[eq + 2..];
        keys.insert(val[..val.find('"').unwrap()].to_string());
    }
    assert!(keys.len() > 60, "too few keys found: {}", keys.len());
    assert_eq!(
        dynamic,
        DYNAMIC_PREFIXES.iter().map(|s| s.to_string()).collect()
    );
    let all = i18n();
    for l in ["en", "it"] {
        for k in &keys {
            assert!(at(&all[l], k).is_some(), "{l}: key {k:?} used but missing");
        }
        for p in DYNAMIC_PREFIXES {
            assert!(at(&all[l], p.trim_end_matches('.')).is_some_and(Value::is_object));
        }
    }
}

/// The token is read from `?t=` and then dropped from the address bar
/// (history, screenshots, shoulder surfing).
#[test]
fn ui_drops_token_from_url() {
    let read = HTML.find(".get('t')").expect("token read from ?t=");
    let rest = &HTML[read..];
    assert!(rest.contains(".delete('t')"), "?t= not removed");
    assert!(rest.contains("history.replaceState("), "URL not rewritten");
}

/// "zip to…": save dialog when the browser has one, plain download otherwise,
/// next to every zip link (rows, current folder, suggestions).
#[test]
fn ui_zip_to_with_fallback() {
    assert!(HTML.contains("typeof window.showSaveFilePicker === 'function'"));
    assert!(HTML.contains("'zipto_fallback_title'"));
    assert!(HTML.contains(".pipeTo("));
    assert!(HTML.contains("headers:{'X-Token':T}"));
    let zips = HTML.matches("/dl/zip?path=").count();
    let buttons = HTML.matches("${zipToBtn(").count();
    assert_eq!(zips, 4, "zip links (3 views + zipTo itself)");
    assert_eq!(buttons, 3);
}

/// ▶ cleanup actions and the certificate link are wired.
#[test]
fn ui_run_action_and_certificate_link() {
    assert!(HTML.contains("'/api/suggest/run'"));
    assert!(HTML.contains("data-act=\"run\""));
    assert!(HTML.contains("$('#runout').textContent = r.output"));
    assert!(HTML.contains("'/spacehound.crt?t='"));
    assert!(HTML.contains("location.protocol==='https:'"));
}
