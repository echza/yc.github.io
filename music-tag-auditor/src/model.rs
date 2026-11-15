//! Tarama sonuçlarının veri modeli.

use serde::Serialize;
use std::path::PathBuf;

/// Bir sorunun önem derecesi. Sıralama önemlidir: büyük olan daha ciddidir.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum Severity {
    Ok,
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Ok => "Temiz",
            Severity::Info => "Bilgi",
            Severity::Warning => "Uyarı",
            Severity::Error => "Hata",
        }
    }

    pub fn icon_name(self) -> &'static str {
        match self {
            Severity::Ok => "emblem-ok-symbolic",
            Severity::Info => "dialog-information-symbolic",
            Severity::Warning => "dialog-warning-symbolic",
            Severity::Error => "dialog-error-symbolic",
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            Severity::Ok => "success",
            Severity::Info => "accent",
            Severity::Warning => "warning",
            Severity::Error => "error",
        }
    }
}

/// Tek bir bulgu.
#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    pub severity: Severity,
    /// Makine tarafından okunabilir kısa kod (ör. `mb.recording.missing`).
    pub code: &'static str,
    pub message: String,
}

impl Issue {
    pub fn new(severity: Severity, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            severity,
            code,
            message: message.into(),
        }
    }
}

/// Picard'ın yazdığı MusicBrainz kimlikleri.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MbIds {
    pub recording_id: Option<String>,
    pub track_id: Option<String>,
    pub release_id: Option<String>,
    pub release_group_id: Option<String>,
    pub artist_ids: Vec<String>,
    pub album_artist_ids: Vec<String>,
}

/// Bir dosyanın tarama raporu.
#[derive(Debug, Clone, Serialize)]
pub struct FileReport {
    pub path: PathBuf,
    /// Seçilen kök klasöre göre göreli yol (görüntüleme için).
    pub display_path: String,
    pub format: String,
    pub tag_types: Vec<String>,
    pub id3v2_version: Option<u8>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track: Option<u32>,
    pub track_total: Option<u32>,
    pub disc: Option<u32>,
    pub disc_total: Option<u32>,
    pub date: Option<String>,
    pub mb: MbIds,
    pub acoustid: Option<String>,
    /// `None`: kapak denetimi kapalı olduğu için okunmadı.
    pub has_cover: Option<bool>,
    pub duration_secs: Option<u64>,
    pub bitrate_kbps: Option<u32>,
    /// Okunabilen tüm etiket alanları (görüntüleme için).
    pub fields: Vec<(String, String)>,
    pub issues: Vec<Issue>,
}

impl FileReport {
    pub fn new(path: PathBuf, display_path: String) -> Self {
        Self {
            path,
            display_path,
            format: String::new(),
            tag_types: Vec::new(),
            id3v2_version: None,
            title: None,
            artist: None,
            album: None,
            album_artist: None,
            track: None,
            track_total: None,
            disc: None,
            disc_total: None,
            date: None,
            mb: MbIds::default(),
            acoustid: None,
            has_cover: None,
            duration_secs: None,
            bitrate_kbps: None,
            fields: Vec::new(),
            issues: Vec::new(),
        }
    }

    /// En ciddi bulgunun derecesi.
    pub fn severity(&self) -> Severity {
        self.issues
            .iter()
            .map(|i| i.severity)
            .max()
            .unwrap_or(Severity::Ok)
    }

    /// Picard ile etiketlenmiş sayılır mı? (Kayıt ve albüm kimliği mevcut ve geçerli.)
    pub fn is_picard_tagged(&self) -> bool {
        let valid = |o: &Option<String>| o.as_deref().is_some_and(crate::checks::is_valid_mbid);
        valid(&self.mb.recording_id) && valid(&self.mb.release_id)
    }

    pub fn issues_summary(&self) -> String {
        let mut v: Vec<&Issue> = self
            .issues
            .iter()
            .filter(|i| i.severity >= Severity::Warning)
            .collect();
        if v.is_empty() {
            v = self.issues.iter().collect();
        }
        v.sort_by(|a, b| b.severity.cmp(&a.severity));
        v.iter()
            .map(|i| i.message.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Tarama özeti.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct Summary {
    pub total: usize,
    pub ok: usize,
    pub info: usize,
    pub warning: usize,
    pub error: usize,
    pub picard_tagged: usize,
}

impl Summary {
    pub fn add(&mut self, r: &FileReport) {
        self.total += 1;
        match r.severity() {
            Severity::Ok => self.ok += 1,
            Severity::Info => self.info += 1,
            Severity::Warning => self.warning += 1,
            Severity::Error => self.error += 1,
        }
        if r.is_picard_tagged() {
            self.picard_tagged += 1;
        }
    }

    pub fn from_reports<'a>(it: impl IntoIterator<Item = &'a FileReport>) -> Self {
        let mut s = Self::default();
        for r in it {
            s.add(r);
        }
        s
    }
}
