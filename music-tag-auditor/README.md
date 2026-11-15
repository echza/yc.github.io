# Müzik Etiket Denetçisi

Büyük müzik kütüphanelerinde **MusicBrainz Picard ile doğru etiketlenmemiş** dosyaları
bulan ve her dosyanın kendi formatına uygun etiketle (ID3v2, Vorbis Comment, MP4, APEv2…)
düzgün etiketlendiğini doğrulayan, Rust + GTK4 ile yazılmış bir masaüstü uygulaması.

![Ekran görüntüsü](docs/screenshot.png)

## Özellikler

- **Desteklenen formatlar:** MP3/MP2/MP1, FLAC, Ogg Vorbis, Opus, Speex, M4A/M4B/MP4/ALAC,
  AAC (ADTS), WAV, AIFF, Monkey's Audio (APE), WavPack, Musepack.
  WMA, DSF/DFF, TTA, TAK, OptimFROG ve MKA dosyaları da listelenir ama etiketleri bu
  sürümde okunamadığı için “elle doğrulayın” uyarısıyla işaretlenir.
- **Hızlı, paralel tarama:** dosyalar tüm CPU çekirdekleriyle okunur, sonuçlar tarama
  sürerken listeye akar; tarama istenildiğinde durdurulabilir (Esc).
- **Picard entegrasyonu:** sorunlu dosyaları seçip *Picard'da aç* (Ctrl+P veya çift tık)
  ile doğrudan Picard'a gönderin. 1000'den fazla dosyada klasörler gönderilir.
  Komut ayarlanabilir (`picard`, `flatpak run org.musicbrainz.Picard` …).
- **Çevrimiçi doğrulama (isteğe bağlı):** seçili dosyaların Recording ID'leri MusicBrainz
  web servisinde sorgulanır (saniyede 1 istek, MusicBrainz kuralı).
- **Filtreler ve arama:** sorunlu / yalnızca hatalar / Picard'la etiketlenmemiş / temiz;
  dosya, sanatçı, albüm, bulgu metni veya bulgu koduna göre arama; tüm sütunlarda sıralama.
- **Dışa aktarma:** görünen listeyi CSV, JSON veya `.m3u`/`.txt` yol listesi olarak kaydedin.
- **Komut satırı modu:** arayüz olmadan tarama, CI / cron için çıkış kodu.

## Yapılan denetimler

| Seviye | Denetim |
|---|---|
| Hata | Dosyada hiç etiket yok / dosya okunamıyor (bozuk) |
| Hata | MP3'te yalnızca ID3v1 var; FLAC/Ogg'da Vorbis Comment yok; M4A'da ilst yok vb. |
| Hata | **MusicBrainz Recording ID veya Release ID yok** → Picard ile etiketlenmemiş |
| Hata | Geçersiz biçimli MBID (UUID değil) |
| Hata | Başlık veya sanatçı yok |
| Uyarı | Release Group / Release Track / Artist / Album Artist ID eksik (ayarlanabilir) |
| Uyarı | Albüm, albüm sanatçısı, parça numarası eksik; “Track 01”, “Unknown Artist” gibi yer tutucular |
| Uyarı | ID3v2.2 (eski); MP3'te ek APEv2; FLAC'ta ID3; WAV/AIFF'te yalnızca RIFF INFO / AIFF text |
| Uyarı | Uzantı ile gerçek içerik uyuşmuyor (ör. `.mp3` uzantılı FLAC) |
| Uyarı | Parça no > toplam; süre okunamıyor |
| Uyarı | *Albüm:* klasördeki bazı parçalar Picard'lı bazıları değil |
| Uyarı | *Albüm:* aynı albüm adı farklı Release ID'lere eşlenmiş |
| Uyarı | *Albüm:* aynı Release ID'de farklı albüm adı / albüm sanatçısı / tarih |
| Uyarı | *Albüm:* aynı disk+parça numarası birden fazla dosyada (yinelenen) |
| Bilgi | *Albüm:* eksik parçalar; yayın birden fazla klasöre dağılmış |
| Bilgi | Tarih yok; ID3v2.3 (v2.4 tercih ediliyorsa); ek ID3v1 |
| Uyarı (isteğe bağlı) | Kapak resmi yok, AcoustID yok |
| Çevrimiçi | Recording ID MusicBrainz'de yok / birleştirilmiş; başlık veya süre uyuşmuyor; Release ID kaydı içermiyor |

Denetimler ⚙ menüsünden açılıp kapatılabilir; ayarlar
`~/.config/music-tag-auditor/settings.json` dosyasında saklanır.

## Kurulum

Gerekenler: Rust (1.88+), GTK 4.12+ geliştirme paketleri.

```bash
# Debian / Ubuntu
sudo apt install libgtk-4-dev build-essential
# Fedora
sudo dnf install gtk4-devel gcc
# Arch
sudo pacman -S gtk4 base-devel

cd music-tag-auditor
cargo build --release
./target/release/music-tag-auditor            # ya da: music-tag-auditor ~/Müzik
```

Menüye eklemek için:

```bash
install -Dm755 target/release/music-tag-auditor ~/.local/bin/music-tag-auditor
install -Dm644 data/io.github.echza.MusicTagAuditor.desktop \
  ~/.local/share/applications/io.github.echza.MusicTagAuditor.desktop
```

## Kısayollar

| Tuş | İşlev |
|---|---|
| Ctrl+O | Klasör seç |
| F5 / Ctrl+R | Tara |
| Esc | Taramayı / doğrulamayı durdur |
| Ctrl+P, çift tık | Seçilenleri Picard'da aç |
| Ctrl+S | Görünen listeyi dışa aktar |
| Ctrl+A | Tümünü seç |

## Komut satırı

```bash
music-tag-auditor --cli ~/Müzik --csv rapor.csv            # uyarı ve hataları listele
music-tag-auditor --cli ~/Müzik --min error --list sorunlu.m3u --quiet
music-tag-auditor --cli ~/Müzik --online --json rapor.json # MusicBrainz'de de doğrula
```

Çıkış kodu: hata varsa `2`, yalnızca uyarı varsa `1`, aksi halde `0`.

## Önerilen iş akışı

1. Kütüphaneyi tarayın, filtreyi **“Picard ile etiketlenmemiş”** yapın.
2. Ctrl+A → Ctrl+P ile dosyaları Picard'a gönderin; Picard'da *Kümele → Ara/Tara → Kaydet*.
3. Yeniden tarayın (F5). Kalan **albüm tutarlılık** uyarıları genellikle bir albümün
   parçalarının farklı yayınlara eşlendiğini gösterir; Picard'da tek albüm altında toplayın.
4. İsterseniz önemli albümleri **çevrimiçi doğrula** ile MusicBrainz'e karşı kontrol edin.

## Mimari

| Dosya | Görev |
|---|---|
| `src/scanner.rs` | Dosya bulma (walkdir), paralel okuma (rayon + lofty), ID3v2 sürüm tespiti |
| `src/checks.rs` | Dosya başına denetimler, format → beklenen etiket türü eşlemesi |
| `src/album.rs` | Klasör ve Release ID bazında tutarlılık denetimleri |
| `src/mb.rs` | MusicBrainz WS/2 çevrimiçi doğrulama (hız sınırlı) |
| `src/picard.rs` | Picard'ı başlatma |
| `src/export.rs` | CSV / JSON / yol listesi |
| `src/ui.rs` | GTK4 arayüzü (ColumnView + filtre/sıralama modelleri) |
| `src/main.rs` | Giriş noktası ve CLI |

Testler: `cargo test`.
