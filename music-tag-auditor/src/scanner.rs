//! Kütüphane taraması: dosyaları bulur, etiketleri okur, denetimleri çalıştırır.

use crate::album;
use crate::checks::{self, FileContext};
use crate::config::Settings;
use crate::model::{FileReport, Issue, Severity};
use lofty::config::ParseOptions;
use lofty::file::FileType;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::{ItemValue, Tag, TagType};
use rayon::prelude::*;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

/// lofty ile okunabilen uzantılar.
pub const SUPPORTED_EXTS: &[&str] = &[
    "mp3", "mp2", "mp1", "mpga", "flac", "ogg", "oga", "opus", "spx", "m4a", "m4b", "m4p", "m4r",
    "mp4", "aac", "aif", "aiff", "aifc", "wav", "wave", "ape", "wv", "mpc", "mp+", "mpp",
];

/// Müzik dosyası olan ama bu sürümde etiketi okunamayan uzantılar.
pub const UNSUPPORTED_AUDIO_EXTS: &[&str] = &[
    "wma", "asf", "dsf", "dff", "tta", "tak", "ofr", "ofs", "mka", "ac3", "dts", "mid", "midi",
];

/// Paralel okunan dosya grubu boyutu (arayüze bu boyutta parçalar halinde gönderilir).
const CHUNK: usize = 256;

pub enum ScanEvent {
    /// Dosya araması bitti; toplam dosya sayısı.
    Discovered(usize),
    /// Okunan dosyalar (tarama sırasına göre).
    Batch(Vec<FileReport>),
    /// Albüm denetimlerinden gelen ek bulgular: (dosya sırası, bulgular).
    AlbumIssues(Vec<(usize, Vec<Issue>)>),
    Finished {
        elapsed: Duration,
        cancelled: bool,
    },
    Error(String),
}

fn ext_of(p: &Path) -> Option<String> {
    p.extension().map(|e| e.to_string_lossy().to_lowercase())
}

pub fn is_audio_file(p: &Path) -> bool {
    ext_of(p).is_some_and(|e| {
        SUPPORTED_EXTS.contains(&e.as_str()) || UNSUPPORTED_AUDIO_EXTS.contains(&e.as_str())
    })
}

/// Kök klasör altındaki tüm müzik dosyalarını bulur (sıralı).
pub fn discover(root: &Path, s: &Settings, cancel: &AtomicBool) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = WalkDir::new(root)
        .follow_links(s.follow_symlinks)
        .into_iter()
        .filter_entry(|e| {
            !(s.skip_hidden && e.depth() > 0 && e.file_name().to_string_lossy().starts_with('.'))
        })
        .take_while(|_| !cancel.load(Ordering::Relaxed))
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && is_audio_file(e.path()))
        .map(|e| e.into_path())
        .collect();
    out.sort();
    out
}

/// ID3v2 başlığından ana sürüm numarasını okur (dosya başındaysa).
fn read_id3v2_major(path: &Path) -> Option<u8> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 10];
    f.read_exact(&mut buf).ok()?;
    (&buf[0..3] == b"ID3").then_some(buf[3])
}

fn split_ids(values: impl Iterator<Item = impl AsRef<str>>) -> Vec<String> {
    let mut out = Vec::new();
    for v in values {
        for part in v.as_ref().split(['/', ';', '\0']) {
            let p = part.trim();
            if !p.is_empty() && !out.iter().any(|x: &String| x == p) {
                out.push(p.to_string());
            }
        }
    }
    out
}

fn first_string(tag: &Tag, keys: &[ItemKey]) -> Option<String> {
    keys.iter()
        .find_map(|k| tag.get_string(*k))
        .map(str::to_string)
}

fn fill_from_tag(r: &mut FileReport, tag: &Tag) {
    r.title = first_string(tag, &[ItemKey::TrackTitle]);
    r.artist = first_string(tag, &[ItemKey::TrackArtist]);
    r.album = first_string(tag, &[ItemKey::AlbumTitle]);
    r.album_artist = first_string(tag, &[ItemKey::AlbumArtist]);
    r.track = tag.track();
    r.track_total = tag.track_total();
    r.disc = tag.disk();
    r.disc_total = tag.disk_total();
    r.date = first_string(
        tag,
        &[
            ItemKey::RecordingDate,
            ItemKey::ReleaseDate,
            ItemKey::Year,
            ItemKey::OriginalReleaseDate,
        ],
    );
    let id = |k| tag.get_string(k).map(|s| s.trim().to_string());
    r.mb.recording_id = id(ItemKey::MusicBrainzRecordingId);
    r.mb.track_id = id(ItemKey::MusicBrainzTrackId);
    r.mb.release_id = id(ItemKey::MusicBrainzReleaseId);
    r.mb.release_group_id = id(ItemKey::MusicBrainzReleaseGroupId);
    r.mb.artist_ids = split_ids(tag.get_strings(ItemKey::MusicBrainzArtistId));
    r.mb.album_artist_ids = split_ids(tag.get_strings(ItemKey::MusicBrainzReleaseArtistId));
    r.acoustid = id(ItemKey::AcoustId);
}

fn collect_fields(r: &mut FileReport, tag: &Tag) {
    let tname = checks::tag_type_name(tag.tag_type());
    for item in tag.items() {
        let value = match item.value() {
            ItemValue::Text(t) | ItemValue::Locator(t) => t.replace('\0', " / "),
            ItemValue::Binary(b) => format!("<ikili veri, {} bayt>", b.len()),
        };
        let mut key = format!("{:?}", item.key());
        if !item.description().is_empty() {
            key = format!("{key} ({})", item.description());
        }
        r.fields.push((format!("[{tname}] {key}"), value));
    }
    if !tag.pictures().is_empty() {
        r.fields.push((
            format!("[{tname}] Resimler"),
            tag.pictures()
                .iter()
                .map(|p| format!("{:?} {:?}", p.pic_type(), p.mime_type()))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
}

/// Tek bir dosyayı okur ve dosya düzeyindeki denetimleri uygular.
pub fn read_file(path: &Path, root: &Path, s: &Settings) -> FileReport {
    let display = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    let mut r = FileReport::new(path.to_path_buf(), display);
    let ext = ext_of(path).unwrap_or_default();

    if UNSUPPORTED_AUDIO_EXTS.contains(&ext.as_str()) {
        r.format = ext.to_uppercase();
        r.issues.push(Issue::new(
            Severity::Warning,
            "format.unsupported",
            format!(
                "{} formatının etiketleri bu sürümde okunamıyor; elle doğrulayın",
                ext.to_uppercase()
            ),
        ));
        return r;
    }

    let options = ParseOptions::new().read_cover_art(s.require_cover_art);
    let tagged = Probe::open(path)
        .and_then(|p| Ok(p.options(options).guess_file_type()?))
        .and_then(|p| p.read());
    let tagged = match tagged {
        Ok(t) => t,
        Err(e) => {
            r.format = ext.to_uppercase();
            r.issues.push(Issue::new(
                Severity::Error,
                "file.unreadable",
                format!("Dosya okunamadı: {e}"),
            ));
            return r;
        }
    };

    let file_type = tagged.file_type();
    r.format = checks::file_type_name(file_type).to_string();
    let props = tagged.properties();
    r.duration_secs = Some(props.duration().as_secs());
    r.bitrate_kbps = props.audio_bitrate();

    let tag_types: Vec<TagType> = tagged.tags().iter().map(|t| t.tag_type()).collect();
    r.tag_types = tag_types
        .iter()
        .map(|t| checks::tag_type_name(*t).to_string())
        .collect();

    if matches!(file_type, FileType::Mpeg | FileType::Aac) && tag_types.contains(&TagType::Id3v2) {
        r.id3v2_version = read_id3v2_major(path);
        if let (Some(v), Some(name)) = (
            r.id3v2_version,
            r.tag_types.iter_mut().find(|n| *n == "ID3v2"),
        ) {
            *name = format!("ID3v2.{v}");
        }
    }

    // Alanları okunacak etiket: önce bu format için beklenen, yoksa birincil, yoksa ilk.
    let expected = checks::expected_tag_types(file_type);
    let primary_tag = expected
        .iter()
        .find_map(|t| tagged.tag(*t))
        .or_else(|| tagged.primary_tag())
        .or_else(|| tagged.first_tag());
    if let Some(tag) = primary_tag {
        fill_from_tag(&mut r, tag);
    }
    for tag in tagged.tags() {
        collect_fields(&mut r, tag);
    }
    if s.require_cover_art {
        r.has_cover = Some(tagged.tags().iter().any(|t| !t.pictures().is_empty()));
    }

    let ext_type_mismatch = FileType::from_ext(&ext).filter(|et| {
        // .ogg hem Vorbis hem Opus/Speex olabilir; .mp4/.m4a vb. hepsi Mp4.
        let ogg_family = |t: &FileType| {
            matches!(
                t,
                FileType::Vorbis | FileType::Opus | FileType::Speex | FileType::Flac
            )
        };
        *et != file_type && !(ogg_family(et) && ogg_family(&file_type) && ext.starts_with("og"))
    });

    let ctx = FileContext {
        file_type,
        tag_types,
        primary: primary_tag.map(|t| t.tag_type()),
        ext_type_mismatch,
    };
    checks::check_file(&mut r, &ctx, s);
    r
}

/// Tüm taramayı çalıştırır. Olaylar `sink` ile bildirilir; bu fonksiyon bloklar.
pub fn scan(
    root: PathBuf,
    settings: Settings,
    cancel: Arc<AtomicBool>,
    sink: impl Fn(ScanEvent) + Send + Sync,
) {
    let start = Instant::now();
    if !root.is_dir() {
        sink(ScanEvent::Error(format!(
            "Klasör bulunamadı: {}",
            root.display()
        )));
        return;
    }

    let paths = discover(&root, &settings, &cancel);
    sink(ScanEvent::Discovered(paths.len()));

    // Albüm denetimleri için yalnızca gereken alanlar tutulur (bellek tasarrufu).
    let mut entries: Vec<album::AlbumEntry> = Vec::with_capacity(paths.len());
    for chunk in paths.chunks(CHUNK) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let batch: Vec<FileReport> = chunk
            .par_iter()
            .map(|p| read_file(p, &root, &settings))
            .collect();
        entries.extend(batch.iter().map(album::AlbumEntry::from));
        sink(ScanEvent::Batch(batch));
    }

    let cancelled = cancel.load(Ordering::Relaxed);
    if settings.album_checks && !cancelled {
        let extra = album::album_checks(&entries);
        if !extra.is_empty() {
            sink(ScanEvent::AlbumIssues(extra));
        }
    }
    sink(ScanEvent::Finished {
        elapsed: start.elapsed(),
        cancelled,
    });
}

/// Albüm bulgularını rapor listesine uygular (CLI ve testler için yardımcı).
pub fn apply_album_issues(reports: &mut [FileReport], extra: Vec<(usize, Vec<Issue>)>) {
    for (idx, issues) in extra {
        if let Some(r) = reports.get_mut(idx) {
            r.issues.extend(issues);
        }
    }
}
