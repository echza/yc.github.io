//! GTK4 kullanıcı arayüzü.

use crate::config::Settings;
use crate::model::{FileReport, Severity, Summary};
use crate::scanner::ScanEvent;
use crate::{export, mb, picard, scanner};
use gtk::prelude::*;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering as CmpOrdering;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const APP_ID: &str = "io.github.echza.MusicTagAuditor";

const FILTERS: &[&str] = &[
    "Tüm dosyalar",
    "Sorunlu (uyarı + hata)",
    "Yalnızca hatalar",
    "Picard ile etiketlenmemiş",
    "Bilgi notu olanlar dahil",
    "Temiz dosyalar",
];

const CSS: &str = "
.status-error { color: @error_color; }
.status-warning { color: @warning_color; }
.status-accent { color: @accent_color; }
.status-success { color: @success_color; }
.summary-chip { padding: 2px 8px; border-radius: 9px; font-weight: bold; }
";

struct App {
    window: gtk::ApplicationWindow,
    store: gio::ListStore,
    filter: gtk::CustomFilter,
    sort_model: gtk::SortListModel,
    selection: gtk::MultiSelection,
    settings: RefCell<Settings>,
    folder: RefCell<Option<PathBuf>>,
    cancel: RefCell<Option<Arc<AtomicBool>>>,
    filter_mode: Cell<u32>,
    search: RefCell<String>,
    progress: gtk::ProgressBar,
    status: gtk::Label,
    summary_label: gtk::Label,
    folder_label: gtk::Label,
    detail: gtk::TextBuffer,
    scan_btn: gtk::Button,
    stop_btn: gtk::Button,
    busy: Cell<bool>,
    discovering: Cell<bool>,
    total: Cell<usize>,
    summary: Cell<Summary>,
    column_view: gtk::ColumnView,
}

pub fn run(initial: Option<PathBuf>) -> std::process::ExitCode {
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_startup(|_| {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(CSS);
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
    app.connect_activate(move |app| {
        let a = build(app);
        let start = initial
            .clone()
            .or_else(|| a.settings.borrow().last_folder.clone());
        if let Some(dir) = start.filter(|d| d.is_dir()) {
            a.set_folder(dir);
            if initial.is_some() {
                a.start_scan();
            }
        }
    });
    let code = app.run_with_args::<&str>(&[]);
    code.into()
}

fn report_of(obj: &glib::Object) -> std::cell::Ref<'_, FileReport> {
    obj.downcast_ref::<glib::BoxedAnyObject>()
        .expect("BoxedAnyObject")
        .borrow::<FileReport>()
}

fn opt_cmp(a: &Option<String>, b: &Option<String>) -> CmpOrdering {
    match (a, b) {
        (Some(a), Some(b)) => a.to_lowercase().cmp(&b.to_lowercase()),
        (Some(_), None) => CmpOrdering::Less,
        (None, Some(_)) => CmpOrdering::Greater,
        (None, None) => CmpOrdering::Equal,
    }
}

fn text_column(
    title: &str,
    width: i32,
    expand: bool,
    get: impl Fn(&FileReport) -> String + 'static,
    cmp: impl Fn(&FileReport, &FileReport) -> CmpOrdering + 'static,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        item.downcast_ref::<gtk::ListItem>()
            .unwrap()
            .set_child(Some(&label));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let label = item.child().and_downcast::<gtk::Label>().unwrap();
        if let Some(obj) = item.item() {
            let text = get(&report_of(&obj));
            label.set_tooltip_text((text.chars().count() > 30).then_some(text.as_str()));
            label.set_text(&text);
        }
    });
    let sorter = gtk::CustomSorter::new(move |a, b| cmp(&report_of(a), &report_of(b)).into());
    let col = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    col.set_sorter(Some(&sorter));
    col.set_resizable(true);
    col.set_expand(expand);
    if width > 0 {
        col.set_fixed_width(width);
    }
    col
}

fn status_column() -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.append(&gtk::Image::new());
        b.append(&gtk::Label::new(None));
        item.downcast_ref::<gtk::ListItem>()
            .unwrap()
            .set_child(Some(&b));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let b = item.child().and_downcast::<gtk::Box>().unwrap();
        let img = b.first_child().and_downcast::<gtk::Image>().unwrap();
        let label = b.last_child().and_downcast::<gtk::Label>().unwrap();
        if let Some(obj) = item.item() {
            let r = report_of(&obj);
            let sev = r.severity();
            img.set_icon_name(Some(sev.icon_name()));
            for s in ["error", "warning", "accent", "success"] {
                b.remove_css_class(&format!("status-{s}"));
            }
            b.add_css_class(&format!("status-{}", sev.css_class()));
            let n = r
                .issues
                .iter()
                .filter(|i| i.severity > Severity::Ok)
                .count();
            label.set_text(&if n > 0 {
                format!("{} ({n})", sev.label())
            } else {
                sev.label().to_string()
            });
        }
    });
    let sorter = gtk::CustomSorter::new(|a, b| {
        let (a, b) = (report_of(a), report_of(b));
        b.severity()
            .cmp(&a.severity())
            .then_with(|| b.issues.len().cmp(&a.issues.len()))
            .into()
    });
    let col = gtk::ColumnViewColumn::new(Some("Durum"), Some(factory));
    col.set_sorter(Some(&sorter));
    col.set_resizable(true);
    col.set_fixed_width(110);
    col
}

fn build(app: &gtk::Application) -> Rc<App> {
    let settings = Settings::load();

    // --- Model zinciri: ListStore → Filter → Sort → MultiSelection -------
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let filter_mode = Rc::new(Cell::new(1u32));
    let search = Rc::new(RefCell::new(String::new()));
    let filter = {
        let filter_mode = filter_mode.clone();
        let search = search.clone();
        gtk::CustomFilter::new(move |obj| {
            let r = report_of(obj);
            let sev = r.severity();
            let ok = match filter_mode.get() {
                0 => true,
                1 => sev >= Severity::Warning,
                2 => sev == Severity::Error,
                3 => !r.is_picard_tagged(),
                4 => sev >= Severity::Info,
                5 => sev == Severity::Ok,
                _ => true,
            };
            if !ok {
                return false;
            }
            let q = search.borrow();
            if q.is_empty() {
                return true;
            }
            let has = |s: &str| s.to_lowercase().contains(q.as_str());
            has(&r.display_path)
                || r.title.as_deref().is_some_and(has)
                || r.artist.as_deref().is_some_and(has)
                || r.album.as_deref().is_some_and(has)
                || r.issues.iter().any(|i| has(&i.message) || has(i.code))
        })
    };
    let filter_model = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
    filter_model.set_incremental(true);

    // --- Sütunlar -----------------------------------------------------------
    let column_view = gtk::ColumnView::new(None::<gtk::MultiSelection>);
    column_view.set_show_row_separators(true);
    column_view.set_reorderable(true);
    let status_col = status_column();
    column_view.append_column(&status_col);
    column_view.append_column(&text_column(
        "Dosya",
        340,
        false,
        |r| r.display_path.clone(),
        |a, b| a.display_path.cmp(&b.display_path),
    ));
    column_view.append_column(&text_column(
        "Format",
        90,
        false,
        |r| r.format.clone(),
        |a, b| a.format.cmp(&b.format),
    ));
    column_view.append_column(&text_column(
        "Etiketler",
        130,
        false,
        |r| r.tag_types.join(", "),
        |a, b| a.tag_types.cmp(&b.tag_types),
    ));
    column_view.append_column(&text_column(
        "Picard",
        60,
        false,
        |r| if r.is_picard_tagged() { "✔" } else { "✘" }.into(),
        |a, b| a.is_picard_tagged().cmp(&b.is_picard_tagged()),
    ));
    column_view.append_column(&text_column(
        "Başlık",
        180,
        false,
        |r| r.title.clone().unwrap_or_default(),
        |a, b| opt_cmp(&a.title, &b.title),
    ));
    column_view.append_column(&text_column(
        "Sanatçı",
        150,
        false,
        |r| r.artist.clone().unwrap_or_default(),
        |a, b| opt_cmp(&a.artist, &b.artist),
    ));
    column_view.append_column(&text_column(
        "Albüm",
        170,
        false,
        |r| r.album.clone().unwrap_or_default(),
        |a, b| {
            opt_cmp(&a.album, &b.album)
                .then(a.disc.cmp(&b.disc))
                .then(a.track.cmp(&b.track))
        },
    ));
    column_view.append_column(&text_column(
        "#",
        50,
        false,
        |r| r.track.map(|t| t.to_string()).unwrap_or_default(),
        |a, b| a.track.cmp(&b.track),
    ));
    column_view.append_column(&text_column(
        "Bulgular",
        0,
        true,
        |r| r.issues_summary(),
        |a, b| a.issues_summary().cmp(&b.issues_summary()),
    ));

    let sort_model = gtk::SortListModel::new(Some(filter_model.clone()), column_view.sorter());
    sort_model.set_incremental(true);
    let selection = gtk::MultiSelection::new(Some(sort_model.clone()));
    column_view.set_model(Some(&selection));
    column_view.sort_by_column(Some(&status_col), gtk::SortType::Ascending);

    // --- Başlık çubuğu --------------------------------------------------------
    let header = gtk::HeaderBar::new();
    let open_btn = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text("Müzik kütüphanesi klasörünü seç (Ctrl+O)")
        .build();
    let scan_btn = gtk::Button::builder()
        .label("Tara")
        .tooltip_text("Kütüphaneyi tara (F5)")
        .css_classes(["suggested-action"])
        .build();
    let stop_btn = gtk::Button::builder()
        .label("Durdur")
        .css_classes(["destructive-action"])
        .visible(false)
        .build();
    header.pack_start(&open_btn);
    header.pack_start(&scan_btn);
    header.pack_start(&stop_btn);

    let menu_btn = gtk::MenuButton::builder()
        .icon_name("emblem-system-symbolic")
        .tooltip_text("Denetim ayarları")
        .build();
    let picard_btn = gtk::Button::builder()
        .label("Picard'da aç")
        .tooltip_text(
            "Seçili dosyaları MusicBrainz Picard'a gönder (Ctrl+P, ya da satıra çift tıkla)",
        )
        .build();
    let online_btn = gtk::Button::builder()
        .icon_name("network-transmit-receive-symbolic")
        .tooltip_text("Seçili dosyaları MusicBrainz'de çevrimiçi doğrula (saniyede 1 dosya)")
        .build();
    let export_btn = gtk::Button::builder()
        .icon_name("document-save-symbolic")
        .tooltip_text(
            "Görünen listeyi dışa aktar: .csv, .json ya da .m3u/.txt yol listesi (Ctrl+S)",
        )
        .build();
    let reveal_btn = gtk::Button::builder()
        .icon_name("folder-symbolic")
        .tooltip_text("Seçili dosyanın klasörünü dosya yöneticisinde göster")
        .build();
    header.pack_end(&menu_btn);
    header.pack_end(&export_btn);
    header.pack_end(&online_btn);
    header.pack_end(&reveal_btn);
    header.pack_end(&picard_btn);

    // --- Araç satırı -------------------------------------------------------
    let folder_label = gtk::Label::builder()
        .label("Klasör seçilmedi")
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .hexpand(true)
        .css_classes(["dim-label"])
        .build();
    let dropdown = gtk::DropDown::from_strings(FILTERS);
    dropdown.set_selected(filter_mode.get());
    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text("Dosya, sanatçı, albüm, bulgu ara…")
        .width_chars(32)
        .build();
    let toolbar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(8)
        .margin_end(8)
        .margin_top(6)
        .margin_bottom(6)
        .build();
    toolbar.append(&folder_label);
    toolbar.append(&dropdown);
    toolbar.append(&search_entry);

    // --- Ayrıntı paneli ----------------------------------------------------
    let detail_view = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(10)
        .right_margin(10)
        .top_margin(8)
        .bottom_margin(8)
        .build();
    let detail = detail_view.buffer();
    detail.create_tag(Some("h"), &[("weight", &700), ("scale", &1.15)]);
    detail.create_tag(Some("b"), &[("weight", &700)]);
    detail.create_tag(Some("err"), &[("foreground", &"#e01b24"), ("weight", &700)]);
    detail.create_tag(
        Some("warn"),
        &[("foreground", &"#c88800"), ("weight", &700)],
    );
    detail.create_tag(Some("info"), &[("foreground", &"#3584e4")]);
    detail.create_tag(Some("ok"), &[("foreground", &"#2ec27e")]);
    detail.create_tag(Some("mono"), &[("family", &"monospace")]);
    detail.create_tag(Some("dim"), &[("foreground", &"#888888")]);

    let list_scroll = gtk::ScrolledWindow::builder()
        .child(&column_view)
        .vexpand(true)
        .build();
    let detail_scroll = gtk::ScrolledWindow::builder()
        .child(&detail_view)
        .min_content_height(120)
        .build();
    let paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Vertical)
        .start_child(&list_scroll)
        .end_child(&detail_scroll)
        .resize_end_child(false)
        .shrink_end_child(false)
        .position(480)
        .vexpand(true)
        .build();

    // --- Durum çubuğu -------------------------------------------------------
    let progress = gtk::ProgressBar::builder()
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    let status = gtk::Label::builder()
        .label("Hazır")
        .xalign(0.0)
        .width_chars(36)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    let summary_label = gtk::Label::builder().use_markup(true).build();
    let statusbar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .margin_start(8)
        .margin_end(8)
        .margin_top(4)
        .margin_bottom(4)
        .build();
    statusbar.append(&status);
    statusbar.append(&progress);
    statusbar.append(&summary_label);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    vbox.append(&toolbar);
    vbox.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    vbox.append(&paned);
    vbox.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    vbox.append(&statusbar);

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Müzik Etiket Denetçisi")
        .default_width(1400)
        .default_height(860)
        .titlebar(&header)
        .child(&vbox)
        .build();

    let a = Rc::new(App {
        window,
        store,
        filter,
        sort_model,
        selection,
        settings: RefCell::new(settings),
        folder: RefCell::new(None),
        cancel: RefCell::new(None),
        filter_mode: Cell::new(filter_mode.get()),
        search: RefCell::new(String::new()),
        progress,
        status,
        summary_label,
        folder_label,
        detail,
        scan_btn,
        stop_btn,
        busy: Cell::new(false),
        discovering: Cell::new(false),
        total: Cell::new(0),
        summary: Cell::new(Summary::default()),
        column_view: column_view.clone(),
    });

    menu_btn.set_popover(Some(&settings_popover(&a)));

    // --- Sinyaller ---------------------------------------------------------
    {
        let a2 = a.clone();
        let filter_mode = filter_mode.clone();
        dropdown.connect_selected_notify(move |d| {
            filter_mode.set(d.selected());
            a2.filter_mode.set(d.selected());
            a2.filter.changed(gtk::FilterChange::Different);
        });
    }
    {
        let a2 = a.clone();
        search_entry.connect_search_changed(move |e| {
            let q = e.text().trim().to_lowercase();
            *search.borrow_mut() = q.clone();
            *a2.search.borrow_mut() = q;
            a2.filter.changed(gtk::FilterChange::Different);
        });
    }
    {
        let a2 = a.clone();
        a.selection
            .connect_selection_changed(move |_, _, _| a2.show_details());
    }
    {
        let a2 = a.clone();
        column_view.connect_activate(move |_, pos| {
            if let Some(obj) = a2.sort_model.item(pos) {
                let path = report_of(&obj).path.clone();
                a2.open_in_picard(vec![path]);
            }
        });
    }

    let add_action = |name: &str, accels: &[&str], f: Box<dyn Fn()>| {
        let act = gio::SimpleAction::new(name, None);
        act.connect_activate(move |_, _| f());
        a.window.add_action(&act);
        app.set_accels_for_action(&format!("win.{name}"), accels);
    };
    {
        let a2 = a.clone();
        add_action("open", &["<Ctrl>o"], Box::new(move || a2.choose_folder()));
        let a2 = a.clone();
        add_action(
            "scan",
            &["F5", "<Ctrl>r"],
            Box::new(move || a2.start_scan()),
        );
        let a2 = a.clone();
        add_action(
            "picard",
            &["<Ctrl>p"],
            Box::new(move || {
                let paths = a2.selected_paths();
                a2.open_in_picard(paths)
            }),
        );
        let a2 = a.clone();
        add_action("export", &["<Ctrl>s"], Box::new(move || a2.export()));
        let a2 = a.clone();
        add_action("stop", &["Escape"], Box::new(move || a2.stop()));
    }
    open_btn.set_action_name(Some("win.open"));
    a.scan_btn.set_action_name(Some("win.scan"));
    picard_btn.set_action_name(Some("win.picard"));
    export_btn.set_action_name(Some("win.export"));
    {
        let a2 = a.clone();
        a.stop_btn.connect_clicked(move |_| a2.stop());
        let a2 = a.clone();
        online_btn.connect_clicked(move |_| a2.verify_online());
        let a2 = a.clone();
        reveal_btn.connect_clicked(move |_| a2.reveal_selected());
    }
    {
        let a2 = a.clone();
        a.window.connect_close_request(move |_| {
            a2.stop();
            glib::Propagation::Proceed
        });
    }

    {
        let a2 = a.clone();
        a.sort_model
            .connect_items_changed(move |_, _, _, _| a2.update_summary());
    }
    a.show_welcome();
    a.update_summary();
    a.window.present();
    a
}

fn settings_popover(a: &Rc<App>) -> gtk::Popover {
    let b = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_start(10)
        .margin_end(10)
        .margin_top(10)
        .margin_bottom(10)
        .build();
    b.append(
        &gtk::Label::builder()
            .label("<b>Denetimler</b>")
            .use_markup(true)
            .xalign(0.0)
            .build(),
    );

    type Getter = fn(&mut Settings) -> &mut bool;
    let toggles: &[(&str, Getter)] = &[
        ("Sanatçı / albüm sanatçısı MBID'leri zorunlu", |s| {
            &mut s.require_artist_ids
        }),
        ("Release Group ID zorunlu", |s| {
            &mut s.require_release_group_id
        }),
        ("Release Track ID zorunlu", |s| &mut s.require_track_id),
        (
            "Gömülü kapak resmi zorunlu (taramayı yavaşlatır)",
            |s| &mut s.require_cover_art,
        ),
        ("AcoustID zorunlu", |s| &mut s.require_acoustid),
        ("MP3'lerde ID3v2.4 bekle (v2.3'ü bildir)", |s| {
            &mut s.prefer_id3v24
        }),
        ("Albüm / klasör tutarlılık denetimleri", |s| {
            &mut s.album_checks
        }),
        ("Sembolik bağlantıları izle", |s| &mut s.follow_symlinks),
        ("Gizli klasörleri atla", |s| &mut s.skip_hidden),
    ];
    for (label, get) in toggles {
        let get = *get;
        let cb = gtk::CheckButton::with_label(label);
        cb.set_active(*get(&mut a.settings.borrow_mut()));
        let a2 = a.clone();
        cb.connect_toggled(move |cb| {
            let mut s = a2.settings.borrow_mut();
            *get(&mut s) = cb.is_active();
            s.save();
        });
        b.append(&cb);
    }

    b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    b.append(
        &gtk::Label::builder()
            .label("<b>Picard komutu</b>")
            .use_markup(true)
            .xalign(0.0)
            .build(),
    );
    let entry = gtk::Entry::builder()
        .text(a.settings.borrow().picard_command.as_str())
        .placeholder_text("picard  veya  flatpak run org.musicbrainz.Picard")
        .build();
    {
        let a2 = a.clone();
        entry.connect_changed(move |e| {
            let mut s = a2.settings.borrow_mut();
            s.picard_command = e.text().to_string();
            s.save();
        });
    }
    b.append(&entry);
    b.append(
        &gtk::Label::builder()
            .label("Değişiklikler bir sonraki taramada uygulanır.")
            .css_classes(["dim-label"])
            .xalign(0.0)
            .build(),
    );
    gtk::Popover::builder().child(&b).build()
}

impl App {
    fn set_folder(&self, dir: PathBuf) {
        self.folder_label.set_text(&dir.to_string_lossy());
        self.folder_label
            .set_tooltip_text(Some(&dir.to_string_lossy()));
        {
            let mut s = self.settings.borrow_mut();
            s.last_folder = Some(dir.clone());
            s.save();
        }
        *self.folder.borrow_mut() = Some(dir);
    }

    fn choose_folder(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Müzik kütüphanesi klasörünü seç")
            .modal(true)
            .build();
        if let Some(dir) = self.folder.borrow().as_ref() {
            dialog.set_initial_folder(Some(&gio::File::for_path(dir)));
        }
        let a = self.clone();
        dialog.select_folder(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Ok(file) = res
                && let Some(path) = file.path()
            {
                a.set_folder(path);
                a.start_scan();
            }
        });
    }

    fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        self.scan_btn.set_visible(!busy);
        self.stop_btn.set_visible(busy);
    }

    fn stop(&self) {
        if let Some(c) = self.cancel.borrow().as_ref() {
            c.store(true, Ordering::Relaxed);
            self.status.set_text("Durduruluyor…");
        }
    }

    fn start_scan(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let Some(root) = self.folder.borrow().clone() else {
            self.choose_folder();
            return;
        };
        self.store.remove_all();
        self.detail.set_text("");
        self.total.set(0);
        self.summary.set(Summary::default());
        self.set_busy(true);
        self.discovering.set(true);
        self.status.set_text("Müzik dosyaları aranıyor…");
        self.progress.set_fraction(0.0);

        let cancel = Arc::new(AtomicBool::new(false));
        *self.cancel.borrow_mut() = Some(cancel.clone());
        let settings = self.settings.borrow().clone();
        let (tx, rx) = async_channel::unbounded::<ScanEvent>();
        std::thread::spawn(move || {
            scanner::scan(root, settings, cancel, move |ev| {
                let _ = tx.send_blocking(ev);
            });
        });

        // Dosya araması sürerken ilerleme çubuğunu titret.
        {
            let a = self.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(120), move || {
                if a.discovering.get() && a.busy.get() {
                    a.progress.pulse();
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            });
        }

        let a = self.clone();
        glib::spawn_future_local(async move {
            let mut done = 0usize;
            while let Ok(ev) = rx.recv().await {
                match ev {
                    ScanEvent::Discovered(n) => {
                        a.discovering.set(false);
                        a.total.set(n);
                        a.status
                            .set_text(&format!("{n} dosya bulundu, etiketler okunuyor…"));
                        a.progress.set_fraction(0.0);
                    }
                    ScanEvent::Batch(batch) => {
                        done += batch.len();
                        let mut sum = a.summary.get();
                        for r in &batch {
                            sum.add(r);
                        }
                        a.summary.set(sum);
                        let objs: Vec<glib::BoxedAnyObject> =
                            batch.into_iter().map(glib::BoxedAnyObject::new).collect();
                        a.store.extend_from_slice(&objs);
                        let total = a.total.get().max(1);
                        a.progress.set_fraction(done as f64 / total as f64);
                        a.status
                            .set_text(&format!("Okunuyor: {done} / {}", a.total.get()));
                        a.update_summary();
                    }
                    ScanEvent::AlbumIssues(extra) => {
                        a.status.set_text("Albüm tutarlılığı denetleniyor…");
                        for (idx, issues) in extra {
                            if let Some(obj) = a.store.item(idx as u32) {
                                obj.downcast_ref::<glib::BoxedAnyObject>()
                                    .unwrap()
                                    .borrow_mut::<FileReport>()
                                    .issues
                                    .extend(issues);
                            }
                        }
                        let n = a.store.n_items();
                        a.store.items_changed(0, n, n);
                        a.filter.changed(gtk::FilterChange::Different);
                        a.recount();
                    }
                    ScanEvent::Finished { elapsed, cancelled } => {
                        a.discovering.set(false);
                        a.progress.set_fraction(1.0);
                        a.status.set_text(&format!(
                            "{} {} dosya, {:.1} sn",
                            if cancelled {
                                "Durduruldu:"
                            } else {
                                "Tamamlandı:"
                            },
                            done,
                            elapsed.as_secs_f32()
                        ));
                    }
                    ScanEvent::Error(e) => {
                        a.discovering.set(false);
                        a.status.set_text(&e);
                    }
                }
            }
            a.set_busy(false);
            *a.cancel.borrow_mut() = None;
            a.update_summary();
            a.select_first_when_ready();
        });
    }

    /// Artımlı filtre/sıralama bittiğinde en üstteki (en sorunlu) dosyayı seçer.
    fn select_first_when_ready(self: &Rc<Self>) {
        let a = self.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            if a.sort_model.pending() > 0 {
                return glib::ControlFlow::Continue;
            }
            if a.sort_model.n_items() == 0 {
                a.detail.set_text("Bu filtreye uyan dosya yok.");
            } else if a.selection.selection().is_empty() {
                a.column_view.scroll_to(
                    0,
                    None,
                    gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS,
                    None,
                );
            }
            glib::ControlFlow::Break
        });
    }

    /// Özeti tüm listeden yeniden hesaplar (bulgular değiştiğinde).
    fn recount(&self) {
        let mut s = Summary::default();
        for i in 0..self.store.n_items() {
            if let Some(o) = self.store.item(i) {
                s.add(&report_of(&o));
            }
        }
        self.summary.set(s);
        self.update_summary();
    }

    fn update_summary(&self) {
        let s = self.summary.get();
        let shown = self.sort_model.n_items();
        self.summary_label.set_markup(&format!(
            "<b>{}</b> dosya · Picard: <b>{}</b> · \
             <span foreground='#2ec27e'>Temiz {}</span> · \
             <span foreground='#3584e4'>Bilgi {}</span> · \
             <span foreground='#c88800'>Uyarı {}</span> · \
             <span foreground='#e01b24'>Hata {}</span> · Gösterilen {}",
            s.total, s.picard_tagged, s.ok, s.info, s.warning, s.error, shown
        ));
    }

    fn selected_objects(&self) -> Vec<glib::Object> {
        let bs = self.selection.selection();
        let mut out = Vec::with_capacity(bs.size() as usize);
        if let Some((mut iter, first)) = gtk::BitsetIter::init_first(&bs) {
            let mut pos = Some(first);
            while let Some(p) = pos {
                if let Some(o) = self.sort_model.item(p) {
                    out.push(o);
                }
                pos = iter.next();
            }
        }
        out
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_objects()
            .iter()
            .map(|o| report_of(o).path.clone())
            .collect()
    }

    fn open_in_picard(&self, paths: Vec<PathBuf>) {
        let cmd = self.settings.borrow().picard_command.clone();
        match picard::open_in_picard(&cmd, &paths) {
            Ok(msg) => self.status.set_text(&msg),
            Err(e) => self.error_dialog("Picard açılamadı", &e),
        }
    }

    fn reveal_selected(&self) {
        let Some(obj) = self.selected_objects().into_iter().next() else {
            return;
        };
        let path = report_of(&obj).path.clone();
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
        launcher.open_containing_folder(Some(&self.window), gio::Cancellable::NONE, |_| {});
    }

    fn error_dialog(&self, title: &str, detail: &str) {
        gtk::AlertDialog::builder()
            .message(title)
            .detail(detail)
            .modal(true)
            .build()
            .show(Some(&self.window));
    }

    fn export(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Raporu dışa aktar (.csv, .json, .m3u veya .txt)")
            .initial_name("etiket-raporu.csv")
            .modal(true)
            .build();
        let a = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Ok(file) = res else { return };
            let Some(path) = file.path() else { return };
            let objs: Vec<glib::Object> = (0..a.sort_model.n_items())
                .filter_map(|i| a.sort_model.item(i))
                .collect();
            let refs: Vec<std::cell::Ref<FileReport>> = objs.iter().map(report_of).collect();
            let reports: Vec<&FileReport> = refs.iter().map(|r| &**r).collect();
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let res = match ext.as_str() {
                "m3u" | "m3u8" | "txt" => export::write_path_list(&path, &reports),
                _ => export::write_auto(&path, &reports),
            };
            match res {
                Ok(()) => a.status.set_text(&format!(
                    "{} dosya dışa aktarıldı: {}",
                    reports.len(),
                    path.display()
                )),
                Err(e) => a.error_dialog("Dışa aktarılamadı", &e),
            }
        });
    }

    fn verify_online(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let objs: Vec<glib::Object> = self
            .selected_objects()
            .into_iter()
            .filter(|o| report_of(o).is_picard_tagged())
            .collect();
        if objs.is_empty() {
            self.error_dialog(
                "Doğrulanacak dosya yok",
                "Listeden Picard ile etiketlenmiş (✔) bir veya daha fazla dosya seçin. \
                 Ctrl+A ile görünen tüm dosyaları seçebilirsiniz.",
            );
            return;
        }
        let jobs: Vec<(usize, FileReport)> = objs
            .iter()
            .enumerate()
            .map(|(i, o)| (i, report_of(o).clone()))
            .collect();
        let n = jobs.len();
        let cancel = Arc::new(AtomicBool::new(false));
        *self.cancel.borrow_mut() = Some(cancel.clone());
        self.set_busy(true);
        self.progress.set_fraction(0.0);
        self.status
            .set_text(&format!("{n} dosya çevrimiçi doğrulanıyor (~{n} sn)…"));

        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let mut v = mb::Verifier::new();
            for (i, r) in jobs {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let issues = v.verify(&r);
                if tx.send_blocking((i, issues)).is_err() {
                    break;
                }
            }
        });

        let a = self.clone();
        glib::spawn_future_local(async move {
            let mut done = 0;
            let mut problems = 0;
            while let Ok((i, issues)) = rx.recv().await {
                done += 1;
                let obj = &objs[i];
                {
                    let boxed = obj.downcast_ref::<glib::BoxedAnyObject>().unwrap();
                    let mut r = boxed.borrow_mut::<FileReport>();
                    r.issues.retain(|x| !x.code.starts_with("online."));
                    if issues.iter().any(|x| x.severity >= Severity::Warning) {
                        problems += 1;
                    }
                    r.issues.extend(issues);
                }
                if let Some(pos) = a.store.find(obj) {
                    a.store.items_changed(pos, 1, 1);
                }
                a.progress.set_fraction(done as f64 / n as f64);
                a.status.set_text(&format!(
                    "Çevrimiçi doğrulama: {done}/{n} · sorunlu {problems}"
                ));
            }
            a.status.set_text(&format!(
                "Çevrimiçi doğrulama bitti: {done}/{n} dosya, {problems} sorunlu"
            ));
            a.set_busy(false);
            *a.cancel.borrow_mut() = None;
            a.recount();
            a.show_details();
        });
    }

    fn show_welcome(&self) {
        let b = &self.detail;
        b.set_text("");
        let mut it = b.end_iter();
        b.insert_with_tags_by_name(&mut it, "Müzik Etiket Denetçisi\n", &["h"]);
        b.insert(
            &mut it,
            "Bir müzik klasörü seçin (Ctrl+O) ve taramayı başlatın (F5). Her dosya için \
             etiket kapsayıcısı (ID3v2, Vorbis Comment, MP4, APEv2…), temel alanlar ve \
             MusicBrainz Picard'ın yazdığı kimlikler (Recording/Release/Artist ID) denetlenir; \
             aynı klasördeki parçaların tutarlılığı da kontrol edilir.\n\n\
             Sorunlu dosyaları seçip “Picard'da aç” ile doğrudan Picard'a gönderebilirsiniz.",
        );
    }

    fn show_details(&self) {
        let objs = self.selected_objects();
        let Some(obj) = objs.first() else {
            if self.store.n_items() == 0 {
                self.show_welcome();
            } else {
                self.detail.set_text("");
            }
            return;
        };
        let r = report_of(obj);
        let b = &self.detail;
        b.set_text("");
        let mut it = b.end_iter();
        b.insert_with_tags_by_name(&mut it, &format!("{}\n", r.display_path), &["h"]);
        b.insert_with_tags_by_name(&mut it, &format!("{}\n", r.path.display()), &["dim"]);
        if objs.len() > 1 {
            b.insert_with_tags_by_name(
                &mut it,
                &format!("({} dosya seçili — ilki gösteriliyor)\n", objs.len()),
                &["dim"],
            );
        }
        let mut info = vec![format!("Format: {}", r.format)];
        if !r.tag_types.is_empty() {
            info.push(format!("Etiketler: {}", r.tag_types.join(", ")));
        }
        if let Some(d) = r.duration_secs {
            info.push(format!("Süre: {}:{:02}", d / 60, d % 60));
        }
        if let Some(br) = r.bitrate_kbps {
            info.push(format!("{br} kbps"));
        }
        if let Some(c) = r.has_cover {
            info.push(format!("Kapak: {}", if c { "var" } else { "yok" }));
        }
        info.push(format!(
            "Picard: {}",
            if r.is_picard_tagged() {
                "etiketli ✔"
            } else {
                "etiketsiz ✘"
            }
        ));
        b.insert(&mut it, &format!("{}\n\n", info.join(" · ")));

        b.insert_with_tags_by_name(&mut it, "Bulgular\n", &["b"]);
        if r.issues.is_empty() {
            b.insert_with_tags_by_name(&mut it, "  ✔ Sorun bulunmadı\n", &["ok"]);
        }
        let mut issues: Vec<_> = r.issues.iter().collect();
        issues.sort_by(|x, y| y.severity.cmp(&x.severity));
        for i in issues {
            let (tag, sym) = match i.severity {
                Severity::Error => ("err", "✘"),
                Severity::Warning => ("warn", "⚠"),
                Severity::Info => ("info", "ℹ"),
                Severity::Ok => ("ok", "✔"),
            };
            b.insert_with_tags_by_name(
                &mut it,
                &format!("  {sym} {} ", i.severity.label()),
                &[tag],
            );
            b.insert(&mut it, &i.message);
            b.insert_with_tags_by_name(&mut it, &format!("  [{}]\n", i.code), &["dim"]);
        }

        b.insert_with_tags_by_name(&mut it, "\nMusicBrainz kimlikleri\n", &["b"]);
        let mb = &r.mb;
        let line = |k: &str, v: String| format!("  {k:<22} {v}\n");
        let o = |v: &Option<String>| v.clone().unwrap_or_else(|| "—".into());
        let l = |v: &Vec<String>| {
            if v.is_empty() {
                "—".into()
            } else {
                v.join(", ")
            }
        };
        for s in [
            line("Recording ID", o(&mb.recording_id)),
            line("Release ID", o(&mb.release_id)),
            line("Release Group ID", o(&mb.release_group_id)),
            line("Release Track ID", o(&mb.track_id)),
            line("Artist ID", l(&mb.artist_ids)),
            line("Album Artist ID", l(&mb.album_artist_ids)),
            line("AcoustID", o(&r.acoustid)),
        ] {
            b.insert_with_tags_by_name(&mut it, &s, &["mono"]);
        }

        if !r.fields.is_empty() {
            b.insert_with_tags_by_name(&mut it, "\nTüm etiket alanları\n", &["b"]);
            for (k, v) in &r.fields {
                b.insert_with_tags_by_name(&mut it, &format!("  {k}: "), &["dim"]);
                b.insert(&mut it, &format!("{v}\n"));
            }
        }
    }
}
