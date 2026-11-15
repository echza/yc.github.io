//! Dosya başına etiket denetimleri.

use crate::config::Settings;
use crate::model::{FileReport, Issue, Severity};
use lofty::file::FileType;
use lofty::tag::TagType;

/// Bir MusicBrainz kimliği (MBID) geçerli mi? Kanonik, tireli 36 karakterlik UUID olmalı.
pub fn is_valid_mbid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}

/// Etiket türünün okunabilir adı.
pub fn tag_type_name(t: TagType) -> &'static str {
    match t {
        TagType::Ape => "APEv2",
        TagType::Id3v1 => "ID3v1",
        TagType::Id3v2 => "ID3v2",
        TagType::Mp4Ilst => "MP4 (ilst)",
        TagType::VorbisComments => "Vorbis Comment",
        TagType::RiffInfo => "RIFF INFO",
        TagType::AiffText => "AIFF Text",
        _ => "Bilinmeyen",
    }
}

/// Dosya türünün okunabilir adı.
pub fn file_type_name(t: FileType) -> &'static str {
    match t {
        FileType::Aac => "AAC (ADTS)",
        FileType::Aiff => "AIFF",
        FileType::Ape => "Monkey's Audio",
        FileType::Flac => "FLAC",
        FileType::Mpeg => "MP3/MPEG",
        FileType::Mp4 => "MP4/M4A",
        FileType::Mpc => "Musepack",
        FileType::Opus => "Opus",
        FileType::Vorbis => "Ogg Vorbis",
        FileType::Speex => "Speex",
        FileType::Wav => "WAV",
        FileType::WavPack => "WavPack",
        FileType::Custom(n) => n,
        _ => "Bilinmeyen",
    }
}

/// Picard'ın bu dosya türü için yazdığı (kabul edilen) etiket türleri.
pub fn expected_tag_types(t: FileType) -> &'static [TagType] {
    match t {
        FileType::Mpeg => &[TagType::Id3v2],
        FileType::Aac => &[TagType::Id3v2, TagType::Ape],
        FileType::Flac | FileType::Vorbis | FileType::Opus | FileType::Speex => {
            &[TagType::VorbisComments]
        }
        FileType::Mp4 => &[TagType::Mp4Ilst],
        FileType::Ape | FileType::WavPack | FileType::Mpc => &[TagType::Ape],
        FileType::Wav | FileType::Aiff => &[TagType::Id3v2],
        _ => &[],
    }
}

/// Denetimler için okuma sırasında toplanan, rapora konmayan bağlam.
pub struct FileContext {
    pub file_type: FileType,
    pub tag_types: Vec<TagType>,
    /// Alanların okunduğu etiket.
    pub primary: Option<TagType>,
    /// Uzantıya göre beklenen tür içerikle uyuşmuyorsa, uzantının işaret ettiği tür.
    pub ext_type_mismatch: Option<FileType>,
}

fn is_placeholder(v: &str) -> bool {
    let l = v.trim().to_lowercase();
    if l.is_empty() {
        return true;
    }
    const EXACT: &[&str] = &[
        "unknown",
        "unknown artist",
        "unknown album",
        "unknown title",
        "bilinmeyen",
        "bilinmeyen sanatçı",
        "bilinmeyen albüm",
        "untitled",
        "no title",
        "<unknown>",
        "[unknown]",
        "artist",
        "album",
        "title",
        "-",
        "?",
    ];
    if EXACT.contains(&l.as_str()) {
        return true;
    }
    // "Track 01", "Parça 5", "Audio Track 3", "Track01"
    for prefix in ["track", "audio track", "parça", "piste", "titel"] {
        if let Some(rest) = l.strip_prefix(prefix) {
            let rest = rest.trim();
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn check_text_field(
    r: &mut FileReport,
    value: Option<String>,
    name: &str,
    missing_sev: Severity,
    code_missing: &'static str,
) {
    match value {
        None => r.issues.push(Issue::new(
            missing_sev,
            code_missing,
            format!("{name} etiketi yok"),
        )),
        Some(v) if v.trim().is_empty() => r.issues.push(Issue::new(
            missing_sev,
            code_missing,
            format!("{name} etiketi boş"),
        )),
        Some(v) => {
            if is_placeholder(&v) {
                r.issues.push(Issue::new(
                    Severity::Warning,
                    "field.placeholder",
                    format!("{name} yer tutucu değer içeriyor: “{v}”"),
                ));
            } else if v.trim() != v {
                r.issues.push(Issue::new(
                    Severity::Info,
                    "field.whitespace",
                    format!("{name} başında/sonunda boşluk var"),
                ));
            }
        }
    }
}

fn check_single_mbid(
    r: &mut FileReport,
    value: Option<String>,
    name: &str,
    missing_sev: Option<Severity>,
    code_missing: &'static str,
) {
    match value {
        None => {
            if let Some(sev) = missing_sev {
                r.issues
                    .push(Issue::new(sev, code_missing, format!("{name} yok")));
            }
        }
        Some(v) if !is_valid_mbid(v.trim()) => r.issues.push(Issue::new(
            Severity::Error,
            "mb.invalid",
            format!("{name} geçersiz biçimde: “{v}”"),
        )),
        Some(_) => {}
    }
}

fn check_multi_mbid(
    r: &mut FileReport,
    values: Vec<String>,
    name: &str,
    missing_sev: Option<Severity>,
    code_missing: &'static str,
) {
    if values.is_empty() {
        if let Some(sev) = missing_sev {
            r.issues
                .push(Issue::new(sev, code_missing, format!("{name} yok")));
        }
        return;
    }
    for v in values {
        if !is_valid_mbid(&v) {
            r.issues.push(Issue::new(
                Severity::Error,
                "mb.invalid",
                format!("{name} geçersiz biçimde: “{v}”"),
            ));
        }
    }
}

/// Bir dosyayı denetler ve bulguları `r.issues`'a ekler.
pub fn check_file(r: &mut FileReport, ctx: &FileContext, s: &Settings) {
    use Severity::*;

    if let Some(ext_type) = ctx.ext_type_mismatch {
        r.issues.push(Issue::new(
            Warning,
            "file.ext_mismatch",
            format!(
                "Uzantı {} gösteriyor ama içerik {}",
                file_type_name(ext_type),
                file_type_name(ctx.file_type)
            ),
        ));
    }

    if r.duration_secs == Some(0) {
        r.issues.push(Issue::new(
            Warning,
            "file.no_duration",
            "Süre okunamadı (dosya bozuk veya kesik olabilir)",
        ));
    }

    // --- Etiket kapsayıcısı -------------------------------------------------
    if ctx.tag_types.is_empty() {
        r.issues
            .push(Issue::new(Error, "tag.none", "Dosyada hiç etiket yok"));
        // Alan denetimleri anlamsız; Picard ile etiketlenmediği açık.
        r.issues.push(Issue::new(
            Error,
            "mb.recording.missing",
            "Picard ile etiketlenmemiş (MusicBrainz kimliği yok)",
        ));
        return;
    }

    let expected = expected_tag_types(ctx.file_type);
    let has = |t: TagType| ctx.tag_types.contains(&t);
    let has_expected = expected.iter().any(|t| has(*t));

    if !expected.is_empty() && !has_expected {
        let present = ctx
            .tag_types
            .iter()
            .map(|t| tag_type_name(*t))
            .collect::<Vec<_>>()
            .join(", ");
        let wanted = expected
            .iter()
            .map(|t| tag_type_name(*t))
            .collect::<Vec<_>>()
            .join(" veya ");
        let (sev, msg) = match ctx.file_type {
            FileType::Mpeg if has(TagType::Id3v1) && ctx.tag_types.len() == 1 => (
                Error,
                "Yalnızca ID3v1 etiketi var (eski, 30 karakter sınırlı; Picard ID3v2 yazar)"
                    .to_string(),
            ),
            FileType::Wav | FileType::Aiff => (
                Warning,
                format!("Yalnızca {present} etiketi var; Picard ve çoğu oynatıcı {wanted} bekler"),
            ),
            _ => (
                Error,
                format!("Bu format için uygun etiket yok: {present} bulundu, {wanted} beklenir"),
            ),
        };
        r.issues.push(Issue::new(sev, "tag.wrong_container", msg));
    }

    match ctx.file_type {
        FileType::Mpeg | FileType::Aac => {
            match r.id3v2_version {
                Some(2) => r.issues.push(Issue::new(
                    Warning,
                    "id3.v22",
                    "ID3v2.2 (çok eski sürüm); Picard ile yeniden kaydedin",
                )),
                Some(3) if s.prefer_id3v24 => r.issues.push(Issue::new(
                    Info,
                    "id3.v23",
                    "ID3v2.3 kullanılıyor (tercih edilen: v2.4)",
                )),
                _ => {}
            }
            if has(TagType::Id3v2) && has(TagType::Id3v1) {
                r.issues.push(Issue::new(
                    Info,
                    "id3.v1_extra",
                    "Ek olarak eski ID3v1 etiketi de var",
                ));
            }
            if ctx.file_type == FileType::Mpeg && has(TagType::Ape) {
                r.issues.push(Issue::new(
                    Warning,
                    "tag.ape_on_mp3",
                    "MP3 dosyasında APEv2 etiketi de var; ID3v2 ile çelişebilir",
                ));
            }
        }
        FileType::Flac if has(TagType::Id3v2) || has(TagType::Id3v1) => {
            r.issues.push(Issue::new(
                Warning,
                "tag.id3_on_flac",
                "FLAC dosyasında standart dışı ID3 etiketi var",
            ));
        }
        FileType::Ape | FileType::WavPack | FileType::Mpc if has(TagType::Id3v1) => {
            r.issues.push(Issue::new(
                Info,
                "id3.v1_extra",
                "Ek olarak eski ID3v1 etiketi de var",
            ));
        }
        _ => {}
    }

    if ctx.primary.is_none() {
        return;
    }

    // --- Temel alanlar ------------------------------------------------------
    check_text_field(r, r.title.clone(), "Başlık", Error, "field.title.missing");
    check_text_field(
        r,
        r.artist.clone(),
        "Sanatçı",
        Error,
        "field.artist.missing",
    );
    check_text_field(r, r.album.clone(), "Albüm", Warning, "field.album.missing");
    check_text_field(
        r,
        r.album_artist.clone(),
        "Albüm sanatçısı",
        Warning,
        "field.albumartist.missing",
    );

    match (r.track, r.track_total) {
        (None, _) => r.issues.push(Issue::new(
            Warning,
            "field.track.missing",
            "Parça numarası yok",
        )),
        (Some(0), _) => r
            .issues
            .push(Issue::new(Warning, "field.track.zero", "Parça numarası 0")),
        (Some(t), Some(tot)) if tot > 0 && t > tot => r.issues.push(Issue::new(
            Warning,
            "field.track.gt_total",
            format!("Parça numarası ({t}) toplamdan ({tot}) büyük"),
        )),
        _ => {}
    }
    if let (Some(d), Some(tot)) = (r.disc, r.disc_total)
        && tot > 0
        && d > tot
    {
        r.issues.push(Issue::new(
            Warning,
            "field.disc.gt_total",
            format!("Disk numarası ({d}) toplamdan ({tot}) büyük"),
        ));
    }
    if r.date.as_deref().is_none_or(|d| d.trim().is_empty()) {
        r.issues.push(Issue::new(
            Info,
            "field.date.missing",
            "Tarih/yıl etiketi yok",
        ));
    }

    // --- MusicBrainz / Picard ----------------------------------------------
    let mb = r.mb.clone();
    let tagged_any = mb.recording_id.is_some() || mb.release_id.is_some();
    if !tagged_any {
        r.issues.push(Issue::new(
            Error,
            "mb.recording.missing",
            "Picard ile etiketlenmemiş (MusicBrainz Recording ve Release ID yok)",
        ));
    } else {
        check_single_mbid(
            r,
            mb.recording_id,
            "MusicBrainz Recording ID",
            Some(Error),
            "mb.recording.missing",
        );
        check_single_mbid(
            r,
            mb.release_id,
            "MusicBrainz Release (Album) ID",
            Some(Error),
            "mb.release.missing",
        );
    }
    // Hiç MBID yoksa ayrıntılı eksik listesini basmaya gerek yok; yalnızca geçersizleri bildir.
    let want = |enabled: bool| (enabled && tagged_any).then_some(Warning);
    check_single_mbid(
        r,
        mb.release_group_id,
        "MusicBrainz Release Group ID",
        want(s.require_release_group_id),
        "mb.releasegroup.missing",
    );
    check_single_mbid(
        r,
        mb.track_id,
        "MusicBrainz Release Track ID",
        want(s.require_track_id),
        "mb.track.missing",
    );
    check_multi_mbid(
        r,
        mb.artist_ids,
        "MusicBrainz Artist ID",
        want(s.require_artist_ids),
        "mb.artist.missing",
    );
    check_multi_mbid(
        r,
        mb.album_artist_ids,
        "MusicBrainz Album Artist ID",
        want(s.require_artist_ids),
        "mb.albumartist.missing",
    );

    if s.require_acoustid && r.acoustid.is_none() {
        r.issues.push(Issue::new(
            Warning,
            "acoustid.missing",
            "AcoustID yok (Picard'da “Tara” ile parmak izi oluşturun)",
        ));
    }
    if s.require_cover_art && r.has_cover == Some(false) {
        r.issues.push(Issue::new(
            Warning,
            "cover.missing",
            "Gömülü kapak resmi yok",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mbid_validation() {
        assert!(is_valid_mbid("b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d"));
        assert!(!is_valid_mbid("b10bbbfccf9e42e0be17e2c3e1d2600d"));
        assert!(!is_valid_mbid("not-an-id"));
        assert!(!is_valid_mbid(""));
    }

    #[test]
    fn placeholders() {
        assert!(is_placeholder("Unknown Artist"));
        assert!(is_placeholder("Track 07"));
        assert!(is_placeholder("track07"));
        assert!(is_placeholder("Parça 3"));
        assert!(!is_placeholder("Trackmaster"));
        assert!(!is_placeholder("Various Artists"));
        assert!(!is_placeholder("Bohemian Rhapsody"));
    }
}
