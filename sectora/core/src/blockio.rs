//! Random-access byte sources: files, block devices, slices and copy-on-write overlays.
use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::Path;
use std::sync::{Arc, RwLock};

pub trait ReadAt: Send + Sync {
    fn size(&self) -> u64;
    /// Fills `buf` completely or fails.
    fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()>;
    fn read_vec(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        let mut v = vec![0; len];
        self.read_at(&mut v, off)?;
        Ok(v)
    }
}
pub type Source = Arc<dyn ReadAt>;

const BLKFLSBUF: libc::c_ulong = 0x1261;
const BLKDISCARD: libc::c_ulong = 0x1277;
const BLKSSZGET: libc::c_ulong = 0x1268;
const BLKRRPART: libc::c_ulong = 0x125F;

pub struct Dev {
    pub file: File,
    size: u64,
    pub is_block: bool,
}

impl Dev {
    pub fn open(path: &Path, write: bool) -> Result<Dev> {
        Self::open_flags(path, write, 0)
    }
    /// Opens a target with O_EXCL, so the kernel refuses devices that are mounted or otherwise claimed.
    pub fn open_exclusive(path: &Path) -> Result<Dev> {
        let block = std::fs::metadata(path)?.file_type().is_block_device();
        Self::open_flags(path, true, if block { libc::O_EXCL } else { 0 })
    }
    fn open_flags(path: &Path, write: bool, flags: i32) -> Result<Dev> {
        use std::io::{Seek, SeekFrom};
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = OpenOptions::new()
            .read(true)
            .write(write)
            .custom_flags(flags | libc::O_CLOEXEC)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        let is_block = file.metadata()?.file_type().is_block_device();
        let size = file.seek(SeekFrom::End(0))?;
        Ok(Dev { file, size, is_block })
    }
    pub fn sector_size(&self) -> u64 {
        if self.is_block {
            let mut v: libc::c_int = 0;
            if unsafe { libc::ioctl(self.file.as_raw_fd(), BLKSSZGET as _, &mut v) } == 0 && v > 0 {
                return v as u64;
            }
        }
        512
    }
    /// Drops cached pages so that reads see what is really on the medium.
    pub fn drop_cache(&self) {
        let fd = self.file.as_raw_fd();
        unsafe {
            if self.is_block {
                libc::ioctl(fd, BLKFLSBUF as _, 0);
            }
            libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
    pub fn write_at(&self, buf: &[u8], off: u64) -> Result<()> {
        if off.saturating_add(buf.len() as u64) > self.size {
            bail!("write past the end of the target ({off}+{} > {})", buf.len(), self.size);
        }
        self.file.write_all_at(buf, off).with_context(|| format!("writing target at {off}"))
    }
    /// Best effort TRIM / hole punch.
    pub fn discard(&self, off: u64, len: u64) -> bool {
        let fd = self.file.as_raw_fd();
        if self.is_block {
            let r = [off, len];
            unsafe { libc::ioctl(fd, BLKDISCARD as _, &r) == 0 }
        } else {
            let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
            unsafe { libc::fallocate(fd, mode, off as i64, len as i64) == 0 }
        }
    }
    pub fn reread_partitions(&self) {
        if self.is_block {
            unsafe { libc::ioctl(self.file.as_raw_fd(), BLKRRPART as _, 0) };
        }
    }
}

impl ReadAt for Dev {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()> {
        self.file.read_exact_at(buf, off).with_context(|| format!("reading {} bytes at offset {off}", buf.len()))
    }
}

/// A window into another source.
pub struct Slice {
    pub inner: Source,
    pub off: u64,
    pub len: u64,
}
impl ReadAt for Slice {
    fn size(&self) -> u64 {
        self.len
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()> {
        if off.saturating_add(buf.len() as u64) > self.len {
            bail!("read past the end of partition");
        }
        self.inner.read_at(buf, self.off + off)
    }
}

/// Several sources placed at offsets in one address space; holes read as zeros.
pub struct Composite {
    pub size: u64,
    /// Sorted, non-overlapping (offset, source).
    pub parts: Vec<(u64, Source)>,
}
impl ReadAt for Composite {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()> {
        buf.fill(0);
        let end = off + buf.len() as u64;
        for (po, src) in &self.parts {
            let (s, e) = (off.max(*po), end.min(po + src.size()));
            if s < e {
                src.read_at(&mut buf[(s - off) as usize..(e - off) as usize], s - po)?;
            }
        }
        Ok(())
    }
}

const COW: u64 = 4096;

/// Writable view: reads fall through to `base`, writes land in a sparse scratch file.
pub struct Cow {
    base: Source,
    overlay: File,
    present: RwLock<Vec<u64>>,
}
impl Cow {
    pub fn new(base: Source, scratch: &Path) -> Result<Cow> {
        let overlay = OpenOptions::new().read(true).write(true).create_new(true).open(scratch)?;
        overlay.set_len(base.size())?;
        let blocks = base.size().div_ceil(COW);
        Ok(Cow { base, overlay, present: RwLock::new(vec![0; blocks.div_ceil(64) as usize]) })
    }
    fn read_locked(&self, map: &[u64], buf: &mut [u8], off: u64) -> Result<()> {
        let mut pos = 0usize;
        let has = |b: u64| map[(b / 64) as usize] >> (b % 64) & 1 == 1;
        while pos < buf.len() {
            let o = off + pos as u64;
            let mut blk = o / COW;
            let state = has(blk);
            let end = off + buf.len() as u64;
            let mut stop = (blk + 1) * COW;
            while stop < end {
                blk += 1;
                if has(blk) != state {
                    break;
                }
                stop = (blk + 1) * COW;
            }
            let n = (stop.min(end) - o) as usize;
            let dst = &mut buf[pos..pos + n];
            if state {
                self.overlay.read_exact_at(dst, o)?;
            } else {
                self.base.read_at(dst, o)?;
            }
            pos += n;
        }
        Ok(())
    }
    pub fn write_at(&self, data: &[u8], off: u64) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = off + data.len() as u64;
        if end > self.size() {
            bail!("write past end of image");
        }
        let mut map = self.present.write().unwrap();
        let (first, last) = (off / COW, (end - 1) / COW);
        // Partially covered edge blocks are filled from below first.
        for b in [first, last] {
            let (bs, be) = (b * COW, ((b + 1) * COW).min(self.size()));
            if (off > bs || end < be) && map[(b / 64) as usize] >> (b % 64) & 1 == 0 {
                let mut tmp = vec![0; (be - bs) as usize];
                self.base.read_at(&mut tmp, bs)?;
                self.overlay.write_all_at(&tmp, bs)?;
                map[(b / 64) as usize] |= 1 << (b % 64);
            }
        }
        self.overlay.write_all_at(data, off)?;
        for b in first..=last {
            map[(b / 64) as usize] |= 1 << (b % 64);
        }
        Ok(())
    }
}
impl ReadAt for Cow {
    fn size(&self) -> u64 {
        self.base.size()
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()> {
        if off.saturating_add(buf.len() as u64) > self.size() {
            bail!("read past end of image");
        }
        let map = self.present.read().unwrap();
        self.read_locked(&map, buf, off)
    }
}

#[cfg(test)]
pub struct Mem(pub Vec<u8>);
#[cfg(test)]
impl ReadAt for Mem {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()> {
        if off.saturating_add(buf.len() as u64) > self.size() {
            bail!("eof");
        }
        buf.copy_from_slice(&self.0[off as usize..off as usize + buf.len()]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cow_matches_plain_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let mut model: Vec<u8> = (0..50_001u32).map(|i| (i * 7) as u8).collect();
        let base = model.clone();
        let cow = Cow::new(Arc::new(Mem(base.clone())), &dir.path().join("o")).unwrap();
        for (i, (off, len)) in [(0, 10), (4090, 20), (8192, 4096), (12000, 9000), (49_990, 11), (4096, 1)].into_iter().enumerate() {
            let d = vec![i as u8 + 200; len];
            cow.write_at(&d, off as u64).unwrap();
            model[off..off + len].copy_from_slice(&d);
        }
        assert_eq!(cow.read_vec(0, model.len()).unwrap(), model);
        for off in (0..48_000).step_by(997) {
            assert_eq!(cow.read_vec(off as u64, 1500).unwrap(), &model[off..off + 1500]);
        }
        assert!(cow.write_at(&[0; 2], 50_000).is_err());
    }
    #[test]
    fn composite_holes_are_zero() {
        let c = Composite { size: 30, parts: vec![(5, Arc::new(Mem(vec![1; 5]))), (20, Arc::new(Mem(vec![2; 5])))] };
        let v = c.read_vec(0, 30).unwrap();
        assert_eq!((v[4], v[5], v[9], v[10], v[20], v[25]), (0, 1, 1, 0, 2, 0));
    }
}
