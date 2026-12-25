//! Side panel showing what would be recovered.

use crate::item::FileItem;
use crate::ui::Ui;
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use salvor_core::model::{Category, Chance, FoundFile, SPARSE};
use salvor_core::recover::{recover, RecoverOptions};
use salvor_core::i18n::tr;
use salvor_core::source::{Data, FileData, Source};
use salvor_core::trf;
use salvor_core::util::{format_time, human_size};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

pub struct Preview {
    pub widget: gtk::Box,
    stack: gtk::Stack,
    picture: gtk::Picture,
    text: gtk::Label,
    status: gtk::Label,
    details: gtk::ListBox,
    open: gtk::Button,
    current: Rc<std::cell::RefCell<Option<FileItem>>>,
    /// Discards results of loads that were overtaken by a newer selection.
    turn: Rc<Cell<u64>>,
    src: Arc<Source>,
}

enum Content {
    Image(gdk::Texture),
    Text(String),
    Note(&'static str),
}

const MAX_IMAGE: u64 = 64 << 20;

pub fn chance_class(c: Chance) -> &'static str {
    match c {
        Chance::High => "high",
        Chance::Medium => "medium",
        Chance::Low => "low",
        Chance::Lost => "lost",
    }
}

fn hex_dump(b: &[u8]) -> String {
    let mut s = String::new();
    for (i, l) in b.chunks(8).enumerate() {
        let hex: Vec<String> = l.iter().map(|x| format!("{x:02x}")).collect();
        let txt: String = l.iter().map(|&x| if (0x20..0x7f).contains(&x) { x as char } else { '·' }).collect();
        s += &format!("{:04x}  {:<23}  {txt}\n", i * 8, hex.join(" "));
    }
    s
}

fn load(src: &Source, f: &FoundFile) -> Content {
    let d = FileData::new(src, f);
    if f.category == Category::Picture && d.len() <= MAX_IMAGE {
        let mut b = vec![0; d.len() as usize];
        let n = d.read_at(0, &mut b);
        b.truncate(n);
        if let Ok(t) = gdk::Texture::from_bytes(&glib::Bytes::from_owned(b)) {
            return Content::Image(t);
        }
    }
    let mut b = vec![0; 16384.min(d.len()) as usize];
    let n = d.read_at(0, &mut b);
    b.truncate(n);
    if b.is_empty() {
        return Content::Note(tr("No content"));
    }
    if b.iter().all(|&x| x == 0) {
        return Content::Note(tr("Blank"));
    }
    let printable = b.iter().all(|&x| x >= 32 || matches!(x, b'\t' | b'\n' | b'\r' | 0x0c));
    if printable {
        let t = String::from_utf8_lossy(&b);
        return Content::Text(t.chars().take(6000).collect());
    }
    Content::Text(hex_dump(&b[..b.len().min(512)]))
}

impl Preview {
    pub fn new(ui: &Rc<Ui>, src: Arc<Source>) -> Rc<Preview> {
        let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Contain).can_shrink(true).build();
        let text = gtk::Label::builder()
            .xalign(0.0)
            .yalign(0.0)
            .selectable(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .css_classes(["monospace", "preview-text"])
            .build();
        let status = gtk::Label::builder().label(tr("Select a file to preview it")).wrap(true).css_classes(["dim-label"]).build();
        let stack = gtk::Stack::builder().css_classes(["preview-frame"]).height_request(280).overflow(gtk::Overflow::Hidden).build();
        stack.add_named(&status, Some("status"));
        stack.add_named(&picture, Some("picture"));
        stack.add_named(&gtk::ScrolledWindow::builder().child(&text).build(), Some("text"));
        let details = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let open = gtk::Button::builder().label(tr("Open a Copy")).tooltip_text(tr("Opens a temporary copy in memory with its usual application")).build();
        let inner = gtk::Box::new(gtk::Orientation::Vertical, 12);
        for f in [gtk::Widget::set_margin_top, gtk::Widget::set_margin_bottom, gtk::Widget::set_margin_start, gtk::Widget::set_margin_end] {
            f(inner.upcast_ref(), 12);
        }
        inner.append(&stack);
        inner.append(&open);
        inner.append(&details);
        let scroll = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&inner).build();
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&scroll);
        let p = Rc::new(Preview {
            widget,
            stack,
            picture,
            text,
            status,
            details,
            open,
            current: Rc::default(),
            turn: Rc::default(),
            src,
        });
        p.open.connect_clicked(glib::clone!(
            #[strong]
            ui,
            #[weak]
            p,
            move |_| p.open_copy(&ui)
        ));
        p.show(None);
        p
    }

    pub fn show(&self, item: Option<FileItem>) {
        if self.current.borrow().as_ref() == item.as_ref() && item.is_some() {
            return;
        }
        self.turn.set(self.turn.get() + 1);
        self.details.remove_all();
        self.details.set_visible(item.is_some());
        self.open.set_visible(item.is_some());
        self.stack.set_visible_child_name("status");
        self.status.set_label(tr("Select a file to preview it"));
        self.current.replace(item.clone());
        let Some(item) = item else { return };
        let f = item.file();
        self.status.set_label(tr("Loading…"));
        let add = |title: &str, value: &str| {
            let r = adw::ActionRow::builder()
                .title(title)
                .subtitle(glib::markup_escape_text(value))
                .subtitle_selectable(true)
                .css_classes(["property"])
                .build();
            self.details.append(&r);
        };
        add(tr("Name"), &f.name);
        add(&trf!("Recovery Chance: {}", tr(f.chance.label())), tr(&f.note));
        add(tr("Folder"), if f.dir.is_empty() { "/" } else { &f.dir });
        add(tr("Size"), &if f.size < 1024 { human_size(f.size) } else { trf!("{} ({} bytes)", human_size(f.size), f.size) });
        if let Some(t) = f.modified {
            add(tr("Modified"), &format_time(t));
        }
        add(tr("Found As"), tr(f.origin.label()));
        let parts = f.extents.iter().filter(|e| e.offset != SPARSE).count();
        if let Some(o) = f.first_offset() {
            add(tr("Location"), &if parts == 1 { trf!("Sector {}", o / 512) } else { trf!("Sector {}, {} fragments", o / 512, parts) });
        }

        let (src, file, turn) = (self.src.clone(), f.clone(), self.turn.get());
        let (now, stack, picture, text, status) =
            (self.turn.clone(), self.stack.clone(), self.picture.clone(), self.text.clone(), self.status.clone());
        glib::spawn_future_local(async move {
            let c = gio::spawn_blocking(move || load(&src, &file)).await;
            if now.get() != turn {
                return;
            }
            match c {
                Ok(Content::Image(t)) => {
                    picture.set_paintable(Some(&t));
                    stack.set_visible_child_name("picture");
                }
                Ok(Content::Text(t)) => {
                    text.set_label(&t.replace('\0', "·"));
                    stack.set_visible_child_name("text");
                }
                Ok(Content::Note(n)) => status.set_label(n),
                Err(_) => status.set_label(tr("No preview")),
            }
        });
    }

    /// The copy goes to the RAM-backed runtime folder, never to a disk.
    fn open_copy(&self, ui: &Rc<Ui>) {
        let Some(item) = self.current.borrow().clone() else { return };
        // Programs carved from a damaged disk must not be started by a click.
        if matches!(item.file().ext.as_str(), "exe" | "elf" | "sh" | "desktop" | "jar" | "appimage" | "run" | "py" | "com" | "bat") {
            ui.toast(tr("Programs are not opened from here. Recover the file instead."));
            return;
        }
        let dir = glib::user_runtime_dir().join("salvor-preview");
        let (src, file) = (self.src.clone(), item.file().clone());
        let work = move || {
            let mut o = RecoverOptions::default();
            o.layout = salvor_core::recover::Layout::ByType;
            let dir = dir.join(file.id.to_string());
            let _ = std::fs::remove_dir_all(&dir);
            let r = recover(&src, &[&file], &dir, &o, &Default::default(), &mut |_, _| {})?;
            let sub = dir.join(file.category.label());
            anyhow::ensure!(r.recovered == 1, "{}", tr("the file could not be read"));
            let folder = std::fs::read_dir(sub)?.next().ok_or_else(|| anyhow::anyhow!("no output"))??.path();
            Ok(std::fs::read_dir(folder)?.next().ok_or_else(|| anyhow::anyhow!("no output"))??.path())
        };
        ui.busy(tr("Copying…"), work, tr("Cannot Open the File"), |ui, path| {
            let u = ui.clone();
            gtk::FileLauncher::new(Some(&gio::File::for_path(path))).launch(Some(&ui.window), gio::Cancellable::NONE, move |r| {
                if let Err(e) = r {
                    u.toast(e.message());
                }
            });
        });
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(glib::user_runtime_dir().join("salvor-preview"));
    }
}
