//! Ransomware watch: observes file writes through fanotify and stops processes
//! that turn documents into high-entropy data or touch decoy files.
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub struct GuardOptions {
    pub folders: Vec<PathBuf>,
    /// Suspicious files within `window` that trigger a reaction.
    pub threshold: u32,
    pub window: Duration,
    /// Suspend the process instead of only reporting it.
    pub stop: bool,
    /// Executables that are never stopped.
    pub allow: Vec<PathBuf>,
}

const DECOYS: [&str; 2] = [".!sectora-decoy.docx", "zz~sectora-decoy.jpg"];

/// Expected leading bytes by extension; an empty list means "plain text".
fn magic(ext: &str) -> Option<&'static [&'static [u8]]> {
    Some(match ext {
        "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "zip" | "epub" | "jar" => &[b"PK"],
        "pdf" => &[b"%PDF"],
        "jpg" | "jpeg" => &[b"\xFF\xD8"],
        "png" => &[b"\x89PNG"],
        "gif" => &[b"GIF8"],
        "doc" | "xls" | "ppt" => &[b"\xD0\xCF\x11\xE0"],
        "mp3" => &[b"ID3", b"\xFF\xFB", b"\xFF\xF3", b"\xFF\xFA"],
        "sqlite" | "db" => &[b"SQLite"],
        "txt" | "csv" | "md" | "html" | "xml" | "json" | "rtf" | "c" | "py" | "rs" | "js" => &[],
        _ => return None,
    })
}

pub fn entropy(b: &[u8]) -> f64 {
    if b.is_empty() {
        return 0.0;
    }
    let mut n = [0u32; 256];
    b.iter().for_each(|x| n[*x as usize] += 1);
    let t = b.len() as f64;
    n.iter().filter(|c| **c > 0).map(|c| *c as f64 / t).map(|p| -p * p.log2()).sum()
}

/// Whether contents look encrypted although the name promises a known format
/// ("a.docx", or "a.docx.locked").
pub fn suspicious(path: &Path, head: &[u8]) -> bool {
    if head.len() < 512 {
        return false;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut ext = name.rsplit('.');
    let (last, prev) = (ext.next().unwrap_or(""), ext.next().unwrap_or(""));
    // Small samples cannot reach 8 bits per byte.
    let high = entropy(head) > if head.len() >= 4096 { 7.8 } else { 7.2 };
    let compressed = ["gz", "zst", "xz", "bz2", "7z", "br", "lz4", "gpg", "age", "enc", "part", "tmp", "crdownload"];
    match magic(last) {
        Some(m) => high && !m.iter().any(|m| head.starts_with(m)),
        None => high && magic(prev).is_some() && !compressed.contains(&last),
    }
}

/// Blocks until cancelled. `alert` receives a description of each incident.
pub fn watch(o: &GuardOptions, ctl: &Ctl, alert: impl Fn(&str)) -> Result<()> {
    if !is_root() {
        bail!("ransomware protection needs administrator rights");
    }
    let folders = o.folders.iter().map(|f| f.canonicalize().with_context(|| f.display().to_string())).collect::<Result<Vec<_>>>()?;
    if folders.is_empty() {
        bail!("no folder to protect");
    }
    let fd = unsafe {
        libc::fanotify_init(libc::FAN_CLASS_NOTIF | libc::FAN_CLOEXEC | libc::FAN_NONBLOCK, (libc::O_RDONLY | libc::O_LARGEFILE | libc::O_CLOEXEC) as u32)
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("fanotify is not available");
    }
    let _close = unsafe { File::from_raw_fd(fd) };
    let mut decoys = Vec::new();
    for f in &folders {
        let c = std::ffi::CString::new(f.to_string_lossy().as_bytes())?;
        if unsafe { libc::fanotify_mark(fd, libc::FAN_MARK_ADD | libc::FAN_MARK_MOUNT, libc::FAN_CLOSE_WRITE, libc::AT_FDCWD, c.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("watching {}", f.display()));
        }
        for d in DECOYS {
            let p = f.join(d);
            if !p.exists() {
                std::fs::write(&p, "Sectora decoy file. Changing it triggers ransomware protection.\n")?;
                if let Ok(m) = std::fs::metadata(f) {
                    use std::os::unix::fs::MetadataExt;
                    let _ = std::os::unix::fs::chown(&p, Some(m.uid()), Some(m.gid()));
                }
            }
            decoys.push(p);
        }
    }
    ctl.info(format!("Protecting {}", folders.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")));
    let me = std::process::id() as i32;
    let mut score: HashMap<i32, (u32, Instant)> = HashMap::new();
    let mut buf = vec![0u8; 64 * 1024];
    let meta = std::mem::size_of::<libc::fanotify_event_metadata>();
    while !ctl.cancelled() {
        let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, 300) } <= 0 {
            continue;
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        let mut at = 0usize;
        while n > 0 && at + meta <= n as usize {
            let ev: libc::fanotify_event_metadata = unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast()) };
            at += (ev.event_len as usize).max(meta);
            if ev.fd < 0 {
                if ev.mask & libc::FAN_Q_OVERFLOW != 0 {
                    ctl.warn("too many file events; some were not inspected");
                }
                continue;
            }
            let f = unsafe { File::from_raw_fd(ev.fd) };
            let Ok(path) = std::fs::read_link(format!("/proc/self/fd/{}", ev.fd)) else { continue };
            if ev.pid == me || !folders.iter().any(|d| path.starts_with(d)) {
                continue;
            }
            let decoy = decoys.contains(&path);
            let mut head = vec![0u8; 8192];
            let got = f.read_at(&mut head, 0).unwrap_or(0);
            if !decoy && !suspicious(&path, &head[..got]) {
                continue;
            }
            let s = score.entry(ev.pid).or_insert((0, Instant::now()));
            if s.1.elapsed() > o.window {
                *s = (0, Instant::now());
            }
            s.0 += if decoy { o.threshold } else { 1 };
            if s.0 < o.threshold {
                continue;
            }
            score.remove(&ev.pid);
            let exe = std::fs::read_link(format!("/proc/{}/exe", ev.pid)).unwrap_or_default();
            if ev.pid <= 1 || o.allow.contains(&exe) {
                continue;
            }
            let stopped = o.stop && unsafe { libc::kill(ev.pid, libc::SIGSTOP) } == 0;
            alert(&format!(
                "{} (process {}) is behaving like ransomware; last file: {}. {}",
                exe.display(),
                ev.pid,
                path.display(),
                if stopped {
                    format!("It was suspended. Resume with 'kill -CONT {0}' or end it with 'kill -KILL {0}'.", ev.pid)
                } else {
                    "It was not stopped.".into()
                }
            ));
        }
        score.retain(|_, s| s.1.elapsed() < o.window);
    }
    for d in decoys {
        let _ = std::fs::remove_file(d);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detection() {
        let mut r = vec![0u8; 8192];
        blake3::Hasher::new().finalize_xof().fill(&mut r);
        let p = Path::new;
        assert!(suspicious(p("/a/x.docx"), &r) && suspicious(p("/a/x.txt.locked"), &r));
        assert!(!suspicious(p("/a/x.txt.gz"), &r) && !suspicious(p("/a/x.bin"), &r));
        let mut z = r.clone();
        z[..2].copy_from_slice(b"PK");
        assert!(!suspicious(p("/a/x.docx"), &z));
        assert!(!suspicious(p("/a/x.txt"), "hello world ".repeat(800).as_bytes()));
        assert!(!suspicious(p("/a/x.txt"), b"short"));
    }
}
