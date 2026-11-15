//! Müzik Etiket Denetçisi — MusicBrainz Picard ile doğru etiketlenmemiş müzik
//! dosyalarını bulan GTK4 uygulaması.

mod album;
mod checks;
mod config;
mod export;
mod mb;
mod model;
mod picard;
mod scanner;
mod ui;

use config::Settings;
use model::{FileReport, Severity, Summary};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

const HELP: &str = "\
Müzik Etiket Denetçisi

Kullanım:
  music-tag-auditor [KLASÖR]                 Grafik arayüzü açar (isteğe bağlı klasörü tarar)
  music-tag-auditor --cli KLASÖR [seçenekler] Arayüzsüz tarama

CLI seçenekleri:
  --csv DOSYA        Sonuçları CSV olarak yaz
  --json DOSYA       Sonuçları JSON olarak yaz
  --list DOSYA       Sorunlu dosyaların yollarını (satır başına bir) yaz
  --min SEVİYE       Raporlanacak en düşük seviye: info | warning | error (varsayılan: warning)
  --online           Picard etiketli dosyaları MusicBrainz'de çevrimiçi doğrula (1 istek/sn)
  --quiet            Dosya bazında çıktı verme, yalnızca özet

Çıkış kodu: hata seviyesinde bulgu varsa 2, uyarı varsa 1, aksi halde 0.
";

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return std::process::ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--cli") {
        return run_cli(&args[1..]);
    }
    let initial = args.get(1).map(PathBuf::from).filter(|p| p.is_dir());
    ui::run(initial)
}

fn run_cli(args: &[String]) -> std::process::ExitCode {
    let mut dir: Option<PathBuf> = None;
    let mut csv_out = None;
    let mut json_out = None;
    let mut list_out = None;
    let mut min = Severity::Warning;
    let mut online = false;
    let mut quiet = false;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--cli" => {}
            "--csv" => csv_out = it.next().map(PathBuf::from),
            "--json" => json_out = it.next().map(PathBuf::from),
            "--list" => list_out = it.next().map(PathBuf::from),
            "--online" => online = true,
            "--quiet" => quiet = true,
            "--min" => {
                min = match it.next().map(String::as_str) {
                    Some("info") => Severity::Info,
                    Some("error") => Severity::Error,
                    _ => Severity::Warning,
                }
            }
            other if !other.starts_with("--") && dir.is_none() => dir = Some(PathBuf::from(other)),
            other => {
                eprintln!("Bilinmeyen argüman: {other}\n\n{HELP}");
                return std::process::ExitCode::from(64);
            }
        }
    }
    let Some(dir) = dir else {
        eprintln!("Klasör belirtilmedi.\n\n{HELP}");
        return std::process::ExitCode::from(64);
    };

    let settings = Settings::load();
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let root = dir.clone();
    let worker = std::thread::spawn(move || {
        scanner::scan(root, settings, cancel, move |ev| {
            let _ = tx.send(ev);
        })
    });

    let mut reports: Vec<FileReport> = Vec::new();
    let mut total = 0;
    for ev in rx {
        match ev {
            scanner::ScanEvent::Discovered(n) => {
                total = n;
                eprintln!("{n} müzik dosyası bulundu, okunuyor…");
            }
            scanner::ScanEvent::Batch(b) => {
                reports.extend(b);
                eprint!("\r{}/{}", reports.len(), total);
            }
            scanner::ScanEvent::AlbumIssues(extra) => {
                scanner::apply_album_issues(&mut reports, extra)
            }
            scanner::ScanEvent::Finished { elapsed, .. } => {
                eprintln!("\rTarama {:.1} sn sürdü.", elapsed.as_secs_f32());
            }
            scanner::ScanEvent::Error(e) => {
                eprintln!("Hata: {e}");
                return std::process::ExitCode::from(66);
            }
        }
    }
    let _ = worker.join();

    if online {
        let mut v = mb::Verifier::new();
        let todo: Vec<usize> = (0..reports.len())
            .filter(|&i| reports[i].is_picard_tagged())
            .collect();
        eprintln!(
            "{} dosya çevrimiçi doğrulanıyor (~{} sn)…",
            todo.len(),
            todo.len()
        );
        for (n, i) in todo.iter().enumerate() {
            let issues = v.verify(&reports[*i]);
            reports[*i].issues.extend(issues);
            eprint!("\r{}/{}", n + 1, todo.len());
        }
        eprintln!();
    }

    let selected: Vec<&FileReport> = reports.iter().filter(|r| r.severity() >= min).collect();
    if !quiet {
        for r in &selected {
            println!("[{}] {}", r.severity().label(), r.display_path);
            for i in r.issues.iter().filter(|i| i.severity >= min) {
                println!("    - {}: {}", i.severity.label(), i.message);
            }
        }
    }

    let s = Summary::from_reports(&reports);
    println!(
        "\nToplam {} dosya · Picard etiketli: {} · Temiz: {} · Bilgi: {} · Uyarı: {} · Hata: {}",
        s.total, s.picard_tagged, s.ok, s.info, s.warning, s.error
    );

    let all: Vec<&FileReport> = reports.iter().collect();
    for (path, which) in [(&csv_out, "csv"), (&json_out, "json")] {
        if let Some(p) = path {
            let res = if which == "csv" {
                export::write_csv(p, &all)
            } else {
                export::write_json(p, &all)
            };
            match res {
                Ok(()) => eprintln!("{} yazıldı.", p.display()),
                Err(e) => eprintln!("{} yazılamadı: {e}", p.display()),
            }
        }
    }
    if let Some(p) = list_out {
        match export::write_path_list(&p, &selected) {
            Ok(()) => eprintln!("{} yazıldı.", p.display()),
            Err(e) => eprintln!("{} yazılamadı: {e}", p.display()),
        }
    }

    std::process::ExitCode::from(if s.error > 0 {
        2
    } else if s.warning > 0 {
        1
    } else {
        0
    })
}
