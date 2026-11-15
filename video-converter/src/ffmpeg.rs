//! ffmpeg / ffprobe ile ilgili yardımcılar: biçim tanımları, argüman üretimi,
//! süre sorgulama ve `-progress` çıktısının ayrıştırılması.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VCodec {
    H264,
    H265,
    Vp9,
    Mpeg4,
    Gif,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ACodec {
    Aac,
    Opus,
    Mp3,
    Flac,
    Pcm,
    None,
}

pub struct Format {
    pub label: &'static str,
    pub ext: &'static str,
    pub video: VCodec,
    pub audio: ACodec,
}

pub const FORMATS: &[Format] = &[
    Format { label: "MP4 — H.264 + AAC", ext: "mp4", video: VCodec::H264, audio: ACodec::Aac },
    Format { label: "MP4 — H.265/HEVC + AAC", ext: "mp4", video: VCodec::H265, audio: ACodec::Aac },
    Format { label: "MKV — H.264 + AAC", ext: "mkv", video: VCodec::H264, audio: ACodec::Aac },
    Format { label: "MKV — H.265/HEVC + Opus", ext: "mkv", video: VCodec::H265, audio: ACodec::Opus },
    Format { label: "WebM — VP9 + Opus", ext: "webm", video: VCodec::Vp9, audio: ACodec::Opus },
    Format { label: "MOV — H.264 + AAC", ext: "mov", video: VCodec::H264, audio: ACodec::Aac },
    Format { label: "AVI — MPEG-4 + MP3", ext: "avi", video: VCodec::Mpeg4, audio: ACodec::Mp3 },
    Format { label: "GIF — Animasyon", ext: "gif", video: VCodec::Gif, audio: ACodec::None },
    Format { label: "MP3 — Yalnızca ses", ext: "mp3", video: VCodec::None, audio: ACodec::Mp3 },
    Format { label: "M4A — Yalnızca ses (AAC)", ext: "m4a", video: VCodec::None, audio: ACodec::Aac },
    Format { label: "FLAC — Kayıpsız ses", ext: "flac", video: VCodec::None, audio: ACodec::Flac },
    Format { label: "WAV — Sıkıştırılmamış ses", ext: "wav", video: VCodec::None, audio: ACodec::Pcm },
];

pub const QUALITIES: &[&str] = &["Yüksek", "Orta", "Düşük (küçük dosya)"];
pub const SPEEDS: &[&str] = &["Hızlı", "Dengeli", "Yavaş (daha iyi sıkıştırma)"];

/// Bir dönüşüm işinin ayarları.
#[derive(Clone, Debug)]
pub struct Settings {
    pub format: usize,
    pub quality: usize,
    pub speed: usize,
    /// ffmpeg süreci başına iş parçacığı sayısı (0 = ffmpeg karar versin).
    pub threads: usize,
}

fn s(v: &str) -> String {
    v.to_string()
}

/// Verilen giriş/çıkış için tam ffmpeg argüman listesini üretir.
pub fn build_args(input: &Path, output: &Path, st: &Settings) -> Vec<String> {
    let fmt = &FORMATS[st.format.min(FORMATS.len() - 1)];
    let q = st.quality.min(2);
    let sp = st.speed.min(2);
    let threads = st.threads;

    let mut a: Vec<String> = vec![s("-hide_banner"), s("-nostdin"), s("-y")];
    if threads > 0 {
        // Çözücü (decoder) tarafı için de iş parçacığı sınırı.
        a.extend([s("-threads"), threads.to_string()]);
    }
    a.extend([s("-i"), input.to_string_lossy().into_owned()]);

    // --- Video ---
    match fmt.video {
        VCodec::H264 => {
            a.extend([
                s("-c:v"), s("libx264"),
                s("-preset"), s(["veryfast", "medium", "slow"][sp]),
                s("-crf"), s(["18", "23", "28"][q]),
                s("-pix_fmt"), s("yuv420p"),
            ]);
        }
        VCodec::H265 => {
            a.extend([
                s("-c:v"), s("libx265"),
                s("-preset"), s(["veryfast", "medium", "slow"][sp]),
                s("-crf"), s(["22", "28", "32"][q]),
                s("-pix_fmt"), s("yuv420p"),
            ]);
            let mut params = s("log-level=error");
            if threads > 0 {
                params.push_str(&format!(":pools={threads}"));
            }
            a.extend([s("-x265-params"), params]);
            if matches!(fmt.ext, "mp4" | "mov") {
                a.extend([s("-tag:v"), s("hvc1")]);
            }
        }
        VCodec::Vp9 => {
            a.extend([
                s("-c:v"), s("libvpx-vp9"),
                s("-crf"), s(["24", "32", "40"][q]),
                s("-b:v"), s("0"),
                s("-row-mt"), s("1"),
                s("-deadline"), s("good"),
                s("-cpu-used"), s(["5", "2", "1"][sp]),
            ]);
        }
        VCodec::Mpeg4 => {
            a.extend([s("-c:v"), s("mpeg4"), s("-q:v"), s(["3", "5", "8"][q])]);
        }
        VCodec::Gif => {
            let fps = ["15", "12", "10"][q];
            let width = ["640", "480", "320"][q];
            a.extend([
                s("-filter_complex"),
                format!(
                    "[0:v]fps={fps},scale={width}:-1:flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse"
                ),
                s("-loop"), s("0"),
            ]);
        }
        VCodec::None => a.push(s("-vn")),
    }

    // --- Ses ---
    match fmt.audio {
        ACodec::Aac => a.extend([s("-c:a"), s("aac"), s("-b:a"), s(["256k", "192k", "128k"][q])]),
        ACodec::Opus => a.extend([s("-c:a"), s("libopus"), s("-b:a"), s(["160k", "128k", "96k"][q])]),
        ACodec::Mp3 => a.extend([s("-c:a"), s("libmp3lame"), s("-q:a"), s(["0", "2", "5"][q])]),
        ACodec::Flac => a.extend([s("-c:a"), s("flac")]),
        ACodec::Pcm => a.extend([s("-c:a"), s("pcm_s16le")]),
        ACodec::None => a.push(s("-an")),
    }

    if matches!(fmt.ext, "mp4" | "mov" | "m4a") {
        a.extend([s("-movflags"), s("+faststart")]);
    }
    if threads > 0 {
        // Kodlayıcı (encoder) ve filtre iş parçacıkları.
        a.extend([s("-threads"), threads.to_string()]);
        a.extend([s("-filter_threads"), threads.to_string()]);
    }

    a.extend([s("-progress"), s("pipe:1"), s("-nostats")]);
    a.push(output.to_string_lossy().into_owned());
    a
}

/// ffprobe ile medya süresini saniye cinsinden döndürür.
pub fn probe_duration(path: &Path) -> Option<f64> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| *d > 0.0)
}

/// `ffmpeg -progress` satırlarından biri.
pub enum ProgressLine {
    /// İşlenen süre (saniye).
    Time(f64),
    /// Kodlama hızı (ör. 2.5 => gerçek zamanın 2.5 katı).
    Speed(f64),
    End,
    Other,
}

pub fn parse_progress_line(line: &str) -> ProgressLine {
    let Some((k, v)) = line.trim().split_once('=') else {
        return ProgressLine::Other;
    };
    match k {
        // Eski sürümlerde `out_time_ms` de mikro saniye cinsindendir.
        "out_time_us" | "out_time_ms" => v
            .parse::<i64>()
            .ok()
            .filter(|t| *t >= 0)
            .map(|t| ProgressLine::Time(t as f64 / 1_000_000.0))
            .unwrap_or(ProgressLine::Other),
        "speed" => v
            .trim_end_matches('x')
            .trim()
            .parse::<f64>()
            .map(ProgressLine::Speed)
            .unwrap_or(ProgressLine::Other),
        "progress" if v == "end" => ProgressLine::End,
        _ => ProgressLine::Other,
    }
}

/// Mevcut bir dosyanın veya aynı partideki başka bir çıktının üzerine
/// yazmamak için benzersiz bir çıktı yolu seçer.
pub fn unique_output(
    input: &Path,
    out_dir: Option<&Path>,
    ext: &str,
    taken: &mut HashSet<PathBuf>,
) -> PathBuf {
    let dir = out_dir
        .map(Path::to_path_buf)
        .or_else(|| input.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cikti".into());

    let mut cand = dir.join(format!("{stem}.{ext}"));
    let mut n = 1;
    while cand == input || cand.exists() || taken.contains(&cand) {
        cand = dir.join(format!("{stem}_{n}.{ext}"));
        n += 1;
    }
    taken.insert(cand.clone());
    cand
}

/// ffmpeg ve ffprobe'un kurulu olup olmadığını kontrol eder.
pub fn tools_available() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|bin| {
        Command::new(bin)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|st| st.success())
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_parsing() {
        assert!(matches!(parse_progress_line("out_time_us=2500000"), ProgressLine::Time(t) if (t - 2.5).abs() < 1e-9));
        assert!(matches!(parse_progress_line("speed=1.75x"), ProgressLine::Speed(v) if (v - 1.75).abs() < 1e-9));
        assert!(matches!(parse_progress_line("speed=N/A"), ProgressLine::Other));
        assert!(matches!(parse_progress_line("progress=end"), ProgressLine::End));
    }

    #[test]
    fn unique_names_within_batch() {
        let mut taken = HashSet::new();
        let dir = std::env::temp_dir().join("vc-test-nonexistent-dir");
        let a = unique_output(Path::new("/x/a.mov"), Some(&dir), "mp4", &mut taken);
        let b = unique_output(Path::new("/y/a.avi"), Some(&dir), "mp4", &mut taken);
        assert_ne!(a, b);
        assert!(b.to_string_lossy().ends_with("a_1.mp4"));
    }
}
