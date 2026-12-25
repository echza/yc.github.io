use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use salvor_core::model::{Category, Chance, Ctrl, FoundFile};
use salvor_core::recover::{recover, Layout, RecoverOptions};
use salvor_core::scan::{self, Event, Mode, Options, ScanResult};
use salvor_core::source::Source;
use salvor_core::util::{format_time, human_size, human_time};
use salvor_core::{custom, device, image, partition, session};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

/// Recover deleted and formatted files. Sources are only ever read.
#[derive(Parser)]
#[command(name = "salvor-cli", version)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List disks and partitions
    Devices,
    /// Search a disk, partition or image file
    Scan {
        source: PathBuf,
        /// Only read file system metadata (seconds instead of hours)
        #[arg(long)]
        quick: bool,
        /// Examine only this partition number
        #[arg(long)]
        partition: Option<u32>,
        /// Also list files that are not deleted
        #[arg(long)]
        existing: bool,
        /// Drop damaged files found by content
        #[arg(long)]
        no_partial: bool,
        /// Limit to these kinds of files
        #[arg(long, value_enum, value_delimiter = ',')]
        only: Vec<Kind>,
        /// Bytes between tested positions
        #[arg(long, default_value_t = 512)]
        step: u64,
        /// File with extra signatures (photorec.sig syntax)
        #[arg(long)]
        signatures: Option<PathBuf>,
        /// Save the result here for `list`, `recover` or a later --resume
        #[arg(long, short)]
        session: Option<PathBuf>,
        /// Continue the interrupted scan in --session
        #[arg(long, requires = "session")]
        resume: bool,
        /// Recover everything found into this folder right away
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Show the files of a saved session
    List {
        session: PathBuf,
        #[command(flatten)]
        filter: Filter,
    },
    /// Save files of a session to a folder on another disk
    Recover {
        session: PathBuf,
        output: PathBuf,
        #[command(flatten)]
        filter: Filter,
        #[arg(long, value_enum, default_value = "folders")]
        layout: LayoutArg,
        #[arg(long)]
        keep_duplicates: bool,
        /// Write to the scanned disk itself. This destroys recoverable data.
        #[arg(long)]
        allow_same_disk: bool,
    },
    /// Copy a (failing) disk to an image file, to recover from the copy
    Image { source: PathBuf, output: PathBuf },
}

#[derive(clap::Args)]
struct Filter {
    /// Case-insensitive text in path or name
    #[arg(long)]
    name: Option<String>,
    #[arg(long, value_enum, value_delimiter = ',')]
    only: Vec<Kind>,
    /// Lowest acceptable recovery chance
    #[arg(long, value_enum, default_value = "low")]
    min_chance: ChanceArg,
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Pictures,
    Videos,
    Audio,
    Documents,
    Archives,
    Other,
}

#[derive(Clone, Copy, ValueEnum)]
enum ChanceArg {
    Overwritten,
    Low,
    Medium,
    High,
}

#[derive(Clone, Copy, ValueEnum)]
enum LayoutArg {
    Folders,
    Type,
    Date,
}

fn categories(k: &[Kind]) -> Vec<Category> {
    if k.is_empty() {
        return Category::ALL.to_vec();
    }
    k.iter().map(|k| Category::ALL[*k as usize]).collect()
}

impl Filter {
    fn apply<'a>(&self, files: &'a [FoundFile]) -> Vec<&'a FoundFile> {
        let name = self.name.as_ref().map(|n| n.to_lowercase());
        let cats = categories(&self.only);
        let min = [Chance::Lost, Chance::Low, Chance::Medium, Chance::High][self.min_chance as usize];
        files
            .iter()
            .filter(|f| f.chance >= min && cats.contains(&f.category))
            .filter(|f| name.as_ref().is_none_or(|n| f.full_path().to_lowercase().contains(n)))
            .collect()
    }
}

fn open(path: &Path) -> Result<Source> {
    Source::open(path).map_err(|e| {
        let denied = e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
        if denied { e.context("Reading disks needs root: try again with sudo") } else { e }
    })
}

/// One status line, rewritten in place on a terminal and silent otherwise.
fn status(text: &str) {
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[K{text}");
        let _ = std::io::stderr().flush();
    }
}

fn main() -> Result<()> {
    // Behave like other tools when piped into `head`.
    // SAFETY: called before any thread exists.
    unsafe { signal(SIGPIPE, SIG_DFL) };
    match Args::parse().cmd {
        Cmd::Devices => devices(),
        Cmd::Scan { source, quick, partition, existing, no_partial, only, step, signatures, session, resume, output } => {
            let src = open(&source)?;
            let mut o = Options::new(if quick { Mode::Quick } else { Mode::Deep }, &src);
            if let Some(n) = partition {
                let p = partition::list(&src).into_iter().find(|p| p.number == n).context("no such partition")?;
                (o.start, o.len) = (p.start, p.size);
            }
            o.include_existing = existing;
            o.keep_partial = !no_partial;
            o.categories = categories(&only);
            o.step = step;
            if let Some(s) = signatures {
                o.custom = custom::parse(&std::fs::read_to_string(&s)?)?;
            }
            let mut prev = None;
            if let Some(p) = session.as_ref().filter(|_| resume) {
                let s = session::load(p)?;
                s.verify(&src)?;
                if s.result.finished {
                    bail!("the scan in {} is already complete", p.display());
                }
                o = Options { custom: o.custom, ..s.result.options.clone() };
                prev = Some(s.result);
            }
            let r = run_scan(&src, &o, prev)?;
            summary(&r);
            if !r.finished {
                println!("Stopped after {} of {}", human_size(r.position - o.start), human_size(o.len));
            }
            if let Some(p) = &session {
                session::save(p, &src, &r)?;
                println!("Session saved to {}", p.display());
                if !r.finished {
                    println!("Continue with: --session {} --resume", p.display());
                }
            }
            if ctrl().is_cancelled() {
                return Ok(());
            }
            if let Some(out) = output {
                let files: Vec<_> = r.files.iter().filter(|f| f.chance > Chance::Lost).collect();
                save(&src, &files, &out, &RecoverOptions::default())?;
            } else if session.is_none() {
                print_files(&r.files.iter().collect::<Vec<_>>());
            }
            Ok(())
        }
        Cmd::List { session, filter } => {
            print_files(&filter.apply(&session::load(&session)?.result.files));
            Ok(())
        }
        Cmd::Recover { session, output, filter, layout, keep_duplicates, allow_same_disk } => {
            let s = session::load(&session)?;
            let src = open(&s.source)?;
            s.verify(&src)?;
            let opts = RecoverOptions {
                layout: [Layout::Folders, Layout::ByType, Layout::ByDate][layout as usize],
                skip_duplicates: !keep_duplicates,
                allow_same_disk,
            };
            save(&src, &filter.apply(&s.result.files), &output, &opts)
        }
        Cmd::Image { source, output } => {
            let src = open(&source)?;
            let r = image::create(&src, &output, ctrl(), &mut |d, t, b| {
                status(&format!("{} of {}, unreadable {}", human_size(d), human_size(t), human_size(b)))
            })?;
            status("");
            if !r.finished {
                bail!("stopped; the image is incomplete");
            }
            println!("Copied {}, unreadable {}", human_size(r.copied), human_size(r.bad.total()));
            Ok(())
        }
    }
}

const SIGINT: i32 = 2;
const SIGPIPE: i32 = 13;
const SIG_DFL: usize = 0;

extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

static CTRL: OnceLock<Ctrl> = OnceLock::new();

extern "C" fn interrupted(_: i32) {
    // Only an atomic store and `signal`, both allowed in a handler.
    if let Some(c) = CTRL.get() {
        c.cancel();
    }
    // A second Ctrl+C ends the program at once.
    unsafe { signal(SIGINT, SIG_DFL) };
}

/// Control for the running operation; Ctrl+C stops it in an orderly way.
fn ctrl() -> &'static Ctrl {
    let c = CTRL.get_or_init(Ctrl::default);
    unsafe { signal(SIGINT, interrupted as extern "C" fn(i32) as usize) };
    c
}

fn devices() -> Result<()> {
    let line = |d: &device::Device, pad: &str| {
        let mount = d.mount.as_ref().map(|m| m.display().to_string()).unwrap_or_default();
        println!(
            "{:<18} {:>10}  {:<8} {}",
            format!("{pad}{}", d.path.display()),
            human_size(d.size),
            d.fs,
            [d.model.as_str(), &d.label, &mount].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("  ")
        );
    };
    for d in device::list() {
        line(&d, "");
        d.partitions.iter().for_each(|p| line(p, "  "));
    }
    Ok(())
}

fn run_scan(src: &Source, o: &Options, prev: Option<ScanResult>) -> Result<ScanResult> {
    let start = Instant::now();
    let (mut phase, mut found) = ("", 0);
    let r = scan::run(src, o, ctrl(), prev, &mut |e| match e {
        Event::Phase(p) => phase = p.label(),
        Event::Found(f) => found += f.len(),
        Event::Progress { done, total, bad } => status(&format!(
            "{phase}: {}%  {found} files  {}{}",
            done * 100 / total.max(1),
            human_time(start.elapsed().as_secs()),
            if bad > 0 { format!("  unreadable {}", human_size(bad)) } else { String::new() }
        )),
    })?;
    status("");
    Ok(r)
}

fn summary(r: &ScanResult) {
    for v in &r.volumes {
        println!("{} volume at {} ({})", v.kind.label(), v.start, human_size(v.size));
    }
    let n = |c| r.files.iter().filter(|f| f.chance == c).count();
    println!(
        "{} files: {} high, {} medium, {} low, {} overwritten",
        r.files.len(),
        n(Chance::High),
        n(Chance::Medium),
        n(Chance::Low),
        n(Chance::Lost)
    );
    if r.bad_bytes > 0 {
        println!("{} could not be read", human_size(r.bad_bytes));
    }
}

fn print_files(files: &[&FoundFile]) {
    for f in files {
        println!(
            "{:<11} {:<16} {:>10}  {:<16}  {}",
            f.chance.label(),
            f.origin.label(),
            human_size(f.size),
            f.modified.map(format_time).unwrap_or_default(),
            f.full_path().escape_debug()
        );
    }
}

fn save(src: &Source, files: &[&FoundFile], out: &Path, opts: &RecoverOptions) -> Result<()> {
    let r = recover(src, files, out, opts, ctrl(), &mut |n, b| {
        status(&format!("{n} of {} files, {}", files.len(), human_size(b)))
    })?;
    status("");
    println!(
        "Recovered {} files ({}), {} duplicates skipped, {} failed. Report: {}",
        r.recovered,
        human_size(r.bytes),
        r.duplicates,
        r.failed.len(),
        r.report_path.display()
    );
    if r.cancelled {
        println!("Stopped before all files were saved");
    }
    r.failed.iter().for_each(|(p, e)| eprintln!("failed: {}: {e}", p.escape_debug()));
    Ok(())
}
