//! Asks where and how to save, then does it.

use crate::ui::{ProgressDialog, Ui};
use adw::prelude::*;
use gtk::{gio, glib};
use salvor_core::i18n::tr;
use salvor_core::trf;
use salvor_core::device;
use salvor_core::model::FoundFile;
use salvor_core::recover::{recover, Layout, RecoverOptions, RecoverReport};
use salvor_core::source::Source;
use salvor_core::util::human_size;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

pub fn ask(ui: &Rc<Ui>, src: Arc<Source>, files: Vec<FoundFile>) {
    let total: u64 = files.iter().map(|f| f.size).sum();
    let group = adw::PreferencesGroup::new();
    let folder = adw::ActionRow::builder().title(tr("Save To")).subtitle(tr("Choose a folder on another disk")).activatable(true).build();
    folder.add_suffix(&gtk::Image::from_icon_name("folder-open-symbolic"));
    let layout = adw::ComboRow::builder()
        .title(tr("Arrange"))
        .model(&gtk::StringList::new(&[tr("In original folders"), tr("By file type"), tr("By date")]))
        .build();
    let dups = adw::SwitchRow::builder().title(tr("Skip Duplicates")).subtitle(tr("Save files with identical content only once")).active(true).build();
    group.add(&folder);
    group.add(&layout);
    group.add(&dups);
    let page = adw::PreferencesPage::new();
    page.add(&group);
    let go = gtk::Button::builder().label(tr("Recover")).sensitive(false).css_classes(["suggested-action"]).build();
    let cancel = gtk::Button::builder().label(tr("Cancel")).build();
    let bar = adw::HeaderBar::builder().show_start_title_buttons(false).show_end_title_buttons(false).build();
    bar.set_title_widget(Some(&adw::WindowTitle::new(
        &if files.len() == 1 { tr("Recover 1 File").to_string() } else { trf!("Recover {} Files", files.len()) },
        &human_size(total),
    )));
    bar.pack_start(&cancel);
    bar.pack_end(&go);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&bar);
    view.set_content(Some(&page));
    let dialog = adw::Dialog::builder().title(tr("Recover")).content_width(480).child(&view).build();
    cancel.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));

    let target: Rc<RefCell<Option<PathBuf>>> = Rc::default();
    folder.connect_activated(glib::clone!(
        #[strong]
        ui,
        #[strong]
        src,
        #[strong]
        target,
        #[weak]
        go,
        move |row| {
            let (row, src, target) = (row.clone(), src.clone(), target.clone());
            gtk::FileDialog::builder().title(tr("Save Recovered Files To")).build().select_folder(
                Some(&ui.window),
                gio::Cancellable::NONE,
                move |r| {
                    let Some(p) = r.ok().and_then(|f| f.path()) else { return };
                    let free = device::free_space(&p);
                    let problem = if device::on_same_disk(&src.path, &p) {
                        Some(tr("This folder is on the disk you are recovering from. Saving here would destroy the files you want back.").into())
                    } else {
                        free.filter(|&f| f <= total).map(|f| trf!("Only {} free, {} needed.", human_size(f), human_size(total)))
                    };
                    let text = match (&problem, free) {
                        (Some(e), _) => format!("{}\n{e}", p.display()),
                        (None, Some(f)) => trf!("{} ({} free)", p.display(), human_size(f)),
                        _ => p.display().to_string(),
                    };
                    row.set_subtitle(&glib::markup_escape_text(&text));
                    if problem.is_some() { row.add_css_class("error") } else { row.remove_css_class("error") }
                    go.set_sensitive(problem.is_none());
                    target.replace(Some(p));
                },
            );
        }
    ));
    let files = RefCell::new(Some(files));
    go.connect_clicked(glib::clone!(
        #[strong]
        ui,
        #[weak]
        dialog,
        move |_| {
            let (Some(dest), Some(files)) = (target.borrow().clone(), files.take()) else { return };
            let opts = RecoverOptions {
                layout: [Layout::Folders, Layout::ByType, Layout::ByDate][layout.selected() as usize % 3],
                skip_duplicates: dups.is_active(),
                allow_same_disk: false,
            };
            dialog.force_close();
            run(&ui, src.clone(), files, dest, opts);
        }
    ));
    dialog.present(Some(&ui.window));
}

fn run(ui: &Rc<Ui>, src: Arc<Source>, files: Vec<FoundFile>, dest: PathBuf, opts: RecoverOptions) {
    let p = ProgressDialog::new(ui, tr("Recovering Files"));
    let (count, total) = (files.len(), files.iter().map(|f| f.size).sum::<u64>());
    let (tx, rx) = async_channel::bounded(4);
    let (ctrl, out) = (p.ctrl.clone(), dest.clone());
    let job = gio::spawn_blocking(move || {
        let refs: Vec<&FoundFile> = files.iter().collect();
        recover(&src, &refs, &out, &opts, &ctrl, &mut |n, b| {
            let _ = tx.try_send((n, b));
        })
    });
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        while let Ok((n, bytes)) = rx.recv().await {
            p.bar.set_fraction(bytes as f64 / total.max(1) as f64);
            p.label.set_label(&trf!("{} of {} files · {} of {}", n, count, human_size(bytes), human_size(total)));
        }
        let r = job.await;
        p.close().await;
        match r {
            Ok(Ok(r)) => summary(&ui, r, dest),
            Ok(Err(e)) => ui.error(tr("Recovery Failed"), &e),
            Err(_) => ui.error(tr("Recovery Failed"), &anyhow::anyhow!(tr("internal error"))),
        }
    });
}

fn summary(ui: &Rc<Ui>, r: RecoverReport, dest: PathBuf) {
    let mut t = trf!("{} files, {}, saved to {}.", r.recovered, human_size(r.bytes), dest.display());
    if r.duplicates > 0 {
        t += &("\n".to_string() + &trf!("{} duplicates were left out.", r.duplicates));
    }
    if !r.failed.is_empty() {
        t += &("\n".to_string() + &trf!("{} files could not be saved.", r.failed.len()));
    }
    t += &("\n\n".to_string() + &trf!("Details and checksums are in {}.", r.report_path.file_name().unwrap_or_default().to_string_lossy()));
    let title = if r.cancelled { tr("Recovery Stopped") } else { tr("Files Recovered") };
    let d = adw::AlertDialog::new(Some(title), Some(&t));
    d.add_responses(&[("close", tr("_Close")), ("open", tr("_Show Files"))]);
    d.set_response_appearance("open", adw::ResponseAppearance::Suggested);
    d.set_close_response("close");
    let u = ui.clone();
    d.connect_response(Some("open"), move |_, _| {
        gtk::FileLauncher::new(Some(&gio::File::for_path(&dest))).launch(Some(&u.window), gio::Cancellable::NONE, |_| {});
    });
    d.present(Some(&ui.window));
}
