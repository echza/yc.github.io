mod home;
mod item;
mod media;
mod options;
mod preview;
mod recover;
mod results;
mod ui;

use adw::prelude::*;

pub const APP_ID: &str = "io.github.echza.Salvor";

const CSS: &str = "
.chance { font-size: smaller; font-weight: bold; padding: 1px 8px; border-radius: 99px; }
.chance.high { color: @success_color; background: alpha(@success_color, .15); }
.chance.medium { color: @accent_color; background: alpha(@accent_color, .15); }
.chance.low { color: @warning_color; background: alpha(@warning_color, .15); }
.chance.lost { color: @error_color; background: alpha(@error_color, .15); }
.preview-frame { background: alpha(currentColor, .05); border-radius: 12px; }
.preview-text { font-size: smaller; padding: 12px; background: none; }
columnview.files > listview > row > cell { padding: 4px 8px; }
";

fn main() -> gtk::glib::ExitCode {
    salvor_core::i18n::init();
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    app.connect_startup(|_| {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        if let Some(d) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&d, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
    });
    app.connect_activate(|app| {
        match app.active_window() {
            Some(w) => w.present(),
            None => ui::Ui::new(app).window.present(),
        };
    });
    // `salvor disk.img` or `salvor scan.salvor`
    app.connect_open(|app, files, _| {
        let ui = ui::Ui::new(app);
        ui.window.present();
        if let Some(p) = files.first().and_then(|f| f.path()) {
            ui.open_path(&p);
        }
    });
    app.run()
}
