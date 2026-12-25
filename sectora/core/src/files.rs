//! File and folder backup, restore, listing and archiving.
use crate::backup::hostname;
use crate::repo::*;
use crate::util::*;
use anyhow::{bail, Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const DEFAULT_EXCLUDES: &[&str] = &[
    "/proc/**", "/sys/**", "/dev/**", "/run/**", "/tmp/**", "/var/tmp/**", "**/.cache/**", "**/.local/share/Trash/**",
    "**/lost+found", "/swapfile", "/swap.img", "**/pagefile.sys", "**/hiberfil.sys", "**/swapfile.sys",
];

/// Patterns with a slash match the full path, others match any name.
pub struct Excludes {
    path: GlobSet,
    name: GlobSet,
}
impl Excludes {
    pub fn new(pats: &[String]) -> Result<Excludes> {
        let (mut path, mut name) = (GlobSetBuilder::new(), GlobSetBuilder::new());
        for p in pats.iter().map(|p| p.trim()).filter(|p| !p.is_empty()) {
            let g = Glob::new(p.trim_end_matches('/')).with_context(|| format!("bad exclusion pattern '{p}'"))?;
            if p.trim_end_matches('/').contains('/') { path.add(g) } else { name.add(g) };
        }
        Ok(Excludes { path: path.build()?, name: name.build()? })
    }
    pub fn hit(&self, p: &Path) -> bool {
        self.path.is_match(p) || p.file_name().is_some_and(|n| self.name.is_match(n))
    }
}

#[derive(Clone, Debug)]
pub struct FileOptions {
    pub mode: Mode,
    pub level: i32,
    pub exclude: Vec<String>,
    pub one_file_system: bool,
}

fn rel(p: &Path) -> Vec<u8> {
    p.as_os_str().as_bytes().strip_prefix(b"/").unwrap_or(p.as_os_str().as_bytes()).to_vec()
}
fn path_of(b: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(b))
}

pub fn files_key(roots: &[PathBuf]) -> String {
    let mut v: Vec<_> = roots.iter().map(|r| r.to_string_lossy().into_owned()).collect();
    v.sort();
    format!("files:{}", v.join("|"))
}

pub fn backup_files(repo: Arc<Repo>, roots: &[PathBuf], o: &FileOptions, ctl: &Ctl) -> Result<Summary> {
    let roots = roots
        .iter()
        .map(|r| r.canonicalize().with_context(|| format!("{} not found", r.display())))
        .collect::<Result<Vec<_>>>()?;
    if roots.is_empty() {
        bail!("nothing selected to back up");
    }
    store(repo, &roots, files_key(&roots), None, o, ctl).map(|x| x.0)
}

/// Stores the tree below `roots`, or exactly `only`.
fn store(repo: Arc<Repo>, roots: &[PathBuf], key: String, only: Option<&[PathBuf]>, o: &FileOptions, ctl: &Ctl) -> Result<(Summary, Vec<Entry>)> {
    let _lock = repo.lock_write()?;
    let started = Instant::now();
    let vault = repo.root.canonicalize()?;
    let names: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
    let mut sum = Summary {
        id: Repo::new_id(), kind: "files".into(), mode: o.mode, source: names.join(", "), source_key: key, host: hostname(),
        time: chrono::Utc::now(), seconds: 0, data_size: 0, stored_size: 0, items: 0,
    };
    ctl.begin("Scanning files", 0);
    let mut list: Vec<(PathBuf, std::fs::Metadata)> = Vec::new();
    let mut skipped = 0u64;
    if let Some(only) = only {
        for p in only {
            list.push((p.clone(), std::fs::symlink_metadata(p)?));
        }
    } else {
        for r in roots {
            // Whoever picks /tmp/x wants it, even though /tmp/** is excluded by default.
            let pats: Vec<String> = o.exclude.iter().filter(|p| Excludes::new(std::slice::from_ref(*p)).map_or(true, |e| !e.hit(r))).cloned().collect();
            let ex = Excludes::new(&pats)?;
            let w = walkdir::WalkDir::new(r).same_file_system(o.one_file_system).sort_by_file_name();
            for e in w.into_iter().filter_entry(|e| !ex.hit(e.path()) && e.path() != vault) {
                ctl.check()?;
                match e.map_err(anyhow::Error::from).and_then(|e| Ok((e.metadata()?, e.into_path()))) {
                    Ok((m, p)) => list.push((p, m)),
                    Err(e) => {
                        ctl.warn(format!("skipped: {e:#}"));
                        skipped += 1;
                    }
                }
            }
        }
        list.sort_by(|a, b| a.0.cmp(&b.0));
        list.dedup_by(|a, b| a.0 == b.0);
    }
    let sink = Sink::for_backup(repo.clone(), o.level, &sum, ctl)?;
    // Unchanged files (same size, mtime and ctime) are taken from the parent without reading them.
    let mut parent: HashMap<Vec<u8>, Entry> = HashMap::new();
    if o.mode != Mode::Full {
        let (vs, _) = repo.versions()?;
        let base = vs.iter().rev().find(|v| {
            v.summary.source_key == sum.source_key && (o.mode == Mode::Incremental || v.summary.mode == Mode::Full)
        });
        if let Some(Body::Files { entries, .. }) = base.and_then(|v| repo.load(&v.summary.id).ok()).map(|x| x.1.body) {
            parent = entries.into_iter().map(|e| (e.path.clone(), e)).collect();
        }
    }
    ctl.begin("Backing up files", list.iter().filter(|x| x.1.is_file()).map(|x| x.1.len()).sum());
    let inodes: HashMap<(u64, u64), usize> = {
        let mut m = HashMap::new();
        for (i, (_, md)) in list.iter().enumerate() {
            if md.is_file() && md.nlink() > 1 {
                m.entry((md.dev(), md.ino())).or_insert(i);
            }
        }
        m
    };
    let lost = AtomicU64::new(0);
    let res = par_map(list.len(), |i| {
        let (p, md) = &list[i];
        let ft = md.file_type();
        let mut e = Entry {
            path: rel(p), kind: EntryKind::File, mode: md.mode(), uid: md.uid(), gid: md.gid(),
            mtime: (md.mtime(), md.mtime_nsec()), ctime: (md.ctime(), md.ctime_nsec()), size: 0, xattrs: vec![], chunks: vec![],
        };
        if let Ok(names) = xattr::list(p) {
            for n in names {
                if let Ok(Some(v)) = xattr::get(p, &n) {
                    e.xattrs.push((n.as_bytes().to_vec(), v));
                }
            }
        }
        if ft.is_dir() {
            e.kind = EntryKind::Dir;
        } else if ft.is_symlink() {
            e.kind = EntryKind::Symlink(std::fs::read_link(p)?.as_os_str().as_bytes().to_vec());
        } else if ft.is_fifo() || ft.is_block_device() || ft.is_char_device() {
            e.kind = EntryKind::Special(md.rdev());
        } else if ft.is_socket() {
            return Ok(None);
        } else {
            e.size = md.len();
            match inodes.get(&(md.dev(), md.ino())) {
                Some(&f) if f != i => {
                    e.kind = EntryKind::Hardlink(rel(&list[f].0));
                    ctl.advance(md.len())?;
                    return Ok(Some(e));
                }
                _ => {}
            }
            if let Some(old) = parent.get(&e.path) {
                if old.kind == EntryKind::File && old.size == e.size && old.mtime == e.mtime && old.ctime == e.ctime {
                    if let Some(c) = sink.adopt(&old.chunks) {
                        e.chunks = c;
                        ctl.advance(md.len())?;
                        return Ok(Some(e));
                    }
                }
            }
            // Tells a bad source file (skip it) from a failing vault (abort).
            let mut source_error = true;
            let read = (|| -> Result<()> {
                let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p)?;
                e.size = 0;
                for c in fastcdc::v2020::StreamCDC::new(f, 256 * 1024, 1024 * 1024, 4 * 1024 * 1024) {
                    let c = c.map_err(std::io::Error::from)?;
                    e.size += c.data.len() as u64;
                    source_error = false;
                    e.chunks.push(sink.put(&c.data)?);
                    ctl.advance(c.data.len() as u64)?;
                    source_error = true;
                }
                Ok(())
            })();
            if let Err(err) = read {
                ctl.check()?;
                if !source_error {
                    return Err(err);
                }
                ctl.warn(format!("skipped {}: {err:#}", p.display()));
                lost.fetch_add(1, SeqCst);
                return Ok(None);
            }
        }
        Ok(Some(e))
    });
    let entries: Vec<Entry> = match res {
        Ok(v) => v.into_iter().flatten().collect(),
        Err(e) => {
            sink.abandon();
            return Err(e);
        }
    };
    // A skipped file may have been the target of hard links.
    let have: HashSet<&[u8]> = entries.iter().map(|e| &e.path[..]).collect();
    let orphan = entries.iter().filter(|e| matches!(&e.kind, EntryKind::Hardlink(t) if !have.contains(&t[..]))).count();
    skipped += lost.load(SeqCst) + orphan as u64;
    if !entries.iter().any(|e| e.kind != EntryKind::Dir) {
        ctl.warn("This version contains no files. Check the selected folders and exclusions");
    }
    if skipped > 0 {
        ctl.warn(format!("{skipped} item(s) could not be backed up"));
    }
    sum.items = entries.len() as u64;
    sum.data_size = entries.iter().filter(|e| e.kind == EntryKind::File).map(|e| e.size).sum();
    sum.seconds = started.elapsed().as_secs();
    let copy = if only.is_some() { entries.clone() } else { vec![] };
    sink.commit(&mut sum, Body::Files { roots: names, entries })?;
    ctl.finish();
    Ok((sum, copy))
}

#[derive(Serialize)]
pub struct Listed {
    pub name: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
}
/// Direct children of a folder inside a file backup.
pub fn list(repo: &Arc<Repo>, id: &str, dir: &str) -> Result<Vec<Listed>> {
    let (_, m) = repo.load(id)?;
    let Body::Files { entries, .. } = m.body else { bail!("this is a disk image; use 'mount' to browse it") };
    let base = dir.trim_matches('/').as_bytes();
    let mut out: HashMap<Vec<u8>, Listed> = HashMap::new();
    for e in &entries {
        let rest = if base.is_empty() {
            &e.path[..]
        } else {
            match e.path.strip_prefix(base).and_then(|r| r.strip_prefix(b"/")) {
                Some(r) => r,
                None => continue,
            }
        };
        if rest.is_empty() {
            continue;
        }
        let name = rest.split(|b| *b == b'/').next().unwrap();
        let leaf = name.len() == rest.len();
        let full = &e.path[..e.path.len() - rest.len() + name.len()];
        let l = out.entry(name.to_vec()).or_insert_with(|| Listed {
            name: String::from_utf8_lossy(name).into(),
            path: format!("/{}", String::from_utf8_lossy(full)),
            dir: true, size: 0, mtime: 0,
        });
        if leaf {
            l.dir = e.kind == EntryKind::Dir;
            l.size = e.size;
            l.mtime = e.mtime.0;
        }
    }
    let mut v: Vec<_> = out.into_values().collect();
    v.sort_by(|a, b| b.dir.cmp(&a.dir).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(v)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overwrite {
    Always,
    IfNewer,
    Never,
}

#[derive(Default, Debug, Serialize)]
pub struct RestoreReport {
    pub files: u64,
    pub bytes: u64,
    pub skipped: u64,
}

/// Restores everything, or only what lies below `select`. Without `to`, files return to their origin.
pub fn restore_files(repo: &Arc<Repo>, id: &str, to: Option<&Path>, select: &[String], over: Overwrite, ctl: &Ctl) -> Result<RestoreReport> {
    let _l = repo.lock_read()?;
    let (_, m) = repo.load(id)?;
    let Body::Files { entries, .. } = m.body else { bail!("this is a disk image; restore it as a disk or mount it") };
    let sel: Vec<&[u8]> = select.iter().map(|s| s.trim_matches('/').as_bytes()).collect();
    let picked = |p: &[u8]| {
        sel.is_empty() || sel.iter().any(|s| s.is_empty() || p == *s || p.strip_prefix(*s).is_some_and(|r| r.starts_with(b"/")))
    };
    let base = to.unwrap_or(Path::new("/"));
    std::fs::create_dir_all(base)?;
    let place = |e: &[u8]| -> Result<PathBuf> {
        let p = path_of(e);
        if !p.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("unsafe path in backup: {}", p.display());
        }
        Ok(base.join(p))
    };
    let by_path: HashMap<&[u8], &Entry> = entries.iter().map(|e| (&e.path[..], e)).collect();
    let chosen: Vec<&Entry> = entries.iter().filter(|e| picked(&e.path)).collect();
    if chosen.is_empty() {
        bail!("nothing in this version matches the selection");
    }
    let reader = Reader::new(repo.clone(), m.packs);
    ctl.begin("Restoring files", chosen.iter().filter(|e| e.kind == EntryKind::File).map(|e| e.size).sum());
    let (files, bytes, skipped) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    // Missing parents first, so that they get their stored attributes at the end.
    let made = Mutex::new(HashSet::new());
    let parents = |p: &Path| -> Result<()> {
        let mut miss = Vec::new();
        let mut c = p.parent();
        while let Some(d) = c {
            if d.exists() {
                break;
            }
            miss.push(d.to_path_buf());
            c = d.parent();
        }
        for d in miss.into_iter().rev() {
            match std::fs::create_dir(&d) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e).context(d.display().to_string()),
                _ => {
                    made.lock().unwrap().insert(d);
                }
            }
        }
        Ok(())
    };
    for e in chosen.iter().filter(|e| e.kind == EntryKind::Dir) {
        let p = place(&e.path)?;
        parents(&p)?;
        if !p.is_dir() {
            std::fs::create_dir(&p).with_context(|| format!("creating {}", p.display()))?;
        }
        made.lock().unwrap().insert(p);
    }
    let blocked = |p: &Path, e: &Entry| match std::fs::symlink_metadata(p) {
        Err(_) => false,
        Ok(m) => match over {
            Overwrite::Always => m.is_dir(),
            Overwrite::IfNewer => m.is_dir() || (m.mtime(), m.mtime_nsec()) >= e.mtime,
            Overwrite::Never => true,
        },
    };
    let write = |e: &Entry, content: &Entry| -> Result<()> {
        let p = place(&e.path)?;
        if blocked(&p, e) {
            skipped.fetch_add(1, SeqCst);
            return ctl.advance(content.size);
        }
        parents(&p)?;
        let tmp = p.with_file_name(format!(".sectora-{}", hex::encode(rand::random::<[u8; 6]>())));
        let r = (|| -> Result<()> {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            for c in &content.chunks {
                let d = reader.read(c)?;
                if d.iter().all(|b| *b == 0) {
                    f.seek(SeekFrom::Current(d.len() as i64))?; // keep sparse files sparse
                } else {
                    f.write_all(&d)?;
                }
                ctl.advance(d.len() as u64)?;
            }
            f.set_len(content.size)?;
            drop(f);
            attributes(&tmp, content, ctl)?;
            std::fs::rename(&tmp, &p)?;
            Ok(())
        })();
        if r.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        files.fetch_add(1, SeqCst);
        bytes.fetch_add(content.size, SeqCst);
        r.with_context(|| format!("restoring {}", p.display()))
    };
    par_map(chosen.len(), |i| if chosen[i].kind == EntryKind::File { write(chosen[i], chosen[i]) } else { Ok(()) })?;
    for e in &chosen {
        let p = place(&e.path)?;
        match &e.kind {
            EntryKind::Hardlink(t) => {
                let Some(orig) = by_path.get(&t[..]) else {
                    ctl.warn(format!("{}: its content was not backed up", p.display()));
                    continue;
                };
                if !picked(t) {
                    write(e, orig)?; // the other name is not restored, so give this one the data
                } else if blocked(&p, e) {
                    skipped.fetch_add(1, SeqCst);
                } else {
                    parents(&p)?;
                    let _ = std::fs::remove_file(&p);
                    std::fs::hard_link(place(t)?, &p).with_context(|| format!("linking {}", p.display()))?;
                    files.fetch_add(1, SeqCst);
                }
            }
            EntryKind::Symlink(_) | EntryKind::Special(_) => {
                if blocked(&p, e) {
                    skipped.fetch_add(1, SeqCst);
                    continue;
                }
                parents(&p)?;
                let _ = std::fs::remove_file(&p);
                if let EntryKind::Symlink(t) = &e.kind {
                    std::os::unix::fs::symlink(path_of(t), &p)?;
                } else if let EntryKind::Special(dev) = &e.kind {
                    let c = std::ffi::CString::new(p.as_os_str().as_bytes())?;
                    if unsafe { libc::mknod(c.as_ptr(), e.mode, *dev as libc::dev_t) } != 0 {
                        ctl.warn(format!("cannot create special file {}", p.display()));
                        continue;
                    }
                }
                attributes(&p, e, ctl)?;
                files.fetch_add(1, SeqCst);
            }
            _ => {}
        }
    }
    let mut dirs: Vec<_> = made.into_inner().unwrap().into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
    for d in dirs {
        if let Some(e) = d.strip_prefix(base).ok().and_then(|r| by_path.get(r.as_os_str().as_bytes())) {
            attributes(&d, e, ctl)?;
        }
    }
    ctl.finish();
    Ok(RestoreReport { files: files.into_inner(), bytes: bytes.into_inner(), skipped: skipped.into_inner() })
}

fn attributes(p: &Path, e: &Entry, ctl: &Ctl) -> Result<()> {
    let c = std::ffi::CString::new(p.as_os_str().as_bytes())?;
    let link = matches!(e.kind, EntryKind::Symlink(_));
    if is_root() {
        if unsafe { libc::lchown(c.as_ptr(), e.uid, e.gid) } != 0 {
            ctl.warn(format!("cannot set the owner of {}", p.display()));
        }
    }
    for (n, v) in &e.xattrs {
        let _ = xattr::set(p, OsStr::from_bytes(n), v); // not every filesystem supports every attribute
    }
    if !link {
        let mode = if is_root() { e.mode & 0o7777 } else { e.mode & 0o777 };
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?;
    }
    let t = libc::timespec { tv_sec: e.mtime.0, tv_nsec: e.mtime.1 };
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    Ok(())
}

/// Moves old, large files into the vault: store, verify, and only then delete the originals.
pub fn archive(repo: Arc<Repo>, root: &Path, min_age_days: u32, min_size: u64, level: i32, dry: bool, ctl: &Ctl) -> Result<(Vec<String>, Option<Summary>)> {
    let root = root.canonicalize()?;
    let vault = repo.root.canonicalize()?;
    let limit = chrono::Utc::now().timestamp() - min_age_days as i64 * 86400;
    let mut pick = Vec::new();
    for e in walkdir::WalkDir::new(&root).same_file_system(true).into_iter().filter_entry(|e| e.path() != vault) {
        let e = e?;
        let m = e.metadata()?;
        if m.is_file() && m.nlink() == 1 && m.len() >= min_size && m.mtime() <= limit {
            pick.push(e.into_path());
        }
    }
    let names: Vec<String> = pick.iter().map(|p| p.display().to_string()).collect();
    if dry || pick.is_empty() {
        return Ok((names, None));
    }
    let o = FileOptions { mode: Mode::Full, level, exclude: vec![], one_file_system: true };
    let key = format!("archive:{}", root.display());
    let (sum, stored) = store(repo.clone(), &[root], key, Some(&pick), &o, ctl)?;
    repo.set_note(&sum.id, |n| {
        n.pinned = true;
        n.comment = "Archive".into();
    })?;
    if !repo.verify(std::slice::from_ref(&sum.id), false, ctl)?.damaged.is_empty() {
        bail!("the archive did not verify; no file was removed");
    }
    for e in stored {
        let p = Path::new("/").join(path_of(&e.path));
        let m = std::fs::symlink_metadata(&p)?;
        // Only remove what is exactly the file that was stored.
        if m.len() == e.size && (m.mtime(), m.mtime_nsec()) == e.mtime && (m.ctime(), m.ctime_nsec()) == e.ctime {
            std::fs::remove_file(&p)?;
        } else {
            ctl.warn(format!("{} changed meanwhile and was kept", p.display()));
        }
    }
    Ok((names, Some(sum)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    fn opts(mode: Mode) -> FileOptions {
        FileOptions { mode, level: 3, exclude: vec!["*.tmp".into(), "**/skip/**".into()], one_file_system: false }
    }
    #[test]
    fn roundtrip_incremental_exclude_select_archive() {
        let t = tempfile::tempdir().unwrap();
        let (src, ctl) = (t.path().canonicalize().unwrap().join("src"), Ctl::silent());
        fs::create_dir_all(src.join("a/skip")).unwrap();
        fs::write(src.join("a/one.txt"), "one").unwrap();
        fs::write(src.join("a/x.tmp"), "no").unwrap();
        fs::write(src.join("a/skip/y"), "no").unwrap();
        fs::write(src.join("empty"), "").unwrap();
        let mut big = vec![0u8; 3_000_000];
        blake3::Hasher::new().finalize_xof().fill(&mut big[1_000_000..]);
        fs::write(src.join("big"), &big).unwrap();
        fs::hard_link(src.join("big"), src.join("big2")).unwrap();
        std::os::unix::fs::symlink("a/one.txt", src.join("ln")).unwrap();
        fs::set_permissions(src.join("a/one.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        let r = Arc::new(Repo::init(&t.path().join("v"), &InitOptions::default()).unwrap());
        let s1 = backup_files(r.clone(), &[src.clone()], &opts(Mode::Incremental), &ctl).unwrap();
        let own = FileOptions { exclude: vec![format!("{}/**", t.path().canonicalize().unwrap().display())], ..opts(Mode::Full) };
        let r0 = Arc::new(Repo::init(&t.path().join("v0"), &InitOptions::default()).unwrap());
        assert!(backup_files(r0, &[src.clone()], &own, &ctl).unwrap().data_size > 3_000_000, "an explicit root beats exclusions");
        fs::write(src.join("a/one.txt"), "ONE!").unwrap();
        let s2 = backup_files(r.clone(), &[src.clone()], &opts(Mode::Incremental), &ctl).unwrap();
        assert!(s2.stored_size < 1000 && s1.stored_size > 2_000_000);

        let out = t.path().join("out");
        let rep = restore_files(&r, &s1.id, Some(&out), &[], Overwrite::Never, &ctl).unwrap();
        assert_eq!(rep.skipped, 0);
        let o = out.join(src.strip_prefix("/").unwrap());
        assert_eq!(fs::read(o.join("a/one.txt")).unwrap(), b"one");
        assert_eq!(fs::metadata(o.join("a/one.txt")).unwrap().mode() & 0o777, 0o640);
        assert_eq!(fs::read(o.join("big")).unwrap(), big);
        assert_eq!(fs::metadata(o.join("big")).unwrap().ino(), fs::metadata(o.join("big2")).unwrap().ino());
        assert_eq!(fs::read_link(o.join("ln")).unwrap(), Path::new("a/one.txt"));
        assert_eq!(fs::metadata(o.join("empty")).unwrap().len(), 0);
        assert!(!o.join("a/x.tmp").exists() && !o.join("a/skip/y").exists());
        restore_files(&r, &s2.id, Some(&out), &[], Overwrite::Never, &ctl).unwrap();
        assert_eq!(fs::read(o.join("a/one.txt")).unwrap(), b"one");
        restore_files(&r, &s2.id, Some(&out), &[], Overwrite::Always, &ctl).unwrap();
        assert_eq!(fs::read(o.join("a/one.txt")).unwrap(), b"ONE!");

        // Selecting only the second name of a hard link still yields its data.
        let out2 = t.path().join("out2");
        restore_files(&r, &s1.id, Some(&out2), &[src.join("big2").display().to_string()], Overwrite::Never, &ctl).unwrap();
        assert_eq!(fs::read(out2.join(src.strip_prefix("/").unwrap()).join("big2")).unwrap(), big);
        let l = list(&r, &s1.id, src.to_str().unwrap()).unwrap();
        assert_eq!(l.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["a", "big", "big2", "empty", "ln"]);

        let (n, s) = archive(r.clone(), &src, 0, 1, 3, false, &ctl).unwrap();
        assert_eq!(n.len(), 3); // one.txt, x.tmp and skip/y; hard links stay
        assert!(!src.join("a/one.txt").exists() && src.join("big").exists());
        restore_files(&r, &s.unwrap().id, None, &[], Overwrite::Never, &ctl).unwrap();
        assert_eq!(fs::read(src.join("a/one.txt")).unwrap(), b"ONE!");
    }
    #[test]
    fn hostile_paths_are_refused() {
        let t = tempfile::tempdir().unwrap();
        let r = Arc::new(Repo::init(&t.path().join("v"), &InitOptions::default()).unwrap());
        let mut s = Summary {
            id: "x".into(), kind: "files".into(), mode: Mode::Full, source: "".into(), source_key: "".into(), host: "".into(),
            time: chrono::Utc::now(), seconds: 0, data_size: 0, stored_size: 0, items: 1,
        };
        let e = Entry {
            path: b"../evil".to_vec(), kind: EntryKind::Dir, mode: 0o755, uid: 0, gid: 0, mtime: (0, 0), ctime: (0, 0), size: 0,
            xattrs: vec![], chunks: vec![],
        };
        Sink::new(r.clone(), 3).unwrap().commit(&mut s, Body::Files { roots: vec![], entries: vec![e] }).unwrap();
        assert!(restore_files(&r, "x", Some(&t.path().join("o")), &[], Overwrite::Always, &Ctl::silent()).is_err());
    }
}
