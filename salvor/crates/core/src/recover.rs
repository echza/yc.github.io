use crate::i18n::tr;
use crate::model::{Ctrl, FoundFile};
use crate::source::{Data, FileData, Source};
use crate::util::{format_time, hex, safe_component};
use crate::trf;
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Rebuild the original folders.
    Folders,
    /// One folder per file type.
    ByType,
    /// `Pictures/2024/05/...` by modification date.
    ByDate,
}

#[derive(Clone, Debug)]
pub struct RecoverOptions {
    pub layout: Layout,
    /// Leave out files whose content was already written.
    pub skip_duplicates: bool,
    /// Permit writing to the disk being recovered (destroys data).
    pub allow_same_disk: bool,
}

impl Default for RecoverOptions {
    fn default() -> Self {
        RecoverOptions { layout: Layout::Folders, skip_duplicates: true, allow_same_disk: false }
    }
}

#[derive(Debug, Default)]
pub struct RecoverReport {
    pub recovered: usize,
    pub bytes: u64,
    pub duplicates: usize,
    /// Path and reason.
    pub failed: Vec<(String, String)>,
    pub report_path: PathBuf,
    pub cancelled: bool,
}

/// `progress(files done, bytes done)`
pub fn recover(
    src: &Source,
    files: &[&FoundFile],
    dest: &Path,
    opts: &RecoverOptions,
    ctrl: &Ctrl,
    progress: &mut dyn FnMut(usize, u64),
) -> Result<RecoverReport> {
    ensure!(
        opts.allow_same_disk || !crate::device::on_same_disk(&src.path, dest),
        "{}",
        tr("The destination is on the disk you are recovering from. Writing there would destroy the files you want back. Choose a folder on another disk.")
    );
    let need: u64 = files.iter().map(|f| f.size).sum();
    if let Some(free) = crate::device::free_space(dest) {
        let size = crate::util::human_size;
        ensure!(free > need, trf!("Not enough free space: {} needed, {} available.", size(need), size(free)));
    }
    fs::create_dir_all(dest).with_context(|| trf!("cannot create {}", dest.display()))?;
    let report_path = unique(&dest.join("salvor-report.csv"));
    let mut csv = BufWriter::new(File::create(&report_path)?);
    writeln!(csv, "status,saved as,original path,size,modified,method,chance,sha256,note")?;
    let mut rep = RecoverReport { report_path, ..Default::default() };
    let mut hashes = HashSet::new();
    let mut done = 0u64;
    for (i, f) in files.iter().enumerate() {
        if ctrl.should_stop() {
            rep.cancelled = true;
            break;
        }
        let folder = dest.join(target_dir(f, opts.layout));
        let mut saved = PathBuf::new();
        let mut sum = String::new();
        let res = save_one(src, f, &folder, ctrl, &mut |n| progress(i, done + n));
        let (status, note) = match res {
            Ok(Some((path, hash, _))) if opts.skip_duplicates && hashes.contains(&hash) => {
                fs::remove_file(&path)?;
                rep.duplicates += 1;
                sum = hash;
                ("duplicate", String::new())
            }
            Ok(Some((path, hash, n))) => {
                rep.recovered += 1;
                rep.bytes += n;
                hashes.insert(hash.clone());
                (saved, sum) = (path, hash);
                ("recovered", String::new())
            }
            Ok(None) => {
                rep.cancelled = true;
                break;
            }
            Err(e) => {
                // A full disk will not get better with the next file.
                let full = e.downcast_ref::<std::io::Error>().is_some_and(|e| e.raw_os_error() == Some(libc::ENOSPC));
                if full {
                    csv.flush()?;
                    return Err(e.context(tr("The destination is full")));
                }
                rep.failed.push((f.full_path(), format!("{e:#}")));
                ("failed", format!("{e:#}"))
            }
        };
        done += f.size;
        let cells = [
            status.to_string(),
            saved.strip_prefix(dest).unwrap_or(&saved).display().to_string(),
            f.full_path(),
            f.size.to_string(),
            f.modified.map(format_time).unwrap_or_default(),
            f.origin.label().into(),
            f.chance.label().into(),
            sum,
            if note.is_empty() { f.note.clone() } else { note },
        ];
        writeln!(csv, "{}", cells.map(|c| quote(&c)).join(","))?;
        progress(i + 1, done);
    }
    csv.flush()?;
    Ok(rep)
}

fn quote(s: &str) -> String {
    // File names come from the damaged disk: neutralise spreadsheet formulas.
    let s = if s.starts_with(['=', '+', '-', '@']) { format!("'{s}") } else { s.to_string() };
    if s.contains([',', '"', '\n', '\r']) || s.starts_with('\'') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

fn target_dir(f: &FoundFile, layout: Layout) -> PathBuf {
    match layout {
        Layout::Folders => f.dir.split('/').filter(|p| !p.is_empty()).map(safe_component).collect(),
        Layout::ByType => {
            let ext = if f.ext.is_empty() { "no extension".into() } else { safe_component(&f.ext) };
            Path::new(f.category.label()).join(ext)
        }
        Layout::ByDate => {
            let base = Path::new(f.category.label());
            match f.modified {
                Some(t) => {
                    let (y, m, ..) = crate::util::civil(t);
                    base.join(format!("{y:04}")).join(format!("{m:02}"))
                }
                None => base.join("no date"),
            }
        }
    }
}

/// First free variant of `path`: `name.ext`, `name (2).ext`, ...
fn unique(path: &Path) -> PathBuf {
    if fs::symlink_metadata(path).is_err() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|n| path.with_file_name(format!("{stem} ({n}){ext}"))).find(|p| fs::symlink_metadata(p).is_err()).unwrap()
}

/// Returns path, hash and size, or `None` when cancelled.
fn save_one(
    src: &Source,
    f: &FoundFile,
    folder: &Path,
    ctrl: &Ctrl,
    progress: &mut dyn FnMut(u64),
) -> Result<Option<(PathBuf, String, u64)>> {
    fs::create_dir_all(folder)?;
    let path = unique(&folder.join(safe_component(&f.name)));
    let out = OpenOptions::new().write(true).create_new(true).open(&path)?;
    let data = FileData::new(src, f);
    let mut h = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    let mut pos = 0;
    let written = (|| -> Result<bool> {
        let mut w = &out;
        while pos < data.len() {
            if ctrl.should_stop() {
                return Ok(false);
            }
            let n = data.read_at(pos, &mut buf);
            ensure!(n > 0, "unexpected end of data");
            w.write_all(&buf[..n])?;
            h.update(&buf[..n]);
            pos += n as u64;
            progress(pos);
        }
        Ok(true)
    })();
    match written {
        Ok(true) => {}
        // Never leave a half-written file that looks recovered.
        r => {
            let _ = fs::remove_file(&path);
            r?;
            return Ok(None);
        }
    }
    if let Some(t) = f.modified.filter(|&t| t > 0) {
        let _ = out.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(t as u64)));
    }
    Ok(Some((path, hex(&h.finalize()), pos)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Origin;

    #[test]
    fn hostile_paths_stay_inside() {
        let f = FoundFile::new("x".into(), "../../etc//./cron.d".into(), 1, vec![], Origin::Carved);
        assert_eq!(target_dir(&f, Layout::Folders), Path::new("_/_/etc/_/cron.d"));
    }

    #[test]
    fn csv_cells() {
        assert_eq!(quote("=cmd()"), "\"'=cmd()\"");
        assert_eq!(quote("a,\"b\""), "\"a,\"\"b\"\"\"");
    }
}
