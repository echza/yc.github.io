//! Saved backup plans and their systemd schedules.
use crate::backup::*;
use crate::device::{self, Mounted};
use crate::files::*;
use crate::repo::*;
use crate::util::*;
use crate::{notify, sync};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum What {
    Disk { path: String, partitions: Option<Vec<u32>> },
    Files { paths: Vec<String>, exclude: Vec<String>, one_file_system: bool },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum When {
    Manual,
    /// systemd calendar expression.
    Calendar { expr: String },
    /// Shortly after each boot.
    Boot,
    /// When the filesystem with this UUID appears (e.g. a USB drive).
    Attach { uuid: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Job {
    pub name: String,
    pub what: What,
    pub vault: String,
    pub when: When,
    pub mode: Mode,
    /// Start a new full version after this many dependent ones; 0 never does.
    pub full_every: u32,
    pub level: i32,
    pub sector_by_sector: bool,
    pub ignore_bad_sectors: bool,
    pub retention: Retention,
    pub verify: bool,
    pub pre: String,
    pub post: String,
    /// Bytes per second, 0 = unlimited.
    pub limit: u64,
    pub only_on_ac: bool,
    pub replicate: String,
    pub shutdown: bool,
    pub password_file: Option<String>,
}
impl Default for Job {
    fn default() -> Self {
        Job {
            name: String::new(),
            what: What::Files { paths: vec![], exclude: DEFAULT_EXCLUDES.iter().map(|s| s.to_string()).collect(), one_file_system: false },
            vault: String::new(), when: When::Manual, mode: Mode::Incremental, full_every: 0, level: 3, sector_by_sector: false,
            ignore_bad_sectors: false, retention: Retention::default(), verify: false, pre: String::new(), post: String::new(), limit: 0,
            only_on_ac: false, replicate: String::new(), shutdown: false, password_file: None,
        }
    }
}

fn dir() -> PathBuf {
    config_dir().join("jobs")
}
fn check_name(n: &str) -> Result<()> {
    if n.is_empty() || n.len() > 60 || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') || n.starts_with('-') {
        bail!("plan names may only use letters, digits, '-' and '_'");
    }
    Ok(())
}
/// Turns free text into a valid plan name.
pub fn slug(s: &str) -> String {
    let t: String = s.trim().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let parts: Vec<_> = t.split('-').filter(|p| !p.is_empty()).collect();
    let mut s = parts.join("-");
    s.truncate(60);
    s
}

impl Job {
    pub fn load(name: &str) -> Result<Job> {
        check_name(name)?;
        let b = std::fs::read(dir().join(format!("{name}.json"))).with_context(|| format!("there is no plan '{name}'"))?;
        serde_json::from_slice(&b).with_context(|| format!("plan '{name}' is damaged"))
    }
    pub fn all() -> Vec<Job> {
        let mut v: Vec<Job> = std::fs::read_dir(dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Job::load(e.path().file_stem()?.to_str()?).ok())
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
    /// Stores the plan and (re)installs its timer.
    pub fn save(&self) -> Result<()> {
        check_name(&self.name)?;
        for s in [&self.pre, &self.post, &self.replicate, &self.vault] {
            if s.contains('\0') {
                bail!("invalid character in plan");
            }
        }
        if !Path::new(&self.vault).is_absolute() {
            bail!("the vault path must be absolute");
        }
        if let When::Calendar { expr } = &self.when {
            if expr.contains(['\n', '\r']) {
                bail!("invalid schedule");
            }
            if which("systemd-analyze").is_some() {
                run("systemd-analyze", &["calendar", expr]).with_context(|| format!("invalid schedule '{expr}'"))?;
            }
        }
        if let When::Attach { uuid } = &self.when {
            if uuid.is_empty() || !uuid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                bail!("invalid filesystem UUID");
            }
        }
        private_dir(&dir())?;
        write_atomic(&dir().join(format!("{}.json", self.name)), &serde_json::to_vec_pretty(self)?)?;
        self.install()
    }
    /// Stores the vault password readable only by the owner, for unattended runs.
    pub fn remember_password(&mut self, pw: &str) -> Result<()> {
        check_name(&self.name)?;
        let d = config_dir().join("secrets");
        private_dir(&d)?;
        let p = d.join(&self.name);
        write_atomic(&p, pw.as_bytes())?;
        self.password_file = Some(p.display().to_string());
        Ok(())
    }
    pub fn password(&self) -> Result<Option<String>> {
        self.password_file.as_ref().map(|p| read_password_file(Path::new(p))).transpose()
    }
    pub fn delete(name: &str) -> Result<()> {
        let j = Job::load(name)?;
        j.uninstall()?;
        std::fs::remove_file(dir().join(format!("{name}.json")))?;
        let _ = std::fs::remove_file(config_dir().join("secrets").join(name));
        Ok(())
    }

    fn unit_dir() -> PathBuf {
        if let Some(d) = std::env::var_os("SECTORA_UNIT_DIR") {
            d.into()
        } else if is_root() {
            "/etc/systemd/system".into()
        } else {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/systemd/user")
        }
    }
    fn systemctl(args: &[&str]) -> Result<()> {
        if std::env::var_os("SECTORA_UNIT_DIR").is_some() {
            return Ok(());
        }
        let mut a = if is_root() { vec![] } else { vec!["--user"] };
        a.extend(args);
        run("systemctl", &a).map(|_| ())
    }
    /// Unit files as (name, contents) and the unit to enable.
    fn units(&self) -> Result<(Vec<(String, String)>, Option<String>)> {
        let base = format!("sectora-{}", self.name);
        if self.when == When::Manual {
            return Ok((vec![], None));
        }
        let exe = std::env::var("SECTORA_BIN").unwrap_or_else(|_| {
            let me = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "/usr/bin/sectora".into());
            me.trim_end_matches("-gui").to_string()
        });
        let mut svc = format!(
            "# Generated by Sectora; edit the plan instead.\n[Unit]\nDescription=Sectora backup plan {}\n{}\n[Service]\nType=oneshot\nExecStart=\"{}\" job run {}\nNice=10\nIOSchedulingClass=idle\n",
            self.name,
            if self.only_on_ac { "ConditionACPower=true\n" } else { "" },
            exe.replace('%', "%%"),
            self.name
        );
        let timer = |t: &str| {
            format!("# Generated by Sectora; edit the plan instead.\n[Unit]\nDescription=Schedule for Sectora plan {}\n\n[Timer]\n{t}\n\n[Install]\nWantedBy=timers.target\n", self.name)
        };
        let (svc_name, timer_name) = (format!("{base}.service"), format!("{base}.timer"));
        Ok(match &self.when {
            When::Manual => unreachable!(),
            When::Calendar { expr } => (
                // Persistent: a run missed while powered off is caught up.
                vec![(svc_name, svc), (timer_name.clone(), timer(&format!("OnCalendar={}\nPersistent=true\nRandomizedDelaySec=60", expr.replace('%', "%%"))))],
                Some(timer_name),
            ),
            When::Boot => (vec![(svc_name, svc), (timer_name.clone(), timer("OnBootSec=3min"))], Some(timer_name)),
            When::Attach { uuid } => {
                let dev = format!("dev-disk-by\\x2duuid-{}.device", uuid.replace('-', "\\x2d"));
                svc = svc.replace("[Unit]\n", &format!("[Unit]\nAfter={dev}\n"));
                svc += &format!("\n[Install]\nWantedBy={dev}\n");
                (vec![(svc_name.clone(), svc)], Some(svc_name))
            }
        })
    }
    fn install(&self) -> Result<()> {
        self.uninstall()?;
        let (units, enable) = self.units()?;
        let Some(enable) = enable else { return Ok(()) };
        let d = Self::unit_dir();
        std::fs::create_dir_all(&d)?;
        for (n, c) in units {
            std::fs::write(d.join(n), c)?;
        }
        Self::systemctl(&["daemon-reload"]).context("the plan was saved, but its schedule could not be activated")?;
        let mut args = vec!["enable", &enable];
        if enable.ends_with(".timer") {
            args.push("--now");
        }
        Self::systemctl(&args)
            .context("the plan was saved, but its schedule could not be activated")
    }
    fn uninstall(&self) -> Result<()> {
        let mut any = false;
        for ext in ["timer", "service"] {
            let u = format!("sectora-{}.{ext}", self.name);
            let p = Self::unit_dir().join(&u);
            if p.exists() {
                if ext == "timer" {
                    let _ = Self::systemctl(&["disable", "--now", &u]);
                } else {
                    let _ = Self::systemctl(&["disable", &u]);
                }
                std::fs::remove_file(&p)?;
                any = true;
            }
        }
        if any {
            let _ = Self::systemctl(&["daemon-reload"]);
        }
        Ok(())
    }

    pub fn describe(&self) -> String {
        match &self.what {
            What::Disk { path, partitions: None } => format!("Entire disk {path}"),
            What::Disk { path, partitions: Some(p) } => format!("{} partition(s) of {path}", p.len()),
            What::Files { paths, .. } => paths.join(", "),
        }
    }
    pub fn describe_when(&self) -> String {
        match &self.when {
            When::Manual => "Manual".into(),
            When::Calendar { expr } => match expr.split(' ').next() {
                _ if expr.starts_with("*-*-* ") => format!("Daily at {}", expr[6..].strip_suffix(":00").unwrap_or(&expr[6..])),
                _ if expr == "hourly" => "Every hour".into(),
                _ => expr.clone(),
            },
            When::Boot => "After start-up".into(),
            When::Attach { .. } => "When the drive is connected".into(),
        }
    }

    fn hook(&self, line: &str, status: &str, ctl: &Ctl) -> Result<()> {
        if line.trim().is_empty() {
            return Ok(());
        }
        ctl.info(format!("Running command: {line}"));
        let o = Command::new("/bin/sh")
            .args(["-c", line])
            .env("SECTORA_JOB", &self.name)
            .env("SECTORA_STATUS", status)
            .stdin(std::process::Stdio::null())
            .output()?;
        if !o.status.success() {
            bail!("command failed ({}): {}", o.status, String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(())
    }

    /// The mode for the next run, taking `full_every` into account.
    fn next_mode(&self, repo: &Repo) -> Result<Mode> {
        if self.mode == Mode::Full || self.full_every == 0 {
            return Ok(self.mode);
        }
        let key = self.key()?;
        let (vs, _) = repo.versions()?;
        let since = vs.iter().rev().filter(|v| v.summary.source_key == key).take_while(|v| v.summary.mode != Mode::Full).count();
        let has_full = vs.iter().any(|v| v.summary.source_key == key && v.summary.mode == Mode::Full);
        Ok(if !has_full || since >= self.full_every as usize { Mode::Full } else { self.mode })
    }
    pub fn key(&self) -> Result<String> {
        Ok(match &self.what {
            What::Disk { path, partitions } => {
                let p = Path::new(path).canonicalize().with_context(|| format!("{path} not found"))?;
                source_key(&crate::layout::DiskLayout::read(&p)?, &p, partitions.as_deref())
            }
            What::Files { paths, .. } => {
                files_key(&paths.iter().map(|p| Path::new(p).canonicalize().unwrap_or_else(|_| p.into())).collect::<Vec<_>>())
            }
        })
    }

    pub fn run(&self, password: Option<&str>, ctl: &Ctl) -> Result<Summary> {
        let res = self.run_inner(password, ctl);
        let status = if res.is_ok() { "success" } else { "failure" };
        let post = self.hook(&self.post, status, ctl);
        if let Err(e) = &post {
            ctl.warn(format!("{e:#}"));
        }
        let text = match &res {
            Ok(s) => format!("{} protected, {} added, {} s", human(s.data_size), human(s.stored_size), s.seconds),
            Err(e) => format!("{e:#}"),
        };
        notify::record("backup", &self.name, res.is_ok(), &text);
        let title = format!("Backup “{}” {}", self.name, if res.is_ok() { "completed" } else { "failed" });
        for e in notify::send(&notify::Settings::load(), res.is_ok(), &title, &format!("{}\n{text}", hostname())) {
            ctl.warn(format!("notification not sent – {e}"));
        }
        if self.shutdown && res.is_ok() && !ctl.cancelled() {
            run("systemctl", &["poweroff"])?;
        }
        res
    }
    /// The vault's folder. A plan started by plugging in a drive runs before that drive is mounted, so
    /// this gives the desktop some time, then uses the drive wherever it is or mounts it itself.
    fn find_vault(&self, own: &mut Option<(Mounted, Scratch)>, ctl: &Ctl) -> Result<PathBuf> {
        let vault = PathBuf::from(&self.vault);
        let When::Attach { uuid } = &self.when else { return Ok(vault) };
        let sources = || match &self.what {
            What::Files { paths, .. } => paths.iter().all(|p| Path::new(p).exists()),
            What::Disk { .. } => true,
        };
        let wait: u64 = std::env::var("SECTORA_MOUNT_WAIT").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
        for i in 0..=wait * 2 {
            if Repo::exists(&vault) && sources() {
                return Ok(vault);
            }
            ctl.check()?;
            if i == 0 {
                ctl.info("Waiting for the drive to be mounted");
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        if Repo::exists(&vault) {
            return Ok(vault); // the backup itself reports the missing source
        }
        let tag = format!("UUID={uuid}");
        let at = run("findmnt", &["-no", "TARGET", "-S", &tag]).ok().and_then(|t| t.lines().next().map(PathBuf::from));
        let at = match at {
            Some(p) => p,
            None => {
                let s = Scratch::new("vault")?;
                let m = Mounted::new(Path::new(&tag), &s.0, "rw,nosuid,nodev").context("the drive with the vault cannot be mounted")?;
                let p = s.0.clone();
                *own = Some((m, s));
                p
            }
        };
        // Only the mount point differs, so the end of the known path is the same.
        let parts: Vec<_> = vault.components().skip(1).collect();
        (0..=parts.len())
            .map(|i| at.join(parts[i..].iter().collect::<PathBuf>()))
            .find(|p| Repo::exists(p))
            .with_context(|| format!("no vault {} on the connected drive", vault.display()))
    }
    fn run_inner(&self, password: Option<&str>, ctl: &Ctl) -> Result<Summary> {
        ctl.set_limit(self.limit);
        self.hook(&self.pre, "start", ctl).context("the backup was not started")?;
        let stored = self.password()?;
        // Dropped after the repository, which may live on it.
        let mut own_mount = None;
        let vault = self.find_vault(&mut own_mount, ctl)?;
        let repo = Arc::new(Repo::open(&vault, password.or(stored.as_deref()))?);
        let mode = self.next_mode(&repo)?;
        let sum = match &self.what {
            What::Disk { path, partitions } => backup_disk(
                repo.clone(),
                Path::new(path),
                &DiskOptions {
                    partitions: partitions.clone(), mode, level: self.level, sector_by_sector: self.sector_by_sector,
                    ignore_bad_sectors: self.ignore_bad_sectors, ..Default::default()
                },
                ctl,
            )?,
            What::Files { paths, exclude, one_file_system } => backup_files(
                repo.clone(),
                &paths.iter().map(PathBuf::from).collect::<Vec<_>>(),
                &FileOptions { mode, level: self.level, exclude: exclude.clone(), one_file_system: *one_file_system },
                ctl,
            )?,
        };
        if self.verify && !repo.verify(std::slice::from_ref(&sum.id), false, ctl)?.damaged.is_empty() {
            bail!("the new version did not verify");
        }
        if !self.retention.is_off() {
            let (gone, rep) = apply_retention(&repo, &self.retention, Some(&sum.source_key), false, ctl)?;
            if !gone.is_empty() {
                ctl.info(format!("Removed {} old version(s), freed {}", gone.len(), human(rep.freed)));
            }
        }
        if !self.replicate.is_empty() {
            sync::replicate(&repo.root, &self.replicate, ctl).context("the backup is complete, but the off-site copy failed")?;
        }
        Ok(sum)
    }
}

pub fn read_password_file(p: &Path) -> Result<String> {
    let s = std::fs::read_to_string(p).with_context(|| format!("reading password file {}", p.display()))?;
    Ok(s.trim_end_matches(['\n', '\r']).to_string())
}

/// Suggests a stable device name so a plan survives re-enumeration.
pub fn disk_source(path: &Path, partitions: Option<Vec<u32>>) -> What {
    What::Disk { path: device::stable_path(path).display().to_string(), partitions }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn units_and_names() {
        let mut j = Job { name: "home".into(), vault: "/mnt/v".into(), when: When::Attach { uuid: "ab-12".into() }, ..Default::default() };
        let (u, e) = j.units().unwrap();
        assert_eq!(e.unwrap(), "sectora-home.service");
        assert!(u[0].1.contains("WantedBy=dev-disk-by\\x2duuid-ab\\x2d12.device"));
        j.when = When::Calendar { expr: "*-*-* 02:00:00".into() };
        let (u, e) = j.units().unwrap();
        assert_eq!(e.unwrap(), "sectora-home.timer");
        assert!(u[1].1.contains("Persistent=true"));
        assert_eq!(j.describe_when(), "Daily at 02:00");
        assert!(check_name("../x").is_err() && check_name("").is_err());
        assert_eq!(slug(" My Home / disk! "), "my-home-disk");
        let back: Job = serde_json::from_str(&serde_json::to_string(&j).unwrap()).unwrap();
        assert_eq!(back, j);
    }
}
