//! MusicBrainz web servisi ile çevrimiçi doğrulama.
//!
//! Dosyadaki Recording ID'nin MusicBrainz'de gerçekten var olduğunu, başlığın ve
//! sürenin eşleştiğini ve Release ID'nin o kaydı içerdiğini denetler.
//! MusicBrainz kuralı gereği saniyede en fazla 1 istek gönderilir.

use crate::checks::is_valid_mbid;
use crate::model::{FileReport, Issue, Severity};
use serde::Deserialize;
use std::time::{Duration, Instant};

const USER_AGENT: &str = concat!(
    "MusicTagAuditor/",
    env!("CARGO_PKG_VERSION"),
    " ( https://github.com/echza/yc.github.io )"
);
const MIN_INTERVAL: Duration = Duration::from_millis(1100);

#[derive(Deserialize)]
struct Recording {
    id: String,
    title: String,
    length: Option<u64>,
    #[serde(default)]
    releases: Vec<Release>,
}

#[derive(Deserialize)]
struct Release {
    id: String,
}

pub struct Verifier {
    agent: ureq::Agent,
    last: Option<Instant>,
}

impl Default for Verifier {
    fn default() -> Self {
        Self::new()
    }
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

impl Verifier {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .user_agent(USER_AGENT)
            .build()
            .into();
        Self { agent, last: None }
    }

    fn throttle(&mut self) {
        if let Some(last) = self.last {
            let since = last.elapsed();
            if since < MIN_INTERVAL {
                std::thread::sleep(MIN_INTERVAL - since);
            }
        }
        self.last = Some(Instant::now());
    }

    fn fetch(&mut self, id: &str) -> Result<Option<Recording>, String> {
        let url = format!("https://musicbrainz.org/ws/2/recording/{id}?inc=releases&fmt=json");
        for attempt in 0..3 {
            self.throttle();
            match self.agent.get(&url).call() {
                Ok(mut resp) => {
                    return resp
                        .body_mut()
                        .read_json::<Recording>()
                        .map(Some)
                        .map_err(|e| e.to_string());
                }
                Err(ureq::Error::StatusCode(404)) => return Ok(None),
                Err(ureq::Error::StatusCode(503)) if attempt < 2 => {
                    std::thread::sleep(Duration::from_secs(2 << attempt));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("MusicBrainz sunucusu meşgul (503)".into())
    }

    /// Bir dosyayı çevrimiçi doğrular; eklenmesi gereken bulguları döndürür.
    pub fn verify(&mut self, r: &FileReport) -> Vec<Issue> {
        let mut out = Vec::new();
        let Some(rec_id) = r.mb.recording_id.as_deref().filter(|s| is_valid_mbid(s)) else {
            return out; // Çevrimdışı denetim zaten bildirdi.
        };
        match self.fetch(rec_id) {
            Err(e) => out.push(Issue::new(
                Severity::Info,
                "online.failed",
                format!("Çevrimiçi doğrulama yapılamadı: {e}"),
            )),
            Ok(None) => out.push(Issue::new(
                Severity::Error,
                "online.recording_not_found",
                "Recording ID MusicBrainz'de bulunamadı (silinmiş veya hatalı)",
            )),
            Ok(Some(rec)) => {
                if rec.id != rec_id {
                    out.push(Issue::new(
                        Severity::Warning,
                        "online.recording_merged",
                        format!(
                            "Kayıt MusicBrainz'de birleştirilmiş (yeni ID {}); Picard ile yenileyin",
                            rec.id
                        ),
                    ));
                }
                if let Some(title) = &r.title
                    && normalize(title) != normalize(&rec.title)
                {
                    out.push(Issue::new(
                        Severity::Warning,
                        "online.title_mismatch",
                        format!("Başlık MusicBrainz ile uyuşmuyor: “{}” beklenir", rec.title),
                    ));
                }
                if let (Some(len_ms), Some(secs)) = (rec.length, r.duration_secs) {
                    let diff = (len_ms as i64 / 1000 - secs as i64).abs();
                    if diff > 10 {
                        out.push(Issue::new(
                            Severity::Warning,
                            "online.length_mismatch",
                            format!(
                                "Süre MusicBrainz kaydından {diff} sn farklı (yanlış kayda eşlenmiş olabilir)"
                            ),
                        ));
                    }
                }
                if let Some(rel) = r.mb.release_id.as_deref()
                    && !rec.releases.is_empty()
                    && !rec.releases.iter().any(|x| x.id == rel)
                {
                    out.push(Issue::new(
                        Severity::Warning,
                        "online.release_mismatch",
                        "Release ID bu kaydı içeren yayınlar arasında değil",
                    ));
                }
                if out.is_empty() {
                    out.push(Issue::new(
                        Severity::Ok,
                        "online.ok",
                        "MusicBrainz ile çevrimiçi doğrulandı",
                    ));
                }
            }
        }
        out
    }
}
