use crate::carve::Carver;
use crate::cur::Cur;
use crate::custom::Signature;
use crate::formats::{check, header_matches, Check, LOOKAHEAD};
use crate::fs::{self, Fs, Loose, Volume};
use crate::i18n::mark;
use crate::mend::Mender;
use crate::model::*;
use crate::partition;
use crate::ranges::RangeSet;
use crate::source::{Data, FileData, Source, Window};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// Filesystem metadata only.
    Quick,
    /// Metadata, then every sector: carving and leftovers of older filesystems.
    Deep,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Options {
    pub mode: Mode,
    /// Byte range of the source to examine.
    pub start: u64,
    pub len: u64,
    /// Also list files that are not deleted and carve space in use.
    pub include_existing: bool,
    pub keep_partial: bool,
    pub categories: Vec<Category>,
    /// Distance between positions tested for file headers.
    pub step: u64,
    #[serde(skip)]
    pub custom: Vec<Signature>,
}

impl Options {
    pub fn new(mode: Mode, src: &Source) -> Self {
        Options {
            mode,
            start: 0,
            len: src.size,
            include_existing: false,
            keep_partial: true,
            categories: Category::ALL.to_vec(),
            step: 512,
            custom: Vec::new(),
        }
    }
}

/// Positions noted during the sweep, interpreted once it is over.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Hits {
    mft: Vec<u64>,
    fat: Vec<u64>,
    #[serde(default)]
    fat_more: Vec<u64>,
    exfat: Vec<u64>,
    #[serde(default, flatten)]
    loose: Loose,
    boot: Vec<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanResult {
    pub options: Options,
    pub volumes: Vec<Volume>,
    pub files: Vec<FoundFile>,
    /// How far the sweep got; equals the end of the range when finished.
    pub position: u64,
    pub finished: bool,
    pub bad_bytes: u64,
    /// Carved files and hits so far, needed to continue an interrupted scan.
    #[serde(default)]
    carved: Vec<FoundFile>,
    #[serde(default)]
    hits: Hits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Filesystem,
    Sweep,
    Rebuild,
    Check,
    Mend,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Filesystem => mark("Reading file system"),
            Phase::Sweep => mark("Searching every sector"),
            Phase::Rebuild => mark("Rebuilding lost folders"),
            Phase::Check => mark("Checking file contents"),
            Phase::Mend => mark("Rejoining fragmented files"),
        }
    }
}

pub enum Event {
    Phase(Phase),
    /// `done` and `total` count bytes in the sweep and files in the check.
    Progress { done: u64, total: u64, bad: u64 },
    /// Preliminary result; the final list replaces all of these.
    Found(Vec<FoundFile>),
}

pub fn run(src: &Source, opts: &Options, ctrl: &Ctrl, resume: Option<ScanResult>, emit: &mut dyn FnMut(Event)) -> Result<ScanResult> {
    let end = opts.start.saturating_add(opts.len).min(src.size);
    ensure!(opts.start < end, "the selected range is outside the disk");
    ensure!(opts.step >= 1 && opts.step <= 1 << 20, "invalid alignment");

    emit(Event::Phase(Phase::Filesystem));
    let volumes = find_volumes(src, opts.start, end);
    let mut named = Vec::new();
    let mut alloc = RangeSet::default();
    let mut handled = RangeSet::default();
    for v in &volumes {
        let mut s = v.scan(src, &Loose::default(), ctrl);
        fs::restore_recycled_names(src, &mut s.files);
        merge(&mut alloc, s.allocated);
        merge(&mut handled, Some(s.handled));
        named.extend(s.files.into_iter().map(|mut f| {
            if let Origin::Existing(k) = f.origin {
                if fs::in_trash(&f.dir) || f.dir.split('/').next() == Some("Recycle Bin") {
                    f.origin = Origin::Deleted(k);
                    f.chance = Chance::High;
                    f.note = mark("Still in the recycle bin").into();
                }
            }
            f
        }));
    }
    alloc.normalize();
    handled.normalize();
    // Known positions of all current files, listed or not.
    let mut existing = HashSet::new();
    for f in named.iter().filter(|f| fs::is_existing(f)) {
        existing.extend(f.first_offset());
    }
    // Damaged finds are shown if wanted and large enough to be of use.
    let presentable = |f: &FoundFile| f.chance >= Chance::Medium || opts.keep_partial && f.size >= 4096;
    let wanted = |f: &FoundFile| {
        (opts.include_existing || !fs::is_existing(f)) && opts.categories.contains(&f.category)
    };
    named.retain(wanted);
    let mut next_id = 0;
    let mut number = |files: &mut [FoundFile]| {
        for f in files {
            f.id = next_id;
            next_id += 1;
        }
    };
    number(&mut named);
    emit(Event::Found(named.clone()));

    let (mut position, mut carved, mut hits) = (opts.start, Vec::new(), Hits::default());
    if let Some(r) = resume {
        (position, carved, hits) = (r.position.clamp(opts.start, end), r.carved, r.hits);
        number(&mut carved);
        emit(Event::Found(carved.iter().filter(|f| presentable(f)).cloned().collect()));
    }
    let mut lost = Vec::new();
    let mut known: Vec<Volume> = volumes.iter().map(Fs::volume).collect();
    if opts.mode == Mode::Deep && !ctrl.is_cancelled() {
        emit(Event::Phase(Phase::Sweep));
        let skip = if opts.include_existing { RangeSet::default() } else { alloc.clone() };
        let carver = Carver::new(&opts.categories, &opts.custom);
        position = sweep(src, opts, end, position, ctrl, &carver, &skip, &handled, &mut hits, &mut |mut f, pos| {
            if let Some(f) = &mut f {
                number(std::slice::from_mut(f));
                carved.push(f.clone());
                if presentable(f) {
                    emit(Event::Found(vec![f.clone()]));
                }
            } else {
                emit(Event::Progress { done: pos - opts.start, total: end - opts.start, bad: src.bad_bytes() });
            }
        });
        // A stopped scan still gets its leftovers interpreted, so use a fresh control.
        emit(Event::Phase(Phase::Rebuild));
        lost = rebuild(src, &volumes, &hits, handled, &mut known);
        lost.retain(wanted);
        number(&mut lost);
        emit(Event::Found(lost.clone()));
    }

    emit(Event::Phase(Phase::Check));
    let mut files = named;
    files.extend(lost);
    let total = files.len() as u64;
    for (i, f) in files.iter_mut().enumerate() {
        assess(src, f, &alloc, ctrl);
        if i % 64 == 0 {
            emit(Event::Progress { done: i as u64, total, bad: src.bad_bytes() });
        }
    }
    let mut whole = carved.clone();
    if opts.mode == Mode::Deep && !ctrl.is_cancelled() {
        emit(Event::Phase(Phase::Mend));
        rejoin(src, &mut files, &mut whole, &alloc, &known, ctrl, &mut |done, total| {
            emit(Event::Progress { done, total, bad: src.bad_bytes() })
        });
    }
    whole.retain(presentable);
    let files = deduplicate(files, &whole, &existing);
    let finished = !ctrl.is_cancelled() && (opts.mode == Mode::Quick || position >= end);
    Ok(ScanResult {
        options: opts.clone(),
        volumes: known,
        files,
        position,
        finished,
        bad_bytes: src.bad_bytes(),
        carved: if finished { Vec::new() } else { carved },
        hits: if finished { Hits::default() } else { hits },
    })
}

fn merge(into: &mut RangeSet, from: Option<RangeSet>) {
    from.iter().flat_map(|r| r.iter()).for_each(|(s, e)| into.push(s, e - s));
}

/// The volume filling the range, or those of the partition table inside it.
fn find_volumes(src: &Source, start: u64, end: u64) -> Vec<Fs> {
    if let Some(v) = fs::probe(src, start) {
        return vec![v];
    }
    let parts = partition::list(src).into_iter().filter(|p| p.start >= start && p.start < end);
    parts.filter_map(|p| fs::probe(src, p.start)).collect()
}

/// Reads the range once, front to back. `out` gets carved files and, with
/// `None`, progress. Returns the position up to which everything was examined.
#[allow(clippy::too_many_arguments)]
fn sweep(
    src: &Source,
    opts: &Options,
    end: u64,
    from: u64,
    ctrl: &Ctrl,
    carver: &Carver,
    skip: &RangeSet,
    handled: &RangeSet,
    hits: &mut Hits,
    out: &mut dyn FnMut(Option<FoundFile>, u64),
) -> u64 {
    const CHUNK: usize = 4 << 20;
    let mut buf = vec![0u8; CHUNK + LOOKAHEAD];
    let mut pos = from;
    let mut carve_from = from;
    // Next position where the "in use" state has to be looked up again.
    let mut recheck = 0;
    'chunks: while pos < end {
        if ctrl.should_stop() {
            break;
        }
        out(None, pos);
        let have = src.read_at(pos, &mut buf[..((end - pos) as usize).min(CHUNK + LOOKAHEAD)]);
        let n = have.min(CHUNK);
        if n == 0 {
            break;
        }
        let mut i = 0;
        while i < n {
            let p = pos + i as u64;
            if p >= recheck {
                if let Some(e) = skip.end_if_contains(p) {
                    // Jump over space in use, staying on the grid.
                    let e = opts.start + (e - opts.start).next_multiple_of(opts.step);
                    if e >= pos + n as u64 {
                        pos = e.min(end);
                        continue 'chunks;
                    }
                    i = (e - pos) as usize;
                    continue;
                }
                recheck = skip.next_start(p).unwrap_or(u64::MAX);
            }
            let b = &buf[i..have];
            if (p - opts.start) % 512 == 0 {
                let s = &b[..b.len().min(512)];
                if fs::ntfs::looks_like_record(s) {
                    hits.mft.push(p);
                } else if fs::fat::looks_like_dir(s) {
                    hits.fat.push(p);
                } else if fs::fat::looks_like_entries(s) {
                    if !handled.contains(p) {
                        hits.fat_more.push(p);
                    }
                } else if fs::looks_like_boot(s) {
                    hits.boot.push(p);
                } else if fs::ext::looks_like_dir(s) {
                    hits.loose.ext.push(p);
                } else if fs::xfs::looks_like_meta(s) {
                    hits.loose.xfs.push(p);
                } else if (p - opts.start) % 4096 == 0 && fs::btrfs::looks_like_leaf(b) {
                    hits.loose.btrfs.push(p);
                } else if fs::hfs::looks_like_leaf(b) {
                    hits.loose.hfs.push(p);
                } else if s.len() == 512 && fs::exfat::looks_like_dir(s) && !handled.contains(p) {
                    hits.exfat.push(p);
                }
            }
            if p >= carve_from {
                let w = Window { src, start: p, len: end - p, ctrl: Some(ctrl) };
                if let Some(c) = carver.identify(b, &w) {
                    if ctrl.is_cancelled() {
                        // The parser may have been cut short; redo it on resume.
                        return p;
                    }
                    if c.complete {
                        carve_from = p + c.size;
                    }
                    // Short beginnings are kept for the attempt to find the rest.
                    if c.complete || opts.keep_partial && c.size >= 4096 || crate::mend::supports(&c.ext) {
                        out(Some(carved_file(p, c)), p);
                    }
                }
            }
            i += opts.step as usize;
        }
        pos += i as u64;
    }
    let pos = pos.min(end);
    out(None, pos);
    pos
}

fn carved_file(pos: u64, c: crate::formats::Carved) -> FoundFile {
    let stem = c.title.unwrap_or_else(|| format!("f{:09}", pos / 512));
    let name = crate::util::safe_component(&format!("{stem}.{}", c.ext));
    let mut f = FoundFile::new(
        name,
        format!("Found by content/{}", c.ext),
        c.size,
        vec![Extent { offset: pos, len: c.size }],
        Origin::Carved,
    );
    f.modified = c.modified;
    if c.complete {
        f.chance = Chance::High;
        f.note = mark("Structure is complete; the original name is unknown").into();
    } else {
        f.chance = Chance::Low;
        f.note = DAMAGED.into();
    }
    f
}

/// Interprets metadata hits that no current filesystem accounts for.
fn rebuild(src: &Source, volumes: &[Fs], hits: &Hits, mut handled: RangeSet, known: &mut Vec<Volume>) -> Vec<FoundFile> {
    let ctrl = Ctrl::default();
    let mut out = Vec::new();
    let mut geos: Vec<Fs> = Vec::new();
    for &h in &hits.boot {
        for g in fs::from_boot_hit(src, h) {
            if !geos.contains(&g) {
                geos.push(g);
            }
        }
    }
    // Volumes that are not (any longer) in the partition table.
    for g in &geos {
        let v = g.volume();
        let dup = known.iter().any(|k| k.start == v.start && k.kind == v.kind);
        if dup || v.start.saturating_add(v.size) > src.size.saturating_add(1 << 20) || !g.verify(src) {
            continue;
        }
        let mut s = g.scan(src, &hits.loose, &ctrl);
        if s.files.is_empty() {
            continue;
        }
        fs::restore_recycled_names(src, &mut s.files);
        for f in &mut s.files {
            f.origin = Origin::Lost(v.kind);
        }
        out.extend(s.files);
        merge(&mut handled, Some(s.handled));
        known.push(v);
    }
    // Second look at current volumes, now with the pieces found on the way.
    for g in volumes {
        let found = match g {
            Fs::Ext(_) => &hits.loose.ext,
            Fs::Xfs(_) => &hits.loose.xfs,
            Fs::Btrfs(_) => &hits.loose.btrfs,
            Fs::Hfs(_) => &hits.loose.hfs,
            _ => continue,
        };
        if !found.is_empty() {
            let mut files = g.scan(src, &hits.loose, &ctrl).files;
            files.retain(|f| !fs::is_existing(f));
            out.extend(files);
        }
    }
    handled.normalize();
    geos.extend(volumes.iter().cloned());
    let rest = |v: &[u64]| -> Vec<u64> { v.iter().copied().filter(|&p| !handled.contains(p)).collect() };

    let mft = rest(&hits.mft);
    if !mft.is_empty() {
        let mut v: Vec<Volume> = geos.iter().filter(|g| matches!(g, Fs::Ntfs(_))).map(Fs::volume).collect();
        // Without any boot sector: assume the old volume began where one begins now.
        let mut starts: Vec<u64> = volumes.iter().map(|g| g.volume().start).collect();
        starts.extend(partition::list(src).iter().map(|p| p.start));
        starts.extend([0, 1 << 20, 63 * 512]);
        v.extend(starts.into_iter().map(|start| Volume { kind: FsKind::Ntfs, start, size: 0, cluster: 4096, label: String::new() }));
        let mut files = fs::guarded(|| fs::ntfs::resolve_lost(src, &mft, &v, &ctrl));
        fs::restore_recycled_names(src, &mut files);
        out.extend(files);
    }
    let dirs = rest(&hits.fat);
    let more = rest(&hits.fat_more);
    if !dirs.is_empty() || !more.is_empty() {
        let g: Vec<_> = geos.iter().filter_map(|g| if let Fs::Fat(g) = g { Some(g.clone()) } else { None }).collect();
        out.extend(fs::guarded(|| fs::fat::resolve_lost(src, &dirs, &more, &g, &ctrl)));
    }
    let sets = rest(&hits.exfat);
    if !sets.is_empty() {
        let g: Vec<_> = geos.iter().filter_map(|g| if let Fs::ExFat(g) = g { Some(g.clone()) } else { None }).collect();
        out.extend(fs::guarded(|| fs::exfat::resolve_lost(src, &sets, &g, &ctrl)));
    }
    out
}

/// Rates a file by looking at what is really stored in its place now.
fn assess(src: &Source, f: &mut FoundFile, alloc: &RangeSet, ctrl: &Ctrl) {
    if !f.note.is_empty() && !fs::is_existing(f) {
        // Recycle bin entries are intact; encrypted files cannot be judged.
        if f.chance != Chance::High {
            f.chance = Chance::Low;
        }
        return;
    }
    let (chance, note) = judge(src, f, alloc, ctrl);
    f.chance = chance;
    if f.note.is_empty() {
        f.note = note.into();
    }
}

const DAMAGED: &str = mark("Damaged or fragmented; only the readable beginning is recovered");
const FRAGMENTED: &str = mark("Partly overwritten or fragmented");

/// Puts fragmented files together again whose block lists are gone: carved
/// ones, and FAT files, of which only the first cluster is recorded.
fn rejoin(
    src: &Source,
    named: &mut [FoundFile],
    carved: &mut [FoundFile],
    alloc: &RangeSet,
    volumes: &[Volume],
    ctrl: &Ctrl,
    progress: &mut dyn FnMut(u64, u64),
) {
    // The markers of a JPEG may look right although its middle belongs to
    // another one. Decoding tells, and is spread over all processors.
    {
        let doubtful: Vec<&mut FoundFile> = named
            .iter_mut()
            .filter(|f| matches!(f.origin, Origin::Deleted(k) | Origin::Lost(k) if matches!(k, FsKind::Fat | FsKind::ExFat)))
            .chain(carved.iter_mut())
            .filter(|f| f.chance == Chance::High && matches!(f.ext.as_str(), "jpg" | "jpeg"))
            .collect();
        let total = doubtful.len();
        let queue = Mutex::new(doubtful.into_iter());
        let done = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let work = || loop {
                let Some(f) = queue.lock().unwrap().next().filter(|_| !ctrl.should_stop()) else { return };
                let bad = fs::guarded(|| crate::mend::decodes(&FileData::new(src, f)) == Some(false));
                if bad && !ctrl.is_cancelled() {
                    f.chance = Chance::Low;
                    f.note = if f.origin == Origin::Carved { DAMAGED } else { FRAGMENTED }.into();
                }
                done.fetch_add(1, Relaxed);
            };
            let n = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
            let threads: Vec<_> = (0..n).map(|_| s.spawn(work)).collect();
            while threads.iter().any(|t| !t.is_finished()) {
                progress(done.load(Relaxed) as u64, total as u64);
                std::thread::sleep(Duration::from_millis(if total < 20 { 2 } else { 50 }));
            }
        });
    }
    let mut taken = alloc.clone();
    for f in named.iter().filter(|f| !fs::is_existing(f)).chain(carved.iter()).filter(|f| f.chance == Chance::High) {
        f.extents.iter().filter(|e| e.offset != SPARSE).for_each(|e| taken.push(e.offset, e.len));
    }
    taken.normalize();
    let mut mender = Mender { src, taken, ctrl, limit: Duration::from_secs(6) };
    let guesses = |f: &FoundFile| match f.origin {
        Origin::Carved => f.chance < Chance::High,
        Origin::Deleted(k) | Origin::Lost(k) => matches!(k, FsKind::Fat | FsKind::ExFat) && f.note == FRAGMENTED,
        _ => false,
    };
    let todo: Vec<&mut FoundFile> =
        named.iter_mut().chain(carved).filter(|f| guesses(f) && crate::mend::supports(&f.ext)).collect();
    let total = todo.len() as u64;
    // Thousands of hopeless cases must not hold up the result for hours.
    let until = Instant::now() + Duration::from_secs(600);
    for (i, f) in todo.into_iter().enumerate() {
        progress(i as u64, total);
        if ctrl.should_stop() || Instant::now() > until {
            return;
        }
        let Some(start) = f.first_offset().filter(|&s| !mender.taken.contains(s)) else { continue };
        let inside = |v: &&Volume| v.start <= start && start - v.start < v.size && v.cluster >= 512;
        let cluster = volumes.iter().filter(inside).map(|v| v.cluster).min().unwrap_or(4096);
        let Some(mut ex) = fs::guarded(|| mender.mend(start, &f.ext, cluster)) else { continue };
        let size: u64 = ex.iter().map(|e| e.len).sum();
        if f.origin != Origin::Carved {
            // The recorded size wins; some programs append data of their own.
            if size > f.size || f.size - size > 1 << 20 {
                continue;
            }
            if let Some(l) = ex.last_mut() {
                l.len += f.size - size;
            }
        } else {
            f.size = size;
            let whole = FoundFile { extents: ex.clone(), ..f.clone() };
            let d = FileData::new(src, &whole);
            let mut head = vec![0; 16];
            d.read_at(0, &mut head);
            // Office documents are recognised only when complete.
            let ext = crate::formats::FORMATS.iter().filter(|x| x.matches(&head)).find_map(|x| x.identify(&Cur::new(&d)));
            if let Some(r) = ext.filter(|r| r.complete && r.ext != f.ext) {
                f.name = f.name.trim_end_matches(&f.ext).to_string() + &r.ext;
                f.dir = format!("Found by content/{}", r.ext);
                f.category = Category::of_ext(&r.ext);
                f.ext = r.ext;
            }
        }
        for e in &ex {
            mender.taken.push(e.offset, e.len);
        }
        mender.taken.normalize();
        // Checksums prove a join; for JPEG the evidence is strong but statistical.
        (f.chance, f.note) = if matches!(f.ext.as_str(), "jpg" | "jpeg") {
            (Chance::Medium, mark("Was fragmented; its pieces were rejoined. Look at the picture to be sure").into())
        } else {
            (Chance::High, mark("Was fragmented; its pieces were found and rejoined").into())
        };
        f.extents = ex;
    }
}

fn judge(src: &Source, f: &FoundFile, alloc: &RangeSet, ctrl: &Ctrl) -> (Chance, &'static str) {
    if fs::is_existing(f) {
        return (Chance::High, mark("Not deleted"));
    }
    if f.inline.is_some() {
        return (Chance::High, mark("Content is stored inside the file record"));
    }
    let real: Vec<&Extent> = f.extents.iter().filter(|e| e.offset != SPARSE).collect();
    let total: u64 = real.iter().map(|e| e.len).sum();
    let reused: u64 = real.iter().map(|e| alloc.overlap(e.offset, e.len)).sum();
    if total == 0 || reused >= total {
        return (Chance::Lost, mark("Its space is in use by other files"));
    }
    let d = FileData::new(src, f);
    if d.len() < f.size {
        return (Chance::Low, mark("The end of the file lies outside the disk"));
    }
    // An all-zero start usually means the drive has discarded the data.
    let mut head = vec![0; 32768];
    let blank = [0, f.size / 2, f.size.saturating_sub(32768)].iter().all(|&o| {
        let n = d.read_at(o, &mut head);
        head[..n].iter().all(|&b| b == 0)
    });
    if blank {
        return (Chance::Lost, mark("The space is blank: erased, or discarded by the drive (TRIM)"));
    }
    // Following the whole structure of huge files takes too long; look at the header.
    let verdict = if f.size > 512 << 20 || ctrl.is_cancelled() {
        let n = d.read_at(0, &mut head);
        match header_matches(&f.ext, &head[..n]) {
            Some(false) => Check::WrongContent,
            _ => Check::Unknown,
        }
    } else {
        check(&f.ext, &Cur::new(&d))
    };
    match verdict {
        Check::WrongContent => (Chance::Lost, mark("The content does not match the file type; it was overwritten")),
        Check::Damaged => (Chance::Low, FRAGMENTED),
        _ if reused > 0 => (Chance::Low, mark("Part of its space is in use by other files")),
        Check::Intact => (Chance::High, mark("Content checked, structure is intact")),
        Check::Unknown => (Chance::Medium, mark("Space is free; content of this type cannot be checked")),
    }
}

/// Joins the methods: named entries win over carved ones for the same data.
fn deduplicate(named: Vec<FoundFile>, carved: &[FoundFile], existing: &HashSet<u64>) -> Vec<FoundFile> {
    let mut best: HashMap<(u64, u64), usize> = HashMap::new();
    let mut out: Vec<FoundFile> = Vec::with_capacity(named.len() + carved.len());
    let nameless = |f: &FoundFile| f.dir.contains("Unknown folder") || f.dir == "Name unknown";
    let rank = |f: &FoundFile| (!nameless(f), !matches!(f.origin, Origin::Lost(_)), f.chance);
    // Files kept inside metadata, or starting with a hole, have no position to compare.
    let mut unplaced = HashSet::new();
    for f in named {
        let place = f.extents.iter().map(|e| e.offset).find(|&o| o != SPARSE);
        if f.first_offset().is_none() && !unplaced.insert((f.full_path(), f.size, f.modified, place, f.inline.clone())) {
            continue;
        }
        if let Some(o) = f.first_offset() {
            match best.entry((o, f.size)) {
                std::collections::hash_map::Entry::Occupied(e) => {
                    let old = &mut out[*e.get()];
                    if rank(&f) > rank(old) {
                        *old = f;
                    }
                    continue;
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(out.len());
                }
            }
        }
        out.push(f);
    }
    let mut covered = RangeSet::default();
    for f in out.iter().filter(|f| f.chance >= Chance::Medium) {
        f.extents.iter().filter(|e| e.offset != SPARSE).for_each(|e| covered.push(e.offset, e.len));
    }
    covered.normalize();
    out.extend(
        carved.iter().filter(|c| c.first_offset().is_some_and(|o| !covered.contains(o) && !existing.contains(&o))).cloned(),
    );
    out
}
