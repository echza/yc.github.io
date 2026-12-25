use crate::model::{Codec, Ctrl, Extent, FoundFile, Piece, SPARSE};
use crate::ranges::RangeSet;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::fs::File;
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Random-access bytes. Short reads happen only at the end.
pub trait Data {
    fn len(&self) -> u64;
    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize;
}

/// A disk, partition or image file, opened read-only.
///
/// Unreadable sectors are returned as zeros and remembered, so a scan never
/// aborts because of a bad spot on the media.
pub struct Source {
    file: File,
    pub path: PathBuf,
    pub size: u64,
    pub is_device: bool,
    bad: Mutex<RangeSet>,
}

const SECTOR: usize = 512;

impl Source {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| crate::trf!("cannot open {}", path.display()))?;
        Self::from_file(file, path)
    }

    /// Wraps an already opened descriptor (for example one handed out by UDisks).
    pub fn from_file(file: File, path: &Path) -> Result<Self> {
        let meta = file.metadata()?;
        let is_device = meta.file_type().is_block_device();
        let size = if is_device {
            use std::io::{Seek, SeekFrom};
            (&file).seek(SeekFrom::End(0))?
        } else if meta.is_file() {
            meta.len()
        } else {
            anyhow::bail!(crate::trf!("{} is not a disk or an image file", path.display()));
        };
        anyhow::ensure!(size > 0, crate::trf!("{} is empty or has no medium", path.display()));
        Ok(Source { file, path: path.to_path_buf(), size, is_device, bad: Mutex::default() })
    }

    pub fn bad_bytes(&self) -> u64 {
        let mut b = self.bad.lock().unwrap();
        b.normalize();
        b.total()
    }

    pub fn add_bad(&self, off: u64, len: u64) {
        self.bad.lock().unwrap().push(off, len);
    }

    /// One read attempt without error recovery.
    pub fn read_raw(&self, off: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            match self.file.read_at(&mut buf[done..], off + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }

    /// Short hashes of samples spread over the medium; blank samples are empty.
    pub fn fingerprint(&self) -> Vec<String> {
        const N: u64 = 256;
        let mut buf = [0; 4096];
        (0..N)
            .map(|i| {
                let n = self.read_at(self.size / N * i / 4096 * 4096, &mut buf);
                if buf[..n].iter().all(|&b| b == 0) {
                    return String::new();
                }
                crate::util::hex(&Sha256::digest(&buf[..n])[..8])
            })
            .collect()
    }

    /// Whether this is the medium `saved` was taken from. A disk in use keeps
    /// changing a little, so not every sample has to agree.
    pub fn is_same_medium(&self, saved: &[String]) -> bool {
        let now = self.fingerprint();
        let pairs: Vec<_> = saved.iter().zip(&now).filter(|(a, _)| !a.is_empty()).collect();
        let same = pairs.iter().filter(|(a, b)| a == b).count();
        same * 4 >= pairs.len() * 3
    }
}

impl Data for Source {
    fn len(&self) -> u64 {
        self.size
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize {
        if off >= self.size {
            return 0;
        }
        let want = (buf.len() as u64).min(self.size - off) as usize;
        let buf = &mut buf[..want];
        if self.read_raw(off, buf).is_ok_and(|n| n == want) {
            return want;
        }
        // Retry sector by sector, on sector boundaries.
        let mut p = 0;
        while p < want {
            let step = (SECTOR - (off as usize + p) % SECTOR).min(want - p);
            let part = &mut buf[p..p + step];
            if !self.read_raw(off + p as u64, part).is_ok_and(|n| n == step) {
                part.fill(0);
                self.add_bad(off + p as u64, step as u64);
            }
            p += step;
        }
        want
    }
}

/// A slice of the source that stops yielding data once the scan is cancelled.
pub struct Window<'a> {
    pub src: &'a Source,
    pub start: u64,
    pub len: u64,
    pub ctrl: Option<&'a Ctrl>,
}

impl Data for Window<'_> {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize {
        if off >= self.len || self.ctrl.is_some_and(|c| c.is_cancelled()) {
            return 0;
        }
        let n = (buf.len() as u64).min(self.len - off) as usize;
        self.src.read_at(self.start + off, &mut buf[..n])
    }
}

/// Presents a found file's extents as contiguous bytes.
pub struct FileData<'a> {
    src: &'a Source,
    inline: Option<&'a [u8]>,
    /// (logical start, extent)
    map: Vec<(u64, Extent)>,
    size: u64,
    unit: u64,
    pieces: &'a [Piece],
    /// Compression unit or extent unpacked last, by number or position.
    unpacked: RefCell<(u64, Vec<u8>)>,
}

impl<'a> FileData<'a> {
    pub fn new(src: &'a Source, f: &'a FoundFile) -> Self {
        let mut map = Vec::with_capacity(f.extents.len());
        let mut pos = 0u64;
        for e in &f.extents {
            map.push((pos, *e));
            pos = pos.saturating_add(e.len);
        }
        let size = match &f.inline {
            Some(d) => d.len() as u64,
            None if !f.pieces.is_empty() => f.size,
            None => f.size.min(pos),
        };
        let unpacked = RefCell::new((u64::MAX, Vec::new()));
        FileData { src, inline: f.inline.as_deref(), map, size, unit: f.unit, pieces: &f.pieces, unpacked }
    }
}

impl FileData<'_> {
    /// Unpacks compression unit `n`. A unit with a hole at its end is
    /// compressed, a full one is stored as it is.
    fn unpack(&self, n: u64) -> Vec<u8> {
        let (start, end) = (n * self.unit, (n + 1) * self.unit);
        let mut raw = Vec::new();
        for (at, e) in self.map[self.map.partition_point(|(s, e)| s + e.len <= start)..].iter() {
            if *at >= end {
                break;
            }
            let (from, to) = (start.max(*at), end.min(at + e.len));
            if e.offset != SPARSE {
                let old = raw.len();
                raw.resize(old + (to - from) as usize, 0);
                self.src.read_at(e.offset.saturating_add(from - at), &mut raw[old..]);
            }
        }
        if !raw.is_empty() && (raw.len() as u64) < self.unit {
            raw = crate::fs::ntfs::lznt1(&raw, self.unit as usize);
        }
        raw.resize(self.unit as usize, 0);
        raw
    }

    fn read_pieces(&self, off: u64, buf: &mut [u8]) {
        buf.fill(0);
        let end = off + buf.len() as u64;
        let first = self.pieces.partition_point(|p| p.at + p.len <= off);
        for p in self.pieces[first..].iter().take_while(|p| p.at < end) {
            let (from, to) = (off.max(p.at), end.min(p.at + p.len));
            let part = &mut buf[(from - off) as usize..(to - off) as usize];
            let inner = p.skip + (from - p.at);
            if p.offset == SPARSE {
                continue;
            }
            if p.codec == Codec::None {
                self.src.read_at(p.offset.saturating_add(inner), part);
                continue;
            }
            let mut last = self.unpacked.borrow_mut();
            if last.0 != p.offset {
                let mut raw = vec![0; p.packed as usize];
                self.src.read_at(p.offset, &mut raw);
                *last = (p.offset, crate::fs::btrfs::unpack(p.codec, &raw, p.full as usize));
            }
            if let Some(data) = last.1.get(inner as usize..) {
                let n = data.len().min(part.len());
                part[..n].copy_from_slice(&data[..n]);
            }
        }
    }
}

impl Data for FileData<'_> {
    fn len(&self) -> u64 {
        self.size
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize {
        if off >= self.size {
            return 0;
        }
        let want = (buf.len() as u64).min(self.size - off) as usize;
        if let Some(d) = self.inline {
            buf[..want].copy_from_slice(&d[off as usize..off as usize + want]);
            return want;
        }
        if !self.pieces.is_empty() {
            self.read_pieces(off, &mut buf[..want]);
            return want;
        }
        let mut done = 0;
        if self.unit > 0 {
            let mut last = self.unpacked.borrow_mut();
            while done < want {
                let pos = off + done as u64;
                if last.0 != pos / self.unit {
                    *last = (pos / self.unit, self.unpack(pos / self.unit));
                }
                let from = (pos % self.unit) as usize;
                let n = (last.1.len() - from).min(want - done);
                buf[done..done + n].copy_from_slice(&last.1[from..from + n]);
                done += n;
            }
            return want;
        }
        let mut i = self.map.partition_point(|(s, e)| s + e.len <= off);
        while done < want {
            let Some((start, e)) = self.map.get(i) else { break };
            let inner = off + done as u64 - start;
            let n = ((e.len - inner) as usize).min(want - done);
            let part = &mut buf[done..done + n];
            if e.offset == SPARSE {
                part.fill(0);
            } else {
                let got = self.src.read_at(e.offset.saturating_add(inner), part);
                part[got..].fill(0);
            }
            done += n;
            i += 1;
        }
        done
    }
}

impl Data for Vec<u8> {
    fn len(&self) -> u64 {
        Vec::len(self) as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize {
        let off = off.min(Vec::len(self) as u64) as usize;
        let n = buf.len().min(Vec::len(self) - off);
        buf[..n].copy_from_slice(&self[off..off + n]);
        n
    }
}
