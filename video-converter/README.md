# Video Dönüştürücü (Rust + GTK4)

Çok çekirdekli işlemcilerden tam olarak yararlanan, birden fazla dosyayı aynı anda
dönüştürebilen masaüstü video/ses dönüştürücü. Arka uçta `ffmpeg` kullanılır.

![Ekran görüntüsü](docs/ekran.png)

## Özellikler

- **Toplu dönüşüm:** “Dosya Ekle” ile çoklu seçim, sürükle-bırak (klasör bırakılırsa
  içindeki dosyalar eklenir) veya komut satırı: `video-converter *.mov`
- **İki seviyeli paralellik:**
  - *Paralel dosya:* aynı anda çalışan ffmpeg süreci sayısı (iş havuzu, `std::thread`)
  - *İş parçacığı / dosya:* her ffmpeg sürecinin kullandığı iş parçacığı
    (`-threads`, `-filter_threads`, x265 `pools`, VP9 `row-mt`)
  - Çekirdek sayısı otomatik algılanır; paralel dosya sayısı değişince iş parçacığı
    sayısı `çekirdek / paralel dosya` olacak şekilde dengelenir.
- **Biçimler:** MP4 (H.264 / H.265), MKV (H.264 / H.265), WebM (VP9 + Opus), MOV,
  AVI (MPEG-4), GIF, MP3, M4A, FLAC, WAV
- Kalite (CRF) ve kodlama hızı (preset) seçimi
- Dosya başına ilerleme çubuğu, kodlama hızı (ör. `2.5x`) ve genel ilerleme
- **Durdur:** kuyruk iptal edilir, çalışan ffmpeg süreçleri sonlandırılır,
  yarım kalan çıktılar silinir
- Mevcut dosyaların üzerine **asla yazılmaz** (`ad_1.mp4`, `ad_2.mp4` …)
- Hatalı/iptal edilen dosyalar tekrar “Dönüştür” ile yeniden denenebilir

## Kurulum

Gereksinimler: Rust (1.70+), GTK 4.10+ geliştirme paketleri ve ffmpeg.

```bash
# Debian / Ubuntu
sudo apt install libgtk-4-dev ffmpeg build-essential
# Fedora
sudo dnf install gtk4-devel ffmpeg
# Arch
sudo pacman -S gtk4 ffmpeg

cargo run --release
```

## Mimari

```
src/
├── main.rs    GTK4 arayüzü (ana iş parçacığı)
├── worker.rs  İş havuzu: N işçi iş parçacığı kuyruktan iş çeker, ffmpeg çalıştırır
└── ffmpeg.rs  Biçim tanımları, argüman üretimi, ffprobe süresi, -progress ayrıştırma
```

İşçi iş parçacıkları `async-channel` üzerinden `Started / Progress / Finished / AllDone`
olaylarını gönderir; arayüz bunları `glib::spawn_future_local` ile ana döngüde alır,
böylece arayüz hiçbir zaman donmaz.

## Testler

```bash
cargo test   # uçtan uca testler gerçek ffmpeg ile 12 biçimi paralel dönüştürür
```
