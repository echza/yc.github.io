//! Kalıcı veriler: bağlantı ayarları ve "gönderilmiş şarkılar" geçmişi (tekrar gönderimi önlemek için).

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

fn data_dir() -> PathBuf {
    let d = gtk::glib::user_data_dir().join("muzik-senkron");
    std::fs::create_dir_all(&d).ok();
    d
}

fn write_private(path: &PathBuf, data: &str) {
    if std::fs::write(path, data).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub anonymous: bool,
    /// FTP kökünden itibaren müzik klasörü. CX'te kök = /sdcard olduğu için "/Music" => /sdcard/Music
    pub base_dir: String,
    pub overwrite: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: "192.168.1.".into(),
            port: 3721,
            user: String::new(),
            password: String::new(),
            anonymous: true,
            base_dir: "/Music".into(),
            overwrite: false,
        }
    }
}

impl Config {
    fn path() -> PathBuf {
        data_dir().join("ayarlar.json")
    }
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            write_private(&Self::path(), &s);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub remote_path: String,
    pub size: u64,
    pub sent_at: u64,
}

/// İçerik özeti (BLAKE3) → telefondaki konum.
#[derive(Default, Debug, Serialize, Deserialize)]
pub struct History {
    pub entries: HashMap<String, HistoryEntry>,
}

impl History {
    fn path() -> PathBuf {
        data_dir().join("gecmis.json")
    }
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) {
        if let Ok(s) = serde_json::to_string(self) {
            write_private(&Self::path(), &s);
        }
    }
    pub fn clear() {
        let _ = std::fs::remove_file(Self::path());
    }
    pub fn record(&mut self, hash: String, remote_path: String, size: u64) {
        let sent_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.entries.insert(hash, HistoryEntry { remote_path, size, sent_at });
    }
}

pub fn hash_file(path: &std::path::Path) -> std::io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut f = std::fs::File::open(path)?;
    std::io::copy(&mut f, &mut hasher)?;
    Ok(hasher.finalize().to_hex().to_string())
}
