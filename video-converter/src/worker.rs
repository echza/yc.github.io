//! Çok çekirdekli iş havuzu.
//!
//! Paralellik iki seviyede sağlanır:
//!  1. Aynı anda `workers` adet ffmpeg süreci çalışır (dosya düzeyinde paralellik).
//!  2. Her ffmpeg süreci `threads` iş parçacığı kullanır (kodlayıcı düzeyinde paralellik).
//!
//! İş parçacıkları kuyruktan iş çekip GUI'ye `Event` mesajları gönderir.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::ffmpeg::{self, ProgressLine, Settings};

pub struct Job {
    pub id: u64,
    pub input: PathBuf,
    pub output: PathBuf,
    pub settings: Settings,
}

pub enum Event {
    Started { id: u64, output: PathBuf },
    Progress { id: u64, fraction: Option<f64>, speed: Option<f64> },
    Finished { id: u64, result: Result<(), String> },
    AllDone,
}

type Children = Arc<Mutex<HashMap<u64, Child>>>;

/// Çalışan bir dönüşüm partisinin kontrolü.
#[derive(Clone)]
pub struct PoolHandle {
    cancel: Arc<AtomicBool>,
    children: Children,
}

impl PoolHandle {
    /// Kuyruktaki işleri iptal eder ve çalışan ffmpeg süreçlerini sonlandırır.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        for child in self.children.lock().unwrap().values_mut() {
            let _ = child.kill();
        }
    }
}

pub fn start(jobs: Vec<Job>, workers: usize, tx: async_channel::Sender<Event>) -> PoolHandle {
    let workers = workers.clamp(1, jobs.len().max(1));
    let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
    let handle = PoolHandle {
        cancel: Arc::new(AtomicBool::new(false)),
        children: Arc::new(Mutex::new(HashMap::new())),
    };

    let mut threads = Vec::with_capacity(workers);
    for i in 0..workers {
        let queue = queue.clone();
        let handle = handle.clone();
        let tx = tx.clone();
        let t = thread::Builder::new()
            .name(format!("donusturucu-{i}"))
            .spawn(move || loop {
                let job = queue.lock().unwrap().pop_front();
                let Some(job) = job else { break };
                if handle.cancel.load(Ordering::SeqCst) {
                    let _ = tx.send_blocking(Event::Finished {
                        id: job.id,
                        result: Err("İptal edildi".into()),
                    });
                    continue;
                }
                let id = job.id;
                let result = run_job(&job, &handle, &tx);
                if result.is_err() {
                    // Yarım kalmış çıktıyı temizle.
                    let _ = std::fs::remove_file(&job.output);
                }
                let _ = tx.send_blocking(Event::Finished { id, result });
            })
            .expect("iş parçacığı başlatılamadı");
        threads.push(t);
    }

    // Tüm işçiler bittiğinde GUI'ye haber veren koordinatör.
    thread::spawn(move || {
        for t in threads {
            let _ = t.join();
        }
        let _ = tx.send_blocking(Event::AllDone);
    });

    handle
}

fn run_job(job: &Job, handle: &PoolHandle, tx: &async_channel::Sender<Event>) -> Result<(), String> {
    let duration = ffmpeg::probe_duration(&job.input);
    let args = ffmpeg::build_args(&job.input, &job.output, &job.settings);

    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg başlatılamadı: {e}"))?;

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    // stderr'i ayrı iş parçacığında oku (tampon dolup kilitlenmesin);
    // hata mesajı için son satırları sakla.
    let err_reader = thread::spawn(move || {
        let mut tail: VecDeque<String> = VecDeque::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tail.len() == 6 {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        tail.into_iter().collect::<Vec<_>>().join("\n")
    });

    handle.children.lock().unwrap().insert(job.id, child);
    if handle.cancel.load(Ordering::SeqCst) {
        if let Some(c) = handle.children.lock().unwrap().get_mut(&job.id) {
            let _ = c.kill();
        }
    }

    let _ = tx.send_blocking(Event::Started { id: job.id, output: job.output.clone() });

    let mut speed = None;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        match ffmpeg::parse_progress_line(&line) {
            ProgressLine::Speed(v) => speed = Some(v),
            ProgressLine::Time(t) => {
                let fraction = duration.map(|d| (t / d).clamp(0.0, 1.0));
                let _ = tx.send_blocking(Event::Progress { id: job.id, fraction, speed });
            }
            ProgressLine::End => {
                let _ = tx.send_blocking(Event::Progress { id: job.id, fraction: Some(1.0), speed });
            }
            ProgressLine::Other => {}
        }
    }

    // stdout kapandı: süreç bitti ya da öldürüldü.
    let mut child = handle
        .children
        .lock()
        .unwrap()
        .remove(&job.id)
        .ok_or("süreç kaydı bulunamadı")?;
    let status = child.wait().map_err(|e| e.to_string())?;
    let err_tail = err_reader.join().unwrap_or_default();

    if handle.cancel.load(Ordering::SeqCst) && !status.success() {
        Err("İptal edildi".into())
    } else if status.success() {
        Ok(())
    } else {
        let msg = err_tail.lines().last().unwrap_or("bilinmeyen hata").to_string();
        Err(format!("ffmpeg hatası ({status}): {msg}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gerçek ffmpeg ile uçtan uca test: küçük bir örnek klibi tüm biçimlere
    /// paralel olarak dönüştürür. ffmpeg yoksa atlanır.
    #[test]
    fn converts_all_formats_in_parallel() {
        if !ffmpeg::tools_available() {
            eprintln!("ffmpeg yok, test atlandı");
            return;
        }
        let dir = std::env::temp_dir().join(format!("vc-e2e-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("ornek.mkv");
        let ok = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2",
                   "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:v", "libx264", "-c:a", "aac"])
            .arg(&input)
            .status()
            .unwrap()
            .success();
        assert!(ok);

        let mut taken = std::collections::HashSet::new();
        let jobs: Vec<Job> = (0..ffmpeg::FORMATS.len())
            .map(|i| Job {
                id: i as u64,
                input: input.clone(),
                output: ffmpeg::unique_output(&input, Some(&dir), ffmpeg::FORMATS[i].ext, &mut taken),
                settings: Settings { format: i, quality: 1, speed: 0, threads: 2 },
            })
            .collect();
        let outputs: Vec<PathBuf> = jobs.iter().map(|j| j.output.clone()).collect();

        let (tx, rx) = async_channel::unbounded();
        start(jobs, 4, tx);
        let mut finished = 0;
        let mut max_running = 0usize;
        let mut running = 0usize;
        loop {
            match rx.recv_blocking().unwrap() {
                Event::Started { .. } => {
                    running += 1;
                    max_running = max_running.max(running);
                }
                Event::Finished { id, result } => {
                    running = running.saturating_sub(1);
                    assert!(result.is_ok(), "biçim {id} başarısız: {result:?}");
                    finished += 1;
                }
                Event::AllDone => break,
                Event::Progress { .. } => {}
            }
        }
        assert_eq!(finished, ffmpeg::FORMATS.len());
        assert!(max_running > 1, "işler paralel çalışmadı");
        for o in outputs {
            assert!(std::fs::metadata(&o).map(|m| m.len() > 0).unwrap_or(false), "{o:?} boş");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_cancels_running_jobs() {
        if !ffmpeg::tools_available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("vc-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("uzun.mkv");
        Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=1280x720:rate=30:duration=20",
                   "-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&input)
            .status()
            .unwrap();
        let jobs = (0..3)
            .map(|i| Job {
                id: i,
                input: input.clone(),
                output: dir.join(format!("o{i}.webm")),
                settings: Settings { format: 4, quality: 0, speed: 2, threads: 1 },
            })
            .collect();
        let (tx, rx) = async_channel::unbounded();
        let h = start(jobs, 1, tx);
        let mut cancelled = 0;
        loop {
            match rx.recv_blocking().unwrap() {
                Event::Started { .. } => h.stop(),
                Event::Finished { result: Err(e), .. } if e == "İptal edildi" => cancelled += 1,
                Event::AllDone => break,
                _ => {}
            }
        }
        assert_eq!(cancelled, 3);
        assert!(!dir.join("o0.webm").exists(), "yarım çıktı silinmedi");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
