//! Rust + GTK4 ile çok çekirdekli, toplu video dönüştürücü.
//! Dönüşüm işlemi için sistemdeki `ffmpeg` / `ffprobe` kullanılır.

mod ffmpeg;
mod worker;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use ffmpeg::{Settings, FORMATS, QUALITIES, SPEEDS};
use worker::{Event, Job, PoolHandle};

const APP_ID: &str = "io.github.yc.VideoConverter";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemState {
    Pending,
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

struct Item {
    id: u64,
    path: PathBuf,
    state: ItemState,
    fraction: f64,
    row: gtk::ListBoxRow,
    progress: gtk::ProgressBar,
    status: gtk::Label,
    remove_btn: gtk::Button,
}

struct App {
    window: gtk::ApplicationWindow,
    list: gtk::ListBox,
    format_dd: gtk::DropDown,
    quality_dd: gtk::DropDown,
    speed_dd: gtk::DropDown,
    jobs_spin: gtk::SpinButton,
    threads_spin: gtk::SpinButton,
    cpu_label: gtk::Label,
    outdir_label: gtk::Label,
    outdir_btn: gtk::Button,
    outdir_reset: gtk::Button,
    add_btn: gtk::Button,
    clear_btn: gtk::Button,
    start_btn: gtk::Button,
    stop_btn: gtk::Button,
    total_progress: gtk::ProgressBar,
    summary: gtk::Label,

    cores: usize,
    ffmpeg_ok: bool,
    items: RefCell<Vec<Item>>,
    next_id: Cell<u64>,
    out_dir: RefCell<Option<PathBuf>>,
    pool: RefCell<Option<PoolHandle>>,
    batch: RefCell<Vec<u64>>,
}

fn main() -> glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    app.connect_activate(|app| {
        build_ui(app);
    });
    // Komut satırından verilen dosyalarla açılış: `video-converter a.mkv b.avi`
    app.connect_open(|app, files, _| {
        let ui = build_ui(app);
        ui.add_files(files.iter().filter_map(|f| f.path()));
    });
    app.run()
}

fn labeled(text: &str) -> gtk::Label {
    gtk::Label::builder().label(text).xalign(0.0).build()
}

fn build_ui(app: &gtk::Application) -> Rc<App> {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Video Dönüştürücü")
        .default_width(900)
        .default_height(620)
        .build();

    // --- Başlık çubuğu ---
    let header = gtk::HeaderBar::new();
    let add_btn = gtk::Button::builder()
        .label("Dosya Ekle")
        .tooltip_text("Dönüştürülecek video/ses dosyalarını seç")
        .build();
    add_btn.add_css_class("suggested-action");
    let clear_btn = gtk::Button::builder()
        .icon_name("edit-clear-all-symbolic")
        .tooltip_text("Listeyi temizle")
        .build();
    header.pack_start(&add_btn);
    header.pack_start(&clear_btn);
    window.set_titlebar(Some(&header));

    // --- Ayarlar ---
    let format_labels: Vec<&str> = FORMATS.iter().map(|f| f.label).collect();
    let format_dd = gtk::DropDown::from_strings(&format_labels);
    let quality_dd = gtk::DropDown::from_strings(QUALITIES);
    quality_dd.set_selected(1);
    let speed_dd = gtk::DropDown::from_strings(SPEEDS);
    speed_dd.set_selected(1);

    // Varsayılan: çekirdeklerin yarısı kadar paralel iş, kalan çekirdekler iş başına bölünür.
    let default_jobs = (cores / 2).max(1);
    let jobs_spin = gtk::SpinButton::with_range(1.0, cores.max(1) as f64 * 2.0, 1.0);
    jobs_spin.set_value(default_jobs as f64);
    jobs_spin.set_tooltip_text(Some("Aynı anda dönüştürülecek dosya sayısı"));
    let threads_spin = gtk::SpinButton::with_range(0.0, cores as f64 * 2.0, 1.0);
    threads_spin.set_value((cores / default_jobs).max(1) as f64);
    threads_spin.set_tooltip_text(Some("Her ffmpeg sürecinin kullanacağı iş parçacığı (0 = otomatik)"));
    let cpu_label = gtk::Label::builder().xalign(0.0).build();
    cpu_label.add_css_class("dim-label");

    let outdir_label = gtk::Label::builder()
        .label("Kaynak dosyanın klasörü")
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    let outdir_btn = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text("Çıktı klasörünü seç")
        .build();
    let outdir_reset = gtk::Button::builder()
        .icon_name("edit-undo-symbolic")
        .tooltip_text("Kaynak klasörüne geri dön")
        .sensitive(false)
        .build();
    let outdir_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    outdir_box.append(&outdir_label);
    outdir_box.append(&outdir_btn);
    outdir_box.append(&outdir_reset);

    let grid = gtk::Grid::builder()
        .row_spacing(8)
        .column_spacing(12)
        .margin_top(12)
        .margin_bottom(6)
        .margin_start(12)
        .margin_end(12)
        .build();
    grid.attach(&labeled("Çıktı biçimi"), 0, 0, 1, 1);
    grid.attach(&format_dd, 1, 0, 1, 1);
    grid.attach(&labeled("Kalite"), 2, 0, 1, 1);
    grid.attach(&quality_dd, 3, 0, 1, 1);
    grid.attach(&labeled("Kodlama hızı"), 4, 0, 1, 1);
    grid.attach(&speed_dd, 5, 0, 1, 1);
    grid.attach(&labeled("Paralel dosya"), 0, 1, 1, 1);
    grid.attach(&jobs_spin, 1, 1, 1, 1);
    grid.attach(&labeled("İş parçacığı / dosya"), 2, 1, 1, 1);
    grid.attach(&threads_spin, 3, 1, 1, 1);
    grid.attach(&cpu_label, 4, 1, 2, 1);
    grid.attach(&labeled("Çıktı klasörü"), 0, 2, 1, 1);
    grid.attach(&outdir_box, 1, 2, 5, 1);
    format_dd.set_hexpand(true);

    // --- Dosya listesi ---
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("boxed-list");
    let placeholder = gtk::Label::builder()
        .label("Dosyaları buraya sürükleyip bırakın\nveya “Dosya Ekle” düğmesine tıklayın")
        .justify(gtk::Justification::Center)
        .margin_top(48)
        .margin_bottom(48)
        .build();
    placeholder.add_css_class("dim-label");
    list.set_placeholder(Some(&placeholder));
    let scroller = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .margin_start(12)
        .margin_end(12)
        .build();
    scroller.add_css_class("frame");

    // --- Alt çubuk ---
    let total_progress = gtk::ProgressBar::builder().hexpand(true).valign(gtk::Align::Center).build();
    let summary = gtk::Label::builder().xalign(0.0).build();
    let start_btn = gtk::Button::with_label("Dönüştür");
    start_btn.add_css_class("suggested-action");
    let stop_btn = gtk::Button::with_label("Durdur");
    stop_btn.add_css_class("destructive-action");
    stop_btn.set_sensitive(false);

    let bottom = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .margin_top(10)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    let progress_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    progress_box.set_hexpand(true);
    progress_box.append(&summary);
    progress_box.append(&total_progress);
    bottom.append(&progress_box);
    bottom.append(&stop_btn);
    bottom.append(&start_btn);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&grid);
    root.append(&scroller);
    root.append(&bottom);
    window.set_child(Some(&root));

    let ffmpeg_ok = ffmpeg::tools_available();

    let ui = Rc::new(App {
        window,
        list,
        format_dd,
        quality_dd,
        speed_dd,
        jobs_spin,
        threads_spin,
        cpu_label,
        outdir_label,
        outdir_btn,
        outdir_reset,
        add_btn,
        clear_btn,
        start_btn,
        stop_btn,
        total_progress,
        summary,
        cores,
        ffmpeg_ok,
        items: RefCell::new(Vec::new()),
        next_id: Cell::new(1),
        out_dir: RefCell::new(None),
        pool: RefCell::new(None),
        batch: RefCell::new(Vec::new()),
    });

    ui.connect_signals();
    ui.update_cpu_label();
    ui.refresh_controls();
    if !ffmpeg_ok {
        ui.summary.set_markup(
            "<b>ffmpeg/ffprobe bulunamadı.</b> Lütfen ffmpeg kurun (ör. <tt>sudo apt install ffmpeg</tt>).",
        );
    }
    ui.window.present();
    ui
}

impl App {
    fn connect_signals(self: &Rc<Self>) {
        let ui = self.clone();
        self.add_btn.connect_clicked(move |_| ui.open_file_dialog());

        let ui = self.clone();
        self.clear_btn.connect_clicked(move |_| ui.clear_finished_or_all());

        let ui = self.clone();
        self.start_btn.connect_clicked(move |_| ui.start_conversion());

        let ui = self.clone();
        self.stop_btn.connect_clicked(move |_| {
            if let Some(pool) = ui.pool.borrow().as_ref() {
                pool.stop();
            }
            ui.summary.set_text("Durduruluyor…");
            ui.stop_btn.set_sensitive(false);
        });

        let ui = self.clone();
        self.outdir_btn.connect_clicked(move |_| ui.choose_out_dir());

        let ui = self.clone();
        self.outdir_reset.connect_clicked(move |_| {
            ui.out_dir.replace(None);
            ui.outdir_label.set_text("Kaynak dosyanın klasörü");
            ui.outdir_reset.set_sensitive(false);
        });

        // Paralel iş sayısı değişince iş parçacığını çekirdeklere göre dengele.
        let ui = self.clone();
        self.jobs_spin.connect_value_changed(move |spin| {
            let jobs = spin.value_as_int().max(1) as usize;
            ui.threads_spin.set_value((ui.cores / jobs).max(1) as f64);
            ui.update_cpu_label();
        });
        let ui = self.clone();
        self.threads_spin.connect_value_changed(move |_| ui.update_cpu_label());

        // Sürükle-bırak desteği.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let ui = self.clone();
        drop.connect_drop(move |_, value, _, _| {
            if let Ok(files) = value.get::<gdk::FileList>() {
                ui.add_files(files.files().iter().filter_map(|f| f.path()));
                return true;
            }
            false
        });
        self.window.add_controller(drop);
    }

    fn update_cpu_label(&self) {
        let jobs = self.jobs_spin.value_as_int().max(1) as usize;
        let threads = self.threads_spin.value_as_int() as usize;
        let text = if threads == 0 {
            format!("{} çekirdek algılandı • {} paralel ffmpeg (otomatik iş parçacığı)", self.cores, jobs)
        } else {
            format!(
                "{} çekirdek algılandı • toplam {} iş parçacığı",
                self.cores,
                jobs * threads
            )
        };
        self.cpu_label.set_text(&text);
    }

    fn is_running(&self) -> bool {
        self.pool.borrow().is_some()
    }

    fn refresh_controls(&self) {
        let running = self.is_running();
        let items = self.items.borrow();
        let has_work = items
            .iter()
            .any(|i| matches!(i.state, ItemState::Pending | ItemState::Failed | ItemState::Cancelled));
        self.start_btn.set_sensitive(!running && has_work && self.ffmpeg_ok);
        self.stop_btn.set_sensitive(running);
        self.clear_btn.set_sensitive(!running && !items.is_empty());
        for w in [
            self.format_dd.upcast_ref::<gtk::Widget>(),
            self.quality_dd.upcast_ref(),
            self.speed_dd.upcast_ref(),
            self.jobs_spin.upcast_ref(),
            self.threads_spin.upcast_ref(),
            self.outdir_btn.upcast_ref(),
        ] {
            w.set_sensitive(!running);
        }
        self.outdir_reset.set_sensitive(!running && self.out_dir.borrow().is_some());
        for item in items.iter() {
            item.remove_btn
                .set_sensitive(!matches!(item.state, ItemState::Queued | ItemState::Running));
        }
        if !running && self.ffmpeg_ok {
            let n = items.len();
            if n > 0 && self.batch.borrow().is_empty() {
                self.summary.set_text(&format!("{n} dosya listede"));
            }
        }
    }

    fn open_file_dialog(self: &Rc<Self>) {
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        let media = gtk::FileFilter::new();
        media.set_name(Some("Video ve ses dosyaları"));
        media.add_mime_type("video/*");
        media.add_mime_type("audio/*");
        filters.append(&media);
        let all = gtk::FileFilter::new();
        all.set_name(Some("Tüm dosyalar"));
        all.add_pattern("*");
        filters.append(&all);

        let dialog = gtk::FileDialog::builder()
            .title("Dönüştürülecek dosyaları seçin")
            .modal(true)
            .filters(&filters)
            .default_filter(&media)
            .build();
        let ui = self.clone();
        dialog.open_multiple(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Ok(model) = res {
                let paths: Vec<PathBuf> = (0..model.n_items())
                    .filter_map(|i| model.item(i).and_downcast::<gio::File>())
                    .filter_map(|f| f.path())
                    .collect();
                ui.add_files(paths);
            }
        });
    }

    fn choose_out_dir(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder().title("Çıktı klasörünü seçin").modal(true).build();
        let ui = self.clone();
        dialog.select_folder(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if let Some(path) = res.ok().and_then(|f| f.path()) {
                ui.outdir_label.set_text(&path.to_string_lossy());
                ui.out_dir.replace(Some(path));
                ui.outdir_reset.set_sensitive(true);
            }
        });
    }

    fn add_files(self: &Rc<Self>, paths: impl IntoIterator<Item = PathBuf>) {
        // Çalışırken eklenen dosyalar "Bekliyor" olarak listeye girer ve sonraki partide işlenir.
        let mut seen: HashSet<PathBuf> = self.items.borrow().iter().map(|i| i.path.clone()).collect();
        for path in paths {
            if path.is_dir() {
                // Klasör bırakılırsa içindeki dosyaları (tek seviye) ekle.
                if let Ok(rd) = std::fs::read_dir(&path) {
                    let mut inner: Vec<PathBuf> = rd
                        .filter_map(Result::ok)
                        .map(|e| e.path())
                        .filter(|p| p.is_file())
                        .collect();
                    inner.sort();
                    for p in inner {
                        if seen.insert(p.clone()) {
                            self.add_item(p);
                        }
                    }
                }
            } else if path.is_file() && seen.insert(path.clone()) {
                self.add_item(path);
            }
        }
        self.batch.borrow_mut().clear();
        self.refresh_controls();
    }

    fn add_item(self: &Rc<Self>, path: PathBuf) {
        let id = self.next_id.get();
        self.next_id.set(id + 1);

        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let name_label = gtk::Label::builder()
            .label(&name)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .tooltip_text(path.to_string_lossy().as_ref())
            .build();
        let status = gtk::Label::builder()
            .label(format_size(&path).as_str())
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        status.add_css_class("dim-label");
        status.add_css_class("caption");

        let text_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text_box.set_hexpand(true);
        text_box.append(&name_label);
        text_box.append(&status);

        let progress = gtk::ProgressBar::builder()
            .show_text(true)
            .text("Bekliyor")
            .width_request(220)
            .valign(gtk::Align::Center)
            .build();

        let remove_btn = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text("Listeden kaldır")
            .valign(gtk::Align::Center)
            .build();
        remove_btn.add_css_class("flat");

        let hbox = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(12)
            .margin_top(8)
            .margin_bottom(8)
            .margin_start(10)
            .margin_end(6)
            .build();
        hbox.append(&text_box);
        hbox.append(&progress);
        hbox.append(&remove_btn);

        let row = gtk::ListBoxRow::builder().child(&hbox).activatable(false).build();
        self.list.append(&row);

        let ui = self.clone();
        remove_btn.connect_clicked(move |_| ui.remove_item(id));

        self.items.borrow_mut().push(Item {
            id,
            path,
            state: ItemState::Pending,
            fraction: 0.0,
            row,
            progress,
            status,
            remove_btn,
        });
    }

    fn remove_item(&self, id: u64) {
        let mut items = self.items.borrow_mut();
        if let Some(pos) = items.iter().position(|i| i.id == id) {
            if matches!(items[pos].state, ItemState::Queued | ItemState::Running) {
                return;
            }
            let item = items.remove(pos);
            self.list.remove(&item.row);
        }
        drop(items);
        self.refresh_controls();
    }

    /// Tamamlanmış dosya varsa yalnızca onları, yoksa tüm listeyi temizler.
    fn clear_finished_or_all(&self) {
        if self.is_running() {
            return;
        }
        let mut items = self.items.borrow_mut();
        let any_done = items.iter().any(|i| i.state == ItemState::Done);
        items.retain(|i| {
            let keep = any_done && i.state != ItemState::Done;
            if !keep {
                self.list.remove(&i.row);
            }
            keep
        });
        drop(items);
        self.batch.borrow_mut().clear();
        self.total_progress.set_fraction(0.0);
        self.summary.set_text("");
        self.refresh_controls();
    }

    fn current_settings(&self) -> Settings {
        Settings {
            format: self.format_dd.selected() as usize,
            quality: self.quality_dd.selected() as usize,
            speed: self.speed_dd.selected() as usize,
            threads: self.threads_spin.value_as_int().max(0) as usize,
        }
    }

    fn start_conversion(self: &Rc<Self>) {
        if self.is_running() {
            return;
        }
        let settings = self.current_settings();
        let ext = FORMATS[settings.format].ext;
        let out_dir = self.out_dir.borrow().clone();

        let mut taken = HashSet::new();
        let mut jobs = Vec::new();
        let mut batch = Vec::new();
        for item in self.items.borrow_mut().iter_mut() {
            if !matches!(item.state, ItemState::Pending | ItemState::Failed | ItemState::Cancelled) {
                continue;
            }
            let output = ffmpeg::unique_output(&item.path, out_dir.as_deref(), ext, &mut taken);
            item.state = ItemState::Queued;
            item.fraction = 0.0;
            item.progress.set_fraction(0.0);
            item.progress.set_text(Some("Sırada"));
            set_target(&item.status, &output);
            item.row.remove_css_class("error");
            batch.push(item.id);
            jobs.push(Job { id: item.id, input: item.path.clone(), output, settings: settings.clone() });
        }
        if jobs.is_empty() {
            return;
        }

        let workers = self.jobs_spin.value_as_int().max(1) as usize;
        let total = jobs.len();
        self.batch.replace(batch);
        self.total_progress.set_fraction(0.0);
        self.summary.set_text(&format!(
            "0 / {total} tamamlandı • {} paralel iş",
            workers.min(total)
        ));

        let (tx, rx) = async_channel::unbounded::<Event>();
        self.pool.replace(Some(worker::start(jobs, workers, tx)));
        self.refresh_controls();

        let ui = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(ev) = rx.recv().await {
                let done = matches!(ev, Event::AllDone);
                ui.handle_event(ev);
                if done {
                    break;
                }
            }
        });
    }

    fn handle_event(&self, ev: Event) {
        match ev {
            Event::Started { id, output } => self.with_item(id, |item| {
                item.state = ItemState::Running;
                item.progress.set_text(Some("Başladı"));
                set_target(&item.status, &output);
            }),
            Event::Progress { id, fraction, speed } => self.with_item(id, |item| {
                let speed_txt = speed.map(|s| format!(" • {s:.2}x")).unwrap_or_default();
                match fraction {
                    Some(f) => {
                        item.fraction = f;
                        item.progress.set_fraction(f);
                        item.progress.set_text(Some(&format!("%{:.0}{speed_txt}", f * 100.0)));
                    }
                    None => {
                        item.progress.pulse();
                        item.progress.set_text(Some(&format!("Dönüştürülüyor{speed_txt}")));
                    }
                }
            }),
            Event::Finished { id, result } => self.with_item(id, |item| match result {
                Ok(()) => {
                    item.state = ItemState::Done;
                    item.fraction = 1.0;
                    item.progress.set_fraction(1.0);
                    item.progress.set_text(Some("Tamamlandı ✓"));
                }
                Err(msg) => {
                    let cancelled = msg == "İptal edildi";
                    item.state = if cancelled { ItemState::Cancelled } else { ItemState::Failed };
                    item.fraction = 1.0;
                    item.progress.set_fraction(0.0);
                    item.progress.set_text(Some(if cancelled { "İptal edildi" } else { "Hata" }));
                    item.status.set_text(&msg);
                    item.status.set_tooltip_text(Some(&msg));
                    if !cancelled {
                        item.row.add_css_class("error");
                    }
                }
            }),
            Event::AllDone => {
                self.pool.replace(None);
            }
        }
        self.update_totals();
        self.refresh_controls();
    }

    fn with_item(&self, id: u64, f: impl FnOnce(&mut Item)) {
        if let Some(item) = self.items.borrow_mut().iter_mut().find(|i| i.id == id) {
            f(item);
        }
    }

    fn update_totals(&self) {
        let batch = self.batch.borrow();
        if batch.is_empty() {
            return;
        }
        let items = self.items.borrow();
        let by_id: HashMap<u64, &Item> = items.iter().map(|i| (i.id, i)).collect();
        let total = batch.len();
        let (mut sum, mut ok, mut failed, mut cancelled, mut running) = (0.0, 0, 0, 0, 0);
        for id in batch.iter() {
            let Some(item) = by_id.get(id) else { continue };
            sum += item.fraction;
            match item.state {
                ItemState::Done => ok += 1,
                ItemState::Failed => failed += 1,
                ItemState::Cancelled => cancelled += 1,
                ItemState::Running => running += 1,
                _ => {}
            }
        }
        self.total_progress.set_fraction(sum / total as f64);
        let finished = ok + failed + cancelled;
        let mut text = format!("{finished} / {total} tamamlandı");
        if running > 0 {
            text.push_str(&format!(" • {running} dosya aynı anda dönüştürülüyor"));
        }
        if failed > 0 {
            text.push_str(&format!(" • {failed} hata"));
        }
        if cancelled > 0 {
            text.push_str(&format!(" • {cancelled} iptal"));
        }
        if !self.is_running() && finished == total {
            text = format!("Bitti: {ok} başarılı, {failed} hatalı, {cancelled} iptal");
        }
        self.summary.set_text(&text);
    }
}

/// Satırda yalnızca çıktı dosya adını göster; tam yol ipucunda.
fn set_target(label: &gtk::Label, output: &Path) {
    let name = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    label.set_text(&format!("→ {name}"));
    label.set_tooltip_text(Some(output.to_string_lossy().as_ref()));
}

fn format_size(path: &Path) -> String {
    let Ok(meta) = std::fs::metadata(path) else { return String::new() };
    let b = meta.len() as f64;
    let (v, u) = if b >= 1024f64.powi(3) {
        (b / 1024f64.powi(3), "GB")
    } else if b >= 1024f64.powi(2) {
        (b / 1024f64.powi(2), "MB")
    } else {
        (b / 1024.0, "KB")
    };
    format!("{v:.1} {u}")
}
