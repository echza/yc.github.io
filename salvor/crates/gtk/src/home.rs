//! Start page: disks, images and sessions.

use crate::ui::{ProgressDialog, Ui};
use adw::prelude::*;
use gtk::{gio, glib};
use salvor_core::device::{self, Device};
use salvor_core::util::human_size;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

pub fn page(ui: &Rc<Ui>) -> adw::NavigationPage {
    let view = adw::ToolbarView::new();
    let bar = adw::HeaderBar::new();
    let menu = gio::Menu::new();
    menu.append(Some("_About Salvor"), Some("win.about"));
    bar.pack_end(&gtk::MenuButton::builder().icon_name("open-menu-symbolic").tooltip_text("Menu").primary(true).menu_model(&menu).build());
    view.add_top_bar(&bar);

    let prefs = adw::PreferencesPage::new();
    let intro = adw::PreferencesGroup::builder()
        .title("Where Were the Files?")
        .description("Stop using the disk now. Anything written to it can overwrite what you want back. Salvor only reads from it.")
        .build();
    prefs.add(&intro);

    let other = adw::PreferencesGroup::builder().title("Files").build();
    let image = row("Disk Image…", "Search a raw copy of a disk (.img, .dd, .raw, .iso)", "media-optical-symbolic");
    image.connect_activated(glib::clone!(
        #[strong]
        ui,
        move |_| {
            let u = ui.clone();
            gtk::FileDialog::builder().title("Open Disk Image").build().open(Some(&ui.window), gio::Cancellable::NONE, move |r| {
                if let Some(p) = r.ok().and_then(|f| f.path()) {
                    u.open_source(p, None);
                }
            });
        }
    ));
    let session = row("Saved Session…", "Continue with the results of an earlier scan (.salvor)", "document-open-recent-symbolic");
    session.connect_activated(glib::clone!(
        #[strong]
        ui,
        move |_| {
            let u = ui.clone();
            gtk::FileDialog::builder().title("Open Session").build().open(Some(&ui.window), gio::Cancellable::NONE, move |r| {
                if let Some(p) = r.ok().and_then(|f| f.path()) {
                    u.open_session(p);
                }
            });
        }
    ));
    other.add(&image);
    other.add(&session);

    // Rebuilt whenever a disk is plugged in or removed.
    let shown: RefCell<Option<Vec<Device>>> = RefCell::default();
    let groups: RefCell<Vec<adw::PreferencesGroup>> = RefCell::default();
    let refresh = glib::clone!(
        #[weak]
        ui,
        #[weak]
        prefs,
        #[weak]
        other,
        #[upgrade_or]
        glib::ControlFlow::Break,
        move || {
            let devs: Vec<Device> =
                device::list().into_iter().filter(|d| d.fs != "squashfs" && !d.model.ends_with(".snap")).collect();
            if shown.borrow().as_ref() == Some(&devs) {
                return glib::ControlFlow::Continue;
            }
            groups.take().iter().for_each(|g| prefs.remove(g));
            prefs.remove(&other);
            let mut new = Vec::new();
            for d in &devs {
                new.push(disk_group(&ui, d));
            }
            if devs.is_empty() {
                new.push(adw::PreferencesGroup::builder().title("No Disks Found").description("Connect a disk or memory card, or open a disk image.").build());
            }
            new.iter().for_each(|g| prefs.add(g));
            prefs.add(&other);
            groups.replace(new);
            shown.replace(Some(devs));
            glib::ControlFlow::Continue
        }
    );
    prefs.add(&other);
    refresh();
    glib::timeout_add_seconds_local(3, refresh);

    view.set_content(Some(&prefs));
    adw::NavigationPage::builder().title("Salvor").tag("home").child(&view).build()
}

fn row(title: &str, subtitle: &str, icon: &str) -> adw::ActionRow {
    let r = adw::ActionRow::builder()
        .title(glib::markup_escape_text(title))
        .subtitle(glib::markup_escape_text(subtitle))
        .activatable(true)
        .build();
    r.add_prefix(&gtk::Image::from_icon_name(icon));
    r
}

fn disk_group(ui: &Rc<Ui>, d: &Device) -> adw::PreferencesGroup {
    let title = if d.model.is_empty() { d.path.display().to_string() } else { d.model.clone() };
    let g = adw::PreferencesGroup::builder().title(glib::markup_escape_text(&title)).build();
    let icon = if d.path.to_string_lossy().contains("mmcblk") {
        "media-flash-symbolic"
    } else if d.removable {
        "drive-removable-media-symbolic"
    } else if d.rotational {
        "drive-harddisk-symbolic"
    } else {
        "drive-harddisk-solidstate-symbolic"
    };
    let add = |dev: &Device, title: &str| {
        let mut sub = vec![dev.path.display().to_string(), human_size(dev.size)];
        if !dev.fs.is_empty() {
            sub.push(dev.fs.clone());
        }
        if let Some(m) = &dev.mount {
            sub.push(format!("in use at {}", m.display()));
        }
        let r = row(title, &sub.join(" · "), icon);
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Create a disk image. Recommended for failing disks.")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        copy.connect_clicked(glib::clone!(
            #[strong]
            ui,
            #[strong(rename_to = path)]
            dev.path,
            move |_| create_image(&ui, &path)
        ));
        r.add_suffix(&copy);
        r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        r.connect_activated(glib::clone!(
            #[strong]
            ui,
            #[strong]
            dev,
            move |_| ui.open_source(dev.path.clone(), Some(dev.clone()))
        ));
        g.add(&r);
    };
    for (i, p) in d.partitions.iter().enumerate() {
        let name = if p.label.is_empty() { format!("Partition {}", i + 1) } else { p.label.clone() };
        add(p, &name);
    }
    add(d, if d.partitions.is_empty() { "Disk" } else { "Entire Disk, Including Lost Partitions" });
    g
}

fn create_image(ui: &Rc<Ui>, path: &Path) {
    let name = format!("{}.img", path.file_name().unwrap_or_default().to_string_lossy());
    let (u, path) = (ui.clone(), path.to_path_buf());
    let dialog = gtk::FileDialog::builder().title("Save Disk Image").initial_name(name).build();
    dialog.save(Some(&ui.window), gio::Cancellable::NONE, move |r| {
        let Some(out) = r.ok().and_then(|f| f.path()) else { return };
        let progress = ProgressDialog::new(&u, "Creating Disk Image");
        let (tx, rx) = async_channel::bounded(4);
        let ctrl = progress.ctrl.clone();
        let target = out.clone();
        let job = gio::spawn_blocking(move || -> anyhow::Result<_> {
            let src = crate::media::open(&path)?;
            salvor_core::image::create(&src, &target, &ctrl, &mut |d, t, b| {
                let _ = tx.try_send((d, t, b));
            })
        });
        glib::spawn_future_local(async move {
            while let Ok((done, total, bad)) = rx.recv().await {
                progress.bar.set_fraction(done as f64 / total.max(1) as f64);
                let mut t = format!("{} of {}", human_size(done), human_size(total));
                if bad > 0 {
                    t += &format!(" · {} unreadable", human_size(bad));
                }
                progress.label.set_label(&t);
            }
            let r = job.await;
            progress.close().await;
            match r {
                Ok(Ok(r)) if r.finished => {
                    let mut msg = format!("Saved to {}.", out.display());
                    if !r.bad.is_empty() {
                        msg += &format!("\n\n{} could not be read and was filled with zeros.", human_size(r.bad.total()));
                    }
                    let d = adw::AlertDialog::new(Some("Disk Image Created"), Some(&msg));
                    d.add_responses(&[("close", "_Close"), ("scan", "_Search the Image")]);
                    d.set_response_appearance("scan", adw::ResponseAppearance::Suggested);
                    d.set_close_response("close");
                    let v = u.clone();
                    d.connect_response(Some("scan"), move |_, _| v.open_source(out.clone(), None));
                    d.present(Some(&u.window));
                }
                Ok(Ok(_)) => u.toast("Stopped. The image is incomplete."),
                Ok(Err(e)) => u.error("Cannot Create the Image", &e),
                Err(_) => u.error("Cannot Create the Image", &anyhow::anyhow!("internal error")),
            }
        });
    });
}
