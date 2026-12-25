//! Lists block devices from sysfs and answers "is this folder on that disk?".

use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub path: PathBuf,
    pub model: String,
    pub size: u64,
    pub removable: bool,
    pub rotational: bool,
    /// Deleted data is likely erased by the drive itself.
    pub trim: bool,
    pub fs: String,
    pub label: String,
    pub mount: Option<PathBuf>,
    pub partitions: Vec<Device>,
}

fn attr(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_default().trim().to_string()
}

fn unescape_udev(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'\\' && b.get(i + 1) == Some(&b'x'))
            .then(|| s.get(i + 2..i + 4).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        match hex {
            Some(x) => {
                out.push(x);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

/// (mount point, major:minor, source), longest mount point first.
fn mounts() -> Vec<(PathBuf, String, String)> {
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let clean = |s: &str| s.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
    let mut v: Vec<_> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let (dev, mp) = (f.nth(2)?, f.nth(1)?);
            let src = l.split_once(" - ")?.1.split(' ').nth(1)?;
            Some((PathBuf::from(clean(mp)), dev.to_string(), clean(src)))
        })
        .collect();
    v.sort_by_key(|m| std::cmp::Reverse(m.0.as_os_str().len()));
    v
}

fn read_one(dir: &Path, mounts: &[(PathBuf, String, String)]) -> Device {
    let name = dir.file_name().unwrap_or_default().to_string_lossy().replace('!', "/");
    let dev = attr(dir, "dev");
    let udev: HashMap<String, String> = fs::read_to_string(format!("/run/udev/data/b{dev}"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("E:")?.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let get = |k: &str| udev.get(k).map(|v| unescape_udev(v)).unwrap_or_default();
    let vendor = attr(dir, "device/vendor");
    let mut model = attr(dir, "device/model");
    if !vendor.is_empty() && !vendor.starts_with("ATA") && !vendor.starts_with("0x") {
        model = format!("{vendor} {model}").trim().to_string();
    }
    if model.is_empty() {
        // Memory cards, device mapper, loop devices
        model = [attr(dir, "device/name"), attr(dir, "dm/name"), attr(dir, "loop/backing_file")]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
    }
    Device {
        path: Path::new("/dev").join(name),
        model,
        size: attr(dir, "size").parse::<u64>().unwrap_or(0) * 512,
        removable: attr(dir, "removable") == "1" || get("ID_BUS") == "usb",
        rotational: attr(dir, "queue/rotational") == "1",
        trim: attr(dir, "queue/discard_max_bytes").parse::<u64>().is_ok_and(|v| v > 0),
        fs: get("ID_FS_TYPE"),
        label: get("ID_FS_LABEL_ENC"),
        mount: mounts.iter().find(|m| m.1 == dev && !dev.is_empty()).map(|m| m.0.clone()),
        partitions: Vec::new(),
    }
}

pub fn list() -> Vec<Device> {
    let mounts = mounts();
    let mut out = Vec::new();
    for e in fs::read_dir("/sys/block").into_iter().flatten().flatten() {
        let dir = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("ram") || name.starts_with("zram") {
            continue;
        }
        let mut d = read_one(&dir, &mounts);
        if d.size == 0 {
            continue;
        }
        for p in fs::read_dir(&dir).into_iter().flatten().flatten() {
            if p.path().join("partition").exists() {
                let mut p = read_one(&p.path(), &mounts);
                p.trim = d.trim;
                p.removable = d.removable;
                d.partitions.push(p);
            }
        }
        d.partitions.sort_by_key(|p| (p.path.as_os_str().len(), p.path.clone()));
        out.push(d);
    }
    out.sort_by_key(|d| (d.path.to_string_lossy().starts_with("/dev/loop"), d.path.clone()));
    out
}

/// Names of the physical disks below a block device (through partitions,
/// device mapper, LUKS and software RAID).
fn base_disks(sys: &Path, out: &mut Vec<String>, depth: u8) {
    let Ok(real) = fs::canonicalize(sys) else { return };
    if depth > 8 {
        return;
    }
    let slaves: Vec<_> = fs::read_dir(real.join("slaves")).into_iter().flatten().flatten().collect();
    if !slaves.is_empty() {
        slaves.iter().for_each(|s| base_disks(&s.path(), out, depth + 1));
        return;
    }
    let disk = if real.join("partition").exists() { real.parent().unwrap_or(&real) } else { &real };
    let name = disk.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if !out.contains(&name) {
        out.push(name);
    }
}

fn disks_of_device(dev: &Path) -> Vec<String> {
    let real = fs::canonicalize(dev).unwrap_or(dev.to_path_buf());
    let mut out = Vec::new();
    if let Ok(rel) = real.strip_prefix("/dev") {
        base_disks(&Path::new("/sys/class/block").join(rel.to_string_lossy().replace('/', "!")), &mut out, 0);
    }
    out
}

fn disks_of_folder(folder: &Path) -> Result<Vec<String>> {
    // The folder itself may not exist yet.
    let mut p = folder;
    let real = loop {
        match fs::canonicalize(if p.as_os_str().is_empty() { Path::new(".") } else { p }) {
            Ok(r) => break r,
            Err(e) => p = p.parent().ok_or(e)?,
        }
    };
    let mounts = mounts();
    let mut out = Vec::new();
    if let Some((_, dev, src)) = mounts.iter().find(|m| real.starts_with(&m.0)) {
        base_disks(&Path::new("/sys/dev/block").join(dev), &mut out, 0);
        // btrfs and overlay report anonymous device numbers.
        if out.is_empty() {
            out = disks_of_device(Path::new(src));
        }
    }
    Ok(out)
}

/// Whether writing to `folder` could overwrite data on the scanned device.
pub fn on_same_disk(source: &Path, folder: &Path) -> bool {
    let a = disks_of_device(source);
    !a.is_empty() && disks_of_folder(folder).is_ok_and(|b| b.iter().any(|x| a.contains(x)))
}

pub fn free_space(folder: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let mut p = folder;
    while !p.exists() {
        p = p.parent()?;
    }
    let p = if p.as_os_str().is_empty() { Path::new(".") } else { p };
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `s` a writable statvfs.
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}
