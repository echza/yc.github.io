//! Filesystem metadata parsers. All of them work on absolute source offsets
//! and report existing, deleted and formatted-over entries alike; the scan
//! decides what to keep.

pub mod exfat;
pub mod ext;
pub mod fat;
pub mod ntfs;

use crate::model::{Ctrl, Extent, FoundFile, FsKind, Origin, SPARSE};
use crate::ranges::RangeSet;
use crate::source::{Data, FileData, Source};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Volume {
    pub kind: FsKind,
    pub start: u64,
    pub size: u64,
    pub cluster: u64,
    pub label: String,
}

#[derive(Default)]
pub struct FsScan {
    pub files: Vec<FoundFile>,
    /// Space in use by the current filesystem, if its bitmap could be read.
    pub allocated: Option<RangeSet>,
    /// Areas whose metadata was already interpreted by this scan.
    pub handled: RangeSet,
}

/// A recognised filesystem, ready to be read.
#[derive(Clone, Debug, PartialEq)]
pub enum Fs {
    Ntfs(ntfs::Geometry),
    Fat(fat::Geometry),
    ExFat(exfat::Geometry),
    Ext(ext::Super),
}

/// Recognises a filesystem at `start`.
pub fn probe(src: &Source, start: u64) -> Option<Fs> {
    let mut b = vec![0; 4096];
    if src.read_at(start, &mut b) < 2048 {
        return None;
    }
    ntfs::Geometry::parse(&b, start)
        .map(Fs::Ntfs)
        .or_else(|| exfat::Geometry::parse(&b, start).map(Fs::ExFat))
        .or_else(|| fat::Geometry::parse(&b, start).map(Fs::Fat))
        .or_else(|| ext::Super::parse(&b[1024..], start + 1024).map(Fs::Ext))
}

/// Whether a sector could be a boot sector or superblock, primary or backup.
pub fn looks_like_boot(b: &[u8]) -> bool {
    ext::looks_like_super(b)
        || b.len() >= 512
            && b[510..512] == [0x55, 0xaa]
            && (matches!(&b[3..11], b"NTFS    " | b"EXFAT   ")
                || fat::Geometry::parse(b, 0).is_some() && (&b[82..87] == b"FAT32" || &b[54..57] == b"FAT"))
}

/// All volumes the boot sector or superblock at `pos` may describe. Backup
/// copies survive a format and give away the old geometry.
pub fn from_boot_hit(src: &Source, pos: u64) -> Vec<Fs> {
    let mut b = vec![0; 1024];
    src.read_at(pos, &mut b);
    let mut out = Vec::new();
    if let Some(g) = ext::Super::parse(&b, pos) {
        out.push(Fs::Ext(g));
    }
    // Backups: last sector for NTFS, sector 12 for exFAT, sector 6 for FAT32.
    if let Some(g) = ntfs::Geometry::parse(&b, pos) {
        let backup = pos.checked_sub(g.size).and_then(|s| ntfs::Geometry::parse(&b, s));
        out.extend([Some(g), backup].into_iter().flatten().map(Fs::Ntfs));
    }
    for s in [Some(pos), pos.checked_sub(12 * 512)].into_iter().flatten() {
        out.extend(exfat::Geometry::parse(&b, s).map(Fs::ExFat));
    }
    for s in [Some(pos), pos.checked_sub(6 * 512)].into_iter().flatten() {
        out.extend(fat::Geometry::parse(&b, s).map(Fs::Fat));
    }
    out
}

impl Fs {
    pub fn volume(&self) -> Volume {
        match self {
            Fs::Ntfs(g) => g.volume(),
            Fs::Fat(g) => g.volume(),
            Fs::ExFat(g) => g.volume(),
            Fs::Ext(g) => g.volume(),
        }
    }

    /// Checks a second structure, to weed out stale or misplaced boot sectors.
    pub fn verify(&self, src: &Source) -> bool {
        match self {
            Fs::Ntfs(g) => g.verify(src),
            Fs::Fat(g) => g.verify(src),
            Fs::ExFat(g) => g.verify(src),
            Fs::Ext(g) => g.verify(src),
        }
    }

    /// Reads all entries. `loose_dirs`: see [`ext::scan`].
    pub fn scan(&self, src: &Source, loose_dirs: &[u64], ctrl: &Ctrl) -> FsScan {
        guarded(|| match self {
            Fs::Ntfs(g) => ntfs::scan(src, g, ctrl),
            Fs::Fat(g) => fat::scan(src, g, ctrl),
            Fs::ExFat(g) => exfat::scan(src, g, ctrl),
            Fs::Ext(g) => ext::scan(src, g, loose_dirs, ctrl),
        })
    }
}

/// Damaged metadata must not take the whole scan down.
pub(crate) fn guarded<T: Default>(f: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_default()
}

/// Appends clusters as extents, merging neighbours and cutting at `size`.
pub(crate) struct ExtentBuilder {
    pub out: Vec<Extent>,
    left: u64,
}

impl ExtentBuilder {
    pub fn new(size: u64) -> Self {
        ExtentBuilder { out: Vec::new(), left: size }
    }
    pub fn done(&self) -> bool {
        self.left == 0
    }
    pub fn push(&mut self, offset: u64, len: u64) {
        let len = len.min(self.left);
        if len == 0 {
            return;
        }
        self.left -= len;
        if let Some(l) = self.out.last_mut() {
            let adjacent = if offset == SPARSE { l.offset == SPARSE } else { l.offset != SPARSE && l.offset + l.len == offset };
            if adjacent {
                l.len += len;
                return;
            }
        }
        self.out.push(Extent { offset, len });
    }
}

/// Directory tree by node id, used to rebuild full paths.
#[derive(Default)]
pub(crate) struct Tree {
    pub dirs: HashMap<u64, (String, u64)>,
}

impl Tree {
    /// Path of directory `id`; `root` is the id whose path is empty.
    pub fn path(&self, mut id: u64, root: u64) -> String {
        let mut parts = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while id != root {
            match self.dirs.get(&id) {
                Some((name, parent)) if seen.insert(id) && parts.len() < 64 => {
                    parts.push(name.clone());
                    id = *parent;
                }
                Some(_) => break,
                None => {
                    parts.push(format!("Unknown folder {id}"));
                    break;
                }
            }
        }
        parts.reverse();
        parts.join("/")
    }
}

/// True for entries the user regards as deleted although the filesystem does not.
pub fn in_trash(dir: &str) -> bool {
    dir.split('/').any(|p| {
        p.eq_ignore_ascii_case("$RECYCLE.BIN") || p.eq_ignore_ascii_case("RECYCLER") || p == ".Trash" || p.starts_with(".Trash-")
            || p == "Trash"
    })
}

/// Windows renames recycled files to `$Rxxxxxx`; the matching `$Ixxxxxx`
/// record holds the original path. Restores it and drops the `$I` records.
pub fn restore_recycled_names(src: &Source, files: &mut Vec<FoundFile>) {
    let mut names = HashMap::new();
    for f in files.iter() {
        let Some(key) = f.name.strip_prefix("$I") else { continue };
        if !in_trash(&f.dir) || !(28..=4096).contains(&f.size) {
            continue;
        }
        let mut b = vec![0; f.size as usize];
        FileData::new(src, f).read_at(0, &mut b);
        let raw = match crate::util::le64(&b, 0) {
            1 => &b[24..],
            2 => &b[28..],
            _ => continue,
        };
        let u: Vec<u16> =
            raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
        let path = String::from_utf16_lossy(&u).replace('\\', "/");
        let path = path.split_once(":/").map_or(path.as_str(), |p| p.1).to_string();
        if !path.is_empty() {
            names.insert((f.dir.clone(), key.to_string()), path);
        }
    }
    if names.is_empty() {
        return;
    }
    let find = |dir: &str, name: &str| -> Option<&String> {
        names.get(&(dir.to_string(), name.strip_prefix("$R")?.to_string()))
    };
    for f in files.iter_mut() {
        if let Some(p) = find(&f.dir, &f.name) {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
            f.name = name.to_string();
            f.dir = format!("Recycle Bin/{dir}").trim_end_matches('/').to_string();
        } else if f.dir.contains("/$R") && in_trash(&f.dir) {
            // File inside a recycled folder: `$RECYCLE.BIN/<sid>/$Rxxxxxx/sub/...`
            let parts: Vec<&str> = f.dir.split('/').collect();
            for i in 1..parts.len() {
                if let Some(p) = find(&parts[..i].join("/"), parts[i]) {
                    let mut d = format!("Recycle Bin/{p}");
                    for q in &parts[i + 1..] {
                        d = d + "/" + q;
                    }
                    f.dir = d;
                    break;
                }
            }
        }
    }
    files.retain(|f| !(f.name.starts_with("$I") && in_trash(&f.dir)));
}

pub fn is_existing(f: &FoundFile) -> bool {
    matches!(f.origin, Origin::Existing(_))
}
