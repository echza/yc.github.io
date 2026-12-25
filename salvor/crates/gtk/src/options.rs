//! What to search for, and how thoroughly.

use crate::results;
use crate::ui::Ui;
use adw::prelude::*;
use gtk::glib;
use salvor_core::custom::{self, Signature};
use salvor_core::device::Device;
use salvor_core::model::Category;
use salvor_core::scan::{Mode, Options};
use salvor_core::source::Source;
use salvor_core::util::human_size;
use std::rc::Rc;
use std::sync::Arc;

fn user_signatures() -> (Vec<Signature>, String) {
    let path = glib::user_config_dir().join("salvor/signatures.sig");
    match std::fs::read_to_string(&path) {
        Ok(t) => match custom::parse(&t) {
            Ok(s) => {
                let n = s.len();
                (s, format!("{n} loaded from {}", path.display()))
            }
            Err(e) => (Vec::new(), format!("Ignored: {e:#}")),
        },
        Err(_) => (Vec::new(), format!("None. Add your own in {}", path.display())),
    }
}

pub fn page(ui: &Rc<Ui>, src: Arc<Source>, device: Option<Device>) -> adw::NavigationPage {
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    let prefs = adw::PreferencesPage::new();

    let name = src.path.display().to_string();
    let head = adw::PreferencesGroup::builder()
        .title(glib::markup_escape_text(&name))
        .description(human_size(src.size))
        .build();
    if let Some(d) = &device {
        let mounted = d.mount.is_some() || d.partitions.iter().any(|p| p.mount.is_some());
        let warn = |title: &str, text: &str| {
            let r = adw::ActionRow::builder().title(title).subtitle(text).build();
            r.add_prefix(&gtk::Image::builder().icon_name("dialog-warning-symbolic").css_classes(["warning"]).build());
            head.add(&r);
        };
        if mounted {
            warn("This Disk Is in Use", "Programs may overwrite deleted files at any moment. If possible, unmount it, or search it from another system.");
        }
        if d.trim && !d.rotational {
            warn(
                "This Drive Can Erase Deleted Files by Itself",
                "Solid state drives usually blank deleted data within minutes (TRIM). No software can bring that back. Files marked as blank in the results are affected.",
            );
        }
    }
    prefs.add(&head);

    let mode = adw::PreferencesGroup::builder().title("Method").build();
    let deep = gtk::CheckButton::builder().active(true).valign(gtk::Align::Center).build();
    let quick = gtk::CheckButton::builder().group(&deep).valign(gtk::Align::Center).build();
    for (b, t, s) in [
        (&deep, "Deep Scan", "Reads every sector. Needed after formatting, for lost partitions and damaged disks. Can take hours on large disks; results appear while it runs."),
        (&quick, "Quick Scan", "Reads the file system only. Takes seconds, for files deleted recently from a working disk."),
    ] {
        let r = adw::ActionRow::builder().title(t).subtitle(s).activatable_widget(b).build();
        r.add_prefix(b);
        mode.add(&r);
    }
    prefs.add(&mode);

    let kinds = adw::PreferencesGroup::builder().title("File Types").description("Fewer types mean fewer unwanted results.").build();
    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(6)
        .min_children_per_line(2)
        .column_spacing(6)
        .row_spacing(6)
        .homogeneous(true)
        .build();
    let toggles: Vec<gtk::ToggleButton> =
        Category::ALL.iter().map(|c| gtk::ToggleButton::builder().label(c.label()).active(true).build()).collect();
    toggles.iter().for_each(|t| flow.append(t));
    kinds.add(&flow);
    prefs.add(&kinds);

    let adv = adw::PreferencesGroup::builder().title("Details").build();
    let existing = adw::SwitchRow::builder()
        .title("Include Existing Files")
        .subtitle("Also list files that are not deleted, for example to copy everything off a failing disk")
        .build();
    let partial = adw::SwitchRow::builder()
        .title("Keep Damaged Files")
        .subtitle("List files of which only the beginning is readable")
        .active(true)
        .build();
    let step = adw::ComboRow::builder()
        .title("Search Grid")
        .subtitle("Positions at which files may start")
        .model(&gtk::StringList::new(&["Every sector (512 bytes)", "Every 4 KiB block, fewer false hits"]))
        .build();
    let (sigs, text) = user_signatures();
    let custom = adw::ActionRow::builder().title("Custom Signatures").subtitle(glib::markup_escape_text(&text)).build();
    adv.add(&existing);
    adv.add(&partial);
    adv.add(&step);
    adv.add(&custom);
    prefs.add(&adv);
    deep.connect_toggled(glib::clone!(
        #[weak]
        partial,
        #[weak]
        step,
        move |d| {
            partial.set_sensitive(d.is_active());
            step.set_sensitive(d.is_active());
        }
    ));

    let start = gtk::Button::builder()
        .label("Start Scan")
        .css_classes(["pill", "suggested-action"])
        .halign(gtk::Align::Center)
        .margin_top(12)
        .margin_bottom(12)
        .build();
    for t in &toggles {
        let all = toggles.clone();
        t.connect_toggled(glib::clone!(
            #[weak]
            start,
            move |_| start.set_sensitive(all.iter().any(|t| t.is_active()))
        ));
    }
    start.connect_clicked(glib::clone!(
        #[strong]
        ui,
        move |_| {
            let mut o = Options::new(if deep.is_active() { Mode::Deep } else { Mode::Quick }, &src);
            o.include_existing = existing.is_active();
            o.keep_partial = partial.is_active();
            o.step = [512, 4096][step.selected() as usize % 2];
            o.categories = Category::ALL.into_iter().zip(&toggles).filter(|(_, t)| t.is_active()).map(|(c, _)| c).collect();
            o.custom = sigs.clone();
            results::start(&ui, src.clone(), o, None);
        }
    ));
    view.add_bottom_bar(&start);
    view.set_content(Some(&prefs));
    adw::NavigationPage::builder().title("Scan Options").child(&view).build()
}
