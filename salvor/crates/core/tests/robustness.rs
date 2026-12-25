//! Feeds damaged input to every parser. A panic or a hang fails the test.
//!
//! Set `SALVOR_CORPUS` to a folder of real files (tests/corpus.py) to mutate
//! those as well, and `SALVOR_IMAGES` to a folder of filesystem images.

use salvor_core::cur::Cur;
use salvor_core::formats::FORMATS;
use salvor_core::model::Ctrl;
use salvor_core::scan::{run, Mode, Options};
use salvor_core::source::Source;
use std::io::Write;
use std::path::PathBuf;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn corrupt(b: &mut [u8], area: usize, r: &mut Rng) {
    for _ in 0..1 + r.below(6) {
        let i = r.below(area.min(b.len()));
        let v = [0, 0xff, 0x80, 0x7f, r.next() as u8][r.below(5)];
        let n = [1, 2, 4, 8][r.below(4)];
        b[i..].iter_mut().take(n).for_each(|x| *x = v);
    }
}

/// `SALVOR_ROUNDS` runs longer campaigns.
fn rounds() -> usize {
    std::env::var("SALVOR_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(25)
}

fn files(var: &str) -> Vec<Vec<u8>> {
    let Some(d) = std::env::var_os(var) else { return Vec::new() };
    std::fs::read_dir(d).unwrap().map(|e| std::fs::read(e.unwrap().path()).unwrap()).collect()
}

#[test]
fn formats_survive_garbage() {
    let mut r = Rng(42);
    for f in FORMATS {
        for _ in 0..400 {
            let mut b: Vec<u8> = (0..2048 + f.offset + r.below(4096)).map(|_| r.next() as u8).collect();
            // Small numbers make structures look plausible for longer.
            if r.below(2) == 0 {
                b.iter_mut().for_each(|x| *x &= 3);
            }
            b[f.offset..f.offset + f.magic.len()].copy_from_slice(f.magic);
            (f.parse)(&Cur::new(&b));
        }
    }
}

#[test]
fn formats_survive_mutated_files() {
    let mut r = Rng(43);
    for mut orig in files("SALVOR_CORPUS") {
        orig.truncate(300_000);
        for f in FORMATS.iter().filter(|f| f.matches(&orig)) {
            for i in 0..rounds() * 5 {
                let mut b = orig.clone();
                corrupt(&mut b, if i % 2 == 0 { 1024 } else { 300_000 }, &mut r);
                b.truncate(1 + r.below(2 * b.len()).min(b.len() - 1));
                (f.parse)(&Cur::new(&b));
            }
        }
    }
}

fn tmp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("salvor-{name}-{}", std::process::id()))
}

#[test]
fn filesystems_survive_mutation() {
    // The scan contains panics of its parsers; here they must not go unnoticed.
    static PANICS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let old = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |i| {
        PANICS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        old(i);
    }));
    let mut r = Rng(44);
    let path = tmp("fuzz");
    for orig in files("SALVOR_IMAGES") {
        // Mutate only sectors that carry data.
        let used: Vec<usize> =
            orig.chunks(512).enumerate().filter(|(_, s)| s.iter().any(|&b| b != 0)).map(|(i, _)| i * 512).collect();
        for _ in 0..rounds() {
            let mut b = orig.clone();
            corrupt(&mut b, 512, &mut r);
            for _ in 0..200 {
                let s = used[r.below(used.len())];
                corrupt(&mut b[s..], 512, &mut r);
            }
            std::fs::File::create(&path).unwrap().write_all(&b).unwrap();
            let src = Source::open(&path).unwrap();
            run(&src, &Options::new(Mode::Deep, &src), &Ctrl::default(), None, &mut |_| {}).unwrap();
        }
    }
    let _ = std::fs::remove_file(path);
    assert_eq!(PANICS.load(std::sync::atomic::Ordering::Relaxed), 0);
}

/// Stopping at any point and resuming must find the same files as one go.
#[test]
fn resume_equals_uninterrupted() {
    let path = tmp("resume");
    let mut r = Rng(45);
    let mut img: Vec<u8> = Vec::new();
    for i in 0..60 {
        img.extend((0..4096 * (1 + r.below(40))).map(|_| r.next() as u8));
        // A minimal BMP: 14 + 40 byte headers, then 100x100x24 pixels.
        let size = 54 + 300 * 100u32;
        let mut b = b"BM".to_vec();
        b.extend(size.to_le_bytes());
        b.extend([0; 4]);
        b.extend(54u32.to_le_bytes());
        b.extend([40u32, 100, 100].iter().flat_map(|v| v.to_le_bytes()));
        b.extend([1, 0, 24, 0]);
        b.extend([0; 24]);
        b.extend(vec![i; 30_000]);
        b.resize(b.len().next_multiple_of(4096), 0);
        img.extend(b);
    }
    img.resize(img.len().max(20 << 20), 0);
    std::fs::write(&path, &img).unwrap();
    let src = Source::open(&path).unwrap();
    let opts = Options::new(Mode::Deep, &src);
    let whole = run(&src, &opts, &Ctrl::default(), None, &mut |_| {}).unwrap();
    assert_eq!(whole.files.len(), 60);
    assert!(whole.finished);

    let mut state = None;
    let mut rounds = 0;
    let last = loop {
        let ctrl = Ctrl::default();
        let mut events = 0;
        let res = run(&src, &opts, &ctrl, state.take(), &mut |e| {
            // Stop shortly after new carved files or progress show up.
            if let salvor_core::scan::Event::Progress { .. } = e {
                events += 1;
                if events == 3 {
                    ctrl.cancel();
                }
            }
        })
        .unwrap();
        rounds += 1;
        if res.finished {
            break res;
        }
        let ses = tmp("session");
        salvor_core::session::save(&ses, &src, &res).unwrap();
        let s = salvor_core::session::load(&ses).unwrap();
        s.verify(&src).unwrap();
        state = Some(s.result);
        std::fs::remove_file(ses).unwrap();
        assert!(rounds < 50);
    };
    assert!(rounds > 1);
    let key = |r: &salvor_core::scan::ScanResult| {
        let mut v: Vec<_> = r.files.iter().map(|f| (f.first_offset(), f.size, f.name.clone())).collect();
        v.sort();
        v
    };
    assert_eq!(key(&whole), key(&last));

    // A session tolerates small changes of a disk in use, but not another disk.
    let ses = tmp("session2");
    salvor_core::session::save(&ses, &src, &whole).unwrap();
    img[0] ^= 1;
    std::fs::write(&path, &img).unwrap();
    let saved = salvor_core::session::load(&ses).unwrap();
    saved.verify(&Source::open(&path).unwrap()).unwrap();
    img.iter_mut().for_each(|b| *b ^= 1);
    std::fs::write(&path, &img).unwrap();
    assert!(saved.verify(&Source::open(&path).unwrap()).is_err());
    std::fs::remove_file(ses).unwrap();
    std::fs::remove_file(path).unwrap();
}
