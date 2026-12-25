//! Every text in the sources must be in every catalogue, and nothing else.
//!
//! `SALVOR_POT=1 cargo test --test translations` prints a fresh template.

use std::collections::BTreeMap;
use std::path::Path;

/// The string literal at the start of `s`, still escaped.
fn literal(s: &str) -> Option<&str> {
    let s = s.trim_start().strip_prefix('"')?;
    let mut esc = false;
    s.char_indices()
        .find(|&(_, c)| {
            let end = c == '"' && !esc;
            esc = c == '\\' && !esc;
            end
        })
        .map(|(i, _)| &s[..i])
}

fn sources() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dirs = vec![root.join("src"), root.join("../gtk/src")];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            for start in ["tr(", "trf!(", "mark("] {
                for (i, _) in text.match_indices(start) {
                    let own = text[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric() && c != '_');
                    if let Some(s) = literal(&text[i + start.len()..]).filter(|_| own) {
                        out.insert(s.to_string(), p.file_name().unwrap().to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    out
}

#[test]
fn catalogues_are_complete() {
    let used = sources();
    assert!(used.len() > 100);
    if std::env::var_os("SALVOR_POT").is_some() {
        used.iter().for_each(|(s, f)| println!("#: {f}\nmsgid \"{s}\"\nmsgstr \"\"\n"));
    }
    let mut wrong = Vec::new();
    for e in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../po")).unwrap() {
        let p = e.unwrap().path();
        let po = String::leak(std::fs::read_to_string(&p).unwrap());
        let have = salvor_core::i18n::parse(po);
        let plain = |s: &str| s.replace("\\n", "\n").replace("\\\"", "\"");
        for s in used.keys() {
            match have.get(&plain(s)) {
                None => wrong.push(format!("missing: {s}")),
                Some(t) if t.matches('{').count() != s.matches('{').count() => wrong.push(format!("placeholders: {s}")),
                Some(t) if t.contains('_') != s.contains('_') => wrong.push(format!("mnemonic: {s}")),
                _ => {}
            }
        }
        wrong.extend(have.keys().filter(|k| !used.keys().any(|s| plain(s) == **k)).map(|k| format!("unused: {k}")));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn arguments_can_change_places() {
    use salvor_core::i18n::fill;
    assert_eq!(fill("{} of {}", &[&1, &2]), "1 of 2");
    assert_eq!(fill("{1} / {0}!", &[&"a{b}", &2]), "2 / a{b}!");
}
