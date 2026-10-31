# Reditor

Klipleri hızlıca kesip paylaşmak için küçük bir video editörü. Rust + egui, render için ffmpeg.

## Özellikler

- 3 katmanlı timeline: Video, Ses 1, Ses 2
- Kenarı sürükleyerek kırpma, `S` ile bölme, taşıma, yapışma, geri al / yinele
- **Ctrl + kenar sürükle**: klibi hızlandır / yavaşlat (Vegas gibi, 0.25x–4x)
- Klip başına ses seviyesi (şarkı ve oyun sesi ayrı ayrı)
- Renk: doygunluk, canlılık, kontrast, parlaklık
- RSMB tarzı motion blur (optik akışla ara kare + harmanlama; yüksek FPS kayıtlarda gerçek kare harmanlama)
- Render: hedef boyuta sığdır (8 / 10 / 25 / 50 MB, iki geçişli x264), yüksek kalite MP4, kayıpsız MP4

## Kısayollar

| Tuş | İş |
| --- | --- |
| Space | Oynat / duraklat |
| S | Playhead'den böl |
| Del | Seçili klibi sil |
| Ctrl+Z / Ctrl+Y | Geri al / yinele |
| Ctrl + tekerlek | Zoom |
| ← → | Kare kare ilerle (Shift: 1 sn) |

## Derleme

```
cargo build --release
```

Çalıştırmak için `ffmpeg.exe` ve `ffprobe.exe` dosyalarını `reditor.exe`'nin yanına (ya da yanındaki `ffmpeg/` klasörüne) koy.
Testler: `cargo test` (uçtan uca render testleri ffmpeg bulunamazsa atlanır).
