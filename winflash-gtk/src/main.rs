//! GTK front end.

use gtk::prelude::*;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use winflash::engine::{self, Event, Failure, Options, Phase, Session};
use winflash::hw::Hardware;
use winflash::image::BiosInfo;
use winflash::sim::{sample_image, Simulator};
use winflash::strings::{Msg, Strings};

const USAGE: &str = "\
Usage: winflash-gtk [OPTIONS] [BIOS-FILE]

Without --hardware or --simulate the program only shows what is in a file.

  --hardware          talk to this computer's firmware (root, bsitf module)
  --simulate[=ROM]    use a simulated computer, optionally with this ROM dump
  --inspect           print information about BIOS-FILE and exit; with --hardware
                      or --simulate also run every check short of flashing
  --backup-dir DIR    where to save the installed BIOS (default: .)
  --ini FILE          take translations from an original WinFlash.ini
  --write-samples DIR create sample files for --simulate and exit
Original switches, also accepted as /NODATE and so on:
  --nodate            allow a BIOS that is not newer
  --force             also allow a BIOS for another model
  --nodefault         ask the BIOS not to load CMOS defaults
  --norb              do not restart afterwards
  --nowmsg            skip the warning when BIOS-FILE is given
  --novender          set the vendor flag in the request to the firmware";

#[derive(Clone, PartialEq)]
enum Mode {
    Inspect,
    Simulate(Option<PathBuf>),
    Hardware,
}

struct Args {
    mode: Mode,
    file: Option<PathBuf>,
    print: bool,
    ini: Option<PathBuf>,
    samples: Option<PathBuf>,
    opts: Options,
}

fn parse_args(argv: impl Iterator<Item = std::ffi::OsString>) -> Result<Args, String> {
    let mut a = Args {
        mode: Mode::Inspect,
        file: None,
        print: false,
        ini: None,
        samples: None,
        opts: Options { backup_dir: Some(".".into()), ..Default::default() },
    };
    let mut it = argv;
    while let Some(raw) = it.next() {
        let s = raw.to_string_lossy().into_owned();
        // `/NODATE`; an existing file of that name would need `./`.
        let name = match s.strip_prefix('/') {
            Some(w) if ["NODATE", "FORCE", "NODEFAULT", "NORB", "NOWMSG", "NOVENDER"]
                .contains(&w.to_uppercase().as_str()) => format!("--{}", w.to_lowercase()),
            _ => s.clone(),
        };
        let mut value = || it.next().map(PathBuf::from).ok_or(format!("{name} needs a value"));
        match name.as_str() {
            "-h" | "--help" => return Err(String::new()),
            "--hardware" => a.mode = Mode::Hardware,
            "--simulate" => a.mode = Mode::Simulate(None),
            "--inspect" => a.print = true,
            "--backup-dir" => a.opts.backup_dir = Some(value()?),
            "--ini" => a.ini = Some(value()?),
            "--write-samples" => a.samples = Some(value()?),
            "--nodate" => a.opts.no_date = true,
            "--force" => a.opts.force = true,
            "--nodefault" => a.opts.no_default = true,
            "--norb" => a.opts.no_reboot = true,
            "--nowmsg" => a.opts.no_warning = true,
            "--novender" => a.opts.no_vendor = true,
            n if n.starts_with("--simulate=") => a.mode = Mode::Simulate(Some(n[11..].into())),
            n if n.starts_with('-') => return Err(format!("unknown option {n}")),
            _ if a.file.is_some() => return Err("more than one file given".into()),
            _ => a.file = Some(raw.into()),
        }
    }
    Ok(a)
}

fn failure_text(st: &Strings, f: &Failure) -> String {
    let d = if f.detail.is_empty() { String::new() } else { format!("\n{}", f.detail) };
    format!("{}{d}\n(code {:#x})", st.get(f.msg).trim_end(), f.code)
}

/// True unless mains adapters exist and all of them are offline.
fn on_ac_power() -> bool {
    let read = |p: &Path, f: &str| std::fs::read_to_string(p.join(f)).unwrap_or_default();
    let mains: Vec<bool> = std::fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| read(&e.path(), "type").trim() == "Mains")
        .map(|e| read(&e.path(), "online").trim() == "1")
        .collect();
    mains.is_empty() || mains.contains(&true)
}

/// Blocks sleep, shutdown and the lid switch through logind while it is held
/// (the original changed the power scheme and swallowed the power button).
fn inhibit() -> Result<std::os::fd::OwnedFd, String> {
    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).map_err(|e| e.to_string())?;
    let args = (
        "shutdown:sleep:idle:handle-power-key:handle-suspend-key:handle-lid-switch",
        "winflash-gtk",
        "Updating the BIOS",
        "block",
    );
    let (reply, fds) = bus
        .call_with_unix_fd_list_sync(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "Inhibit",
            Some(&args.to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5000,
            gio::UnixFDList::NONE,
            gio::Cancellable::NONE,
        )
        .map_err(|e| e.to_string())?;
    let handle = reply.child_value(0).get::<glib::variant::Handle>().ok_or("unexpected reply")?;
    fds.ok_or("no descriptor in reply")?.get(handle.0).map_err(|e| e.to_string())
}

struct Info {
    group: gtk::Frame,
    rows: Vec<gtk::Label>,
}

fn info_group(title: &str, names: &[&str]) -> Info {
    let grid = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(4)
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(12)
        .margin_end(12)
        .build();
    let rows = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let key = gtk::Label::builder().label(*n).xalign(0.0).width_chars(11).css_classes(["dim-label"]).build();
            let val = gtk::Label::builder()
                .label("–")
                .xalign(0.0)
                .hexpand(true)
                .selectable(true)
                .focusable(false)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            grid.attach(&key, 0, i as i32, 1, 1);
            grid.attach(&val, 1, i as i32, 1, 1);
            val
        })
        .collect();
    let group = gtk::Frame::builder().label(title).child(&grid).build();
    Info { group, rows }
}

struct Ui {
    window: gtk::ApplicationWindow,
    rom: Info,
    img: Info,
    bars: [gtk::ProgressBar; 3],
    bar_grid: gtk::Grid,
    message: gtk::Label,
    log: gtk::TextBuffer,
    open: gtk::Button,
    flash: gtk::Button,
    exit: gtk::Button,
    strings: Strings,
    mode: Mode,
    opts: Options,
    file: RefCell<Vec<u8>>,
    session: RefCell<Option<Session>>,
    busy: Cell<bool>,
    dirty: Cell<bool>,
    /// Exit status, and "restart when leaving".
    done: Rc<Cell<bool>>,
    power_off: Cell<bool>,
}

impl Ui {
    fn build(app: &gtk::Application, args: &Args, strings: Strings, done: Rc<Cell<bool>>) -> Rc<Self> {
        let t = |m| strings.get(m).to_owned();
        let rom = info_group(&t(Msg::RomInfo), &[&t(Msg::RomType), &t(Msg::Model), &t(Msg::Version), &t(Msg::Date)]);
        let img = info_group(&t(Msg::ImageInfo), &[&t(Msg::FileName), &t(Msg::Model), &t(Msg::Version), &t(Msg::Date)]);

        let bar_grid = gtk::Grid::builder().column_spacing(12).row_spacing(6).build();
        let bars = [Msg::Erase, Msg::Flash, Msg::Verify].map(|_| {
            gtk::ProgressBar::builder().show_text(true).text("0%").hexpand(true).build()
        });
        for (i, m) in [Msg::Erase, Msg::Flash, Msg::Verify].into_iter().enumerate() {
            let l = gtk::Label::builder().label(t(m)).xalign(0.0).width_chars(11).build();
            bar_grid.attach(&l, 0, i as i32, 1, 1);
            bar_grid.attach(&bars[i], 1, i as i32, 1, 1);
        }

        let message = gtk::Label::builder()
            .xalign(0.0)
            .yalign(0.0)
            .wrap(true)
            .selectable(true)
            .focusable(false)
            .height_request(72)
            .build();
        let log = gtk::TextBuffer::new(None);
        let view = gtk::TextView::builder().buffer(&log).editable(false).monospace(true).cursor_visible(false).build();
        let scroll = gtk::ScrolledWindow::builder().child(&view).min_content_height(110).build();
        let details = gtk::Expander::builder().label("Details").child(&scroll).build();

        let open = gtk::Button::with_mnemonic("_Open…");
        let flash = gtk::Button::builder()
            .label("_Flash")
            .use_underline(true)
            .sensitive(false)
            .css_classes(["destructive-action"])
            .visible(args.mode != Mode::Inspect)
            .build();
        let exit = gtk::Button::with_mnemonic("E_xit");
        let buttons = gtk::Box::builder().spacing(8).build();
        let spacer = gtk::Box::builder().hexpand(true).build();
        buttons.append(&open);
        buttons.append(&spacer);
        buttons.append(&flash);
        buttons.append(&exit);

        let mode = match &args.mode {
            Mode::Inspect => "Inspection only: this window cannot change the BIOS",
            Mode::Simulate(_) => "Simulation: no real firmware is touched",
            Mode::Hardware => "Connected to this computer's firmware",
        };
        let banner = gtk::Label::builder().label(mode).css_classes(["mode"]).build();
        if args.mode == Mode::Hardware {
            banner.add_css_class("live");
        }

        let page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(16)
            .margin_end(16)
            .build();
        page.append(&banner);
        if args.mode != Mode::Inspect {
            page.append(&rom.group);
        }
        page.append(&img.group);
        if args.mode != Mode::Inspect {
            page.append(&bar_grid);
        }
        page.append(&message);
        page.append(&details);
        page.append(&buttons);

        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("WinFlash GTK")
            .default_width(480)
            .child(&page)
            .build();
        let ui = Rc::new(Self {
            window, rom, img, bars, bar_grid, message, log, open, flash, exit, strings,
            mode: args.mode.clone(),
            opts: args.opts.clone(),
            file: Default::default(),
            session: Default::default(),
            busy: Cell::new(false),
            dirty: Cell::new(false),
            done,
            power_off: Cell::new(false),
        });
        ui.connect();
        ui
    }

    fn connect(self: &Rc<Self>) {
        let ui = self.clone();
        self.open.connect_clicked(move |_| {
            let ui = ui.clone();
            glib::spawn_future_local(async move { ui.browse().await });
        });
        let ui = self.clone();
        self.flash.connect_clicked(move |_| {
            let ui = ui.clone();
            glib::spawn_future_local(async move { ui.start_flash().await });
        });
        let ui = self.clone();
        self.exit.connect_clicked(move |_| ui.window.close());
        let ui = self.clone();
        self.window.connect_close_request(move |_| {
            if ui.busy.get() {
                return glib::Propagation::Stop;
            }
            if ui.dirty.get() {
                let ui = ui.clone();
                glib::spawn_future_local(async move {
                    let msg = "The BIOS is erased or incomplete";
                    let d = "If you leave now, this computer will probably not start again. Stay and click Flash to retry.";
                    if ui.ask(msg, d, "Leave anyway").await {
                        ui.dirty.set(false);
                        ui.window.close();
                    }
                });
                return glib::Propagation::Stop;
            }
            ui.finish();
            glib::Propagation::Proceed
        });
    }

    fn finish(&self) {
        let hardware = self.session.take().is_some_and(|s| s.is_hardware()); // leaves flash mode
        if self.done.get() && hardware && !self.opts.no_reboot {
            let verb = if self.power_off.get() { "poweroff" } else { "reboot" };
            if let Err(e) = std::process::Command::new("systemctl").arg(verb).spawn() {
                eprintln!("systemctl {verb}: {e}");
            }
        }
    }

    async fn ask(&self, msg: &str, detail: &str, yes: &str) -> bool {
        let d = gtk::AlertDialog::builder()
            .modal(true)
            .message(msg)
            .detail(detail)
            .buttons(["Cancel", yes])
            .cancel_button(0)
            .default_button(0)
            .build();
        d.choose_future(Some(&self.window)).await == Ok(1)
    }

    fn say(&self, text: &str) {
        self.message.set_text(text);
    }

    fn note(&self, text: &str) {
        let mut end = self.log.end_iter();
        self.log.insert(&mut end, &format!("{text}\n"));
    }

    fn show(info: &Info, first: &str, b: Option<&BiosInfo>) {
        let v = |f: fn(&BiosInfo) -> &str| b.map(f).filter(|s| !s.is_empty()).unwrap_or("–").to_owned();
        let model = v(|b| b.model.trim_end());
        for (l, s) in info.rows.iter().zip([first, &model, &v(|b| &b.version), &v(|b| &b.date)]) {
            l.set_text(s);
        }
    }

    async fn browse(self: Rc<Self>) {
        let title = self.strings.get(Msg::Browse);
        let d = gtk::FileDialog::builder().modal(true).title(title).build();
        if let Ok(f) = d.open_future(Some(&self.window)).await {
            if let Some(p) = f.path() {
                self.load(&p).await;
            }
        }
    }

    async fn load(&self, path: &Path) {
        self.session.replace(None); // leaves flash mode before starting over
        self.flash.set_sensitive(false);
        Self::show(&self.rom, "–", None);
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        Self::show(&self.img, &name, None);
        self.img.rows[0].set_tooltip_text(path.to_str());
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) => return self.say(&format!("{}{name}: {e}", self.strings.get(Msg::UnfoundedFile))),
        };
        self.note(&format!("Opened {} ({} bytes)", path.display(), data.len()));
        let info = engine::inspect(&data);
        if let Ok((p, i)) = &info {
            Self::show(&self.img, &name, Some(i));
            self.note(&format!(
                "Image {:#x}, capsule header {:#x}, boot block {:#x} at {:#x}, {} preserved region(s)",
                p.image.len(), p.capsule_header.len(), i.boot_block.len, i.boot_block.addr, i.preserve.len()
            ));
        }
        if self.mode == Mode::Inspect {
            return match info {
                Ok(_) => self.say("This file contains a readable BIOS image."),
                Err(f) => self.say(&failure_text(&self.strings, &f)),
            };
        }

        // Firmware calls can take a while; keep them off the main loop.
        self.busy.set(true);
        self.open.set_sensitive(false);
        self.exit.set_sensitive(false);
        self.say("Reading the installed BIOS…");
        let (mode, opts) = (self.mode.clone(), self.opts.clone());
        let r = gio::spawn_blocking(move || connect_firmware(&mode, &data, opts).map(|s| (s, data))).await;
        self.busy.set(false);
        self.open.set_sensitive(true);
        self.exit.set_sensitive(true);
        match r {
            Ok(Ok((s, data))) => {
                Self::show(&self.rom, &s.rom_type, Some(&s.current));
                Self::show(&self.img, &name, Some(&s.new));
                let ok = self.strings.get(Msg::FormatConfirmed);
                match s.warning {
                    Some(w) => self.say(&format!("{}\n{ok}", self.strings.get(w))),
                    None => self.say(ok),
                }
                // The firmware can ask for an interface without progress bars.
                self.bar_grid.set_visible(s.ecsr & 1 == 0);
                self.power_off.set(s.ecsr & 2 != 0);
                self.file.replace(data);
                self.session.replace(Some(s));
                self.flash.set_sensitive(true);
            }
            Ok(Err(f)) => self.say(&failure_text(&self.strings, &f)),
            Err(_) => self.say("Internal error while reading the firmware."),
        }
    }

    async fn start_flash(self: Rc<Self>) {
        let hardware = self.mode == Mode::Hardware;
        if hardware && !self.dirty.get() && !on_ac_power() {
            return self.say(self.strings.get(Msg::PowerPrerequisite));
        }
        if !self.dirty.get() && !self.ask("Update the BIOS?", self.strings.get(Msg::Reconfirm), "Update").await {
            return;
        }
        // The dialog ran the main loop; the session may have gone.
        let Some(mut session) = self.session.take() else { return };
        self.busy.set(true);
        for b in [&self.open, &self.flash, &self.exit] {
            b.set_sensitive(false);
        }
        self.window.set_deletable(false);
        let guard = hardware.then(inhibit);
        if let Some(Err(e)) = &guard {
            self.note(&format!("Could not block sleep and shutdown: {e}"));
        }

        let (tx, rx) = async_channel::unbounded();
        let worker = gio::spawn_blocking(move || {
            let r = session.flash(&|e| drop(tx.send_blocking(e)));
            (session, r)
        });
        self.say(self.strings.get(Msg::Updating));
        while let Ok(e) = rx.recv().await {
            match e {
                Event::Phase(p) => self.note(&format!("{p:?}")),
                Event::Log(s) => self.note(&s),
                Event::Progress(p, f) => {
                    let bar = &self.bars[match p { Phase::Erase => 0, Phase::Flash => 1, Phase::Verify => 2 }];
                    bar.set_fraction(f);
                    bar.set_text(Some(&format!("{:.0}%", f * 100.0)));
                }
            }
        }
        let result = worker.await;
        drop(guard);
        self.busy.set(false);
        self.window.set_deletable(true);
        self.exit.set_sensitive(true);
        let Ok((session, r)) = result else {
            // The worker panicked, so nothing is known about the ROM.
            self.dirty.set(true);
            return self.say("Internal error during the update. Do not turn the computer off.");
        };
        self.dirty.set(session.dirty && hardware);
        match r {
            Ok(()) => {
                self.done.set(true);
                if hardware {
                    self.save_recovery_copy(&session);
                }
                let m = if self.power_off.get() { Msg::Shutdown } else { Msg::Reboot };
                let text = self.strings.get(m);
                self.say(if !hardware {
                    "Simulated update finished."
                } else if self.opts.no_reboot {
                    "The BIOS was updated. Restart the computer to use it."
                } else {
                    text
                });
            }
            Err(f) => {
                let retry = self.strings.get(Msg::Retry);
                self.say(&format!("{}\n{retry}", failure_text(&self.strings, &f)));
                self.flash.set_sensitive(true);
                self.open.set_sensitive(!session.dirty);
            }
        }
        self.session.replace(Some(session));
    }

    fn save_recovery_copy(&self, s: &Session) {
        let r = engine::find_esp()
            .ok_or_else(|| std::io::Error::other("no mounted EFI system partition"))
            .and_then(|esp| engine::copy_to_esp(&self.file.borrow(), &s.new.model, &esp));
        match r {
            Ok(p) => self.note(&format!("Recovery copy: {}", p.display())),
            Err(e) => self.note(&format!("No recovery copy was made: {e}")),
        }
    }
}

fn connect_firmware(mode: &Mode, file: &[u8], opts: Options) -> Result<Session, Failure> {
    let bad = |e: String| Failure::new(0x6c, Msg::DefaultError, e);
    match mode {
        Mode::Hardware => Session::open(Box::new(Hardware::open()?), file, opts),
        Mode::Simulate(rom) => {
            let rom = match rom {
                Some(p) => std::fs::read(p).map_err(|e| bad(format!("{}: {e}", p.display())))?,
                None => sample_old(),
            };
            let opts = Options { backup_dir: None, ..opts };
            Session::open(Box::new(Simulator::new(rom).map_err(bad)?), file, opts)
        }
        Mode::Inspect => unreachable!("no firmware in this mode"),
    }
}

fn sample_old() -> Vec<u8> {
    sample_image("SIMBOOK", "0204", "03/20/2012", 0x11, false)
}

fn print_info(path: &Path) -> Result<(), String> {
    let d = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (p, i) = engine::inspect(&d).map_err(|f| failure_text(&Strings::default(), &f))?;
    println!("Model:         {}\nVersion:       {}\nDate:          {}", i.model.trim_end(), i.version, i.date);
    println!("Image:         {:#x} bytes\nCapsule:       {:#x} bytes of header", p.image.len(), p.capsule_header.len());
    println!("Boot block:    {:#x} bytes at {:#010x}", i.boot_block.len, i.boot_block.addr);
    for (n, list) in [("Preserved", &i.preserve), ("Not verified", &i.verify_ignore)] {
        for r in list {
            println!("{:<14} {:#x} bytes at {:#010x}", format!("{n}:"), r.len, r.addr);
        }
    }
    Ok(())
}

fn main() -> glib::ExitCode {
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(a) => a,
        Err(e) if e.is_empty() => {
            println!("{USAGE}");
            return glib::ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("winflash-gtk: {e}\n\n{USAGE}");
            return glib::ExitCode::from(2);
        }
    };
    let report = |r: Result<(), String>| match r {
        Ok(()) => glib::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("winflash-gtk: {e}");
            glib::ExitCode::FAILURE
        }
    };
    if let Some(dir) = &args.samples {
        let new = sample_image("SIMBOOK", "0310", "01/05/2013", 0x77, false);
        return report(
            std::fs::create_dir_all(dir)
                .and_then(|_| std::fs::write(dir.join("installed.rom"), sample_old()))
                .and_then(|_| std::fs::write(dir.join("update.bin"), new))
                .map_err(|e| e.to_string()),
        );
    }
    if args.print {
        let run = |p: &Path| {
            print_info(p)?;
            if args.mode == Mode::Inspect {
                return Ok(());
            }
            let d = std::fs::read(p).map_err(|e| e.to_string())?;
            let s = connect_firmware(&args.mode, &d, args.opts.clone())
                .map_err(|f| failure_text(&Strings::default(), &f))?;
            println!(
                "\nInstalled:     {} {} {}\nROM:           {} ({:#x} bytes)\nResult:        suitable",
                s.current.model.trim_end(), s.current.version, s.current.date, s.rom_type, s.rom_size
            );
            Ok(())
        };
        return report(args.file.as_deref().ok_or("--inspect needs a file".into()).and_then(run));
    }

    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().filter_map(|v| std::env::var(v).ok()).find(|v| !v.is_empty());
    let strings = args.ini.as_deref().map_or_else(Strings::default, |p| {
        Strings::load(p, locale.as_deref().unwrap_or("en")).unwrap_or_else(|e| {
            eprintln!("winflash-gtk: {}: {e}", p.display());
            Strings::default()
        })
    });

    // Only the kernel device enforces a single instance, so keep GTK out of it.
    let app = gtk::Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
    let done = Rc::new(Cell::new(false));
    let state = RefCell::new(Some((args, strings)));
    let done2 = done.clone();
    app.connect_activate(move |app| {
        let Some((args, strings)) = state.take() else { return };
        let css = gtk::CssProvider::new();
        css.load_from_data(
            ".mode { padding: 6px 12px; border-radius: 6px; background: alpha(@theme_fg_color, 0.08); }
             .mode.live { background: #b5161e; color: white; font-weight: bold; }
             frame > label { font-weight: bold; }",
        );
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().expect("a display"),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let ui = Ui::build(app, &args, strings, done2.clone());
        ui.say(ui.strings.get(if args.mode == Mode::Inspect { Msg::Browse } else { Msg::Reminder }));
        ui.window.present();
        if let Some(f) = args.file.clone() {
            glib::spawn_future_local(async move {
                let warn = args.mode == Mode::Hardware && !args.opts.no_warning;
                if warn && !ui.ask("Update the BIOS?", ui.strings.get(Msg::Reminder), "Continue").await {
                    return ui.window.close();
                }
                ui.load(&f).await;
            });
        }
    });
    let inspect_only = !std::env::args().any(|a| a == "--hardware" || a.starts_with("--simulate"));
    let code = app.run_with_args::<&str>(&[]);
    if code == glib::ExitCode::SUCCESS && !done.get() && !inspect_only {
        return glib::ExitCode::FAILURE; // like the original: 0 only after an update
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(a: &[&str]) -> Result<Args, String> {
        parse_args(a.iter().map(|s| s.into()))
    }

    #[test]
    fn arguments() {
        let a = parse(&["/NoDate", "/FORCE", "/tmp/x.bin", "--simulate=r"]).unwrap();
        assert!(a.opts.no_date && a.opts.force && !a.opts.no_reboot);
        assert_eq!(a.file, Some("/tmp/x.bin".into()));
        assert!(a.mode == Mode::Simulate(Some("r".into())));
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["a", "b"]).is_err());
        assert!(parse(&[]).unwrap().mode == Mode::Inspect);
    }
}
