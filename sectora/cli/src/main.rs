//! Command line front end; also the privileged back end of the GUI.
mod agent;
mod wizard;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use sectora_core::backup::{backup_disk, DiskOptions, Live};
use sectora_core::files::{self, FileOptions, Overwrite, DEFAULT_EXCLUDES};
use sectora_core::jobs::{read_password_file, Job};
use sectora_core::layout::{DiskLayout, Fit};
use sectora_core::repo::*;
use sectora_core::restore::{self, RestoreOptions};
use sectora_core::sync::{self, SyncMode};
use sectora_core::util::*;
use sectora_core::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "sectora", version, about = "Disk imaging, backup, recovery and cloning for Linux")]
struct Cli {
    /// Emit JSON events; stdin accepts pause, resume and cancel
    #[arg(long, global = true)]
    json: bool,
    /// Read the vault password from the first line of stdin
    #[arg(long, global = true)]
    password_stdin: bool,
    /// Read the vault password from a file
    #[arg(long, global = true, value_name = "FILE")]
    password_file: Option<PathBuf>,
    /// Do not ask before destructive operations
    #[arg(long, short = 'y', global = true)]
    yes: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Full,
    Incremental,
    Differential,
}
#[derive(Clone, Copy, ValueEnum)]
enum FitArg {
    /// Keep partition sizes
    Keep,
    /// Extend the last partition
    Last,
    /// Scale all partitions
    Proportional,
}
#[derive(Clone, Copy, ValueEnum)]
enum LiveArg {
    Hot,
    Refuse,
    Unsafe,
}
#[derive(Clone, Copy, ValueEnum)]
enum OverArg {
    Always,
    IfNewer,
    Never,
}
#[derive(Clone, Copy, ValueEnum)]
enum SyncArg {
    Update,
    Mirror,
    Twoway,
}
#[derive(Clone, Copy, ValueEnum)]
enum WipeArg {
    Zero,
    Random,
    Dod,
    Discard,
}

#[derive(Args)]
struct BackupArgs {
    #[arg(long)]
    vault: PathBuf,
    #[arg(long, value_enum, default_value = "incremental")]
    mode: ModeArg,
    /// zstd level 1-19, 0 disables compression
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(i32).range(0..=19))]
    level: i32,
    /// Bandwidth limit per second, e.g. 50M
    #[arg(long, value_parser = size)]
    limit: Option<u64>,
    /// Check the new version afterwards
    #[arg(long)]
    verify: bool,
    #[arg(long, default_value = "")]
    comment: String,
}

#[derive(Args)]
struct WriteArgs {
    /// What to do with extra space on the target
    #[arg(long, value_enum, default_value = "keep")]
    fit: FitArg,
    /// Set a partition size, e.g. --size 2=40G
    #[arg(long = "size", value_name = "N=SIZE", value_parser = part_size)]
    sizes: Vec<(u32, u64)>,
    /// Only write what differs from the target
    #[arg(long)]
    delta: bool,
    /// Do not discard unused blocks
    #[arg(long)]
    no_trim: bool,
}
impl WriteArgs {
    fn options(&self) -> RestoreOptions {
        RestoreOptions {
            fit: match self.fit {
                FitArg::Keep => Fit::Keep,
                FitArg::Last => Fit::Last,
                FitArg::Proportional => Fit::Proportional,
            },
            sizes: self.sizes.iter().copied().collect::<HashMap<_, _>>(),
            delta: self.delta,
            trim: !self.no_trim,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// List disks and partitions
    Disks,
    /// Show SMART health of a drive
    Health { device: PathBuf },
    /// Create a vault (backup repository)
    Init {
        vault: PathBuf,
        /// Encrypt with a password (AES-256)
        #[arg(long)]
        encrypt: bool,
        /// Largest size of one backup file
        #[arg(long, value_parser = size, default_value = "512M")]
        split: u64,
        #[arg(long, value_parser = size, default_value = "1M")]
        chunk: u64,
        /// Make finished backup files immutable
        #[arg(long)]
        guard: bool,
    },
    /// Change or remove the vault password (the new one is read from the terminal or second stdin line)
    Passwd {
        vault: PathBuf,
        /// Remove the encryption password
        #[arg(long)]
        remove: bool,
    },
    /// Switch write protection of backup files
    Protect {
        vault: PathBuf,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Image a disk or selected partitions
    BackupDisk {
        device: PathBuf,
        #[command(flatten)]
        common: BackupArgs,
        /// Only these partitions, e.g. 1,3
        #[arg(long, value_delimiter = ',')]
        partitions: Option<Vec<u32>>,
        /// Copy every sector, including free space
        #[arg(long)]
        sector_by_sector: bool,
        #[arg(long)]
        ignore_bad_sectors: bool,
        /// How to treat mounted filesystems
        #[arg(long, value_enum, default_value = "hot")]
        live: LiveArg,
    },
    /// Back up files and folders
    BackupFiles {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[command(flatten)]
        common: BackupArgs,
        /// Skip names or paths matching this pattern (repeatable)
        #[arg(long)]
        exclude: Vec<String>,
        /// Do not apply the built-in exclusions
        #[arg(long)]
        no_default_excludes: bool,
        #[arg(long)]
        one_file_system: bool,
    },
    /// List the versions in a vault
    Versions { vault: PathBuf },
    /// Show details of a version
    Show { vault: PathBuf, version: String },
    /// List a folder inside a file backup
    Ls {
        vault: PathBuf,
        version: String,
        #[arg(default_value = "/")]
        path: String,
    },
    /// Restore a whole disk
    RestoreDisk {
        vault: PathBuf,
        version: String,
        target: PathBuf,
        #[command(flatten)]
        w: WriteArgs,
        /// Afterwards adapt the system to new hardware
        #[arg(long)]
        universal: bool,
    },
    /// Restore one partition into an existing partition
    RestorePartition {
        vault: PathBuf,
        version: String,
        partition: u32,
        target: PathBuf,
        #[command(flatten)]
        w: WriteArgs,
    },
    /// Restore files
    RestoreFiles {
        vault: PathBuf,
        version: String,
        /// Target folder; without it files go back to their original place
        #[arg(long)]
        to: Option<PathBuf>,
        /// Only this file or folder (repeatable)
        #[arg(long)]
        select: Vec<String>,
        #[arg(long, value_enum, default_value = "never")]
        overwrite: OverArg,
    },
    /// Mount a version for browsing until interrupted
    Mount { vault: PathBuf, version: String, folder: PathBuf },
    /// Start a disk image as a virtual machine; changes are discarded
    Boot {
        vault: PathBuf,
        version: String,
        #[arg(long, default_value_t = 2048)]
        memory: u32,
        #[arg(last = true)]
        qemu: Vec<String>,
    },
    /// Export a disk image
    Export {
        vault: PathBuf,
        version: String,
        out: PathBuf,
        #[arg(long, default_value = "qcow2", value_parser = ["raw", "qcow2", "vhdx", "vmdk", "vdi", "vpc"])]
        format: String,
    },
    /// Check backups for damage
    Verify {
        vault: PathBuf,
        /// Versions to check; all when omitted
        versions: Vec<String>,
        /// Only check that all data files are present
        #[arg(long)]
        quick: bool,
    },
    /// Pin, unpin or comment on a version
    Note {
        vault: PathBuf,
        version: String,
        #[arg(long)]
        pin: Option<bool>,
        #[arg(long)]
        comment: Option<String>,
    },
    /// Delete versions
    Delete {
        vault: PathBuf,
        #[arg(required = true)]
        versions: Vec<String>,
    },
    /// Apply retention rules and free space
    Prune {
        vault: PathBuf,
        #[arg(long, default_value_t = 0)]
        keep_last: u32,
        #[arg(long, default_value_t = 0)]
        daily: u32,
        #[arg(long, default_value_t = 0)]
        weekly: u32,
        #[arg(long, default_value_t = 0)]
        monthly: u32,
        #[arg(long, default_value_t = 0)]
        yearly: u32,
        #[arg(long, default_value_t = 0)]
        max_age_days: u32,
        #[arg(long, value_parser = size)]
        max_total: Option<u64>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Copy a disk directly to another one
    Clone {
        source: PathBuf,
        target: PathBuf,
        #[command(flatten)]
        w: WriteArgs,
        #[arg(long)]
        sector_by_sector: bool,
        #[arg(long)]
        universal: bool,
    },
    /// Adapt a restored Linux system to new hardware
    Universal { disk: PathBuf },
    /// Synchronise two folders
    Sync {
        source: PathBuf,
        target: PathBuf,
        #[arg(long, value_enum, default_value = "update")]
        mode: SyncArg,
        #[arg(long)]
        exclude: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Copy a vault off-site: folder, ssh:host:path or rclone:remote:path
    Replicate { vault: PathBuf, dest: String },
    /// Move old, large files into a vault
    Archive {
        folder: PathBuf,
        #[arg(long)]
        vault: PathBuf,
        #[arg(long, default_value_t = 180)]
        older_than_days: u32,
        #[arg(long, value_parser = size, default_value = "100M")]
        larger_than: u64,
        #[arg(long)]
        dry_run: bool,
    },
    /// Erase a drive irrecoverably
    Wipe {
        target: PathBuf,
        #[arg(long, value_enum, default_value = "zero")]
        method: WipeArg,
        #[arg(long)]
        verify: bool,
    },
    /// Watch folders for ransomware behaviour
    Guard {
        #[arg(required = true)]
        folders: Vec<PathBuf>,
        #[arg(long, default_value_t = 8)]
        threshold: u32,
        /// Only report, do not suspend the process
        #[arg(long)]
        report_only: bool,
        #[arg(long)]
        allow: Vec<PathBuf>,
    },
    /// Create a bootable rescue ISO, or write one to a USB drive
    RescueMedia {
        /// ISO file; built if it does not exist
        iso: PathBuf,
        #[arg(long)]
        usb: Option<PathBuf>,
    },
    /// Find vaults on all connected drives
    FindVaults,
    /// Manage saved backup plans
    Job {
        #[command(subcommand)]
        cmd: JobCmd,
    },
    /// Show recent activity
    Activity {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show or replace notification settings (JSON)
    Settings {
        #[arg(long)]
        set: Option<String>,
        /// Send a test message
        #[arg(long)]
        test: bool,
    },
    /// Interactive text menu, used on the rescue disk
    Wizard,
    #[command(hide = true)]
    Agent,
}

#[derive(Subcommand)]
enum JobCmd {
    List,
    Run { name: String },
    /// Create or replace a plan from JSON
    Save { plan: String },
    Delete { name: String },
}

fn size(s: &str) -> Result<u64, String> {
    parse_size(s).map_err(|e| e.to_string())
}
fn part_size(s: &str) -> Result<(u32, u64), String> {
    let (n, v) = s.split_once('=').ok_or("expected N=SIZE")?;
    Ok((n.parse().map_err(|_| "bad partition number")?, size(v)?))
}

struct App {
    json: bool,
    yes: bool,
    password: Option<String>,
    ctl: Arc<Ctl>,
}

impl App {
    fn open(&self, vault: &Path) -> Result<Arc<Repo>> {
        let mut pw = self.password.clone();
        if pw.is_none() && Repo::needs_password(vault)? {
            if self.json || !std::io::stdin().is_terminal() {
                bail!("password required");
            }
            pw = Some(rpassword::prompt_password("Vault password: ")?);
        }
        Ok(Arc::new(Repo::open(vault, pw.as_deref())?))
    }
    fn confirm(&self, what: &str) -> Result<()> {
        if self.yes {
            return Ok(());
        }
        if self.json || !std::io::stdin().is_terminal() {
            bail!("{what} Confirm with --yes.");
        }
        eprint!("{what} Type 'yes' to continue: ");
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        if s.trim() != "yes" {
            bail!("Cancelled");
        }
        Ok(())
    }
}

fn mode(m: ModeArg) -> Mode {
    match m {
        ModeArg::Full => Mode::Full,
        ModeArg::Incremental => Mode::Incremental,
        ModeArg::Differential => Mode::Differential,
    }
}

fn after_backup(a: &App, repo: &Arc<Repo>, c: &BackupArgs, s: Summary) -> Result<Value> {
    if !c.comment.is_empty() {
        repo.set_note(&s.id, |n| n.comment = c.comment.clone())?;
    }
    if c.verify && !repo.verify(std::slice::from_ref(&s.id), false, &a.ctl)?.damaged.is_empty() {
        bail!("the new version did not verify");
    }
    Ok(serde_json::to_value(s)?)
}

fn target_warning(t: &Path) -> String {
    let what = device::node(t).map(|n| n.title()).unwrap_or_else(|_| t.display().to_string());
    format!("ALL DATA on {what} will be overwritten.")
}

fn execute(a: &App, cmd: Cmd) -> Result<Value> {
    let ctl = &a.ctl;
    Ok(match cmd {
        Cmd::Disks => {
            let d = device::disks()?;
            let mut out = Vec::new();
            for n in d {
                let mut v = serde_json::to_value(&n)?;
                // Unprivileged users get the lsblk view only.
                if let Ok(l) = DiskLayout::read(Path::new(&n.path)) {
                    v["layout"] = serde_json::to_value(l)?;
                }
                v["stable"] = json!(device::stable_path(Path::new(&n.path)));
                out.push(v);
            }
            json!(out)
        }
        Cmd::Health { device } => json!(sectora_core::device::health(&device)?),
        Cmd::Init { vault, encrypt, split, chunk, guard } => {
            let password = match (encrypt, &a.password) {
                (true, None) => Some(new_password()?),
                (_, p) => p.clone(),
            };
            let mut r = Repo::init(&vault, &InitOptions { password, chunk_size: chunk.try_into()?, pack_size: split, guard: false })?;
            if guard {
                r.set_guard(true)?;
            }
            json!({ "vault": vault, "encrypted": r.encrypted() })
        }
        Cmd::Passwd { vault, remove } => {
            let mut r = Repo::open(&vault, a.password.as_deref()).or_else(|e| {
                if a.password.is_some() || a.json { Err(e) } else { Repo::open(&vault, Some(&rpassword::prompt_password("Current password: ")?)) }
            })?;
            let new = if remove {
                None
            } else if a.json || a.password.is_some() {
                let mut s = String::new();
                std::io::stdin().read_line(&mut s)?;
                Some(s.trim_end_matches('\n').to_string())
            } else {
                Some(new_password()?)
            };
            r.change_password(new.as_deref())?;
            // Unattended plans for this vault keep working.
            if let Some(n) = &new {
                let here = vault.canonicalize()?;
                for mut j in Job::all() {
                    if Path::new(&j.vault).canonicalize().is_ok_and(|v| v == here) {
                        j.remember_password(n)?;
                        j.save()?;
                    }
                }
            }
            json!({ "encrypted": r.encrypted() })
        }
        Cmd::Protect { vault, state } => {
            let mut r = Repo::open(&vault, a.password.as_deref()).or_else(|_| a.open(&vault).and_then(|r| Arc::try_unwrap(r).map_err(|_| anyhow::anyhow!("busy"))))?;
            json!({ "files": r.set_guard(state == "on")? })
        }
        Cmd::BackupDisk { device, common, partitions, sector_by_sector, ignore_bad_sectors, live } => {
            let repo = a.open(&common.vault)?;
            ctl.set_limit(common.limit.unwrap_or(0));
            let o = DiskOptions {
                partitions, mode: mode(common.mode), level: common.level, sector_by_sector, ignore_bad_sectors,
                live: match live {
                    LiveArg::Hot => Live::Hot,
                    LiveArg::Refuse => Live::Refuse,
                    LiveArg::Unsafe => Live::Unsafe,
                },
                ..Default::default()
            };
            let s = backup_disk(repo.clone(), &device, &o, ctl)?;
            after_backup(a, &repo, &common, s)?
        }
        Cmd::BackupFiles { paths, common, mut exclude, no_default_excludes, one_file_system } => {
            let repo = a.open(&common.vault)?;
            ctl.set_limit(common.limit.unwrap_or(0));
            if !no_default_excludes {
                exclude.extend(DEFAULT_EXCLUDES.iter().map(|s| s.to_string()));
            }
            let s = files::backup_files(repo.clone(), &paths, &FileOptions { mode: mode(common.mode), level: common.level, exclude, one_file_system }, ctl)?;
            after_backup(a, &repo, &common, s)?
        }
        Cmd::Versions { vault } => {
            let r = a.open(&vault)?;
            let (versions, damaged) = r.versions()?;
            json!({ "versions": versions, "damaged": damaged, "usage": r.disk_usage(), "encrypted": r.encrypted(), "guarded": r.guarded() })
        }
        Cmd::Show { vault, version } => {
            let r = a.open(&vault)?;
            let id = r.resolve(&version)?;
            let (summary, m) = r.load(&id)?;
            match m.body {
                Body::Disk { layout, streams } => {
                    let parts: Vec<_> = streams
                        .iter()
                        .filter_map(|s| match s.role {
                            Role::Partition(n) => Some(n),
                            _ => None,
                        })
                        .collect();
                    let whole = streams.iter().any(|s| s.role == Role::Whole);
                    json!({ "summary": summary, "note": r.note(&id), "layout": layout, "partitions": parts, "whole": whole })
                }
                Body::Files { roots, entries } => json!({ "summary": summary, "note": r.note(&id), "roots": roots, "entries": entries.len() }),
                Body::Partial(_) => bail!("incomplete version"),
            }
        }
        Cmd::Ls { vault, version, path } => {
            let r = a.open(&vault)?;
            json!(files::list(&r, &r.resolve(&version)?, &path)?)
        }
        Cmd::RestoreDisk { vault, version, target, w, universal } => {
            let r = a.open(&vault)?;
            let id = r.resolve(&version)?;
            a.confirm(&target_warning(&target))?;
            let l = restore::restore_disk(&r, &id, &target, &w.options(), ctl)?;
            let note = if universal { Some(universal::adapt(&target, ctl)?) } else { None };
            json!({ "layout": l, "universal": note })
        }
        Cmd::RestorePartition { vault, version, partition, target, w } => {
            let r = a.open(&vault)?;
            let id = r.resolve(&version)?;
            a.confirm(&target_warning(&target))?;
            restore::restore_partition(&r, &id, partition, &target, &w.options(), ctl)?;
            json!({ "target": target })
        }
        Cmd::RestoreFiles { vault, version, to, select, overwrite } => {
            let r = a.open(&vault)?;
            let o = match overwrite {
                OverArg::Always => Overwrite::Always,
                OverArg::IfNewer => Overwrite::IfNewer,
                OverArg::Never => Overwrite::Never,
            };
            json!(files::restore_files(&r, &r.resolve(&version)?, to.as_deref(), &select, o, ctl)?)
        }
        Cmd::Mount { vault, version, folder } => {
            let r = a.open(&vault)?;
            let id = r.resolve(&version)?;
            mount::serve(&r, &id, &folder, ctl, |dirs| ctl.info(format!("Mounted: {}", dirs.join(", "))))?;
            json!({})
        }
        Cmd::Boot { vault, version, memory, qemu } => {
            let r = a.open(&vault)?;
            mount::boot_vm(&r, &r.resolve(&version)?, memory, &qemu, ctl)?;
            json!({})
        }
        Cmd::Export { vault, version, out, format } => {
            let r = a.open(&vault)?;
            restore::export(&r, &r.resolve(&version)?, &out, &format, ctl)?;
            json!({ "file": out })
        }
        Cmd::Verify { vault, versions, quick } => {
            let r = a.open(&vault)?;
            let ids = if versions.is_empty() {
                let (v, bad) = r.versions()?;
                v.into_iter().map(|v| v.summary.id).chain(bad).collect()
            } else {
                versions.iter().map(|v| r.resolve(v)).collect::<Result<Vec<_>>>()?
            };
            let rep = r.verify(&ids, quick, ctl)?;
            if !rep.damaged.is_empty() {
                bail!("damaged versions: {}", rep.damaged.join(", "));
            }
            json!(rep)
        }
        Cmd::Note { vault, version, pin, comment } => {
            let r = a.open(&vault)?;
            let id = r.resolve(&version)?;
            r.set_note(&id, |n| {
                n.pinned = pin.unwrap_or(n.pinned);
                if let Some(c) = comment {
                    n.comment = c;
                }
            })?;
            json!(r.note(&id))
        }
        Cmd::Delete { vault, versions } => {
            let r = a.open(&vault)?;
            // Damaged versions are not resolvable but must be deletable by exact id.
            let bad = r.versions()?.1;
            let ids = versions.iter().map(|v| if bad.contains(v) { Ok(v.clone()) } else { r.resolve(v) }).collect::<Result<Vec<_>>>()?;
            a.confirm(&format!("{} version(s) will be deleted.", ids.len()))?;
            json!(r.delete(&ids, ctl)?)
        }
        Cmd::Prune { vault, keep_last, daily, weekly, monthly, yearly, max_age_days, max_total, dry_run } => {
            let r = a.open(&vault)?;
            let ret = Retention { keep_last, daily, weekly, monthly, yearly, max_age_days, max_total: max_total.unwrap_or(0) };
            let (gone, rep) = apply_retention(&r, &ret, None, dry_run, ctl)?;
            json!({ "deleted": gone, "report": rep, "dry_run": dry_run })
        }
        Cmd::Clone { source, target, w, sector_by_sector, universal } => {
            a.confirm(&target_warning(&target))?;
            let l = restore::clone_disk(&source, &target, &w.options(), sector_by_sector, ctl)?;
            let note = if universal { Some(universal::adapt(&target, ctl)?) } else { None };
            json!({ "layout": l, "universal": note })
        }
        Cmd::Universal { disk } => {
            a.confirm(&format!("Boot files on {} will be changed.", disk.display()))?;
            json!({ "text": universal::adapt(&disk, ctl)? })
        }
        Cmd::Sync { source, target, mode, exclude, dry_run } => {
            let m = match mode {
                SyncArg::Update => SyncMode::Update,
                SyncArg::Mirror => SyncMode::Mirror,
                SyncArg::Twoway => SyncMode::Twoway,
            };
            if m == SyncMode::Mirror && !dry_run {
                a.confirm(&format!("Extra files in {} will be deleted.", target.display()))?;
            }
            json!(sync::sync(&source, &target, m, &exclude, dry_run, ctl)?)
        }
        Cmd::Replicate { vault, dest } => {
            sync::replicate(&vault, &dest, ctl)?;
            json!({ "dest": dest })
        }
        Cmd::Archive { folder, vault, older_than_days, larger_than, dry_run } => {
            let r = a.open(&vault)?;
            if !dry_run {
                a.confirm("Matching files will be removed from the folder once they are safely stored.")?;
            }
            let (files, sum) = files::archive(r, &folder, older_than_days, larger_than, 6, dry_run, ctl)?;
            json!({ "files": files, "version": sum })
        }
        Cmd::Wipe { target, method, verify } => {
            a.confirm(&target_warning(&target))?;
            let m = match method {
                WipeArg::Zero => wipe::Method::Zero,
                WipeArg::Random => wipe::Method::Random,
                WipeArg::Dod => wipe::Method::Dod,
                WipeArg::Discard => wipe::Method::Discard,
            };
            wipe::wipe(&target, m, verify, ctl)?;
            json!({ "target": target })
        }
        Cmd::Guard { folders, threshold, report_only, allow } => {
            let o = guard::GuardOptions { folders, threshold: threshold.max(1), window: std::time::Duration::from_secs(20), stop: !report_only, allow };
            guard::watch(&o, ctl, |t| {
                ctl.warn(t);
                notify::record("guard", "", false, t);
                for e in notify::send(&notify::Settings::load(), false, "Possible ransomware detected", t) {
                    ctl.warn(e);
                }
            })?;
            json!({})
        }
        Cmd::RescueMedia { iso, usb } => {
            if !iso.exists() {
                rescue::build_iso(&iso, ctl)?;
            }
            if let Some(u) = usb {
                a.confirm(&target_warning(&u))?;
                rescue::write_usb(&iso, &u, ctl)?;
            }
            json!({ "iso": iso })
        }
        Cmd::FindVaults => json!(rescue::find_vaults()?),
        Cmd::Job { cmd } => match cmd {
            JobCmd::List => json!(Job::all()),
            JobCmd::Run { name } => json!(Job::load(&name)?.run(a.password.as_deref(), ctl)?),
            JobCmd::Save { plan } => {
                let mut j: Job = serde_json::from_str(&plan).context("invalid plan")?;
                if let Some(p) = &a.password {
                    j.remember_password(p)?;
                }
                j.save()?;
                json!(j)
            }
            JobCmd::Delete { name } => {
                a.confirm(&format!("Plan '{name}' will be deleted; its backups stay."))?;
                Job::delete(&name)?;
                json!({})
            }
        },
        Cmd::Activity { limit } => json!(notify::activity(limit)),
        Cmd::Settings { set, test } => {
            if let Some(s) = set {
                serde_json::from_str::<notify::Settings>(&s).context("invalid settings")?.save()?;
            }
            let s = notify::Settings::load();
            if test {
                let e = notify::send(&notify::Settings { only_failures: false, ..s.clone() }, true, "Sectora test message", "Notifications work.");
                if !e.is_empty() {
                    bail!("{}", e.join("; "));
                }
            }
            json!(s)
        }
        Cmd::Wizard | Cmd::Agent => unreachable!(),
    })
}

fn new_password() -> Result<String> {
    let p = rpassword::prompt_password("New password: ")?;
    if p != rpassword::prompt_password("Repeat password: ")? {
        bail!("the passwords differ");
    }
    Ok(p)
}

/// Long operations worth a line in the activity log.
fn action_name(c: &Cmd) -> Option<&'static str> {
    Some(match c {
        Cmd::BackupDisk { .. } | Cmd::BackupFiles { .. } => "backup",
        Cmd::RestoreDisk { .. } | Cmd::RestorePartition { .. } | Cmd::RestoreFiles { .. } => "restore",
        Cmd::Clone { .. } => "clone",
        Cmd::Verify { .. } => "verify",
        Cmd::Wipe { .. } => "erase",
        Cmd::Archive { dry_run: false, .. } => "archive",
        Cmd::Sync { dry_run: false, .. } => "sync",
        Cmd::Export { .. } => "export",
        Cmd::RescueMedia { .. } => "rescue media",
        _ => return None,
    })
}

fn print_human(v: &Value) {
    if let Some(vs) = v.get("versions").and_then(|x| x.as_array()) {
        println!("{:<22} {:<6} {:<12} {:>10} {:>10}  {}", "VERSION", "KIND", "MODE", "PROTECTED", "ADDED", "SOURCE");
        for x in vs {
            let n = |k: &str| human(x[k].as_u64().unwrap_or(0));
            let s = |k: &str| x[k].as_str().unwrap_or("").to_string();
            let flag = match (x["pinned"].as_bool(), x["verify_ok"].as_bool()) {
                (_, Some(false)) => " [DAMAGED]",
                (Some(true), _) => " [pinned]",
                _ => "",
            };
            println!("{:<22} {:<6} {:<12} {:>10} {:>10}  {}{flag} {}", s("id"), s("kind"), s("mode"), n("data_size"), n("stored_size"), s("source"), s("comment"));
        }
        for d in v["damaged"].as_array().into_iter().flatten() {
            println!("{:<22} UNREADABLE", d.as_str().unwrap_or(""));
        }
        println!("Vault size: {}", human(v["usage"].as_u64().unwrap_or(0)));
    } else if !matches!(v, Value::Object(m) if m.is_empty()) {
        println!("{}", serde_json::to_string_pretty(v).unwrap());
    }
}

static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn on_signal(_: i32) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn console_ctl(json: bool) -> Arc<Ctl> {
    let tty = std::io::stderr().is_terminal();
    let ctl = Arc::new(Ctl::new(move |e| {
        if json {
            let mut o = std::io::stdout().lock();
            let _ = writeln!(o, "{}", serde_json::to_string(&e).unwrap()).and_then(|_| o.flush());
            return;
        }
        match e {
            Event::Progress { phase, done, total, rate, eta } => {
                if tty && total > 0 {
                    eprint!("\r\x1b[K{phase}: {:.0}%  {}/s  {}:{:02} left", (done as f64 / total as f64 * 100.0).min(100.0), human(rate), eta / 60, eta % 60);
                    if done >= total {
                        eprintln!();
                    }
                } else if tty {
                    eprintln!("\r\x1b[K{phase}...");
                }
            }
            Event::Log { level, text } => eprintln!("{}{text}", if level == "warning" { "Warning: " } else { "" }),
            _ => {}
        }
    }));
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
    }
    let c = ctl.clone();
    std::thread::spawn(move || loop {
        if INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
            c.cancel();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    });
    ctl
}

fn main() {
    let cli = Cli::parse();
    if matches!(cli.cmd, Cmd::Agent) {
        std::process::exit(agent::run().map(|_| 0).unwrap_or(1));
    }
    let ctl = console_ctl(cli.json);
    if matches!(cli.cmd, Cmd::Wizard) {
        std::process::exit(wizard::run(ctl));
    }
    let two_line = matches!(cli.cmd, Cmd::Passwd { .. });
    let res = (|| -> Result<Value> {
        let password = if cli.password_stdin {
            let mut s = String::new();
            std::io::stdin().read_line(&mut s)?;
            let s = s.trim_end_matches(['\n', '\r']).to_string();
            (!s.is_empty()).then_some(s)
        } else if let Some(f) = &cli.password_file {
            Some(read_password_file(f)?)
        } else {
            std::env::var("SECTORA_PASSWORD").ok()
        };
        if cli.json && !two_line {
            let c = ctl.clone();
            std::thread::spawn(move || {
                for l in std::io::stdin().lock().lines().map_while(|l| l.ok()) {
                    match l.trim() {
                        "pause" => c.pause(true),
                        "resume" => c.pause(false),
                        "cancel" => c.cancel(),
                        _ => {}
                    }
                }
            });
        }
        let act = action_name(&cli.cmd);
        let app = App { json: cli.json, yes: cli.yes, password, ctl: ctl.clone() };
        let r = execute(&app, cli.cmd);
        if let Some(a) = act {
            let text = match &r {
                Ok(v) if v["stored_size"].is_u64() => format!("{}: {} added", v["source"].as_str().unwrap_or(""), human(v["stored_size"].as_u64().unwrap())),
                Ok(_) => "Completed".into(),
                Err(e) => format!("{e:#}"),
            };
            notify::record(a, "", r.is_ok(), &text);
        }
        r
    })();
    let code = match res {
        Ok(v) if cli.json => {
            println!("{}", serde_json::to_string(&Event::Result { data: v }).unwrap());
            0
        }
        Ok(v) => {
            print_human(&v);
            0
        }
        Err(e) => {
            if cli.json {
                println!("{}", serde_json::to_string(&Event::Error { text: format!("{e:#}") }).unwrap());
            } else {
                eprintln!("Error: {e:#}");
            }
            1
        }
    };
    std::process::exit(code);
}
