//! Folder synchronisation without a vault.
use crate::files::Excludes;
use crate::util::*;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncMode {
    /// Copy new and changed files, never delete.
    Update,
    /// Make the target identical, deleting extra files.
    Mirror,
    /// Newest file wins on both sides; nothing is deleted.
    Twoway,
}
#[derive(Default, Debug, Clone, Serialize)]
pub struct SyncReport {
    pub copied: u64,
    pub deleted: u64,
    pub bytes: u64,
}

struct Item {
    dir: bool,
    link: bool,
    size: u64,
    mtime: i64,
}
fn scan(root: &Path, ex: &Excludes, ctl: &Ctl) -> Result<BTreeMap<PathBuf, Item>> {
    let mut m = BTreeMap::new();
    for e in walkdir::WalkDir::new(root).min_depth(1).into_iter().filter_entry(|e| !ex.hit(e.path())) {
        ctl.check()?;
        // An unreadable folder must not look like an empty one, or a mirror would delete its copy.
        let e = e.context("scanning")?;
        let t = e.file_type();
        if t.is_dir() || t.is_file() || t.is_symlink() {
            let md = e.metadata()?;
            m.insert(
                e.path().strip_prefix(root)?.to_path_buf(),
                Item { dir: t.is_dir(), link: t.is_symlink(), size: md.len(), mtime: md.mtime() },
            );
        }
    }
    Ok(m)
}

fn copy(from: &Path, to: &Path, link: bool) -> Result<()> {
    let tmp = to.with_file_name(format!(".sectora-{}", hex::encode(rand::random::<[u8; 6]>())));
    let r = (|| -> Result<()> {
        if link {
            std::os::unix::fs::symlink(std::fs::read_link(from)?, &tmp)?;
        } else {
            std::fs::copy(from, &tmp)?;
            let m = std::fs::metadata(from)?;
            std::fs::File::options().write(true).open(&tmp).and_then(|f| f.set_modified(m.modified()?)).or_else(|_| {
                // Read-only files cannot be reopened for writing by normal users.
                std::fs::File::open(&tmp).and_then(|f| f.set_modified(m.modified()?))
            })?;
            if is_root() {
                let _ = std::os::unix::fs::chown(&tmp, Some(m.uid()), Some(m.gid()));
                std::fs::set_permissions(&tmp, m.permissions())?;
            }
        }
        std::fs::rename(&tmp, to)?;
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.with_context(|| format!("copying {}", from.display()))
}

pub fn sync(a: &Path, b: &Path, mode: SyncMode, exclude: &[String], dry: bool, ctl: &Ctl) -> Result<SyncReport> {
    let a = a.canonicalize().with_context(|| format!("{} not found", a.display()))?;
    if !dry {
        std::fs::create_dir_all(b)?;
    }
    let b = b.canonicalize().with_context(|| format!("{} not found", b.display()))?;
    if a.starts_with(&b) || b.starts_with(&a) {
        bail!("the folders must not contain each other");
    }
    ctl.begin("Comparing folders", 0);
    let ex = Excludes::new(exclude)?;
    let (sa, sb) = (scan(&a, &ex, ctl)?, scan(&b, &ex, ctl)?);
    if mode == SyncMode::Mirror && sa.is_empty() && !sb.is_empty() {
        bail!("the source folder is empty; mirroring would erase the target (is the source drive mounted?)");
    }
    let mut jobs: Vec<(PathBuf, PathBuf, bool, u64)> = Vec::new();
    let mut rep = SyncReport::default();
    // FAT stores times with two-second steps.
    let newer = |x: &Item, y: &Item| x.mtime > y.mtime + 2;
    let mut gone: Vec<&PathBuf> = Vec::new();
    for (p, x) in &sa {
        let y = sb.get(p);
        if let Some(y) = y {
            if x.dir != y.dir {
                if mode != SyncMode::Mirror {
                    ctl.warn(format!("{}: file on one side, folder on the other; skipped", p.display()));
                    continue;
                }
                gone.push(p);
            }
        }
        if x.dir {
            if !dry && y.is_none_or(|y| !y.dir) && !gone.contains(&p) {
                std::fs::create_dir_all(b.join(p))?;
            }
            continue;
        }
        let differs = y.is_none_or(|y| x.size != y.size || x.link != y.link || (x.mtime - y.mtime).abs() > 2);
        let go = match (mode, y) {
            (_, None) | (SyncMode::Mirror, _) => differs,
            (_, Some(y)) => differs && newer(x, y),
        };
        if go {
            jobs.push((a.join(p), b.join(p), x.link, x.size));
        }
    }
    match mode {
        SyncMode::Mirror => gone.extend(sb.keys().filter(|p| !sa.contains_key(*p))),
        SyncMode::Twoway => {
            for (p, y) in &sb {
                match sa.get(p) {
                    None if y.dir => {
                        if !dry {
                            std::fs::create_dir_all(a.join(p))?
                        }
                    }
                    None => jobs.push((b.join(p), a.join(p), y.link, y.size)),
                    Some(x) if !x.dir && !y.dir && newer(y, x) => jobs.push((b.join(p), a.join(p), y.link, y.size)),
                    _ => {}
                }
            }
        }
        SyncMode::Update => {}
    }
    gone.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    ctl.begin("Synchronising", jobs.iter().map(|j| j.3).sum());
    rep.deleted = gone.len() as u64;
    if !dry {
        for p in gone {
            let t = b.join(p);
            if sb[p].dir {
                // Not empty when it holds excluded files: keep those.
                if std::fs::remove_dir(&t).is_err() {
                    ctl.warn(format!("kept {} because it holds excluded files", t.display()));
                }
            } else {
                std::fs::remove_file(&t)?;
            }
            if sa.get(p).is_some_and(|x| x.dir) {
                std::fs::create_dir_all(&t)?;
            }
        }
    }
    for (from, to, link, size) in jobs {
        if !dry {
            if let Some(d) = to.parent() {
                std::fs::create_dir_all(d)?;
            }
            copy(&from, &to, link)?;
        }
        rep.copied += 1;
        rep.bytes += size;
        ctl.advance(size)?;
    }
    ctl.finish();
    Ok(rep)
}

/// Files that a copy never sends or deletes.
const SKIP: [&str; 2] = ["*.lock", "lost+found"];

fn vault_id(p: &Path) -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(p)?).context("damaged vault.json")?;
    Ok(v["id"].as_str().context("damaged vault.json")?.into())
}

/// The names in the top folder of a destination; none if it does not exist yet.
fn list_remote(tool: &str, at: &str) -> Result<Vec<String>> {
    let r = if tool == "rclone" { run("rclone", &["lsf", "--", at]) } else { run("rsync", &["--list-only", "--", at]) };
    match r {
        // rsync prints mode, size, date, time and name.
        Ok(t) if tool == "rsync" => Ok(t.lines().filter_map(|l| l.split_whitespace().nth(4)).map(Into::into).collect()),
        Ok(t) => Ok(t.lines().map(Into::into).collect()),
        Err(e) if ["directory not found", "No such file or directory (2)"].iter().any(|m| format!("{e:#}").contains(m)) => Ok(vec![]),
        Err(e) => Err(e.context("cannot reach the off-site destination")),
    }
}

/// Copies a finished vault to a second place: folder, `ssh:host:path` or `rclone:remote:path`.
///
/// Files missing in the vault are deleted there, so the destination must be empty or an earlier copy.
pub fn replicate(vault: &Path, dest: &str, ctl: &Ctl) -> Result<()> {
    let main = vault.join("vault.json");
    if !main.is_file() {
        bail!("no vault in {}", vault.display());
    }
    let id = vault_id(&main)?;
    ctl.begin("Replicating off-site", 0);
    let main = main.to_string_lossy().into_owned();
    let remote = dest.strip_prefix("rclone:").map(|r| ("rclone", r)).or(dest.strip_prefix("ssh:").map(|r| ("rsync", r)));
    if remote.is_some_and(|(_, r)| !r.contains(':')) {
        bail!("the destination must look like ssh:user@host:path or rclone:remote:path");
    }
    // "host:" stays as it is: with a slash it would mean the root folder.
    let base = remote.map(|(t, r)| (t, if r.ends_with([':', '/']) { r.to_string() } else { format!("{r}/") }));
    let names = match &base {
        Some((tool, at)) => list_remote(tool, at)?,
        None => match std::fs::read_dir(dest) {
            Ok(d) => d.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect::<Result<_>>()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e).context("cannot read the destination"),
        },
    };
    let names: Vec<_> = names.iter().map(|n| n.trim_end_matches('/')).filter(|n| !matches!(*n, "." | "lost+found") && !n.ends_with(".lock")).collect();
    if names.contains(&"vault.json") {
        let there = match &base {
            None => vault_id(&Path::new(dest).join("vault.json")),
            Some((tool, at)) => {
                let t = crate::restore::work_dir("replica")?;
                let f = t.0.join("vault.json");
                let to = f.to_string_lossy();
                run(tool, &[if *tool == "rclone" { "copyto" } else { "-t" }, "--", &format!("{at}vault.json"), &to])?;
                vault_id(&f)
            }
        };
        if there.context("cannot identify the vault at the destination")? != id {
            bail!("the destination holds a different vault, which this copy would delete");
        }
    } else if !names.is_empty() {
        bail!("the destination contains other files, which this copy would delete; choose an empty folder");
    }
    // The first file marks the folder, so that an interrupted copy can be continued.
    let first = names.is_empty();
    let src = format!("{}/", vault.canonicalize()?.display());
    match &base {
        Some(("rclone", at)) => {
            if first {
                run("rclone", &["copyto", "--", &main, &format!("{at}vault.json")])?;
            }
            let ex = SKIP.map(|s| format!("--exclude={s}"));
            run("rclone", &["sync", &ex[0], "--exclude=/lost+found/**", "--", &src, at])?;
        }
        Some((_, at)) => {
            if first {
                run("rsync", &["-a", "--mkpath", "--", &main, at])?;
            }
            let ex = SKIP.map(|s| format!("--exclude={s}"));
            run("rsync", &["-a", "--delete-after", &ex[0], &ex[1], "--", &src, at])?;
        }
        None => {
            if first {
                std::fs::create_dir_all(dest)?;
                std::fs::copy(&main, Path::new(dest).join("vault.json"))?;
            }
            sync(vault, Path::new(dest), SyncMode::Mirror, &SKIP.map(String::from), false, ctl)?;
        }
    }
    ctl.finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn modes() {
        let t = tempfile::tempdir().unwrap();
        let (a, b, c) = (t.path().join("a"), t.path().join("b"), Ctl::silent());
        fs::create_dir_all(a.join("d")).unwrap();
        fs::create_dir_all(b.join("old/deep")).unwrap();
        fs::write(a.join("d/f"), "1").unwrap();
        fs::write(b.join("old/deep/x"), "x").unwrap();
        let r = sync(&a, &b, SyncMode::Update, &[], false, &c).unwrap();
        assert_eq!((r.copied, r.deleted), (1, 0));
        assert_eq!(sync(&a, &b, SyncMode::Update, &[], false, &c).unwrap().copied, 0);
        sync(&a, &b, SyncMode::Twoway, &[], false, &c).unwrap();
        assert!(a.join("old/deep/x").exists());
        fs::remove_dir_all(a.join("old")).unwrap();
        assert!(sync(&a, &b, SyncMode::Mirror, &[], true, &c).unwrap().deleted == 3 && b.join("old").exists());
        sync(&a, &b, SyncMode::Mirror, &[], false, &c).unwrap();
        assert!(!b.join("old").exists() && b.join("d/f").exists());
        fs::remove_dir_all(a.join("d")).unwrap();
        assert!(sync(&a, &b, SyncMode::Mirror, &[], false, &c).is_err());
        assert!(sync(&a, &a.join("in"), SyncMode::Mirror, &[], false, &c).is_err());
    }
}
