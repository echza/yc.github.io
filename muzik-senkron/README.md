# Müzik Senkron

Linux bilgisayardaki müzikleri **CX Dosya Yöneticisi**'nin FTP özelliği üzerinden Android telefona
gönderen Rust + GTK4 uygulaması.

![Ekran görüntüsü](docs/ekran.png)

## Özellikler

- **Sürükle-bırak**: şarkı, klasör (alt klasörlerle birlikte) veya playlist dosyalarını pencereye bırakın.
- **Playlist içe aktarma**: M3U, M3U8, PLS, XSPF (göreli/mutlak yollar, `file://` URI'leri, Windows `\` yolları).
- **Telefonda düzenli klasör yapısı**: `Hedef klasör/Sanatçı/Albüm/NN - Şarkı.uzantı`
  (Albüm Sanatçısı etiketi varsa o kullanılır; etiketi olmayanlar `Bilinmeyen Sanatçı/Bilinmeyen Albüm`).
  Android/FAT için geçersiz karakterler (`/ \ : * ? " < > |`) `_` ile değiştirilir.
- **Aynı şarkının tekrar gönderilmemesi**, üç katmanda:
  1. *Listede*: aynı dosya ya da aynı Sanatçı/Albüm/Şarkı hedefi ikinci kez listeye eklenmez.
  2. *İçerik geçmişi*: gönderilen her dosyanın BLAKE3 özeti `~/.local/share/muzik-senkron/gecmis.json`'a yazılır.
     Aynı içerik (farklı adla/klasörde olsa bile) telefonda hâlâ duruyorsa atlanır. Telefondan
     silinmişse yeniden gönderilir.
  3. *Telefon kontrolü*: hedef yolda dosya zaten varsa atlanır (`SIZE`, desteklenmiyorsa `NLST` ile).
  - "Üzerine yaz" seçeneği işaretlenirse bu kontroller devre dışı kalır.
- Yarım kalan yüklemeler `.part` uzantısıyla yapılıp bitince yeniden adlandırılır, bu yüzden yarım
  dosyalar "zaten var" sayılmaz.
- İlerleme çubuğu, durdurma, bağlantı testi, kopan bağlantıda yeniden bağlanma, Türkçe karakter (UTF-8) desteği.
- Bağlantı ayarları `~/.local/share/muzik-senkron/ayarlar.json`'da saklanır (izinler 0600).

## Telefonda hazırlık (CX Dosya Yöneticisi)

1. Telefon ve bilgisayar aynı Wi-Fi ağında olsun.
2. CX Dosya Yöneticisi → **Ağ** → **Ağdan Eriş** → depolamayı seçip **Başlat**.
3. Ekranda görünen `ftp://192.168.x.x:PORT` adresindeki IP ve portu programa girin
   (varsayılan port 3721'dir). Kullanıcı/şifre ayarladıysanız "Anonim giriş" işaretini kaldırın.
4. CX'te FTP kökü seçtiğiniz depolamanın köküdür; **Hedef klasör** `/Music` ise dosyalar
   `/sdcard/Music/Sanatçı/Albüm/` altına gider. Harici SD karta yazmak için CX'te servisi
   başlatırken SD kartı seçin.

## Derleme

```bash
# Debian/Ubuntu
sudo apt install libgtk-4-dev build-essential pkg-config
# Fedora
sudo dnf install gtk4-devel gcc pkgconf
# Arch
sudo pacman -S gtk4 base-devel

cargo build --release
./target/release/muzik-senkron            # veya: muzik-senkron ~/Müzik/liste.m3u ~/Müzik/Albüm
```

GTK 4.12 veya üstü gerekir.

## Testler

```bash
cargo test
# Uçtan uca FTP testi (yerel bir FTP sunucusuyla):
pip install pyftpdlib && python3 -m pyftpdlib -p 2121 -w -d /tmp/telefon &
MUZIK_TEST_FTP_PORT=2121 MUZIK_TEST_DIR=/şarkı/ve/liste.m3u/içeren/klasör cargo test -- --ignored
```

## Kod yapısı

| Dosya | Görev |
|---|---|
| `src/main.rs` | GTK4 arayüzü, sürükle-bırak, dosya diyalogları |
| `src/track.rs` | Etiket okuma (lofty), Sanatçı/Albüm hedef yolu, ad temizleme |
| `src/playlist.rs` | M3U/M3U8/PLS/XSPF ayrıştırma |
| `src/sync.rs` | Arka planda tarama ve FTP gönderimi, tekrar kontrolü |
| `src/store.rs` | Ayarlar ve gönderim geçmişi (BLAKE3) |
