//! Sectora desktop application.
mod app;
mod backend;
mod pages;
mod plan;
mod recovery;

use adw::prelude::*;
use app::*;
use gtk::glib;
use std::rc::Rc;

const ID: &str = "io.github.echza.Sectora";

fn main() -> glib::ExitCode {
    let a = adw::Application::builder().application_id(ID).build();
    a.connect_activate(|a| match a.active_window() {
        Some(w) => w.present(),
        None => build(a),
    });
    a.run()
}

fn build(a: &adw::Application) {
    let win = adw::ApplicationWindow::builder().application(a).title("Sectora").default_width(1060).default_height(760).build();
    win.set_size_request(360, 420);
    gtk::Window::set_default_icon_name(ID);
    let ui: Ui = Rc::new(App {
        win: win.clone(),
        be: backend::Backend::new(),
        toast: adw::ToastOverlay::new(),
        tasks: gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build(),
        tasks_box: gtk::Revealer::builder().transition_type(gtk::RevealerTransitionType::SlideUp).build(),
        passwords: Default::default(),
        vaults: load_vaults().into(),
        refresh: Default::default(),
    });

    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
    let nav = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
    let items: [(&str, &str, gtk::Widget); 7] = [
        ("Overview", "go-home-symbolic", pages::overview(&ui)),
        ("Recovery", "document-revert-symbolic", recovery::build(&ui)),
        ("Clone disk", "edit-copy-symbolic", pages::clone(&ui)),
        ("Drives", "drive-harddisk-symbolic", pages::drives(&ui)),
        ("Tools", "applications-utilities-symbolic", pages::tools(&ui)),
        ("Activity", "document-open-recent-symbolic", pages::activity(&ui)),
        ("Settings", "emblem-system-symbolic", pages::settings(&ui)),
    ];
    let mut names = Vec::new();
    for (t, icon, w) in items {
        let b = gtk::Box::builder().spacing(12).margin_top(8).margin_bottom(8).build();
        b.append(&gtk::Image::from_icon_name(icon));
        b.append(&gtk::Label::new(Some(t)));
        nav.append(&b);
        stack.add_named(&w, Some(t));
        names.push(t);
    }

    let side = adw::ToolbarView::new();
    side.add_top_bar(&adw::HeaderBar::new());
    side.set_content(Some(&nav));
    let main = adw::ToolbarView::new();
    let head = adw::HeaderBar::builder().show_title(false).build();
    let reload = icon_button("view-refresh-symbolic", "Refresh");
    head.pack_end(&reload);
    main.add_top_bar(&head);
    let banner = adw::Banner::new("Limited mode: only your own files can be backed up");
    banner.set_button_label(Some("Unlock everything"));
    main.add_top_bar(&banner);
    let t = adw::Clamp::builder().maximum_size(860).margin_top(6).margin_bottom(12).margin_start(12).margin_end(12).child(&ui.tasks).build();
    ui.tasks_box.set_child(Some(&t));
    main.add_bottom_bar(&ui.tasks_box);
    ui.toast.set_child(Some(&stack));
    main.set_content(Some(&ui.toast));

    let split = adw::NavigationSplitView::builder()
        .sidebar(&adw::NavigationPage::new(&side, "Sectora"))
        .content(&adw::NavigationPage::new(&main, "Content"))
        .min_sidebar_width(190.0)
        .max_sidebar_width(230.0)
        .build();
    let bp = adw::Breakpoint::new(adw::BreakpointCondition::parse("max-width: 700sp").unwrap());
    bp.add_setter(&split, "collapsed", Some(&true.to_value()));
    win.add_breakpoint(bp);
    win.set_content(Some(&split));

    let sp = split.clone();
    nav.connect_row_activated(move |_, r| {
        stack.set_visible_child_name(names[r.index() as usize]);
        sp.set_show_content(true);
    });
    nav.select_row(nav.row_at_index(0).as_ref());
    split.set_show_content(true);

    let u = ui.clone();
    reload.connect_clicked(move |_| u.refresh_all());
    let (u, b) = (ui.clone(), banner.clone());
    banner.connect_button_clicked(move |_| {
        let (ui, b) = (u.clone(), b.clone());
        go(async move {
            if ui.tasks.first_child().is_some() {
                return ui.say("Wait until the running tasks are finished");
            }
            // Only replaces the unprivileged helper once the new one is up.
            match ui.be.connect(true).await {
                Ok(()) => b.set_revealed(!ui.be.root.get()),
                Err(e) => ui.say(&e),
            }
            ui.refresh_all();
        });
    });

    let u = ui.clone();
    win.connect_close_request(move |w| {
        if u.tasks.first_child().is_none() {
            u.be.shutdown();
            return glib::Propagation::Proceed;
        }
        let (ui, w) = (u.clone(), w.clone());
        go(async move {
            if ui.confirm("Stop running tasks?", "Closing Sectora cancels them. An interrupted backup continues where it stopped next time; an interrupted restore leaves the target unusable.", "Stop and close", true).await {
                ui.be.shutdown();
                w.destroy();
            }
        });
        glib::Propagation::Stop
    });

    win.present();
    go(async move {
        let root = sectora_core::util::is_root();
        let plain = root || std::env::var_os("SECTORA_NO_ELEVATE").is_some();
        let mut r = ui.be.connect(!plain).await;
        if r.is_err() && !plain {
            r = ui.be.connect(false).await;
        }
        if let Err(e) = r {
            return ui.error("Sectora cannot start", &e);
        }
        banner.set_revealed(!ui.be.root.get());
        ui.refresh_all();
    });
}
