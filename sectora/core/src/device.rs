//! Block device inventory and safety checks.
use crate::util::*;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Node {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub size: u64,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub tran: Option<String>,
    pub fstype: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub mountpoints: Vec<Option<String>>,
    pub ro: bool,
    pub rm: bool,
    pub rota: bool,
    pub children: Vec<Node>,
}
#[derive(Deserialize)]
struct Blk {
    blockdevices: Vec<Node>,
}

impl Node {
    pub fn mounts(&self) -> Vec<String> {
        let mut v: Vec<String> = self.mountpoints.iter().flatten().cloned().collect();
        for c in &self.children {
            v.extend(c.mounts());
        }
        v
    }
    pub fn title(&self) -> String {
        let m = self.model.as_deref().map(str::trim).filter(|m| !m.is_empty()).unwrap_or("Disk");
        format!("{m} · {} · {}", human(self.size), self.path)
    }
    pub fn is_system(&self) -> bool {
        self.mounts().iter().any(|m| m == "/" || m == "/boot" || m == "/usr")
    }
}

fn lsblk(args: &[&str]) -> Result<Vec<Node>> {
    let cols = "PATH,TYPE,SIZE,MODEL,SERIAL,TRAN,FSTYPE,LABEL,UUID,MOUNTPOINTS,RO,RM,ROTA";
    let mut a = vec!["-J", "-b", "-o", cols];
    a.extend(args);
    Ok(serde_json::from_str::<Blk>(&run("lsblk", &a)?)?.blockdevices)
}

/// Physical disks; loop devices only when SECTORA_SHOW_LOOP is set.
pub fn disks() -> Result<Vec<Node>> {
    let loops = std::env::var_os("SECTORA_SHOW_LOOP").is_some();
    Ok(lsblk(&[])?
        .into_iter()
        .filter(|n| n.size > 0 && (matches!(n.kind.as_str(), "disk" | "raid1" | "raid0") || (loops && n.kind == "loop")))
        .filter(|n| !n.path.starts_with("/dev/zram") && !n.path.starts_with("/dev/ram"))
        .collect())
}

pub fn node(path: &Path) -> Result<Node> {
    // Partitions can come back as siblings instead of children; what matters is that none is missed.
    let mut all = lsblk(&[&path.to_string_lossy()])?.into_iter();
    let mut n = all.next().context("device not found")?;
    n.children.extend(all);
    Ok(n)
}

/// Mount points of a device and everything stacked on it (LUKS, LVM, partitions).
pub fn mounts_of(path: &Path) -> Result<Vec<String>> {
    if !is_block(path) {
        return Ok(vec![]);
    }
    let mut v = node(path)?.mounts();
    v.sort();
    v.dedup();
    Ok(v)
}

pub fn is_block(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
}

/// Device node of a partition on a disk ("/dev/sda" + 1, "/dev/nvme0n1" + 1).
pub fn part_path(disk: &Path, n: u32) -> PathBuf {
    let s = disk.to_string_lossy();
    if n == 0 {
        disk.into()
    } else if s.ends_with(|c: char| c.is_ascii_digit()) {
        format!("{s}p{n}").into()
    } else {
        format!("{s}{n}").into()
    }
}

/// A name for a device that survives reboots, if udev offers one.
pub fn stable_path(path: &Path) -> PathBuf {
    let Ok(want) = path.canonicalize() else { return path.into() };
    let mut best: Option<PathBuf> = None;
    for e in std::fs::read_dir("/dev/disk/by-id").into_iter().flatten().flatten() {
        if e.path().canonicalize().is_ok_and(|p| p == want) {
            let n = e.file_name().to_string_lossy().into_owned();
            let score = |p: &str| (p.starts_with("wwn") || p.starts_with("nvme-eui"), p.len());
            if best.as_ref().is_none_or(|b| score(&n) < score(&b.file_name().unwrap().to_string_lossy())) {
                best = Some(e.path());
            }
        }
    }
    best.unwrap_or_else(|| path.into())
}

/// Refuses to overwrite anything that is mounted, read-only, or that holds `keep`.
pub fn ensure_writable_target(path: &Path, keep: Option<&Path>) -> Result<()> {
    if !path.exists() {
        bail!("{} does not exist", path.display());
    }
    if !is_block(path) {
        if !path.is_file() {
            bail!("{} is neither a disk nor an image file", path.display());
        }
        return Ok(());
    }
    let n = node(path)?;
    if n.ro {
        bail!("{} is read-only", path.display());
    }
    let m = n.mounts();
    if !m.is_empty() {
        bail!("{} is in use ({}); unmount it first, or use the rescue disk to restore the running system", path.display(), m.join(", "));
    }
    if let Some(k) = keep {
        // Unmounted targets cannot hold the vault, except through stacked devices; compare device ids anyway.
        let dev = std::fs::metadata(k)?.dev();
        let t = std::fs::metadata(path)?.rdev();
        if dev == t {
            bail!("the target holds the backup itself");
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Health {
    pub passed: Option<bool>,
    pub temperature: Option<i64>,
    pub hours: Option<i64>,
    pub wear_percent: Option<i64>,
    pub reallocated: Option<i64>,
}
/// SMART summary through smartctl.
pub fn health(path: &Path) -> Result<Health> {
    // smartctl uses its exit code as a bit field; the JSON is valid regardless.
    let out = cmd("smartctl")?.args(["-j", "-a"]).arg(path).output()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).context("smartctl gave no usable output")?;
    let attr = |id: i64| {
        v["ata_smart_attributes"]["table"].as_array()?.iter().find(|a| a["id"] == id).and_then(|a| a["raw"]["value"].as_i64())
    };
    let h = Health {
        passed: v["smart_status"]["passed"].as_bool(),
        temperature: v["temperature"]["current"].as_i64(),
        hours: v["power_on_time"]["hours"].as_i64(),
        wear_percent: v["nvme_smart_health_information_log"]["percentage_used"].as_i64(),
        reallocated: attr(5),
    };
    if h.passed.is_none() {
        bail!("the drive does not report SMART data");
    }
    Ok(h)
}

/// A loop device covering part of a file or device; detached on drop.
pub struct Loop(pub PathBuf);
impl Loop {
    pub fn new(path: &Path, off: u64, len: u64) -> Result<Loop> {
        let (o, l) = (off.to_string(), len.to_string());
        let p = run("losetup", &["-f", "--show", "-o", &o, "--sizelimit", &l, &path.to_string_lossy()])?;
        Ok(Loop(p.trim().into()))
    }
    pub fn str(&self) -> &str {
        self.0.to_str().unwrap()
    }
}
impl Drop for Loop {
    fn drop(&mut self) {
        let _ = run("losetup", &["-d", self.str()]);
    }
}

/// A mounted filesystem; unmounted on drop.
pub struct Mounted(pub PathBuf);
impl Mounted {
    pub fn new(dev: &Path, at: &Path, opts: &str) -> Result<Mounted> {
        run("mount", &["-o", opts, &dev.to_string_lossy(), &at.to_string_lossy()])?;
        Ok(Mounted(at.into()))
    }
}
impl Drop for Mounted {
    fn drop(&mut self) {
        let p = self.0.to_string_lossy().into_owned();
        if run("umount", &[&p]).is_err() {
            std::thread::sleep(std::time::Duration::from_millis(300));
            if run("umount", &[&p]).is_err() {
                let _ = run("umount", &["-l", &p]);
            }
        }
    }
}
