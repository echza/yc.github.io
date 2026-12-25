use crate::i18n::mark;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Offset marking a hole that reads as zeros.
pub const SPARSE: u64 = u64::MAX;

/// A run of bytes at an absolute offset of the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extent {
    pub offset: u64,
    pub len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    None,
    Zlib,
    Lzo,
    Zstd,
}

/// Part of a btrfs file: `len` bytes at `at` come from byte `skip` of an
/// extent that is `packed` bytes long on disk and `full` bytes unpacked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Piece {
    pub at: u64,
    pub len: u64,
    pub offset: u64,
    pub packed: u64,
    pub full: u64,
    pub skip: u64,
    pub codec: Codec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FsKind {
    Ntfs,
    Fat,
    ExFat,
    Ext,
    Xfs,
    Btrfs,
    Hfs,
}

impl FsKind {
    pub fn label(self) -> &'static str {
        match self {
            FsKind::Ntfs => "NTFS",
            FsKind::Fat => "FAT",
            FsKind::ExFat => "exFAT",
            FsKind::Ext => "ext2/3/4",
            FsKind::Xfs => "XFS",
            FsKind::Btrfs => "btrfs",
            FsKind::Hfs => "HFS+",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    /// Still present in the current filesystem.
    Existing(FsKind),
    /// Deleted entry of the current filesystem.
    Deleted(FsKind),
    /// Metadata of a filesystem that was formatted over or lost.
    Lost(FsKind),
    /// Found by content signature; original name is unknown.
    Carved,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::Existing(_) => mark("Existing"),
            Origin::Deleted(_) => mark("Deleted"),
            Origin::Lost(_) => mark("Formatted / lost"),
            Origin::Carved => mark("Signature"),
        }
    }
}

/// How likely the recovered content is intact. Ordered worst to best.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Chance {
    Lost,
    Low,
    Medium,
    High,
}

impl Chance {
    pub fn label(self) -> &'static str {
        match self {
            Chance::High => mark("High"),
            Chance::Medium => mark("Medium"),
            Chance::Low => mark("Low"),
            Chance::Lost => mark("Overwritten"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Category {
    Picture,
    Video,
    Audio,
    Document,
    Archive,
    Other,
}

impl Category {
    pub const ALL: [Category; 6] = [
        Category::Picture,
        Category::Video,
        Category::Audio,
        Category::Document,
        Category::Archive,
        Category::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::Picture => mark("Pictures"),
            Category::Video => mark("Videos"),
            Category::Audio => mark("Audio"),
            Category::Document => mark("Documents"),
            Category::Archive => mark("Archives"),
            Category::Other => mark("Other"),
        }
    }

    pub fn of_ext(ext: &str) -> Category {
        match ext {
            "jpg" | "jpeg" | "jpe" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic"
            | "heif" | "avif" | "ico" | "cur" | "psd" | "svg" | "cr2" | "cr3" | "nef" | "arw"
            | "dng" | "raf" | "orf" | "rw2" | "pef" | "srw" | "xcf" | "jxl" => Category::Picture,
            "mp4" | "mov" | "m4v" | "avi" | "mkv" | "webm" | "wmv" | "asf" | "flv" | "mpg"
            | "mpeg" | "vob" | "ts" | "m2ts" | "mts" | "3gp" | "3g2" | "ogv" => Category::Video,
            "mp3" | "wav" | "flac" | "ogg" | "oga" | "opus" | "m4a" | "aac" | "wma" | "aif"
            | "aiff" | "mid" | "midi" | "amr" => Category::Audio,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
            | "rtf" | "txt" | "md" | "csv" | "epub" | "html" | "htm" | "xml" | "json" | "vsd"
            | "msg" | "eml" | "pst" | "ole" | "vcf" | "ics" | "djvu" | "tex" | "log" => {
                Category::Document
            }
            "zip" | "rar" | "7z" | "gz" | "tgz" | "xz" | "bz2" | "tar" | "cab" | "iso" | "zst"
            | "jar" | "apk" => Category::Archive,
            _ => Category::Other,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FoundFile {
    pub id: u32,
    pub name: String,
    /// Original folder, `/`-separated without leading slash. Empty for the root.
    pub dir: String,
    pub ext: String,
    pub category: Category,
    pub size: u64,
    pub extents: Vec<Extent>,
    /// Content stored inside the metadata itself (small NTFS files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline: Option<Vec<u8>>,
    /// NTFS compression unit in bytes; 0 for ordinary files.
    #[serde(default)]
    pub unit: u64,
    /// Set for files with compressed btrfs extents, sorted by `at`. `extents`
    /// then only tells which space the file occupies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pieces: Vec<Piece>,
    /// Unix seconds.
    pub modified: Option<i64>,
    pub origin: Origin,
    pub chance: Chance,
    /// Why the chance is what it is, in plain words.
    pub note: String,
}

impl FoundFile {
    pub fn new(name: String, dir: String, size: u64, extents: Vec<Extent>, origin: Origin) -> Self {
        let ext = ext_of(&name);
        FoundFile {
            id: 0,
            category: Category::of_ext(&ext),
            ext,
            name,
            dir,
            size,
            extents,
            inline: None,
            unit: 0,
            pieces: Vec::new(),
            modified: None,
            origin,
            chance: Chance::Medium,
            note: String::new(),
        }
    }

    pub fn first_offset(&self) -> Option<u64> {
        self.extents.first().map(|e| e.offset).filter(|&o| o != SPARSE)
    }

    pub fn full_path(&self) -> String {
        if self.dir.is_empty() {
            self.name.clone()
        } else {
            format!("{}/{}", self.dir, self.name)
        }
    }
}

pub fn ext_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() && e.len() <= 10 && !e.contains(' ') => e.to_lowercase(),
        _ => String::new(),
    }
}

/// Shared pause/cancel flags for long operations.
#[derive(Default, Debug)]
pub struct Ctrl {
    cancelled: AtomicBool,
    paused: AtomicBool,
}

impl Ctrl {
    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
    }
    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Relaxed);
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Relaxed)
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
    /// Blocks while paused. Returns true if the operation should stop.
    pub fn should_stop(&self) -> bool {
        while self.is_paused() && !self.is_cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        self.is_cancelled()
    }
}
