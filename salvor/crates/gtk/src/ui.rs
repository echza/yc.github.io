//! Application state shared by all pages.

use crate::{home, media, options, results};
use adw::prelude::*;
use gtk::{gio, glib};
use salvor_core::device::Device;
use salvor_core::i18n::tr;
use salvor_core::model::Ctrl;
use salvor_core::session::{self, Session};
use salvor_core::source::Source;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Ui {
    pub window: adw::ApplicationWindow,
    pub nav: adw::NavigationView,
    pub toasts: adw::ToastOverlay,
    pub results: RefCell<Option<Rc<results::Results>>>,
}

impl Ui {
    pub fn new(app: &adw::Application) -> Rc<Ui> {
        let nav = adw::NavigationView::new();
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&nav));
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Salvor")
            .icon_name(crate::APP_ID)
            .default_width(1180)
            .default_height(760)
            .width_request(720)
            .height_request(480)
            .content(&toasts)
            .build();
        let ui = Rc::new(Ui { window, nav, toasts, results: RefCell::default() });
        ui.nav.add(&home::page(&ui));

        let about = gio::SimpleAction::new("about", None);
        about.connect_activate(glib::clone!(
            #[weak]
            ui,
            move |_, _| ui.about()
        ));
        ui.window.add_action(&about);

        // Going back or closing while there is unsaved work asks first.
        ui.window.connect_close_request(glib::clone!(
            #[strong]
            ui,
            move |_| {
                if !ui.unsaved() {
                    ui.stop();
                    return glib::Propagation::Proceed;
                }
                let u = ui.clone();
                ui.confirm_discard(move || {
                    u.stop();
                    u.results.take();
                    u.window.destroy();
                });
                glib::Propagation::Stop
            }
        ));
        ui
    }

    pub fn unsaved(&self) -> bool {
        self.results.borrow().as_ref().is_some_and(|r| r.unsaved())
    }

    pub fn stop(&self) {
        if let Some(r) = &*self.results.borrow() {
            r.ctrl().cancel();
        }
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(glib::markup_escape_text(text)).timeout(4).build());
    }

    pub fn error(&self, title: &str, e: &anyhow::Error) {
        let d = adw::AlertDialog::new(Some(title), Some(&format!("{e:#}")));
        d.add_response("ok", tr("_Close"));
        d.set_close_response("ok");
        d.present(Some(&self.window));
    }

    pub fn confirm_discard(&self, then: impl Fn() + 'static) {
        let d = adw::AlertDialog::new(Some(tr("Discard Results?")),
            Some(tr("The files found so far have not been saved as a session. You would have to scan again.")),
        );
        d.add_responses(&[("cancel", tr("_Cancel")), ("discard", tr("_Discard"))]);
        d.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        d.set_close_response("cancel");
        d.connect_response(Some("discard"), move |_, _| then());
        d.present(Some(&self.window));
    }

    fn about(&self) {
        adw::AboutDialog::builder()
            .application_name("Salvor")
            .application_icon(crate::APP_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .comments(tr("Recovers deleted and formatted files. The scanned disk is only ever read."))
            .license_type(gtk::License::Gpl30)
            .build()
            .present(Some(&self.window));
    }

    /// Runs blocking work on a thread with a small waiting dialog.
    pub fn busy<T: Send + 'static>(
        self: &Rc<Self>,
        text: &str,
        work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
        failed: &'static str,
        then: impl FnOnce(&Rc<Ui>, T) + 'static,
    ) {
        let spin = gtk::Box::new(gtk::Orientation::Vertical, 18);
        let s = gtk::Spinner::builder().spinning(true).width_request(32).height_request(32).build();
        spin.append(&s);
        spin.append(&gtk::Label::new(Some(text)));
        spin.set_margin_top(36);
        spin.set_margin_bottom(36);
        spin.set_margin_start(48);
        spin.set_margin_end(48);
        let d = adw::Dialog::builder().can_close(false).child(&spin).build();
        // Quick work should not flash a dialog.
        let shown: Rc<Cell<Option<Instant>>> = Rc::default();
        let timer = glib::timeout_add_local_once(
            Duration::from_millis(250),
            glib::clone!(
                #[strong(rename_to = ui)]
                self,
                #[strong]
                d,
                #[strong]
                shown,
                move || {
                    d.present(Some(&ui.window));
                    shown.set(Some(Instant::now()));
                }
            ),
        );
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let r = gio::spawn_blocking(work).await;
            match shown.get() {
                Some(t) => close_dialog(&d, t).await,
                None => timer.remove(),
            }
            match r {
                Ok(Ok(v)) => then(&ui, v),
                Ok(Err(e)) => ui.error(failed, &e),
                Err(_) => ui.error(failed, &anyhow::anyhow!(tr("internal error"))),
            }
        });
    }

    pub fn open_source(self: &Rc<Self>, path: PathBuf, device: Option<Device>) {
        let p = path.clone();
        self.busy(tr("Opening…"), move || media::open(&p), tr("Cannot Open the Disk"), move |ui, src| {
            ui.nav.push(&options::page(ui, Arc::new(src), device));
        });
    }

    pub fn open_session(self: &Rc<Self>, path: PathBuf) {
        let work = move || -> anyhow::Result<(Session, Source)> {
            let s = session::load(&path)?;
            let src = media::open(&s.source)?;
            s.verify(&src)?;
            Ok((s, src))
        };
        self.busy(tr("Opening session…"), work, tr("Cannot Open the Session"), |ui, (s, src)| {
            results::show_session(ui, Arc::new(src), s.result);
        });
    }

    pub fn open_path(self: &Rc<Self>, path: &Path) {
        if path.extension().is_some_and(|e| e == "salvor") {
            self.open_session(path.to_path_buf());
        } else {
            self.open_source(path.to_path_buf(), None);
        }
    }
}

/// Closing a dialog during its opening animation leaves it on screen.
async fn close_dialog(d: &adw::Dialog, since: Instant) {
    if let Some(wait) = Duration::from_millis(600).checked_sub(since.elapsed()) {
        glib::timeout_future(wait).await;
    }
    d.force_close();
}

/// Dialog with a progress bar and a stop button for long operations.
pub struct ProgressDialog {
    dialog: adw::Dialog,
    since: Instant,
    pub bar: gtk::ProgressBar,
    pub label: gtk::Label,
    pub ctrl: Arc<Ctrl>,
}

impl ProgressDialog {
    pub fn new(ui: &Ui, title: &str) -> Self {
        let ctrl = Arc::new(Ctrl::default());
        let b = gtk::Box::new(gtk::Orientation::Vertical, 12);
        for f in [gtk::Widget::set_margin_top, gtk::Widget::set_margin_bottom, gtk::Widget::set_margin_start, gtk::Widget::set_margin_end] {
            f(b.upcast_ref(), 24);
        }
        let head = gtk::Label::builder().label(title).css_classes(["title-2"]).build();
        let bar = gtk::ProgressBar::new();
        let label = gtk::Label::builder().css_classes(["dim-label", "numeric"]).label(" ").build();
        let stop = gtk::Button::builder().label(tr("Stop")).halign(gtk::Align::Center).css_classes(["pill"]).build();
        stop.connect_clicked(glib::clone!(
            #[strong]
            ctrl,
            move |b| {
                ctrl.cancel();
                b.set_sensitive(false);
            }
        ));
        b.append(&head);
        b.append(&bar);
        b.append(&label);
        b.append(&stop);
        let dialog = adw::Dialog::builder().can_close(false).content_width(420).child(&b).build();
        dialog.present(Some(&ui.window));
        ProgressDialog { dialog, since: Instant::now(), bar, label, ctrl }
    }

    pub async fn close(&self) {
        close_dialog(&self.dialog, self.since).await;
    }
}
