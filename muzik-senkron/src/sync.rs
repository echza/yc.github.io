//! Arka plan işleri: dosya tarama ve FTP (CX Dosya Yöneticisi) üzerinden gönderim.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use suppaftp::types::FileType;
use suppaftp::{FtpStream, Mode};

use crate::store::{Config, History, hash_file};
use crate::track::{Status, Track, is_audio, read_track};

// ---------------------------------------------------------------- tarama

pub enum ScanMsg {
    Track(Track),
    Log(String),
    Done,
}

/// Dosya/klasör/playlist yollarını açıp ses dosyalarını etiketleriyle birlikte gönderir.
pub fn scan(paths: Vec<PathBuf>, first_id: Arc<std::sync::atomic::AtomicU64>, tx: async_channel::Sender<ScanMsg>) {
    std::thread::spawn(move || {
        let mut stack: Vec<PathBuf> = paths;
        let mut seen_dirs = HashSet::new();
        while let Some(p) = stack.pop() {
            if p.is_dir() {
                if !seen_dirs.insert(p.canonicalize().unwrap_or(p.clone())) {
                    continue;
                }
                match std::fs::read_dir(&p) {
                    Ok(rd) => {
                        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                        children.sort();
                        children.reverse(); // stack olduğu için ters sırala → alfabetik işlenir
                        stack.extend(children);
                    }
                    Err(e) => {
                        let _ = tx.send_blocking(ScanMsg::Log(format!("Klasör okunamadı {}: {e}", p.display())));
                    }
                }
            } else if crate::playlist::is_playlist(&p) {
                match crate::playlist::parse(&p) {
                    Ok(list) => {
                        let _ = tx.send_blocking(ScanMsg::Log(format!(
                            "Playlist içe aktarılıyor: {} ({} giriş)",
                            p.display(),
                            list.len()
                        )));
                        let mut list: Vec<PathBuf> =
                            list.into_iter().filter(|x| !crate::playlist::is_playlist(x)).collect();
                        list.reverse();
                        for item in &list {
                            if !item.exists() {
                                let _ = tx.send_blocking(ScanMsg::Log(format!("  bulunamadı: {}", item.display())));
                            }
                        }
                        stack.extend(list.into_iter().filter(|x| x.exists()));
                    }
                    Err(e) => {
                        let _ = tx.send_blocking(ScanMsg::Log(format!("Playlist okunamadı {}: {e}", p.display())));
                    }
                }
            } else if is_audio(&p) {
                let id = first_id.fetch_add(1, Ordering::SeqCst);
                match read_track(&p, id) {
                    Ok(t) => {
                        if tx.send_blocking(ScanMsg::Track(t)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send_blocking(ScanMsg::Log(format!("Okunamadı {}: {e}", p.display())));
                    }
                }
            }
        }
        let _ = tx.send_blocking(ScanMsg::Done);
    });
}

// ---------------------------------------------------------------- FTP

pub enum SyncMsg {
    Status(u64, Status),
    Overall(f64, String),
    Log(String),
    Finished { sent: usize, skipped: usize, failed: usize },
}

fn connect(cfg: &Config) -> Result<FtpStream, String> {
    let addr = (cfg.host.trim(), cfg.port)
        .to_socket_addrs()
        .map_err(|e| format!("Adres çözülemedi: {e}"))?
        .next()
        .ok_or("Adres bulunamadı")?;
    let mut ftp = FtpStream::connect_timeout(addr, Duration::from_secs(8))
        .map_err(|e| format!("Bağlanılamadı ({addr}): {e}. Telefonda CX FTP servisi açık mı?"))?;
    let (u, p) = if cfg.anonymous || cfg.user.is_empty() {
        ("anonymous".to_string(), "anonymous@".to_string())
    } else {
        (cfg.user.clone(), cfg.password.clone())
    };
    ftp.login(u.as_str(), p.as_str()).map_err(|e| format!("Giriş başarısız: {e}"))?;
    // Türkçe karakterli dosya adları için
    let _ = ftp.opts("UTF8", Some("ON"));
    ftp.transfer_type(FileType::Binary).map_err(|e| format!("Binary mod: {e}"))?;
    ftp.set_mode(Mode::Passive);
    // Telefon PASV yanıtında yanlış IP verirse kontrol bağlantısının IP'sini kullan
    ftp.set_passive_nat_workaround(true);
    Ok(ftp)
}

pub fn test_connection(cfg: Config, tx: async_channel::Sender<Result<String, String>>) {
    std::thread::spawn(move || {
        let r = (|| {
            let mut ftp = connect(&cfg)?;
            let pwd = ftp.pwd().unwrap_or_else(|_| "?".into());
            let welcome = ftp.get_welcome_msg().unwrap_or("").trim().to_string();
            let base = normalize_base(&cfg.base_dir);
            let base_info = match ftp.cwd(&base) {
                Ok(_) => format!("hedef klasör \"{base}\" mevcut"),
                Err(_) => format!("hedef klasör \"{base}\" yok, ilk gönderimde oluşturulacak"),
            };
            let _ = ftp.quit();
            Ok(format!("Bağlantı başarılı. Kök: {pwd}; {base_info}. {welcome}"))
        })();
        let _ = tx.send_blocking(r);
    });
}

fn normalize_base(b: &str) -> String {
    let b = b.trim().trim_end_matches('/');
    if b.is_empty() {
        String::new()
    } else if b.starts_with('/') {
        b.to_string()
    } else {
        format!("/{b}")
    }
}

/// Uzak dosyalar hakkında önbellekli bilgi.
struct Remote {
    ftp: FtpStream,
    created_dirs: HashSet<String>,
    listings: HashMap<String, HashSet<String>>,
}

impl Remote {
    fn split(path: &str) -> (&str, &str) {
        path.rsplit_once('/').map(|(d, f)| (if d.is_empty() { "/" } else { d }, f)).unwrap_or(("/", path))
    }

    /// Dosya telefonda var mı? Önce SIZE, desteklenmezse klasör listesi (NLST).
    fn exists(&mut self, path: &str) -> Option<u64> {
        if let Ok(s) = self.ftp.size(path) {
            return Some(s as u64);
        }
        let (dir, name) = Self::split(path);
        if !self.listings.contains_key(dir) {
            let names: HashSet<String> = self
                .ftp
                .nlst(Some(dir))
                .unwrap_or_default()
                .into_iter()
                .map(|n| n.rsplit('/').next().unwrap_or(&n).trim().to_lowercase())
                .collect();
            self.listings.insert(dir.to_string(), names);
        }
        self.listings[dir].contains(&name.to_lowercase()).then_some(0)
    }

    fn mkdirs(&mut self, dir: &str) -> Result<(), String> {
        let mut cur = String::new();
        for part in dir.split('/').filter(|p| !p.is_empty()) {
            cur.push('/');
            cur.push_str(part);
            if self.created_dirs.contains(&cur) {
                continue;
            }
            if self.ftp.cwd(&cur).is_err() {
                self.ftp.mkdir(&cur).map_err(|e| format!("Klasör oluşturulamadı {cur}: {e}"))?;
                self.listings.insert(cur.clone(), HashSet::new());
            }
            self.created_dirs.insert(cur.clone());
        }
        Ok(())
    }
}

struct ProgressReader<'a, R> {
    inner: R,
    done: u64,
    total: u64,
    last: Instant,
    cb: &'a mut dyn FnMut(u64, u64),
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for ProgressReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "iptal edildi"));
        }
        let n = self.inner.read(buf)?;
        self.done += n as u64;
        if self.last.elapsed() > Duration::from_millis(150) || n == 0 {
            self.last = Instant::now();
            (self.cb)(self.done, self.total);
        }
        Ok(n)
    }
}

/// Listeyi telefona gönderir. Aynı şarkı tekrar gönderilmez:
///  1. İçerik özeti (BLAKE3) geçmişte varsa ve dosya telefonda hâlâ duruyorsa atlanır.
///  2. Hedef Sanatçı/Albüm/Dosya yolunda dosya zaten varsa atlanır (üzerine yaz seçili değilse).
///  3. Aynı oturumda aynı içerikli ikinci dosya da (1) sayesinde atlanır.
///  Yarım kalan yüklemeler ".part" uzantısıyla yapılıp sonda yeniden adlandırılır.
pub fn sync(cfg: Config, tracks: Vec<Track>, cancel: Arc<AtomicBool>, tx: async_channel::Sender<SyncMsg>) {
    std::thread::spawn(move || {
        let send = |m: SyncMsg| {
            let _ = tx.send_blocking(m);
        };
        let (mut sent, mut skipped, mut failed) = (0, 0, 0);
        let total_bytes: u64 = tracks.iter().map(|t| t.size).sum::<u64>().max(1);
        let mut done_bytes: u64 = 0;

        send(SyncMsg::Log(format!("{}:{} adresine bağlanılıyor…", cfg.host, cfg.port)));
        let ftp = match connect(&cfg) {
            Ok(f) => f,
            Err(e) => {
                send(SyncMsg::Log(e));
                send(SyncMsg::Finished { sent, skipped, failed: tracks.len() });
                return;
            }
        };
        let mut remote = Remote { ftp, created_dirs: HashSet::new(), listings: HashMap::new() };
        let mut history = History::load();
        let base = normalize_base(&cfg.base_dir);

        for (i, t) in tracks.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                send(SyncMsg::Log("Kullanıcı tarafından durduruldu.".into()));
                break;
            }
            let header = format!("[{}/{}] {} — {}", i + 1, tracks.len(), t.artist, t.title);
            send(SyncMsg::Overall(done_bytes as f64 / total_bytes as f64, header.clone()));
            let target = format!("{base}/{}", t.rel_path);

            let result: Result<Option<String>, String> = (|| {
                let hash = hash_file(&t.path).map_err(|e| format!("okunamadı: {e}"))?;

                if !cfg.overwrite {
                    if let Some(h) = history.entries.get(&hash).cloned() {
                        if remote.exists(&h.remote_path).is_some() {
                            return Ok(Some(format!("aynı şarkı zaten telefonda ({})", h.remote_path)));
                        }
                    }
                    if remote.exists(&target).is_some() {
                        history.record(hash, target.clone(), t.size);
                        return Ok(Some("hedefte zaten var".into()));
                    }
                }

                let (dir, name) = Remote::split(&target);
                let (dir, name) = (dir.to_string(), name.to_string());
                remote.mkdirs(&dir)?;
                let part = format!("{target}.part");
                let file = std::fs::File::open(&t.path).map_err(|e| e.to_string())?;
                let id = t.id;
                let base_done = done_bytes;
                let txc = tx.clone();
                let mut cb = |d: u64, tot: u64| {
                    let _ = txc.send_blocking(SyncMsg::Status(id, Status::Uploading(d as f64 / tot.max(1) as f64)));
                    let _ = txc.send_blocking(SyncMsg::Overall(
                        (base_done + d) as f64 / total_bytes as f64,
                        header.clone(),
                    ));
                };
                let mut reader = ProgressReader {
                    inner: std::io::BufReader::with_capacity(256 * 1024, file),
                    done: 0,
                    total: t.size,
                    last: Instant::now(),
                    cb: &mut cb,
                    cancel: &cancel,
                };
                if let Err(e) = remote.ftp.put_file(&part, &mut reader) {
                    let _ = remote.ftp.rm(&part);
                    return Err(format!("yükleme başarısız: {e}"));
                }
                if cfg.overwrite {
                    let _ = remote.ftp.rm(&target);
                }
                remote.ftp.rename(&part, &target).map_err(|e| format!("yeniden adlandırılamadı: {e}"))?;
                if let Some(s) = remote.ftp.size(&target).ok() {
                    if s as u64 != t.size {
                        return Err(format!("boyut uyuşmuyor ({s} ≠ {})", t.size));
                    }
                }
                remote.listings.entry(dir).or_default().insert(name.to_lowercase());
                history.record(hash, target.clone(), t.size);
                history.save();
                Ok(None)
            })();

            done_bytes += t.size;
            match result {
                Ok(None) => {
                    sent += 1;
                    send(SyncMsg::Status(t.id, Status::Sent));
                    send(SyncMsg::Log(format!("Gönderildi: {target}")));
                }
                Ok(Some(reason)) => {
                    skipped += 1;
                    send(SyncMsg::Status(t.id, Status::Skipped(reason.clone())));
                    send(SyncMsg::Log(format!("Atlandı ({reason}): {}", t.path.display())));
                }
                Err(e) => {
                    failed += 1;
                    send(SyncMsg::Status(t.id, Status::Error(e.clone())));
                    send(SyncMsg::Log(format!("HATA {}: {e}", t.path.display())));
                    // Bağlantı koptuysa yeniden bağlanmayı dene
                    if remote.ftp.noop().is_err() {
                        match connect(&cfg) {
                            Ok(f) => {
                                remote.ftp = f;
                                send(SyncMsg::Log("Yeniden bağlanıldı.".into()));
                            }
                            Err(e) => {
                                send(SyncMsg::Log(format!("Bağlantı koptu: {e}")));
                                failed += tracks.len() - i - 1;
                                break;
                            }
                        }
                    }
                }
            }
        }
        history.save();
        let _ = remote.ftp.quit();
        send(SyncMsg::Overall(1.0, "Tamamlandı".into()));
        send(SyncMsg::Finished { sent, skipped, failed });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Yerel bir FTP sunucusuna karşı uçtan uca test:
    /// MUZIK_TEST_FTP_PORT=2121 MUZIK_TEST_DIR=/yol cargo test -- --ignored
    #[test]
    #[ignore]
    fn end_to_end_against_local_ftp() {
        let port: u16 = std::env::var("MUZIK_TEST_FTP_PORT").unwrap().parse().unwrap();
        let dir = PathBuf::from(std::env::var("MUZIK_TEST_DIR").unwrap());
        let cfg = Config { host: "127.0.0.1".into(), port, base_dir: "/Music".into(), ..Default::default() };

        let run = |paths: Vec<PathBuf>| -> (usize, usize, usize) {
            let (tx, rx) = async_channel::unbounded();
            scan(paths, Arc::new(std::sync::atomic::AtomicU64::new(1)), tx);
            let mut tracks = Vec::new();
            while let Ok(m) = rx.recv_blocking() {
                match m {
                    ScanMsg::Track(t) => tracks.push(t),
                    ScanMsg::Log(l) => println!("scan: {l}"),
                    ScanMsg::Done => break,
                }
            }
            let (tx, rx) = async_channel::unbounded();
            sync(cfg.clone(), tracks, Arc::new(AtomicBool::new(false)), tx);
            while let Ok(m) = rx.recv_blocking() {
                match m {
                    SyncMsg::Log(l) => println!("sync: {l}"),
                    SyncMsg::Finished { sent, skipped, failed } => return (sent, skipped, failed),
                    _ => {}
                }
            }
            unreachable!()
        };
        let first = run(vec![dir.join("liste.m3u")]);
        println!("first: {first:?}");
        let second = run(vec![dir.clone()]);
        println!("second: {second:?}");
        assert_eq!(first.2, 0);
        assert_eq!(second.0, 0, "ikinci çalıştırmada hiçbir şey gönderilmemeli");
    }
}
