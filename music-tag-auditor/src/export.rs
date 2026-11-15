//! CSV / JSON dışa aktarma.

use crate::model::{FileReport, Summary};
use std::path::Path;

pub fn write_csv(path: &Path, reports: &[&FileReport]) -> Result<(), String> {
    let mut w = csv::Writer::from_path(path).map_err(|e| e.to_string())?;
    w.write_record([
        "durum",
        "dosya",
        "format",
        "etiketler",
        "başlık",
        "sanatçı",
        "albüm",
        "albüm sanatçısı",
        "parça",
        "disk",
        "tarih",
        "mb_recording_id",
        "mb_release_id",
        "picard_etiketli",
        "bulgu_kodları",
        "bulgular",
    ])
    .map_err(|e| e.to_string())?;
    for r in reports {
        let opt = |o: &Option<String>| o.clone().unwrap_or_default();
        let num = |n: Option<u32>, t: Option<u32>| match (n, t) {
            (Some(n), Some(t)) => format!("{n}/{t}"),
            (Some(n), None) => n.to_string(),
            _ => String::new(),
        };
        w.write_record([
            r.severity().label().to_string(),
            r.path.to_string_lossy().into_owned(),
            r.format.clone(),
            r.tag_types.join(", "),
            opt(&r.title),
            opt(&r.artist),
            opt(&r.album),
            opt(&r.album_artist),
            num(r.track, r.track_total),
            num(r.disc, r.disc_total),
            opt(&r.date),
            opt(&r.mb.recording_id),
            opt(&r.mb.release_id),
            if r.is_picard_tagged() {
                "evet"
            } else {
                "hayır"
            }
            .to_string(),
            r.issues
                .iter()
                .map(|i| i.code)
                .collect::<Vec<_>>()
                .join(";"),
            r.issues
                .iter()
                .map(|i| format!("[{}] {}", i.severity.label(), i.message))
                .collect::<Vec<_>>()
                .join(" | "),
        ])
        .map_err(|e| e.to_string())?;
    }
    w.flush().map_err(|e| e.to_string())
}

pub fn write_json(path: &Path, reports: &[&FileReport]) -> Result<(), String> {
    #[derive(serde::Serialize)]
    struct Out<'a> {
        summary: Summary,
        files: &'a [&'a FileReport],
    }
    let out = Out {
        summary: Summary::from_reports(reports.iter().copied()),
        files: reports,
    };
    let f = std::fs::File::create(path).map_err(|e| e.to_string())?;
    serde_json::to_writer_pretty(std::io::BufWriter::new(f), &out).map_err(|e| e.to_string())
}

/// Uzantıya göre (.json / diğer → CSV) yazar.
pub fn write_auto(path: &Path, reports: &[&FileReport]) -> Result<(), String> {
    let is_json = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if is_json {
        write_json(path, reports)
    } else {
        write_csv(path, reports)
    }
}

/// Picard'a toplu yükleme için yol listesi (her satırda bir yol).
pub fn write_path_list(path: &Path, reports: &[&FileReport]) -> Result<(), String> {
    let mut s = String::new();
    for r in reports {
        s.push_str(&r.path.to_string_lossy());
        s.push('\n');
    }
    std::fs::write(path, s).map_err(|e| e.to_string())
}
