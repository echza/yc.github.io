//! Albüm / klasör düzeyinde tutarlılık denetimleri.
//!
//! Picard bir albümü bir bütün olarak etiketler; aynı klasördeki parçaların
//! MusicBrainz kimlikleri ve albüm alanları tutarlı olmalıdır.

use crate::model::{FileReport, Issue, Severity};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

/// Albüm denetimi için bir dosyadan gereken alanlar.
#[derive(Debug, Clone)]
pub struct AlbumEntry {
    pub dir: PathBuf,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub date: Option<String>,
    pub release_id: Option<String>,
    pub disc: Option<u32>,
    pub track: Option<u32>,
    pub track_total: Option<u32>,
    pub picard_tagged: bool,
    pub readable: bool,
}

impl From<&FileReport> for AlbumEntry {
    fn from(r: &FileReport) -> Self {
        Self {
            dir: r.path.parent().map(|p| p.to_path_buf()).unwrap_or_default(),
            album: r.album.as_ref().map(|s| s.trim().to_string()),
            album_artist: r.album_artist.as_ref().map(|s| s.trim().to_string()),
            date: r.date.as_ref().map(|s| s.trim().to_string()),
            release_id: r.mb.release_id.as_ref().map(|s| s.trim().to_lowercase()),
            disc: r.disc,
            track: r.track,
            track_total: r.track_total,
            picard_tagged: r.is_picard_tagged(),
            readable: r
                .issues
                .iter()
                .all(|i| i.code != "file.unreadable" && i.code != "format.unsupported"),
        }
    }
}

fn distinct<'a>(it: impl Iterator<Item = Option<&'a String>>) -> Vec<&'a String> {
    let mut v: Vec<&String> = it.flatten().collect();
    v.sort();
    v.dedup();
    v
}

/// Denetimleri çalıştırır; (dosya sırası, ek bulgular) döndürür.
pub fn album_checks(entries: &[AlbumEntry]) -> Vec<(usize, Vec<Issue>)> {
    let mut out: BTreeMap<usize, Vec<Issue>> = BTreeMap::new();
    let mut push = |i: usize, issue: Issue| out.entry(i).or_default().push(issue);

    // --- Klasöre göre ------------------------------------------------------
    let mut by_dir: HashMap<&PathBuf, Vec<usize>> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        by_dir.entry(&e.dir).or_default().push(i);
    }

    for idxs in by_dir.values() {
        if idxs.len() < 2 {
            continue;
        }
        let tagged = idxs.iter().filter(|&&i| entries[i].picard_tagged).count();
        // Klasördeki parçaların bir kısmı Picard'lı, bir kısmı değil.
        if tagged > 0 && tagged < idxs.len() {
            for &i in idxs {
                if !entries[i].picard_tagged && entries[i].readable {
                    push(
                        i,
                        Issue::new(
                            Severity::Warning,
                            "album.partially_tagged",
                            format!(
                                "Klasördeki {tagged}/{} parça Picard ile etiketli, bu dosya değil",
                                idxs.len()
                            ),
                        ),
                    );
                }
            }
        }

        // Aynı albüm adı, farklı Release ID → Picard parçaları farklı yayınlara eşlemiş.
        let mut by_album: HashMap<&String, Vec<usize>> = HashMap::new();
        for &i in idxs {
            if let Some(a) = &entries[i].album {
                by_album.entry(a).or_default().push(i);
            }
        }
        for (album, ids) in &by_album {
            let releases = distinct(ids.iter().map(|&i| entries[i].release_id.as_ref()));
            if releases.len() > 1 {
                for &i in ids {
                    push(
                        i,
                        Issue::new(
                            Severity::Warning,
                            "album.split_release",
                            format!(
                                "“{album}” albümünün parçaları {} farklı MusicBrainz yayınına eşlenmiş",
                                releases.len()
                            ),
                        ),
                    );
                }
            }
        }
    }

    // --- Release ID'ye göre ------------------------------------------------
    let mut by_release: HashMap<&String, Vec<usize>> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        if let Some(rid) = &e.release_id {
            by_release.entry(rid).or_default().push(i);
        }
    }

    for idxs in by_release.values() {
        let field_check = |name: &str,
                           code: &'static str,
                           get: &dyn Fn(&AlbumEntry) -> Option<&String>,
                           push: &mut dyn FnMut(usize, Issue)| {
            let vals = distinct(idxs.iter().map(|&i| get(&entries[i])));
            if vals.len() > 1 {
                let shown: Vec<String> = vals.iter().take(3).map(|v| format!("“{v}”")).collect();
                for &i in idxs {
                    push(
                        i,
                        Issue::new(
                            Severity::Warning,
                            code,
                            format!(
                                "Aynı Release ID'deki parçalarda farklı {name}: {}",
                                shown.join(", ")
                            ),
                        ),
                    );
                }
            }
        };
        field_check(
            "albüm adı",
            "album.inconsistent_title",
            &|e| e.album.as_ref(),
            &mut push,
        );
        field_check(
            "albüm sanatçısı",
            "album.inconsistent_artist",
            &|e| e.album_artist.as_ref(),
            &mut push,
        );
        field_check(
            "tarih",
            "album.inconsistent_date",
            &|e| e.date.as_ref(),
            &mut push,
        );

        // Birden fazla klasöre dağılmış yayın.
        let dirs: HashSet<&PathBuf> = idxs.iter().map(|&i| &entries[i].dir).collect();
        // Çok diskli albümlerin "CD1/CD2" alt klasörleri normaldir: farklı disklerse uyarma.
        if dirs.len() > 1 {
            let mut disc_dirs: HashMap<Option<u32>, HashSet<&PathBuf>> = HashMap::new();
            for &i in idxs {
                disc_dirs
                    .entry(entries[i].disc)
                    .or_default()
                    .insert(&entries[i].dir);
            }
            if disc_dirs.values().any(|d| d.len() > 1) {
                for &i in idxs {
                    push(
                        i,
                        Issue::new(
                            Severity::Info,
                            "album.scattered",
                            format!("Bu yayının parçaları {} farklı klasörde", dirs.len()),
                        ),
                    );
                }
            }
        }

        // Disk başına: yinelenen ve eksik parça numaraları.
        let mut by_disc: HashMap<u32, Vec<usize>> = HashMap::new();
        for &i in idxs {
            by_disc
                .entry(entries[i].disc.unwrap_or(1))
                .or_default()
                .push(i);
        }
        for (disc, d_idxs) in &by_disc {
            let mut seen: HashMap<u32, Vec<usize>> = HashMap::new();
            for &i in d_idxs {
                if let Some(t) = entries[i].track {
                    seen.entry(t).or_default().push(i);
                }
            }
            for (t, dup) in &seen {
                if dup.len() > 1 {
                    for &i in dup {
                        push(
                            i,
                            Issue::new(
                                Severity::Warning,
                                "album.duplicate_track",
                                format!(
                                    "Disk {disc}, parça {t} bu yayında {} kez var (yinelenen dosya?)",
                                    dup.len()
                                ),
                            ),
                        );
                    }
                }
            }
            let total = d_idxs.iter().filter_map(|&i| entries[i].track_total).max();
            if let Some(total) = total {
                let present = seen.len() as u32;
                if total > 0 && present < total {
                    let missing: Vec<String> = (1..=total)
                        .filter(|n| !seen.contains_key(n))
                        .take(10)
                        .map(|n| n.to_string())
                        .collect();
                    for &i in d_idxs {
                        push(
                            i,
                            Issue::new(
                                Severity::Info,
                                "album.incomplete",
                                format!(
                                    "Albüm eksik: disk {disc} için {present}/{total} parça (eksik: {}{})",
                                    missing.join(", "),
                                    if total - present > 10 { ", …" } else { "" }
                                ),
                            ),
                        );
                    }
                }
            }
        }
    }

    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(dir: &str, album: &str, rid: Option<&str>, track: u32, total: u32) -> AlbumEntry {
        AlbumEntry {
            dir: PathBuf::from(dir),
            album: Some(album.into()),
            album_artist: Some("A".into()),
            date: Some("2020".into()),
            release_id: rid.map(String::from),
            disc: Some(1),
            track: Some(track),
            track_total: Some(total),
            picard_tagged: rid.is_some(),
            readable: true,
        }
    }

    #[test]
    fn detects_partial_duplicates_and_missing() {
        let r = "11111111-1111-1111-1111-111111111111";
        let entries = vec![
            e("/m/a", "X", Some(r), 1, 4),
            e("/m/a", "X", Some(r), 1, 4),
            e("/m/a", "X", None, 3, 4),
        ];
        let res = album_checks(&entries);
        let codes: Vec<&str> = res
            .iter()
            .flat_map(|(_, v)| v.iter().map(|i| i.code))
            .collect();
        assert!(codes.contains(&"album.partially_tagged"));
        assert!(codes.contains(&"album.duplicate_track"));
        assert!(codes.contains(&"album.incomplete"));
        assert!(!codes.contains(&"album.split_release"));

        let r2 = "22222222-2222-2222-2222-222222222222";
        let split = vec![
            e("/m/b", "Y", Some(r), 1, 2),
            e("/m/b", "Y", Some(r2), 2, 2),
        ];
        let res = album_checks(&split);
        assert!(
            res.iter()
                .any(|(_, v)| v.iter().any(|i| i.code == "album.split_release"))
        );
    }
}
