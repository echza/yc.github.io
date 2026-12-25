//! Finds which blocks a filesystem actually uses, so free space is not imaged.
//!
//! Every parser is conservative: anything unusual returns `None` and the caller
//! then treats the whole volume as used.
use crate::blockio::ReadAt;
use anyhow::{bail, Context, Result};

pub struct UsedMap {
    pub block: u64,
    bits: Vec<u64>,
    blocks: u64,
}

impl UsedMap {
    fn new(block: u64, size: u64) -> Self {
        let blocks = size.div_ceil(block);
        UsedMap { block, bits: vec![0; blocks.div_ceil(64) as usize], blocks }
    }
    fn set(&mut self, b: u64, on: bool) {
        if b < self.blocks {
            let m = 1u64 << (b % 64);
            if on {
                self.bits[(b / 64) as usize] |= m
            } else {
                self.bits[(b / 64) as usize] &= !m
            }
        }
    }
    fn set_range(&mut self, start: u64, n: u64, on: bool) {
        for b in start..start.saturating_add(n).min(self.blocks) {
            self.set(b, on)
        }
    }
    fn get(&self, b: u64) -> bool {
        b >= self.blocks || self.bits[(b / 64) as usize] >> (b % 64) & 1 == 1
    }
    /// Bytes from `off` on, marked as used, no matter how the tail is described.
    fn set_bytes(&mut self, off: u64, len: u64) {
        let s = off / self.block;
        self.set_range(s, off.saturating_add(len).div_ceil(self.block) - s, true)
    }
    pub fn any(&self, off: u64, len: u64) -> bool {
        (off / self.block..(off + len).div_ceil(self.block)).any(|b| self.get(b))
    }
    /// Zeroes the unused blocks in `buf`, which was read at `off`.
    pub fn mask(&self, buf: &mut [u8], off: u64) {
        let end = off + buf.len() as u64;
        for b in off / self.block..end.div_ceil(self.block) {
            if !self.get(b) {
                let s = (b * self.block).max(off) - off;
                let e = ((b + 1) * self.block).min(end) - off;
                buf[s as usize..e as usize].fill(0);
            }
        }
    }
    pub fn used_bytes(&self) -> u64 {
        self.bits.iter().map(|w| w.count_ones() as u64).sum::<u64>() * self.block
    }
}

fn u16l(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn u32l(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn u64l(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn u32b(b: &[u8], o: usize) -> u64 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn u64b(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

/// Filesystem type and label from on-disk signatures.
pub fn probe(d: &dyn ReadAt) -> (String, String) {
    let n = d.size().min(0x10100) as usize;
    let Ok(b) = d.read_vec(0, n) else { return Default::default() };
    let text = |o: usize, l: usize| {
        String::from_utf8_lossy(&b[o..o + l]).trim_end_matches(['\0', ' ']).split('\0').next().unwrap_or("").to_string()
    };
    if n >= 0x500 && u16l(&b, 0x438) == 0xEF53 {
        let (compat, incompat) = (u32l(&b, 0x45C), u32l(&b, 0x460));
        let t = if incompat & 0x40 != 0 { "ext4" } else if compat & 4 != 0 { "ext3" } else { "ext2" };
        return (t.into(), text(0x478, 16));
    }
    if n >= 512 {
        if &b[3..11] == b"NTFS    " {
            return ("ntfs".into(), String::new());
        }
        if &b[3..11] == b"EXFAT   " {
            return ("exfat".into(), String::new());
        }
        if &b[..6] == b"LUKS\xba\xbe" {
            return ("crypto_LUKS".into(), String::new());
        }
        if &b[..4] == b"XFSB" {
            return ("xfs".into(), text(108, 12));
        }
        if &b[82..87] == b"FAT32" {
            return ("vfat".into(), text(71, 11).replace("NO NAME", ""));
        }
        if &b[54..57] == b"FAT" {
            return ("vfat".into(), text(43, 11).replace("NO NAME", ""));
        }
    }
    if n >= 4096 && matches!(&b[4086..4096], b"SWAPSPACE2" | b"SWAP-SPACE") {
        return ("swap".into(), text(1052, 16));
    }
    if n >= 0x10100 && &b[0x10040..0x10048] == b"_BHRfS_M" {
        let l = d.read_vec(0x1012b, 256).unwrap_or_default();
        return ("btrfs".into(), String::from_utf8_lossy(&l).split('\0').next().unwrap_or("").to_string());
    }
    if n >= 2048 && (0..4).any(|s| &b[s * 512..s * 512 + 8] == b"LABELONE") {
        return ("LVM2_member".into(), String::new());
    }
    Default::default()
}

/// Returns the allocation map, or `None` (with the reason) if everything must be copied.
/// `priming` relaxes the clean-journal rule for a first pass whose result is discarded.
/// `xfs_clean` tells whether the XFS log was found clean by the caller.
pub fn used_map(d: &dyn ReadAt, fs: &str, priming: bool, xfs_clean: bool) -> Result<UsedMap> {
    let m = match fs {
        "ext2" | "ext3" | "ext4" => ext(d, priming),
        "ntfs" => ntfs(d, priming),
        "vfat" => fat(d),
        "xfs" if xfs_clean || priming => xfs(d),
        "xfs" => bail!("the XFS log is not clean"),
        "btrfs" => btrfs(d),
        "swap" => {
            let mut m = UsedMap::new(4096, d.size());
            m.set_range(0, 16, true);
            Ok(m)
        }
        _ => bail!("no allocation map support for '{}'", if fs.is_empty() { "unknown" } else { fs }),
    }?;
    Ok(m)
}

fn ext(d: &dyn ReadAt, priming: bool) -> Result<UsedMap> {
    let sb = d.read_vec(1024, 1024)?;
    let bs = 1024u64 << u32l(&sb, 24).min(6);
    let incompat = u32l(&sb, 96);
    let ro = u32l(&sb, 100);
    if incompat & 0x4 != 0 && !priming {
        // Bitmaps on disk may lag behind transactions still in the journal.
        bail!("the journal needs recovery");
    }
    if incompat & (0x8 | 0x10) != 0 {
        bail!("unsupported ext layout (external journal or meta_bg)");
    }
    let is64 = incompat & 0x80 != 0;
    let blocks = u32l(&sb, 4) | if is64 { u32l(&sb, 0x150) << 32 } else { 0 };
    let first = u32l(&sb, 20);
    let bpg = u32l(&sb, 32);
    let cluster = if ro & 0x200 != 0 { (1024u64 << u32l(&sb, 28).min(20)) / bs } else { 1 };
    let ipg = u32l(&sb, 40);
    let isize = if u32l(&sb, 76) == 0 { 128 } else { u16l(&sb, 88) };
    let dsize = if is64 { u16l(&sb, 254).max(32) } else { 32 };
    if bpg == 0 || blocks <= first || blocks.saturating_mul(bs) > d.size() || cluster == 0 {
        bail!("implausible ext superblock");
    }
    let groups = (blocks - first).div_ceil(bpg);
    let gdt = d.read_vec((first + 1) * bs, (groups * dsize) as usize)?;
    let overhead = 1 + (groups * dsize).div_ceil(bs) + u16l(&sb, 0xCE);
    let mut m = UsedMap::new(bs, d.size());
    m.set_range(0, first, true);
    // Slack behind the filesystem is kept as is.
    m.set_range(blocks, u64::MAX / 2, true);
    let mut bitmap = vec![0u8; bs as usize];
    for g in 0..groups {
        let e = &gdt[(g * dsize) as usize..];
        let hi = |o: usize| if dsize >= 64 { u32l(e, o) << 32 } else { 0 };
        let (bb, ib, it) = (u32l(e, 0) | hi(32), u32l(e, 4) | hi(36), u32l(e, 8) | hi(40));
        let start = first + g * bpg;
        m.set_range(bb, 1, true);
        m.set_range(ib, 1, true);
        m.set_range(it, (ipg * isize).div_ceil(bs), true);
        m.set_range(start, overhead, true);
        if u16l(e, 18) & 2 != 0 && ro & (0x10 | 0x400) != 0 {
            continue; // BLOCK_UNINIT: only metadata, marked above
        }
        d.read_at(&mut bitmap, bb.saturating_mul(bs))?;
        let n = bpg.min(blocks - start);
        for c in 0..n.div_ceil(cluster) {
            if bitmap[(c / 8) as usize] >> (c % 8) & 1 == 1 {
                m.set_range(start + c * cluster, cluster, true);
            }
        }
    }
    Ok(m)
}

fn fat(d: &dyn ReadAt) -> Result<UsedMap> {
    let b = d.read_vec(0, 512)?;
    let (ss, spc, rsv, nf) = (u16l(&b, 11), b[13] as u64, u16l(&b, 14), b[16] as u64);
    let root = (u16l(&b, 17) * 32).div_ceil(ss.max(1));
    let fatsz = if u16l(&b, 22) != 0 { u16l(&b, 22) } else { u32l(&b, 36) };
    let total = if u16l(&b, 19) != 0 { u16l(&b, 19) } else { u32l(&b, 32) };
    if !ss.is_power_of_two() || !(512..=4096).contains(&ss) || spc == 0 || fatsz == 0 || total * ss > d.size() {
        bail!("implausible FAT boot sector");
    }
    let data = rsv + nf * fatsz + root;
    let clusters = total.checked_sub(data).context("implausible FAT boot sector")? / spc;
    let bits = if clusters < 4085 { 12 } else if clusters < 65525 { 16 } else { 32 };
    let f = d.read_vec(rsv * ss, (fatsz * ss) as usize)?;
    if (clusters + 2) * bits / 8 > f.len() as u64 {
        bail!("FAT is too small");
    }
    let mut m = UsedMap::new(ss, d.size());
    m.set_range(0, data, true);
    m.set_range(data + clusters * spc, u64::MAX / 2, true);
    for c in 2..clusters + 2 {
        let i = c as usize;
        let v = match bits {
            12 => {
                let w = u16l(&f, i + i / 2);
                if i & 1 == 1 { w >> 4 } else { w & 0xFFF }
            }
            16 => u16l(&f, i * 2),
            _ => u32l(&f, i * 4) & 0x0FFF_FFFF,
        };
        if v != 0 {
            m.set_range(data + (c - 2) * spc, spc, true);
        }
    }
    Ok(m)
}

struct Ntfs<'a> {
    d: &'a dyn ReadAt,
    cluster: u64,
    rec: u64,
    mft: u64,
}
impl Ntfs<'_> {
    fn record(&self, n: u64) -> Result<Vec<u8>> {
        let mut r = self.d.read_vec(self.mft * self.cluster + n * self.rec, self.rec as usize)?;
        if &r[..4] != b"FILE" {
            bail!("MFT record {n} is invalid");
        }
        let (uo, uc) = (u16l(&r, 4) as usize, u16l(&r, 6) as usize);
        for i in 1..uc {
            let (fix, at) = (uo + i * 2, i * 512 - 2);
            if at + 2 > r.len() || fix + 2 > r.len() {
                bail!("bad fixup array");
            }
            let v = [r[fix], r[fix + 1]];
            r[at..at + 2].copy_from_slice(&v);
        }
        Ok(r)
    }
    /// First `max` bytes of the unnamed attribute of a type.
    fn attr(&self, rec: &[u8], ty: u64, max: u64) -> Result<Vec<u8>> {
        let mut o = u16l(rec, 20) as usize;
        while o + 24 <= rec.len() && u32l(rec, o) != 0xFFFF_FFFF {
            let len = u32l(rec, o + 4) as usize;
            if len < 24 || o + len > rec.len() {
                break;
            }
            let a = &rec[o..o + len];
            if u32l(a, 0) == ty && a[9] == 0 {
                if a[8] == 0 {
                    let (l, s) = (u32l(a, 16) as usize, u16l(a, 20) as usize);
                    return Ok(a.get(s..s + l).context("bad attribute")?.to_vec());
                }
                if len < 64 {
                    bail!("bad attribute");
                }
                let want = u64l(a, 48).min(max).min(self.d.size());
                let mut out = Vec::with_capacity(want as usize);
                let (mut p, mut lcn) = (u16l(a, 32) as usize, 0i64);
                while p < len && a[p] != 0 && (out.len() as u64) < want {
                    let (ls, os) = ((a[p] & 15) as usize, (a[p] >> 4) as usize);
                    if ls == 0 || ls > 8 || os > 8 || p + 1 + ls + os > len {
                        bail!("bad run list");
                    }
                    let n = (0..ls).fold(0u64, |v, i| v | (a[p + 1 + i] as u64) << (8 * i));
                    let mut dl = (0..os).fold(0i64, |v, i| v | (a[p + 1 + ls + i] as i64) << (8 * i));
                    if os > 0 && os < 8 && a[p + ls + os] & 0x80 != 0 {
                        dl -= 1i64 << (8 * os);
                    }
                    lcn = lcn.wrapping_add(dl);
                    let bytes = n.saturating_mul(self.cluster).min(want - out.len() as u64) as usize;
                    if os == 0 {
                        out.resize(out.len() + bytes, 0);
                    } else {
                        out.extend(self.d.read_vec((lcn as u64).saturating_mul(self.cluster), bytes)?);
                    }
                    p += 1 + ls + os;
                }
                if (out.len() as u64) < want {
                    bail!("attribute is split over several records");
                }
                return Ok(out);
            }
            o += len;
        }
        bail!("attribute {ty:#x} not found")
    }
}

fn ntfs(d: &dyn ReadAt, priming: bool) -> Result<UsedMap> {
    let b = d.read_vec(0, 512)?;
    let ss = u16l(&b, 11);
    let spc = if b[13] > 128 { 1u64 << (256 - b[13] as u32).min(16) } else { b[13] as u64 };
    let cluster = ss * spc;
    let total = u64l(&b, 40).saturating_mul(ss);
    let cpr = b[64] as i8;
    let rec = if cpr < 0 { 1u64 << (-(cpr as i32)).min(16) } else { cpr as u64 * cluster };
    if cluster == 0 || u64l(&b, 48) > d.size() / cluster || !cluster.is_power_of_two() || total > d.size() || !(512..=65536).contains(&rec) {
        bail!("implausible NTFS boot sector");
    }
    let n = Ntfs { d, cluster, rec, mft: u64l(&b, 48) };
    if !priming {
        let vi = n.attr(&n.record(3)?, 0x70, 64)?;
        if vi.len() >= 12 && u16l(&vi, 10) & 1 != 0 {
            bail!("the NTFS volume is marked dirty");
        }
        // Like ntfs-3g: an unclean $LogFile (crash, fast startup) means the bitmap may be stale.
        let log = n.attr(&n.record(2)?, 0x80, 8192)?;
        let mut best: Option<(u64, bool)> = None;
        for p in log.chunks_exact(4096).filter(|p| &p[..4] == b"RSTR") {
            let o = u16l(p, 24) as usize;
            if o + 16 <= 4096 {
                let clean = u16l(p, o + 12) == 0xFFFF || u16l(p, o + 14) & 2 != 0;
                if best.is_none_or(|b| u64l(p, o) > b.0) {
                    best = Some((u64l(p, o), clean));
                }
            }
        }
        if best.is_some_and(|b| !b.1) {
            bail!("NTFS was not shut down cleanly (disable Windows fast startup)");
        }
    }
    let bm = n.attr(&n.record(6)?, 0x80, u64::MAX)?;
    let clusters = total / cluster;
    if (bm.len() as u64) < clusters.div_ceil(8) {
        bail!("$Bitmap is too short");
    }
    let mut m = UsedMap::new(cluster, d.size());
    m.set_range(clusters, u64::MAX / 2, true); // includes the backup boot sector
    for c in 0..clusters {
        if bm[(c / 8) as usize] >> (c % 8) & 1 == 1 {
            m.set(c, true);
        }
    }
    Ok(m)
}

fn xfs(d: &dyn ReadAt) -> Result<UsedMap> {
    let sb = d.read_vec(0, 512)?;
    let bs = u32b(&sb, 4);
    let (blocks, agblocks, agcount) = (u64b(&sb, 8), u32b(&sb, 84), u32b(&sb, 88));
    let ss = u16::from_be_bytes([sb[102], sb[103]]) as u64;
    let v5 = sb[101] & 15 == 5;
    if !(512..=65536).contains(&bs) || !bs.is_power_of_two() || blocks.saturating_mul(bs) > d.size() || agcount.saturating_mul(agblocks) > blocks + agblocks || agblocks == 0 || ss < 512 {
        bail!("implausible XFS superblock");
    }
    let mut m = UsedMap::new(bs, d.size());
    m.set_range(0, u64::MAX / 2, true);
    let head = if v5 { 56 } else { 16 };
    for ag in 0..agcount {
        let base = ag * agblocks;
        let agf = d.read_vec(base * bs + ss, 64)?;
        if &agf[..4] != b"XAGF" {
            bail!("bad AGF in group {ag}");
        }
        let mut stack = vec![(u32b(&agf, 16), u32b(&agf, 28))]; // bnobt root, levels
        let mut seen = 0u64;
        while let Some((blk, level)) = stack.pop() {
            seen += 1;
            if blk >= agblocks || level == 0 || level > 16 || seen > agblocks {
                bail!("bad free space tree in group {ag}");
            }
            let b = d.read_vec((base + blk) * bs, bs as usize)?;
            if &b[..4] != if v5 { b"AB3B" } else { b"ABTB" } {
                bail!("bad free space tree in group {ag}");
            }
            let lv = u16::from_be_bytes([b[4], b[5]]) as u64;
            let n = u16::from_be_bytes([b[6], b[7]]) as usize;
            if lv + 1 != level || head + n * 8 > b.len() {
                bail!("bad free space tree in group {ag}");
            }
            if lv == 0 {
                for i in 0..n {
                    let (s, c) = (u32b(&b, head + i * 8), u32b(&b, head + i * 8 + 4));
                    if s + c > agblocks {
                        bail!("bad free extent in group {ag}");
                    }
                    m.set_range(base + s, c, false);
                }
            } else {
                let max = (bs as usize - head) / 12;
                for i in 0..n.min(max) {
                    stack.push((u32b(&b, head + max * 8 + i * 4), lv));
                }
            }
        }
    }
    Ok(m)
}

/// Marks space owned by allocated chunks. Coarser than extents, but independent of the log tree.
fn btrfs(d: &dyn ReadAt) -> Result<UsedMap> {
    const SB: u64 = 0x10000;
    let s = d.read_vec(SB, 4096)?;
    if &s[0x40..0x48] != b"_BHRfS_M" {
        bail!("no btrfs superblock");
    }
    if u64l(&s, 0x88) != 1 {
        bail!("btrfs spans several devices");
    }
    let root = u64l(&s, 0x58);
    let node = u32l(&s, 0x94);
    let sys = u32l(&s, 0xA0) as usize;
    let level = s[0xC7];
    if !(4096..=65536).contains(&node) || sys > 2048 {
        bail!("implausible btrfs superblock");
    }
    let mut m = UsedMap::new(4096, d.size());
    m.set_bytes(0, 1 << 20);
    for o in [64u64 << 20, 256 << 30] {
        m.set_bytes(o, 4096);
    }
    // (logical, length, physical)
    let mut map: Vec<(u64, u64, u64)> = Vec::new();
    let chunk = |b: &[u8], logical: u64| -> Result<(usize, Vec<(u64, u64, u64)>)> {
        if b.len() < 48 {
            bail!("short chunk item");
        }
        let (len, ty, n) = (u64l(b, 0), u64l(b, 24), u16l(b, 44) as usize);
        if ty & (8 | 64 | 128 | 256) != 0 {
            bail!("striped btrfs profile");
        }
        if b.len() < 48 + n * 32 {
            bail!("short chunk item");
        }
        Ok((48 + n * 32, (0..n).map(|i| (logical, len, u64l(b, 48 + i * 32 + 8))).collect()))
    };
    let mut p = 0;
    while p + 17 < sys {
        let k = &s[0x32B + p..0x32B + sys];
        let (n, v) = chunk(&k[17..], u64l(k, 9))?;
        map.extend(v);
        p += 17 + n;
    }
    let boot = map.clone();
    let phys = |l: u64| boot.iter().find(|c| l >= c.0 && l - c.0 < c.1).map(|c| c.2.saturating_add(l - c.0));
    let mut stack = vec![(root, level)];
    let mut visited = 0;
    while let Some((l, lv)) = stack.pop() {
        visited += 1;
        if visited > 100_000 {
            bail!("chunk tree loop");
        }
        let b = d.read_vec(phys(l).context("unmapped chunk tree block")?, node as usize)?;
        if u64l(&b, 48) != l || b[100] != lv {
            bail!("chunk tree is changing or damaged");
        }
        let n = u32l(&b, 96) as usize;
        if lv > 0 {
            for i in 0..n {
                let o = 101 + i * 33;
                if o + 33 > b.len() {
                    bail!("bad chunk tree node");
                }
                stack.push((u64l(&b, o + 17), lv - 1));
            }
        } else {
            for i in 0..n {
                let o = 101 + i * 25;
                if o + 25 > b.len() {
                    bail!("bad chunk tree leaf");
                }
                if b[o + 8] == 228 {
                    let at = 101 + u32l(&b, o + 17) as usize;
                    map.extend(chunk(b.get(at..).context("bad chunk item")?, u64l(&b, o + 9))?.1);
                }
            }
        }
    }
    for (_, len, ph) in map {
        m.set_bytes(ph, len);
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockio::Mem;
    #[test]
    fn mask_and_any() {
        let mut m = UsedMap::new(512, 4096);
        m.set(2, true);
        assert!(m.any(1000, 100) && !m.any(0, 1024) && m.any(1535, 1) && !m.any(1536, 512));
        let mut b = vec![9u8; 2048];
        m.mask(&mut b, 0);
        assert!(b[..1024].iter().all(|x| *x == 0) && b[1024..1536].iter().all(|x| *x == 9) && b[1536] == 0);
        assert_eq!(m.used_bytes(), 512);
    }
    #[test]
    fn garbage_never_panics() {
        let mut v = vec![0u8; 300_000];
        for seed in 0..200u64 {
            blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut v);
            for fs in ["ext4", "ntfs", "vfat", "xfs", "btrfs", "swap", ""] {
                let _ = used_map(&Mem(v.clone()), fs, seed % 2 == 0, true);
            }
            probe(&Mem(v[..(seed * 40) as usize].to_vec()));
        }
    }
}
