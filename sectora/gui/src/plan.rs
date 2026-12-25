//! Editor for backup plans.
use crate::app::*;
use crate::args;
use adw::prelude::*;
use sectora_core::files::DEFAULT_EXCLUDES;
use sectora_core::jobs::{slug, Job, What, When};
use sectora_core::repo::{Mode, Retention};
use sectora_core::util::GIB;
use std::cell::RefCell;
use std::rc::Rc;

const SCHEDULES: [&str; 7] = ["Manually", "Every hour", "Every day", "Every week (Sunday)", "Every month (1st)", "After start-up", "When a drive is connected"];
const SCHEMES: [&str; 4] = ["Incremental forever (recommended)", "Incremental chain", "Differential chain", "Always full"];

pub async fn edit(ui: Ui, old: Option<Job>) {
    let disks = ui.disks().await;
    let new = old.is_none();
    let j = old.unwrap_or_default();
    let (d, p, save) = form(if new { "New backup plan" } else { "Edit backup plan" }, if new { "Create plan" } else { "Save" }, "suggested-action");

    let g = group("What to protect", "");
    let name = entry("Plan name", &j.name);
    name.set_sensitive(new);
    let kind = combo("Contents", &["Entire disk", "Selected partitions", "Files and folders"]);
    g.add(&name);
    g.add(&kind);
    p.add(&g);

    let gd = group("Disk", "Mounted disks can be backed up while you keep working.");
    let disk = disk_combo("Disk", &disks);
    gd.add(&disk);
    let parts: Rc<RefCell<Vec<(u32, adw::SwitchRow)>>> = Default::default();
    p.add(&gd);

    let gf = group("Folders", "");
    let add = icon_button("list-add-symbolic", "Add folder");
    gf.set_header_suffix(Some(&add));
    let folders: Rc<RefCell<Vec<String>>> = Default::default();
    let excl = entry("Skip (comma-separated patterns)", "");
    let one = switch("Stay on one filesystem", "Do not follow into other mounted drives", false);
    p.add(&gf);
    let gx = group("", "");
    gx.add(&excl);
    gx.add(&one);
    p.add(&gx);
    let add_folder = {
        let (gf, folders) = (gf.clone(), folders.clone());
        move |f: String| {
            if folders.borrow().contains(&f) {
                return;
            }
            let r = row(&f, "");
            let x = icon_button("user-trash-symbolic", "Remove from plan");
            r.add_suffix(&x);
            gf.add(&r);
            folders.borrow_mut().push(f.clone());
            let (gf, folders) = (gf.clone(), folders.clone());
            x.connect_clicked(move |_| {
                folders.borrow_mut().retain(|y| *y != f);
                gf.remove(&r);
            });
        }
    };
    {
        let (ui, af) = (ui.clone(), add_folder.clone());
        add.connect_clicked(move |_| {
            let (ui, af) = (ui.clone(), af.clone());
            go(async move {
                if let Some(f) = ui.pick_folder("Add folder to backup").await {
                    af(f)
                }
            });
        });
    }

    let gv = group("Where to store it", "The vault is a folder, ideally on another drive or a network share.");
    let vault = folder_entry(&ui, "Vault folder", if j.vault.is_empty() { ui.vaults.borrow().first().cloned().unwrap_or_default() } else { j.vault.clone() }.as_str());
    let encrypt = switch("Encrypt new vault", "AES-256; without the password the backups are lost", true);
    let split = combo("Split new vault into files of", &["512 MiB", "2 GiB", "4 GiB", "650 MiB (CD)"]);
    let off = entry("Off-site copy (folder, ssh:host:path or rclone:remote:path)", &j.replicate);
    gv.add(&vault);
    gv.add(&encrypt);
    gv.add(&split);
    gv.add(&off);
    p.add(&gv);

    let gs = group("Schedule", "Runs missed while the computer was off are caught up.");
    let sched = combo("Run", &SCHEDULES);
    let time = entry("Time (HH:MM)", "12:30");
    let uuid = combo("Drive", &[]);
    let fs: Vec<(String, String)> = disks
        .iter()
        .flat_map(|d| d["children"].as_array().cloned().unwrap_or_default())
        .filter(|c| c["uuid"].is_string())
        .map(|c| (format!("{} {} ({})", s(&c["path"]), s(&c["label"]), size(&c["size"])), s(&c["uuid"])))
        .collect();
    uuid.set_model(Some(&gtk::StringList::new(&fs.iter().map(|f| f.0.as_str()).collect::<Vec<_>>())));
    let ac = switch("Only on mains power", "", j.only_on_ac);
    gs.add(&sched);
    gs.add(&time);
    gs.add(&uuid);
    gs.add(&ac);
    p.add(&gs);

    let gr = group("Versions", "Every version can be restored and deleted independently of the others.");
    let scheme = combo("Scheme", &SCHEMES);
    scheme.set_use_subtitle(true);
    let every = spin("New full version after", "Number of dependent versions in a chain", if j.full_every > 0 { j.full_every as f64 } else { 6.0 }, 999.0);
    gr.add(&scheme);
    gr.add(&every);
    let ex = adw::ExpanderRow::builder().title("Clean up old versions").subtitle("Zero switches a rule off; pinned versions always stay").build();
    ex.set_show_enable_switch(true);
    let r = if new { Retention { keep_last: 3, daily: 7, weekly: 4, monthly: 6, ..Default::default() } } else { j.retention.clone() };
    ex.set_enable_expansion(!r.is_off());
    ex.set_expanded(false);
    let last = spin("Newest versions", "", r.keep_last as f64, 9999.0);
    let daily = spin("Daily", "Keep one per day for this many days", r.daily as f64, 9999.0);
    let weekly = spin("Weekly", "", r.weekly as f64, 999.0);
    let monthly = spin("Monthly", "", r.monthly as f64, 999.0);
    let yearly = spin("Yearly", "", r.yearly as f64, 99.0);
    let age = spin("Delete after days", "", r.max_age_days as f64, 99999.0);
    let cap = spin("Largest vault size (GiB)", "", (r.max_total / GIB) as f64, 999999.0);
    for w in [&last, &daily, &weekly, &monthly, &yearly, &age, &cap] {
        ex.add_row(w);
    }
    gr.add(&ex);
    p.add(&gr);

    let go_ = group("Options", "");
    let level = combo("Compression", &["None", "Fast", "Normal", "High", "Maximum"]);
    let levels = [0, 1, 3, 9, 19];
    level.set_selected(levels.iter().position(|l| *l >= j.level).unwrap_or(2) as u32);
    let verify = switch("Check each new version", "Reads it back and compares checksums", j.verify);
    let limit = spin("Speed limit (MiB/s)", "Zero is unlimited", (j.limit >> 20) as f64, 99999.0);
    let sector = switch("Sector by sector", "Also copies free space and deleted files; for recovery work", j.sector_by_sector);
    let bad = switch("Continue past bad sectors", "For failing drives; unreadable areas become zeros", j.ignore_bad_sectors);
    let pre = entry("Command before the backup", &j.pre);
    let post = entry("Command after the backup", &j.post);
    let off_ = switch("Shut down when finished", "", j.shutdown);
    go_.add(&level);
    go_.add(&verify);
    go_.add(&limit);
    go_.add(&sector);
    go_.add(&bad);
    go_.add(&pre);
    go_.add(&post);
    go_.add(&off_);
    p.add(&go_);

    // Current values.
    let mut chosen: Option<Vec<u32>> = None;
    match &j.what {
        What::Disk { path, partitions } => {
            kind.set_selected(if partitions.is_some() { 1 } else { 0 });
            chosen = partitions.clone();
            if let Some(i) = disks.iter().position(|d| s(&d["path"]) == *path || s(&d["stable"]) == *path) {
                disk.set_selected(i as u32);
            }
            excl.set_text(&DEFAULT_EXCLUDES.join(", "));
        }
        What::Files { paths, exclude, one_file_system } => {
            kind.set_selected(if new { 0 } else { 2 });
            paths.iter().cloned().for_each(&add_folder);
            excl.set_text(&exclude.join(", "));
            one.set_active(*one_file_system);
        }
    }
    match &j.when {
        When::Manual => sched.set_selected(if new { 2 } else { 0 }),
        When::Calendar { expr } => {
            let hm = expr.rsplit(' ').next().and_then(|t| t.get(..5)).unwrap_or("12:30");
            sched.set_selected(match expr.as_str() {
                "hourly" => 1,
                e if e.starts_with("Sun") => 3,
                e if e.starts_with("*-*-01") => 4,
                _ => 2,
            });
            if expr != "hourly" {
                time.set_text(hm);
            }
        }
        When::Boot => sched.set_selected(5),
        When::Attach { uuid: u } => {
            sched.set_selected(6);
            uuid.set_selected(fs.iter().position(|f| f.1 == *u).unwrap_or(0) as u32);
        }
    }
    scheme.set_selected(match (j.mode, j.full_every) {
        (Mode::Incremental, 0) => 0,
        (Mode::Incremental, _) => 1,
        (Mode::Differential, _) => 2,
        (Mode::Full, _) => 3,
    });

    // Show only what applies.
    let list_parts = {
        let (gd, parts, disks, disk) = (gd.clone(), parts.clone(), disks.clone(), disk.clone());
        move |chosen: Option<Vec<u32>>| {
            for (_, r) in parts.borrow_mut().drain(..) {
                gd.remove(&r);
            }
            let Some(d) = disks.get(disk.selected() as usize) else { return };
            for q in d["layout"]["parts"].as_array().into_iter().flatten() {
                let n = q["number"].as_u64().unwrap_or(0) as u32;
                if n == 0 {
                    continue;
                }
                let t = [s(&q["label"]), s(&q["name"])].into_iter().find(|x| !x.is_empty()).unwrap_or_else(|| "Partition".into());
                let r = switch(&format!("{n} · {t}"), &format!("{} {}", size(&q["size"]), s(&q["fs"])), chosen.as_ref().is_none_or(|c| c.contains(&n)));
                gd.add(&r);
                parts.borrow_mut().push((n, r));
            }
        }
    };
    list_parts(chosen);
    let update = {
        let (kind, sched, scheme, vault) = (kind.clone(), sched.clone(), scheme.clone(), vault.clone());
        let (parts, name) = (parts.clone(), name.clone());
        let (gd, gf, gx, time, uuid, every, sector, bad, encrypt, split) =
            (gd.clone(), gf.clone(), gx.clone(), time.clone(), uuid.clone(), every.clone(), sector.clone(), bad.clone(), encrypt.clone(), split.clone());
        Rc::new(move || {
            let files = kind.selected() == 2;
            gd.set_visible(!files);
            gf.set_visible(files);
            gx.set_visible(files);
            sector.set_visible(kind.selected() == 0);
            bad.set_visible(!files);
            for (_, r) in parts.borrow().iter() {
                r.set_visible(kind.selected() == 1);
            }
            time.set_visible((2..=4).contains(&sched.selected()));
            uuid.set_visible(sched.selected() == 6);
            every.set_visible((1..=2).contains(&scheme.selected()));
            let fresh = !std::path::Path::new(vault.text().as_str()).join("vault.json").exists();
            encrypt.set_visible(fresh);
            split.set_visible(fresh);
            if new && name.text().is_empty() {
                name.set_text(if files { "my-files" } else { "my-computer" });
            }
        })
    };
    update();
    for c in [&kind, &sched, &scheme] {
        let u = update.clone();
        c.connect_selected_notify(move |_| u());
    }
    let u = update.clone();
    vault.connect_changed(move |_| u());
    let (u, lp) = (update.clone(), list_parts);
    disk.connect_selected_notify(move |_| {
        lp(None);
        u();
    });

    let (ui2, d2) = (ui.clone(), d.clone());
    save.connect_clicked(move |b| {
        let hm = time.text().to_string();
        let t = match chrono::NaiveTime::parse_from_str(&hm, "%H:%M") {
            Ok(t) => t.format("%H:%M:00").to_string(),
            Err(_) => return ui2.error("Check the schedule", "Enter the time as hours and minutes, for example 12:30."),
        };
        let cal = |e: String| When::Calendar { expr: e };
        let when = match sched.selected() {
            0 => When::Manual,
            1 => cal("hourly".into()),
            2 => cal(format!("*-*-* {t}")),
            3 => cal(format!("Sun *-*-* {t}")),
            4 => cal(format!("*-*-01 {t}")),
            5 => When::Boot,
            _ => match fs.get(uuid.selected() as usize) {
                Some(f) => When::Attach { uuid: f.1.clone() },
                None => return ui2.error("Check the schedule", "Connect the drive that should start this backup."),
            },
        };
        let what = if kind.selected() == 2 {
            if folders.borrow().is_empty() {
                return ui2.error("Nothing selected", "Add at least one folder to protect.");
            }
            What::Files {
                paths: folders.borrow().clone(),
                exclude: excl.text().split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
                one_file_system: one.is_active(),
            }
        } else {
            let Some(dk) = disks.get(disk.selected() as usize) else {
                return ui2.error("Nothing selected", "No disk is available to back up.");
            };
            let sel: Vec<u32> = parts.borrow().iter().filter(|x| x.1.is_active()).map(|x| x.0).collect();
            if kind.selected() == 1 && sel.is_empty() {
                return ui2.error("Nothing selected", "Choose at least one partition.");
            }
            What::Disk { path: s(&dk["stable"]), partitions: (kind.selected() == 1).then_some(sel) }
        };
        let on = ex.enables_expansion();
        let n = |r: &adw::SpinRow| if on { r.value() as u32 } else { 0 };
        let vault = vault.text().trim_end_matches('/').to_string();
        if !vault.starts_with('/') {
            return ui2.error("Choose a vault", "Select the folder where the backups should be stored.");
        }
        let job = Job {
            name: slug(&name.text()),
            what,
            vault: vault.clone(),
            when,
            mode: [Mode::Incremental, Mode::Incremental, Mode::Differential, Mode::Full][scheme.selected() as usize],
            full_every: if (1..=2).contains(&scheme.selected()) { every.value() as u32 } else { 0 },
            level: levels[level.selected() as usize],
            sector_by_sector: sector.is_active() && kind.selected() == 0,
            ignore_bad_sectors: bad.is_active(),
            retention: Retention {
                keep_last: n(&last), daily: n(&daily), weekly: n(&weekly), monthly: n(&monthly), yearly: n(&yearly),
                max_age_days: n(&age), max_total: n(&cap) as u64 * GIB,
            },
            verify: verify.is_active(),
            pre: pre.text().into(),
            post: post.text().into(),
            limit: (limit.value() as u64) << 20,
            only_on_ac: ac.is_active(),
            replicate: off.text().trim().into(),
            shutdown: off_.is_active(),
            password_file: j.password_file.clone(),
        };
        if job.name.is_empty() {
            return ui2.error("Name the plan", "Enter a short name for this plan.");
        }
        let (ui, d, b) = (ui2.clone(), d2.clone(), b.clone());
        let size = ["512M", "2G", "4G", "650M"][split.selected() as usize];
        let enc = encrypt.is_active();
        go(async move {
            b.set_sensitive(false);
            let done = store(&ui, &job, enc, size).await;
            b.set_sensitive(true);
            if done {
                d.close();
                ui.refresh_all();
                if new && ui.confirm("Plan created", "Run the first backup now?", "Back up now", false).await {
                    run(ui, job.name.clone(), job.vault.clone()).await;
                }
            }
        });
    });
    d.present(Some(&ui.win));
}

async fn store(ui: &Ui, job: &Job, encrypt: bool, split: &str) -> bool {
    // Creates the vault if there is none yet, otherwise unlocks it.
    if !open_or_create(ui, &job.vault, encrypt, split).await {
        return false;
    }
    let a = args!["job", "save", serde_json::to_string(job).unwrap()];
    match ui.be.call(&a, ui.password(&job.vault).as_deref()).await {
        Ok(_) => true,
        Err(e) => {
            ui.error("The plan could not be saved completely", &e);
            false
        }
    }
}

pub async fn open_or_create(ui: &Ui, vault: &str, encrypt: bool, split: &str) -> bool {
    match ui.vault_call(vault, args!["versions", vault]).await {
        None => false,
        Some(Ok(_)) => {
            ui.remember_vault(vault);
            true
        }
        Some(Err(e)) if e.contains("no vault found") => {
            let mut a = args!["init", vault, "--split", split];
            let mut pw = None;
            if encrypt {
                pw = ui.ask_password("Choose a vault password", "It cannot be recovered. Keep a copy in a safe place.", true).await;
                if pw.is_none() {
                    return false;
                }
                a.push("--encrypt".into());
            }
            match ui.be.call(&a, pw.as_deref()).await {
                Ok(_) => {
                    if let Some(p) = pw {
                        ui.passwords.borrow_mut().insert(vault.into(), p);
                    }
                    ui.remember_vault(vault);
                    true
                }
                Err(e) => {
                    ui.error("The vault could not be created", &e);
                    false
                }
            }
        }
        Some(Err(e)) => {
            ui.error("The vault cannot be opened", &e);
            false
        }
    }
}

pub async fn run(ui: Ui, name: String, vault: String) {
    let pw = ui.password(&vault);
    let _ = ui.task(&format!("Backup “{name}”"), args!["job", "run", name], pw, |_| {}).await;
}
