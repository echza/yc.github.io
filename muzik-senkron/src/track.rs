//! Şarkı modeli, etiket okuma ve telefondaki hedef yolun (Sanatçı/Albüm/Dosya) üretimi.

use std::path::{Path, PathBuf};

use lofty::prelude::*;

/// Desteklenen ses dosyası uzantıları.
pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "mp4", "aac", "wav", "wma", "ape", "wv", "aiff",
    "aif", "mpc", "dsf",
];

pub const UNKNOWN_ARTIST: &str = "Bilinmeyen Sanatçı";
pub const UNKNOWN_ALBUM: &str = "Bilinmeyen Albüm";

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Pending,
    Uploading(f64),
    Sent,
    Skipped(String),
    Error(String),
}

impl Status {
    pub fn label(&self) -> String {
        match self {
            Status::Pending => "Bekliyor".into(),
            Status::Uploading(f) => format!("Gönderiliyor %{:.0}", f * 100.0),
            Status::Sent => "✔ Gönderildi".into(),
            Status::Skipped(r) => format!("↷ Atlandı: {r}"),
            Status::Error(e) => format!("✖ Hata: {e}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Track {
    pub id: u64,
    pub path: PathBuf,
    pub artist: String,
    pub album: String,
    pub title: String,
    pub size: u64,
    /// Hedef klasöre göre göreli yol: "Sanatçı/Albüm/01 - Şarkı.mp3"
    pub rel_path: String,
    pub status: Status,
}

impl Track {
    /// Aynı şarkıyı listede ikinci kez göstermemek için kullanılan anahtar.
    pub fn dedup_key(&self) -> String {
        self.rel_path.to_lowercase()
    }
}

pub fn is_audio(path: &Path) -> bool {
    ext_lower(path).is_some_and(|e| AUDIO_EXTS.contains(&e.as_str()))
}

pub fn ext_lower(path: &Path) -> Option<String> {
    path.extension().map(|e| e.to_string_lossy().to_lowercase())
}

/// Dosyanın etiketlerini okuyup bir `Track` oluşturur.
pub fn read_track(path: &Path, id: u64) -> std::io::Result<Track> {
    let meta = std::fs::metadata(path)?;
    let (mut artist, mut album, mut title, mut track_no) = (None, None, None, None);

    if let Ok(tagged) = lofty::read_from_path(path) {
        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            // Albümlerin dağılmaması için önce "Albüm Sanatçısı", yoksa "Sanatçı"
            artist = tag
                .get_string(ItemKey::AlbumArtist)
                .map(str::to_string)
                .or_else(|| tag.artist().map(|s| s.to_string()));
            album = tag.album().map(|s| s.to_string());
            title = tag.title().map(|s| s.to_string());
            track_no = tag.track();
        }
    }

    let clean = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let artist = clean(artist).unwrap_or_else(|| UNKNOWN_ARTIST.to_string());
    let album = clean(album).unwrap_or_else(|| UNKNOWN_ALBUM.to_string());
    let title = clean(title);

    let ext = ext_lower(path).unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "parca".into());
    let file_name = match (&title, track_no) {
        (Some(t), Some(n)) if n > 0 => format!("{n:02} - {}", sanitize(t)),
        (Some(t), _) => sanitize(t),
        (None, _) => sanitize(&stem),
    };
    let rel_path = format!("{}/{}/{}.{}", sanitize(&artist), sanitize(&album), file_name, ext);

    Ok(Track {
        id,
        path: path.to_path_buf(),
        artist,
        album,
        title: title.unwrap_or(stem),
        size: meta.len(),
        rel_path,
        status: Status::Pending,
    })
}

/// Android (FAT/exFAT/sdcardfs) için geçersiz karakterleri temizler.
pub fn sanitize(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Sonda nokta/boşluk FAT'ta sorun çıkarır
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    let out = out.trim_start().to_string();
    let out: String = out.chars().take(120).collect();
    if out.is_empty() { "_".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sanitize_works() {
        assert_eq!(sanitize("AC/DC"), "AC_DC");
        assert_eq!(sanitize("What?. "), "What_");
        assert_eq!(sanitize("  "), "_");
        assert_eq!(sanitize("Şebnem Ferah"), "Şebnem Ferah");
    }
}
