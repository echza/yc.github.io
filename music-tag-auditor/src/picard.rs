//! MusicBrainz Picard'ı seçili dosyalarla başlatma.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Komut satırı uzunluk sınırını aşmamak için: bundan fazla dosyada klasörler gönderilir.
const MAX_FILE_ARGS: usize = 1000;

/// Basit kabuk benzeri bölme: boşluklar ayırır, "çift" ve 'tek' tırnak desteklenir.
pub fn split_command(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for c in cmd.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                has = true;
            }
            (None, c) if c.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Picard'ı verilen dosyalarla açar. Çok sayıda dosyada üst klasörleri gönderir.
/// Gönderilen öğe sayısını döndürür.
pub fn open_in_picard(command: &str, files: &[PathBuf]) -> Result<String, String> {
    let parts = split_command(command);
    let Some((prog, args)) = parts.split_first() else {
        return Err("Picard komutu ayarlanmamış".into());
    };
    if files.is_empty() {
        return Err("Seçili dosya yok".into());
    }
    let (targets, what): (Vec<PathBuf>, &str) = if files.len() > MAX_FILE_ARGS {
        let dirs: BTreeSet<PathBuf> = files
            .iter()
            .filter_map(|f| f.parent().map(|p| p.to_path_buf()))
            .collect();
        (dirs.into_iter().collect(), "klasör")
    } else {
        (files.to_vec(), "dosya")
    };
    Command::new(prog)
        .args(args)
        .args(&targets)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("“{prog}” başlatılamadı: {e}"))?;
    Ok(format!("Picard'a {} {what} gönderildi", targets.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split() {
        assert_eq!(split_command("picard"), vec!["picard"]);
        assert_eq!(
            split_command("flatpak run org.musicbrainz.Picard"),
            vec!["flatpak", "run", "org.musicbrainz.Picard"]
        );
        assert_eq!(
            split_command("\"/opt/My Apps/picard\" -s"),
            vec!["/opt/My Apps/picard", "-s"]
        );
    }
}
