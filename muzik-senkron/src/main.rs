//! Müzik Senkron — Linux bilgisayardan Android telefona (CX Dosya Yöneticisi FTP) müzik gönderici.

mod playlist;
mod store;
mod sync;
mod track;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use store::{Config, History};
use sync::{ScanMsg, SyncMsg};
use track::{Status, Track};

const APP_ID: &str = "io.github.muziksenkron";

fn main() -> glib::ExitCode {
    let app = gtk::Application::builder().application_id(APP_ID).build();
    // Komut satırından verilen dosya/klasör/playlist'ler açılışta listeye eklenir
    let initial: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    app.connect_activate(move |app| build_ui(app, initial.clone()));
    app.run_with_args::<&str>(&[])
}

struct Ui {
    window: gtk::ApplicationWindow,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    host: gtk::Entry,
    port: gtk::SpinButton,
    user: gtk::Entry,
    password: gtk::PasswordEntry,
    anonymous: gtk::CheckButton,
    base_dir: gtk::Entry,
    overwrite: gtk::CheckButton,
    summary: gtk::Label,
    progress: gtk::ProgressBar,
    log: gtk::TextBuffer,
    log_view: gtk::TextView,
    stack: gtk::Stack,
    sync_btn: gtk::Button,
    stop_btn: gtk::Button,
    edit_btns: Vec<gtk::Widget>,
    // durum
    known_paths: RefCell<HashSet<PathBuf>>,
    known_keys: RefCell<HashSet<String>>,
    next_id: Arc<AtomicU64>,
    cancel: RefCell<Option<Arc<AtomicBool>>>,
    busy: Cell<bool>,
}

type App = Rc<Ui>;

fn label_column(title: &'static str, expand: bool, get: fn(&Track) -> String) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let l = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
        item.set_child(Some(&l));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let obj = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let t = obj.borrow::<Track>();
        let l = item.child().and_downcast::<gtk::Label>().unwrap();
        let text = get(&t);
        l.set_tooltip_text(Some(&text));
        l.set_text(&text);
        for c in ["success", "warning", "error"] {
            l.remove_css_class(c);
        }
        if title == "Durum" {
            match t.status {
                Status::Sent => l.add_css_class("success"),
                Status::Skipped(_) => l.add_css_class("warning"),
                Status::Error(_) => l.add_css_class("error"),
                _ => {}
            }
        }
    });
    let col = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    col.set_expand(expand);
    col.set_resizable(true);
    col
}

fn build_ui(app: &gtk::Application, initial: Vec<PathBuf>) {
    let cfg = Config::load();

    // --- bağlantı ayarları
    let host = gtk::Entry::builder().text(&cfg.host).placeholder_text("192.168.1.35").hexpand(true).build();
    let port = gtk::SpinButton::with_range(1.0, 65535.0, 1.0);
    port.set_value(cfg.port as f64);
    let user = gtk::Entry::builder().text(&cfg.user).placeholder_text("kullanıcı").build();
    let password = gtk::PasswordEntry::builder().text(&cfg.password).show_peek_icon(true).build();
    let anonymous = gtk::CheckButton::with_label("Anonim giriş");
    anonymous.set_active(cfg.anonymous);
    let base_dir = gtk::Entry::builder().text(&cfg.base_dir).hexpand(true).build();
    base_dir.set_tooltip_text(Some(
        "CX'te FTP kökü dahili depolamadır (/sdcard). \"/Music\" → /sdcard/Music/Sanatçı/Albüm/…",
    ));
    let overwrite = gtk::CheckButton::with_label("Telefonda olanların üzerine yaz (tekrar gönder)");
    overwrite.set_active(cfg.overwrite);
    let test_btn = gtk::Button::with_label("Bağlantıyı Test Et");

    {
        let (u, p) = (user.clone(), password.clone());
        let sync_sens = move |a: &gtk::CheckButton| {
            u.set_sensitive(!a.is_active());
            p.set_sensitive(!a.is_active());
        };
        sync_sens(&anonymous);
        anonymous.connect_toggled(sync_sens);
    }

    let grid = gtk::Grid::builder().row_spacing(6).column_spacing(8).margin_start(10).margin_end(10)
        .margin_top(8).margin_bottom(8).build();
    let lbl = |s: &str| gtk::Label::builder().label(s).xalign(1.0).build();
    grid.attach(&lbl("Telefon IP:"), 0, 0, 1, 1);
    grid.attach(&host, 1, 0, 1, 1);
    grid.attach(&lbl("Port:"), 2, 0, 1, 1);
    grid.attach(&port, 3, 0, 1, 1);
    grid.attach(&anonymous, 4, 0, 1, 1);
    grid.attach(&lbl("Kullanıcı:"), 0, 1, 1, 1);
    grid.attach(&user, 1, 1, 1, 1);
    grid.attach(&lbl("Şifre:"), 2, 1, 1, 1);
    grid.attach(&password, 3, 1, 2, 1);
    grid.attach(&lbl("Hedef klasör:"), 0, 2, 1, 1);
    grid.attach(&base_dir, 1, 2, 1, 1);
    grid.attach(&test_btn, 3, 2, 2, 1);
    grid.attach(&overwrite, 1, 3, 4, 1);
    let hint = gtk::Label::builder()
        .label("Telefonda: CX Dosya Yöneticisi → Ağ → Ağdan Eriş → Başlat. Ekranda görünen ftp://IP:PORT bilgisini girin. \
                Dosyalar <b>Hedef klasör/Sanatçı/Albüm/</b> yapısında saklanır.")
        .use_markup(true).wrap(true).xalign(0.0).css_classes(["dim-label"]).build();
    grid.attach(&hint, 0, 4, 5, 1);
    let conn_frame = gtk::Frame::builder().label("Telefon bağlantısı (CX FTP)").child(&grid)
        .margin_start(8).margin_end(8).margin_top(8).build();

    // --- şarkı listesi
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let selection = gtk::MultiSelection::new(Some(store.clone()));
    let view = gtk::ColumnView::builder().model(&selection).show_column_separators(true)
        .css_classes(["data-table"]).build();
    view.append_column(&label_column("Sanatçı", false, |t| t.artist.clone()));
    view.append_column(&label_column("Albüm", false, |t| t.album.clone()));
    view.append_column(&label_column("Şarkı", true, |t| t.title.clone()));
    view.append_column(&label_column("Telefondaki yol", true, |t| t.rel_path.clone()));
    view.append_column(&label_column("Durum", false, |t| t.status.label()));
    for c in view.columns().iter::<gtk::ColumnViewColumn>().flatten().take(2) {
        c.set_fixed_width(170);
    }
    let scroller = gtk::ScrolledWindow::builder().child(&view).vexpand(true).build();
    let empty = gtk::Label::builder()
        .label("<span size='x-large'>🎵 Şarkıları, klasörleri veya playlist dosyalarını\nburaya sürükleyip bırakın</span>\n\n(M3U, M3U8, PLS, XSPF desteklenir)")
        .use_markup(true).justify(gtk::Justification::Center).vexpand(true).css_classes(["dim-label"]).build();
    let stack = gtk::Stack::new();
    stack.add_named(&empty, Some("empty"));
    stack.add_named(&scroller, Some("list"));
    let list_frame = gtk::Frame::builder().child(&stack).margin_start(8).margin_end(8).vexpand(true).build();

    // --- alt araç çubuğu
    let remove_btn = gtk::Button::with_label("Seçilenleri Kaldır");
    let clear_btn = gtk::Button::with_label("Listeyi Temizle");
    let reset_hist_btn = gtk::Button::with_label("Gönderim Geçmişini Sıfırla");
    let summary = gtk::Label::builder().hexpand(true).xalign(1.0).build();
    let tools = gtk::Box::builder().spacing(6).margin_start(8).margin_end(8).build();
    tools.append(&remove_btn);
    tools.append(&clear_btn);
    tools.append(&reset_hist_btn);
    tools.append(&summary);

    let progress = gtk::ProgressBar::builder().show_text(true).text("Hazır").margin_start(8).margin_end(8).build();
    let log = gtk::TextBuffer::new(None);
    let log_view = gtk::TextView::builder().buffer(&log).editable(false).monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar).build();
    let log_scroll = gtk::ScrolledWindow::builder().child(&log_view).min_content_height(110)
        .margin_start(8).margin_end(8).margin_bottom(8).build();

    // --- başlık çubuğu
    let header = gtk::HeaderBar::new();
    let add_files = gtk::Button::builder().label("Dosya Ekle").icon_name("audio-x-generic-symbolic").build();
    add_files.set_child(Some(&icon_label("list-add-symbolic", "Dosya Ekle")));
    let add_folder = gtk::Button::new();
    add_folder.set_child(Some(&icon_label("folder-music-symbolic", "Klasör Ekle")));
    let add_playlist = gtk::Button::new();
    add_playlist.set_child(Some(&icon_label("view-list-symbolic", "Playlist İçe Aktar")));
    header.pack_start(&add_files);
    header.pack_start(&add_folder);
    header.pack_start(&add_playlist);
    let sync_btn = gtk::Button::builder().css_classes(["suggested-action"]).build();
    sync_btn.set_child(Some(&icon_label("emblem-synchronizing-symbolic", "Telefona Gönder")));
    let stop_btn = gtk::Button::builder().label("Durdur").css_classes(["destructive-action"]).sensitive(false).build();
    header.pack_end(&sync_btn);
    header.pack_end(&stop_btn);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    root.append(&conn_frame);
    root.append(&list_frame);
    root.append(&tools);
    root.append(&progress);
    root.append(&log_scroll);

    let window = gtk::ApplicationWindow::builder().application(app).title("Müzik Senkron")
        .default_width(1050).default_height(760).child(&root).build();
    window.set_titlebar(Some(&header));

    let ui: App = Rc::new(Ui {
        window: window.clone(),
        store,
        selection,
        host,
        port,
        user,
        password,
        anonymous,
        base_dir,
        overwrite,
        summary,
        progress,
        log,
        log_view,
        stack,
        sync_btn: sync_btn.clone(),
        stop_btn: stop_btn.clone(),
        edit_btns: vec![
            add_files.clone().upcast(),
            add_folder.clone().upcast(),
            add_playlist.clone().upcast(),
            remove_btn.clone().upcast(),
            clear_btn.clone().upcast(),
            reset_hist_btn.clone().upcast(),
        ],
        known_paths: RefCell::default(),
        known_keys: RefCell::default(),
        next_id: Arc::new(AtomicU64::new(1)),
        cancel: RefCell::default(),
        busy: Cell::new(false),
    });
    update_summary(&ui);

    // --- sürükle bırak
    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    {
        let ui = ui.clone();
        drop.connect_drop(move |_, value, _, _| {
            if ui.busy.get() {
                return false;
            }
            let Ok(list) = value.get::<gdk::FileList>() else { return false };
            let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
            add_paths(&ui, paths);
            true
        });
    }
    list_frame.add_controller(drop);

    // --- düğmeler
    {
        let ui = ui.clone();
        add_files.connect_clicked(move |_| {
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("Ses dosyaları"));
            for e in track::AUDIO_EXTS {
                filter.add_suffix(e);
            }
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            let dlg = gtk::FileDialog::builder().title("Şarkı seç").filters(&filters).modal(true).build();
            let ui2 = ui.clone();
            dlg.open_multiple(Some(&ui.window), gio::Cancellable::NONE, move |res| {
                if let Ok(model) = res {
                    let paths = model.iter::<gio::File>().flatten().filter_map(|f| f.path()).collect();
                    add_paths(&ui2, paths);
                }
            });
        });
    }
    {
        let ui = ui.clone();
        add_folder.connect_clicked(move |_| {
            let dlg = gtk::FileDialog::builder().title("Müzik klasörü seç").modal(true).build();
            let ui2 = ui.clone();
            dlg.select_multiple_folders(Some(&ui.window), gio::Cancellable::NONE, move |res| {
                if let Ok(model) = res {
                    let paths = model.iter::<gio::File>().flatten().filter_map(|f| f.path()).collect();
                    add_paths(&ui2, paths);
                }
            });
        });
    }
    {
        let ui = ui.clone();
        add_playlist.connect_clicked(move |_| {
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("Playlist (m3u, m3u8, pls, xspf)"));
            for e in playlist::PLAYLIST_EXTS {
                filter.add_suffix(e);
            }
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            let dlg = gtk::FileDialog::builder().title("Playlist içe aktar").filters(&filters).modal(true).build();
            let ui2 = ui.clone();
            dlg.open_multiple(Some(&ui.window), gio::Cancellable::NONE, move |res| {
                if let Ok(model) = res {
                    let paths = model.iter::<gio::File>().flatten().filter_map(|f| f.path()).collect();
                    add_paths(&ui2, paths);
                }
            });
        });
    }
    {
        let ui = ui.clone();
        remove_btn.connect_clicked(move |_| {
            let sel = ui.selection.selection();
            let mut positions: Vec<u32> = (0..sel.size()).map(|i| sel.nth(i as u32)).collect();
            positions.sort_unstable_by(|a, b| b.cmp(a));
            for p in positions {
                if let Some(obj) = ui.store.item(p).and_downcast::<glib::BoxedAnyObject>() {
                    let t = obj.borrow::<Track>();
                    ui.known_paths.borrow_mut().remove(&t.path);
                    ui.known_keys.borrow_mut().remove(&t.dedup_key());
                }
                ui.store.remove(p);
            }
            update_summary(&ui);
        });
    }
    {
        let ui = ui.clone();
        clear_btn.connect_clicked(move |_| {
            ui.store.remove_all();
            ui.known_paths.borrow_mut().clear();
            ui.known_keys.borrow_mut().clear();
            update_summary(&ui);
        });
    }
    {
        let ui = ui.clone();
        reset_hist_btn.connect_clicked(move |_| {
            let dlg = gtk::AlertDialog::builder()
                .message("Gönderim geçmişi silinsin mi?")
                .detail("Geçmiş silinse bile telefonda aynı yolda bulunan şarkılar yine atlanır.")
                .buttons(["Vazgeç", "Sil"]).cancel_button(0).default_button(0).modal(true).build();
            let ui2 = ui.clone();
            dlg.choose(Some(&ui.window), gio::Cancellable::NONE, move |r| {
                if r == Ok(1) {
                    History::clear();
                    append_log(&ui2, "Gönderim geçmişi sıfırlandı.");
                }
            });
        });
    }
    {
        let ui = ui.clone();
        test_btn.connect_clicked(move |btn| {
            let cfg = read_config(&ui);
            cfg.save();
            btn.set_sensitive(false);
            append_log(&ui, &format!("{}:{} test ediliyor…", cfg.host, cfg.port));
            let (tx, rx) = async_channel::bounded(1);
            sync::test_connection(cfg, tx);
            let (ui, btn) = (ui.clone(), btn.clone());
            glib::spawn_future_local(async move {
                if let Ok(r) = rx.recv().await {
                    match r {
                        Ok(m) => append_log(&ui, &format!("✔ {m}")),
                        Err(e) => append_log(&ui, &format!("✖ {e}")),
                    }
                }
                btn.set_sensitive(true);
            });
        });
    }
    {
        let ui = ui.clone();
        stop_btn.connect_clicked(move |b| {
            if let Some(c) = ui.cancel.borrow().as_ref() {
                c.store(true, std::sync::atomic::Ordering::Relaxed);
                b.set_sensitive(false);
                append_log(&ui, "Durduruluyor…");
            }
        });
    }
    {
        let ui = ui.clone();
        sync_btn.connect_clicked(move |_| start_sync(&ui));
    }

    window.present();
    add_paths(&ui, initial);
}

fn icon_label(icon: &str, text: &str) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    b.append(&gtk::Image::from_icon_name(icon));
    b.append(&gtk::Label::new(Some(text)));
    b
}

fn read_config(ui: &Ui) -> Config {
    Config {
        host: ui.host.text().trim().to_string(),
        port: ui.port.value() as u16,
        user: ui.user.text().to_string(),
        password: ui.password.text().to_string(),
        anonymous: ui.anonymous.is_active(),
        base_dir: ui.base_dir.text().trim().to_string(),
        overwrite: ui.overwrite.is_active(),
    }
}

fn append_log(ui: &Ui, msg: &str) {
    let mut end = ui.log.end_iter();
    ui.log.insert(&mut end, &format!("{msg}\n"));
    let mark = ui.log.create_mark(None, &ui.log.end_iter(), false);
    ui.log_view.scroll_mark_onscreen(&mark);
    ui.log.delete_mark(&mark);
}

fn tracks(ui: &Ui) -> Vec<Track> {
    ui.store
        .iter::<glib::BoxedAnyObject>()
        .flatten()
        .map(|o| o.borrow::<Track>().clone())
        .collect()
}

fn update_summary(ui: &Ui) {
    let list = tracks(ui);
    let size: u64 = list.iter().map(|t| t.size).sum();
    let count = |f: fn(&Status) -> bool| list.iter().filter(|t| f(&t.status)).count();
    ui.summary.set_text(&format!(
        "{} şarkı · {:.1} MB · gönderilen {} · atlanan {} · hatalı {}",
        list.len(),
        size as f64 / 1_048_576.0,
        count(|s| matches!(s, Status::Sent)),
        count(|s| matches!(s, Status::Skipped(_))),
        count(|s| matches!(s, Status::Error(_))),
    ));
    ui.stack.set_visible_child_name(if list.is_empty() { "empty" } else { "list" });
    ui.sync_btn.set_sensitive(!list.is_empty() && !ui.busy.get());
}

fn set_busy(ui: &Ui, busy: bool) {
    ui.busy.set(busy);
    for w in &ui.edit_btns {
        w.set_sensitive(!busy);
    }
    ui.stop_btn.set_sensitive(busy);
    update_summary(ui);
}

/// Dosya, klasör ve playlist'leri arka planda tarayıp listeye ekler (listede tekrar oluşmasını engeller).
fn add_paths(ui: &App, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let (tx, rx) = async_channel::bounded(256);
    sync::scan(paths, ui.next_id.clone(), tx);
    ui.progress.pulse();
    ui.progress.set_text(Some("Dosyalar taranıyor…"));
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        let (mut added, mut dup) = (0usize, 0usize);
        let mut batch = Vec::new();
        while let Ok(msg) = rx.recv().await {
            match msg {
                ScanMsg::Track(t) => {
                    let canon = t.path.canonicalize().unwrap_or(t.path.clone());
                    let key = t.dedup_key();
                    if ui.known_paths.borrow().contains(&canon) || ui.known_keys.borrow().contains(&key) {
                        dup += 1;
                        continue;
                    }
                    ui.known_paths.borrow_mut().insert(canon);
                    ui.known_keys.borrow_mut().insert(key);
                    batch.push(glib::BoxedAnyObject::new(Track { path: t.path.clone(), ..t }));
                    added += 1;
                    if batch.len() >= 100 {
                        ui.store.extend_from_slice(&batch);
                        batch.clear();
                        ui.progress.pulse();
                        update_summary(&ui);
                    }
                }
                ScanMsg::Log(l) => append_log(&ui, &l),
                ScanMsg::Done => break,
            }
        }
        ui.store.extend_from_slice(&batch);
        let mut msg = format!("{added} şarkı listeye eklendi");
        if dup > 0 {
            msg += &format!(", {dup} tekrar eden şarkı atlandı");
        }
        append_log(&ui, &msg);
        ui.progress.set_fraction(0.0);
        ui.progress.set_text(Some("Hazır"));
        update_summary(&ui);
    });
}

fn position_of(ui: &Ui, id: u64) -> Option<u32> {
    (0..ui.store.n_items()).find(|&i| {
        ui.store
            .item(i)
            .and_downcast::<glib::BoxedAnyObject>()
            .is_some_and(|o| o.borrow::<Track>().id == id)
    })
}

fn start_sync(ui: &App) {
    let cfg = read_config(ui);
    if cfg.host.is_empty() || cfg.host.ends_with('.') {
        append_log(ui, "Lütfen telefonun IP adresini girin (CX Dosya Yöneticisi'nde görünür).");
        return;
    }
    cfg.save();
    // Daha önce bu oturumda gönderilmiş/atlanmış olanları tekrar deneme
    let todo: Vec<Track> = tracks(ui)
        .into_iter()
        .filter(|t| matches!(t.status, Status::Pending | Status::Error(_) | Status::Uploading(_)))
        .collect();
    if todo.is_empty() {
        append_log(ui, "Gönderilecek yeni şarkı yok (listedekilerin hepsi zaten gönderildi/atlandı).");
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    *ui.cancel.borrow_mut() = Some(cancel.clone());
    set_busy(ui, true);

    let (tx, rx) = async_channel::unbounded();
    sync::sync(cfg, todo, cancel, tx);
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        while let Ok(msg) = rx.recv().await {
            match msg {
                SyncMsg::Status(id, st) => {
                    if let Some(p) = position_of(&ui, id) {
                        let obj = ui.store.item(p).and_downcast::<glib::BoxedAnyObject>().unwrap();
                        obj.borrow_mut::<Track>().status = st;
                        ui.store.items_changed(p, 1, 1);
                    }
                }
                SyncMsg::Overall(f, text) => {
                    ui.progress.set_fraction(f.clamp(0.0, 1.0));
                    ui.progress.set_text(Some(&text));
                }
                SyncMsg::Log(l) => append_log(&ui, &l),
                SyncMsg::Finished { sent, skipped, failed } => {
                    append_log(
                        &ui,
                        &format!("Bitti: {sent} gönderildi, {skipped} atlandı (zaten telefonda), {failed} hatalı."),
                    );
                    break;
                }
            }
        }
        *ui.cancel.borrow_mut() = None;
        set_busy(&ui, false);
    });
}
