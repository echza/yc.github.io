//! Kalıcı ayarlar (~/.config/music-tag-auditor/settings.json).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Son seçilen kütüphane klasörü.
    pub last_folder: Option<PathBuf>,
    /// Picard'ı başlatan komut (ör. `picard` veya `flatpak run org.musicbrainz.Picard`).
    pub picard_command: String,

    /// Sanatçı / albüm sanatçısı MBID'leri zorunlu olsun.
    pub require_artist_ids: bool,
    /// Release Group ID zorunlu olsun.
    pub require_release_group_id: bool,
    /// Release Track ID zorunlu olsun.
    pub require_track_id: bool,
    /// Gömülü kapak resmi zorunlu olsun.
    pub require_cover_art: bool,
    /// AcoustID zorunlu olsun.
    pub require_acoustid: bool,
    /// MP3'lerde ID3v2.4 beklensin (Picard varsayılanı). Kapalıysa v2.3 de kabul edilir.
    pub prefer_id3v24: bool,
    /// Albüm / klasör tutarlılık denetimleri.
    pub album_checks: bool,
    /// Sembolik bağlantıları izle.
    pub follow_symlinks: bool,
    /// Gizli klasörleri (. ile başlayan) atla.
    pub skip_hidden: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            last_folder: None,
            picard_command: "picard".into(),
            require_artist_ids: true,
            require_release_group_id: true,
            require_track_id: true,
            require_cover_art: false,
            require_acoustid: false,
            prefer_id3v24: false,
            album_checks: true,
            follow_symlinks: false,
            skip_hidden: true,
        }
    }
}

fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("music-tag-auditor").join("settings.json"))
}

impl Settings {
    pub fn load() -> Self {
        config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = config_path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self)
            && let Err(e) = std::fs::write(&path, json)
        {
            eprintln!("Ayarlar kaydedilemedi ({}): {e}", path.display());
        }
    }
}
