//! btrfs. Metadata is never changed in place: every update writes new tree
//! nodes elsewhere, and the previous ones stay on disk until their space is
//! reused. Deleted files are found by reading those stale nodes, which carry a
//! checksum and are therefore either intact or ignored.

use super::{FsScan, Tree, Volume};
use crate::model::{Codec, Ctrl, Extent, FoundFile, FsKind, Origin, Piece, SPARSE};
use crate::ranges::RangeSet;
use crate::source::{Data, Source};
use crate::util::{le16, le32, le64};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;

const SUPER: u64 = 0x10000;
/// Positions of the superblock copies inside the volume.
const COPIES: [u64; 3] = [SUPER, 64 << 20, 256 << 30];
const HEAD: usize = 101;
const FS_TREE: u64 = 5;
const FIRST_DIR: u64 = 256;

type Uuid = [u8; 16];

#[derive(Clone, Debug, PartialEq)]
pub struct Super {
    pub start: u64,
    size: u64,
    sector: u64,
    node: usize,
    root: u64,
    chunk_root: u64,
    crc: bool,
    device: u64,
    fsid: Uuid,
    label: String,
    /// Chunks needed to find the chunk tree itself.
    chunks: Vec<Chunk>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Chunk {
    logical: u64,
    len: u64,
    /// Relative to the start of the volume.
    physical: u64,
    data: bool,
}

pub fn looks_like_super(b: &[u8]) -> bool {
    b.len() >= 512 && &b[64..72] == b"_BHRfS_M"
}

fn crc32c(b: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for i in 0..256 {
            t[0][i] = (0..8).fold(i as u32, |c, _| if c & 1 != 0 { c >> 1 ^ 0x82f6_3b78 } else { c >> 1 });
        }
        for i in 0..256 {
            for k in 1..8 {
                t[k][i] = t[k - 1][i] >> 8 ^ t[0][(t[k - 1][i] & 255) as usize];
            }
        }
        t
    });
    let mut c = !0u32;
    let mut words = b.chunks_exact(8);
    for w in &mut words {
        let (a, d) = (le32(w, 0) ^ c, le32(w, 4));
        c = (0..4).fold(0, |x, i| x ^ t[7 - i][(a >> (8 * i) & 255) as usize] ^ t[3 - i][(d >> (8 * i) & 255) as usize]);
    }
    !words.remainder().iter().fold(c, |c, &x| c >> 8 ^ t[0][((c ^ x as u32) & 255) as usize])
}

impl Super {
    /// Reads the copy at absolute position `pos`.
    pub fn read(src: &Source, pos: u64) -> Option<Super> {
        let mut b = vec![0; 4096];
        src.read_at(pos, &mut b);
        if !looks_like_super(&b) {
            return None;
        }
        let crc = le16(&b, 0xc4) == 0;
        if crc && crc32c(&b[32..]) != le32(&b, 0) {
            return None;
        }
        let device = le64(&b, 0xc9);
        let metadata_uuid = le64(&b, 0xbc) & 0x400 != 0;
        let id = if metadata_uuid { 0x23b } else { 0x20 };
        let mut s = Super {
            start: pos.checked_sub(le64(&b, 0x30)).filter(|_| COPIES.contains(&le64(&b, 0x30)))?,
            // Size of this device; the total covers all of them.
            size: le64(&b, 0xc9 + 8),
            sector: le32(&b, 0x90) as u64,
            node: le32(&b, 0x94) as usize,
            root: le64(&b, 0x50),
            chunk_root: le64(&b, 0x58),
            crc,
            device,
            fsid: b[id..id + 16].try_into().unwrap(),
            label: String::from_utf8_lossy(b[0x12b..0x22b].split(|&c| c == 0).next()?).into_owned(),
            chunks: Vec::new(),
        };
        let ok = s.node.is_power_of_two()
            && (4096..=65536).contains(&s.node)
            && s.sector.is_power_of_two()
            && (4096..=65536).contains(&s.sector)
            && (1 << 20..1 << 60).contains(&s.size);
        if !ok {
            return None;
        }
        let (mut p, end) = (0x32b, 0x32b + (le32(&b, 0xa0) as usize).min(2048));
        while p + 17 + 80 <= end {
            let n = 48 + le16(&b, p + 17 + 44) as usize * 32;
            let item = b.get(p + 17..p + 17 + n)?;
            s.chunks.extend(chunk(le64(&b, p + 9), item, device));
            p += 17 + n;
        }
        Some(s)
    }

    pub fn volume(&self) -> Volume {
        Volume { kind: FsKind::Btrfs, start: self.start, size: self.size, cluster: self.sector, label: self.label.clone() }
    }

    pub fn verify(&self, src: &Source) -> bool {
        self.map(&self.chunks, self.chunk_root).is_some_and(|at| self.node_at(src, at).is_some())
    }

    fn map(&self, chunks: &[Chunk], logical: u64) -> Option<u64> {
        let c = chunks[..chunks.partition_point(|c| c.logical <= logical)].last()?;
        (logical - c.logical < c.len).then(|| self.start.saturating_add(c.physical).saturating_add(logical - c.logical))
    }

    /// The tree node at an absolute position, if its checksum is right.
    fn node_at(&self, src: &Source, at: u64) -> Option<Node> {
        let mut b = vec![0; self.node];
        src.read_at(at, &mut b);
        self.parse_node(b)
    }

    fn parse_node(&self, b: Vec<u8>) -> Option<Node> {
        let n = le32(&b, 96) as usize;
        let level = b[100];
        let size = if level == 0 { 25 } else { 33 };
        let ok = n > 0 && level < 8 && HEAD + n * size <= b.len() && (!self.crc || crc32c(&b[32..]) == le32(&b, 0));
        ok.then_some(Node { b })
    }
}

/// First copy of a chunk on this device. Striped profiles need all devices at once.
fn chunk(logical: u64, b: &[u8], device: u64) -> Option<Chunk> {
    const STRIPED: u64 = 1 << 3 | 1 << 6 | 1 << 7 | 1 << 8;
    let kind = le64(b, 24);
    let n = le16(b, 44) as usize;
    if kind & STRIPED != 0 || le64(b, 0) == 0 {
        return None;
    }
    let stripe = b.get(48..48 + n * 32)?.chunks_exact(32).find(|s| le64(s, 0) == device)?;
    Some(Chunk { logical, len: le64(b, 0), physical: le64(stripe, 8), data: kind & 1 != 0 && kind & 6 == 0 })
}

struct Node {
    b: Vec<u8>,
}

/// (object id, type, offset)
type Key = (u64, u8, u64);

impl Node {
    fn level(&self) -> u8 {
        self.b[100]
    }
    fn generation(&self) -> u64 {
        le64(&self.b, 80)
    }
    fn owner(&self) -> u64 {
        le64(&self.b, 88)
    }
    fn fsid(&self) -> Uuid {
        self.b[32..48].try_into().unwrap()
    }
    fn count(&self) -> usize {
        le32(&self.b, 96) as usize
    }
    fn key(&self, p: usize) -> Key {
        (le64(&self.b, p), self.b[p + 8], le64(&self.b, p + 9))
    }
    fn items(&self) -> impl Iterator<Item = (Key, &[u8])> + '_ {
        (0..self.count()).filter_map(|i| {
            let p = HEAD + i * 25;
            let from = HEAD + le32(&self.b, p + 17) as usize;
            Some((self.key(p), self.b.get(from..from.checked_add(le32(&self.b, p + 21) as usize)?)?))
        })
    }
    fn children(&self) -> impl Iterator<Item = u64> + '_ {
        (0..self.count()).map(|i| le64(&self.b, HEAD + i * 33 + 17))
    }
}

/// Cheap test for a leaf of any btrfs; the checksum is verified later.
pub fn looks_like_leaf(b: &[u8]) -> bool {
    if b.len() < 512 || b[100] != 0 || b[63] > 1 || b[55] != 0 {
        return false;
    }
    let (at, n, generation) = (le64(b, 48), le32(b, 96), le64(b, 80));
    // Item data is packed from the end of the node backwards.
    let end = HEAD as u64 + le32(b, HEAD + 17) as u64 + le32(b, HEAD + 21) as u64;
    at % 4096 == 0
        && at > 0
        && (1..=2600).contains(&n)
        && (1..1 << 48).contains(&generation)
        && le64(b, 88) != 0
        && matches!(end, 4096 | 8192 | 16384 | 32768 | 65536)
}

#[derive(Clone, Debug, Default)]
struct Inode {
    size: u64,
    mode: u32,
    links: u32,
    mtime: i64,
    /// Creation time, which tells apart different files with the same number.
    born: (u64, u32),
}

fn inode(b: &[u8]) -> Option<Inode> {
    (b.len() >= 160).then(|| Inode {
        size: le64(b, 16),
        links: le32(b, 40),
        mode: le32(b, 52),
        mtime: le64(b, 136) as i64,
        born: (le64(b, 148), le32(b, 156)),
    })
}

/// All that is known about one inode number in one tree, newest version of each part.
#[derive(Default)]
struct Item {
    inode: Option<(u64, Inode)>,
    name: Option<(u64, u64, String)>,
    /// By file offset: (generation, item)
    extents: BTreeMap<u64, (u64, Vec<u8>)>,
}

/// Trees of one filesystem, current or former.
#[derive(Default)]
struct Files {
    items: BTreeMap<(u64, u64), Item>,
    /// tree -> (generation, parent tree, folder, name)
    subvolumes: HashMap<u64, (u64, u64, u64, String)>,
}

fn text(b: &[u8], at: usize, n: usize) -> Option<String> {
    let s = b.get(at..at + n)?;
    (n > 0 && !s.contains(&0) && !s.contains(&b'/')).then(|| String::from_utf8_lossy(s).into_owned())
}

fn is_file_tree(id: u64) -> bool {
    id == FS_TREE || (FIRST_DIR..1 << 63).contains(&id)
}

impl Files {
    /// `tree` is the one being walked, or the node's owner for stale nodes.
    fn add(&mut self, node: &Node, tree: u64) {
        let gen = node.generation();
        for ((id, kind, off), b) in node.items() {
            if kind == 144 && tree == 1 && b.len() > 18 {
                // Where a subvolume is attached.
                if let Some(name) = text(b, 18, le16(b, 16) as usize) {
                    let e = self.subvolumes.entry(id).or_default();
                    if gen >= e.0 {
                        *e = (gen, off, le64(b, 0), name);
                    }
                }
            }
            if !is_file_tree(tree) || !matches!(kind, 1 | 12 | 13 | 108) {
                continue;
            }
            let e = self.items.entry((tree, id)).or_default();
            match kind {
                1 => {
                    // An inode without links is on its way out; keep the version before.
                    if let Some(i) = inode(b).filter(|i| i.links > 0 && e.inode.as_ref().is_none_or(|o| gen >= o.0)) {
                        e.inode = Some((gen, i));
                    }
                }
                12 | 13 => {
                    let (parent, at, len) = match kind {
                        12 if b.len() > 10 => (off, 10, le16(b, 8)),
                        13 if b.len() > 18 => (le64(b, 0), 18, le16(b, 16)),
                        _ => continue,
                    };
                    if let Some(n) = text(b, at, len as usize).filter(|_| e.name.as_ref().is_none_or(|o| gen >= o.0)) {
                        e.name = Some((gen, parent, n));
                    }
                }
                _ => {
                    if b.len() > 21 && e.extents.get(&off).is_none_or(|o| gen >= o.0) {
                        e.extents.insert(off, (gen, b.to_vec()));
                    }
                }
            }
        }
    }

    fn folders(&self) -> HashMap<u64, Tree> {
        let mut trees: HashMap<u64, Tree> = HashMap::new();
        for ((tree, id), i) in &self.items {
            if let Some((_, parent, name)) = &i.name {
                if i.inode.as_ref().is_none_or(|n| n.1.mode >> 12 == 4) {
                    trees.entry(*tree).or_default().dirs.insert(*id, (name.clone(), *parent));
                }
            }
        }
        trees
    }

    fn path(&self, trees: &HashMap<u64, Tree>, tree: u64, dir: u64, depth: u32) -> String {
        let inner = match trees.get(&tree) {
            Some(t) => t.path(dir, FIRST_DIR),
            None => String::new(),
        };
        if tree == FS_TREE || depth == 0 {
            return inner;
        }
        let outer = match self.subvolumes.get(&tree) {
            Some((_, parent, at, name)) => {
                let up = self.path(trees, *parent, *at, depth - 1);
                if up.is_empty() { name.clone() } else { format!("{up}/{name}") }
            }
            None => format!("Subvolume {tree}"),
        };
        if inner.is_empty() { outer } else { format!("{outer}/{inner}") }
    }
}

/// Everything read from one filesystem id.
#[derive(Default)]
struct Found {
    files: Files,
    chunks: BTreeMap<u64, (u64, Chunk)>,
}

struct Ctx<'a> {
    src: &'a Source,
    sb: &'a Super,
    ctrl: &'a Ctrl,
    used: HashSet<u64>,
}

impl Ctx<'_> {
    /// Visits the leaves of the tree at logical address `root`.
    fn walk(&mut self, chunks: &[Chunk], root: u64, leaf: &mut dyn FnMut(&Node)) {
        let mut todo = vec![(root, 8)];
        let mut seen = HashSet::new();
        while let Some((at, depth)) = todo.pop() {
            if self.ctrl.is_cancelled() || !seen.insert(at) {
                continue;
            }
            let Some(pos) = self.sb.map(chunks, at) else { continue };
            let Some(n) = self.sb.node_at(self.src, pos).filter(|n| n.level() < depth) else { continue };
            self.used.insert(pos);
            if n.level() == 0 {
                leaf(&n);
            } else {
                todo.extend(n.children().map(|c| (c, n.level())));
            }
        }
    }
}

fn sorted(mut c: Vec<Chunk>) -> Vec<Chunk> {
    c.sort_by_key(|c| c.logical);
    c.dedup_by_key(|c| c.logical);
    c
}

pub fn scan(src: &Source, sb: &Super, loose: &[u64], ctrl: &Ctrl) -> FsScan {
    let mut out = FsScan::default();
    let mut ctx = Ctx { src, sb, ctrl, used: HashSet::new() };
    let mut chunks = sorted(sb.chunks.clone());
    let mut more = chunks.clone();
    ctx.walk(&chunks, sb.chunk_root, &mut |n| {
        more.extend(n.items().filter(|(k, b)| k.1 == 228 && b.len() >= 80).filter_map(|(k, b)| chunk(k.2, b, sb.device)))
    });
    chunks = sorted(more);

    // The current state.
    let mut now = Files::default();
    let mut roots: BTreeMap<u64, u64> = BTreeMap::new();
    ctx.walk(&chunks, sb.root, &mut |n| {
        now.add(n, 1);
        for ((id, kind, _), b) in n.items() {
            // Roots without references belong to subvolumes being deleted.
            if kind == 132 && b.len() >= 220 && (!is_file_tree(id) || id == FS_TREE || le32(b, 216) > 0) {
                roots.insert(id, le64(b, 176));
            }
        }
    });
    let intact = !roots.is_empty();
    for (&id, &at) in roots.iter().filter(|(&id, _)| is_file_tree(id)) {
        ctx.walk(&chunks, at, &mut |n| now.add(n, id));
    }
    if ctrl.should_stop() {
        return out;
    }
    let mut alloc = RangeSet::default();
    let mut counted = false;
    if let Some(&at) = roots.get(&2) {
        ctx.walk(&chunks, at, &mut |n| {
            for ((id, kind, len), _) in n.items().filter(|(k, _)| matches!(k.1, 168 | 169)) {
                counted = true;
                if let Some(p) = sb.map(&chunks, id) {
                    alloc.push(p, if kind == 169 { sb.node as u64 } else { len });
                }
            }
        });
    }

    // Stale nodes: all of the space set aside for metadata, and what the sweep found.
    let mut old: HashMap<Uuid, Found> = HashMap::new();
    let mut done: HashSet<u64> = HashSet::new();
    let mut take = |pos: u64, b: Vec<u8>, used: &HashSet<u64>| {
        if used.contains(&pos) || !looks_like_leaf(&b) || !done.insert(pos) {
            return;
        }
        let Some(n) = sb.parse_node(b) else { return };
        let f = old.entry(n.fsid()).or_default();
        f.files.add(&n, n.owner());
        for ((id, kind, off), b) in n.items() {
            let c = match kind {
                228 if b.len() >= 80 => chunk(off, b, sb.device),
                // The device tree says the same from the other side.
                204 if b.len() >= 32 && id == sb.device => {
                    Some(Chunk { logical: le64(b, 16), len: le64(b, 24), physical: off, data: true })
                }
                _ => None,
            };
            if let Some(c) = c {
                let e = f.chunks.entry(c.logical).or_insert((0, c));
                if n.generation() >= e.0 {
                    *e = (n.generation(), c);
                }
            }
        }
    };
    let mut buf = vec![0; 4 << 20];
    for c in chunks.iter().filter(|c| !c.data) {
        for p in (0..c.len).step_by(buf.len()) {
            if ctrl.should_stop() {
                break;
            }
            let at = sb.start.saturating_add(c.physical).saturating_add(p);
            let n = src.read_at(at, &mut buf[..(c.len - p).min(4 << 20) as usize]);
            for (i, b) in buf[..n].chunks_exact(sb.node).enumerate() {
                take(at + (i * sb.node) as u64, b.to_vec(), &ctx.used);
            }
        }
    }
    for &at in loose {
        let mut b = vec![0; sb.node];
        src.read_at(at, &mut b);
        take(at, b, &ctx.used);
    }

    let trees = now.folders();
    let mut born: HashSet<(u64, (u64, u32))> = HashSet::new();
    let make = |files: &Files, trees: &HashMap<u64, Tree>, chunks: &[Chunk], key: &(u64, u64), item: &Item, origin| {
        let (_, i) = item.inode.as_ref()?;
        if i.mode >> 12 != 8 || i.size == 0 || i.size > 1 << 50 {
            return None;
        }
        let (name, dir) = match &item.name {
            Some((_, parent, n)) => (n.clone(), files.path(trees, key.0, *parent, 8)),
            None => (format!("inode_{}", key.1), "Name unknown".to_string()),
        };
        let mut f = FoundFile::new(name, dir, i.size, Vec::new(), origin);
        f.modified = Some(i.mtime).filter(|&t| t > 0 && t < 1 << 34);
        contents(sb, chunks, item, &mut f)?;
        Some(f)
    };
    for (key, item) in &now.items {
        if let Some((_, i)) = &item.inode {
            born.insert((key.1, i.born));
            out.files.extend(make(&now, &trees, &chunks, key, item, Origin::Existing(FsKind::Btrfs)));
        }
    }
    for (id, found) in &mut old {
        let current = *id == sb.fsid;
        let map: Vec<Chunk> = found.chunks.values().map(|c| c.1).collect();
        let map = if current { sorted(chunks.iter().copied().chain(map).collect()) } else { map };
        if current {
            // Folders that still exist go by their current name.
            for (k, v) in &now.items {
                if v.inode.as_ref().is_some_and(|i| i.1.mode >> 12 == 4) {
                    if let Some(n) = &v.name {
                        found.files.items.entry(*k).or_default().name = Some(n.clone());
                    }
                }
            }
            for (k, v) in &now.subvolumes {
                found.files.subvolumes.insert(*k, v.clone());
            }
        }
        let trees = found.files.folders();
        let origin = if current && intact { Origin::Deleted(FsKind::Btrfs) } else { Origin::Lost(FsKind::Btrfs) };
        // Snapshots repeat their files; one copy is enough.
        let mut twice = HashSet::new();
        for (key, item) in &found.files.items {
            let Some((_, i)) = &item.inode else { continue };
            if current && born.contains(&(key.1, i.born)) || !twice.insert((key.1, i.born, i.size)) {
                continue;
            }
            out.files.extend(make(&found.files, &trees, &map, key, item, origin));
        }
    }
    if intact && counted {
        for c in COPIES.iter().filter(|&&c| c < sb.size) {
            alloc.push(sb.start + c, 4096);
        }
        alloc.normalize();
        out.allocated = Some(alloc);
    }
    out
}

/// Fills in where the content is. `None` if nothing of it can be located.
fn contents(sb: &Super, chunks: &[Chunk], item: &Item, f: &mut FoundFile) -> Option<()> {
    let codec = |n: u8| match n {
        0 => Some(Codec::None),
        1 => Some(Codec::Zlib),
        2 => Some(Codec::Lzo),
        3 => Some(Codec::Zstd),
        _ => None,
    };
    let mut any = false;
    let mut end = 0u64;
    for (&at, (_, b)) in &item.extents {
        if at >= f.size {
            break;
        }
        let (full, packing, kind) = (le64(b, 8), codec(b[16])?, b[20]);
        if kind == 0 {
            // Small files sit in the tree itself.
            if at != 0 || full > 1 << 20 {
                return None;
            }
            let mut d = if packing == Codec::None { b[21..].to_vec() } else { unpack(packing, &b[21..], full as usize) };
            d.resize(f.size.min(1 << 20) as usize, 0);
            f.inline = Some(d);
            return Some(());
        }
        if b.len() < 53 {
            return None;
        }
        let (disk, packed, skip, len) = (le64(b, 21), le64(b, 29), le64(b, 37), le64(b, 45));
        // Versions of different age may overlap; the earlier one in the file wins.
        let cut = end.saturating_sub(at);
        if len <= cut || kind != 1 || disk == 0 {
            continue;
        }
        let (at, skip, len) = (at + cut, skip.checked_add(cut)?, (len - cut).min(f.size - at - cut.min(f.size - at)));
        if len == 0 {
            continue;
        }
        end = at + len;
        let Some(offset) = sb.map(chunks, disk) else {
            f.note = crate::i18n::mark("Part of its content lies on another device or cannot be located").into();
            continue;
        };
        if packing != Codec::None && (packed > 1 << 20 || full > 1 << 20) || skip > 1 << 50 {
            return None;
        }
        any = true;
        f.pieces.push(Piece { at, len, offset, packed, full, skip, codec: packing });
        let used = if packing == Codec::None { Extent { offset: offset.saturating_add(skip), len } } else { Extent { offset, len: packed } };
        f.extents.push(used);
    }
    if !any {
        return None;
    }
    if f.pieces.iter().all(|p| p.codec == Codec::None) {
        // Nothing to unpack: ordinary extents will do.
        let mut b = super::ExtentBuilder::new(f.size);
        let mut next = 0;
        for p in std::mem::take(&mut f.pieces) {
            b.push(SPARSE, p.at - next);
            b.push(p.offset.saturating_add(p.skip), p.len);
            next = p.at + p.len;
        }
        b.push(SPARSE, u64::MAX);
        f.extents = b.out;
    }
    Some(())
}

/// Unpacks an extent; whatever cannot be read is zero.
pub fn unpack(codec: Codec, b: &[u8], full: usize) -> Vec<u8> {
    let full = full.min(1 << 20);
    let mut out = Vec::with_capacity(full);
    match codec {
        Codec::None => out.extend(b),
        Codec::Zlib => {
            let _ = flate2::read::ZlibDecoder::new(b).take(full as u64).read_to_end(&mut out);
        }
        Codec::Zstd => {
            if let Ok(d) = ruzstd::decoding::StreamingDecoder::new(b) {
                let _ = d.take(full as u64).read_to_end(&mut out);
            }
        }
        Codec::Lzo => {
            // Total length, then segments that each hold one 4 KiB sector.
            let end = if b.len() >= 4 { (le32(b, 0) as usize).min(b.len()) } else { 0 };
            let mut p = 4;
            while p + 4 <= end && out.len() < full {
                // A segment header never crosses a sector boundary.
                if 4096 - p % 4096 < 4 {
                    p = p.next_multiple_of(4096);
                    continue;
                }
                let n = le32(b, p) as usize;
                let Some(seg) = b.get(p + 4..p + 4 + n).filter(|_| n > 0) else { break };
                let start = out.len();
                lzo1x(seg, &mut out, start + 4096);
                out.resize(start + 4096, 0);
                p += 4 + n;
            }
        }
    }
    out.resize(full, 0);
    out
}

/// LZO1X decompression, appending to `out` up to `limit` bytes in total.
fn lzo1x(b: &[u8], out: &mut Vec<u8>, limit: usize) -> Option<()> {
    let base = out.len();
    let mut p = 0;
    let mut next = || {
        let x = b.get(p).copied();
        p += 1;
        x
    };
    // Lengths beyond the field continue in zero bytes worth 255 each.
    fn long(first: usize, mask: usize, next: &mut dyn FnMut() -> Option<u8>) -> Option<usize> {
        if first != 0 {
            return Some(first);
        }
        let mut n = mask;
        loop {
            match next()? {
                0 => n = n.checked_add(255)?,
                x => return Some(n + x as usize),
            }
        }
    }
    // Number of literals just copied, which changes the meaning of short codes.
    let mut state = 0;
    let mut op = next()? as usize;
    if op > 17 {
        let n = op - 17;
        for _ in 0..n {
            out.push(next()?);
        }
        state = n.min(4);
        op = next()? as usize;
    }
    loop {
        let (dist, len, tail);
        if op < 16 {
            if state == 0 {
                let n = long(op, 15, &mut next)? + 3;
                if out.len() + n > limit {
                    return None;
                }
                for _ in 0..n {
                    out.push(next()?);
                }
                state = 4;
                op = next()? as usize;
                continue;
            }
            let h = next()? as usize;
            tail = op & 3;
            (dist, len) = if state == 4 { ((h << 2) + (op >> 2) + 2049, 3) } else { ((h << 2) + (op >> 2) + 1, 2) };
        } else if op >= 64 {
            let h = next()? as usize;
            tail = op & 3;
            (dist, len) = ((h << 3) + (op >> 2 & 7) + 1, (op >> 5) + 1);
        } else {
            let far = op < 32;
            len = if far { long(op & 7, 7, &mut next)? } else { long(op & 31, 31, &mut next)? } + 2;
            let d = next()? as usize | (next()? as usize) << 8;
            tail = d & 3;
            dist = if far { ((op & 8) << 11) + (d >> 2) + 16384 } else { (d >> 2) + 1 };
            if far && dist == 16384 {
                return Some(());
            }
        }
        if dist > out.len() - base || out.len() + len + tail > limit {
            return None;
        }
        for _ in 0..len {
            out.push(out[out.len() - dist]);
        }
        for _ in 0..tail {
            out.push(next()?);
        }
        state = tail;
        op = next()? as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_reference() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
    }

    #[test]
    fn unpacking_survives_garbage() {
        let mut x = 7u64;
        for n in 0..4000 {
            let b: Vec<u8> = (0..n % 300)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            let mut out = vec![1, 2, 3];
            lzo1x(&b, &mut out, 4099);
            assert!(out.len() <= 4099 + 255);
            for c in [Codec::Zlib, Codec::Lzo, Codec::Zstd] {
                assert_eq!(unpack(c, &b, 8192).len(), 8192);
            }
        }
    }
}
