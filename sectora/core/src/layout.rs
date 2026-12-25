//! Partition tables: reading, planning a new layout for a target, writing.
use crate::blockio::{Dev, ReadAt, Slice, Source};
use crate::fsmap;
use crate::util::*;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Part {
    pub number: u32,
    pub start: u64,
    pub size: u64,
    pub type_id: String,
    pub uuid: String,
    pub name: String,
    pub attrs: String,
    pub bootable: bool,
    pub fs: String,
    pub label: String,
    /// Bytes in use, as far as known.
    pub used: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DiskLayout {
    pub size: u64,
    pub sector: u64,
    /// "gpt", "dos" or "none" for a device without a table.
    pub table: String,
    pub id: String,
    pub parts: Vec<Part>,
}

#[derive(Deserialize)]
struct SfOuter {
    partitiontable: SfTable,
}
#[derive(Deserialize)]
struct SfTable {
    label: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    sectorsize: Option<u64>,
    #[serde(default)]
    partitions: Vec<SfPart>,
}
#[derive(Deserialize)]
struct SfPart {
    node: String,
    start: u64,
    size: u64,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    uuid: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    attrs: String,
    #[serde(default)]
    bootable: bool,
}

impl Part {
    pub fn is_extended(&self) -> bool {
        matches!(self.type_id.as_str(), "5" | "f" | "85")
    }
    /// Filesystems whose size can be changed around the copy.
    pub fn can_shrink(&self) -> bool {
        matches!(self.fs.as_str(), "ext2" | "ext3" | "ext4" | "ntfs" | "btrfs")
    }
    pub fn can_grow(&self) -> bool {
        self.can_shrink() || self.fs == "xfs"
    }
    /// Smallest size worth attempting.
    pub fn min_size(&self) -> u64 {
        let extra = if self.fs == "btrfs" { 256 * MIB } else { 24 * MIB };
        (self.used + self.used / 8 + extra).min(self.size)
    }
    pub fn end(&self) -> u64 {
        self.start + self.size
    }
}

impl DiskLayout {
    /// Reads the table of a device or image file and identifies the filesystems.
    pub fn read(path: &Path) -> Result<DiskLayout> {
        let dev = std::sync::Arc::new(Dev::open(path, false)?);
        if dev.size() == 0 {
            bail!("{} is empty", path.display());
        }
        let mut l = DiskLayout { size: dev.size(), sector: dev.sector_size(), table: "none".into(), ..Default::default() };
        let whole = fsmap::probe(&*dev);
        // A bare filesystem can look like it had a DOS table (FAT, NTFS boot code).
        let json = if whole.0.is_empty() { run("sfdisk", &["-J", &path.to_string_lossy()]).ok() } else { None };
        if let Some(t) = json.and_then(|j| serde_json::from_str::<SfOuter>(&j).ok()) {
            let t = t.partitiontable;
            if t.label == "gpt" || t.label == "dos" {
                l.table = t.label;
                l.id = t.id;
                let ss = t.sectorsize.unwrap_or(l.sector);
                l.sector = ss;
                for p in t.partitions {
                    let digits = p.node.len() - p.node.trim_end_matches(|c: char| c.is_ascii_digit()).len();
                    let number = p.node[p.node.len() - digits..].parse().context("odd partition name")?;
                    l.parts.push(Part {
                        number,
                        start: p.start * ss,
                        size: p.size * ss,
                        type_id: p.ty,
                        uuid: p.uuid,
                        name: p.name,
                        attrs: p.attrs,
                        bootable: p.bootable,
                        ..Default::default()
                    });
                }
                l.parts.sort_by_key(|p| p.start);
            }
        }
        if l.table == "none" {
            l.parts.push(Part { number: 0, size: l.size, fs: whole.0, label: whole.1, ..Default::default() });
        } else {
            let src: Source = dev;
            for p in l.parts.iter_mut().filter(|p| !p.is_extended()) {
                if p.end() > l.size {
                    bail!("partition {} reaches past the end of the disk", p.number);
                }
                let s = Slice { inner: src.clone(), off: p.start, len: p.size };
                (p.fs, p.label) = fsmap::probe(&s);
            }
        }
        Ok(l)
    }
    pub fn part(&self, n: u32) -> Result<&Part> {
        self.parts.iter().find(|p| p.number == n).with_context(|| format!("there is no partition {n}"))
    }
    pub fn head_size(&self) -> u64 {
        if self.table == "none" {
            return 0;
        }
        let first = self.parts.iter().map(|p| p.start).min().unwrap_or(MIB);
        first.min(2 * MIB).min(self.size)
    }

    fn script(&self) -> String {
        let mut s = format!("label: {}\n", self.table);
        if !self.id.is_empty() {
            s += &format!("label-id: {}\n", self.id);
        }
        s += "unit: sectors\n";
        if self.table == "gpt" {
            s += "first-lba: 34\n";
        }
        s.push('\n');
        for p in &self.parts {
            s += &format!("/dev/target{} : start={}, size={}, type={}", p.number, p.start / self.sector, p.size / self.sector, p.type_id);
            if self.table == "gpt" {
                if !p.uuid.is_empty() {
                    s += &format!(", uuid={}", p.uuid);
                }
                if !p.name.is_empty() {
                    s += &format!(", name=\"{}\"", p.name.replace('"', "\\x22"));
                }
                if !p.attrs.is_empty() {
                    s += &format!(", attrs=\"{}\"", p.attrs);
                }
            }
            if p.bootable {
                s += ", bootable";
            }
            s.push('\n');
        }
        s
    }
    /// Writes this table to a device or image file.
    pub fn write(&self, path: &Path) -> Result<()> {
        if self.table == "none" {
            return Ok(());
        }
        let mut c = cmd("sfdisk")?
            .args(["--no-reread", "--no-tell-kernel", "--force", "--wipe", "never", "--wipe-partitions", "never", "-q"])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        c.stdin.take().unwrap().write_all(self.script().as_bytes())?;
        let o = c.wait_with_output()?;
        if !o.status.success() {
            bail!("writing the partition table failed: {}", String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    /// Keep sizes; leave extra space unallocated.
    Keep,
    /// Give extra space to the last resizable partition.
    Last,
    /// Scale all resizable partitions.
    Proportional,
}

/// Computes where each partition goes on a target of `size` bytes.
pub fn plan(src: &DiskLayout, size: u64, fit: Fit, fixed: &HashMap<u32, u64>) -> Result<DiskLayout> {
    let mut out = src.clone();
    out.size = size;
    for n in fixed.keys() {
        src.part(*n)?;
    }
    if src.table == "none" {
        let p = &mut out.parts[0];
        if size < p.size && !p.can_shrink() {
            bail!("the target is smaller than the volume, and {} cannot be shrunk", fsname(&p.fs));
        }
        p.size = if fit == Fit::Keep || !p.can_grow() { p.size.min(size) } else { size };
        return Ok(out);
    }
    let gpt = src.table == "gpt";
    let tail = if gpt { 33 * src.sector.max(512) + src.sector } else { 0 };
    let limit = size.saturating_sub(tail) / src.sector * src.sector;
    let limit = if gpt { limit } else { limit.min((u32::MAX as u64) * src.sector) };
    let end = src.parts.iter().map(|p| p.end()).max().unwrap_or(0);
    if end <= limit && fixed.is_empty() && (fit == Fit::Keep || src.parts.is_empty()) {
        return Ok(out);
    }
    if src.parts.iter().any(|p| p.is_extended()) {
        if end <= limit {
            return Ok(out); // moving logical partitions is not worth the risk
        }
        bail!("the target is too small, and disks with an extended partition cannot be shrunk; restore single partitions instead");
    }
    let first = src.parts[0].start;
    // Overheads: alignment slack per partition.
    let room = limit.saturating_sub(first) / MIB * MIB;
    let up = |v: u64| v.div_ceil(MIB) * MIB;
    let mut sizes: Vec<u64> = Vec::new();
    let mut flex: Vec<usize> = Vec::new();
    let shrinking = end > limit;
    for (i, p) in src.parts.iter().enumerate() {
        if let Some(&f) = fixed.get(&p.number) {
            if (f < p.size && !p.can_shrink()) || (f > p.size && !p.can_grow() && !p.fs.is_empty() && p.fs != "swap") {
                bail!("partition {} ({}) cannot be resized", p.number, fsname(&p.fs));
            }
            if f < p.min_size() {
                bail!("partition {} needs at least {}", p.number, human(p.min_size()));
            }
            sizes.push(f / MIB * MIB);
        } else {
            sizes.push(p.size);
            if if shrinking { p.can_shrink() } else { p.can_grow() } {
                flex.push(i);
            }
        }
    }
    if !shrinking && fit == Fit::Last {
        flex = flex.pop().into_iter().collect();
    }
    if !shrinking && fit == Fit::Keep {
        flex.clear();
    }
    let rigid: u64 = (0..sizes.len()).filter(|i| !flex.contains(i)).map(|i| up(sizes[i])).sum();
    let floor: u64 = flex.iter().map(|&i| up(src.parts[i].min_size())).sum();
    if rigid + floor > room {
        bail!("the target is too small: at least {} are required", human(first + rigid + floor + tail));
    }
    if !flex.is_empty() {
        // Share what is above the minimum in proportion to the original sizes.
        let spare = room - rigid - floor;
        let weight: u128 = flex.iter().map(|&i| sizes[i] as u128).sum::<u128>().max(1);
        let old = sizes.clone();
        for &i in &flex {
            let share = (spare as u128 * old[i] as u128 / weight) as u64;
            sizes[i] = (up(src.parts[i].min_size()) + share) / MIB * MIB;
        }
    }
    let mut at = first;
    for (p, s) in out.parts.iter_mut().zip(sizes) {
        p.start = at;
        p.size = s;
        at = first + up(at + s - first);
    }
    if out.parts.iter().any(|p| p.end() > limit) {
        bail!("the requested sizes do not fit on the target");
    }
    Ok(out)
}

pub fn fsname(fs: &str) -> &str {
    if fs.is_empty() {
        "unknown content"
    } else {
        fs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn src() -> DiskLayout {
        let p = |number, start: u64, size: u64, fs: &str, used: u64| Part {
            number, start: start * MIB, size: size * MIB, fs: fs.into(), used: used * MIB, ..Default::default()
        };
        DiskLayout {
            size: 10_000 * MIB, sector: 512, table: "gpt".into(), id: String::new(),
            parts: vec![p(1, 1, 500, "vfat", 50), p(2, 501, 6000, "ext4", 1000), p(3, 6501, 3000, "ntfs", 500)],
        }
    }
    fn valid(l: &DiskLayout) {
        let mut at = 0;
        for p in &l.parts {
            assert!(p.start >= at && p.start % MIB == 0 && p.end() < l.size);
            at = p.end();
        }
    }
    #[test]
    fn plans() {
        let s = src();
        let no = HashMap::new();
        assert_eq!(plan(&s, s.size, Fit::Keep, &no).unwrap().parts[2].start, s.parts[2].start);
        let g = plan(&s, 20_000 * MIB, Fit::Last, &no).unwrap();
        valid(&g);
        assert!(g.parts[2].size > 12_000 * MIB && g.parts[1].size == s.parts[1].size);
        let g = plan(&s, 20_000 * MIB, Fit::Proportional, &no).unwrap();
        valid(&g);
        assert!(g.parts[1].size > s.parts[1].size && g.parts[2].size > s.parts[2].size && g.parts[0].size == s.parts[0].size);
        let g = plan(&s, 4000 * MIB, Fit::Keep, &no).unwrap();
        valid(&g);
        assert!(g.parts[1].size >= s.parts[1].min_size());
        assert!(plan(&s, 1500 * MIB, Fit::Keep, &no).is_err());
        let g = plan(&s, s.size, Fit::Keep, &[(2, 2000 * MIB)].into()).unwrap();
        valid(&g);
        assert_eq!(g.parts[1].size, 2000 * MIB);
        assert!(plan(&s, s.size, Fit::Keep, &[(1, 100 * MIB)].into()).is_err());
        assert!(plan(&s, s.size, Fit::Keep, &[(9, 100 * MIB)].into()).is_err());
    }
}
