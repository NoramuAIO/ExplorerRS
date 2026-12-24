# ExplorerRS — Uygulama Planları Ana Dizini

**Tasarım Belgesi (Spec):** [2026-12-24-explorerrs-design.md](../specs/2026-12-24-explorerrs-design.md)
**Tarih:** 2026-12-24

ExplorerRS dört bağımsız, her biri kendi başına derlenen, test edilen ve çalışan yazılım çıktısı üreten kilometre taşına bölünmüştür. Planlar sırayla uygulanır; her plan bir önceki kilometre taşının kesin arayüz sözleşmelerini tüketir.

| Sıra | Plan | Kapsam | Çalışan Çıktı |
|---|---|---|---|
| **1** | [Milestone 1 — Çekirdek, i18n ve Win32 FS](2026-12-24-milestone-1-core-and-fs.md) | Workspace, Clippy/`xtask`, `explorer-fs` (Win32 `FindFirstFileExW`, `ReadDirectoryChangesW`, `IFileOperation`, `MoveFileExW`, ZIP, CredMan), `explorer-core` (çok pencere/sekme durumu, sıralama, ayarlar, `tr`/`en` i18n), `criterion` benchmark | Sıfır uyarıyla derlenen, 50k dosyalık benchmark'ı geçen tam Win32 FS + UI-bağımsız çekirdek |
| **2** | [Milestone 2 — Modern Windows 11 GPUI Kabuğu](2026-12-24-milestone-2-gpui-shell.md) | `explorer-app` (`gpui-kit` + DWM Mica Alt + Named Pipe tek-örnek IPC + 45 MB RAM doğrulama kapısı + 120 FPS sanal görünümler + Önizleme + Sürükle-Bırak) ve `explorer-shell-helper` (izole klasik `IContextMenu`) | Günlük kullanıma hazır, modern Windows 11 estetikli tam dosya gezgini |
| **3** | [Milestone 3 — İki Katmanlı Hibrit Arama](2026-12-24-milestone-3-hybrid-search.md) | `explorer-search` (`SearchBackend` trait, yapısal sorgu ayrıştırıcı, iptal edilebilir paralel Win32 tarayıcı, tembel 8 MB tavanlı canlı sıcak indeks) + UI arama kutusu entegrasyonu | Aktif/sıcak dizinlerde < 20 ms anlık bulanık/filtreli dosya arama |
| **4** | [Milestone 4 — Amiral Gemisi AI Organizer](2026-12-24-milestone-4-ai-organizer.md) | `explorer-ai` (aşamalı tarayıcı, `AtomicUnit`/sistem/OneDrive koruması, 4 KB yerel özetleyiciler, PII redaksiyon, OpenAI/Ollama/Gemini/Claude adaptörleri, Type-State plan doğrulayıcı, JSONL WAL günlüğü & Undo) + GPUI AI çekmecesi | Bulut gizlilik kapılı, Önce/Sonra onaylı, tek tıkla geri alınabilir tam AI Organizer |

## Ortak Doğrulama Kapısı (Her Kilometre Taşı Sonu)

PowerShell üzerinde her kilometre taşı tamamlandığında aşağıdaki komutların tamamı sıfır hata ve sıfır uyarı ile geçmelidir:

```powershell
cargo xtask lint
cargo test --workspace --all-features --locked
cargo test --workspace --doc --locked
```
