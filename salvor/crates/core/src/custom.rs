//! User-defined signatures in PhotoRec's `photorec.sig` syntax:
//!
//! ```text
//! # extension  offset  magic[,magic...]  [footer=magic] [max=10M]
//! pfi   0  0x504649
//! note  0  "MYNOTE",0x01  footer="END"  max=2M
//! ```

use crate::cur::Cur;
use crate::formats::Carved;
use anyhow::{bail, ensure, Context, Result};

#[derive(Clone, Debug, PartialEq)]
pub struct Signature {
    pub ext: String,
    pub offset: usize,
    pub magic: Vec<u8>,
    pub footer: Option<Vec<u8>>,
    pub max: u64,
}

pub fn parse(text: &str) -> Result<Vec<Signature>> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        out.push(parse_line(line).with_context(|| format!("signature line {}: {line}", n + 1))?);
    }
    Ok(out)
}

fn parse_line(line: &str) -> Result<Signature> {
    let words = split(line)?;
    ensure!(words.len() >= 3, "expected: extension offset magic");
    let ext = words[0].trim_start_matches('.').to_lowercase();
    ensure!(!ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()), "bad extension");
    let mut s = Signature {
        ext,
        offset: words[1].parse().context("bad offset")?,
        magic: magic(&words[2])?,
        footer: None,
        max: 10 << 20,
    };
    ensure!(s.magic.len() >= 2, "magic must have at least 2 bytes");
    ensure!(s.offset + s.magic.len() <= crate::formats::LOOKAHEAD, "offset too large");
    for w in &words[3..] {
        match w.split_once('=') {
            Some(("footer", v)) => s.footer = Some(magic(v)?),
            Some(("max", v)) => {
                let digits = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
                let unit = match v[digits.len()..].to_uppercase().as_str() {
                    "" => 1,
                    "K" => 1 << 10,
                    "M" => 1 << 20,
                    "G" => 1u64 << 30,
                    _ => bail!("bad size unit"),
                };
                s.max = digits.parse::<u64>()?.checked_mul(unit).filter(|&m| m > 0).context("bad size")?;
            }
            _ => bail!("unknown option {w}"),
        }
    }
    Ok(s)
}

/// Splits at blanks outside quotes.
fn split(line: &str) -> Result<Vec<String>> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                out.last_mut().unwrap().push(c);
                out.last_mut().unwrap().extend(chars.next());
                continue;
            }
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !out.last().unwrap().is_empty() {
                    out.push(String::new());
                }
                continue;
            }
            _ => {}
        }
        out.last_mut().unwrap().push(c);
    }
    ensure!(!quoted, "unterminated string");
    out.retain(|w| !w.is_empty());
    Ok(out)
}

fn magic(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("0x") {
            let n = r.find(',').unwrap_or(r.len());
            let h = &r[..n];
            ensure!(!h.is_empty() && h.len() % 2 == 0 && h.is_ascii(), "bad hex value");
            for i in (0..n).step_by(2) {
                out.push(u8::from_str_radix(&h[i..i + 2], 16)?);
            }
            rest = &r[n..];
        } else if let Some(r) = rest.strip_prefix('"') {
            let mut it = r.char_indices();
            let end = loop {
                match it.next().context("unterminated string")? {
                    (i, '"') => break i,
                    (_, '\\') => {
                        let c = it.next().context("unterminated string")?.1;
                        let c = match c { 'n' => '\n', 'r' => '\r', 't' => '\t', '0' => '\0', c => c };
                        out.extend(c.to_string().bytes());
                    }
                    (_, c) => out.extend(c.to_string().bytes()),
                }
            };
            rest = &r[end + 1..];
        } else {
            bail!("magic must be 0x.. or \"text\"");
        }
        if let Some(r) = rest.strip_prefix(',') {
            ensure!(!r.is_empty(), "trailing comma");
            rest = r;
        } else {
            ensure!(rest.is_empty(), "unexpected text after magic");
        }
    }
    Ok(out)
}

impl Signature {
    pub fn matches(&self, b: &[u8]) -> bool {
        b.get(self.offset..self.offset + self.magic.len()) == Some(&self.magic)
    }

    pub fn identify(&self, c: &Cur) -> Carved {
        let end = self.footer.as_ref().and_then(|f| {
            c.find(f, (self.offset + self.magic.len()) as u64, self.max).map(|p| p + f.len() as u64)
        });
        Carved {
            size: end.unwrap_or(self.max).min(c.len()),
            ext: self.ext.clone(),
            complete: end.is_some(),
            title: None,
            modified: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_photorec_syntax() {
        let s = parse("# c\npfi 0 0x504649\n.note 4 \"MY \\\"N\",0x01 footer=\"E ND\" max=2M\n").unwrap();
        assert_eq!(s[0].magic, b"PFI");
        assert_eq!((s[1].ext.as_str(), s[1].offset, s[1].max), ("note", 4, 2 << 20));
        assert_eq!(s[1].magic, b"MY \"N\x01");
        assert_eq!(s[1].footer.as_deref(), Some(&b"E ND"[..]));
        for bad in ["a 0", "a x 0x1122", "a 0 0x1", "a 0 \"abc", "a 0 abc", "a 0 0x1122 max=1X", "../x 0 0x1122"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
