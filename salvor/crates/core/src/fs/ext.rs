use super::{ExtentBuilder, FsScan, Tree, Volume};
use crate::model::{Ctrl, Extent, FoundFile, FsKind, Origin, SPARSE};
use crate::ranges::RangeSet;
use crate::source::{Data, Source};
use crate::util::{be32, le16, le32};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Super {
    pub start: u64,
    blocks: u64,
    bs: u64,
    inodes: u32,
    per_group: u32,
    blocks_per_group: u32,
    inode_size: usize,
    desc_size: usize,
    /// Absolute offset of the group descriptors belonging to this superblock copy.
    gdt: u64,
    journal: u32,
    label: String,
}

const ROOT: u32 = 2;

pub fn looks_like_super(b: &[u8]) -> bool {
    b.len() >= 512
        && b[56..58] == [0x53, 0xef]
        && le32(b, 24) <= 6
        && le16(b, 58) <= 7
        && le32(b, 40) > 0
        && le32(b, 32) >= 256
        && le32(b, 76) <= 1
        && le32(b, 0) >= le32(b, 40)
}

impl Super {
    /// `pos` is the absolute offset of this superblock copy.
    pub fn parse(b: &[u8], pos: u64) -> Option<Super> {
        if b.len() < 512 || !looks_like_super(b) {
            return None;
        }
        let bs = 1024u64 << le32(b, 24);
        let incompat = le32(b, 96);
        let wide = incompat & 0x80 != 0;
        let blocks = le32(b, 4) as u64 | if wide { (le32(b, 336) as u64) << 32 } else { 0 };
        let bpg = le32(b, 32);
        let group = le16(b, 90) as u64;
        // A backup sits at the very start of its group; the primary at byte 1024.
        let start = if group == 0 {
            pos.checked_sub(1024)?
        } else {
            pos.checked_sub((group * bpg as u64 + le32(b, 20) as u64) * bs)?
        };
        let block = if group == 0 { start + 1024 / bs * bs } else { pos };
        let inode_size = if le32(b, 76) == 0 { 128 } else { le16(b, 88) as usize };
        let desc_size = if wide { le16(b, 254) as usize } else { 32 };
        // One bitmap block describes a group.
        let ok = blocks > 8
            && le32(b, 40) as u64 <= 8 * bs
            && bpg as u64 <= 8 * bs
            && inode_size.is_power_of_two()
            && (128..=4096).contains(&inode_size)
            && matches!(desc_size, 32 | 64 | 128)
            && blocks.checked_mul(bs).is_some_and(|s| s < 1 << 60)
            // Descriptors are scattered with meta_bg; not supported.
            && incompat & 0x10 == 0;
        ok.then(|| Super {
            start,
            blocks,
            bs,
            inodes: le32(b, 0),
            per_group: le32(b, 40),
            blocks_per_group: bpg,
            inode_size,
            desc_size,
            gdt: block + bs,
            journal: le32(b, 224),
            label: String::from_utf8_lossy(&b[120..136]).trim_end_matches('\0').to_string(),
        })
    }

    pub fn volume(&self) -> Volume {
        Volume {
            kind: FsKind::Ext,
            start: self.start,
            size: self.blocks * self.bs,
            cluster: self.bs,
            label: self.label.clone(),
        }
    }

    pub fn verify(&self, src: &Source) -> bool {
        let g = self.groups(src);
        !g.is_empty() && g.iter().take(8).all(|g| g.table > 0 && g.table < self.blocks && g.inode_bitmap < self.blocks)
    }

    fn at(&self, block: u64) -> u64 {
        self.start.saturating_add(block.saturating_mul(self.bs))
    }

    fn block(&self, src: &Source, n: u64) -> Vec<u8> {
        let mut b = vec![0; self.bs as usize];
        src.read_at(self.at(n), &mut b);
        b
    }

    fn groups(&self, src: &Source) -> Vec<Group> {
        let n = (self.inodes / self.per_group).min(1 << 22) as usize;
        let mut b = vec![0; n * self.desc_size];
        src.read_at(self.gdt, &mut b);
        b.chunks_exact(self.desc_size)
            .map(|d| {
                let wide = |lo: usize, hi: usize| le32(d, lo) as u64 | if self.desc_size >= 64 { (le32(d, hi) as u64) << 32 } else { 0 };
                Group { block_bitmap: wide(0, 32), inode_bitmap: wide(4, 36), table: wide(8, 40), flags: le16(d, 18) }
            })
            .collect()
    }
}

struct Group {
    block_bitmap: u64,
    inode_bitmap: u64,
    table: u64,
    flags: u16,
}

#[derive(Clone, Debug)]
struct Inode {
    mode: u16,
    size: u64,
    mtime: i64,
    dtime: u32,
    links: u16,
    flags: u32,
    generation: u32,
    map: [u8; 60],
    live: bool,
}

impl Inode {
    fn parse(b: &[u8]) -> Option<Inode> {
        let mode = le16(b, 0);
        if !matches!(mode >> 12, 4 | 8) {
            return None;
        }
        Some(Inode {
            mode,
            size: le32(b, 4) as u64 | (le32(b, 108) as u64) << 32,
            mtime: le32(b, 16) as i64,
            dtime: le32(b, 20),
            links: le16(b, 26),
            flags: le32(b, 32),
            generation: le32(b, 100),
            map: b[40..100].try_into().unwrap(),
            live: false,
        })
    }
    fn is_dir(&self) -> bool {
        self.mode >> 12 == 4
    }
    /// Still has block pointers (ext4 clears them on deletion).
    fn mapped(&self) -> bool {
        if self.size == 0 || self.size > 1 << 50 {
            return false;
        }
        if self.flags & 0x80000 != 0 {
            le16(&self.map, 0) == 0xf30a && le16(&self.map, 2) > 0 && le16(&self.map, 2) <= 4
        } else {
            self.flags & 0x1000_0000 != 0 || self.map.iter().any(|&x| x != 0)
        }
    }
}

/// Copies of filesystem blocks kept in the journal: block -> (sequence, journal block).
type Journal = HashMap<u64, Vec<(u32, u64)>>;

struct Ctx<'a> {
    src: &'a Source,
    sb: &'a Super,
    journal: Journal,
}

impl Ctx<'_> {
    /// Maps an inode to extents. `None` if its block tree is broken.
    fn extents(&self, i: &Inode) -> Option<Vec<Extent>> {
        // (logical block, physical block or SPARSE, count)
        let mut runs: Vec<(u64, u64, u64)> = Vec::new();
        let blocks = i.size.div_ceil(self.sb.bs);
        if i.flags & 0x80000 != 0 {
            self.walk_extents(&i.map, 5, &mut runs)?;
        } else {
            for k in 0..12 {
                runs.push((k, le32(&i.map, k as usize * 4) as u64, 1));
            }
            let per = self.sb.bs / 4;
            let mut first = 12;
            for level in 1..=3u32 {
                let p = le32(&i.map, 44 + level as usize * 4) as u64;
                if p != 0 && first < blocks {
                    self.walk_indirect(p, level, first, blocks, &mut runs)?;
                }
                first += per.pow(level);
            }
        }
        runs.sort_unstable();
        let mut b = ExtentBuilder::new(i.size);
        let mut next = 0;
        for (log, phys, n) in runs {
            if log >= blocks {
                break;
            }
            if log < next || phys != SPARSE && phys.checked_add(n)? > self.sb.blocks {
                return None;
            }
            b.push(SPARSE, (log - next) * self.sb.bs);
            // Block 0 is a hole in the classic map.
            b.push(if matches!(phys, 0 | SPARSE) { SPARSE } else { self.sb.at(phys) }, n * self.sb.bs);
            next = log + n;
        }
        b.push(SPARSE, u64::MAX);
        b.out.iter().any(|e| e.offset != SPARSE).then_some(b.out)
    }

    fn walk_extents(&self, node: &[u8], depth_max: u16, runs: &mut Vec<(u64, u64, u64)>) -> Option<()> {
        let (n, depth) = (le16(node, 2) as usize, le16(node, 6));
        if le16(node, 0) != 0xf30a || depth > depth_max || 12 + n * 12 > node.len() {
            return None;
        }
        for e in node[12..12 + n * 12].chunks_exact(12) {
            let log = le32(e, 0) as u64;
            if depth == 0 {
                let len = le16(e, 4) as u64;
                let phys = (le16(e, 6) as u64) << 32 | le32(e, 8) as u64;
                // Lengths above 32768 mark preallocated, never written space.
                runs.push(if len > 32768 { (log, SPARSE, len - 32768) } else { (log, phys, len) });
            } else {
                let child = (le16(e, 8) as u64) << 32 | le32(e, 4) as u64;
                // A freed index block may be blank on disk but alive in the journal.
                let ok = |b: &Vec<u8>| le16(b, 0) == 0xf30a && le16(b, 2) > 0 && le16(b, 6) == depth - 1;
                let b = Some(self.sb.block(self.src, child)).filter(ok).or_else(|| {
                    let copies = self.journal.get(&child)?;
                    copies.iter().rev().map(|c| self.sb.block(self.src, c.1)).find(ok)
                })?;
                self.walk_extents(&b, depth - 1, runs)?;
            }
        }
        Some(())
    }

    fn walk_indirect(&self, p: u64, level: u32, first: u64, max: u64, runs: &mut Vec<(u64, u64, u64)>) -> Option<()> {
        if p >= self.sb.blocks {
            return None;
        }
        let per = self.sb.bs / 4;
        let span = per.pow(level - 1);
        for (k, e) in self.sb.block(self.src, p).chunks_exact(4).enumerate() {
            let log = first + k as u64 * span;
            if log >= max {
                break;
            }
            match le32(e, 0) as u64 {
                0 => {}
                q if level == 1 => runs.push((log, q, 1)),
                q => self.walk_indirect(q, level - 1, log, max, runs)?,
            }
        }
        Some(())
    }

    fn load_journal(&mut self, ino: &Inode) {
        let Some(ex) = self.extents(ino) else { return };
        let (bs, start) = (self.sb.bs, self.sb.start);
        let blocks: Vec<u64> = ex
            .iter()
            .filter(|e| e.offset != SPARSE)
            .flat_map(|e| (0..e.len / bs).map(move |k| (e.offset - start) / bs + k))
            .collect();
        const MAGIC: u32 = 0xc03b_3998;
        let Some(&first) = blocks.first() else { return };
        let head = self.sb.block(self.src, first);
        if be32(&head, 0) != MAGIC || be32(&head, 12) as u64 != bs {
            return;
        }
        let feat = be32(&head, 40);
        let (wide, v3, csum) = (feat & 2 != 0, feat & 16 != 0, feat & 24 != 0);
        // The whole log is read, including transactions long since committed.
        for i in 1..blocks.len() {
            let b = self.sb.block(self.src, blocks[i]);
            if be32(&b, 0) != MAGIC || be32(&b, 4) != 1 {
                continue;
            }
            let seq = be32(&b, 8);
            let end = b.len() - if csum { 4 } else { 0 };
            let tag = if v3 { 16 } else if wide { 12 } else { 8 };
            let mut p = 12;
            let mut at = i;
            while p + tag <= end {
                let mut n = be32(&b, p) as u64;
                let flags = if v3 { be32(&b, p + 4) } else { be32(&b, p + 4) & 0xffff };
                if wide {
                    n |= (be32(&b, p + 8) as u64) << 32;
                }
                p += tag + if flags & 2 == 0 { 16 } else { 0 };
                at = if at + 1 >= blocks.len() { 1 } else { at + 1 };
                if n < self.sb.blocks {
                    self.journal.entry(n).or_default().push((seq, blocks[at]));
                }
                if flags & 8 != 0 {
                    break;
                }
            }
        }
        self.journal.values_mut().for_each(|v| v.sort_unstable());
    }
}

struct Dirent {
    ino: u32,
    name: String,
    deleted: bool,
}

/// Live entries plus those hidden in the slack left by deletions.
fn parse_dir_block(b: &[u8], max_ino: u32) -> Vec<Dirent> {
    let mut out = Vec::new();
    let entry = |p: usize| -> Option<(u32, String, usize, usize)> {
        let e = b.get(p..p + 8)?;
        let (ino, rec, n) = (le32(e, 0), le16(e, 4) as usize, e[6] as usize);
        let name = b.get(p + 8..p + 8 + n)?;
        let ok = n > 0 && ino > 0 && ino <= max_ino && e[7] <= 7 && rec >= 8 + n && rec % 4 == 0 && p + rec <= b.len()
            && !name.iter().any(|&c| c == 0 || c == b'/');
        ok.then(|| (ino, String::from_utf8_lossy(name).into_owned(), rec, (8 + n).next_multiple_of(4)))
    };
    let mut p = 0;
    while p + 12 <= b.len() {
        let rec = le16(b, p + 4) as usize;
        if rec < 12 || rec % 4 != 0 || p + rec > b.len() {
            break;
        }
        let mut q = p;
        if let Some((ino, name, _, used)) = entry(p) {
            out.push(Dirent { ino, name, deleted: false });
            q += used;
        }
        while q + 12 <= p + rec {
            match entry(q) {
                Some((ino, name, _, used)) if q != p => {
                    out.push(Dirent { ino, name, deleted: true });
                    q += used;
                }
                _ => q += 4,
            }
        }
        p += rec;
    }
    out
}

/// Block that starts a directory: `.` followed by `..`.
pub fn looks_like_dir(b: &[u8]) -> bool {
    b.len() >= 24 && b[4..10] == [12, 0, 1, 2, b'.', 0] && b[18..23] == [2, 2, b'.', b'.', 0] && le32(b, 0) > 0
}

/// `loose_dirs` are positions of directory blocks found by a raw sweep. They
/// carry their own inode number, so they help even if that inode is gone.
pub fn scan(src: &Source, sb: &Super, loose_dirs: &[u64], ctrl: &Ctrl) -> FsScan {
    let mut out = FsScan::default();
    let groups = sb.groups(src);
    let first_block = u64::from(sb.bs == 1024);
    let mut alloc = RangeSet::default();
    let mut inodes: HashMap<u32, Inode> = HashMap::new();
    let table_blocks = (sb.per_group as u64 * sb.inode_size as u64).div_ceil(sb.bs);
    for (g, d) in groups.iter().enumerate() {
        if ctrl.should_stop() {
            return out;
        }
        if d.table == 0 || d.table >= sb.blocks {
            continue;
        }
        alloc.push(sb.at(d.table), table_blocks * sb.bs);
        out.handled.push(sb.at(d.table), table_blocks * sb.bs);
        if d.flags & 2 == 0 {
            let b = sb.block(src, d.block_bitmap);
            let mut n = first_block + g as u64 * sb.blocks_per_group as u64;
            let bits = (sb.blocks_per_group as usize / 8).min(b.len());
            super::ntfs::push_bits(&b[..bits], &mut n, sb.blocks, sb.start, sb.bs, &mut alloc);
        }
        // Uninitialised after a fresh format: whatever is in the table is old.
        let used = if d.flags & 1 == 0 { sb.block(src, d.inode_bitmap) } else { Vec::new() };
        let mut t = vec![0; sb.per_group as usize * sb.inode_size];
        src.read_at(sb.at(d.table), &mut t);
        for (k, raw) in t.chunks_exact(sb.inode_size).enumerate() {
            if let Some(mut i) = Inode::parse(raw) {
                i.live = used.get(k / 8).is_some_and(|b| b >> (k % 8) & 1 != 0) && i.links > 0;
                inodes.insert(g as u32 * sb.per_group + k as u32 + 1, i);
            }
        }
    }
    alloc.normalize();

    let mut ctx = Ctx { src, sb, journal: Journal::new() };
    if let Some(j) = inodes.get(&sb.journal).filter(|_| sb.journal != 0).cloned() {
        ctx.load_journal(&j);
    }

    // Older versions of inodes, newest last.
    let mut old: HashMap<u32, Vec<(u32, Inode)>> = HashMap::new();
    for (g, d) in groups.iter().enumerate() {
        for k in 0..table_blocks {
            let Some(copies) = ctx.journal.get(&d.table.saturating_add(k)) else { continue };
            for &(seq, at) in copies {
                let b = sb.block(src, at);
                for (n, raw) in b.chunks_exact(sb.inode_size).enumerate() {
                    let ino = g as u32 * sb.per_group + (k * sb.bs / sb.inode_size as u64) as u32 + n as u32 + 1;
                    if let Some(i) = Inode::parse(raw).filter(|i| i.links > 0 && i.dtime == 0 && i.mapped()) {
                        old.entry(ino).or_default().push((seq, i));
                    }
                }
            }
        }
    }

    // Names from every directory block we can lay hands on.
    let mut live_names: HashMap<u32, (String, u32)> = HashMap::new();
    let mut former: HashMap<u32, Vec<(String, u32)>> = HashMap::new();
    // Folders known by number only, from their own `.` and `..` entries.
    let mut parents: HashMap<u32, u32> = HashMap::new();
    {
        let mut add = |b: &[u8], dir: u32, live: bool| {
            for e in parse_dir_block(b, sb.inodes) {
                if e.name == "." || e.name == ".." {
                    continue;
                }
                if live && !e.deleted {
                    live_names.entry(e.ino).or_insert((e.name, dir));
                } else {
                    former.entry(e.ino).or_default().push((e.name, dir));
                }
            }
        };
        let mut dirs: Vec<(u32, &Inode, bool)> = Vec::new();
        dirs.extend(inodes.iter().filter(|(_, i)| i.is_dir() && i.mapped()).map(|(n, i)| (*n, i, i.live)));
        dirs.extend(old.iter().flat_map(|(n, v)| v.iter().rev().filter(|x| x.1.is_dir()).map(move |x| (*n, &x.1, false))));
        dirs.sort_by_key(|d| (!d.2, d.0));
        let mut done: HashSet<u64> = HashSet::new();
        for (no, i, live) in dirs {
            for e in ctx.extents(i).unwrap_or_default().iter().filter(|e| e.offset != SPARSE) {
                for off in (e.offset..e.offset.saturating_add(e.len)).step_by(sb.bs as usize) {
                    if !done.insert(off) {
                        continue;
                    }
                    let n = (off - sb.start) / sb.bs;
                    add(&sb.block(src, n), no, live);
                    for c in ctx.journal.get(&n).into_iter().flatten().rev() {
                        add(&sb.block(src, c.1), no, false);
                    }
                }
            }
        }
        for &off in loose_dirs {
            if off < sb.start || (off - sb.start) % sb.bs != 0 || !done.insert(off) {
                continue;
            }
            let b = sb.block(src, (off - sb.start) / sb.bs);
            let (own, up) = (le32(&b, 0), le32(&b, 12));
            if looks_like_dir(&b) && own <= sb.inodes && up <= sb.inodes && own != ROOT {
                add(&b, own, false);
                parents.insert(own, up);
            }
        }
    }
    // Inode numbers are reused: a name still in use is not that of the deleted file.
    let old_names: HashMap<u32, (String, u32)> = former
        .into_iter()
        .filter_map(|(ino, v)| Some((ino, v.into_iter().find(|n| live_names.get(&ino) != Some(n))?)))
        .collect();
    let mut tree = Tree::default();
    for (dir, parent) in &parents {
        tree.dirs.insert(*dir as u64, (format!("Folder {dir}"), *parent as u64));
    }
    let live_dirs = live_names.iter().filter(|(n, _)| inodes.get(n).is_some_and(|i| i.live && i.is_dir()));
    for (ino, (name, parent)) in old_names.iter().chain(live_dirs) {
        tree.dirs.insert(*ino as u64, (name.clone(), *parent as u64));
    }

    let mut emit = |ino: u32, i: &Inode, origin: Origin| {
        if i.is_dir() || ino < 11 && ino != ROOT || !i.mapped() {
            return;
        }
        let inline = (i.flags & 0x1000_0000 != 0).then(|| i.map[..i.size.min(60) as usize].to_vec());
        let ex = match &inline {
            Some(_) if i.size <= 60 => Vec::new(),
            Some(_) => return,
            None => match ctx.extents(i) {
                Some(e) => e,
                None => return,
            },
        };
        let (a, b) = if i.live { (&live_names, &old_names) } else { (&old_names, &live_names) };
        let (name, dir) = match a.get(&ino).or(b.get(&ino)) {
            Some((n, p)) => (n.clone(), tree.path(*p as u64, ROOT as u64)),
            None => (format!("inode_{ino}"), "Name unknown".to_string()),
        };
        let mut f = FoundFile::new(name, dir, i.size, ex, origin);
        f.inline = inline;
        f.modified = Some(i.mtime).filter(|&t| t > 0);
        out.files.push(f);
    };
    let mut numbers: Vec<u32> = inodes.keys().chain(old.keys()).copied().collect();
    numbers.sort_unstable();
    numbers.dedup();
    for ino in numbers {
        let cur = inodes.get(&ino);
        if let Some(i) = cur {
            if i.live {
                emit(ino, i, Origin::Existing(FsKind::Ext));
            } else if i.mapped() {
                let formatted = i.dtime == 0 && i.links > 0;
                emit(ino, i, if formatted { Origin::Lost(FsKind::Ext) } else { Origin::Deleted(FsKind::Ext) });
                continue;
            }
        }
        // Last journalled version before the deletion; one per generation.
        let mut gens: HashSet<u32> = cur.filter(|i| i.live).map(|i| i.generation).into_iter().collect();
        for (_, i) in old.get(&ino).into_iter().flatten().rev() {
            if gens.insert(i.generation) {
                emit(ino, i, Origin::Deleted(FsKind::Ext));
            }
        }
    }
    out.allocated = Some(alloc);
    out.handled.normalize();
    out
}
