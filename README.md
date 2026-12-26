# Reditor

Klipleri hızlıca kesip paylaşmak için küçük bir video editörü. Rust + egui, kod çözme ve kodlama için ffmpeg.

## Özellikler

- Timeline: 1 video katmanı, 6'ya kadar ses katmanı (➕ Ses katmanı; silmek için katman adına sağ tık)
- Kenarı sürükleyerek kırpma, bölme, taşıma, yapışma, geri al / yinele; her şey kare sınırına oturur
- **Ctrl + kenar sürükle**: klibi hızlandır / yavaşlat (Vegas gibi, 0.25x–4x)
- Klip başına ses seviyesi (şarkı ve oyun sesi ayrı ayrı)
- **ASMR ses**: silah patlamalarını bastırır, adım ve şarjör gibi küçük sesleri korur
- Başta ve sonda fade: görüntü ve şarkı dahil bütün sesler (hiçbir klip seçili değilken sağ panelde)
- Renk: doygunluk, canlılık, kontrast, parlaklık, mat siyah, keskinlik
- **YY Movement** preset'i: renk + keskinlik + motion blur tek tıkla, tek klibe ya da bütün videolara
- RSMB tarzı motion blur: hareket yönünde düz iz bırakır; yazılar, HUD ve silah net kalır. Kendi kendine dönen mini harita için klipte **Multiplayer** ya da **Warzone** seçilir
- Hızlı önizleme: her kayıt için arka planda küçük bir kopya hazırlanır (`%TEMP%\reditor_onizleme`, iki hafta kullanılmayan silinir). Render her zaman orijinali okur.
- Render: yüksek kalite MP4, hedef boyuta sığdır (8 / 10 / 25 / 50 MB…), kayıpsız MP4; 4K'ya kadar çözünürlük, isteğe bağlı NVENC
- Projeyi kaydet / aç (`.reditor`)

## Kısayollar

| Tuş | İş |
| --- | --- |
| Space | Oynat / duraklat |
| S | Playhead'den böl (seçili klip; seçim yoksa bütün katmanlar) |
| Del | Seçili klibi sil |
| Shift+Del | Sil ve boşluğu kapat |
| Ctrl+S | Projeyi kaydet |
| Ctrl+Z / Ctrl+Y | Geri al / yinele |
| Ctrl + tekerlek | Zoom |
| ← → | Kare kare ilerle (Shift: 1 sn) |

## Komut satırından render

```
reditor --render proje.reditor --out klip.mp4 --mode hq [--gpu] [--res 2160]
```

## Derleme

```
cargo build --release
```

Çalıştırmak için `ffmpeg.exe` ve `ffprobe.exe` dosyalarını `reditor.exe`'nin yanına (ya da yanındaki `ffmpeg/` klasörüne) koy.
Testler: `cargo test` (uçtan uca render testleri ffmpeg bulunamazsa atlanır).
