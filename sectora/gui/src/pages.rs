//! Overview, drives, clone, tools, activity and settings.
use crate::app::*;
use crate::{args, plan};
use adw::prelude::*;
use sectora_core::jobs::{Job, When};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub fn overview(ui: &Ui) -> gtk::Widget {
    let (w, b) = page("Overview", "");
    let hero = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let plans = gtk::Box::new(gtk::Orientation::Vertical, 0);
    b.append(&hero);
    b.append(&plans);
    let busy = Rc::new(Cell::new(false));
    let load = {
        let ui = ui.clone();
        move || {
            if busy.replace(true) {
                return;
            }
            let (ui, hero, plans, busy) = (ui.clone(), hero.clone(), plans.clone(), busy.clone());
            go(async move {
                let jobs = ui.be.call(&args!["job", "list"], None).await;
                let act = ui.be.call(&args!["activity", "--limit", 500], None).await.unwrap_or_default();
                clear(&hero);
                clear(&plans);
                busy.set(false);
                let jobs: Vec<Job> = match jobs {
                    Ok(v) => serde_json::from_value(v).unwrap_or_default(),
                    Err(e) => return hero.append(&empty("dialog-warning-symbolic", "Plans cannot be read", &e)),
                };
                let act = act.as_array().cloned().unwrap_or_default();
                let last = |j: &Job| act.iter().find(|a| a["action"] == "backup" && a["job"] == j.name.as_str()).cloned();
                let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
                let new = button("New backup plan", "suggested-action");
                new.add_css_class("pill");
                new.set_halign(gtk::Align::Center);
                let (ui2, start) = (ui.clone(), new.clone());
                start.connect_clicked(move |_| go(plan::edit(ui2.clone(), None)));
                let failed: Vec<_> = jobs.iter().filter(|j| last(j).is_some_and(|a| a["ok"] == false)).map(|j| j.name.clone()).collect();
                let never = jobs.iter().filter(|j| last(j).is_none()).count();
                let (icon, t, d) = if jobs.is_empty() {
                    ("security-low-symbolic", "This computer is not protected", "Create a plan to image your disk or back up your files.".to_string())
                } else if !failed.is_empty() {
                    ("dialog-warning-symbolic", "A backup needs attention", format!("The last run of {} failed.", failed.join(", ")))
                } else if never == jobs.len() {
                    ("security-medium-symbolic", "Waiting for the first backup", "Your plans are ready but have not run yet.".into())
                } else {
                    ("security-high-symbolic", "Your data is protected", format!("{} of {} plans have a successful backup.", jobs.len() - never, jobs.len()))
                };
                let p = empty(icon, t, &d);
                p.set_child(Some(&new));
                card.append(&p);
                card.add_css_class("card");
                hero.append(&card);
                if jobs.is_empty() {
                    return;
                }
                plans.set_margin_top(6);
                let g = group("Plans", "");
                for j in jobs {
                    let l = last(&j);
                    let state = match &l {
                        None => "Never run".to_string(),
                        Some(a) if a["ok"] == true => format!("Last backup {}", when(&a["time"])),
                        Some(a) => format!("Failed {}: {}", when(&a["time"]), s(&a["text"])),
                    };
                    let r = row(&j.name, &format!("{}\n{} · {state}", j.describe(), j.describe_when()));
                    r.set_subtitle_lines(4);
                    let icon = match l.map(|a| a["ok"] == true) {
                        Some(false) => "dialog-warning-symbolic",
                        _ if j.when == When::Manual => "document-save-symbolic",
                        _ => "alarm-symbolic",
                    };
                    r.add_prefix(&gtk::Image::from_icon_name(icon));
                    let (run, edit, del) = (button("Back up now", ""), icon_button("document-edit-symbolic", "Edit plan"), icon_button("user-trash-symbolic", "Delete plan"));
                    let (u, n, v) = (ui.clone(), j.name.clone(), j.vault.clone());
                    run.connect_clicked(move |_| go(plan::run(u.clone(), n.clone(), v.clone())));
                    let (u, n) = (ui.clone(), j.name.clone());
                    del.connect_clicked(move |_| {
                        let (ui, n) = (u.clone(), n.clone());
                        go(async move {
                            if ui.confirm("Delete this plan?", &format!("“{n}” will no longer run. Its backups stay in the vault."), "Delete", true).await {
                                if let Err(e) = ui.be.call(&args!["-y", "job", "delete", n], None).await {
                                    ui.error("The plan was not deleted", &e);
                                }
                                ui.refresh_all();
                            }
                        });
                    });
                    let u = ui.clone();
                    edit.connect_clicked(move |_| go(plan::edit(u.clone(), Some(j.clone()))));
                    r.add_suffix(&run);
                    r.add_suffix(&edit);
                    r.add_suffix(&del);
                    g.add(&r);
                }
                plans.append(&g);
            });
        }
    };
    ui.refresh.borrow_mut().push(Box::new(load));
    w.upcast()
}

pub fn drives(ui: &Ui) -> gtk::Widget {
    let (w, b) = page("Drives", "Partitions and health of the connected drives.");
    let busy = Rc::new(Cell::new(false));
    let load = {
        let ui = ui.clone();
        move || {
            if busy.replace(true) {
                return;
            }
            let (ui, b, busy) = (ui.clone(), b.clone(), busy.clone());
            go(async move {
                let ds = ui.disks().await;
                clear(&b);
                busy.set(false);
                if ds.is_empty() {
                    b.append(&empty("drive-harddisk-symbolic", "No drives found", ""));
                }
                for d in ds {
                    let bus = s(&d["tran"]).to_uppercase();
                    let g = group(&gtk::glib::markup_escape_text(&disk_title(&d)), &[bus, s(&d["layout"]["table"]).to_uppercase(), if d["rota"] == true { "hard disk".into() } else { "solid state".into() }].iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(" · "));
                    let h = button("Check health", "flat");
                    g.set_header_suffix(Some(&h));
                    let (ui2, path) = (ui.clone(), s(&d["path"]));
                    h.connect_clicked(move |_| {
                        let (ui, path) = (ui2.clone(), path.clone());
                        go(async move {
                            match ui.be.call(&args!["health", path], None).await {
                                Ok(v) => {
                                    let mut t = vec![];
                                    let mut add = |k: &str, l: &str, u: &str| {
                                        if let Some(n) = v[k].as_i64() {
                                            t.push(format!("{l}: {n}{u}"))
                                        }
                                    };
                                    add("temperature", "Temperature", " °C");
                                    add("hours", "Hours in use", "");
                                    add("wear_percent", "Wear", " %");
                                    add("reallocated", "Reallocated sectors", "");
                                    let ok = v["passed"] == true;
                                    ui.error(if ok { "The drive reports good health" } else { "The drive reports a failure – back it up now" }, &t.join("\n"));
                                }
                                Err(e) => ui.error("Health is not available", &e),
                            }
                        });
                    });
                    let total = d["size"].as_u64().unwrap_or(1).max(1) as f64;
                    for p in d["layout"]["parts"].as_array().into_iter().flatten() {
                        let n = p["number"].as_u64().unwrap_or(0) as u32;
                        let node = sectora_core::device::part_path(std::path::Path::new(&s(&d["path"])), n).display().to_string();
                        let mounts = d["children"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|c| c["path"] == node.as_str())
                            .map(|c| c["mountpoints"].as_array().into_iter().flatten().map(s).filter(|m| !m.is_empty()).collect::<Vec<_>>().join(", "))
                            .unwrap_or_default();
                        let name = [s(&p["label"]), s(&p["name"])].into_iter().find(|x| !x.is_empty()).unwrap_or_else(|| node.clone());
                        let fs = s(&p["fs"]);
                        let sub = [node.clone(), if fs.is_empty() { "unknown content".into() } else { fs }, size(&p["size"]), mounts];
                        let r = row(&name, &sub.iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(" · "));
                        let l = gtk::LevelBar::builder().valign(gtk::Align::Center).width_request(140).value((p["size"].as_u64().unwrap_or(0) as f64 / total).min(1.0)).tooltip_text("Share of the drive").build();
                        for o in ["low", "high", "full"] {
                            l.remove_offset_value(Some(o));
                        }
                        l.update_property(&[gtk::accessible::Property::Label("Share of the drive")]);
                        r.add_suffix(&l);
                        g.add(&r);
                    }
                    if d["layout"].is_null() {
                        g.add(&row("The partitions cannot be read", "This needs administrator access and a working drive"));
                    }
                    b.append(&g);
                }
            });
        }
    };
    ui.refresh.borrow_mut().push(Box::new(load));
    w.upcast()
}

/// Keeps drop-downs of drives current; `pick` returns the chosen drive.
fn live_disks(ui: &Ui, rows: &[adw::ComboRow]) -> Rc<RefCell<Vec<Value>>> {
    let store: Rc<RefCell<Vec<Value>>> = Default::default();
    let (st, ui2, rows) = (store.clone(), ui.clone(), rows.to_vec());
    ui.refresh.borrow_mut().push(Box::new(move || {
        let (st, ui, rows) = (st.clone(), ui2.clone(), rows.clone());
        go(async move {
            let ds = ui.disks().await;
            if *st.borrow() == ds {
                return;
            }
            let t: Vec<String> = ds.iter().map(disk_title).collect();
            let t: Vec<&str> = t.iter().map(|x| x.as_str()).collect();
            *st.borrow_mut() = ds.clone();
            for (i, r) in rows.iter().enumerate() {
                r.set_model(Some(&gtk::StringList::new(&t)));
                r.set_selected((i as u32).min(t.len().saturating_sub(1) as u32));
            }
        });
    }));
    store
}

pub fn clone(ui: &Ui) -> gtk::Widget {
    let (w, b) = page("Clone disk", "Copies one drive directly onto another, for example to move to a larger SSD. For the disk of the running system, use a live backup and restore it, or clone from the rescue disk.");
    let (from, to) = (disk_combo("From", &[]), disk_combo("To", &[]));
    let ds = live_disks(ui, &[from.clone(), to.clone()]);
    let g = group("Drives", "");
    g.add(&from);
    g.add(&to);
    b.append(&g);
    let g = group("Options", "");
    let fit = fit_combo();
    fit.set_selected(1);
    let sector = switch("Sector by sector", "Copies everything, including free space; needs an equal or larger target", false);
    let uni = switch("Different computer (Universal Restore)", "Adds drivers and a new boot loader to a Linux system", false);
    g.add(&fit);
    g.add(&sector);
    g.add(&uni);
    b.append(&g);
    let start = button("Clone…", "destructive-action");
    start.add_css_class("pill");
    start.set_halign(gtk::Align::Center);
    b.append(&start);
    let ui = ui.clone();
    start.connect_clicked(move |_| {
        let d = ds.borrow();
        let (Some(a), Some(t)) = (d.get(from.selected() as usize), d.get(to.selected() as usize)) else { return };
        if a["path"] == t["path"] {
            return ui.error("Choose two different drives", "Source and target are the same.");
        }
        let (src, dst, title) = (s(&a["path"]), s(&t["path"]), disk_title(t));
        let mut c = args!["-y", "clone", src, dst, "--fit", FITS[fit.selected() as usize].1];
        if sector.is_active() {
            c.push("--sector-by-sector".into());
        }
        if uni.is_active() {
            c.push("--universal".into());
        }
        let ui = ui.clone();
        go(async move {
            if ui.confirm_erase(&dst, &title).await {
                let _ = ui.task(&format!("Clone {src} to {dst}"), c, None, |_| {}).await;
            }
        });
    });
    w.upcast()
}

pub fn tools(ui: &Ui) -> gtk::Widget {
    let (w, b) = page("Tools", "");
    let g = group("Emergency", "");
    let tool = |g: &adw::PreferencesGroup, icon: &str, t: &str, d: &str, f: fn(Ui)| {
        let r = row(t, d);
        r.set_activatable(true);
        r.add_prefix(&gtk::Image::from_icon_name(icon));
        r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        let ui = ui.clone();
        r.connect_activated(move |_| f(ui.clone()));
        g.add(&r);
    };
    tool(&g, "media-optical-symbolic", "Create rescue disk", "Bootable ISO or USB stick for restoring a computer that no longer starts", rescue);
    tool(&g, "computer-symbolic", "Universal Restore", "Make a restored Linux system start on different hardware", universal);
    b.append(&g);
    let g = group("Protection", "");
    tool(&g, "security-high-symbolic", "Ransomware guard", "Watch folders and suspend programs that start encrypting them", guard);
    b.append(&g);
    let g = group("Files", "");
    tool(&g, "emblem-synchronizing-symbolic", "Synchronise folders", "Update, mirror or two-way", sync);
    tool(&g, "folder-download-symbolic", "Archive old files", "Move large, unused files into a vault to free space", archive);
    b.append(&g);
    let g = group("Drives", "");
    tool(&g, "edit-clear-all-symbolic", "Erase a drive", "Overwrite everything before selling or recycling it", wipe);
    b.append(&g);
    w.upcast()
}

fn rescue(ui: Ui) {
    go(async move {
        let ds = ui.disks().await;
        let ds: Vec<Value> = ds.into_iter().filter(|d| d["rm"] == true || d["tran"] == "usb").collect();
        let (d, p, ok) = form("Create rescue disk", "Create", "suggested-action");
        let g = group("", "Built from this computer's kernel and tools. It contains no personal data. Boot it, then choose “Restore a disk”.");
        let mut t = vec!["ISO file only".to_string()];
        t.extend(ds.iter().map(disk_title));
        let to = combo("Write to", &t.iter().map(|x| x.as_str()).collect::<Vec<_>>());
        to.set_subtitle("Only USB drives are offered");
        g.add(&to);
        p.add(&g);
        d.set_content_height(320);
        let (ui2, d2) = (ui.clone(), d.clone());
        ok.connect_clicked(move |_| {
            let usb = (to.selected() > 0).then(|| ds[to.selected() as usize - 1].clone());
            d2.close();
            let ui = ui2.clone();
            go(async move {
                if let Some(u) = &usb {
                    if !ui.confirm_erase(&s(&u["path"]), &disk_title(u)).await {
                        return;
                    }
                }
                let Some(iso) = ui.pick_save("Save rescue image", "sectora-rescue.iso").await else { return };
                let mut a = args!["-y", "rescue-media", iso];
                if let Some(u) = usb {
                    a.extend(args!["--usb", s(&u["path"])]);
                }
                let _ = ui.task("Create rescue disk", a, None, |_| {}).await;
            });
        });
        d.present(Some(&ui.win));
    });
}

fn universal(ui: Ui) {
    go(async move {
        let ds = ui.disks().await;
        let (d, p, ok) = form("Universal Restore", "Adapt", "suggested-action");
        let g = group("", "Rebuilds the start-up files of the Linux system on this disk with drivers for any hardware and installs its boot loader again. Windows adapts by itself.");
        let c = disk_combo("Disk", &ds);
        g.add(&c);
        p.add(&g);
        d.set_content_height(300);
        let (ui2, d2) = (ui.clone(), d.clone());
        ok.connect_clicked(move |_| {
            let Some(x) = ds.get(c.selected() as usize) else { return };
            d2.close();
            let (ui, a) = (ui2.clone(), args!["-y", "universal", s(&x["path"])]);
            go(async move {
                let _ = ui.task("Universal Restore", a, None, |_| {}).await;
            });
        });
        d.present(Some(&ui.win));
    });
}

fn guard(ui: Ui) {
    let (d, p, ok) = form("Ransomware guard", "Start", "suggested-action");
    let g = group("", "Runs until you cancel its task or close Sectora. Decoy files are placed in the folder. To protect it permanently, enable the sectora-guard service (see README).");
    let f = folder_entry(&ui, "Folder to protect", &gtk::glib::home_dir().display().to_string());
    let stop = switch("Suspend suspicious programs", "Otherwise they are only reported", true);
    let n = spin("Sensitivity", "Suspicious files within 20 seconds before it reacts", 8.0, 100.0);
    g.add(&f);
    g.add(&stop);
    g.add(&n);
    p.add(&g);
    d.set_content_height(420);
    let (ui2, d2) = (ui.clone(), d.clone());
    ok.connect_clicked(move |_| {
        let mut a = args!["guard", f.text(), "--threshold", (n.value() as u32).max(1)];
        if !stop.is_active() {
            a.push("--report-only".into());
        }
        d2.close();
        let ui = ui2.clone();
        go(async move {
            let u = ui.clone();
            let _ = ui
                .task("Ransomware guard", a, None, move |t| {
                    if t.contains("ransomware") {
                        u.error("Possible ransomware detected", t)
                    }
                })
                .await;
        });
    });
    d.present(Some(&ui.win));
}

fn sync(ui: Ui) {
    let (d, p, ok) = form("Synchronise folders", "Synchronise", "suggested-action");
    let g = group("", "");
    let (a, b) = (folder_entry(&ui, "Source", ""), folder_entry(&ui, "Target", ""));
    let m = combo("Mode", &["Update: copy new and changed files", "Mirror: also delete extra files in the target", "Two-way: newest file wins"]);
    m.set_use_subtitle(true);
    let x = entry("Skip (comma-separated patterns)", "");
    g.add(&a);
    g.add(&b);
    g.add(&m);
    g.add(&x);
    p.add(&g);
    d.set_content_height(400);
    let (ui2, d2) = (ui.clone(), d.clone());
    ok.connect_clicked(move |_| {
        if a.text().is_empty() || b.text().is_empty() {
            return ui2.error("Choose both folders", "Source and target are needed.");
        }
        let mode = ["update", "mirror", "twoway"][m.selected() as usize];
        let mut c = args!["-y", "sync", a.text(), b.text(), "--mode", mode];
        for e in x.text().split(',').map(|e| e.trim()).filter(|e| !e.is_empty()) {
            c.push(format!("--exclude={e}"));
        }
        let (ui, d) = (ui2.clone(), d2.clone());
        go(async move {
            if mode == "mirror" {
                let mut dry = c.clone();
                dry.push("--dry-run".into());
                match ui.be.call(&dry, None).await {
                    Ok(v) if v["deleted"].as_u64() > Some(0) => {
                        if !ui.confirm(&format!("Delete {} items in the target?", v["deleted"]), "They do not exist in the source.", "Delete and mirror", true).await {
                            return;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => return ui.error("Synchronisation is not possible", &e),
                }
            }
            d.close();
            let _ = ui.task("Synchronise folders", c, None, |_| {}).await;
        });
    });
    d.present(Some(&ui.win));
}

fn archive(ui: Ui) {
    let (d, p, ok) = form("Archive old files", "Find files…", "suggested-action");
    let g = group("", "Matching files are stored in the vault, checked, and only then removed from the folder. Restore them any time from Recovery.");
    let f = folder_entry(&ui, "Folder", "");
    let v = folder_entry(&ui, "Vault", ui.vaults.borrow().first().map_or("", |x| x.as_str()));
    let age = spin("Unchanged for days", "", 180.0, 9999.0);
    let min = spin("At least (MiB)", "", 100.0, 999999.0);
    g.add(&f);
    g.add(&v);
    g.add(&age);
    g.add(&min);
    p.add(&g);
    d.set_content_height(460);
    let (ui2, d2) = (ui.clone(), d.clone());
    ok.connect_clicked(move |_| {
        let vault = v.text().to_string();
        if f.text().is_empty() || vault.is_empty() {
            return ui2.error("Choose folder and vault", "Both are needed.");
        }
        let a = args!["-y", "archive", f.text(), "--vault", vault, "--older-than-days", age.value() as u32, "--larger-than", format!("{}M", min.value() as u64)];
        let (ui, d) = (ui2.clone(), d2.clone());
        go(async move {
            let mut dry = a.clone();
            dry.push("--dry-run".into());
            match ui.vault_call(&vault, dry).await {
                Some(Ok(r)) => {
                    let l: Vec<String> = r["files"].as_array().into_iter().flatten().map(s).collect();
                    if l.is_empty() {
                        return ui.say("No file matches");
                    }
                    let mut t = l.iter().take(10).cloned().collect::<Vec<_>>().join("\n");
                    if l.len() > 10 {
                        t += &format!("\n… and {} more", l.len() - 10);
                    }
                    if ui.confirm(&format!("Archive {} files?", l.len()), &t, "Archive", true).await {
                        d.close();
                        let pw = ui.password(&vault);
                        let _ = ui.task("Archive files", a, pw, |_| {}).await;
                    }
                }
                Some(Err(e)) => ui.error("Archiving is not possible", &e),
                None => {}
            }
        });
    });
    d.present(Some(&ui.win));
}

fn wipe(ui: Ui) {
    go(async move {
        let ds = ui.disks().await;
        let (d, p, ok) = form("Erase a drive", "Erase…", "destructive-action");
        let g = group("", "Nothing can be recovered afterwards. For SSDs, the controller's secure discard reaches spare areas that overwriting cannot.");
        let c = disk_combo("Drive", &ds);
        let m = combo("Method", &["Zeros (1 pass)", "Random data (1 pass)", "DoD-style (3 passes)", "Secure discard (SSD)"]);
        let v = switch("Check afterwards", "", true);
        g.add(&c);
        g.add(&m);
        g.add(&v);
        p.add(&g);
        d.set_content_height(400);
        let (ui2, d2) = (ui.clone(), d.clone());
        ok.connect_clicked(move |_| {
            let Some(x) = ds.get(c.selected() as usize) else { return };
            let (dev, title) = (s(&x["path"]), disk_title(x));
            let mut a = args!["-y", "wipe", dev, "--method", ["zero", "random", "dod", "discard"][m.selected() as usize]];
            if v.is_active() {
                a.push("--verify".into());
            }
            let (ui, d) = (ui2.clone(), d2.clone());
            go(async move {
                if ui.confirm_erase(&dev, &title).await {
                    d.close();
                    let _ = ui.task(&format!("Erase {dev}"), a, None, |_| {}).await;
                }
            });
        });
        d.present(Some(&ui.win));
    });
}

pub fn activity(ui: &Ui) -> gtk::Widget {
    let (w, b) = page("Activity", "What Sectora did on this computer, newest first.");
    let ui2 = ui.clone();
    ui.refresh.borrow_mut().push(Box::new(move || {
        let (ui, b) = (ui2.clone(), b.clone());
        go(async move {
            let v = ui.be.call(&args!["activity", "--limit", 200], None).await.unwrap_or_default();
            clear(&b);
            let l = v.as_array().cloned().unwrap_or_default();
            if l.is_empty() {
                return b.append(&empty("document-open-recent-symbolic", "Nothing yet", "Backups, restores and checks will be listed here."));
            }
            let g = group("", "");
            for a in l {
                let mut t = s(&a["action"]);
                if let Some(c) = t.get_mut(..1) {
                    c.make_ascii_uppercase();
                }
                let job = s(&a["job"]);
                let r = row(&if job.is_empty() { t } else { format!("{t} “{job}”") }, &s(&a["text"]));
                r.set_subtitle_selectable(true);
                let ok = a["ok"] == true;
                let i = gtk::Image::from_icon_name(if ok { "emblem-ok-symbolic" } else { "dialog-warning-symbolic" });
                i.update_property(&[gtk::accessible::Property::Label(if ok { "Successful" } else { "Failed" })]);
                r.add_prefix(&i);
                let l = label(&when(&a["time"]), "dim-label");
                l.set_wrap(false);
                r.add_suffix(&l);
                g.add(&r);
            }
            b.append(&g);
        });
    }));
    w.upcast()
}

pub fn settings(ui: &Ui) -> gtk::Widget {
    let (w, b) = page("Settings", "");
    let g = group("Notifications", "Sent after each run of a plan and by the ransomware guard.");
    let desk = switch("Desktop notifications", "", false);
    let fail = switch("Only problems", "Stay quiet when everything went well", false);
    let hook = entry("Webhook address (receives JSON)", "");
    g.add(&desk);
    g.add(&fail);
    g.add(&hook);
    b.append(&g);
    let g = group("E-mail", "");
    let host = entry("SMTP server", "");
    let sec = combo("Security", &["TLS", "STARTTLS", "None"]);
    let port = spin("Port", "Zero uses the default", 0.0, 65535.0);
    let user = entry("User name", "");
    let pass = adw::PasswordEntryRow::builder().title("Password").build();
    let from = entry("Sender", "");
    let to = entry("Recipients (comma-separated)", "");
    for x in [host.upcast_ref::<gtk::Widget>(), sec.upcast_ref(), port.upcast_ref(), user.upcast_ref(), pass.upcast_ref(), from.upcast_ref(), to.upcast_ref()] {
        g.add(x);
    }
    b.append(&g);
    let bx = gtk::Box::builder().spacing(12).halign(gtk::Align::Center).build();
    let (save, test) = (button("Save", "suggested-action"), button("Save and send test", ""));
    save.add_css_class("pill");
    test.add_css_class("pill");
    bx.append(&test);
    bx.append(&save);
    b.append(&bx);
    const SEC: [&str; 3] = ["tls", "starttls", "none"];
    let get = {
        let (desk, fail, hook, host, sec, port, user, pass, from, to) = (
            desk.clone(), fail.clone(), hook.clone(), host.clone(), sec.clone(), port.clone(), user.clone(), pass.clone(), from.clone(), to.clone(),
        );
        move || {
            json!({ "desktop": desk.is_active(), "only_failures": fail.is_active(), "webhook": hook.text().as_str(), "smtp_host": host.text().as_str(),
                "smtp_security": SEC[sec.selected() as usize], "smtp_port": port.value() as u16, "smtp_user": user.text().as_str(),
                "smtp_password": pass.text().as_str(), "mail_from": from.text().as_str(), "mail_to": to.text().as_str() })
            .to_string()
        }
    };
    for (btn, t) in [(&save, false), (&test, true)] {
        let (ui, get) = (ui.clone(), get.clone());
        btn.connect_clicked(move |_| {
            let mut a = args!["settings", "--set", get()];
            if t {
                a.push("--test".into());
            }
            let ui = ui.clone();
            go(async move {
                match ui.be.call(&a, None).await {
                    Ok(_) => ui.say(if t { "Saved; test message sent" } else { "Settings saved" }),
                    Err(e) => ui.error("Settings", &e),
                }
            });
        });
    }
    // Loaded once: later refreshes must not overwrite what is being typed.
    let (ui2, once) = (ui.clone(), Cell::new(false));
    ui.refresh.borrow_mut().push(Box::new(move || {
        if once.replace(true) {
            return;
        }
        let ui = ui2.clone();
        let (desk, fail, hook, host, sec, port, user, pass, from, to) = (
            desk.clone(), fail.clone(), hook.clone(), host.clone(), sec.clone(), port.clone(), user.clone(), pass.clone(), from.clone(), to.clone(),
        );
        go(async move {
            let Ok(v) = ui.be.call(&args!["settings"], None).await else { return };
            desk.set_active(v["desktop"] == true);
            fail.set_active(v["only_failures"] == true);
            hook.set_text(&s(&v["webhook"]));
            host.set_text(&s(&v["smtp_host"]));
            sec.set_selected(SEC.iter().position(|x| v["smtp_security"] == *x).unwrap_or(0) as u32);
            port.set_value(v["smtp_port"].as_f64().unwrap_or(0.0));
            user.set_text(&s(&v["smtp_user"]));
            pass.set_text(&s(&v["smtp_password"]));
            from.set_text(&s(&v["mail_from"]));
            to.set_text(&s(&v["mail_to"]));
        });
    }));
    w.upcast()
}
