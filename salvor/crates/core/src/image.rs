//! Copies a failing disk into an image file, easy areas first.

use crate::model::Ctrl;
use crate::ranges::RangeSet;
use crate::source::Source;
use anyhow::{ensure, Context, Result};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;

pub struct ImageReport {
    pub copied: u64,
    pub bad: RangeSet,
    pub finished: bool,
}

/// `progress(done, total, bad bytes)`
pub fn create(src: &Source, out: &Path, ctrl: &Ctrl, progress: &mut dyn FnMut(u64, u64, u64)) -> Result<ImageReport> {
    ensure!(!crate::device::on_same_disk(&src.path, out), "{}", crate::i18n::tr("the image must be saved to a different disk"));
    let free = crate::device::free_space(out.parent().unwrap_or(out));
    ensure!(free.is_none_or(|f| f >= src.size), crate::trf!("not enough free space for an image of {}", crate::util::human_size(src.size)));
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .with_context(|| crate::trf!("cannot create {} (it must not exist yet)", out.display()))?;
    f.set_len(src.size)?;
    const BIG: u64 = 1 << 20;
    let mut buf = vec![0u8; BIG as usize];
    let mut failed = Vec::new();
    let mut bad = RangeSet::default();
    let mut pos = 0;
    // First pass: large blocks, skipping whatever does not read at once.
    while pos < src.size && !ctrl.should_stop() {
        let n = BIG.min(src.size - pos) as usize;
        if src.read_raw(pos, &mut buf[..n]).is_ok_and(|r| r == n) {
            // Blank areas stay holes.
            if buf[..n].iter().any(|&b| b != 0) {
                f.write_all_at(&buf[..n], pos).context(crate::i18n::tr("writing the image failed"))?;
            }
        } else {
            failed.push((pos, n as u64));
        }
        pos += n as u64;
        progress(pos, src.size, failed.iter().map(|x| x.1).sum());
    }
    // Second pass: sector by sector inside the failed blocks.
    let mut left: u64 = failed.iter().map(|x| x.1).sum();
    'retry: for &(start, len) in &failed {
        let mut p = start;
        while p < start + len {
            if ctrl.should_stop() {
                break 'retry;
            }
            let n = 512.min(start + len - p) as usize;
            if src.read_raw(p, &mut buf[..n]).is_ok_and(|r| r == n) {
                f.write_all_at(&buf[..n], p).context(crate::i18n::tr("writing the image failed"))?;
            } else {
                bad.push(p, n as u64);
                src.add_bad(p, n as u64);
            }
            p += n as u64;
            left -= n as u64;
            if left % BIG == 0 {
                progress(src.size, src.size, bad.total() + left);
            }
        }
    }
    f.sync_all()?;
    let finished = !ctrl.is_cancelled();
    if !bad.is_empty() {
        let mut name = out.as_os_str().to_owned();
        name.push(".bad.txt");
        let mut w = std::fs::File::create(name)?;
        writeln!(w, "# unreadable areas, filled with zeros: offset length")?;
        for (s, e) in bad.iter() {
            writeln!(w, "{s} {}", e - s)?;
        }
    }
    Ok(ImageReport { copied: pos - bad.total(), bad, finished })
}
