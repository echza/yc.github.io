use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * KIB;
pub const GIB: u64 = 1024 * MIB;

/// Messages emitted by long operations; the CLI prints them, the GUI renders them.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Progress { phase: String, done: u64, total: u64, rate: u64, eta: u64 },
    Log { level: String, text: String },
    Result { data: serde_json::Value },
    Error { text: String },
}

struct Meter {
    phase: String,
    total: u64,
    started: Instant,
    last: Option<Instant>,
}

/// Shared handle for progress, cancel, pause and bandwidth limiting.
pub struct Ctl {
    cancel: AtomicBool,
    paused: AtomicBool,
    limit: AtomicU64,
    done: AtomicU64,
    meter: Mutex<Meter>,
    sink: Box<dyn Fn(Event) + Send + Sync>,
}

impl Ctl {
    pub fn new(sink: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Ctl {
            cancel: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            limit: AtomicU64::new(0),
            done: AtomicU64::new(0),
            meter: Mutex::new(Meter { phase: String::new(), total: 0, started: Instant::now(), last: None }),
            sink: Box::new(sink),
        }
    }
    pub fn silent() -> Self {
        Self::new(|_| {})
    }
    pub fn cancel(&self) {
        self.cancel.store(true, SeqCst);
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.load(SeqCst)
    }
    pub fn pause(&self, on: bool) {
        self.paused.store(on, SeqCst);
    }
    /// Bytes per second; 0 disables the limit.
    pub fn set_limit(&self, bps: u64) {
        self.limit.store(bps, SeqCst);
    }
    pub fn check(&self) -> Result<()> {
        while self.paused.load(SeqCst) && !self.cancelled() {
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.cancelled() {
            bail!("Cancelled");
        }
        Ok(())
    }
    pub fn begin(&self, phase: &str, total: u64) {
        {
            let mut m = self.meter.lock().unwrap();
            *m = Meter { phase: phase.into(), total, started: Instant::now(), last: None };
            self.done.store(0, SeqCst);
        }
        self.emit_progress(true);
    }
    pub fn advance(&self, n: u64) -> Result<()> {
        let done = self.done.fetch_add(n, SeqCst) + n;
        self.emit_progress(false);
        let limit = self.limit.load(Relaxed);
        if limit > 0 {
            let started = self.meter.lock().unwrap().started;
            loop {
                let due = done as f64 / limit as f64;
                let behind = due - started.elapsed().as_secs_f64();
                if behind <= 0.0 || self.cancelled() {
                    break;
                }
                std::thread::sleep(Duration::from_secs_f64(behind.min(0.2)));
            }
        }
        self.check()
    }
    pub fn finish(&self) {
        self.emit_progress(true);
    }
    fn emit_progress(&self, force: bool) {
        let ev = {
            let mut m = self.meter.lock().unwrap();
            if !force && m.last.is_some_and(|l| l.elapsed() < Duration::from_millis(250)) {
                return;
            }
            m.last = Some(Instant::now());
            let done = self.done.load(SeqCst);
            let secs = m.started.elapsed().as_secs_f64().max(0.001);
            let rate = (done as f64 / secs) as u64;
            let eta = if rate > 0 { m.total.saturating_sub(done) / rate } else { 0 };
            Event::Progress { phase: m.phase.clone(), done, total: m.total, rate, eta }
        };
        (self.sink)(ev);
    }
    pub fn info(&self, t: impl Into<String>) {
        (self.sink)(Event::Log { level: "info".into(), text: t.into() });
    }
    pub fn warn(&self, t: impl Into<String>) {
        (self.sink)(Event::Log { level: "warning".into(), text: t.into() });
    }
}

/// Runs `f(0..n)` on a pool of threads, in index order of pickup, stopping at the first error.
pub fn par_map<T: Send, F>(n: usize, f: F) -> Result<Vec<T>>
where
    F: Fn(usize) -> Result<T> + Sync,
{
    let threads = std::thread::available_parallelism().map_or(4, |v| v.get()).clamp(1, 16).min(n.max(1));
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let parts: Vec<Result<Vec<(usize, T)>>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    while !failed.load(Relaxed) {
                        let i = next.fetch_add(1, Relaxed);
                        if i >= n {
                            break;
                        }
                        match f(i) {
                            Ok(v) => out.push((i, v)),
                            Err(e) => {
                                failed.store(true, Relaxed);
                                return Err(e);
                            }
                        }
                    }
                    Ok(out)
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("worker thread panicked"))))
            .collect()
    });
    let mut slots: Vec<Option<T>> = (0..n).map(|_| None).collect();
    for p in parts {
        for (i, v) in p? {
            slots[i] = Some(v);
        }
    }
    slots.into_iter().map(|v| v.context("missing worker result")).collect()
}

pub fn human(n: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 5 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Parses "20G", "512M", "1.5T" or plain bytes (binary units).
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim().to_ascii_uppercase();
    let t = t.trim_end_matches("IB").trim_end_matches('B');
    let (num, mul) = match t.chars().last() {
        Some('K') => (&t[..t.len() - 1], KIB),
        Some('M') => (&t[..t.len() - 1], MIB),
        Some('G') => (&t[..t.len() - 1], GIB),
        Some('T') => (&t[..t.len() - 1], 1024 * GIB),
        _ => (t, 1),
    };
    let v: f64 = num.trim().parse().with_context(|| format!("invalid size '{s}'"))?;
    if !v.is_finite() || v < 0.0 {
        bail!("invalid size '{s}'");
    }
    Ok((v * mul as f64) as u64)
}

pub fn which(tool: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    let hit = path
        .split(':')
        .chain(["/usr/sbin", "/sbin", "/usr/bin", "/bin", "/usr/local/sbin"])
        .map(|d| Path::new(d).join(tool))
        .find(|p| p.is_file());
    hit
}

pub fn cmd(tool: &str) -> Result<Command> {
    let p = which(tool).with_context(|| format!("required tool '{tool}' is not installed"))?;
    let mut c = Command::new(p);
    c.env("LC_ALL", "C");
    Ok(c)
}

/// Runs a tool and returns stdout; failure carries its stderr. Exit codes in `ok` count as success.
pub fn run_ok(tool: &str, args: &[&str], ok: &[i32]) -> Result<String> {
    let out = cmd(tool)?.args(args).stdin(std::process::Stdio::null()).output()?;
    let code = out.status.code().unwrap_or(-1);
    if code != 0 && !ok.contains(&code) {
        bail!(
            "{tool} failed ({code}): {}{}",
            String::from_utf8_lossy(&out.stderr).trim(),
            if out.stderr.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { String::new() }
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
pub fn run(tool: &str, args: &[&str]) -> Result<String> {
    run_ok(tool, args, &[])
}

pub fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| "/root".into(), PathBuf::from)
}
pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("SECTORA_CONFIG_DIR") {
        d.into()
    } else if is_root() {
        "/etc/sectora".into()
    } else {
        home().join(".config/sectora")
    }
}
pub fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("SECTORA_STATE_DIR") {
        d.into()
    } else if is_root() {
        "/var/lib/sectora".into()
    } else {
        home().join(".local/state/sectora")
    }
}

/// Creates a private directory (0700).
pub fn private_dir(p: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(p).with_context(|| format!("creating {}", p.display()))
}

/// Durable replace: write a private temp file, fsync, rename, fsync the directory.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("path has no parent")?;
    let tmp = dir.join(format!(".tmp-{}", hex::encode(rand::random::<[u8; 6]>())));
    let res = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

/// A private scratch directory removed on drop.
pub struct Scratch(pub PathBuf);
impl Scratch {
    pub fn new(tag: &str) -> Result<Self> {
        let base = if is_root() && Path::new("/run").is_dir() { PathBuf::from("/run") } else { std::env::temp_dir() };
        Self::new_in(&base, tag)
    }
    pub fn new_in(base: &Path, tag: &str) -> Result<Self> {
        let d = base.join(format!("sectora-{tag}-{}", hex::encode(rand::random::<[u8; 6]>())));
        private_dir(&d)?;
        Ok(Scratch(d))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        // Never recurse: if something is still mounted below, leave it alone.
        fn tidy(d: &Path) {
            if let Ok(rd) = std::fs::read_dir(d) {
                for e in rd.flatten() {
                    if e.file_type().is_ok_and(|t| t.is_file()) {
                        let _ = std::fs::remove_file(e.path());
                    } else {
                        let _ = std::fs::remove_dir(e.path());
                    }
                }
            }
        }
        let mounted = std::fs::read_to_string("/proc/self/mounts")
            .unwrap_or_default()
            .contains(self.0.to_string_lossy().as_ref());
        if !mounted {
            tidy(&self.0);
            let _ = std::fs::remove_dir(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes() {
        assert_eq!(parse_size("20G").unwrap(), 20 * GIB);
        assert_eq!(parse_size("1.5MiB").unwrap(), 3 * MIB / 2);
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert!(parse_size("abc").is_err() && parse_size("-1G").is_err() && parse_size("").is_err());
        assert_eq!(human(1536), "1.5 KiB");
    }
    #[test]
    fn par_map_keeps_order_and_reports_errors() {
        assert_eq!(par_map(100, |i| Ok(i * 2)).unwrap()[99], 198);
        assert!(par_map(100, |i| if i == 50 { bail!("x") } else { Ok(()) }).is_err());
        assert!(par_map(0, |_| Ok(())).unwrap().is_empty());
    }
}
