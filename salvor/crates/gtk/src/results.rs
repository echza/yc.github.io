//! Scan progress and the list of found files.

use crate::item::FileItem;
use crate::preview::{chance_class, Preview};
use crate::ui::Ui;
use adw::prelude::*;
use gtk::{gio, glib};
use salvor_core::model::{Category, Chance, Ctrl, FoundFile};
use salvor_core::i18n::{mark, tr};
use salvor_core::trf;
use salvor_core::scan::{self, Event, Mode, Options, Phase, ScanResult};
use salvor_core::source::Source;
use salvor_core::util::{format_time, human_size, human_time};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CELLS: usize = 160;

#[derive(Default)]
struct Filter {
    category: Option<Category>,
    folder: Option<String>,
    text: String,
    min: Option<Chance>,
}

pub struct Results {
    ui: Rc<Ui>,
    src: Arc<Source>,
    ctrl: RefCell<Arc<Ctrl>>,
    /// Final result, once the scan has ended.
    result: RefCell<Option<Arc<ScanResult>>>,
    saved: Cell<bool>,
    store: gio::ListStore,
    shown: gtk::SingleSelection,
    filter: Rc<RefCell<Filter>>,
    custom: gtk::CustomFilter,
    preview: Rc<Preview>,

    types: gtk::ListBox,
    folders: gtk::ListView,
    children: Rc<RefCell<HashMap<String, BTreeSet<String>>>>,
    folders_stale: Cell<bool>,
    count: gtk::Label,
    recover: gtk::Button,
    select_all: gtk::CheckButton,
    updating_all: Cell<bool>,
    refresh_due: Cell<bool>,
    empty: gtk::Stack,
    empty_page: adw::StatusPage,

    title: adw::WindowTitle,
    progress: gtk::Revealer,
    bar: gtk::ProgressBar,
    phase: gtk::Label,
    pause: gtk::ToggleButton,
    stop: gtk::Button,
    resume: gtk::Button,
    save: gtk::Button,
    banner: adw::Banner,
    map: gtk::DrawingArea,
    /// 0 = to do, 1 = read, 2 = files found here
    cells: Rc<RefCell<[u8; CELLS]>>,
    range: (u64, u64),
}

enum Msg {
    Event(Event),
    Done(anyhow::Result<ScanResult>),
}

/// Starts a scan, or continues the interrupted one in `resume`.
pub fn start(ui: &Rc<Ui>, src: Arc<Source>, opts: Options, resume: Option<ScanResult>) {
    let r = Results::new(ui, src, &opts);
    r.run(opts, resume);
}

pub fn show_session(ui: &Rc<Ui>, src: Arc<Source>, result: ScanResult) {
    let r = Results::new(ui, src, &result.options);
    r.saved.set(true);
    r.finish(result);
}

impl Results {
    pub fn ctrl(&self) -> Arc<Ctrl> {
        self.ctrl.borrow().clone()
    }

    pub fn unsaved(&self) -> bool {
        !self.saved.get() && self.store.n_items() > 0
    }

    fn new(ui: &Rc<Ui>, src: Arc<Source>, opts: &Options) -> Rc<Results> {
        let store = gio::ListStore::new::<FileItem>();
        let filter: Rc<RefCell<Filter>> = Rc::default();
        let custom = gtk::CustomFilter::new(glib::clone!(
            #[strong]
            filter,
            move |o| {
                let (it, f) = (o.downcast_ref::<FileItem>().unwrap(), filter.borrow());
                let x = it.file();
                f.category.is_none_or(|c| c == x.category)
                    && f.min.is_none_or(|m| x.chance >= m)
                    && f.folder.as_ref().is_none_or(|d| {
                        x.dir.strip_prefix(d.as_str()).is_some_and(|r| d.is_empty() || r.is_empty() || r.starts_with('/'))
                    })
                    && f.text.split_whitespace().all(|w| it.key().contains(w))
            }
        ));
        let filtered = gtk::FilterListModel::builder().model(&store).filter(&custom).incremental(true).build();
        let view = gtk::ColumnView::builder().css_classes(["files"]).show_row_separators(false).reorderable(false).build();
        let sorted = gtk::SortListModel::builder().model(&filtered).incremental(true).build();
        sorted.set_sorter(view.sorter().as_ref());
        let shown = gtk::SingleSelection::builder().model(&sorted).autoselect(false).can_unselect(true).build();
        view.set_model(Some(&shown));
        let preview = Preview::new(ui, src.clone());

        // --- header and progress
        let title = adw::WindowTitle::new(&src.path.file_name().unwrap_or_default().to_string_lossy(), &human_size(opts.len));
        let bar_top = adw::HeaderBar::builder().title_widget(&title).build();
        let save = gtk::Button::builder().icon_name("document-save-symbolic").tooltip_text(tr("Save Session")).sensitive(false).build();
        bar_top.pack_end(&save);
        let search = gtk::SearchEntry::builder().placeholder_text(tr("Search names and folders")).width_chars(26).build();
        let bar = gtk::ProgressBar::builder().hexpand(true).valign(gtk::Align::Center).build();
        let phase = gtk::Label::builder().xalign(0.0).css_classes(["numeric", "dim-label"]).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let pause = gtk::ToggleButton::builder().icon_name("media-playback-pause-symbolic").tooltip_text(tr("Pause")).css_classes(["circular"]).valign(gtk::Align::Center).build();
        let stop = gtk::Button::builder().icon_name("media-playback-stop-symbolic").tooltip_text(tr("Stop and keep the results")).css_classes(["circular"]).valign(gtk::Align::Center).build();
        let resume = gtk::Button::builder().label(tr("Continue Scan")).visible(false).css_classes(["suggested-action"]).build();
        bar_top.pack_end(&resume);
        let cells = Rc::new(RefCell::new([0u8; CELLS]));
        let map = gtk::DrawingArea::builder().content_height(14).hexpand(true).tooltip_text(tr("Disk map: read so far, and where files were found")).build();
        map.set_draw_func(glib::clone!(
            #[strong]
            cells,
            move |a, cr, w, h| {
                let base = a.color();
                let step = w as f64 / CELLS as f64;
                for (i, c) in cells.borrow().iter().enumerate() {
                    match c {
                        0 => cr.set_source_rgba(base.red().into(), base.green().into(), base.blue().into(), 0.10),
                        1 => cr.set_source_rgba(base.red().into(), base.green().into(), base.blue().into(), 0.35),
                        _ => cr.set_source_rgb(0.18, 0.76, 0.49),
                    }
                    cr.rectangle(i as f64 * step, 0.0, (step - 1.0).max(1.0), h as f64);
                    let _ = cr.fill();
                }
            }
        ));
        let mid = gtk::Box::new(gtk::Orientation::Vertical, 6);
        mid.set_hexpand(true);
        mid.append(&phase);
        mid.append(&bar);
        mid.append(&map);
        let prow = gtk::Box::builder().spacing(12).margin_start(12).margin_end(12).margin_top(6).margin_bottom(10).build();
        prow.append(&mid);
        prow.append(&pause);
        prow.append(&stop);
        let progress = gtk::Revealer::builder().child(&prow).build();
        let banner = adw::Banner::new("");

        // --- sidebar
        let types = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
        let mut names = vec![tr("All Files")];
        names.extend(Category::ALL.iter().map(|c| tr(c.label())));
        let icons = [
            "view-grid-symbolic",
            "image-x-generic-symbolic",
            "video-x-generic-symbolic",
            "audio-x-generic-symbolic",
            "x-office-document-symbolic",
            "package-x-generic-symbolic",
            "text-x-generic-symbolic",
        ];
        for (n, i) in names.iter().zip(icons) {
            let b = gtk::Box::builder().spacing(12).build();
            b.append(&gtk::Image::from_icon_name(i));
            b.append(&gtk::Label::builder().label(*n).xalign(0.0).hexpand(true).build());
            b.append(&gtk::Label::builder().css_classes(["dim-label", "numeric"]).build());
            types.append(&gtk::ListBoxRow::builder().child(&b).build());
        }
        types.select_row(types.row_at_index(0).as_ref());
        let children: Rc<RefCell<HashMap<String, BTreeSet<String>>>> = Rc::default();
        let folders = gtk::ListView::builder().css_classes(["navigation-sidebar"]).factory(&folder_factory()).build();
        let stack = adw::ViewStack::new();
        stack.add_titled_with_icon(&scrolled(&types), Some("types"), tr("Types"), "view-list-symbolic");
        stack.add_titled_with_icon(&scrolled(&folders), Some("folders"), tr("Folders"), "folder-symbolic");
        let switch = adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).margin_top(6).build();
        let chance = gtk::DropDown::from_strings(&[tr("Any chance"), tr("Chance: low or better"), tr("Chance: medium or better"), tr("Chance: high")]);
        chance.set_tooltip_text(Some(tr("Recovery Chance")));
        chance.set_selected(1);
        filter.borrow_mut().min = Some(Chance::Low);
        let side = gtk::Box::builder().orientation(gtk::Orientation::Vertical).width_request(230).hexpand(false).hexpand_set(true).build();
        side.append(&switch);
        side.append(&stack);
        stack.set_vexpand(true);
        chance.set_margin_start(12);
        chance.set_margin_end(12);
        chance.set_margin_top(6);
        chance.set_margin_bottom(12);
        side.append(&chance);

        // --- bottom bar
        let select_all = gtk::CheckButton::builder().label(tr("Select all shown")).build();
        let count = gtk::Label::builder().css_classes(["numeric"]).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let recover = gtk::Button::builder().label(tr("Recover…")).sensitive(false).css_classes(["suggested-action", "pill"]).build();
        let bottom = gtk::Box::builder().spacing(12).margin_start(16).margin_end(16).margin_top(8).margin_bottom(8).build();
        bottom.append(&select_all);
        bottom.append(&count);
        bottom.append(&recover);

        // --- assembly
        let empty = gtk::Stack::new();
        let empty_page = adw::StatusPage::builder().icon_name("system-search-symbolic").title(tr("Searching…")).build();
        empty.add_named(&empty_page, Some("empty"));
        empty.add_named(&scrolled(&view), Some("list"));
        empty.set_hexpand(true);
        preview.widget.set_width_request(320);
        let body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        body.append(&side);
        body.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        body.append(&empty);
        body.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        body.append(&preview.widget);
        let tv = adw::ToolbarView::builder().top_bar_style(adw::ToolbarStyle::RaisedBorder).bottom_bar_style(adw::ToolbarStyle::RaisedBorder).build();
        tv.add_top_bar(&bar_top);
        tv.add_top_bar(&progress);
        tv.add_top_bar(&banner);
        tv.set_content(Some(&body));
        tv.add_bottom_bar(&bottom);

        let r = Rc::new(Results {
            ui: ui.clone(),
            src,
            ctrl: RefCell::default(),
            result: RefCell::default(),
            saved: Cell::new(false),
            store,
            shown,
            filter,
            custom,
            preview,
            types,
            folders,
            children,
            folders_stale: Cell::new(true),
            count,
            recover,
            select_all,
            updating_all: Cell::new(false),
            refresh_due: Cell::new(false),
            empty,
            empty_page,
            title,
            progress,
            bar,
            phase,
            pause,
            stop,
            resume,
            save,
            banner,
            map,
            cells,
            range: (opts.start, opts.len.max(1)),
        });
        r.add_columns(&view);
        r.connect(&search, &chance, &stack);

        let page = adw::NavigationPage::builder().title(tr("Results")).child(&tv).build();
        // Leaving drops the results, so it needs the same care as closing the window.
        page.set_can_pop(false);
        let back = gtk::Button::builder().icon_name("go-previous-symbolic").tooltip_text(tr("Back")).build();
        bar_top.pack_start(&back);
        bar_top.pack_start(&search);
        back.connect_clicked(glib::clone!(
            #[strong]
            ui,
            move |_| {
                let leave = glib::clone!(
                    #[strong]
                    ui,
                    move || {
                        ui.stop();
                        ui.results.take();
                        ui.nav.pop_to_tag("home");
                    }
                );
                if ui.unsaved() { ui.confirm_discard(leave) } else { leave() }
            }
        ));
        ui.results.replace(Some(r.clone()));
        ui.nav.push(&page);
        r
    }

    fn connect(self: &Rc<Self>, search: &gtk::SearchEntry, chance: &gtk::DropDown, stack: &adw::ViewStack) {
        search.connect_search_changed(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |e| {
                r.filter.borrow_mut().text = e.text().to_lowercase();
                r.refilter();
            }
        ));
        chance.connect_selected_notify(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |d| {
                r.filter.borrow_mut().min = [None, Some(Chance::Low), Some(Chance::Medium), Some(Chance::High)][d.selected() as usize % 4];
                r.refilter();
            }
        ));
        self.types.connect_row_selected(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |_, row| {
                r.filter.borrow_mut().category = row.and_then(|w| Category::ALL.get((w.index() as usize).wrapping_sub(1)).copied());
                r.refilter();
            }
        ));
        stack.connect_visible_child_name_notify(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |s| {
                if s.visible_child_name().is_some_and(|n| n == "folders") {
                    r.update_folders();
                } else {
                    r.filter.borrow_mut().folder = None;
                    r.refilter();
                }
            }
        ));
        self.shown.connect_selected_item_notify(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |s| r.preview.show(s.selected_item().and_downcast())
        ));
        self.shown.connect_items_changed(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |_, _, _, _| r.refresh_soon()
        ));
        self.select_all.connect_toggled(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |b| {
                if r.updating_all.get() {
                    return;
                }
                for i in 0..r.shown.n_items() {
                    r.shown.item(i).and_downcast::<FileItem>().unwrap().set_selected(b.is_active());
                }
                r.update_count();
            }
        ));
        self.recover.connect_clicked(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |_| {
                let files: Vec<FoundFile> = r.items().filter(|i| i.selected()).map(|i| i.file().clone()).collect();
                crate::recover::ask(&r.ui, r.src.clone(), files);
            }
        ));
        self.pause.connect_toggled(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |b| {
                r.ctrl().set_paused(b.is_active());
                b.set_icon_name(if b.is_active() { "media-playback-start-symbolic" } else { "media-playback-pause-symbolic" });
                b.set_tooltip_text(Some(tr(if b.is_active() { mark("Continue") } else { mark("Pause") })));
            }
        ));
        self.stop.connect_clicked(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |b| {
                r.ctrl().cancel();
                b.set_sensitive(false);
                r.phase.set_label(tr("Stopping…"));
            }
        ));
        self.resume.connect_clicked(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |_| {
                let Some(res) = r.result.take() else { return };
                r.run(res.options.clone(), Some((*res).clone()));
            }
        ));
        self.save.connect_clicked(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |_| r.save_session()
        ));
    }

    fn items(&self) -> impl Iterator<Item = FileItem> + '_ {
        (0..self.store.n_items()).map(|i| self.store.item(i).and_downcast().unwrap())
    }

    fn refilter(self: &Rc<Self>) {
        self.custom.changed(gtk::FilterChange::Different);
        self.refresh_soon();
    }

    /// Filtering runs in steps, so the totals follow a moment later.
    fn refresh_soon(self: &Rc<Self>) {
        if self.refresh_due.replace(true) {
            return;
        }
        glib::timeout_add_local_once(
            Duration::from_millis(60),
            glib::clone!(
                #[weak(rename_to = r)]
                self,
                move || {
                    r.refresh_due.set(false);
                    r.update_empty();
                    r.update_count();
                }
            ),
        );
    }

    fn update_empty(&self) {
        self.empty.set_visible_child_name(if self.shown.n_items() > 0 { "list" } else { "empty" });
        let running = self.progress.reveals_child();
        let (t, d) = match (running, self.store.n_items()) {
            (true, _) => (mark("Searching…"), mark("Files appear here as they are found.")),
            (false, 0) => (mark("Nothing Found"), mark("Try a deep scan, or search the entire disk instead of one partition.")),
            (false, _) => (mark("No Matching Files"), mark("Change the search, the type or the recovery chance on the left.")),
        };
        let (t, d) = (tr(t), tr(d));
        if self.empty_page.title() != t {
            self.empty_page.set_title(t);
            self.empty_page.set_description(Some(d));
        }
    }

    fn update_count(&self) {
        let (mut n, mut bytes) = (0, 0);
        for i in self.items().filter(|i| i.selected()) {
            n += 1;
            bytes += i.file().size;
        }
        let shown = self.shown.n_items();
        self.count.set_label(&match n {
            0 => trf!("{} of {} files shown", shown, self.store.n_items()),
            _ => trf!("{} selected, {}", n, human_size(bytes)),
        });
        self.recover.set_sensitive(n > 0);
        self.updating_all.set(true);
        self.select_all.set_active(shown > 0 && (0..shown).all(|i| self.shown.item(i).and_downcast::<FileItem>().unwrap().selected()));
        self.updating_all.set(false);
    }

    fn update_types(&self) {
        let mut n = [0usize; 7];
        for i in self.items() {
            n[0] += 1;
            n[1 + Category::ALL.iter().position(|c| *c == i.file().category).unwrap()] += 1;
        }
        for (i, n) in n.iter().enumerate() {
            let row = self.types.row_at_index(i as i32).unwrap();
            let label = row.child().and_then(|b| b.last_child()).and_downcast::<gtk::Label>().unwrap();
            label.set_label(&if *n > 0 { n.to_string() } else { String::new() });
        }
    }

    fn update_folders(self: &Rc<Self>) {
        if !self.folders_stale.replace(false) {
            return;
        }
        let mut map: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut seen = HashSet::new();
        for i in self.items() {
            let mut dir = i.file().dir.as_str();
            while !dir.is_empty() && seen.insert(dir.to_string()) {
                let up = dir.rsplit_once('/').map_or("", |x| x.0);
                map.entry(up.to_string()).or_default().insert(dir.to_string());
                dir = up;
            }
        }
        self.children.replace(map);
        let children = self.children.clone();
        let list = move |parent: &str| -> Option<gio::ListModel> {
            let c = children.borrow();
            let v: Vec<&str> = c.get(parent)?.iter().map(String::as_str).collect();
            Some(gtk::StringList::new(&v).upcast())
        };
        let root = gtk::StringList::new(&[""]);
        let tree = gtk::TreeListModel::new(root, false, false, move |o| list(&o.downcast_ref::<gtk::StringObject>()?.string()));
        if let Some(r) = tree.row(0) {
            r.set_expanded(true);
        }
        let sel = gtk::SingleSelection::builder().model(&tree).build();
        sel.connect_selected_item_notify(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |s| {
                let row = s.selected_item().and_downcast::<gtk::TreeListRow>();
                r.filter.borrow_mut().folder = row.and_then(|r| r.item()).and_downcast::<gtk::StringObject>().map(|s| s.string().into());
                r.refilter();
            }
        ));
        self.folders.set_model(Some(&sel));
    }

    fn add_columns(self: &Rc<Self>, view: &gtk::ColumnView) {
        let check = gtk::SignalListItemFactory::new();
        check.connect_setup(glib::clone!(
            #[weak(rename_to = r)]
            self,
            move |_, li| {
                let li = li.downcast_ref::<gtk::ListItem>().unwrap();
                let c = gtk::CheckButton::new();
                li.set_child(Some(&c));
                li.property_expression("item").chain_property::<FileItem>("selected").bind(&c, "active", gtk::Widget::NONE);
                c.connect_toggled(glib::clone!(
                    #[weak]
                    li,
                    #[weak]
                    r,
                    move |c| {
                        if let Some(i) = li.item().and_downcast::<FileItem>().filter(|i| i.selected() != c.is_active()) {
                            i.set_selected(c.is_active());
                            r.update_count();
                        }
                    }
                ));
            }
        ));
        view.append_column(&gtk::ColumnViewColumn::builder().factory(&check).fixed_width(44).build());

        let text = |title: &str, width: i32, expand: bool, get: fn(&FoundFile) -> String, cmp: fn(&FoundFile, &FoundFile) -> Ordering, class: &'static str| {
            let f = gtk::SignalListItemFactory::new();
            f.connect_setup(move |_, li| {
                let l = gtk::Label::builder().xalign(if class == "numeric" { 1.0 } else { 0.0 }).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
                if !class.is_empty() {
                    l.add_css_class(class);
                }
                if class == "chance" {
                    l.set_halign(gtk::Align::Start);
                }
                li.downcast_ref::<gtk::ListItem>().unwrap().set_child(Some(&l));
            });
            f.connect_bind(move |_, li| {
                let li = li.downcast_ref::<gtk::ListItem>().unwrap();
                let (i, l) = (li.item().and_downcast::<FileItem>().unwrap(), li.child().and_downcast::<gtk::Label>().unwrap());
                let s = get(i.file());
                l.set_label(&s);
                if class == "chance" {
                    l.set_css_classes(&["chance", chance_class(i.file().chance)]);
                    l.set_tooltip_text(Some(&i.file().note));
                } else if expand {
                    l.set_tooltip_text(Some(&s));
                }
            });
            let sorter = gtk::CustomSorter::new(move |a, b| {
                let f = |o: &glib::Object| o.downcast_ref::<FileItem>().unwrap().clone();
                cmp(f(a).file(), f(b).file()).into()
            });
            let c = gtk::ColumnViewColumn::builder().title(title).factory(&f).sorter(&sorter).resizable(true).expand(expand).build();
            if width > 0 {
                c.set_fixed_width(width);
            }
            view.append_column(&c);
        };
        text(tr("Name"), 0, true, |f| f.name.clone(), |a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()), "");
        text(tr("Chance"), 112, false, |f| tr(f.chance.label()).into(), |a, b| b.chance.cmp(&a.chance), "chance");
        text(tr("Size"), 92, false, |f| human_size(f.size), |a, b| a.size.cmp(&b.size), "numeric");
        text(tr("Modified"), 136, false, |f| f.modified.map(format_time).unwrap_or_default(), |a, b| a.modified.cmp(&b.modified), "dim-label");
        text(tr("Folder"), 0, true, |f| f.dir.clone(), |a, b| a.dir.cmp(&b.dir), "dim-label");
    }

    // ------------------------------------------------------------- scanning

    fn run(self: &Rc<Self>, opts: Options, resume: Option<ScanResult>) {
        let ctrl = Arc::new(Ctrl::default());
        self.ctrl.replace(ctrl.clone());
        self.saved.set(false);
        self.pause.set_active(false);
        self.stop.set_sensitive(true);
        self.save.set_sensitive(false);
        self.resume.set_visible(false);
        self.banner.set_revealed(false);
        self.progress.set_reveal_child(true);
        self.map.set_visible(opts.mode == Mode::Deep);
        self.store.remove_all();
        let from = resume.as_ref().map_or(opts.start, |r| r.position);
        let (tx, rx) = async_channel::bounded::<Msg>(4096);
        let src = self.src.clone();
        let tx2 = tx.clone();
        std::thread::spawn(move || {
            let mut last = Instant::now() - Duration::from_secs(1);
            let r = scan::run(&src, &opts, &ctrl, resume, &mut |e| {
                // The window needs no more than ten progress updates a second.
                if matches!(e, Event::Progress { .. }) {
                    if last.elapsed() < Duration::from_millis(100) {
                        return;
                    }
                    last = Instant::now();
                }
                if tx.send_blocking(Msg::Event(e)).is_err() {
                    ctrl.cancel();
                }
            });
            let _ = tx2.send_blocking(Msg::Done(r));
        });
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = r)]
            self,
            async move {
                let mut phase = Phase::Filesystem;
                let mut began = Instant::now();
                let mut refreshed = Instant::now();
                while let Ok(m) = rx.recv().await {
                    let mut batch: Vec<FileItem> = Vec::new();
                    let mut next = Some(m);
                    // Everything already waiting is handled in one go.
                    while let Some(m) = next.take() {
                        match m {
                            Msg::Event(Event::Phase(p)) => {
                                phase = p;
                                began = Instant::now();
                                r.phase.set_label(tr(p.label()));
                                r.bar.set_fraction(0.0);
                            }
                            Msg::Event(Event::Progress { done, total, bad }) => r.show_progress(phase, done, total, bad, from, began),
                            Msg::Event(Event::Found(f)) => {
                                let start = r.range.0;
                                for o in f.iter().filter_map(|f| f.first_offset()).filter(|&o| o >= start) {
                                    let c = ((o - start) as f64 / r.range.1 as f64 * CELLS as f64) as usize;
                                    r.cells.borrow_mut()[c.min(CELLS - 1)] = 2;
                                }
                                batch.extend(f.into_iter().map(|f| FileItem::new(f, false)));
                            }
                            Msg::Done(Ok(res)) => {
                                r.store.extend_from_slice(&std::mem::take(&mut batch));
                                r.finish(res);
                                return;
                            }
                            Msg::Done(Err(e)) => {
                                r.progress.set_reveal_child(false);
                                r.update_empty();
                                r.ui.error(tr("The Scan Failed"), &e);
                                return;
                            }
                        }
                        if batch.len() < 5000 {
                            next = rx.try_recv().ok();
                        }
                    }
                    if !batch.is_empty() {
                        r.store.extend_from_slice(&batch);
                        r.folders_stale.set(true);
                    }
                    if refreshed.elapsed() > Duration::from_millis(700) {
                        r.update_types();
                        r.update_count();
                        r.map.queue_draw();
                        refreshed = Instant::now();
                    }
                }
            }
        ));
    }

    fn show_progress(&self, phase: Phase, done: u64, total: u64, bad: u64, from: u64, began: Instant) {
        let part = done as f64 / total.max(1) as f64;
        self.bar.set_fraction(part);
        let mut t = tr(phase.label()).to_string();
        if phase == Phase::Sweep {
            let end = ((part * CELLS as f64) as usize).min(CELLS);
            self.cells.borrow_mut()[..end].iter_mut().filter(|c| **c == 0).for_each(|c| *c = 1);
            t += &format!(" · {} of {}", human_size(done), human_size(total));
            let secs = began.elapsed().as_secs_f64();
            let read = done.saturating_sub(from - self.range.0);
            if secs > 2.0 && read > 0 {
                let speed = read as f64 / secs;
                t += &(" · ".to_string() + &trf!("{}/s · about {} left", human_size(speed as u64), human_time(((total - done) as f64 / speed) as u64)));
            }
            if bad > 0 {
                t += &(" · ".to_string() + &trf!("{} unreadable", human_size(bad)));
            }
        } else if total > 0 {
            t += &(" · ".to_string() + &trf!("{} of {}", done, total));
        }
        self.phase.set_label(&t);
    }

    fn finish(self: &Rc<Self>, res: ScanResult) {
        // The final list replaces the preliminary one; keep the user's choices.
        let picked: HashSet<u32> = self.items().filter(|i| i.selected()).map(|i| i.file().id).collect();
        let items: Vec<FileItem> = res.files.iter().map(|f| FileItem::new(f.clone(), picked.contains(&f.id))).collect();
        self.store.splice(0, self.store.n_items(), &items);
        self.progress.set_reveal_child(false);
        self.save.set_sensitive(true);
        self.resume.set_visible(!res.finished && res.options.mode == Mode::Deep);
        let kinds: BTreeSet<&str> = res.volumes.iter().map(|v| v.kind.label()).collect();
        let kinds: Vec<&str> = kinds.into_iter().collect();
        let size = human_size(res.options.len);
        self.title.set_subtitle(&if kinds.is_empty() { size } else { format!("{size} · {}", kinds.join(", ")) });
        if res.bad_bytes > 0 {
            self.banner.set_title(&trf!("{} could not be read. The disk may be failing: create an image of it first.", human_size(res.bad_bytes)));
            self.banner.set_revealed(true);
        }
        self.result.replace(Some(Arc::new(res)));
        self.folders_stale.set(true);
        self.update_types();
        self.refilter();
    }

    fn save_session(self: &Rc<Self>) {
        let Some(res) = self.result.borrow().clone() else { return };
        let name = format!("{}.salvor", self.src.path.file_name().unwrap_or_default().to_string_lossy());
        let r = self.clone();
        gtk::FileDialog::builder().title(tr("Save Session")).initial_name(name).build().save(
            Some(&self.ui.window),
            gio::Cancellable::NONE,
            move |f| {
                let Some(p) = f.ok().and_then(|f| f.path()) else { return };
                let src = r.src.clone();
                let work = move || {
                    anyhow::ensure!(
                        !salvor_core::device::on_same_disk(&src.path, p.parent().unwrap_or(&p)),
                        "{}", tr("This folder is on the disk you are recovering from. Choose another disk.")
                    );
                    salvor_core::session::save(&p, &src, &res)
                };
                let r = r.clone();
                r.ui.clone().busy(tr("Saving…"), work, tr("Cannot Save the Session"), move |ui, ()| {
                    r.saved.set(true);
                    ui.toast(tr("Session saved"));
                });
            },
        );
    }
}

fn scrolled(w: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder().child(w).vexpand(true).hexpand(true).build()
}

fn folder_factory() -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(|_, li| {
        let l = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
        let e = gtk::TreeExpander::builder().child(&l).build();
        li.downcast_ref::<gtk::ListItem>().unwrap().set_child(Some(&e));
    });
    f.connect_bind(|_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let row = li.item().and_downcast::<gtk::TreeListRow>().unwrap();
        let e = li.child().and_downcast::<gtk::TreeExpander>().unwrap();
        e.set_list_row(Some(&row));
        let path = row.item().and_downcast::<gtk::StringObject>().unwrap().string();
        let name = if path.is_empty() { tr("All folders") } else { path.rsplit('/').next().unwrap() };
        let l = e.child().and_downcast::<gtk::Label>().unwrap();
        l.set_label(name);
        l.set_tooltip_text(Some(&path));
    });
    f
}
