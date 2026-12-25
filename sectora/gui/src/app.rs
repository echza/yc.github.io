//! Shared state and small widget helpers.
use crate::backend::{Backend, Msg};
use crate::args;
use adw::prelude::*;
use gtk::glib;
use sectora_core::util::human;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

pub struct App {
    pub win: adw::ApplicationWindow,
    pub be: Rc<Backend>,
    pub toast: adw::ToastOverlay,
    pub tasks: gtk::ListBox,
    pub tasks_box: gtk::Revealer,
    pub passwords: RefCell<HashMap<String, String>>,
    pub vaults: RefCell<Vec<String>>,
    pub refresh: RefCell<Vec<Box<dyn Fn()>>>,
}
pub type Ui = Rc<App>;

fn state_file() -> PathBuf {
    glib::user_config_dir().join("sectora/gui.json")
}
pub fn load_vaults() -> Vec<String> {
    std::fs::read(state_file()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map_or(vec![], |v| {
        v["vaults"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect()
    })
}

pub fn label(t: &str, class: &str) -> gtk::Label {
    let l = gtk::Label::builder().label(t).xalign(0.0).wrap(true).build();
    if !class.is_empty() {
        l.add_css_class(class);
    }
    l
}
pub fn row(title: &str, sub: &str) -> adw::ActionRow {
    adw::ActionRow::builder().title(title).subtitle(sub).use_markup(false).build()
}
pub fn button(text: &str, class: &str) -> gtk::Button {
    let b = gtk::Button::builder().label(text).valign(gtk::Align::Center).build();
    if !class.is_empty() {
        b.add_css_class(class);
    }
    b
}
pub fn icon_button(icon: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::builder().icon_name(icon).tooltip_text(tip).valign(gtk::Align::Center).build();
    b.add_css_class("flat");
    b.update_property(&[gtk::accessible::Property::Label(tip)]);
    b
}
pub fn group(title: &str, desc: &str) -> adw::PreferencesGroup {
    adw::PreferencesGroup::builder().title(title).description(desc).build()
}
pub fn combo(title: &str, items: &[&str]) -> adw::ComboRow {
    adw::ComboRow::builder().title(title).model(&gtk::StringList::new(items)).build()
}
pub fn entry(title: &str, text: &str) -> adw::EntryRow {
    adw::EntryRow::builder().title(title).text(text).use_markup(false).build()
}
pub fn switch(title: &str, sub: &str, on: bool) -> adw::SwitchRow {
    adw::SwitchRow::builder().title(title).subtitle(sub).active(on).build()
}
pub fn spin(title: &str, sub: &str, v: f64, max: f64) -> adw::SpinRow {
    let r = adw::SpinRow::with_range(0.0, max, 1.0);
    r.set_title(title);
    r.set_subtitle(sub);
    r.set_value(v);
    r
}
pub fn clear(g: &gtk::Box) {
    while let Some(c) = g.first_child() {
        g.remove(&c);
    }
}
pub fn when(v: &Value) -> String {
    v.as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&chrono::Local).format("%e %b %Y, %H:%M").to_string().trim().to_string())
        .unwrap_or_default()
}
pub fn size(v: &Value) -> String {
    human(v.as_u64().unwrap_or(0))
}
pub fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}
/// Page scaffold: title and description above a clamped column.
pub fn page(title: &str, desc: &str) -> (gtk::ScrolledWindow, gtk::Box) {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 18);
    b.append(&label(title, "title-1"));
    if !desc.is_empty() {
        b.append(&label(desc, "dim-label"));
    }
    let inner = gtk::Box::new(gtk::Orientation::Vertical, 24);
    b.append(&inner);
    b.set_margin_top(24);
    b.set_margin_bottom(36);
    b.set_margin_start(18);
    b.set_margin_end(18);
    let c = adw::Clamp::builder().maximum_size(820).child(&b).build();
    (gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&c).build(), inner)
}
pub fn empty(icon: &str, title: &str, desc: &str) -> adw::StatusPage {
    let p = adw::StatusPage::builder().icon_name(icon).title(title).description(desc).build();
    p.add_css_class("compact");
    p
}

impl App {
    pub fn say(&self, t: &str) {
        self.toast.add_toast(adw::Toast::builder().title(t).use_markup(false).timeout(5).build());
    }
    pub fn error(&self, title: &str, text: &str) {
        let d = adw::AlertDialog::new(Some(title), Some(text));
        d.add_response("ok", "Close");
        d.present(Some(&self.win));
    }
    pub async fn confirm(&self, title: &str, text: &str, verb: &str, destructive: bool) -> bool {
        let d = adw::AlertDialog::new(Some(title), Some(text));
        d.add_responses(&[("no", "Cancel"), ("yes", verb)]);
        d.set_response_appearance("yes", if destructive { adw::ResponseAppearance::Destructive } else { adw::ResponseAppearance::Suggested });
        d.set_close_response("no");
        d.choose_future(Some(&self.win)).await == "yes"
    }
    /// For overwriting whole drives: the user has to type the device name.
    pub async fn confirm_erase(&self, device: &str, title: &str) -> bool {
        let d = adw::AlertDialog::new(
            Some("Overwrite this drive?"),
            Some(&format!("Everything on {title} will be lost. Type {device} to confirm.")),
        );
        let e = entry("Device name", "");
        let l = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        l.append(&e);
        d.set_extra_child(Some(&l));
        d.add_responses(&[("no", "Cancel"), ("yes", "Overwrite")]);
        d.set_response_appearance("yes", adw::ResponseAppearance::Destructive);
        d.set_response_enabled("yes", false);
        d.set_close_response("no");
        let (d2, dev) = (d.clone(), device.to_string());
        e.connect_changed(move |e| d2.set_response_enabled("yes", e.text() == dev));
        d.choose_future(Some(&self.win)).await == "yes"
    }
    pub async fn ask_password(&self, title: &str, text: &str, repeat: bool) -> Option<String> {
        let d = adw::AlertDialog::new(Some(title), Some(text));
        let l = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let a = adw::PasswordEntryRow::builder().title("Password").activates_default(true).build();
        let b = adw::PasswordEntryRow::builder().title("Repeat password").activates_default(true).build();
        l.append(&a);
        if repeat {
            l.append(&b);
        }
        d.set_extra_child(Some(&l));
        d.add_responses(&[("no", "Cancel"), ("yes", "Continue")]);
        d.set_default_response(Some("yes"));
        d.set_response_appearance("yes", adw::ResponseAppearance::Suggested);
        d.set_response_enabled("yes", false);
        d.set_close_response("no");
        let check = {
            let (a, b, d) = (a.clone(), b.clone(), d.clone());
            move || d.set_response_enabled("yes", !a.text().is_empty() && (!repeat || a.text() == b.text()))
        };
        let c2 = check.clone();
        a.connect_changed(move |_| check());
        b.connect_changed(move |_| c2());
        let r = d.choose_future(Some(&self.win));
        a.grab_focus();
        (r.await == "yes").then(|| a.text().to_string())
    }
    pub async fn pick_folder(&self, title: &str) -> Option<String> {
        let f = gtk::FileDialog::builder().title(title).modal(true).build().select_folder_future(Some(&self.win)).await.ok()?;
        Some(f.path()?.display().to_string())
    }
    pub async fn pick_save(&self, title: &str, name: &str) -> Option<String> {
        let f = gtk::FileDialog::builder().title(title).initial_name(name).modal(true).build().save_future(Some(&self.win)).await.ok()?;
        Some(f.path()?.display().to_string())
    }

    pub fn remember_vault(&self, v: &str) {
        let mut l = self.vaults.borrow_mut();
        l.retain(|x| x != v);
        l.insert(0, v.into());
        drop(l);
        self.store_vaults();
    }
    pub fn forget_vault(&self, v: &str) {
        self.vaults.borrow_mut().retain(|x| x != v);
        self.passwords.borrow_mut().remove(v);
        self.store_vaults();
    }
    fn store_vaults(&self) {
        let f = state_file();
        let _ = std::fs::create_dir_all(f.parent().unwrap());
        let _ = std::fs::write(f, json!({ "vaults": *self.vaults.borrow() }).to_string());
    }
    /// Runs a quick command on a vault, asking for its password when needed.
    pub async fn vault_call(&self, vault: &str, a: Vec<String>) -> Option<Result<Value, String>> {
        let mut hint = String::new();
        loop {
            let pw = self.passwords.borrow().get(vault).cloned();
            match self.be.call(&a, pw.as_deref()).await {
                Err(e) if e.contains("password") => {
                    if e.contains("wrong") {
                        hint = "That password is not correct. ".into();
                    }
                    self.passwords.borrow_mut().remove(vault);
                    let p = self.ask_password("Unlock vault", &format!("{hint}Enter the password of {vault}."), false).await?;
                    self.passwords.borrow_mut().insert(vault.into(), p);
                }
                r => return Some(r),
            }
        }
    }
    pub fn password(&self, vault: &str) -> Option<String> {
        self.passwords.borrow().get(vault).cloned()
    }

    pub fn refresh_all(&self) {
        for f in self.refresh.borrow().iter() {
            f()
        }
    }

    /// Runs a long operation with a progress row at the bottom of the window.
    pub async fn task(self: &Rc<Self>, title: &str, a: Vec<String>, pw: Option<String>, on_log: impl Fn(&str)) -> Result<Value, String> {
        let r = adw::ActionRow::builder().title(title).subtitle("Starting…").use_markup(false).subtitle_lines(2).build();
        let bar = gtk::ProgressBar::builder().valign(gtk::Align::Center).width_request(180).build();
        bar.update_property(&[gtk::accessible::Property::Label("Progress")]);
        let pause = icon_button("media-playback-pause-symbolic", "Pause");
        let stop = icon_button("process-stop-symbolic", "Cancel");
        r.add_suffix(&bar);
        r.add_suffix(&pause);
        r.add_suffix(&stop);
        self.tasks.append(&r);
        self.tasks_box.set_reveal_child(true);
        let (id, rx) = self.be.start(&a, pw.as_deref());
        let be = self.be.clone();
        let held = std::cell::Cell::new(false);
        pause.connect_clicked(move |b| {
            held.set(!held.get());
            be.control(id, if held.get() { "pause" } else { "resume" });
            b.set_icon_name(if held.get() { "media-playback-start-symbolic" } else { "media-playback-pause-symbolic" });
            b.set_tooltip_text(Some(if held.get() { "Resume" } else { "Pause" }));
        });
        let be = self.be.clone();
        let r2 = r.clone();
        stop.connect_clicked(move |b| {
            be.control(id, "cancel");
            b.set_sensitive(false);
            r2.set_subtitle("Stopping…");
        });
        let mut out = Err("the helper is not running".to_string());
        let mut warnings: Vec<String> = Vec::new();
        while let Ok(m) = rx.recv().await {
            let Msg::Event(e) = m else { break };
            match e["type"].as_str() {
                Some("progress") => {
                    let (done, total) = (e["done"].as_u64().unwrap_or(0), e["total"].as_u64().unwrap_or(0));
                    if total > 0 {
                        bar.set_fraction((done as f64 / total as f64).min(1.0));
                        let eta = e["eta"].as_u64().unwrap_or(0);
                        r.set_subtitle(&format!(
                            "{} – {} of {}, {}/s, {} left", s(&e["phase"]), human(done.min(total)), human(total), human(e["rate"].as_u64().unwrap_or(0)),
                            if eta >= 60 { format!("{} min", eta.div_ceil(60)) } else { format!("{eta} s") }
                        ));
                    } else {
                        bar.pulse();
                        r.set_subtitle(&format!("{}…", s(&e["phase"])));
                    }
                }
                Some("log") => {
                    let t = s(&e["text"]);
                    on_log(&t);
                    if e["level"] == "warning" {
                        warnings.push(t.clone());
                    }
                    r.set_subtitle(&t);
                }
                Some("result") => out = Ok(e["data"].clone()),
                Some("error") => out = Err(s(&e["text"])),
                _ => {}
            }
        }
        self.tasks.remove(&r);
        if self.tasks.first_child().is_none() {
            self.tasks_box.set_reveal_child(false);
        }
        match &out {
            Ok(_) if warnings.is_empty() => self.say(&format!("{title}: finished")),
            Ok(_) => {
                warnings.truncate(12);
                self.error(&format!("{title}: finished with notes"), &warnings.join("\n\n"));
            }
            Err(e) if e == "Cancelled" => self.say(&format!("{title}: cancelled")),
            Err(e) => self.error(&format!("{title}: failed"), e),
        }
        self.refresh_all();
        out
    }
    pub async fn disks(&self) -> Vec<Value> {
        match self.be.call(&args!["disks"], None).await {
            Ok(Value::Array(v)) => v,
            Ok(_) => vec![],
            Err(e) => {
                self.error("Drives cannot be listed", &e);
                vec![]
            }
        }
    }
}

pub fn disk_title(d: &Value) -> String {
    let m = s(&d["model"]);
    let m = m.trim();
    format!("{} – {} ({})", if m.is_empty() { "Disk" } else { m }, size(&d["size"]), s(&d["path"]))
}
/// A drop-down of drives; the chosen path is read from the returned list.
pub fn disk_combo(title: &str, disks: &[Value]) -> adw::ComboRow {
    let t: Vec<String> = disks.iter().map(disk_title).collect();
    let c = combo(title, &t.iter().map(|x| x.as_str()).collect::<Vec<_>>());
    c.set_use_subtitle(true);
    c
}
pub const FITS: [(&str, &str); 3] =
    [("Keep partition sizes", "keep"), ("Extend the last partition", "last"), ("Scale all partitions", "proportional")];
pub fn fit_combo() -> adw::ComboRow {
    let c = combo("Extra space on the target", &FITS.map(|f| f.0));
    c.set_subtitle("A smaller target is handled automatically by shrinking");
    c
}

/// Runs an async block on the main loop.
pub fn go(f: impl std::future::Future<Output = ()> + 'static) {
    glib::spawn_future_local(f);
}
/// A dialog with a preferences page and one action button.
pub fn form(title: &str, action: &str, class: &str) -> (adw::Dialog, adw::PreferencesPage, gtk::Button) {
    let d = adw::Dialog::builder().title(title).content_width(600).content_height(640).build();
    let h = adw::HeaderBar::builder().show_end_title_buttons(false).show_start_title_buttons(false).build();
    let no = gtk::Button::with_label("Cancel");
    let d2 = d.clone();
    no.connect_clicked(move |_| {
        d2.close();
    });
    let ok = gtk::Button::with_label(action);
    ok.add_css_class(class);
    h.pack_start(&no);
    h.pack_end(&ok);
    let p = adw::PreferencesPage::new();
    let t = adw::ToolbarView::new();
    t.add_top_bar(&h);
    t.set_content(Some(&p));
    d.set_child(Some(&t));
    (d, p, ok)
}
/// An entry row with a folder button.
pub fn folder_entry(ui: &Ui, title: &str, text: &str) -> adw::EntryRow {
    let e = entry(title, text);
    let b = icon_button("folder-open-symbolic", "Choose folder");
    e.add_suffix(&b);
    let (ui, e2) = (ui.clone(), e.clone());
    b.connect_clicked(move |_| {
        let (ui, e) = (ui.clone(), e2.clone());
        go(async move {
            if let Some(p) = ui.pick_folder("Choose folder").await {
                e.set_text(&p);
            }
        });
    });
    e
}
