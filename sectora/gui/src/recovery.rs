//! Vault contents and everything that can be done with a version.
use crate::app::*;
use crate::args;
use crate::plan::open_or_create;
use adw::prelude::*;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub fn build(ui: &Ui) -> gtk::Widget {
    let (w, b) = page("Recovery", "Restore whole disks, single partitions or individual files.");
    let g = group("Vault", "");
    let pick = combo("Location", &[]);
    pick.set_use_subtitle(true);
    let add = icon_button("list-add-symbolic", "Open or create a vault");
    let find = icon_button("system-search-symbolic", "Search all drives for vaults");
    let h = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    h.append(&find);
    h.append(&add);
    g.set_header_suffix(Some(&h));
    g.add(&pick);
    let tools = gtk::FlowBox::builder()
        .homogeneous(true)
        .column_spacing(6)
        .row_spacing(6)
        .min_children_per_line(2)
        .max_children_per_line(5)
        .selection_mode(gtk::SelectionMode::None)
        .margin_top(12)
        .build();
    let (check, clean, lock, guard, off) =
        (button("Verify all", ""), button("Clean up…", ""), button("Password…", ""), button("Write protection…", ""), button("Off-site copy…", ""));
    for x in [&check, &clean, &lock, &guard, &off] {
        let c = gtk::FlowBoxChild::builder().child(x).focusable(false).build();
        tools.append(&c);
    }
    b.append(&g);
    b.append(&tools);
    let list = gtk::Box::new(gtk::Orientation::Vertical, 12);
    b.append(&list);

    let busy = Rc::new(Cell::new(false));
    let again = Rc::new(Cell::new(false));
    let shown: Rc<RefCell<Vec<String>>> = Default::default();
    let guarded = Rc::new(Cell::new(false));
    let load: Rc<dyn Fn(bool)> = {
        let (ui, pick, list, tools, busy, again, shown, guarded) =
            (ui.clone(), pick.clone(), list.clone(), tools.clone(), busy.clone(), again.clone(), shown.clone(), guarded.clone());
        Rc::new(move |ask: bool| {
            if busy.replace(true) {
                again.set(true);
                return;
            }
            let (ui, pick, list, tools, busy, again, shown, guarded) =
                (ui.clone(), pick.clone(), list.clone(), tools.clone(), busy.clone(), again.clone(), shown.clone(), guarded.clone());
            go(async move {
                loop {
                    again.set(false);
                    let vs = ui.vaults.borrow().clone();
                    if *shown.borrow() != vs {
                        let cur = shown.borrow().get(pick.selected() as usize).cloned();
                        *shown.borrow_mut() = vs.clone();
                        pick.set_model(Some(&gtk::StringList::new(&vs.iter().map(|x| x.as_str()).collect::<Vec<_>>())));
                        if let Some(i) = cur.and_then(|c| vs.iter().position(|v| *v == c)) {
                            pick.set_selected(i as u32);
                        }
                    }
                    pick.set_visible(!vs.is_empty());
                    tools.set_visible(!vs.is_empty());
                    match vs.get(pick.selected() as usize) {
                        None => {
                            clear(&list);
                            list.append(&empty("drive-harddisk-symbolic", "No vault yet", "Create a backup plan, or open an existing vault with the plus button."));
                        }
                        Some(v) => {
                            // Do not pop up a password question for a page nobody looks at.
                            let r = if ask { ui.vault_call(v, args!["versions", v]).await } else { Some(ui.be.call(&args!["versions", v], ui.password(v).as_deref()).await) };
                            clear(&list);
                            match r {
                                Some(Ok(d)) => {
                                    guarded.set(d["guarded"] == true);
                                    versions(&ui, v, &d, &list)
                                }
                                Some(Err(e)) if !e.contains("password") => problem(&ui, v, &e, &list),
                                _ => {
                                    let p = empty("dialog-password-symbolic", "Vault is locked", "");
                                    let u = button("Unlock", "suggested-action");
                                    u.add_css_class("pill");
                                    u.set_halign(gtk::Align::Center);
                                    p.set_child(Some(&u));
                                    let (ui2, v) = (ui.clone(), v.clone());
                                    u.connect_clicked(move |_| {
                                        let (ui, v) = (ui2.clone(), v.clone());
                                        go(async move {
                                            if ui.vault_call(&v, args!["versions", v]).await.is_some() {
                                                ui.refresh_all();
                                            }
                                        });
                                    });
                                    list.append(&p);
                                }
                            }
                        }
                    }
                    if !again.get() {
                        break;
                    }
                }
                busy.set(false);
            });
        })
    };
    let l = load.clone();
    pick.connect_selected_notify(move |_| l(false));
    let l = load.clone();
    ui.refresh.borrow_mut().push(Box::new(move || l(false)));

    let current = {
        let (shown, pick) = (shown.clone(), pick.clone());
        move || shown.borrow().get(pick.selected() as usize).cloned()
    };
    // Each button works on the vault that is selected at the time.
    let on = |b: &gtk::Button, f: fn(Ui, String, bool)| {
        let (ui, c, g) = (ui.clone(), current.clone(), guarded.clone());
        b.connect_clicked(move |_| {
            if let Some(v) = c() {
                f(ui.clone(), v, g.get())
            }
        });
    };
    on(&check, |ui, v, _| {
        go(async move {
            let pw = ui.password(&v);
            let _ = ui.task("Verify vault", args!["verify", v], pw, |_| {}).await;
        })
    });
    on(&clean, clean_up);
    on(&lock, |ui, v, _| {
        go(async move {
            let Some(p) = ui.ask_password("Change vault password", "Enter the new password. Existing backups stay readable with it.", true).await else { return };
            let old = ui.password(&v).unwrap_or_default();
            // The command reads the old password from the first line and the new one from the second.
            let r = ui.be.call(&args!["passwd", v], Some(&format!("{old}\n{p}"))).await;
            match r {
                Ok(_) => {
                    ui.passwords.borrow_mut().insert(v, p);
ui.say("Password changed");
                }
                Err(e) => ui.error("The password was not changed", &e),
            }
        })
    });
    on(&guard, |ui, v, g| {
        go(async move {
            let (t, b, verb) = if g {
                ("Backup files are write-protected", "They cannot be changed or deleted by other programs. Turn the protection off?", "Turn off")
            } else {
                ("Protect backup files?", "Finished backup files become immutable, so ransomware and accidents cannot change or delete them. Sectora can still clean up old versions.", "Protect")
            };
            if ui.confirm(t, b, verb, g).await {
                match ui.be.call(&args!["protect", v, if g { "off" } else { "on" }], ui.password(&v).as_deref()).await {
                    Ok(_) => ui.say(if g { "Protection is off" } else { "Backup files are protected" }),
                    Err(e) => ui.error("Protection could not be changed", &e),
                }
                ui.refresh_all();
            }
        })
    });
    on(&off, |ui, v, _| {
        let (d, p, ok) = form("Off-site copy", "Copy now", "suggested-action");
        let g = group("Destination", "A folder, ssh:user@host:path, or rclone:remote:path for cloud storage. Files that no longer exist in the vault are removed there.");
        let e = folder_entry(&ui, "Destination", "");
        g.add(&e);
        p.add(&g);
        let (ui2, d2) = (ui.clone(), d.clone());
        ok.connect_clicked(move |_| {
            let (ui, v, to) = (ui2.clone(), v.clone(), e.text().to_string());
            if to.is_empty() {
                return;
            }
            d2.close();
            go(async move {
                let _ = ui.task("Off-site copy", args!["replicate", v, to], None, |_| {}).await;
            });
        });
        d.present(Some(&ui.win));
    });
    let u = ui.clone();
    find.connect_clicked(move |b| {
        let (ui, b) = (u.clone(), b.clone());
        go(async move {
            b.set_sensitive(false);
            match ui.be.call(&args!["find-vaults"], None).await {
                Ok(v) => {
                    let n = v.as_array().map_or(0, |a| a.len());
                    for x in v.as_array().into_iter().flatten() {
                        ui.remember_vault(&s(x));
                    }
                    ui.say(&if n == 0 { "No vault found on the connected drives".into() } else { format!("{n} vault(s) found") });
                    ui.refresh_all();
                }
                Err(e) => ui.error("The search failed", &e),
            }
            b.set_sensitive(true);
        });
    });
    let u = ui.clone();
    add.connect_clicked(move |_| {
        let ui = u.clone();
        go(async move {
            let Some(p) = ui.pick_folder("Open or create a vault").await else { return };
            let enc = if std::path::Path::new(&p).join("vault.json").exists() {
                false
            } else {
                ui.confirm("Encrypt the vault?", "If this folder holds no vault yet, one is created. Encryption protects it with a password (AES-256).", "Encrypt", false).await
            };
            if open_or_create(&ui, &p, enc, "512M").await {
                ui.refresh_all();
            }
        });
    });
    w.upcast()
}

fn problem(ui: &Ui, vault: &str, e: &str, list: &gtk::Box) {
    let p = empty("dialog-warning-symbolic", "Vault is not available", &format!("{e}. If it is on an external drive, connect and mount it."));
    let b = button("Remove from list", "");
    b.set_halign(gtk::Align::Center);
    let (ui, v) = (ui.clone(), vault.to_string());
    b.connect_clicked(move |_| {
        ui.forget_vault(&v);
        ui.refresh_all();
    });
    p.set_child(Some(&b));
    list.append(&p);
}

fn versions(ui: &Ui, vault: &str, d: &Value, list: &gtk::Box) {
    let vs = d["versions"].as_array().cloned().unwrap_or_default();
    let lock = if d["encrypted"] == true { "encrypted" } else { "not encrypted" };
    let g = group("Versions", &format!("{} stored, {lock}{}", size(&d["usage"]), if d["guarded"] == true { ", write-protected" } else { "" }));
    list.append(&g);
    if vs.is_empty() {
        g.add(&row("No versions yet", "Run a backup plan to create the first one"));
    }
    for id in d["damaged"].as_array().into_iter().flatten() {
        let r = row(&s(id), "This version is damaged and cannot be read");
        r.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
        g.add(&r);
    }
    for v in vs.iter().rev() {
        let id = s(&v["id"]);
        let disk = v["kind"] == "disk";
        let sub = [s(&v["source"]), format!("{} protected", size(&v["data_size"])), format!("{} added", size(&v["stored_size"])), s(&v["mode"]), s(&v["comment"])];
        let e = adw::ExpanderRow::builder()
            .title(when(&v["time"]))
            .subtitle(sub.iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(" · "))
            .use_markup(false)
            .build();
        e.add_prefix(&gtk::Image::from_icon_name(if disk { "drive-harddisk-symbolic" } else { "folder-symbolic" }));
        let mark = |icon: &str, tip: &str| {
            let i = gtk::Image::builder().icon_name(icon).tooltip_text(tip).build();
            i.update_property(&[gtk::accessible::Property::Label(tip)]);
            e.add_suffix(&i);
        };
        if v["pinned"] == true {
            mark("view-pin-symbolic", "Pinned: never cleaned up");
        }
        match v["verify_ok"].as_bool() {
            Some(true) => mark("emblem-ok-symbolic", "Verified"),
            Some(false) => mark("dialog-warning-symbolic", "Damaged"),
            None => {}
        }
        let act = |title: &str, sub: &str, icon: &str, f: Box<dyn Fn(Ui, String, String)>| {
            let r = row(title, sub);
            r.set_activatable(true);
            r.add_prefix(&gtk::Image::from_icon_name(icon));
            r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let (ui, vault, id) = (ui.clone(), vault.to_string(), id.clone());
            r.connect_activated(move |_| f(ui.clone(), vault.clone(), id.clone()));
            e.add_row(&r);
        };
        if disk {
            act("Restore disk or partition…", "", "document-revert-symbolic", Box::new(|ui, v, i| go(restore_disk(ui, v, i))));
            act("Start as virtual machine", "Runs directly from the backup; changes are discarded", "computer-symbolic", Box::new(|ui, v, i| go(async move {
                let pw = ui.password(&v);
                let _ = ui.task("Virtual machine", args!["boot", v, i], pw, |_| {}).await;
            })));
            act("Export as virtual disk…", "raw, qcow2, VHDX, VMDK or VDI", "document-save-as-symbolic", Box::new(export));
        } else {
            act("Restore files…", "", "document-revert-symbolic", Box::new(restore_files));
        }
        act("Browse", "Opens the contents in the file manager, read-only", "folder-open-symbolic", Box::new(|ui, v, i| go(browse(ui, v, i))));
        act("Verify", "", "emblem-ok-symbolic", Box::new(|ui, v, i| go(async move {
            let pw = ui.password(&v);
            let _ = ui.task("Verify version", args!["verify", v, i], pw, |_| {}).await;
        })));
        let (pinned, comment) = (v["pinned"] == true, s(&v["comment"]));
        act("Pin or comment…", "Pinned versions are never cleaned up", "view-pin-symbolic", Box::new(move |ui, v, i| {
            let (d, p, ok) = form("Version details", "Save", "suggested-action");
            let g = group("", "");
            let (a, b) = (switch("Pinned", "Never remove during clean-up", pinned), entry("Comment", &comment));
            g.add(&a);
            g.add(&b);
            p.add(&g);
            d.set_content_height(260);
            let (ui2, d2) = (ui.clone(), d.clone());
            ok.connect_clicked(move |_| {
                d2.close();
                let (ui, a) = (ui2.clone(), args!["note", v, i, "--pin", a.is_active(), format!("--comment={}", b.text())]);
                let pw = ui.password(&v);
                go(async move {
                    if let Err(e) = ui.be.call(&a, pw.as_deref()).await {
                        ui.error("Not saved", &e);
                    }
                    ui.refresh_all();
                });
            });
            d.present(Some(&ui.win));
        }));
        act("Delete", "Other versions are not affected", "user-trash-symbolic", Box::new(|ui, v, i| go(async move {
            if ui.confirm("Delete this version?", "It cannot be brought back. All other versions stay complete.", "Delete", true).await {
                let pw = ui.password(&v);
                let _ = ui.task("Delete version", args!["-y", "delete", v, i], pw, |_| {}).await;
            }
        })));
        g.add(&e);
    }
}

async fn restore_disk(ui: Ui, vault: String, id: String) {
    let Some(Ok(v)) = ui.vault_call(&vault, args!["show", vault, id]).await else { return };
    let disks = ui.disks().await;
    if disks.is_empty() {
        return ui.error("No target", "Connect a drive to restore to.");
    }
    let parts: Vec<Value> = v["layout"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| v["whole"] == true || v["partitions"].as_array().is_some_and(|a| a.contains(&p["number"])))
        .cloned()
        .collect();
    let (d, p, ok) = form("Restore from image", "Restore…", "destructive-action");
    let g = group("From the backup", &format!("{}, disk of {}", when(&v["summary"]["time"]), size(&v["layout"]["size"])));
    let mut names = vec!["Entire disk".to_string()];
    for q in &parts {
        let t = [s(&q["label"]), s(&q["name"])].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
        names.push(format!("Partition {} {t} – {}, {} used, {}", q["number"], size(&q["size"]), size(&q["used"]), s(&q["fs"])));
    }
    let what = combo("Restore", &names.iter().map(|x| x.as_str()).collect::<Vec<_>>());
    what.set_use_subtitle(true);
    g.add(&what);
    p.add(&g);
    let g = group("To", "");
    let disk = disk_combo("Target disk", &disks);
    let part = combo("Target partition", &[]);
    g.add(&disk);
    part.set_use_subtitle(true);
    g.add(&part);
    p.add(&g);
    let g = group("Options", "");
    let fit = fit_combo();
    let delta = switch("Only write differences", "Much faster when the target still holds an older state", false);
    let trim = switch("TRIM unused space", "Recommended for SSDs", true);
    let uni = switch("Different computer (Universal Restore)", "Adds drivers and a new boot loader to a Linux system", false);
    for x in [fit.upcast_ref::<gtk::Widget>(), delta.upcast_ref(), trim.upcast_ref(), uni.upcast_ref()] {
        g.add(x);
    }
    p.add(&g);
    let targets: Rc<RefCell<Vec<String>>> = Default::default();
    let update = {
        let (disks, disk, part, what, uni, targets) = (disks.clone(), disk.clone(), part.clone(), what.clone(), uni.clone(), targets.clone());
        move || {
            let single = what.selected() > 0;
            part.set_visible(single);
            uni.set_visible(!single);
            let Some(d) = disks.get(disk.selected() as usize) else { return };
            let mut t = Vec::new();
            let mut n = Vec::new();
            for q in d["layout"]["parts"].as_array().into_iter().flatten() {
                let num = q["number"].as_u64().unwrap_or(0) as u32;
                t.push(sectora_core::device::part_path(std::path::Path::new(&s(&d["path"])), num).display().to_string());
                n.push(format!("{num} · {} {} {}", size(&q["size"]), s(&q["fs"]), s(&q["label"])));
            }
            part.set_model(Some(&gtk::StringList::new(&n.iter().map(|x| x.as_str()).collect::<Vec<_>>())));
            *targets.borrow_mut() = t;
        }
    };
    update();
    let u = update.clone();
    disk.connect_selected_notify(move |_| u());
    what.connect_selected_notify(move |_| update());
    let (ui2, d2) = (ui.clone(), d.clone());
    ok.connect_clicked(move |_| {
        let Some(dk) = disks.get(disk.selected() as usize) else { return };
        let mut a = args!["-y"];
        let (dev, title);
        if what.selected() == 0 {
            dev = s(&dk["path"]);
            title = disk_title(dk);
            a.extend(args!["restore-disk", vault, id, dev]);
            if uni.is_active() {
                a.push("--universal".into());
            }
        } else {
            let Some(t) = targets.borrow().get(part.selected() as usize).cloned() else {
                return ui2.error("No target partition", "The target disk has no partition to restore into.");
            };
            dev = t;
            title = format!("{dev} on {}", disk_title(dk));
            a.extend(args!["restore-partition", vault, id, parts[what.selected() as usize - 1]["number"], dev]);
        }
        a.extend(args!["--fit", FITS[fit.selected() as usize].1]);
        if delta.is_active() {
            a.push("--delta".into());
        }
        if !trim.is_active() {
            a.push("--no-trim".into());
        }
        let (ui, d, pw) = (ui2.clone(), d2.clone(), ui2.password(&vault));
        go(async move {
            if ui.confirm_erase(&dev, &title).await {
                d.close();
                let _ = ui.task(&format!("Restore to {dev}"), a, pw, |_| {}).await;
            }
        });
    });
    d.present(Some(&ui.win));
}

fn export(ui: Ui, vault: String, id: String) {
    let (d, p, ok) = form("Export as virtual disk", "Export…", "suggested-action");
    let g = group("", "The file can be used with QEMU, Hyper-V, VMware or VirtualBox.");
    let f = combo("Format", &["qcow2", "vhdx", "vmdk", "vdi", "raw"]);
    g.add(&f);
    p.add(&g);
    d.set_content_height(260);
    let (ui2, d2) = (ui.clone(), d.clone());
    ok.connect_clicked(move |_| {
        let fmt = ["qcow2", "vhdx", "vmdk", "vdi", "raw"][f.selected() as usize];
        d2.close();
        let (ui, vault, id) = (ui2.clone(), vault.clone(), id.clone());
        go(async move {
            if let Some(o) = ui.pick_save("Export virtual disk", &format!("{id}.{}", if fmt == "raw" { "img" } else { fmt })).await {
                let pw = ui.password(&vault);
                let _ = ui.task("Export virtual disk", args!["export", vault, id, o, "--format", fmt], pw, |_| {}).await;
            }
        });
    });
    d.present(Some(&ui.win));
}

async fn browse(ui: Ui, vault: String, id: String) {
    let dir = gtk::glib::user_runtime_dir().join(format!("sectora-{id}"));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return ui.error("Cannot browse", &e.to_string());
    }
    let (pw, d2, win) = (ui.password(&vault), dir.clone(), ui.win.clone());
    ui.say("Cancel the task below when you are done browsing");
    let _ = ui
        .task("Browsing backup", args!["mount", vault, id, dir.display()], pw, move |t| {
            if t.starts_with("Mounted:") {
                let f = gtk::gio::File::for_path(&d2);
                gtk::FileLauncher::new(Some(&f)).launch(Some(&win), gtk::gio::Cancellable::NONE, |_| {});
            }
        })
        .await;
    let _ = std::fs::remove_dir(&dir);
}

fn restore_files(ui: Ui, vault: String, id: String) {
    let (d, p, ok) = form("Restore files", "Restore", "suggested-action");
    let g = group("Files", "Select single items, or leave everything unselected to restore all.");
    let up = icon_button("go-up-symbolic", "Parent folder");
    g.set_header_suffix(Some(&up));
    let here = Rc::new(RefCell::new("/".to_string()));
    let picked: Rc<RefCell<Vec<String>>> = Default::default();
    let rows: Rc<RefCell<Vec<adw::ActionRow>>> = Default::default();
    let count = row("Selected", "All files");
    p.add(&g);
    let show: Rc<RefCell<Option<Rc<dyn Fn(String)>>>> = Default::default();
    let f: Rc<dyn Fn(String)> = {
        let (ui, vault, id, g, here, picked, rows, show, count) =
            (ui.clone(), vault.clone(), id.clone(), g.clone(), here.clone(), picked.clone(), rows.clone(), Rc::downgrade(&show), count.clone());
        Rc::new(move |path: String| {
            let (ui, vault, id, g, here, picked, rows, show, count) =
                (ui.clone(), vault.clone(), id.clone(), g.clone(), here.clone(), picked.clone(), rows.clone(), show.clone(), count.clone());
            go(async move {
                let mut path = path;
                let r = loop {
                    let r = match ui.vault_call(&vault, args!["ls", vault, id, path]).await {
                        Some(Ok(v)) => v,
                        Some(Err(e)) => return ui.error("Cannot list files", &e),
                        None => return,
                    };
                    // On opening, skip past folders that only lead to the backed-up one.
                    match r.as_array().map(Vec::as_slice) {
                        Some([x]) if x["dir"] == true && rows.borrow().is_empty() => path = s(&x["path"]),
                        _ => break r,
                    }
                };
                *here.borrow_mut() = path.clone();
                g.set_title(&gtk::glib::markup_escape_text(&path));
                rows.borrow_mut().drain(..).for_each(|r| g.remove(&r));
                let items = r.as_array().cloned().unwrap_or_default();
                const MAX: usize = 500;
                for x in items.iter().take(MAX) {
                    let (dir, full) = (x["dir"] == true, s(&x["path"]));
                    let r = row(&s(&x["name"]), &if dir { String::new() } else { size(&x["size"]) });
                    let c = gtk::CheckButton::builder().valign(gtk::Align::Center).active(picked.borrow().contains(&full)).build();
                    c.update_property(&[gtk::accessible::Property::Label(&format!("Select {}", s(&x["name"])))]);
                    r.add_prefix(&gtk::Image::from_icon_name(if dir { "folder-symbolic" } else { "text-x-generic-symbolic" }));
                    r.add_prefix(&c);
                    let (picked, count, full2) = (picked.clone(), count.clone(), full.clone());
                    c.connect_toggled(move |c| {
                        let mut p = picked.borrow_mut();
                        p.retain(|y| *y != full2);
                        if c.is_active() {
                            p.push(full2.clone());
                        }
                        count.set_subtitle(&if p.is_empty() { "All files".into() } else { p.join(", ") });
                    });
                    if dir {
                        r.set_activatable(true);
                        r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                        let show = show.clone();
                        r.connect_activated(move |_| {
                            if let Some(f) = show.upgrade().and_then(|s| s.borrow().clone()) {
                                f(full.clone())
                            }
                        });
                    }
                    g.add(&r);
                    rows.borrow_mut().push(r);
                }
                if items.len() > MAX {
                    let r = row(&format!("{} more items", items.len() - MAX), "Use Browse to see all of them in the file manager");
                    g.add(&r);
                    rows.borrow_mut().push(r);
                }
            });
        })
    };
    *show.borrow_mut() = Some(f.clone());
    f("/".into());
    let (h2, f2) = (here.clone(), f.clone());
    up.connect_clicked(move |_| {
        let p = std::path::Path::new(&*h2.borrow()).parent().map(|p| p.display().to_string());
        if let Some(p) = p {
            f2(p)
        }
    });
    let g = group("Destination", "");
    let orig = switch("Original location", "Put files back where they came from", true);
    let to = folder_entry(&ui, "Restore into folder", "");
    to.set_visible(false);
    let t2 = to.clone();
    orig.connect_active_notify(move |o| t2.set_visible(!o.is_active()));
    let over = combo("If a file exists", &["Keep the existing file", "Replace if the backup is newer", "Always replace"]);
    g.add(&count);
    g.add(&orig);
    g.add(&to);
    g.add(&over);
    p.add(&g);
    // The dialog keeps the listing closure alive.
    let keep = RefCell::new(Some(show));
    d.connect_closed(move |_| {
        keep.borrow_mut().take();
    });
    let (ui2, d2) = (ui.clone(), d.clone());
    ok.connect_clicked(move |_| {
        let mut a = args!["restore-files", vault, id, "--overwrite", ["never", "if-newer", "always"][over.selected() as usize]];
        if !orig.is_active() {
            if to.text().is_empty() {
                return ui2.error("Choose a destination", "Select the folder to restore into.");
            }
            a.extend(args!["--to", to.text()]);
        }
        for x in picked.borrow().iter() {
            a.push(format!("--select={x}"));
        }
        d2.close();
        let (ui, pw) = (ui2.clone(), ui2.password(&vault));
        go(async move {
            if let Ok(r) = ui.task("Restore files", a, pw, |_| {}).await {
                ui.say(&format!("{} files restored, {} kept as they were", r["files"], r["skipped"]));
            }
        });
    });
    d.present(Some(&ui.win));
}

fn clean_up(ui: Ui, vault: String, _: bool) {
    let (d, p, ok) = form("Clean up versions", "Preview…", "suggested-action");
    let g = group("Keep", "Applies to each backup source separately. Zero switches a rule off. The newest and pinned versions always stay.");
    let rs = [
        ("--keep-last", spin("Newest versions", "", 3.0, 9999.0)),
        ("--daily", spin("Daily", "", 7.0, 9999.0)),
        ("--weekly", spin("Weekly", "", 4.0, 999.0)),
        ("--monthly", spin("Monthly", "", 6.0, 999.0)),
        ("--yearly", spin("Yearly", "", 0.0, 99.0)),
        ("--max-age-days", spin("Delete after days", "", 0.0, 99999.0)),
    ];
    rs.iter().for_each(|r| g.add(&r.1));
    p.add(&g);
    let (ui2, d2) = (ui.clone(), d.clone());
    ok.connect_clicked(move |_| {
        let mut a = args!["prune", vault];
        for (k, r) in &rs {
            a.extend(args![k, r.value() as u32]);
        }
        let (ui, d, vault) = (ui2.clone(), d2.clone(), vault.clone());
        go(async move {
            let mut dry = a.clone();
            dry.push("--dry-run".into());
            match ui.vault_call(&vault, dry).await {
                Some(Ok(v)) => {
                    let n = v["deleted"].as_array().map_or(0, |x| x.len());
                    if n == 0 {
                        return ui.say("Nothing to clean up with these rules");
                    }
                    if ui.confirm(&format!("Delete {n} versions?"), "They cannot be brought back.", "Delete", true).await {
                        d.close();
                        let pw = ui.password(&vault);
                        let _ = ui.task("Clean up", a, pw, |_| {}).await;
                    }
                }
                Some(Err(e)) => ui.error("Clean-up failed", &e),
                None => {}
            }
        });
    });
    d.present(Some(&ui.win));
}
