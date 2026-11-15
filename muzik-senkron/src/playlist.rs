//! Playlist içe aktarma: M3U / M3U8, PLS ve XSPF.

use std::path::{Path, PathBuf};

use gtk::prelude::*;

pub const PLAYLIST_EXTS: &[&str] = &["m3u", "m3u8", "pls", "xspf"];

pub fn is_playlist(path: &Path) -> bool {
    crate::track::ext_lower(path).is_some_and(|e| PLAYLIST_EXTS.contains(&e.as_str()))
}

/// Playlist dosyasındaki şarkıların yollarını döndürür (göreli yollar playlist klasörüne göre çözülür).
pub fn parse(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let base = path.parent().unwrap_or(Path::new("/"));
    let ext = crate::track::ext_lower(path).unwrap_or_default();

    let entries: Vec<String> = match ext.as_str() {
        "pls" => text
            .lines()
            .filter_map(|l| {
                let l = l.trim();
                let (k, v) = l.split_once('=')?;
                k.trim().to_lowercase().starts_with("file").then(|| v.trim().to_string())
            })
            .collect(),
        "xspf" => {
            let mut v = Vec::new();
            let mut rest = text;
            while let Some(s) = rest.find("<location>") {
                rest = &rest[s + 10..];
                if let Some(e) = rest.find("</location>") {
                    v.push(xml_unescape(rest[..e].trim()));
                    rest = &rest[e..];
                } else {
                    break;
                }
            }
            v
        }
        _ => text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_string)
            .collect(),
    };

    Ok(entries.into_iter().filter_map(|e| resolve(&e, base)).collect())
}

fn resolve(entry: &str, base: &Path) -> Option<PathBuf> {
    if entry.contains("://") {
        if entry.starts_with("file://") {
            return gtk::gio::File::for_uri(entry).path();
        }
        return None; // http akışları vb. desteklenmez
    }
    // Windows'ta oluşturulmuş listelerdeki ters eğik çizgiler
    let entry = entry.replace('\\', "/");
    let p = PathBuf::from(&entry);
    Some(if p.is_absolute() { p } else { base.join(p) })
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_all_formats() {
        let dir = std::env::temp_dir().join(format!("pl_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let m3u = dir.join("a.m3u8");
        std::fs::write(&m3u, "#EXTM3U\n#EXTINF:1,x\nsub/a.mp3\n/abs/b.flac\n").unwrap();
        assert_eq!(parse(&m3u).unwrap(), vec![dir.join("sub/a.mp3"), PathBuf::from("/abs/b.flac")]);
        let pls = dir.join("a.pls");
        std::fs::write(&pls, "[playlist]\nFile1=/x/y.mp3\nTitle1=y\nNumberOfEntries=1\n").unwrap();
        assert_eq!(parse(&pls).unwrap(), vec![PathBuf::from("/x/y.mp3")]);
        let xspf = dir.join("a.xspf");
        std::fs::write(&xspf, "<track><location>file:///m/%C5%9Eark%C4%B1%20A&amp;B.mp3</location></track>").unwrap();
        assert_eq!(parse(&xspf).unwrap(), vec![PathBuf::from("/m/Şarkı A&B.mp3")]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
