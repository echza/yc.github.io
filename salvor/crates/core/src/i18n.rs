//! Translations. The catalogues in `po/` are ordinary gettext files, built
//! into the program. Only programs that call [`init`] are translated.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;

const LANGUAGES: &[(&str, &str)] = &[("tr", include_str!("../../../po/tr.po"))];

type Catalogue = HashMap<String, &'static str>;
static CURRENT: OnceLock<Catalogue> = OnceLock::new();

/// Picks the language like gettext does: `LANGUAGE`, then `LC_ALL`,
/// `LC_MESSAGES` and `LANG`.
pub fn init() {
    let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    let locale = var("LC_ALL").or_else(|| var("LC_MESSAGES")).or_else(|| var("LANG")).unwrap_or_default();
    // The C locale switches translations off altogether.
    if locale.is_empty() || locale == "POSIX" || locale == "C" || locale.starts_with("C.") {
        return;
    }
    let wanted = var("LANGUAGE").unwrap_or(locale);
    for w in wanted.split(':') {
        let lang = w.split(['_', '.', '@']).next().unwrap_or_default();
        if lang == "en" {
            return;
        }
        if let Some((_, po)) = LANGUAGES.iter().find(|l| l.0 == lang) {
            let _ = CURRENT.set(parse(po));
            return;
        }
    }
}

/// Translates `s`, or returns it as it is.
pub fn tr(s: &str) -> &str {
    CURRENT.get().and_then(|c| c.get(s)).copied().unwrap_or(s)
}

/// Marks a text for translation that is passed to [`tr`] later.
pub const fn mark(s: &'static str) -> &'static str {
    s
}

/// `format!` with a translated pattern. Placeholders are `{}`; a translation
/// may use `{0}`, `{1}`... to change their order.
#[macro_export]
macro_rules! trf {
    ($pattern:literal $(, $arg:expr)* $(,)?) => {
        $crate::i18n::fill($crate::i18n::tr($pattern), &[$(&$arg as &dyn std::fmt::Display),*])
    };
}

pub fn fill(pattern: &str, args: &[&dyn Display]) -> String {
    let mut out = String::new();
    let mut rest = pattern;
    let mut next = 0;
    while let Some((before, tail)) = rest.split_once('{') {
        out += before;
        let Some((index, tail)) = tail.split_once('}') else { break };
        let i = index.parse().unwrap_or(next);
        next += 1;
        if let Some(a) = args.get(i) {
            out += &a.to_string();
        }
        rest = tail;
    }
    out + rest
}

/// Reads `msgid`/`msgstr` pairs. Untranslated and fuzzy entries are left out.
/// Every string must stand on one line.
pub fn parse(po: &'static str) -> Catalogue {
    let mut out = Catalogue::new();
    let mut id = String::new();
    let mut fuzzy = false;
    for line in po.lines() {
        if line.starts_with("#,") {
            fuzzy = line.contains("fuzzy");
        } else if let Some(s) = line.strip_prefix("msgid ") {
            id = unquote(s);
        } else if let Some(s) = line.strip_prefix("msgstr ") {
            let s = unquote(s);
            if !fuzzy && !id.is_empty() && !s.is_empty() {
                out.insert(std::mem::take(&mut id), String::leak(s));
            }
            fuzzy = false;
        }
    }
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(s);
    s.replace("\\n", "\n").replace("\\\"", "\"").replace("\\\\", "\\")
}
