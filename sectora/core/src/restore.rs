//! Writing images back, cloning disks and exporting.
use crate::backup::{map_for, mountpoint};
use crate::blockio::{Composite, Dev, ReadAt, Slice, Source};
use crate::device::{self, Loop, Mounted};
use crate::fsmap::UsedMap;
use crate::layout::{fsname, plan, DiskLayout, Fit, Part};
use crate::mount::Exposed;
use crate::repo::*;
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct RestoreOptions {
    pub fit: Fit,
    pub sizes: HashMap<u32, u64>,
    /// Compare with the target first and only write differences.
    pub delta: bool,
    /// Tell SSDs about unused space.
    pub trim: bool,
}
impl Default for RestoreOptions {
    fn default() -> Self {
        RestoreOptions { fit: Fit::Keep, sizes: HashMap::new(), delta: false, trim: true }
    }
}

/// A disk that can be written elsewhere: from the vault or from hardware.
pub struct DiskImage {
    pub layout: DiskLayout,
    head: Option<Source>,
    whole: Option<Source>,
    parts: Vec<(u32, PartSource)>,
}
enum PartSource {
    Stored(Arc<StreamSource>),
    Raw(Source, Option<UsedMap>),
}
impl PartSource {
    fn source(&self) -> Source {
        match self {
            PartSource::Stored(s) => s.clone(),
            PartSource::Raw(s, _) => s.clone(),
        }
    }
}

pub fn open_image(repo: &Arc<Repo>, id: &str) -> Result<DiskImage> {
    let (_, m) = repo.load(id)?;
    let Body::Disk { mut layout, streams } = m.body else { bail!("version '{id}' is a file backup, not a disk image") };
    let reader = Arc::new(Reader::new(repo.clone(), m.packs));
    let (mut head, mut whole, mut parts) = (None, None, Vec::new());
    for stream in streams {
        let role = stream.role.clone();
        let s = Arc::new(StreamSource { reader: reader.clone(), stream, chunk: m.chunk_size as u64 });
        match role {
            Role::Head => head = Some(s as Source),
            Role::Whole => whole = Some(s as Source),
            Role::Partition(n) => parts.push((n, PartSource::Stored(s))),
        }
    }
    if whole.is_none() {
        layout.parts.retain(|p| p.is_extended() || parts.iter().any(|x| x.0 == p.number));
    }
    Ok(DiskImage { layout, head, whole, parts })
}

impl DiskImage {
    fn part(&self, n: u32) -> Result<&PartSource> {
        self.parts.iter().find(|p| p.0 == n).map(|p| &p.1).with_context(|| format!("partition {n} is not part of this backup"))
    }
    pub fn part_source(&self, n: u32) -> Result<Source> {
        if let Some(w) = &self.whole {
            let p = self.layout.part(n)?;
            return Ok(Arc::new(Slice { inner: w.clone(), off: p.start, len: p.size }));
        }
        Ok(self.part(n)?.source())
    }
    /// The complete disk as one readable device. The backup GPT is not part of it.
    pub fn as_disk(&self) -> Source {
        if let Some(w) = &self.whole {
            return w.clone();
        }
        let mut parts: Vec<(u64, Source)> = self.head.iter().map(|h| (0, h.clone())).collect();
        for (n, s) in &self.parts {
            if let Ok(p) = self.layout.part(*n) {
                parts.push((p.start, s.source()));
            }
        }
        parts.sort_by_key(|p| p.0);
        Arc::new(Composite { size: self.layout.size, parts })
    }
    pub fn is_whole(&self) -> bool {
        self.whole.is_some()
    }
}

struct Copy<'a> {
    dev: &'a Dev,
    off: u64,
    opt: &'a RestoreOptions,
    hash_key: [u8; 32],
    ctl: &'a Ctl,
}

impl Copy<'_> {
    fn write(&self, data: &[u8], off: u64) -> Result<()> {
        if self.opt.delta {
            let mut cur = vec![0; data.len()];
            if self.dev.read_at(&mut cur, self.off + off).is_ok() && cur == data {
                return Ok(());
            }
        }
        self.dev.write_at(data, self.off + off)
    }
    /// From the vault: unused chunks are skipped, delta mode avoids even reading matching chunks.
    fn stored(&self, s: &StreamSource) -> Result<()> {
        let n = s.stream.chunks.len();
        par_map(n, |i| {
            let off = i as u64 * s.chunk;
            let len = s.chunk.min(s.stream.size - off);
            match &s.stream.chunks[i] {
                Chunk::Unused => {
                    if self.opt.trim {
                        self.dev.discard(self.off + off, len);
                    }
                    return self.ctl.check();
                }
                Chunk::Zero => self.write(&vec![0; len as usize], off)?,
                Chunk::Data(r) => {
                    let same = self.opt.delta && {
                        let cur = self.dev.read_vec(self.off + off, len as usize)?;
                        *blake3::keyed_hash(&self.hash_key, &cur).as_bytes() == r.hash
                    };
                    if !same {
                        self.dev.write_at(&s.reader.read(r)?, self.off + off)?;
                    }
                }
            }
            self.ctl.advance(len)
        })?;
        Ok(())
    }
    /// From any device, first `len` bytes.
    fn raw(&self, s: &dyn ReadAt, used: Option<&UsedMap>, len: u64) -> Result<()> {
        par_map(len.div_ceil(MIB) as usize, |i| {
            let off = i as u64 * MIB;
            let n = MIB.min(len - off);
            if used.is_some_and(|u| !u.any(off, n)) {
                if self.opt.trim {
                    self.dev.discard(self.off + off, n);
                }
                return self.ctl.check();
            }
            let mut b = s.read_vec(off, n as usize)?;
            if let Some(u) = used {
                u.mask(&mut b, off);
            }
            self.write(&b, off)?;
            self.ctl.advance(n)
        })?;
        Ok(())
    }
}

/// Shrinks a filesystem inside a copy-on-write view and returns that view.
fn shrink(src: Source, p: &Part, new: u64, scratch: &Path, ctl: &Ctl) -> Result<Exposed> {
    ctl.begin(&format!("Shrinking partition {} to {}", p.number, human(new)), 0);
    let ex = Exposed::new(vec![("volume.img".into(), src)], scratch).context("preparing the shrink")?;
    let file = ex.path("volume.img");
    let f = file.to_str().context("odd scratch path")?;
    match p.fs.as_str() {
        "ext2" | "ext3" | "ext4" => {
            run_ok("e2fsck", &["-f", "-y", f], &[1, 2])?;
            run("resize2fs", &[f, &format!("{}K", new / 1024)])?;
        }
        "ntfs" => {
            let l = Loop::new(&file, 0, p.size)?;
            run("ntfsresize", &["-f", "-f", "--no-progress-bar", "-s", &new.to_string(), l.str()])?;
        }
        "btrfs" => {
            let l = Loop::new(&file, 0, p.size)?;
            let (_s, m) = mountpoint("shrink")?;
            let _m = Mounted::new(&l.0, &m, "rw")?;
            run("btrfs", &["filesystem", "resize", &new.to_string(), &m.to_string_lossy()])?;
        }
        f => bail!("{} cannot be shrunk", fsname(f)),
    }
    Ok(ex)
}

/// Extends a filesystem to its partition.
fn grow(target: &Path, p: &Part, ctl: &Ctl) -> Result<()> {
    ctl.info(format!("Growing the {} filesystem on partition {}", p.fs, p.number));
    let l = Loop::new(target, p.start, p.size)?;
    let mounted = |opts: &str, f: &dyn Fn(&str) -> Result<String>| -> Result<()> {
        let (_s, m) = mountpoint("grow")?;
        let _m = Mounted::new(&l.0, &m, opts)?;
        f(&m.to_string_lossy()).map(|_| ())
    };
    match p.fs.as_str() {
        "ext2" | "ext3" | "ext4" => {
            run_ok("e2fsck", &["-f", "-y", l.str()], &[1, 2])?;
            run("resize2fs", &[l.str()])?;
        }
        "ntfs" => {
            run("ntfsresize", &["-f", "-f", "--no-progress-bar", l.str()])?;
        }
        "xfs" => mounted("nouuid", &|m| run("xfs_growfs", &[m]))?,
        "btrfs" => mounted("rw", &|m| run("btrfs", &["filesystem", "resize", "max", m]))?,
        _ => {}
    }
    Ok(())
}

/// Writes a whole disk. All checks and shrinking happen before the target is touched.
pub fn write_disk(img: &DiskImage, target: &Path, opt: &RestoreOptions, scratch: &Path, ctl: &Ctl) -> Result<DiskLayout> {
    let dev = Dev::open_exclusive(target)?;
    let hash_key = img
        .parts
        .iter()
        .find_map(|p| if let PartSource::Stored(s) = &p.1 { Some(s.reader.clone()) } else { None })
        .map_or([0; 32], |r| r.hash_key());
    if let Some(w) = &img.whole {
        if dev.size() < w.size() {
            bail!("a sector-by-sector image needs a target of at least {}", human(w.size()));
        }
        ctl.begin("Writing all sectors", w.size());
        Copy { dev: &dev, off: 0, opt, hash_key, ctl }.raw(&**w, None, w.size())?;
        dev.file.sync_all()?;
        drop(dev);
        if dev_larger(target, w.size())? && img.layout.table == "gpt" {
            img.layout.write(target)?; // moves the backup table to the new end
        }
        reread(target);
        return Ok(img.layout.clone());
    }
    if dev.is_block && img.layout.table != "none" && dev.sector_size() != img.layout.sector {
        bail!("the target uses {}-byte sectors but the source used {}; such a copy would not work", dev.sector_size(), img.layout.sector);
    }
    let new = plan(&img.layout, dev.size(), opt.fit, &opt.sizes)?;
    // Phase 1: anything that can fail without having written a byte.
    let mut views: HashMap<u32, Exposed> = HashMap::new();
    for (o, n) in img.layout.parts.iter().zip(&new.parts) {
        if n.size < o.size && !o.is_extended() {
            let dir = scratch.join(format!("shrink{}", o.number));
            private_dir(&dir)?;
            views.insert(o.number, shrink(img.part(o.number)?.source(), o, n.size, &dir, ctl)?);
        }
    }
    // Phase 2: invalidate old tables, copy data, then publish the new table.
    let wipe = vec![0u8; MIB.min(dev.size()) as usize];
    dev.write_at(&wipe, 0)?;
    dev.write_at(&wipe, dev.size() - wipe.len() as u64)?;
    for (o, n) in img.layout.parts.iter().zip(&new.parts) {
        if o.is_extended() {
            continue;
        }
        let c = Copy { dev: &dev, off: n.start, opt, hash_key, ctl };
        let name = format!("Writing partition {}", o.number);
        if let Some(v) = views.get(&o.number) {
            let s: Source = Arc::new(Slice { inner: v.source(0), off: 0, len: n.size });
            // Just checked and resized, so the maps are current even if the tool set a "check me" flag.
            let used = map_for(&*s, None, &o.fs, true, ctl);
            ctl.begin(&name, used.as_ref().map_or(n.size, |u| u.used_bytes()));
            c.raw(&*s, used.as_ref(), n.size)?;
        } else {
            match img.part(o.number)? {
                PartSource::Stored(s) => {
                    let n = s.stream.chunks.iter().filter(|c| **c != Chunk::Unused).count() as u64;
                    ctl.begin(&name, n * s.chunk);
                    c.stored(s)?;
                }
                PartSource::Raw(s, u) => {
                    ctl.begin(&name, u.as_ref().map_or(o.size, |u| u.used_bytes()));
                    c.raw(&**s, u.as_ref(), o.size)?;
                }
            }
        }
    }
    drop(views);
    for (o, n) in img.layout.parts.iter().zip(&new.parts) {
        // Boot sectors of these filesystems record where their partition starts.
        if o.start != n.start && matches!(n.fs.as_str(), "ntfs" | "vfat") {
            let lba = ((n.start / new.sector) as u32).to_le_bytes();
            dev.write_at(&lba, n.start + 0x1C)?;
            let mut b = [0u8; 512];
            dev.read_at(&mut b, n.start)?;
            let copy = u16::from_le_bytes([b[50], b[51]]) as u64;
            if &b[82..87] == b"FAT32" && (1..32).contains(&copy) {
                dev.write_at(&lba, n.start + copy * new.sector + 0x1C)?;
            }
        }
    }
    ctl.begin("Finishing", 0);
    dev.file.sync_all()?;
    drop(dev);
    new.write(target)?;
    if let Some(h) = &img.head {
        // Boot code, and for MBR disks the loader in the gap behind it.
        let dev = Dev::open_exclusive(target)?;
        dev.write_at(&h.read_vec(0, 440)?, 0)?;
        if new.table == "dos" {
            let len = h.size().min(new.parts.first().map_or(h.size(), |p| p.start));
            if len > 512 {
                dev.write_at(&h.read_vec(512, (len - 512) as usize)?, 512)?;
            }
        }
        dev.file.sync_all()?;
    }
    for (o, n) in img.layout.parts.iter().zip(&new.parts) {
        if n.size > o.size && n.can_grow() {
            if let Err(e) = grow(target, n, ctl) {
                ctl.warn(format!("partition {} was restored, but its filesystem could not be extended: {e:#}", n.number));
            }
        }
    }
    reread(target);
    ctl.finish();
    Ok(new)
}

fn dev_larger(p: &Path, n: u64) -> Result<bool> {
    Ok(Dev::open(p, false)?.size() > n)
}

fn reread(target: &Path) {
    if let Ok(d) = Dev::open(target, false) {
        d.reread_partitions();
    }
    if device::is_block(target) {
        let _ = run("udevadm", &["settle", "-t", "10"]);
    }
}

pub fn restore_disk(repo: &Arc<Repo>, id: &str, target: &Path, opt: &RestoreOptions, ctl: &Ctl) -> Result<DiskLayout> {
    let _l = repo.lock_read()?;
    device::ensure_writable_target(target, Some(&repo.root))?;
    let img = open_image(repo, id)?;
    let s = work_dir("restore")?;
    write_disk(&img, target, opt, &s.0, ctl)
}

/// Overlay data can be large; prefer real disk over a small tmpfs.
pub fn work_dir(tag: &str) -> Result<Scratch> {
    if let Some(d) = std::env::var_os("SECTORA_WORK_DIR") {
        return Scratch::new_in(Path::new(&d), tag);
    }
    let v = Path::new("/var/tmp");
    if v.is_dir() { Scratch::new_in(v, tag) } else { Scratch::new(tag) }
}

/// Restores one partition into an existing partition or volume.
pub fn restore_partition(repo: &Arc<Repo>, id: &str, number: u32, target: &Path, opt: &RestoreOptions, ctl: &Ctl) -> Result<()> {
    let _l = repo.lock_read()?;
    device::ensure_writable_target(target, Some(&repo.root))?;
    let img = open_image(repo, id)?;
    let p = Part { start: 0, number: 0, ..img.layout.part(number)?.clone() };
    if p.is_extended() {
        bail!("partition {number} is an extended container");
    }
    let src = match img.part(number) {
        Ok(PartSource::Stored(s)) => PartSource::Stored(s.clone()),
        _ => PartSource::Raw(img.part_source(number)?, None),
    };
    let layout = DiskLayout { size: p.size, sector: img.layout.sector, table: "none".into(), id: String::new(), parts: vec![p] };
    let one = DiskImage { layout, head: None, whole: None, parts: vec![(0, src)] };
    let s = work_dir("restore")?;
    let opt = RestoreOptions { fit: if opt.fit == Fit::Keep { Fit::Keep } else { Fit::Last }, sizes: HashMap::new(), ..opt.clone() };
    write_disk(&one, target, &opt, &s.0, ctl)?;
    Ok(())
}

/// Copies one disk directly onto another.
pub fn clone_disk(from: &Path, to: &Path, opt: &RestoreOptions, sector_by_sector: bool, ctl: &Ctl) -> Result<DiskLayout> {
    let (from, to) = (from.canonicalize()?, to.canonicalize()?);
    if from == to {
        bail!("source and target are the same disk");
    }
    device::ensure_writable_target(&to, None)?;
    let mounts = device::mounts_of(&from)?;
    if !mounts.is_empty() {
        bail!(
            "the source is in use ({}). Unmount it, clone from the rescue disk, or make a live backup and restore that",
            mounts.join(", ")
        );
    }
    let mut layout = DiskLayout::read(&from)?;
    let dev: Source = Arc::new(Dev::open(&from, false)?);
    let mut img = DiskImage { layout: layout.clone(), head: None, whole: None, parts: vec![] };
    if sector_by_sector {
        img.whole = Some(dev);
    } else {
        let head = layout.head_size();
        if head > 0 {
            img.head = Some(Arc::new(Slice { inner: dev.clone(), off: 0, len: head }));
        }
        for p in layout.parts.iter_mut().filter(|p| !p.is_extended()) {
            let s: Source = Arc::new(Slice { inner: dev.clone(), off: p.start, len: p.size });
            let node = device::part_path(&from, p.number);
            let used = map_for(&*s, node.exists().then_some(node.as_path()), &p.fs, false, ctl);
            p.used = used.as_ref().map_or(p.size, |u| u.used_bytes());
            img.parts.push((p.number, PartSource::Raw(s, used)));
        }
        img.layout = layout;
    }
    let s = work_dir("clone")?;
    write_disk(&img, &to, opt, &s.0, ctl)
}

/// Exports a version as raw, qcow2, vhdx, vmdk or vdi disk image.
pub fn export(repo: &Arc<Repo>, id: &str, out: &Path, format: &str, ctl: &Ctl) -> Result<()> {
    if out.exists() {
        bail!("{} already exists", out.display());
    }
    if !["raw", "qcow2", "vhdx", "vmdk", "vdi", "vpc"].contains(&format) {
        bail!("unsupported format '{format}'");
    }
    let img = open_image(repo, id)?;
    let size = img.whole.as_ref().map_or(img.layout.size, |w| w.size());
    drop(img);
    let raw = if format == "raw" { out.to_path_buf() } else { out.with_extension(format!("{format}.tmp")) };
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&raw)?.set_len(size)?;
    }
    let res = restore_disk(repo, id, &raw, &RestoreOptions::default(), ctl).and_then(|_| {
        if format != "raw" {
            ctl.begin(&format!("Converting to {format}"), 0);
            run("qemu-img", &["convert", "-f", "raw", "-O", format, &raw.to_string_lossy(), &out.to_string_lossy()])?;
        }
        Ok(())
    });
    if format != "raw" || res.is_err() {
        let _ = std::fs::remove_file(&raw);
    }
    res
}
