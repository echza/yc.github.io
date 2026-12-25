//! Plain text menu for the rescue disk.
use anyhow::{bail, Context, Result};
use sectora_core::backup::{backup_disk, DiskOptions};
use sectora_core::layout::{DiskLayout, Fit};
use sectora_core::repo::*;
use sectora_core::restore::{clone_disk, restore_disk, restore_partition, RestoreOptions};
use sectora_core::util::*;
use sectora_core::{device, files, rescue, universal, Ctl};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn ask(q: &str) -> Result<String> {
    print!("{q}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    if std::io::stdin().read_line(&mut s)? == 0 {
        bail!("no input");
    }
    Ok(s.trim().to_string())
}
fn choose(title: &str, items: &[String]) -> Result<usize> {
    if items.is_empty() {
        bail!("nothing to choose from");
    }
    println!("\n{title}");
    for (i, t) in items.iter().enumerate() {
        println!("  {}) {t}", i + 1);
    }
    loop {
        let a = ask("Number (empty to go back): ")?;
        if a.is_empty() {
            bail!("back");
        }
        match a.parse::<usize>() {
            Ok(n) if (1..=items.len()).contains(&n) => return Ok(n - 1),
            _ => println!("Please enter a number from 1 to {}.", items.len()),
        }
    }
}
fn yes(q: &str) -> Result<bool> {
    Ok(ask(&format!("{q} [y/N] "))?.eq_ignore_ascii_case("y"))
}
fn disk(title: &str) -> Result<PathBuf> {
    let d = device::disks()?;
    let i = choose(title, &d.iter().map(|n| n.title()).collect::<Vec<_>>())?;
    Ok(d[i].path.clone().into())
}
fn overwrite(p: &Path) -> Result<()> {
    let n = device::node(p)?;
    println!("\nALL DATA on {} will be overwritten.", n.title());
    if ask("Type 'yes' to continue: ")? != "yes" {
        bail!("back");
    }
    Ok(())
}
fn vault() -> Result<Arc<Repo>> {
    println!("Searching drives for vaults...");
    let mut v = rescue::find_vaults()?;
    let mut names: Vec<String> = v.iter().map(|p| p.display().to_string()).collect();
    names.push("Enter another path".into());
    let i = choose("Choose a vault", &names)?;
    if i == v.len() {
        v.push(ask("Path: ")?.into());
    }
    let pw = if Repo::needs_password(&v[i])? { Some(rpassword::prompt_password("Vault password: ")?) } else { None };
    Ok(Arc::new(Repo::open(&v[i], pw.as_deref())?))
}
fn version(r: &Repo, kind: &str) -> Result<String> {
    let (mut v, _) = r.versions()?;
    v.retain(|v| v.summary.kind == kind);
    v.reverse();
    let names: Vec<_> = v
        .iter()
        .map(|v| {
            let s = &v.summary;
            format!("{}  {}  {}  {}  {}", s.time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M"), s.host, s.source, human(s.data_size), v.note.comment)
        })
        .collect();
    Ok(v[choose("Choose a version", &names)?].summary.id.clone())
}

fn step(ctl: &Ctl) -> Result<Option<i32>> {
    let menu = [
        "Restore a disk", "Restore a partition", "Restore files", "Clone a disk", "Back up a disk",
        "Adapt a restored Linux system to this hardware", "Verify a vault", "Open a shell", "Restart", "Power off",
    ];
    match choose("==== Sectora ====", &menu.map(String::from))? {
        0 => {
            let r = vault()?;
            let id = version(&r, "disk")?;
            let t = disk("Restore to which disk?")?;
            let fit = [Fit::Keep, Fit::Last, Fit::Proportional]
                [choose("If the target is larger", &["Keep partition sizes".into(), "Extend the last partition".into(), "Scale all partitions".into()])?];
            let uni = yes("Will the disk run in a different computer (Linux only)?")?;
            overwrite(&t)?;
            restore_disk(&r, &id, &t, &RestoreOptions { fit, ..Default::default() }, ctl)?;
            if uni {
                println!("{}", universal::adapt(&t, ctl)?);
            }
        }
        1 => {
            let r = vault()?;
            let id = version(&r, "disk")?;
            let (_, m) = r.load(&id)?;
            let Body::Disk { layout, .. } = m.body else { bail!("not a disk image") };
            let desc = |l: &DiskLayout| l.parts.iter().map(|p| format!("{} {} {} {}", p.number, human(p.size), p.fs, p.label)).collect::<Vec<_>>();
            let n = layout.parts[choose("Which partition of the backup?", &desc(&layout))?].number;
            let d = disk("Target disk")?;
            let l = DiskLayout::read(&d)?;
            let t = device::part_path(&d, l.parts[choose("Target partition", &desc(&l))?].number);
            overwrite(&t)?;
            restore_partition(&r, &id, n, &t, &RestoreOptions { fit: Fit::Last, ..Default::default() }, ctl)?;
        }
        2 => {
            let r = vault()?;
            let id = version(&r, "files")?;
            let to = ask("Restore into which folder? ")?;
            if to.is_empty() {
                bail!("back");
            }
            let rep = files::restore_files(&r, &id, Some(Path::new(&to)), &[], files::Overwrite::Never, ctl)?;
            println!("{} files restored, {} skipped", rep.files, rep.skipped);
        }
        3 => {
            let (a, b) = (disk("Copy FROM")?, disk("Copy TO")?);
            overwrite(&b)?;
            clone_disk(&a, &b, &RestoreOptions { fit: Fit::Last, ..Default::default() }, false, ctl)?;
        }
        4 => {
            let d = disk("Back up which disk?")?;
            let r = {
                println!("The vault must be on a mounted, writable drive (mount it from the shell first).");
                let p = PathBuf::from(ask("Vault folder: ")?);
                if p.as_os_str().is_empty() {
                    bail!("back");
                }
                let pw = if Repo::exists(&p) {
                    if Repo::needs_password(&p)? { Some(rpassword::prompt_password("Vault password: ")?) } else { None }
                } else {
                    let pw = rpassword::prompt_password("New vault. Password (empty for none): ")?;
                    let pw = (!pw.is_empty()).then_some(pw);
                    Repo::init(&p, &InitOptions { password: pw.clone(), ..Default::default() })?;
                    pw
                };
                Arc::new(Repo::open(&p, pw.as_deref())?)
            };
            let s = backup_disk(r, &d, &DiskOptions::default(), ctl)?;
            println!("Version {} stored, {} added", s.id, human(s.stored_size));
        }
        5 => {
            let d = disk("Which disk holds the restored system?")?;
            println!("{}", universal::adapt(&d, ctl)?);
        }
        6 => {
            let r = vault()?;
            let ids: Vec<_> = r.versions()?.0.into_iter().map(|v| v.summary.id).collect();
            let rep = r.verify(&ids, false, ctl)?;
            if rep.damaged.is_empty() {
                println!("All {} versions are intact.", rep.versions);
            } else {
                println!("DAMAGED: {}", rep.damaged.join(", "));
            }
        }
        7 => return Ok(Some(0)),
        8 => return Ok(Some(10)),
        _ => return Ok(Some(11)),
    }
    println!("\nFinished successfully.");
    Ok(None)
}

pub fn run(ctl: Arc<Ctl>) -> i32 {
    loop {
        match step(&ctl).context("") {
            Ok(Some(c)) => return c,
            Ok(None) => {}
            Err(e) => {
                let t = e.root_cause().to_string();
                if t == "no input" || ctl.cancelled() {
                    return 0;
                }
                if t != "back" {
                    println!("\nError: {}", format!("{e:#}").trim_start_matches(": "));
                }
            }
        }
    }
}
