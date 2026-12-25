//! Backup repository ("vault").
//!
//! Layout: `vault.json` (+ copy), `packs/<aa>/<id>.pack` holding compressed and
//! AES-256-GCM sealed chunks, and `versions/<id>.sbv` with one self-contained
//! manifest per restore point. Manifests reference chunks by location, so any
//! version can be removed without breaking the others.
use crate::blockio::ReadAt;
use crate::layout::DiskLayout;
use crate::util::*;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use zeroize::Zeroizing;

pub type Hash = [u8; 32];
pub type PackId = [u8; 16];
const PACK_MAGIC: &[u8; 8] = b"SECTPK1\n";
const VER_MAGIC: &[u8; 8] = b"SECTVR1\n";
const PACK_HEAD: u64 = 40; // magic, pack id, session id

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Ref {
    pub hash: Hash,
    pub pack: u32,
    pub off: u64,
    pub clen: u32,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub enum Chunk {
    /// Not allocated by the filesystem; contents are irrelevant.
    Unused,
    Zero,
    Data(Ref),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Role {
    /// Boot code area in front of the first partition.
    Head,
    Partition(u32),
    /// Whole device, no partition awareness.
    Whole,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Stream {
    pub role: Role,
    pub size: u64,
    pub chunks: Vec<Chunk>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum EntryKind {
    Dir,
    File,
    Symlink(Vec<u8>),
    Hardlink(Vec<u8>),
    /// mode bits carry the type (fifo, device), value is rdev.
    Special(u64),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    /// Absolute path bytes without the leading slash.
    pub path: Vec<u8>,
    pub kind: EntryKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: (i64, i64),
    pub ctime: (i64, i64),
    pub size: u64,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    pub chunks: Vec<Ref>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Body {
    Disk { layout: DiskLayout, streams: Vec<Stream> },
    Files { roots: Vec<String>, entries: Vec<Entry> },
    /// Checkpoint of an interrupted backup.
    Partial(Vec<Ref>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub chunk_size: u32,
    pub packs: Vec<PackId>,
    pub body: Body,
}

impl Manifest {
    pub fn for_refs(&self, mut f: impl FnMut(&Ref)) {
        match &self.body {
            Body::Disk { streams, .. } => {
                for c in streams.iter().flat_map(|s| &s.chunks) {
                    if let Chunk::Data(r) = c {
                        f(r)
                    }
                }
            }
            Body::Files { entries, .. } => entries.iter().flat_map(|e| &e.chunks).for_each(f),
            Body::Partial(v) => v.iter().for_each(f),
        }
    }
    fn for_refs_mut(&mut self, mut f: impl FnMut(&mut Ref)) {
        match &mut self.body {
            Body::Disk { streams, .. } => {
                for c in streams.iter_mut().flat_map(|s| &mut s.chunks) {
                    if let Chunk::Data(r) = c {
                        f(r)
                    }
                }
            }
            Body::Files { entries, .. } => entries.iter_mut().flat_map(|e| &mut e.chunks).for_each(f),
            Body::Partial(v) => v.iter_mut().for_each(f),
        }
    }
    /// Drops pack table rows nothing points to.
    fn trim_packs(&mut self) {
        let old = std::mem::take(&mut self.packs);
        let mut map: HashMap<u32, u32> = HashMap::new();
        let mut packs = Vec::new();
        self.for_refs_mut(|r| {
            r.pack = *map.entry(r.pack).or_insert_with(|| {
                packs.push(old[r.pack as usize]);
                packs.len() as u32 - 1
            });
        });
        self.packs = packs;
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Full,
    Incremental,
    Differential,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub kind: String,
    pub mode: Mode,
    pub source: String,
    pub source_key: String,
    pub host: String,
    pub time: DateTime<Utc>,
    pub seconds: u64,
    /// Bytes of protected content.
    pub data_size: u64,
    /// Bytes this version added to the vault.
    pub stored_size: u64,
    pub items: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Note {
    pub pinned: bool,
    pub comment: String,
    pub verified: Option<DateTime<Utc>>,
    pub verify_ok: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Version {
    #[serde(flatten)]
    pub summary: Summary,
    #[serde(flatten)]
    pub note: Note,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Kdf {
    salt: String,
    mem_kib: u32,
    time: u32,
    lanes: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Config {
    format: u32,
    id: String,
    created: DateTime<Utc>,
    encrypted: bool,
    kdf: Option<Kdf>,
    /// Master key: hex, sealed with the password key when `encrypted`.
    key: String,
    chunk_size: u32,
    pack_size: u64,
    guard: bool,
}

#[derive(Clone, Debug)]
pub struct InitOptions {
    pub password: Option<String>,
    pub chunk_size: u32,
    pub pack_size: u64,
    /// Mark finished files immutable (chattr +i).
    pub guard: bool,
}
impl Default for InitOptions {
    fn default() -> Self {
        InitOptions { password: None, chunk_size: MIB as u32, pack_size: 512 * MIB, guard: false }
    }
}

pub struct Repo {
    pub root: PathBuf,
    cfg: Config,
    master: Zeroizing<[u8; 32]>,
}

fn seal(key: &[u8; 32], aad: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let nonce: [u8; 12] = rand::random();
    let ct = Aes256Gcm::new(key.into())
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: data, aad })
        .map_err(|_| anyhow!("encryption failed"))?;
    let mut out = nonce.to_vec();
    out.extend(ct);
    Ok(out)
}
fn unseal(key: &[u8; 32], aad: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 28 {
        bail!("sealed data is truncated");
    }
    Aes256Gcm::new(key.into())
        .decrypt(Nonce::from_slice(&data[..12]), Payload { msg: &data[12..], aad })
        .map_err(|_| anyhow!("authentication failed (wrong key or damaged data)"))
}

fn password_key(pw: &str, k: &Kdf) -> Result<Zeroizing<[u8; 32]>> {
    let p = argon2::Params::new(k.mem_kib, k.time, k.lanes, Some(32)).map_err(|e| anyhow!("kdf: {e}"))?;
    let mut out = Zeroizing::new([0u8; 32]);
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, p)
        .hash_password_into(pw.as_bytes(), &hex::decode(&k.salt)?, &mut *out)
        .map_err(|e| anyhow!("kdf: {e}"))?;
    Ok(out)
}

fn wrap_key(cfg: &mut Config, master: &[u8; 32], password: Option<&str>) -> Result<()> {
    match password {
        Some(pw) => {
            if pw.is_empty() {
                bail!("the password must not be empty");
            }
            let kdf = Kdf { salt: hex::encode(rand::random::<[u8; 16]>()), mem_kib: 64 * 1024, time: 3, lanes: 1 };
            cfg.key = hex::encode(seal(&*password_key(pw, &kdf)?, cfg.id.as_bytes(), master)?);
            cfg.kdf = Some(kdf);
            cfg.encrypted = true;
        }
        None => {
            cfg.key = hex::encode(master);
            cfg.kdf = None;
            cfg.encrypted = false;
        }
    }
    Ok(())
}

fn set_immutable(p: &Path, on: bool) -> bool {
    const GET: libc::c_ulong = 0x8008_6601;
    const SET: libc::c_ulong = 0x4008_6602;
    const IMM: libc::c_long = 0x10;
    let Ok(f) = File::open(p) else { return false };
    let mut fl: libc::c_long = 0;
    unsafe {
        if libc::ioctl(f.as_raw_fd(), GET as _, &mut fl) != 0 {
            return false;
        }
        let want = if on { fl | IMM } else { fl & !IMM };
        want == fl || libc::ioctl(f.as_raw_fd(), SET as _, &want) == 0
    }
}

/// Holds advisory locks until dropped.
pub struct Lock(#[allow(dead_code)] Vec<File>);

#[derive(Default, Debug, Clone, Serialize)]
pub struct PruneReport {
    pub removed_versions: usize,
    pub removed_packs: usize,
    pub rewritten_packs: usize,
    pub freed: u64,
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub versions: usize,
    pub chunks: usize,
    pub bytes: u64,
    pub damaged: Vec<String>,
}

impl Repo {
    pub fn exists(root: &Path) -> bool {
        root.join("vault.json").is_file() || root.join("vault.json.bak").is_file()
    }
    pub fn init(root: &Path, o: &InitOptions) -> Result<Repo> {
        if Self::exists(root) {
            bail!("{} already contains a vault", root.display());
        }
        if !o.chunk_size.is_power_of_two() || !(64 * KIB..=8 * MIB).contains(&(o.chunk_size as u64)) {
            bail!("chunk size must be a power of two between 64K and 8M");
        }
        if o.pack_size < 16 * MIB {
            bail!("pack (split) size must be at least 16M");
        }
        private_dir(root)?;
        private_dir(&root.join("packs"))?;
        private_dir(&root.join("versions"))?;
        let master = Zeroizing::new(rand::random::<[u8; 32]>());
        let mut cfg = Config {
            format: 1,
            id: hex::encode(rand::random::<[u8; 16]>()),
            created: Utc::now(),
            encrypted: false,
            kdf: None,
            key: String::new(),
            chunk_size: o.chunk_size,
            pack_size: o.pack_size,
            guard: o.guard,
        };
        wrap_key(&mut cfg, &master, o.password.as_deref())?;
        let r = Repo { root: root.into(), cfg, master };
        r.save_config()?;
        Ok(r)
    }
    fn save_config(&self) -> Result<()> {
        let j = serde_json::to_vec_pretty(&self.cfg)?;
        for n in ["vault.json", "vault.json.bak"] {
            let p = self.root.join(n);
            set_immutable(&p, false);
            write_atomic(&p, &j)?;
            if self.cfg.guard {
                set_immutable(&p, true);
            }
        }
        Ok(())
    }
    fn read_config(root: &Path) -> Result<Config> {
        let mut last = anyhow!("no vault found in {}", root.display());
        for n in ["vault.json", "vault.json.bak"] {
            match std::fs::read(root.join(n)) {
                Ok(b) => match serde_json::from_slice::<Config>(&b) {
                    Ok(c) if c.format == 1 => return Ok(c),
                    Ok(c) => last = anyhow!("unsupported vault format {}", c.format),
                    Err(e) => last = anyhow!("damaged {n}: {e}"),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => last = anyhow!("reading {n}: {e}"),
            }
        }
        Err(last)
    }
    pub fn needs_password(root: &Path) -> Result<bool> {
        Ok(Self::read_config(root)?.encrypted)
    }
    pub fn open(root: &Path, password: Option<&str>) -> Result<Repo> {
        let cfg = Self::read_config(root)?;
        let raw = hex::decode(&cfg.key)?;
        let raw = Zeroizing::new(if let Some(k) = &cfg.kdf {
            let pw = password.context("this vault is encrypted; a password is required")?;
            unseal(&*password_key(pw, k)?, cfg.id.as_bytes(), &raw).map_err(|_| anyhow!("wrong password"))?
        } else {
            raw
        });
        let master = Zeroizing::new(<[u8; 32]>::try_from(&raw[..]).map_err(|_| anyhow!("damaged vault key"))?);
        Ok(Repo { root: root.into(), cfg, master })
    }
    /// Re-wraps the master key; existing data stays as it is.
    pub fn change_password(&mut self, new: Option<&str>) -> Result<()> {
        let _l = self.lock_write()?;
        let m = self.master.clone();
        wrap_key(&mut self.cfg, &m, new)?;
        self.save_config()
    }
    pub fn encrypted(&self) -> bool {
        self.cfg.encrypted
    }
    pub fn guarded(&self) -> bool {
        self.cfg.guard
    }
    pub fn chunk_size(&self) -> u64 {
        self.cfg.chunk_size as u64
    }
    /// Turns write protection of finished backup files on or off.
    pub fn set_guard(&mut self, on: bool) -> Result<usize> {
        let _l = self.lock_write()?;
        self.cfg.guard = on;
        self.save_config()?;
        let mut n = 0;
        let mut failed = 0;
        for d in ["packs", "versions"] {
            for e in walkdir::WalkDir::new(self.root.join(d)).into_iter().flatten().filter(|e| e.file_type().is_file()) {
                if set_immutable(e.path(), on) {
                    n += 1
                } else {
                    failed += 1
                }
            }
        }
        if on && (failed > 0 || !set_immutable(&self.root.join("vault.json"), true)) {
            bail!("this filesystem or user cannot set the immutable flag (needs root and ext4/xfs/btrfs)");
        }
        Ok(n)
    }

    fn flock(&self, name: &str, op: i32) -> Result<File> {
        let p = self.root.join(name);
        let f = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&p).or_else(|_| File::open(&p))?;
        if unsafe { libc::flock(f.as_raw_fd(), op | libc::LOCK_NB) } != 0 {
            bail!("the vault is in use by another Sectora operation");
        }
        Ok(f)
    }
    pub fn lock_write(&self) -> Result<Lock> {
        Ok(Lock(vec![self.flock("write.lock", libc::LOCK_EX)?]))
    }
    pub fn lock_read(&self) -> Result<Lock> {
        // Read-only media cannot hold lock files, and cannot be pruned either.
        Ok(Lock(match self.flock("read.lock", libc::LOCK_SH) {
            Ok(f) => vec![f],
            Err(_) if !self.root.join("read.lock").exists() => vec![],
            Err(e) => return Err(e),
        }))
    }
    fn lock_exclusive(&self) -> Result<Lock> {
        Ok(Lock(vec![self.flock("write.lock", libc::LOCK_EX)?, self.flock("read.lock", libc::LOCK_EX)?]))
    }

    fn subkey(&self, label: &str, id: &[u8]) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(&self.master);
        h.update(label.as_bytes()).update(&[0]).update(id);
        *h.finalize().as_bytes()
    }
    pub fn hasher(&self) -> [u8; 32] {
        self.subkey("chunk-hash", b"")
    }

    fn ver_path(&self, id: &str, ext: &str) -> Result<PathBuf> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            bail!("invalid version id '{id}'");
        }
        Ok(self.root.join("versions").join(format!("{id}.{ext}")))
    }
    fn pack_path(&self, id: &PackId) -> PathBuf {
        let h = hex::encode(id);
        self.root.join("packs").join(&h[..2]).join(format!("{h}.pack"))
    }

    fn write_protected(&self, p: &Path, data: &[u8]) -> Result<()> {
        set_immutable(p, false);
        write_atomic(p, data)?;
        if self.cfg.guard {
            set_immutable(p, true);
        }
        Ok(())
    }
    fn remove(&self, p: &Path) -> Result<()> {
        set_immutable(p, false);
        match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", p.display())),
            _ => Ok(()),
        }
    }

    pub fn save_version(&self, ext: &str, s: &Summary, m: &mut Manifest) -> Result<u64> {
        m.trim_packs();
        let key = self.subkey("manifest", b"");
        let sum = seal(&key, format!("{}.sum", s.id).as_bytes(), &serde_json::to_vec(s)?)?;
        let body = zstd::encode_all(&bincode::serialize(m)?[..], 3)?;
        let body = seal(&key, format!("{}.body", s.id).as_bytes(), &body)?;
        let mut out = VER_MAGIC.to_vec();
        out.extend((sum.len() as u32).to_le_bytes());
        out.extend(sum);
        out.extend(body);
        self.write_protected(&self.ver_path(&s.id, ext)?, &out)?;
        Ok(out.len() as u64)
    }
    fn load_file(&self, id: &str, ext: &str, want_body: bool) -> Result<(Summary, Option<Manifest>)> {
        use std::io::Read;
        let p = self.ver_path(id, ext)?;
        let mut f = File::open(&p).with_context(|| format!("version '{id}' not found"))?;
        let mut head = [0u8; 12];
        f.read_exact(&mut head)?;
        if &head[..8] != VER_MAGIC {
            bail!("version '{id}' is damaged");
        }
        let n = u32::from_le_bytes(head[8..].try_into()?) as usize;
        if n > 16 * MIB as usize {
            bail!("version '{id}' is damaged");
        }
        let key = self.subkey("manifest", b"");
        let mut sum = vec![0; n];
        f.read_exact(&mut sum)?;
        let s: Summary = serde_json::from_slice(&unseal(&key, format!("{id}.sum").as_bytes(), &sum)?)?;
        let m = if want_body {
            let mut b = Vec::new();
            f.read_to_end(&mut b)?;
            let b = unseal(&key, format!("{id}.body").as_bytes(), &b).with_context(|| format!("version '{id}'"))?;
            Some(bincode::deserialize(&zstd::decode_all(&b[..])?)?)
        } else {
            None
        };
        Ok((s, m))
    }
    pub fn load(&self, id: &str) -> Result<(Summary, Manifest)> {
        let (s, m) = self.load_file(id, "sbv", true)?;
        Ok((s, m.unwrap()))
    }
    fn ids(&self, ext: &str) -> Result<Vec<String>> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(self.root.join("versions"))? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == ext) {
                v.push(p.file_stem().unwrap().to_string_lossy().into_owned());
            }
        }
        v.sort();
        Ok(v)
    }
    pub fn note(&self, id: &str) -> Note {
        (|| -> Result<Note> {
            let b = std::fs::read(self.ver_path(id, "note")?)?;
            Ok(serde_json::from_slice(&unseal(&self.subkey("note", b""), id.as_bytes(), &b)?)?)
        })()
        .unwrap_or_default()
    }
    pub fn set_note(&self, id: &str, f: impl FnOnce(&mut Note)) -> Result<()> {
        if !self.ver_path(id, "sbv")?.exists() {
            bail!("version '{id}' not found");
        }
        let mut n = self.note(id);
        f(&mut n);
        let b = seal(&self.subkey("note", b""), id.as_bytes(), &serde_json::to_vec(&n)?)?;
        self.write_protected(&self.ver_path(id, "note")?, &b)
    }
    /// Oldest first. Unreadable versions are returned by name in the second list.
    pub fn versions(&self) -> Result<(Vec<Version>, Vec<String>)> {
        let (mut ok, mut bad) = (Vec::new(), Vec::new());
        for id in self.ids("sbv")? {
            match self.load_file(&id, "sbv", false) {
                Ok((summary, _)) => ok.push(Version { note: self.note(&id), summary }),
                Err(_) => bad.push(id),
            }
        }
        ok.sort_by_key(|v| v.summary.time);
        Ok((ok, bad))
    }
    /// Accepts "latest" or a unique id prefix.
    pub fn resolve(&self, spec: &str) -> Result<String> {
        let (v, _) = self.versions()?;
        if spec == "latest" {
            return Ok(v.last().context("the vault holds no versions yet")?.summary.id.clone());
        }
        let hits: Vec<_> = v.iter().filter(|x| x.summary.id.starts_with(spec)).collect();
        match hits.len() {
            1 => Ok(hits[0].summary.id.clone()),
            0 => bail!("version '{spec}' not found"),
            _ => bail!("version '{spec}' is ambiguous"),
        }
    }
    pub fn new_id() -> String {
        format!("{}-{}", Local::now().format("%Y%m%d-%H%M%S"), hex::encode(rand::random::<[u8; 2]>()))
    }

    pub fn disk_usage(&self) -> u64 {
        walkdir::WalkDir::new(&self.root)
            .into_iter()
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    }

    /// Checks chunk hashes (or, when `quick`, only that every referenced byte range exists).
    pub fn verify(self: &Arc<Self>, ids: &[String], quick: bool, ctl: &Ctl) -> Result<VerifyReport> {
        let _l = self.lock_read()?;
        let mut rep = VerifyReport { versions: ids.len(), ..Default::default() };
        let mut seen: HashMap<(PackId, u64), (Ref, Vec<usize>)> = HashMap::new();
        let mut bad: HashSet<usize> = HashSet::new();
        for (i, id) in ids.iter().enumerate() {
            match self.load(id) {
                Ok((_, m)) => m.for_refs(|r| {
                    let e = seen.entry((m.packs[r.pack as usize], r.off)).or_insert((*r, vec![]));
                    if e.1.last() != Some(&i) {
                        e.1.push(i)
                    }
                }),
                Err(e) => {
                    ctl.warn(format!("{id}: {e:#}"));
                    bad.insert(i);
                }
            }
        }
        let mut list: Vec<_> = seen.into_iter().collect();
        list.sort_by_key(|((p, o), _)| (*p, *o));
        rep.chunks = list.len();
        rep.bytes = list.iter().map(|(_, (r, _))| r.len as u64).sum();
        ctl.begin("Verifying backup", rep.bytes);
        let reader = Reader::new(self.clone(), vec![]);
        let res = par_map(list.len(), |i| {
            let ((pack, _), (r, _)) = &list[i];
            let ok = if quick {
                std::fs::metadata(self.pack_path(pack)).is_ok_and(|m| m.len() >= r.off + r.clen as u64)
            } else {
                reader.fetch(pack, r).is_ok()
            };
            ctl.advance(r.len as u64)?;
            Ok(ok)
        })?;
        for (ok, (_, (_, vs))) in res.iter().zip(&list) {
            if !ok {
                bad.extend(vs);
            }
        }
        for (i, id) in ids.iter().enumerate() {
            let ok = !bad.contains(&i);
            if !ok {
                rep.damaged.push(id.clone());
            }
            if !quick {
                // Fails harmlessly on read-only media.
                let _ = self.set_note(id, |n| {
                    n.verified = Some(Utc::now());
                    n.verify_ok = Some(ok);
                });
            }
        }
        ctl.finish();
        Ok(rep)
    }

    /// Deletes versions, drops unreferenced packs and rewrites packs that are mostly garbage.
    pub fn delete(self: &Arc<Self>, ids: &[String], ctl: &Ctl) -> Result<PruneReport> {
        let _l = self.lock_exclusive()?;
        for id in ids {
            if self.note(id).pinned {
                bail!("version '{id}' is pinned; unpin it first");
            }
        }
        for id in ids {
            self.remove(&self.ver_path(id, "sbv")?)?;
            self.remove(&self.ver_path(id, "note")?)?;
        }
        let mut rep = self.collect(ctl)?;
        rep.removed_versions = ids.len();
        Ok(rep)
    }

    fn collect(self: &Arc<Self>, ctl: &Ctl) -> Result<PruneReport> {
        let mut rep = PruneReport::default();
        let mut live: HashMap<PackId, HashMap<u64, Ref>> = HashMap::new();
        let mut users: HashMap<PackId, HashSet<(String, &'static str)>> = HashMap::new();
        for ext in ["sbv", "part"] {
            for id in self.ids(ext)? {
                // An unreadable manifest might still reference anything: stop rather than guess.
                let (_, m) = self.load_file(&id, ext, true).with_context(|| {
                    format!("cannot reclaim space while version '{id}' is unreadable; delete it explicitly first")
                })?;
                let m = m.unwrap();
                m.for_refs(|r| {
                    let p = m.packs[r.pack as usize];
                    live.entry(p).or_default().insert(r.off, *r);
                });
                for p in &m.packs {
                    users.entry(*p).or_default().insert((id.clone(), ext));
                }
            }
        }
        let mut sparse = Vec::new();
        for e in walkdir::WalkDir::new(self.root.join("packs")).into_iter() {
            let e = e?;
            if !e.file_type().is_file() {
                continue;
            }
            let size = e.metadata()?.len();
            let id = e.path().file_stem().and_then(|s| hex::decode(s.to_string_lossy().as_ref()).ok());
            let Some(id) = id.and_then(|v| PackId::try_from(&v[..]).ok()) else { continue };
            match live.get(&id) {
                None => {
                    self.remove(e.path())?;
                    rep.removed_packs += 1;
                    rep.freed += size;
                }
                Some(l) => {
                    let used: u64 = l.values().map(|r| r.clen as u64).sum();
                    if used * 10 < size * 6 {
                        sparse.push((id, size));
                    }
                }
            }
        }
        if sparse.is_empty() {
            return Ok(rep);
        }
        // Copy live chunks into fresh packs, repoint manifests, then drop the old packs.
        ctl.begin("Consolidating", sparse.iter().map(|s| s.1).sum());
        let sink = Sink::new(self.clone(), 3)?;
        let reader = Reader::new(self.clone(), vec![]);
        let mut moved: HashMap<(PackId, u64), Ref> = HashMap::new();
        for (id, size) in &sparse {
            let mut refs: Vec<_> = live[id].values().collect();
            refs.sort_by_key(|r| r.off);
            for r in refs {
                moved.insert((*id, r.off), sink.append(&r.hash, &reader.fetch(id, r)?)?);
            }
            ctl.advance(*size)?;
        }
        let packs = sink.seal()?;
        let touched: HashSet<_> = sparse.iter().flat_map(|(id, _)| users[id].iter().cloned()).collect();
        for (id, ext) in touched {
            let (s, m) = self.load_file(&id, ext, true)?;
            let mut m = m.unwrap();
            let base = m.packs.len() as u32;
            let old = m.packs.clone();
            m.packs.extend(&packs);
            m.for_refs_mut(|r| {
                if let Some(n) = moved.get(&(old[r.pack as usize], r.off)) {
                    *r = Ref { pack: base + n.pack, ..*n };
                }
            });
            self.save_version(ext, &s, &mut m)?;
        }
        for (id, size) in &sparse {
            self.remove(&self.pack_path(id))?;
            rep.rewritten_packs += 1;
            rep.freed += size;
        }
        rep.freed = rep.freed.saturating_sub(sink.stored());
        Ok(rep)
    }
}

struct PackOut {
    file: File,
    id: PackId,
    index: u32,
    pos: u64,
}
struct SinkState {
    packs: Vec<PackId>,
    cur: Option<PackOut>,
    fresh: Vec<Ref>,
    stored: u64,
}

/// Where a running backup puts its chunks. Deduplicates against `known`.
pub struct Sink {
    pub repo: Arc<Repo>,
    level: i32,
    session: [u8; 16],
    key: [u8; 32],
    hash_key: [u8; 32],
    known: RwLock<HashMap<Hash, Ref>>,
    st: Mutex<SinkState>,
    checkpoint: Option<Summary>,
}

impl Sink {
    pub fn new(repo: Arc<Repo>, level: i32) -> Result<Sink> {
        let session: [u8; 16] = rand::random();
        Ok(Sink {
            key: repo.subkey("session", &session),
            hash_key: repo.hasher(),
            repo,
            level,
            session,
            known: Default::default(),
            st: Mutex::new(SinkState { packs: vec![], cur: None, fresh: vec![], stored: 0 }),
            checkpoint: None,
        })
    }
    /// Prepares a backup session: picks what may be reused according to `mode`.
    pub fn for_backup(repo: Arc<Repo>, level: i32, sum: &Summary, ctl: &Ctl) -> Result<Sink> {
        let mut s = Self::new(repo.clone(), level)?;
        let (vers, bad) = repo.versions()?;
        if !bad.is_empty() {
            ctl.warn(format!("{} unreadable version(s) in the vault were ignored", bad.len()));
        }
        let mine = |x: &Summary| x.source_key == sum.source_key;
        let ids: Vec<String> = match sum.mode {
            Mode::Full => vec![],
            Mode::Incremental => vers.iter().map(|v| v.summary.id.clone()).collect(),
            Mode::Differential => vers
                .iter()
                .rev()
                .find(|v| v.summary.mode == Mode::Full && mine(&v.summary))
                .map(|v| v.summary.id.clone())
                .into_iter()
                .collect(),
        };
        // Newer copies win, so later versions do not depend on older fulls needlessly.
        for id in ids {
            match repo.load(&id) {
                Ok((_, m)) => s.learn(&m),
                Err(e) => ctl.warn(format!("not reusing {id}: {e:#}")),
            }
        }
        for id in repo.ids("part")? {
            if let Ok((ps, Some(m))) = repo.load_file(&id, "part", true) {
                if mine(&ps) && ps.mode == sum.mode {
                    ctl.info("Resuming: reusing data from an interrupted backup");
                    s.learn(&m);
                }
            }
        }
        s.checkpoint = Some(sum.clone());
        Ok(s)
    }
    fn learn(&mut self, m: &Manifest) {
        let st = self.st.get_mut().unwrap();
        let known = self.known.get_mut().unwrap();
        let mut at: HashMap<PackId, u32> = st.packs.iter().enumerate().map(|(i, p)| (*p, i as u32)).collect();
        let map: Vec<Option<u32>> = m
            .packs
            .iter()
            .map(|p| {
                // Never dedupe against a pack that has gone missing.
                if !self.repo.pack_path(p).exists() {
                    return None;
                }
                Some(*at.entry(*p).or_insert_with(|| {
                    st.packs.push(*p);
                    st.packs.len() as u32 - 1
                }))
            })
            .collect();
        m.for_refs(|r| {
            if let Some(pack) = map[r.pack as usize] {
                known.insert(r.hash, Ref { pack, ..*r });
            }
        });
    }
    /// Translates refs of an older manifest into this session, if they are all reusable.
    pub fn adopt(&self, refs: &[Ref]) -> Option<Vec<Ref>> {
        let k = self.known.read().unwrap();
        refs.iter().map(|r| k.get(&r.hash).copied()).collect()
    }
    pub fn put(&self, data: &[u8]) -> Result<Ref> {
        let hash = *blake3::keyed_hash(&self.hash_key, data).as_bytes();
        if let Some(r) = self.known.read().unwrap().get(&hash) {
            return Ok(*r);
        }
        self.append(&hash, data)
    }
    fn append(&self, hash: &Hash, data: &[u8]) -> Result<Ref> {
        let mut plain = Vec::with_capacity(data.len() / 2 + 64);
        if self.level > 0 {
            plain.push(1);
            zstd::stream::copy_encode(data, &mut plain, self.level)?;
        }
        if self.level <= 0 || plain.len() > data.len() {
            plain.clear();
            plain.push(0);
            plain.extend_from_slice(data);
        }
        let blob = seal(&self.key, b"chunk", &plain)?;
        let mut st = self.st.lock().unwrap();
        if let Some(r) = self.known.read().unwrap().get(hash) {
            return Ok(*r); // another thread was faster
        }
        if st.cur.as_ref().is_some_and(|c| c.pos + blob.len() as u64 > self.repo.cfg.pack_size) {
            self.close_pack(&mut st)?;
        }
        if st.cur.is_none() {
            let id: PackId = rand::random();
            let p = self.repo.pack_path(&id);
            private_dir(p.parent().unwrap())?;
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p)?;
            file.write_all(PACK_MAGIC)?;
            file.write_all(&id)?;
            file.write_all(&self.session)?;
            st.packs.push(id);
            st.cur = Some(PackOut { file, id, index: st.packs.len() as u32 - 1, pos: PACK_HEAD });
        }
        let c = st.cur.as_mut().unwrap();
        c.file.write_all(&blob).context("writing to the vault")?;
        let r = Ref { hash: *hash, pack: c.index, off: c.pos, clen: blob.len() as u32, len: data.len() as u32 };
        c.pos += blob.len() as u64;
        st.stored += blob.len() as u64;
        st.fresh.push(r);
        self.known.write().unwrap().insert(*hash, r);
        Ok(r)
    }
    fn close_pack(&self, st: &mut SinkState) -> Result<()> {
        if let Some(c) = st.cur.take() {
            c.file.sync_all()?;
            let p = self.repo.pack_path(&c.id);
            File::open(p.parent().unwrap())?.sync_all()?;
            if self.repo.cfg.guard {
                set_immutable(&p, true);
            }
            if let Some(s) = &self.checkpoint {
                let mut m = Manifest {
                    chunk_size: self.repo.cfg.chunk_size,
                    packs: st.packs.clone(),
                    body: Body::Partial(st.fresh.clone()),
                };
                self.repo.save_version("part", s, &mut m)?;
            }
        }
        Ok(())
    }
    fn seal(&self) -> Result<Vec<PackId>> {
        let mut st = self.st.lock().unwrap();
        self.close_pack(&mut st)?;
        Ok(st.packs.clone())
    }
    pub fn stored(&self) -> u64 {
        self.st.lock().unwrap().stored
    }
    /// Keeps what was written so far so that the next run can continue from it.
    pub fn abandon(&self) {
        let _ = self.seal();
    }
    /// Flushes everything and publishes the version.
    pub fn commit(&self, sum: &mut Summary, body: Body) -> Result<()> {
        let packs = self.seal()?;
        sum.stored_size = self.stored();
        let mut m = Manifest { chunk_size: self.repo.cfg.chunk_size, packs, body };
        self.repo.save_version("sbv", sum, &mut m)?;
        for id in self.repo.ids("part")? {
            let done = match self.repo.load_file(&id, "part", false) {
                Ok((s, _)) => s.source_key == sum.source_key,
                Err(_) => true,
            };
            if done {
                self.repo.remove(&self.repo.ver_path(&id, "part")?)?;
            }
        }
        Ok(())
    }
}

type Opened = (Arc<File>, [u8; 32]);

/// Cached, verified chunk reads.
pub struct Reader {
    repo: Arc<Repo>,
    packs: Vec<PackId>,
    hash_key: [u8; 32],
    files: Mutex<lru::LruCache<PackId, Opened>>,
    cache: Mutex<lru::LruCache<Hash, Arc<Vec<u8>>>>,
}
impl Reader {
    pub fn new(repo: Arc<Repo>, packs: Vec<PackId>) -> Reader {
        Reader {
            hash_key: repo.hasher(),
            repo,
            packs,
            files: Mutex::new(lru::LruCache::new(64.try_into().unwrap())),
            cache: Mutex::new(lru::LruCache::new(96.try_into().unwrap())),
        }
    }
    fn open(&self, id: &PackId) -> Result<Opened> {
        if let Some(f) = self.files.lock().unwrap().get(id) {
            return Ok(f.clone());
        }
        let p = self.repo.pack_path(id);
        let f = File::open(&p).with_context(|| format!("backup data file {} is missing", p.display()))?;
        let mut h = [0u8; PACK_HEAD as usize];
        f.read_exact_at(&mut h, 0)?;
        if &h[..8] != PACK_MAGIC || h[8..24] != id[..] {
            bail!("backup data file {} is damaged", p.display());
        }
        let v = (Arc::new(f), self.repo.subkey("session", &h[24..40]));
        self.files.lock().unwrap().put(*id, v.clone());
        Ok(v)
    }
    fn fetch(&self, pack: &PackId, r: &Ref) -> Result<Vec<u8>> {
        let (f, key) = self.open(pack)?;
        let mut b = vec![0; r.clen as usize];
        f.read_exact_at(&mut b, r.off).context("backup data is truncated")?;
        let plain = unseal(&key, b"chunk", &b).context("backup data is damaged")?;
        let data = match plain.first() {
            Some(1) => zstd::bulk::decompress(&plain[1..], r.len as usize)?,
            Some(0) => plain[1..].to_vec(),
            _ => bail!("backup data is damaged"),
        };
        if data.len() != r.len as usize || *blake3::keyed_hash(&self.hash_key, &data).as_bytes() != r.hash {
            bail!("backup data does not match its checksum");
        }
        Ok(data)
    }
    pub fn read(&self, r: &Ref) -> Result<Vec<u8>> {
        self.fetch(&self.packs[r.pack as usize], r)
    }
    pub fn read_cached(&self, r: &Ref) -> Result<Arc<Vec<u8>>> {
        if let Some(d) = self.cache.lock().unwrap().get(&r.hash) {
            return Ok(d.clone());
        }
        let d = Arc::new(self.read(r)?);
        self.cache.lock().unwrap().put(r.hash, d.clone());
        Ok(d)
    }
    pub fn hash_key(&self) -> [u8; 32] {
        self.hash_key
    }
    pub fn hash(&self, d: &[u8]) -> Hash {
        *blake3::keyed_hash(&self.hash_key, d).as_bytes()
    }
}

/// A stored stream as a readable device.
pub struct StreamSource {
    pub reader: Arc<Reader>,
    pub stream: Stream,
    pub chunk: u64,
}
impl ReadAt for StreamSource {
    fn size(&self) -> u64 {
        self.stream.size
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> Result<()> {
        if off + buf.len() as u64 > self.stream.size {
            bail!("read past the end of the stored volume");
        }
        let mut pos = 0;
        while pos < buf.len() {
            let o = off + pos as u64;
            let (i, within) = ((o / self.chunk) as usize, (o % self.chunk) as usize);
            let n = (self.chunk as usize - within).min(buf.len() - pos);
            match &self.stream.chunks[i] {
                Chunk::Data(r) => buf[pos..pos + n].copy_from_slice(&self.reader.read_cached(r)?[within..within + n]),
                _ => buf[pos..pos + n].fill(0),
            }
            pos += n;
        }
        Ok(())
    }
}

/// Which versions to keep. All rules combine; `None`/0 disables one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Retention {
    pub keep_last: u32,
    pub daily: u32,
    pub weekly: u32,
    pub monthly: u32,
    pub yearly: u32,
    /// Remove anything older than this many days (the newest version always stays).
    pub max_age_days: u32,
    /// Remove oldest versions until the vault fits.
    pub max_total: u64,
}
impl Retention {
    pub fn is_off(&self) -> bool {
        *self == Self::default()
    }
    /// Ids to remove among one source's versions (oldest first), ignoring `max_total`.
    pub fn expired(&self, versions: &[Version], now: DateTime<Utc>) -> Vec<String> {
        let counted = self.keep_last + self.daily + self.weekly + self.monthly + self.yearly > 0;
        let mut keep: HashSet<&str> = HashSet::new();
        for v in versions.iter().rev().take(self.keep_last.max(1) as usize) {
            keep.insert(&v.summary.id);
        }
        for (n, fmt) in [(self.daily, "%Y-%j"), (self.weekly, "%G-%V"), (self.monthly, "%Y-%m"), (self.yearly, "%Y")] {
            let mut buckets: BTreeMap<String, &str> = BTreeMap::new();
            for v in versions {
                // Later versions overwrite: the newest of each period represents it.
                buckets.insert(v.summary.time.with_timezone(&Local).format(fmt).to_string(), &v.summary.id);
            }
            keep.extend(buckets.values().rev().take(n as usize));
        }
        let newest = versions.last().map(|v| v.summary.id.as_str());
        versions
            .iter()
            .filter(|v| {
                let id = v.summary.id.as_str();
                let old = self.max_age_days > 0 && (now - v.summary.time).num_days() >= self.max_age_days as i64;
                !v.note.pinned && Some(id) != newest && ((counted && !keep.contains(id)) || old)
            })
            .map(|v| v.summary.id.clone())
            .collect()
    }
}

pub fn apply_retention(repo: &Arc<Repo>, ret: &Retention, source_key: Option<&str>, dry: bool, ctl: &Ctl) -> Result<(Vec<String>, PruneReport)> {
    let (all, _) = repo.versions()?;
    let mut groups: BTreeMap<String, Vec<Version>> = BTreeMap::new();
    for v in all {
        if source_key.is_none_or(|k| k == v.summary.source_key) {
            groups.entry(v.summary.source_key.clone()).or_default().push(v);
        }
    }
    let mut gone = Vec::new();
    for g in groups.values() {
        gone.extend(ret.expired(g, Utc::now()));
    }
    if dry {
        return Ok((gone, PruneReport::default()));
    }
    let mut rep = repo.delete(&gone, ctl)?;
    if ret.max_total > 0 {
        while repo.disk_usage() > ret.max_total {
            let next = groups
                .values()
                .flat_map(|g| {
                    let left: Vec<_> = g.iter().filter(|v| !gone.contains(&v.summary.id)).collect();
                    let n = left.len().saturating_sub(1);
                    left.into_iter().take(n).filter(|v| !v.note.pinned)
                })
                .min_by_key(|v| v.summary.time)
                .map(|v| v.summary.id.clone());
            let Some(id) = next else {
                ctl.warn("the vault is above its size limit, but only the newest or pinned versions are left");
                break;
            };
            let r = repo.delete(std::slice::from_ref(&id), ctl)?;
            rep.removed_versions += 1;
            rep.removed_packs += r.removed_packs;
            rep.rewritten_packs += r.rewritten_packs;
            rep.freed += r.freed;
            gone.push(id);
        }
    }
    Ok((gone, rep))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sum(id: &str, mode: Mode, time: DateTime<Utc>) -> Summary {
        Summary {
            id: id.into(), kind: "files".into(), mode, source: "s".into(), source_key: "k".into(), host: "h".into(),
            time, seconds: 0, data_size: 0, stored_size: 0, items: 0,
        }
    }
    fn noise(seed: u64, n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        blake3::Hasher::new().update(&seed.to_le_bytes()).finalize_xof().fill(&mut v);
        v
    }
    fn store(repo: &Arc<Repo>, id: &str, mode: Mode, blocks: &[Vec<u8>]) -> Summary {
        let mut s = sum(id, mode, Utc::now());
        let sink = Sink::for_backup(repo.clone(), 3, &s, &Ctl::silent()).unwrap();
        let chunks = blocks.iter().map(|b| Chunk::Data(sink.put(b).unwrap())).collect();
        let st = Stream { role: Role::Whole, size: blocks.iter().map(|b| b.len() as u64).sum(), chunks };
        sink.commit(&mut s, Body::Disk { layout: Default::default(), streams: vec![st] }).unwrap();
        s
    }
    fn check(repo: &Arc<Repo>, id: &str, blocks: &[Vec<u8>]) {
        let (_, m) = repo.load(id).unwrap();
        let rd = Arc::new(Reader::new(repo.clone(), m.packs.clone()));
        let Body::Disk { streams, .. } = m.body else { panic!() };
        let src = StreamSource { reader: rd, stream: streams[0].clone(), chunk: 65536 };
        assert_eq!(src.read_vec(0, src.size() as usize).unwrap(), blocks.concat());
    }
    fn fresh(d: &Path, pw: Option<&str>) -> Arc<Repo> {
        let o = InitOptions { password: pw.map(Into::into), chunk_size: 65536, pack_size: 16 * MIB, guard: false };
        Arc::new(Repo::init(d, &o).unwrap())
    }

    #[test]
    fn password_and_rekey() {
        let d = tempfile::tempdir().unwrap();
        let mut r = Repo::init(d.path(), &InitOptions { password: Some("a".into()), ..Default::default() }).unwrap();
        assert!(Repo::open(d.path(), Some("b")).is_err() && Repo::open(d.path(), None).is_err());
        r.change_password(Some("b")).unwrap();
        assert!(Repo::open(d.path(), Some("a")).is_err());
        std::fs::write(d.path().join("vault.json"), "garbage").unwrap();
        Repo::open(d.path(), Some("b")).unwrap(); // from the copy
    }
    #[test]
    fn modes_dedupe_as_documented() {
        let d = tempfile::tempdir().unwrap();
        let r = fresh(d.path(), Some("pw"));
        let mut b: Vec<_> = (0..20).map(|i| noise(i, 65536)).collect();
        let full = store(&r, "a", Mode::Full, &b).stored_size;
        assert!(full > 20 * 65536);
        b[3] = noise(100, 65536);
        let inc = store(&r, "b", Mode::Incremental, &b).stored_size;
        assert!(inc < 2 * 65536 && inc > 65536);
        b[4] = noise(101, 65536);
        let diff = store(&r, "c", Mode::Differential, &b).stored_size;
        assert!(diff > 2 * 65536 && diff < 3 * 65536, "differential stores everything since the full");
        assert!(store(&r, "d", Mode::Full, &b).stored_size > 20 * 65536);
        check(&r, "d", &b);
        // Removing the full must leave later versions intact.
        r.delete(&["a".into()], &Ctl::silent()).unwrap();
        check(&r, "c", &b);
        assert!(r.verify(&["b".into(), "c".into(), "d".into()], false, &Ctl::silent()).unwrap().damaged.is_empty());
    }
    #[test]
    fn consolidation_reclaims_space() {
        let d = tempfile::tempdir().unwrap();
        let r = fresh(d.path(), None);
        let a: Vec<_> = (0..64).map(|i| noise(i, 65536)).collect();
        store(&r, "a", Mode::Full, &a);
        let b = a[..5].to_vec();
        store(&r, "b", Mode::Incremental, &b);
        let before = r.disk_usage();
        let rep = r.delete(&["a".into()], &Ctl::silent()).unwrap();
        assert_eq!(rep.rewritten_packs, 1);
        assert!(r.disk_usage() < before / 5);
        check(&r, "b", &b);
    }
    #[test]
    fn corruption_is_detected() {
        let d = tempfile::tempdir().unwrap();
        let r = fresh(d.path(), None);
        store(&r, "a", Mode::Full, &[noise(1, 65536), noise(2, 65536)]);
        let p = walkdir::WalkDir::new(d.path().join("packs")).into_iter().flatten().find(|e| e.file_type().is_file()).unwrap();
        let mut raw = std::fs::read(p.path()).unwrap();
        raw[1000] ^= 1;
        std::fs::write(p.path(), raw).unwrap();
        assert_eq!(r.verify(&["a".into()], false, &Ctl::silent()).unwrap().damaged, ["a"]);
        assert_eq!(r.note("a").verify_ok, Some(false));
    }
    #[test]
    fn interrupted_backup_resumes() {
        let d = tempfile::tempdir().unwrap();
        let r = fresh(d.path(), None);
        let b: Vec<_> = (0..20).map(|i| noise(i, 65536)).collect();
        let sink = Sink::for_backup(r.clone(), 3, &sum("p", Mode::Full, Utc::now()), &Ctl::silent()).unwrap();
        for x in &b[..15] {
            sink.put(x).unwrap();
        }
        sink.abandon();
        let s = store(&r, "q", Mode::Full, &b);
        assert!(s.stored_size < 6 * 65536);
        assert!(r.ids("part").unwrap().is_empty());
        check(&r, "q", &b);
    }
    #[test]
    fn retention_gfs_and_pins() {
        let now = Utc::now();
        let mk = |days: i64, pinned| Version {
            summary: sum(&format!("v{days:03}"), Mode::Full, now - chrono::Duration::days(days)),
            note: Note { pinned, ..Default::default() },
        };
        let mut vs: Vec<_> = (0..60).rev().map(|d| mk(d, d == 50)).collect();
        let r = Retention { keep_last: 3, daily: 7, ..Default::default() };
        let gone = r.expired(&vs, now);
        assert_eq!(vs.len() - gone.len(), 8);
        assert!(!gone.contains(&"v050".into()) && !gone.contains(&"v000".into()));
        let r = Retention { max_age_days: 10, ..Default::default() };
        assert_eq!(r.expired(&vs, now).len(), 49);
        vs = vec![mk(99, false)];
        assert!(r.expired(&vs, now).is_empty(), "the only version is never removed");
        assert!(Retention::default().expired(&vs, now).is_empty());
    }
}
