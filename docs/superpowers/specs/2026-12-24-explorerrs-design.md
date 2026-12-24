# ExplorerRS — Sistem Tasarım Belgesi

**Tarih:** 2026-12-24
**Durum:** Onaylandı (2026-12-24)
**Hedef Platform:** Windows 11 (x86_64, build 22000+, geliştirme ortamı Windows 11 Pro 26100)
**Dil & Araç Zinciri:** Rust (Edition 2024, MSRV 1.96+, yerel geliştirme `rustc 1.100.1`)
**Paketleme:** Bağımsız (unpackaged) `explorer-rs.exe` + hafif kabuk menüsü yardımcısı `explorer-shell-helper.exe`

---

## 1. Amaç ve Vizyon (Intent & Why)

Windows 11'in yerleşik Dosya Gezgini, büyük klasörlerde yavaş açılma, ağır arama deneyimi, yüksek bellek tüketimi (~80–150 MB+) ve biriken dağınık klasörleri (İndirilenler, Masaüstü, belge/medya arşivleri) elle düzenleme yükü nedeniyle günlük verimliliği düşürür. WebView/Electron tabanlı modern alternatifler ise ~150–400 MB RAM tüketerek performans sorununu büyütür.

**ExplorerRS**, sıfırdan Windows için Rust ile yazılmış, klasik Windows Dosya Gezgini'nin alışık olunan düzenini ve tüm temel işlevlerini koruyup modernleştiren, çok düşük RAM tüketen ve son derece hızlı bir dosya gezginidir.

Projenin ayırt edici özelliği **AI Organizer**'dır: açıldığında aktif klasörü veya kullanıcının seçtiği klasörleri hızla tarar, dosya ve klasörlerin ne işe yaradığını aşamalı ve gizlilik dostu bir analizle çıkarır, gerekçeli bir taşıma (ve belirsiz dosyalarda isteğe bağlı yeniden adlandırma) planı oluşturur ve kullanıcı onayladığında işlemi tek tıkla geri alınabilir kalıcı işlem günlüğüyle (WAL) güvenli biçimde uygular.

---

## 2. Hedefler, Kapsam Dışı (Non-Goals) ve Başarısızlık Kriterleri (Anti-Goals)

### Hedefler (Goals)
1. **Tanıdık ama Modern Arayüz:** Klasik Windows 11 Gezgini düzeni korunur (sekmeler, breadcrumb adres çubuğu, sol gezinme ağacı, orta dosya görünümü, sağ açılır-kapanır panel); Windows 11 Mica Alt arka planı, koyu/açık tema, ilk günden **Türkçe + İngilizce (`tr` + `en`)** dil desteği ve 120 FPS akıcı kaydırma ile modernize edilir.
2. **Tam Temel Windows Gezgini İşlevselliği (Win32 Yolları + Sabit Sanal Görünümler):**
   - Kopyala/kes/yapıştır, yeniden adlandır (`F2`), Geri Dönüşüm Kutusu'na silme (yerel Windows `IFileOperation` ilerleme/çakışma/UAC diyaloglarıyla).
   - Modern hızlı sağ tık menüsü (Terminalde Aç, VS Code ile Aç, AI ile Düzenle vb.) + izole yardımcı süreç üzerinden tam 3. parti Windows sağ tık kabuk menüsü (`IContextMenu`).
   - Uygulamalar arası sürükle-bırak (`IDropTarget` / `DoDragDrop`), sistem ikonları ve küçük resimler (thumbnails), salt-okunur ZIP arşiv gezintisi ve çıkarma, dosya önizleme paneli, eşlenmiş/yazılan `\\sunucu\paylaşım` UNC yolları ve standart kısayollar.
   - Tek örnek / çok pencere (single-instance multi-window) mimarisiyle pencereler arası ortak önbellek ve indeks paylaşımı.
3. **Olağanüstü Hız ve Düşük RAM:**
   - **Boşta bellek tüketimi (private working set, tek pencere, standart klasör açık, küçük resim ızgarası kapalı):** **≤ 45 MB** (hedef 25–40 MB; Kilometre Taşı 2 başında gerçek Windows 11 ölçüm kapısıyla doğrulanır).
   - Standart klasör (< 1.000 öğe) açılışı: **< 16 ms** (ilk çizim).
   - Dev klasör (50.000+ öğe) ilk sayfa görünümü: **< 50 ms** (akışlı / streaming yükleme + UI sanallaştırma).
   - Sıcak indeksli dizinde arama gecikmesi: **< 20 ms** (her tuş vuruşunda iptal edilebilir).
4. **Güvenli, Hızlı ve Akıllı AI Organizer (v1):**
   - Hibrit sağlayıcı desteği: Bulut API'ler (OpenAI, Gemini, Claude — BYOK) ve yerel LLM sunucuları (Ollama, LM Studio vb. OpenAI-uyumlu uç noktalar).
   - Aşamalı akıllı analiz: Önce milisaniyelerde metaveri + proje kökü tespiti; yalnızca adı belirsiz dosyalarda sınırlı (≤ 4 KB okuma / ~300 karakter) yerel metin/PDF/DOCX/EXIF özet çıkarımı.
   - **İzinli v1 işlemleri:** Dosya/klasör **taşıma** + yalnızca adı belirsiz tekil dosyalarda isteğe bağlı **yeniden adlandırma** (`scan_001.pdf → 2026-03_Fatura.pdf`). **Silme / Geri Dönüşüm Kutusu v1'de tamamen kapalıdır.**
   - Bulut sağlayıcılarında zorunlu **2 adımlı gizlilik kapısı** (yerel tarama → sayı/token/özet inceleme → onaylı gönderim) ve giden metinde PII/gizli veri maskeleme.
   - Uygulama öncesi **önce/sonra ağaç önizlemesi**, grup/dosya bazlı açıklama ve onay tikleri; onaylı işlemin kalıcı **işlem günlüğüne (WAL)** yazılıp tek tıkla geri alınması (**Undo**) ve çökme kurtarma.

### Kapsam Dışı (Non-Goals — v1)
- macOS veya Linux desteği.
- Windows'un varsayılan `explorer.exe` kabuğunu/görev çubuğunu/masaüstünü değiştirmek.
- Windows Shell sanal ad alanları (`IShellFolder` / `PIDL`): Uygulama içinden Geri Dönüşüm Kutusu gezme/geri yükleme (silme tam çalışır; kutuyu açmak sistem Geri Dönüşüm Kutusu penceresini açar), LAN SMB cihaz keşfi ve USB/MTP telefon-kamera erişimi (**v2** kapsamındadır).
- Modern paketli Windows 11 `IExplorerCommand` / MSIX sparse-package kabuk menüsü entegrasyonu (**v2**; v1'de klasik `IContextMenu` + yerleşik "Terminalde Aç" / "VS Code ile Aç" eylemleri kullanılır).
- Yönetici (UAC) izni gerektiren yerleşik NTFS `$MFT` servisinin paketlenmesi (ancak `SearchBackend` trait sınırı v2 eklentisi için hazırdır).
- FTP/SFTP/WebDAV/S3 istemcileri ve gömülü yerel LLM ağırlığı indirme/çalıştırma.
- AI Organizer ile dosya silme, Geri Dönüşüm Kutusu'na gönderme veya mevcut boş klasörleri silme/düzleştirme.

### Başarısızlık Kriterleri (Anti-Goals)
Aşağıdakilerden biri gerçekleşirse tasarım başarısız sayılır:
- **Veri kaybı veya sessiz üzerine yazma:** AI Organizer'ın onaylanmamış bir öğeyi taşıması/yeniden adlandırması, herhangi bir dosyayı silmesi, çakışmada sessizce üzerine yazması veya bir proje/uygulama klasörünün (`.git`, `Cargo.toml`, `package.json`) içini parçalayarak bozması.
- **OneDrive / bulut dosyalarının kazara indirilmesi (hydration):** Yalnızca bulutta duran (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` / `FILE_ATTRIBUTE_OFFLINE`) dosyaların önizleme veya AI taraması sırasında tetiklenerek internetten indirilmesi.
- **UI donması (jank):** Ağır disk taraması, küçük resim üretimi, arama, kabuk menüsü veya AI ağ isteği sırasında pencerenin tepkisizleşmesi.
- **RAM şişmesi:** Küçük resim önbelleğinin, arama indeksinin veya 3. parti shell eklenti DLL'lerinin ana sürecin belleğini kontrolsüz biçimde büyütmesi.
- **Gizlilik sızıntısı:** Bulut AI sağlayıcısı seçiliyken `.env`, özel anahtarlar (`.pem`, `.key`, `id_rsa`) veya kullanıcı onayı olmadan dosya özetlerinin dışarı gönderilmesi ya da API anahtarlarının düz metin yapılandırma dosyasına yazılması.

---

## 3. Mimari Yaklaşımlar ve Seçim

Üç yerel Rust yaklaşımı değerlendirildi (Electron/Tauri/WebView2 boşta ~100–250+ MB RAM maliyeti nedeniyle; WinUI 3 ise Rust'ta XAML/WinRT/COM sürtünmesi nedeniyle baştan elendi):

| Kriter | A) GPUI (`gpui-kit`) + `windows` **(SEÇİLDİ)** | B) Saf Win32 + Direct2D/Write | C) Slint 1.19 + `windows` |
|---|---|---|---|
| Boşta RAM | ~25–45 MB | ~10–25 MB | ~20–35 MB |
| Render & Akıcılık | 120 FPS GPU (DX11 + DirectWrite) | 60/120 FPS (özel çizim) | 60+ FPS (Skia/FemtoVG) |
| Modern UI & AI Diff Paneli | Hazır sanal tablo, çekmece, flexbox, saf Rust | Tüm widget/IME/DPI katmanı sıfırdan elle | `.slint` DSL + Rust köprüsü |
| Windows 11 Mica & Shell | `HWND` üzerinden DWM Mica + izole `IContextMenu` | Doğrudan aynı `HWND` üzerinde | `HWND` üzerinden DWM Mica + `IContextMenu` |
| Lisans | Apache 2.0 (tam serbest) | MIT / Apache 2.0 | GPLv3 veya atıflı Royalty-Free / ticari |

**Seçilen Yaklaşım:** **Yaklaşım A — GPUI (`gpui-kit` 1.1 / `gpui` 0.3) + `windows` (0.101)**.
**Gerekçe:** Dosya sistemi, arama ve AI performansı tüm yaklaşımlarda ortak Rust çekirdeğinde (%100 aynı hızda) çalışır. GPUI, Windows Gezgini'nin çok altında RAM tüketirken 120 FPS sanallaştırılmış liste ve zengin etkileşimli **AI Organizer** plan/onay arayüzünü minimum `unsafe` yüzeyle ve Apache 2.0 lisansıyla geliştirmeyi sağlar. Pre-1.0 API değişim riski `Cargo.lock` sabitlemesi ve tüm iş mantığının UI-bağımsız workspace crate'lerinde izole edilmesiyle yönetilir.

---

## 4. Sistem Mimarisi ve Cargo Workspace Yapısı

```mermaid
flowchart TB
    APP["explorer-app (Binary — Tek Örnek / Çok Pencere)\nGPUI + gpui-kit + Win11 Mica + Named Pipe IPC"]
    HELPER["explorer-shell-helper (Tiny Binary)\nİzole IContextMenu (3. Parti DLL RAM/Çökme İzolasyonu)"]
    CORE["explorer-core (Lib)\nWindowState, Tabs, History, Sort/Filter, Shortcuts, Settings, i18n (tr/en)"]
    FS["explorer-fs (Lib)\nWin32 FindFirstFileExW, ReadDirectoryChangesW, Cloud Flags,\nIFileOperation, DragDrop, Bounded LRU Icons, ZIP, CredMan"]
    SEARCH["explorer-search (Lib)\nSearchBackend Trait, Parallel Win32 Scanner,\nLazy 8MB Bounded Index, nucleo-matcher"]
    AI["explorer-ai (Lib)\nTiered Scanner, Project/Cloud Guard, PII Redactor,\nAiProvider Trait (OpenAI/Ollama, Gemini, Claude), Type-State Plan, WAL Journal"]
    XTASK["xtask (Dev Tool)\nlint, clippy, test, bench"]

    APP --> CORE
    APP --> FS
    APP --> SEARCH
    APP --> AI
    APP -. "spawn on Shift+RightClick" .-> HELPER
    HELPER --> FS
    CORE --> FS
    SEARCH --> FS
    AI --> FS
```

### Crate Sorumlulukları ve Bağımlılık Sınırları
1. **`crates/explorer-fs` (Lib — Windows OS & Düşük Bellekli Dosya Sistemi Katmanı):**
   - `windows = "0.101"` (yalnızca gerekli feature bayrakları açık).
   - `compact_str = "0.10"`, `crossbeam-channel = "0.5"`, `lru = "0.19"`, `parking_lot = "0.13"`, `zip = "9"`, `thiserror = "2"`, `tracing = "0.1"`.
   - `unsafe` Win32/COM kodunun neredeyse tamamı burada güvenli Rust soyutlamalarının ardında izole edilir.
2. **`crates/explorer-search` (Lib — İki Katmanlı Hibrit Arama Motoru):**
   - `explorer-fs`, `nucleo-matcher = "0.3"`, `rayon = "1.12"`, `parking_lot = "0.13"`, `crossbeam-channel = "0.5"`, `thiserror = "2"`.
3. **`crates/explorer-ai` (Lib — AI Organizer Motoru & İşlem Günlüğü):**
   - `explorer-fs`, `tokio = "1.55"`, `reqwest = "0.13"` (`rustls`, `json`, `stream`), `serde = "1"`, `serde_json = "1"`, `uuid = "1"`, `time = "0.3"`, `lopdf = "0.48"`, `kamadak-exif = "0.6"`, `zip = "9"`, `thiserror = "2"`, `tracing = "0.1"`.
4. **`crates/explorer-core` (Lib — UI-Bağımsız Çok-Pencereli Uygulama Durumu, Komutlar & i18n):**
   - `explorer-fs`, `serde = "1"`, `toml = "1.2"`, `directories = "6"`, `thiserror = "2"`.
   - GPUI veya Win32 pencere bağımlılığı **yoktur**; tüm `WindowId -> WindowState`, sekme, geçmiş, sıralama, seçim, ayar ve `tr`/`en` yerelleştirme mantığı saf birim testlerle doğrulanır.
5. **`crates/explorer-shell-helper` (Tiny Binary — İzole Windows Sağ Tık Menüsü):**
   - Yalnızca `windows = "0.101"` ve `explorer-fs` (minimum feature); 3. parti kabuk eklenti DLL'lerini ana süreçten tamamen yalıtır.
6. **`crates/explorer-app` (Binary — GPUI Windows 11 Masaüstü Uygulaması):**
   - `gpui-kit = "1.1"` (`gpui = "0.3"`, `gpui_platform = "0.3"`, `gpui-component = "1.1"`), `raw-window-handle = "0.6"`, `windows = "0.101"` (DWM Mica, tema algılama, Named Mutex/Pipe IPC, `HWND` köprüsü), `tokio = "1.55"`, `anyhow = "1"`, `tracing-subscriber = "0.3"`, `explorer-core`, `explorer-fs`, `explorer-search`, `explorer-ai`.
7. **`xtask` (Dev Binary):**
   - `cargo xtask lint` (`cargo clippy --all-targets --all-features --locked -- -D warnings` + `cargo fmt --check`), `cargo xtask test`, `cargo xtask bench`.

---

## 5. Alt Sistem Tasarımları

### 5.1 Düşük RAM Veri Modeli ve Win32 Dosya Sistemi (`explorer-fs`)

#### Bellek-Dostu `FileEntry` Düzeni ve `Location` Soyutlaması
v1 saf Win32 yolları ve iki sabit sentetik görünümle sınırlıdır (ağır `PIDL`/`IShellFolder` katmanı yoktur):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Location {
    /// Gerçek yerel sürücü veya UNC (\\server\share) Win32 yolu
    Fs(PathBuf),
    /// "Bu Bilgisayar" — sürücüler ve kapasite çubukları görünümü
    ThisPc,
    /// Salt-okunur .zip arşivi içi görünüm
    ZipArchive { archive_path: PathBuf, inner_dir: CompactString },
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: CompactString,          // ≤ 24 byte inline (heap ayırmaz!)
    pub name_fold: CompactString,     // Arama/sıralama için küçük harf anahtarı
    pub ext_id: ExtId,                // u16 interned uzantı tablosu (Copy, 2 byte)
    pub size: u64,
    pub modified_ns: i64,
    pub created_ns: i64,
    pub flags: EntryFlags,            // u16 bitflags: DIR, HIDDEN, SYSTEM, SYMLINK, READONLY, ARCHIVE, REPARSE, CLOUD_PLACEHOLDER, CLOUD_PINNED
}
```
- **OneDrive / Bulut Dosyası Algılama:** `FindFirstFileExW` ile dönen `dwFileAttributes` içinde `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` veya `FILE_ATTRIBUTE_OFFLINE` varsa `EntryFlags::CLOUD_PLACEHOLDER` işaretlenir. ExplorerRS bu bayraklı dosyaları önizleme, küçük resim veya AI Pass-2 okumasında **asla diske indirmez (hydrate etmez)**.
- **Bellek hesabı:** Kısa dosya adları (`≤ 24` byte) sıfır ek heap ayırır; 50.000 dosyalık bir klasör ham veri olarak ~4–6 MB RAM tutar.
- **Tembel (Lazy) Alanlar:** Sistem ikonları ve küçük resimler yalnızca ekranda görünen satırlar için arka plan havuzundan istenir.

#### Hızlı Akışlı Klasör Okuma (`FindFirstFileExW`) ve İzleme (`ReadDirectoryChangesW`)
- Doğrudan Win32 `FindFirstFileExW` (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH` + uzun yol `\\?\` desteği) kullanılır; 8.3 kısa adlar sorgulanmaz.
- Sonuçlar sabit boyutlu yığınlar halinde (ilk yığın 256, sonraki yığınlar 2.048 öğe) sınırlı `crossbeam-channel` ile UI'a akar; sekme değişince paylaşılan `AtomicU64` nesil sayacı eski taramayı anında iptal eder.
- Aktif sekme (ve sıcak arama indeksindeki klasörler) `ReadDirectoryChangesW` ile **50 ms birleştirme (debounce/coalesce)** uygulanarak canlı izlenir; tampon taşmasında (`ERROR_NOTIFY_ENUM_DIR`) temiz yeniden tarama yapılır.

#### Windows Kabuk (Shell) Entegrasyonu ve Bellek İzolasyonu
- **Manuel Dosya İşlemleri (`IFileOperation` — Yerel OS Diyalogları):** Kopyala, taşı, yeniden adlandır, Geri Dönüşüm Kutusu'na gönder (`FOF_ALLOWUNDO`) ve kalıcı silme işlemleri adanmış bir STA COM worker thread'inde native Windows `IFileOperation` üzerinden yürütülür. İlerleme çubuğu, ad çakışması (Değiştir / Atla / Yeniden Adlandır) ve yönetici yetkisi (`FOFX_SHOWELEVATIONPROMPT`) Windows'un yerel diyaloglarına devredilir.
- **İzole Gerçek Windows Sağ Tık Menüsü (`explorer-shell-helper.exe`):**
  - Birincil sağ tıkta < 5 ms'de açılan modern GPUI menüsü gösterilir (Aç, Kes/Kopyala/Yapıştır, Yeniden Adlandır, Sil, **Terminalde Aç (`wt.exe`/PowerShell)**, **VS Code ile Aç** [yüklüyse], **✨ AI ile Düzenle**, Özellikler + **"Windows Kabuk Menüsü (`Shift+Sağ Tık`)"**).
  - Kullanıcı `Shift+Sağ Tık` yaptığında veya "Windows Kabuk Menüsü"ne tıkladığında hafif `explorer-shell-helper.exe` ana pencere `HWND` + imleç koordinatı + seçili yollarla başlatılır, klasik `IContextMenu` (`IContextMenu2`/`IContextMenu3`) menüsünü gösterir, seçilen komutu çalıştırır ve **menü kapandığında hemen sonlanır**. Böylece 3. parti shell eklenti DLL'leri (OneDrive, 7-Zip, Git, antivirüs) ana süreçte **0 byte kalıcı RAM** bırakır ve ana uygulamayı çökertecek bir DLL hatası ExplorerRS'i etkilemez.
- **Sürükle-Bırak (`IDropTarget` + `DoDragDrop`):** ExplorerRS ile diğer Windows uygulamaları arasında tam `CF_HDROP` sürükle-bırak desteği.
- **Sert Tavanlı İkon & Küçük Resim Önbelleği (`IShellItemImageFactory` + `SHGetFileInfoW`):**
  - Uzantı bazlı ikon önbelleği: **≤ 4 MB** tavan.
  - Dosya bazlı küçük resim LRU önbelleği: varsayılan **16 MB** (ayarlardan 32 MB'a çıkarılabilir), yalnızca Büyük Simgeler / Önizleme aktifken doldurulur; bulut yer tutucularında yalnızca `SIIGBF_INCACHEONLY` kullanılır.
- **ZIP Arşivleri:** `.zip` dosyaları `Location::ZipArchive` ile salt-okunur gezilebilir ve akışlı olarak çıkarılabilir.
- **Güvenli Anahtar Saklama:** AI API anahtarları **yalnızca** Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`, hedef öneki `ExplorerRS/<provider_id>`) içinde saklanır.

---

### 5.2 Tanıdık Modern Windows 11 Arayüzü, Tek-Örnek IPC ve Yerelleştirme (`explorer-app` + `explorer-core`)

#### Tek Örnek / Çok Pencere (Single-Instance Multi-Window)
- Uygulama açılışında kullanıcı SID'sine özgü bir **Windows Named Mutex** (`Local\ExplorerRS-Instance-<sid>`) ve **Named Pipe** (`\\.\pipe\ExplorerRS-IPC-<sid>`) oluşturur.
- İkinci bir `explorer-rs.exe [yol]` çağrısı mevcut örneği bulur, argümanları Named Pipe üzerinden iletir ve anında kapanır:
  - Varsayılan davranış: aktif pencerede **yeni sekme** açar ve pencereyi öne getirir.
  - `--new-window` bayrağıyla: aynı süreç içinde **yeni GPUI penceresi** açar.
- Tüm pencereler tek bir sıcak arama indeksini, tek bir ikon/küçük resim LRU'sunu ve tek bir AI işlem günlüğü koordinatörünü paylaşır.

#### Yerelleştirme (`explorer-core::i18n`, İlk Günden `tr` + `en`)
- Derleme zamanı statik anahtar tablosu (`enum TextKey` → `&'static str`, sıfır çalışma zamanı heap ayırması).
- İlk açılışta Windows görüntüleme dilini (`GetUserDefaultUILanguage`) okuyup Türkçe (`0x041F`) ise `tr`, diğerlerinde `en` seçer; ayarlardan manuel değiştirilebilir.
- Tarih/saat ve dosya boyutu biçimlendirme (KB/MB/GB, ondalık ayırıcı) aktif yerel ayara uyumludur.

#### Pencere & Tema Estetiği + Bellek Ölçüm Kapısı
- `gpui-kit` 1.1 (`gpui` 0.3 + `gpui_platform` 0.3 + `gpui-component` 1.1) — yalnızca kullanılan bileşen/varlık feature'ları açık.
- Pencere `HWND` üzerinden Windows 11 **Mica Alt** (`DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_TABBEDWINDOW`), sistem teması (`AppsUseLightTheme`) izleme ve `Segoe UI Variable` / `Segoe UI` DirectWrite render.
- **Kilometre Taşı 2 RAM Doğrulama Kapısı:** İskelet GPUI + Mica penceresi açıldığı anda `--release` derlemesinde gerçek `Private Working Set` ölçülür. Eğer taban RAM 45 MB sınırına yaklaşırsa kullanılmayan GPUI asset/font katmanları budanır ve gerçek ölçüm raporlanır.

#### Ekran Yerleşimi

```text
+---------------------------------------------------------------------------------------------------+
| [ Tab 1: İndirilenler  x ] [ Tab 2: Projeler  x ] [ + ]                              [ _ ][ □ ][X]|
+---------------------------------------------------------------------------------------------------+
| [<][>][^][↻] | [ Bu Bilgisayar > F: > Noramu > ExplorerRS       ] | [ 🔍 Ara... (Aktif ▾) ]       |
+---------------------------------------------------------------------------------------------------+
| [+ Yeni ▾] [✂][📋][📄][✏][🗑] | [⇅ Sırala ▾] [⊞ Görünüm ▾]       | [ ✨ AI Organizer ] [ ◫ Önizle]|
+--------------------+-----------------------------------------------------+------------------------+
| Hızlı Erişim       | Ad                      | Değiştirme    | Tür |Boyut| ✨ AI Organizer        |
|  ★ Masaüstü        | ----------------------------------------------------| Kapsam: Aktif Klasör ▾ |
|  ★ İndirilenler    | 📁 Proje-Web (Git)      | 24.12 13:10   | Kls |  —  | ☑ Belirsiz adları düz. |
|  ★ Belgeler        | 📄 fatura_2026_03.pdf   | 21.12 09:42   | PDF | 412K| [ Talimat (opsiyonel) ]|
|  ★ Resimler        | 🖼 IMG_4021.jpg         | 19.12 18:05   | JPG | 3.2M| [ 1. Klasörü Tara ]    |
|                    | 📄 notlar_taslak.txt    | 18.12 11:20   | TXT |  14K|                        |
| Bu Bilgisayar      | 📦 yedek_eski.zip       | 10.12 22:01   | ZIP | 84M | 📋 Önerilen Plan (142) |
|  💾 Yerel Disk (C:)| ... (120 FPS sanal liste — 100.000+ satır) ...      | ☑ 📁 Finans (12)       |
|     [████░░░] 62%  |                                                     |   ↳ fatura_2026_03.pdf |
|  💾 Veri (F:)      |                                                     |   ↳ scan_001.pdf       |
|     [██░░░░░] 28%  |                                                     |     → 2026_Fatura.pdf  |
|                    |                                                     | ☑ 📁 Fotoğraflar/2026  |
| Ağ Paylaşımları    |                                                     | 🔒 Proje-Web (Korundu) |
|  🌐 \\NAS\Arsiv    |                                                     |                        |
|  🗑 Geri Dönüşüm ↗ |                                                     | [ Uygula ] [ ↩ Geri Al]|
+--------------------+-----------------------------------------------------+------------------------+
| 142 öğe | 2 seçili (3.6 MB) | İndeks: Güncel                             | [☰][⊞] | RAM: 31 MB    |
+---------------------------------------------------------------------------------------------------+
```

#### Klavye Kısayolları ve Önizleme Çekmecesi
- **Gezinme & Sekmeler:** `Ctrl+T`, `Ctrl+W`, `Ctrl+Tab` / `Ctrl+Shift+Tab`, `Alt+Left/Right/Up`, `Ctrl+L` / `Alt+D`, `F5`, `Ctrl+N` (yeni pencere).
- **Dosya İşlemleri:** `Ctrl+C/X/V`, `Del` (Geri Dönüşüm Kutusu), `Shift+Del` (kalıcı sil), `F2` (uzantı dışı otomatik seçili satır içi yeniden adlandırma), `Alt+Enter` (Windows Özellikler `ShellExecuteExW("properties")`), `Shift+Sağ Tık` (izole Windows Kabuk Menüsü), `Ctrl+Z` (son AI veya tekil yeniden adlandırma/taşıma geri alma).
- **Arama & Paneller:** `Ctrl+F`, `Alt+P` (Önizleme), `Ctrl+Shift+O` (AI Organizer).
- **Önizleme Çekmecesi:** Metin/kod (ilk 64 KB akışlı), görseller (boyut sınırlı decode, bulut yer tutucuları hariç), klasör/PDF/ZIP özet kartı.

---

### 5.3 İki Katmanlı Hibrit Arama Motoru (`explorer-search`)

```rust
pub trait SearchBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn supports_scope(&self, root: &Path) -> bool;
    fn search(
        &self,
        query: &ParsedQuery,
        root: &Path,
        cancel: &AtomicBool,
        sink: &Sender<SearchHit>,
    ) -> Result<SearchStats, SearchError>;
}
```

- **Katman 1 — Anlık Paralel Win32 Tarayıcı (`ParallelWin32Backend`, UAC gerektirmez):**
  - Sınırlandırılmış `rayon` havuzu (`min(cores, 8)` thread) üzerinde `FindFirstFileExW` ile derinlemesine tarar; her eşleşmeyi `nucleo-matcher` ile puanlayıp akışlı olarak `Sender<SearchHit>` kanalına iletir.
  - Her yeni tuş vuruşunda önceki aramanın `AtomicBool` iptal bayrağı set edilir (~1–2 ms içinde durur).
- **Katman 2 — Tembel Sıcak Bellek-İçi İndeks (`HotMemoryIndexBackend`, UAC gerektirmez):**
  - Açılışta RAM'i şişirmemek için **tembel (lazy)** çalışır: kullanıcı arama başlattığında veya bir klasörü ziyaret ettiğinde/sabitlediğinde arka planda düşük öncelikle kompakt **String Arena + Önek/Trigram Tablosuna** eklenir.
  - **Sert Bellek Tavanı:** Varsayılan **8 MB** (yaklaşık 100.000–130.000 giriş; ayarlardan 15 MB'a çıkarılabilir). Sınır aşılırsa en eski kullanılmamış (LRU) alt ağaç indeksten düşürülür.
  - `ReadDirectoryChangesW` ile canlı güncel tutulur; arama süresi < 5–20 ms.
- **Gelecek Eklenti Sınırı (v2):** Opsiyonel NTFS MFT/USN Windows servisi aynı `SearchBackend` trait'i üzerinden UI/Core değişmeden bağlanabilir.
- **Sorgu Sözdizimi (`ParsedQuery`):** Serbest metin (bulanık / alt-dize) + `ext:pdf,docx`, `size:>10mb`, `size:<500kb`, `modified:today|week|month|2026`, `kind:image|video|audio|doc|code|archive|folder`.

---

### 5.4 Amiral Gemisi Özellik: AI Organizer (`explorer-ai`)

#### Uçtan Uca Akış (4 Aşama — Bulut İçin Zorunlu 2 Adımlı Gizlilik Kapısı)

```mermaid
flowchart LR
    S1["1. Yerel Aşamalı Tarama\nMetaveri + Proje/Bulut Koruması\n+ Belirsiz Dosya Özeti (≤4KB)"]
    GATE["Gizlilik & Maliyet Kapısı\n(Bulut için zorunlu onay:\nÖğe/Özet/Token + Redaksiyon)"]
    S2["2. AI Planlama\nHibrit Sağlayıcı (OpenAI/Ollama,\nGemini, Claude) -> JSON Plan"]
    S3["3. Deterministik Doğrulama\n& Kullanıcı Onayı\n(Type-State: Draft -> Validated -> Approved)"]
    S4["4. Atomik Yürütme\n& İşlem Günlüğü (WAL)\n(Tek Tıkla Undo / Çökme Kurtarma)"]

    S1 --> GATE --> S2 --> S3 --> S4
```

#### Aşama 1: Aşamalı Akıllı Yerel Tarama, Proje/Bulut Koruması ve Gizlilik
1. **Kapsam & Hedef Kökler (Yapılandırılmış, Deterministik):**
   - **Tek klasör modu (varsayılan):** Yalnızca aktif klasör taranır; tüm hedefler kesinlikle bu kök içinde kalır.
   - **Çoklu klasör modu:** Kullanıcı UI'da kaynak klasörleri (`source_roots`) ve açıkça izin verilen hedef kökleri (`allowed_target_roots` — varsayılan olarak seçili kaynak klasörlerin kendisi veya kullanıcının seçtiği tek bir ana hedef klasör) belirler. Serbest metin talimatlar **asla** bu izinli kök sınırını genişletemez.
2. **Sert Sistem, Proje ve Bulut Koruması (LLM'den ÖNCE, Deterministik):**
   - **Yasaklı Sistem Yolları:** `C:\Windows`, `Program Files`, `Program Files (x86)`, `ProgramData`, `$RECYCLE.BIN`, `System Volume Information`, kullanıcı `AppData` kökü.
   - **Atomik Proje / Uygulama Kökleri (`AtomicUnit`):** `.git`, `Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`, `*.sln`, `.obsidian`, `node_modules`, `.venv` veya kurulu uygulama işaretçileri içeren klasörler bütün olarak korunur; içleri asla parçalanmaz, yalnızca tüm klasör tek parça taşınabilir.
   - **OneDrive / Bulut Yer Tutucuları (`CLOUD_PLACEHOLDER`):** Pass-2 yerel okuma bu dosyaları **asla açmaz / indirmez**. Taranan klasörde bulut-senkronlu dosyalar tespit edilirse UI'da açık bir uyarı bandı ve `"Sadece bulutta duran dosyaları plan dışı bırak"` seçeneği (varsayılan: açık, kullanıcı isterse taşıyabilir) gösterilir.
3. **Geçiş 1 (Metaveri + Yapı — Milisaniyeler):** Göreceli adlar, uzantılar, boyutlar, tarihler, `AtomicUnit` ve `CLOUD_PLACEHOLDER` bayrakları kompakt `ScanSnapshot` içine alınır.
4. **Geçiş 2 (Hedefli Belirsizlik Özetleme — Yerel ve Sınırlı):**
   - Çift dilli (`tr` + `en`) belirsiz ad sezgileriyle eşleşen dosyalar (`IMG_\d+`, `WhatsApp Image`, `Screenshot`, `Ekran Görüntüsü`, `scan.*`, `Belge\d*`, `Document\d*`, `Yeni Metin Belgesi`, `New Text Document`, `Untitled`, `download`, rastgele UUID/hex adları) seçilir.
   - **Derin Özet modu (opsiyonel toggle):** Aynı **≤ 4 KB okuma / ~300 karakter** yerel özetleyiciyi sadece belirsiz adlı dosyalarda değil, desteklenen tüm yerel metin/belge/EXIF dosyalarında çalıştırır (yine tarama bütçesi ve hassas dosya filtresiyle sınırlıdır; tam dosya okuması yapılmaz).
   - **Hassas Dosya Filtresi (Asla okunmaz):** `.env`, `.env.*`, `*.pem`, `*.key`, `*.pfx`, `*.p12`, `*.kdbx`, `id_rsa*`, `id_ed25519*`, `*secret*`, `*password*`, `*sifre*`, `*token*`, tarayıcı profil dizinleri.
   - **Sınırlı Yerel Çıkarıcılar (Dosya başına ≤ 4 KB okuma → ≤ 300 karakter özet, tek taramada maks 200 dosya):**
     - Düz metin / kod / Markdown / CSV: İlk 4 KB UTF-8 satır başları.
     - PDF (`lopdf`): Başlık/yazar metaverisi + 1. sayfadan ilk ~300 karakter (şifreli PDF atlanır).
     - DOCX / XLSX / PPTX (`zip`): `docProps/core.xml` + belge başı kısa kesit.
     - Görseller (`kamadak-exif`): Yalnızca EXIF çekim tarihi, kamera modeli ve boyut (ham piksel gönderilmez).
5. **Bulut Gizlilik & Maliyet Kapısı (`PiiRedactor`):**
   - Bulut sağlayıcı seçiliyse yerel tarama bittiğinde durulur ve kullanıcıya: taranan öğe sayısı, kaç belirsiz dosya özeti eklendiği, tahmini token/maliyet, `"Belirsiz dosya özetlerini (≤ 4 KB) buluta dahil et"` onay kutusu ve `"Gönderilecek Özeti İncele"` önizleme butonu sunulur.
   - Buluta giden her Pass-2 özet metni gönderim öncesi deterministik `PiiRedactor` filtresinden geçer (API anahtarları, özel anahtar başlıkları, kredi kartı/IBAN/TCKN benzeri diziler, `password=`/`token=` desenleri `[REDACTED]` olarak maskelenir).
   - Yerel sağlayıcılarda (`localhost` Ollama / LM Studio) kullanıcı isterse tek tıkla doğrudan planlamaya geçebilir.

#### Aşama 2: Hibrit Sağlayıcı Katmanı (`AiProvider`)
- Çalışma zamanında seçilebilir nesne-güvenli trait (`Arc<dyn AiProvider>`):
  1. **`OpenAiCompatProvider`**: OpenAI, **Ollama** (`http://localhost:11434/v1`), **LM Studio** (`http://localhost:1234/v1`), OpenRouter, Groq, vLLM.
  2. **`GeminiProvider`**: Google Gemini REST API (`responseMimeType: "application/json"`).
  3. **`ClaudeProvider`**: Anthropic Messages API (yapısal JSON araç şeması).
- **Dil Politikası:** AI Organizer klasör adlarını ve "Bu ne işe yarıyor?" açıklamalarını varsayılan olarak aktif arayüz dilinde (`tr` veya `en`) üretir; AI çekmecesinde `"Klasör adları: Arayüz dili | Mevcut klasör dili"` seçeneği bulunur.
- **Büyük Klasör Ölçekleme:** 500+ öğede önce uzantı/klasör kümeleri özetlenir ve 250–350 öğelik parçalar halinde ilk parçada oluşan üst kategori şeması sonraki parçalara bağlam verilerek tutarlı plan üretilir.
- **Kullanıcı Kılavuzu:** Opsiyonel doğal dil talimatı + hazır profiller (`Genel Temizlik`, `İndirilenler Düzenleyici`, `Geliştirici Çalışma Alanı`, `Medya & Belgeler`).

#### Aşama 3: İzinli v1 İşlemleri ve Type-State Güvenli Plan Yaşam Döngüsü
v1'de AI yalnızca şu 3 güvenli eylem türünü önerebilir (**silme / Geri Dönüşüm Kutusu yoktur**):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanOp {
    /// Hedef kategori klasörü oluştur
    CreateDir { path: PathBuf },
    /// Dosya veya AtomicUnit klasörü adını koruyarak taşı
    Move { src: PathBuf, dst: PathBuf, reason: String },
    /// Yalnızca belirsiz adlı tekil dosyayı taşı + anlamlı ad ver (kullanıcı ayarıyla açılıp kapatılabilir)
    MoveAndRename { src: PathBuf, dst: PathBuf, reason: String },
}

pub struct Draft;
pub struct Validated;
pub struct Approved;

pub struct OrganizationPlan<State> { /* ... */ _state: PhantomData<State> }
```

- **`Draft → Validated` (`validate(&SafetyPolicy)` — %100 Deterministik Rust Kontrolü):**
  1. Tüm `src` yolları tarama anında mevcut ve `policy.source_roots` içinde.
  2. Tüm `dst` ve `CreateDir` yolları kanonikleştirildikten sonra (`..` kaçışı yok) `policy.allowed_target_roots` içinde.
  3. Yasaklı sistem yollarına, `AtomicUnit` içindeki alt dosyalara ve (kullanıcı dışladıysa) `CLOUD_PLACEHOLDER` dosyalarına dokunulmaz.
  4. `MoveAndRename` yalnızca tekil ve belirsiz olarak işaretlenmiş dosyalarda ve kullanıcı `"Belirsiz adları düzelt"` seçeneğini açık tuttuysa kabul edilir (kapalıysa otomatik olarak orijinal adı koruyan `Move`a düşürülür).
  5. Döngüsel klasör taşıması ve hedef çakışması engellenir; hedef doluysa deterministik olarak `AutoRename` (`dosya (2).pdf`) veya `Skip` işaretlenir — **asla sessiz üzerine yazma yok**.
  6. Önceden var olan boşaltılmış alt klasörler v1'de silinmez (`PreserveExistingDirs`); böylece geri alma mekanizması %100 öngörülebilir kalır.
- **Kullanıcı İnceleme Ekranı (AI Organizer Çekmecesi):**
  - Önce/Sonra ağaç önizlemesi, kategori bazlı *"Bu ne işe yarıyor?"* özeti, yeniden adlandırma fark rozeti (`eski_ad → yeni_ad`), çakışma uyarıları, kategori/öğe bazlı onay kutuları ve hedef klasör adını elle düzenleme.
- **`Validated → Approved` (`approve(&ApprovalSelection)`):**
  - **Yalnızca `OrganizationPlan<Approved>` üzerinde `.execute(...)` metodu vardır.**

#### Aşama 4: Atomik Yürütme, İşlem Günlüğü (WAL) ve Tek Tıkla Undo
- Yürütme öncesi `%LOCALAPPDATA%\ExplorerRS\journals\<uuid>.jsonl` dosyası açılır.
- Her adım:
  1. `Intent { op_id, op }` günlüğe yazılıp `sync_data()` ile diske indirilir.
  2. Yeni klasör açılıyorsa `CreatedDir { path }` kaydedilir.
  3. Aynı sürücüde Win32 `MoveFileExW` (`MOVEFILE_REPLACE_EXISTING` **kapalı**!); farklı sürücüde güvenli kopyala-boyut/doğrula-sil.
  4. `Committed { op_id }` veya `Failed { op_id, reason }` kaydedilir.
- **Kısmi Hata (`ERROR_SHARING_VIOLATION` vb.):** Kilitli dosya atlanıp sonuç özetine yazılır; diğer bağımsız adımlar tamamlanır ve tek tıkla "Tümünü Geri Al" hazır kalır.
- **Tek Tıkla Geri Alma (`Undo`):** `Committed` kayıtları ters sırada geri taşınır, yalnızca bu işlemde oluşturulmuş (`CreatedDir`) ve artık boş olan klasörler kaldırılır. Son **20** işlem uygulama yeniden başlatılsa bile geri alınabilir.
- **Çökme Kurtarma:** Başlangıçta `InProgress` günlük tespit edilirse kullanıcıya "Yarım Kalan AI İşlemini Geri Al" uyarısı gösterilir.

---

## 6. Rust Mühendislik Standartları (`rust-best-practices` Kuralları)

1. **Workspace Lint Disiplini (`Cargo.toml`):**
   ```toml
   [workspace.lints.rust]
   unsafe_code = "warn"              # Yalnızca explorer-fs, explorer-shell-helper & app DWM/IPC köprüsünde #[expect] ile izinli
   future_incompatible = "warn"
   nonstandard_style = "deny"
   missing_docs = "warn"             # Kütüphane crate'lerinde #![deny(missing_docs)]

   [workspace.lints.clippy]
   all = { level = "deny", priority = 10 }
   perf = { level = "deny", priority = 9 }
   redundant_clone = { level = "deny", priority = 9 }
   needless_collect = { level = "deny", priority = 8 }
   large_enum_variant = { level = "deny", priority = 8 }
   unwrap_used = { level = "deny", priority = 8 }
   expect_used = { level = "deny", priority = 8 }
   pedantic = { level = "warn", priority = 3 }
   ```
   - `#[allow(...)]` yerine gerekçe yorumlu `#[expect(clippy::...)]` kullanılır.
   - Zorunlu kapı: `cargo clippy --all-targets --all-features --locked -- -D warnings`.
2. **Hata Yönetimi:** Tüm kütüphane crate'lerinde yalnızca `thiserror`; `anyhow` yalnızca `explorer-app`, `explorer-shell-helper`, `xtask` ve test yardımcılarında. Üretim kodunda `unwrap()` / `expect()` / `panic!` yasak.
3. **Sahiplik, Bellek ve Dispatch:** Sıcak yollarda ödünç alma (`&str`, `&Path`, `&[T]`), `CompactString`, `Cow<'_, str>`, statik dispatch (`impl Trait`); dinamik dispatch (`Arc<dyn Trait>`) yalnızca `AiProvider` ve `SearchBackend` sınırlarında. Her `unsafe` blokta `// SAFETY:` yorumu zorunlu.
4. **Test ve Benchmark Stratejisi:**
   - Davranış odaklı birim testler (test başına tek davranış, `assert_matches!`, `rstest`).
   - `cargo insta` (YAML) snapshot testleri: AI prompt şemaları, JSON ayrıştırma, PII redaksiyon ve doğrulama çıktıları.
   - `tempfile` entegrasyon testleri: gerçek Win32 `FindFirstFileExW`, `ReadDirectoryChangesW`, çakışmalı taşıma, kilitli dosya, WAL Undo ve çökme kurtarma.
   - `criterion` + `--release` benchmark'ları: 50.000 dosyalık ağaçta klasör okuma, arama gecikmesi ve bellek profili.

---

## 7. Aşamalı Teslimat Yol Haritası (4 Çalışan Kilometre Taşı)

Her kilometre taşı kendi uygulama planına (`docs/superpowers/plans/`) sahip olacak ve tek başına derlenip test edilebilen çalışan bir çıktı verecektir:

1. **Kilometre Taşı 1 — Çekirdek, i18n ve Win32 Dosya Sistemi (`explorer-fs` + `explorer-core` + `xtask`):**
   - Cargo workspace, lint/xtask kapıları, `Location` + `CompactString` + `ExtInterner` + `CLOUD_PLACEHOLDER` veri modeli, akışlı `FindFirstFileExW`, debounced `ReadDirectoryChangesW`, `IFileOperation` + `MoveFileExW`, ZIP okuyucu/çıkarıcı, Credential Manager, çok-pencereli UI-bağımsız `explorer-core` (sekmeler, geçmiş, sıralama, ayarlar, `tr`/`en` i18n) ve `criterion` benchmark'ları.
2. **Kilometre Taşı 2 — Modern Windows 11 GPUI Kabuğu & İzole Shell Menüsü (`explorer-app` + `explorer-shell-helper`):**
   - GPUI (`gpui-kit`) pencere iskeleti + **erken 45 MB RAM doğrulama kapısı**, Named Mutex/Pipe tek-örnek IPC, DWM Mica Alt + sistem teması, sekmeler, breadcrumb, sol gezinme ağacı (Hızlı Erişim, Bu Bilgisayar sürücü çubukları, Ağ Paylaşımları, Geri Dönüşüm kısayolu), 120 FPS sanallaştırılmış Detaylar/Liste/Büyük Simgeler görünümü, 16 MB LRU küçük resim / 4 MB ikon önbelleği, modern sağ tık menüsü + izole `explorer-shell-helper.exe` (`IContextMenu`), `IDropTarget`/`DoDragDrop`, satır içi `F2` ve Önizleme çekmecesi.
3. **Kilometre Taşı 3 — İki Katmanlı Hibrit Arama (`explorer-search` + UI Entegrasyonu):**
   - `SearchBackend` trait'i, yapısal sorgu ayrıştırıcısı (`ext:`, `size:`, `modified:`, `kind:`), iptal edilebilir paralel Win32 tarayıcı, tembel 8 MB tavanlı canlı sıcak indeks (`ReadDirectoryChangesW` senkronlu) ve arama arayüzü entegrasyonu.
4. **Kilometre Taşı 4 — Amiral Gemisi AI Organizer (`explorer-ai` + GPUI AI Çekmecesi):**
   - Aşamalı tarayıcı + `AtomicUnit` / sistem / `CLOUD_PLACEHOLDER` koruyucuları + çift dilli belirsizlik tespiti + 4 KB yerel özetleyiciler (metin/PDF/DOCX/EXIF), bulut 2 adımlı gizlilik/maliyet kapısı + `PiiRedactor`, hibrit `AiProvider` adaptörleri (OpenAI/Ollama/LM Studio, Gemini, Claude), Type-State plan doğrulayıcı (`Draft → Validated → Approved`), etkileşimli Önce/Sonra AI Organizer çekmecesi (`Move` + `MoveAndRename`), kalıcı JSONL WAL günlüğü, tek tıkla Undo ve çökme kurtarma.

---

## 8. Tasarımcı Kararları (İnceleme Sırasında Sabitlenen Mühendislik Varsayılanları)

Okurken özellikle kontrol etmeni istediğim, konuşma dışı teknik ayrıntılar için verdiğim kararlar:
1. **İzole Kabuk Menüsü (`explorer-shell-helper.exe`):** 3. parti Windows sağ tık eklentileri (OneDrive, AV, 7-Zip, Git) ana sürece yüklenip kalıcı 20–80 MB RAM yemesin ve çökme riski yaratmasın diye klasik `IContextMenu` tek kullanımlık minik bir yardımcı süreçte çalışıp menü kapanınca 0 byte RAM bırakarak kapanır; günlük hızlı işlemler ("Terminalde Aç", "VS Code ile Aç", "✨ AI ile Düzenle") anlık modern GPUI menüsündedir.
2. **Bulut AI İçin 2 Adımlı Gizlilik Kapısı & PII Maskeleme:** Bulut sağlayıcı seçiliyken yerel tarama sonrası durulur, gönderilecek özet sayısı/token tahmini gösterilir ve 300 karakterlik belirsiz dosya özetleri deterministik PII/anahtar maskelemesinden geçer; yerel Ollama/LM Studio'da tek tıkla çalışabilir. "Derin Özet" modu da dosya başına aynı 4 KB / 300 karakter sınırını korur.
3. **Sert ve Gerçekçi RAM Tavanları:** Boşta ≤ 45 MB hedefi tek pencere + normal klasör açık hal için tanımlandı ve Kilometre Taşı 2 başında ölçüm kapısı eklendi. Sıcak arama indeksi açılışta agresif dolmak yerine **tembel** büyür (varsayılan 8 MB tavan, maks 15 MB); küçük resim önbelleği varsayılan **16 MB** (maks 32 MB) tavanlıdır.
4. **Tek Örnek / Çok Pencere (Single-Instance):** Named Mutex + Named Pipe ile birden fazla pencere tek süreçte ortak önbellek ve indeksi paylaşır; dışarıdan `explorer-rs.exe <yol>` çağrısı varsayılan olarak yeni sekme açar (`--new-window` ile yeni pencere).
5. **Deterministik `SafetyPolicy` ve OneDrive Koruması:** Serbest metin AI talimatları kök sınırını asla genişletemez (çoklu klasör hedefleri UI'dan açıkça seçilir). OneDrive bulut-yer-tutucu dosyaları asla kazara indirilmez ve AI toplu taşımasında açık uyarıyla varsayılan olarak korunur.
6. **Manuel Dosya İşlemlerinde Yerel Windows `IFileOperation` Diyalogları:** Manuel kopyala/taşı/sil işlemleri çakışma çözümü, ilerleme çubuğu ve UAC yükseltmesi için Windows'un yerel `IFileOperation` diyaloglarını kullanır; özel GPUI ilerleme/WAL akışı AI Organizer'a ayrılır.
7. **API Anahtarları & Günlükler:** API anahtarları yalnızca Windows Credential Manager'da tutulur; son 20 AI işlemi `%LOCALAPPDATA%\ExplorerRS\journals\` altında saklanır.

---

## 9. Uygulayıcıya (Builder) Bırakılan Detaylar

- Bireysel UI renk token'ları, piksel boşlukları ve mikro animasyon süreleri (Windows 11 Fluent koyu/açık estetiğine uygun olmak kaydıyla).
- `explorer-ai` içindeki LLM sistem prompt metinlerinin tam ifade biçimi (belirtilen JSON şeması, gizlilik kuralları, dil politikası ve `AtomicUnit` kısıtlarına uymak kaydıyla).
- `xtask` alt komutlarının iç argüman biçimi ve CI iş akışı şablonu.
- İç modül/dosya bölünmeleri (crate sınırları ve genel arayüzler korunmak kaydıyla).
