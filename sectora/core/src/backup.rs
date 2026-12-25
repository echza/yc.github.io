//! Disk and partition imaging.
use crate::blockio::{Dev, ReadAt, Slice, Source};
use crate::device;
use crate::fsmap::{self, UsedMap};
use crate::layout::{fsname, DiskLayout, Part};
use crate::live::Frozen;
use crate::repo::*;
use crate::util::*;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Live {
    /// Copy while running, then freeze briefly and pick up what changed.
    Hot,
    /// Refuse mounted filesystems.
    Refuse,
    /// Copy without any consistency guarantee.
    Unsafe,
}

#[derive(Clone, Debug)]
pub struct DiskOptions {
    pub partitions: Option<Vec<u32>>,
    pub mode: Mode,
    pub level: i32,
    /// Copy every sector, including free space.
    pub sector_by_sector: bool,
    pub ignore_bad_sectors: bool,
    pub live: Live,
    pub freeze_timeout: i32,
}
impl Default for DiskOptions {
    fn default() -> Self {
        DiskOptions {
            partitions: None, mode: Mode::Incremental, level: 3, sector_by_sector: false,
            ignore_bad_sectors: false, live: Live::Hot, freeze_timeout: 900,
        }
    }
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string()
}

/// Reads a range, optionally replacing unreadable sectors with zeros.
fn read_tolerant(src: &dyn ReadAt, buf: &mut [u8], off: u64, tolerate: bool, ctl: &Ctl) -> Result<()> {
    let Err(e) = src.read_at(buf, off) else { return Ok(()) };
    if !tolerate {
        return Err(e.context("read error (enable 'ignore bad sectors' to continue past damaged areas)"));
    }
    let mut bad = 0;
    for (i, s) in buf.chunks_mut(512).enumerate() {
        if src.read_at(s, off + i as u64 * 512).is_err() {
            s.fill(0);
            bad += 1;
        }
    }
    ctl.warn(format!("{bad} unreadable sector(s) near offset {off} were replaced with zeros"));
    Ok(())
}

/// Copies one address range into the vault, chunk by chunk.
fn image(src: &dyn ReadAt, used: Option<&UsedMap>, sink: &Sink, tolerate: bool, ctl: &Ctl) -> Result<Vec<Chunk>> {
    let cs = sink.repo.chunk_size();
    let size = src.size();
    par_map(size.div_ceil(cs) as usize, |i| {
        let off = i as u64 * cs;
        let len = cs.min(size - off);
        if used.is_some_and(|u| !u.any(off, len)) {
            return Ok(Chunk::Unused);
        }
        let mut b = vec![0; len as usize];
        read_tolerant(src, &mut b, off, tolerate, ctl)?;
        if let Some(u) = used {
            u.mask(&mut b, off);
        }
        let c = if b.iter().all(|x| *x == 0) { Chunk::Zero } else { Chunk::Data(sink.put(&b)?) };
        ctl.advance(len)?;
        Ok(c)
    })
}

/// Allocation map of a partition, or None if it has to be copied whole.
pub fn map_for(src: &dyn ReadAt, node: Option<&Path>, fs: &str, priming: bool, ctl: &Ctl) -> Option<UsedMap> {
    let clean = fs == "xfs"
        && node.is_some_and(|n| {
            run_ok("xfs_logprint", &["-t", &n.to_string_lossy()], &[]).is_ok_and(|o| o.contains("<CLEAN>"))
        });
    match fsmap::used_map(src, fs, priming, clean) {
        Ok(m) => Some(m),
        Err(e) => {
            if !priming {
                ctl.info(format!("Copying all sectors of the {} volume: {e:#}", fsname(fs)));
            }
            None
        }
    }
}

/// Runs `f` with a node covering the partition, using a loop device for image files.
fn with_node<T>(disk: &Path, p: &Part, f: impl FnOnce(Option<&Path>) -> T) -> T {
    if p.fs != "xfs" {
        return f(None);
    }
    if device::is_block(disk) {
        let n = device::part_path(disk, p.number);
        if n.exists() {
            return f(Some(&n));
        }
    }
    match device::Loop::new(disk, p.start, p.size) {
        Ok(l) => f(Some(&l.0)),
        Err(_) => f(None),
    }
}

fn mounts_for(disk: &Path, p: &Part) -> Result<Vec<String>> {
    if !device::is_block(disk) {
        return Ok(vec![]);
    }
    let n = device::part_path(disk, p.number);
    if n.exists() { device::mounts_of(&n) } else { Ok(vec![]) }
}

fn read_only(mount: &str) -> bool {
    std::fs::read_to_string("/proc/self/mounts").unwrap_or_default().lines().any(|l| {
        let f: Vec<_> = l.split(' ').collect();
        f.len() > 3 && f[1].replace("\\040", " ") == mount && f[3].split(',').any(|o| o == "ro")
    })
}

pub fn source_key(layout: &DiskLayout, path: &Path, parts: Option<&[u32]>) -> String {
    let base = if layout.id.is_empty() {
        device::stable_path(path).to_string_lossy().into_owned()
    } else {
        layout.id.clone()
    };
    match parts {
        Some(p) => format!("disk:{base}:{}", p.iter().map(|n| n.to_string()).collect::<Vec<_>>().join("+")),
        None => format!("disk:{base}"),
    }
}

pub fn backup_disk(repo: Arc<Repo>, path: &Path, o: &DiskOptions, ctl: &Ctl) -> Result<Summary> {
    let _lock = repo.lock_write()?;
    let started = Instant::now();
    let path = path.canonicalize().with_context(|| format!("{} not found", path.display()))?;
    let mut layout = DiskLayout::read(&path)?;
    let mut wanted = o.partitions.clone();
    if let Some(w) = &mut wanted {
        w.sort();
        w.dedup();
        for n in w.iter() {
            layout.part(*n)?;
        }
    }
    let dev = Arc::new(Dev::open(&path, false)?);
    let src: Source = dev.clone();
    let title = match &wanted {
        Some(w) => format!("{} (partitions {})", path.display(), w.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")),
        None => path.display().to_string(),
    };
    let mut sum = Summary {
        id: Repo::new_id(),
        kind: "disk".into(),
        mode: o.mode,
        source: title,
        source_key: source_key(&layout, &path, wanted.as_deref()),
        host: hostname(),
        time: chrono::Utc::now(),
        seconds: 0,
        data_size: 0,
        stored_size: 0,
        items: 0,
    };
    let sink = Sink::for_backup(repo.clone(), o.level, &sum, ctl)?;
    let res = (|| -> Result<Vec<Stream>> {
        let mut streams = Vec::new();
        if o.sector_by_sector && wanted.is_none() {
            for p in &layout.parts {
                if o.live == Live::Refuse && !mounts_for(&path, p)?.is_empty() {
                    bail!("the disk is in use");
                }
            }
            if layout.parts.iter().any(|p| mounts_for(&path, p).is_ok_and(|m| m.iter().any(|m| !read_only(m)))) {
                ctl.warn("The disk is in use: a sector-by-sector image of a running system is not consistent");
            }
            ctl.begin("Imaging all sectors", dev.size());
            let chunks = image(&*dev, None, &sink, o.ignore_bad_sectors, ctl)?;
            return Ok(vec![Stream { role: Role::Whole, size: dev.size(), chunks }]);
        }
        let head = layout.head_size();
        if head > 0 {
            let s = Slice { inner: src.clone(), off: 0, len: head };
            streams.push(Stream { role: Role::Head, size: head, chunks: image(&s, None, &sink, o.ignore_bad_sectors, ctl)? });
        }
        for i in 0..layout.parts.len() {
            let p = layout.parts[i].clone();
            if p.is_extended() || wanted.as_ref().is_some_and(|w| !w.contains(&p.number)) {
                continue;
            }
            let name = if p.label.is_empty() { p.name.clone() } else { p.label.clone() };
            let what = format!("partition {} {}", p.number, if name.is_empty() { format!("({})", fsname(&p.fs)) } else { format!("“{name}” ({})", p.fs) });
            let slice = Slice { inner: src.clone(), off: p.start, len: p.size };
            let mounts: Vec<String> = mounts_for(&path, &p)?.into_iter().filter(|m| m.starts_with('/')).collect();
            let rw = mounts.iter().any(|m| !read_only(m));
            // One complete pass; `priming` only fills the vault, the final pass decides.
            let pass = |priming: bool| -> Result<(Vec<Chunk>, u64)> {
                dev.drop_cache();
                let used = if o.sector_by_sector { None } else { with_node(&path, &p, |n| map_for(&slice, n, &p.fs, priming, ctl)) };
                let bytes = used.as_ref().map_or(p.size, |u| u.used_bytes());
                let cs = repo.chunk_size();
                let total = used.as_ref().map_or(p.size, |u| {
                    (0..p.size.div_ceil(cs)).filter(|i| u.any(i * cs, cs.min(p.size - i * cs))).count() as u64 * cs
                });
                ctl.begin(&format!("{} {what}", if priming { "Pre-copying" } else { "Imaging" }), total);
                Ok((image(&slice, used.as_ref(), &sink, o.ignore_bad_sectors, ctl)?, bytes))
            };
            let (chunks, used) = if rw && p.fs != "swap" {
                match o.live {
                    Live::Refuse => bail!("{what} is mounted at {}", mounts.join(", ")),
                    Live::Unsafe => {
                        ctl.warn(format!("{what} is in use and is copied without a consistency guarantee"));
                        pass(false)?
                    }
                    Live::Hot => {
                        for m in &mounts {
                            if std::fs::metadata(m)?.dev() == std::fs::metadata(&repo.root)?.dev() {
                                bail!("the vault is on {what}, which is part of this backup; choose another drive");
                            }
                        }
                        pass(true)?;
                        ctl.info(format!("Freezing {} for a consistent image", mounts.join(", ")));
                        let mut held = Vec::new();
                        let mut devs = Vec::new();
                        for m in &mounts {
                            // Bind mounts and subvolumes share one filesystem.
                            let id = std::fs::read_to_string("/proc/self/mountinfo")?
                                .lines()
                                .find_map(|l| {
                                    let f: Vec<_> = l.split(' ').collect();
                                    (f.len() > 4 && f[4].replace("\\040", " ") == *m).then(|| l.rsplit(' ').nth(1).unwrap_or("").to_string())
                                })
                                .unwrap_or_default();
                            if devs.contains(&id) {
                                continue;
                            }
                            devs.push(id);
                            match Frozen::new(Path::new(m), o.freeze_timeout)? {
                                Some(f) => held.push(f),
                                None => ctl.warn(format!("{m} cannot be frozen; it was flushed instead")),
                            }
                        }
                        let r = pass(false);
                        let mut thawed = Ok(());
                        for f in held {
                            thawed = thawed.and(f.thaw());
                        }
                        let r = r?;
                        thawed?;
                        ctl.info("Filesystem released");
                        r
                    }
                }
            } else {
                pass(false)?
            };
            layout.parts[i].used = used;
            sum.data_size += used;
            sum.items += 1;
            streams.push(Stream { role: Role::Partition(p.number), size: p.size, chunks });
        }
        if streams.iter().all(|s| s.role == Role::Head) {
            bail!("nothing to back up: the disk has no partitions");
        }
        Ok(streams)
    })();
    let streams = match res {
        Ok(s) => s,
        Err(e) => {
            sink.abandon();
            return Err(e);
        }
    };
    if o.sector_by_sector && wanted.is_none() {
        sum.data_size = dev.size();
        sum.items = 1;
        for p in &mut layout.parts {
            p.used = p.size;
        }
    }
    sum.seconds = started.elapsed().as_secs();
    sink.commit(&mut sum, Body::Disk { layout, streams })?;
    ctl.finish();
    Ok(sum)
}

/// A temporary mount point below the runtime directory.
pub fn mountpoint(tag: &str) -> Result<(Scratch, PathBuf)> {
    let s = Scratch::new(tag)?;
    let m = s.0.join("m");
    std::fs::create_dir(&m)?;
    Ok((s, m))
}
