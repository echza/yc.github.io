//! FUSE views: images as writable-in-memory disk files, file backups as folders.
use crate::backup::mountpoint;
use crate::blockio::{Cow, ReadAt, Source};
use crate::device::{Loop, Mounted};
use crate::repo::*;
use crate::restore::{open_image, work_dir};
use crate::util::*;
use anyhow::{bail, Context, Result};
use fuser::*;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::from_secs(3600);

fn attr(ino: u64, kind: FileType, size: u64, perm: u16, nlink: u32) -> FileAttr {
    FileAttr {
        ino, size, blocks: size.div_ceil(512), atime: UNIX_EPOCH, mtime: UNIX_EPOCH, ctime: UNIX_EPOCH, crtime: UNIX_EPOCH,
        kind, perm, nlink, uid: 0, gid: 0, rdev: 0, blksize: 4096, flags: 0,
    }
}
fn eio(e: anyhow::Error) -> i32 {
    eprintln!("sectora: {e:#}");
    libc::EIO
}

struct ImageFs(Vec<(String, Arc<Cow>)>);
impl ImageFs {
    fn file(&self, ino: u64) -> Option<&(String, Arc<Cow>)> {
        self.0.get((ino as usize).checked_sub(2)?)
    }
    fn attr(&self, ino: u64) -> Option<FileAttr> {
        if ino == 1 {
            return Some(attr(1, FileType::Directory, 0, 0o700, 2));
        }
        self.file(ino).map(|f| attr(ino, FileType::RegularFile, f.1.size(), 0o600, 1))
    }
}
impl Filesystem for ImageFs {
    fn lookup(&mut self, _: &Request, _p: u64, name: &OsStr, r: ReplyEntry) {
        match self.0.iter().position(|f| OsStr::new(&f.0) == name) {
            Some(i) => r.entry(&TTL, &self.attr(i as u64 + 2).unwrap(), 0),
            None => r.error(libc::ENOENT),
        }
    }
    fn getattr(&mut self, _: &Request, ino: u64, _: Option<u64>, r: ReplyAttr) {
        match self.attr(ino) {
            Some(a) => r.attr(&TTL, &a),
            None => r.error(libc::ENOENT),
        }
    }
    fn setattr(
        &mut self, _: &Request, ino: u64, _: Option<u32>, _: Option<u32>, _: Option<u32>, size: Option<u64>, _: Option<TimeOrNow>,
        _: Option<TimeOrNow>, _: Option<SystemTime>, _: Option<u64>, _: Option<SystemTime>, _: Option<SystemTime>, _: Option<SystemTime>,
        _: Option<u32>, r: ReplyAttr,
    ) {
        match self.attr(ino) {
            Some(a) if size.is_none_or(|s| s == a.size) => r.attr(&TTL, &a),
            Some(_) => r.error(libc::EPERM),
            None => r.error(libc::ENOENT),
        }
    }
    fn read(&mut self, _: &Request, ino: u64, _: u64, off: i64, size: u32, _: i32, _: Option<u64>, r: ReplyData) {
        let Some((_, c)) = self.file(ino) else { return r.error(libc::ENOENT) };
        let off = off as u64;
        let n = (size as u64).min(c.size().saturating_sub(off));
        match c.read_vec(off, n as usize) {
            Ok(b) => r.data(&b),
            Err(e) => r.error(eio(e)),
        }
    }
    fn write(&mut self, _: &Request, ino: u64, _: u64, off: i64, data: &[u8], _: u32, _: i32, _: Option<u64>, r: ReplyWrite) {
        let Some((_, c)) = self.file(ino) else { return r.error(libc::ENOENT) };
        match c.write_at(data, off as u64) {
            Ok(()) => r.written(data.len() as u32),
            Err(e) => r.error(eio(e)),
        }
    }
    fn flush(&mut self, _: &Request, _: u64, _: u64, _: u64, r: ReplyEmpty) {
        r.ok()
    }
    fn fsync(&mut self, _: &Request, _: u64, _: u64, _: bool, r: ReplyEmpty) {
        r.ok()
    }
    fn readdir(&mut self, _: &Request, _: u64, _: u64, off: i64, mut r: ReplyDirectory) {
        for (i, f) in self.0.iter().enumerate().skip(off as usize) {
            if r.add(i as u64 + 2, i as i64 + 1, FileType::RegularFile, &f.0) {
                break;
            }
        }
        r.ok()
    }
}

/// Sources exposed as ordinary files so that standard tools can work on them.
/// Writes go to a scratch overlay and never reach the source.
pub struct Exposed {
    dir: PathBuf,
    files: Vec<(String, Arc<Cow>)>,
    session: Option<BackgroundSession>,
    overlays: Vec<PathBuf>,
}
impl Exposed {
    pub fn new(sources: Vec<(String, Source)>, scratch: &Path) -> Result<Exposed> {
        let dir = scratch.join("view");
        std::fs::create_dir(&dir)?;
        let mut files = Vec::new();
        let mut overlays = Vec::new();
        for (i, (n, s)) in sources.into_iter().enumerate() {
            let o = scratch.join(format!("overlay{i}"));
            files.push((n, Arc::new(Cow::new(s, &o)?)));
            overlays.push(o);
        }
        let session = spawn_mount2(ImageFs(files.clone()), &dir, &[MountOption::FSName("sectora".into()), MountOption::RW])
            .context("mounting through FUSE (is /dev/fuse available?)")?;
        Ok(Exposed { dir, files, session: Some(session), overlays })
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
    pub fn source(&self, i: usize) -> Source {
        self.files[i].1.clone()
    }
}
impl Drop for Exposed {
    fn drop(&mut self) {
        drop(self.session.take());
        for o in &self.overlays {
            let _ = std::fs::remove_file(o);
        }
        for _ in 0..20 {
            if std::fs::remove_dir(&self.dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

struct TreeNode {
    entry: Option<Entry>,
    children: BTreeMap<Vec<u8>, u64>,
    offsets: Vec<u64>,
}
struct TreeFs {
    nodes: Vec<TreeNode>,
    reader: Reader,
}
impl TreeFs {
    fn new(entries: Vec<Entry>, reader: Reader) -> TreeFs {
        let empty = || TreeNode { entry: None, children: BTreeMap::new(), offsets: vec![] };
        let mut nodes = vec![empty()];
        let mut links = Vec::new();
        for e in entries {
            let mut at = 0usize;
            for c in e.path.split(|b| *b == b'/').filter(|c| !c.is_empty()) {
                at = match nodes[at].children.get(c) {
                    Some(i) => *i as usize,
                    None => {
                        nodes.push(empty());
                        let i = nodes.len() - 1;
                        nodes[at].children.insert(c.to_vec(), i as u64);
                        i
                    }
                };
            }
            if let EntryKind::Hardlink(t) = &e.kind {
                links.push((at, t.clone()));
            }
            let mut pos = 0;
            nodes[at].offsets = e
                .chunks
                .iter()
                .map(|r| {
                    pos += r.len as u64;
                    pos - r.len as u64
                })
                .collect();
            nodes[at].entry = Some(e);
        }
        let mut fs = TreeFs { nodes, reader };
        for (at, t) in links {
            if let Some(i) = fs.find(&t) {
                let (entry, offsets) = (fs.nodes[i].entry.clone(), fs.nodes[i].offsets.clone());
                fs.nodes[at].entry = entry;
                fs.nodes[at].offsets = offsets;
            }
        }
        fs
    }
    fn find(&self, path: &[u8]) -> Option<usize> {
        let mut at = 0usize;
        for c in path.split(|b| *b == b'/').filter(|c| !c.is_empty()) {
            at = *self.nodes[at].children.get(c)? as usize;
        }
        Some(at)
    }
    fn attr(&self, i: usize) -> FileAttr {
        let ino = i as u64 + 1;
        let Some(e) = &self.nodes[i].entry else { return attr(ino, FileType::Directory, 0, 0o755, 2) };
        let kind = match &e.kind {
            EntryKind::Dir => FileType::Directory,
            EntryKind::Symlink(_) => FileType::Symlink,
            EntryKind::Special(_) => match e.mode & libc::S_IFMT {
                libc::S_IFIFO => FileType::NamedPipe,
                libc::S_IFSOCK => FileType::Socket,
                libc::S_IFBLK => FileType::BlockDevice,
                _ => FileType::CharDevice,
            },
            _ => FileType::RegularFile,
        };
        let size = if let EntryKind::Symlink(t) = &e.kind { t.len() as u64 } else { e.size };
        let mut a = attr(ino, kind, size, (e.mode & 0o7777) as u16, 1);
        a.uid = e.uid;
        a.gid = e.gid;
        a.mtime = UNIX_EPOCH + Duration::from_secs(e.mtime.0.max(0) as u64);
        a.ctime = a.mtime;
        a
    }
    fn read_file(&self, i: usize, off: u64, size: usize) -> Result<Vec<u8>> {
        let n = &self.nodes[i];
        let e = n.entry.as_ref().context("not a file")?;
        let mut out = Vec::with_capacity(size);
        let mut k = n.offsets.partition_point(|o| *o <= off).saturating_sub(1);
        while out.len() < size && k < e.chunks.len() {
            let d = self.reader.read_cached(&e.chunks[k])?;
            let s = (off + out.len() as u64 - n.offsets[k]) as usize;
            if s >= d.len() {
                break;
            }
            out.extend_from_slice(&d[s..(s + size - out.len()).min(d.len())]);
            k += 1;
        }
        Ok(out)
    }
}
impl Filesystem for TreeFs {
    fn lookup(&mut self, _: &Request, p: u64, name: &OsStr, r: ReplyEntry) {
        match self.nodes.get(p as usize - 1).and_then(|n| n.children.get(name.as_bytes())) {
            Some(i) => r.entry(&TTL, &self.attr(*i as usize), 0),
            None => r.error(libc::ENOENT),
        }
    }
    fn getattr(&mut self, _: &Request, ino: u64, _: Option<u64>, r: ReplyAttr) {
        if (ino as usize) <= self.nodes.len() { r.attr(&TTL, &self.attr(ino as usize - 1)) } else { r.error(libc::ENOENT) }
    }
    fn readlink(&mut self, _: &Request, ino: u64, r: ReplyData) {
        match self.nodes[ino as usize - 1].entry.as_ref().map(|e| &e.kind) {
            Some(EntryKind::Symlink(t)) => r.data(t),
            _ => r.error(libc::EINVAL),
        }
    }
    fn read(&mut self, _: &Request, ino: u64, _: u64, off: i64, size: u32, _: i32, _: Option<u64>, r: ReplyData) {
        match self.read_file(ino as usize - 1, off as u64, size as usize) {
            Ok(d) => r.data(&d),
            Err(e) => r.error(eio(e)),
        }
    }
    fn readdir(&mut self, _: &Request, ino: u64, _: u64, off: i64, mut r: ReplyDirectory) {
        for (k, (n, i)) in self.nodes[ino as usize - 1].children.iter().enumerate().skip(off as usize) {
            if r.add(*i + 1, k as i64 + 1, self.attr(*i as usize).kind, OsStr::from_bytes(n)) {
                break;
            }
        }
        r.ok()
    }
}

/// Mounts a version below `at` and blocks until `ctl` is cancelled.
/// `ready` receives the list of mounted folders.
pub fn serve(repo: &Arc<Repo>, id: &str, at: &Path, ctl: &Ctl, ready: impl FnOnce(Vec<String>)) -> Result<()> {
    let _l = repo.lock_read()?;
    if !at.is_dir() || std::fs::read_dir(at)?.next().is_some() {
        bail!("{} must be an empty folder", at.display());
    }
    let wait = || {
        while !ctl.cancelled() {
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let (sum, m) = repo.load(id)?;
    if let Body::Files { entries, .. } = m.body {
        let fs = TreeFs::new(entries, Reader::new(repo.clone(), m.packs));
        let mut o = vec![MountOption::RO, MountOption::FSName("sectora".into()), MountOption::NoSuid, MountOption::NoDev];
        if is_root() {
            o.extend([MountOption::AllowOther, MountOption::DefaultPermissions]);
        }
        let _s = spawn_mount2(fs, at, &o).context("mounting through FUSE")?;
        ready(vec![at.display().to_string()]);
        wait();
        return Ok(());
    }
    drop(m);
    if !is_root() {
        bail!("browsing the disk image {} needs administrator rights", sum.id);
    }
    let img = open_image(repo, id)?;
    let work = work_dir("mount")?;
    let mut src = Vec::new();
    for p in img.layout.parts.iter().filter(|p| !p.is_extended() && p.fs != "swap" && !p.fs.is_empty()) {
        src.push((format!("part{}.img", p.number), img.part_source(p.number)?));
    }
    let ex = Exposed::new(src, &work.0)?;
    let mut held = Vec::new();
    let mut dirs = Vec::new();
    for p in &img.layout.parts {
        let f = ex.path(&format!("part{}.img", p.number));
        if !f.exists() {
            continue;
        }
        let clean: String = p.label.chars().filter(|c| c.is_alphanumeric() || " -_".contains(*c)).collect();
        let d = at.join(format!("{} {}", p.number, if clean.trim().is_empty() { p.fs.clone() } else { clean }).trim());
        std::fs::create_dir(&d)?;
        let opts = if p.fs == "xfs" { "ro,nosuid,nodev,nouuid" } else { "ro,nosuid,nodev" };
        match Loop::new(&f, 0, p.size).and_then(|l| Ok((Mounted::new(&l.0, &d, opts)?, l))) {
            Ok(x) => {
                held.push(x);
                dirs.push(d.display().to_string());
            }
            Err(e) => {
                ctl.warn(format!("partition {} ({}) cannot be browsed: {e:#}", p.number, p.fs));
                std::fs::remove_dir(&d)?;
            }
        }
    }
    if dirs.is_empty() {
        bail!("no partition of this image can be mounted");
    }
    ready(dirs.clone());
    wait();
    drop(held);
    for d in dirs {
        let _ = std::fs::remove_dir(d);
    }
    Ok(())
}

/// Boots a disk image in QEMU. Changes made by the guest are discarded.
pub fn boot_vm(repo: &Arc<Repo>, id: &str, memory_mib: u32, extra: &[String], ctl: &Ctl) -> Result<()> {
    let _l = repo.lock_read()?;
    let img = open_image(repo, id)?;
    let work = work_dir("vm")?;
    let ex = Exposed::new(vec![("disk.img".into(), img.as_disk())], &work.0)?;
    let disk = ex.path("disk.img");
    if !img.is_whole() {
        img.layout.write(&disk)?; // completes the backup GPT / logical partitions
    }
    let efi = img.layout.parts.iter().any(|p| p.type_id.eq_ignore_ascii_case("C12A7328-F81F-11D2-BA4B-00A0C93EC93B"));
    let mut c = cmd("qemu-system-x86_64")?;
    c.args(["-m", &memory_mib.to_string(), "-smp", "2", "-name", "Sectora instant recovery"]);
    c.arg("-drive").arg(format!("file={},format=raw,if=virtio,cache=unsafe", disk.display()));
    if Path::new("/dev/kvm").exists() {
        c.args(["-enable-kvm", "-cpu", "host"]);
    }
    if efi {
        let fw = ["/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/ovmf/OVMF.fd", "/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/edk2/ovmf/OVMF_CODE.fd", "/usr/share/edk2/x64/OVMF_CODE.4m.fd"];
        let fw = fw.iter().find(|f| Path::new(f).exists()).context("this system boots through UEFI; install OVMF firmware")?;
        c.arg("-drive").arg(format!("if=pflash,format=raw,readonly=on,file={fw}"));
    }
    c.args(extra);
    ctl.info("Virtual machine started");
    let mut child = c.spawn()?;
    loop {
        if let Some(s) = child.try_wait()? {
            if !s.success() {
                bail!("QEMU ended with {s}");
            }
            return Ok(());
        }
        if ctl.cancelled() {
            child.kill()?;
            child.wait()?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Runs `f` with one partition of a disk image mounted read-only.
pub fn with_partition<T>(repo: &Arc<Repo>, id: &str, n: u32, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let img = open_image(repo, id)?;
    let work = work_dir("part")?;
    let p = img.layout.part(n)?;
    let ex = Exposed::new(vec![("p.img".into(), img.part_source(n)?)], &work.0)?;
    let l = Loop::new(&ex.path("p.img"), 0, p.size)?;
    let (_s, m) = mountpoint("part")?;
    let _m = Mounted::new(&l.0, &m, if p.fs == "xfs" { "ro,nouuid" } else { "ro" })?;
    f(&m)
}
