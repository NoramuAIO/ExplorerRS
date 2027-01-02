//! Built-in Windows 11 Settings search catalog (`ms-settings:*`) and top address bar command
//! dispatcher (`cmd`, `powershell`, `pwsh`, `wt`, `code`, `rscode`, `wsl`, `control`, `*.msc`,
//! `*.cpl`, plus user-defined custom address bar commands).

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use compact_str::CompactString;
use explorer_core::{AddressBarCommand, Locale};
use explorer_fs::{EntryFlags, open_shell_target_async};
use explorer_search::{SearchHit, fold_search_text};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Prefix identifying synthetic Windows Settings search hits (`ms-settings:*`).
pub const WINDOWS_SETTINGS_URI_PREFIX: &str = "ms-settings:";

/// Returns `true` when `path` represents a Windows Settings URI (`ms-settings:*`).
#[must_use]
pub fn is_windows_settings_uri(path: &Path) -> bool {
    path.to_str().is_some_and(|s| {
        s.to_ascii_lowercase()
            .starts_with(WINDOWS_SETTINGS_URI_PREFIX)
    })
}

struct SettingsCatalogEntry {
    uri: &'static str,
    title_tr: &'static str,
    title_en: &'static str,
    keywords: &'static str,
}

const WINDOWS_SETTINGS_CATALOG: &[SettingsCatalogEntry] = &[
    SettingsCatalogEntry {
        uri: "ms-settings:",
        title_tr: "Windows Ayarları (Ana Sayfa)",
        title_en: "Windows Settings (Home)",
        keywords: "ayarlar settings windows control sistem",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:display",
        title_tr: "Ekran (Çözünürlük, Ölçek, Yenileme Hızı)",
        title_en: "Display (Resolution, Scale, Refresh Rate)",
        keywords: "ekran display monitor cozunurluk resolution hz refresh olcek scale hdr parlaklik brightness",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:nightlight",
        title_tr: "Gece Işığı",
        title_en: "Night Light",
        keywords: "gece isigi night light mavi isik blue light ekran",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:sound",
        title_tr: "Ses (Hoparlör, Mikrofon, Ses Düzeyi)",
        title_en: "Sound (Speakers, Microphone, Volume)",
        keywords: "ses sound audio hoparlor speaker kulaklik headphone mikrofon microphone volume",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:notifications",
        title_tr: "Bildirimler ve Eylemler",
        title_en: "Notifications & Actions",
        keywords: "bildirim notifications rahatsiz etme do not disturb focus odak",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:powersleep",
        title_tr: "Güç ve Pil (Uyku, Güç Modu)",
        title_en: "Power & Battery (Sleep, Power Mode)",
        keywords: "guc pil power battery uyku sleep sarj enerji energy performans performance",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:storagesense",
        title_tr: "Depolama (Disk Alanı, Geçici Dosyalar)",
        title_en: "Storage (Disk Space, Temporary Files)",
        keywords: "depolama storage disk alan space gecici temp cleanup temizleme",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:multitasking",
        title_tr: "Çoklu Görev (Pencere Yaslama, Alt+Tab)",
        title_en: "Multitasking (Snap Windows, Alt+Tab)",
        keywords: "coklu gorev multitasking snap yaslama alt tab sanal masaustu virtual desktop",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:clipboard",
        title_tr: "Pano (Pano Geçmişi)",
        title_en: "Clipboard (Clipboard History)",
        keywords: "pano clipboard kopyalama gecmisi history win+v",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:remotedesktop",
        title_tr: "Uzak Masaüstü (RDP)",
        title_en: "Remote Desktop (RDP)",
        keywords: "uzak masaustu remote desktop rdp mstsc",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:recovery",
        title_tr: "Kurtarma (Sıfırlama, Gelişmiş Başlangıç)",
        title_en: "Recovery (Reset PC, Advanced Startup)",
        keywords: "kurtarma recovery sifirla reset format gelismis baslangic",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:activation",
        title_tr: "Etkinleştirme (Windows Lisansı)",
        title_en: "Activation (Windows License)",
        keywords: "etkinlestirme activation lisans license anahtar key product",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:about",
        title_tr: "Sistem Hakkında (CPU, RAM, Cihaz Özellikleri)",
        title_en: "About System (CPU, RAM, Device Specs)",
        keywords: "hakkinda about sistem system ram cpu islemci bilgisayar adi device name ozellikler specs",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:bluetooth",
        title_tr: "Bluetooth ve Cihazlar",
        title_en: "Bluetooth & Devices",
        keywords: "bluetooth cihazlar devices kulaklik bagla pair aygitlar",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:printers",
        title_tr: "Yazıcılar ve Tarayıcılar",
        title_en: "Printers & Scanners",
        keywords: "yazici printer tarayici scanner",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:mousetouchpad",
        title_tr: "Fare (İmleç Hızı, Kaydırma)",
        title_en: "Mouse (Pointer Speed, Scrolling)",
        keywords: "fare mouse imlec cursor dpi hiz speed scroll",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:devices-touchpad",
        title_tr: "Dokunmatik Yüzey (Touchpad)",
        title_en: "Touchpad",
        keywords: "dokunmatik yuzey touchpad hareketler gestures",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:usb",
        title_tr: "USB Ayarları",
        title_en: "USB Settings",
        keywords: "usb otg baglanti port cihaz",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:autoplay",
        title_tr: "Otomatik Kullan",
        title_en: "AutoPlay",
        keywords: "otomatik kullan autoplay usb cd dvd",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:camera",
        title_tr: "Kameralar",
        title_en: "Cameras",
        keywords: "kamera camera webcam",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:network-status",
        title_tr: "Ağ ve İnternet",
        title_en: "Network & Internet",
        keywords: "ag network internet baglanti connection ip dns",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:network-wifi",
        title_tr: "Wi-Fi (Kablosuz Ağlar)",
        title_en: "Wi-Fi (Wireless Networks)",
        keywords: "wifi wi-fi kablosuz wireless wlan sifre",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:network-ethernet",
        title_tr: "Ethernet (Kablolu Ağ)",
        title_en: "Ethernet (Wired Network)",
        keywords: "ethernet kablolu lan ip dns",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:network-vpn",
        title_tr: "VPN Bağlantıları",
        title_en: "VPN Connections",
        keywords: "vpn ag baglanti tunnel",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:network-proxy",
        title_tr: "Ara Sunucu (Proxy)",
        title_en: "Proxy",
        keywords: "proxy ara sunucu http socks",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:network-mobilehotspot",
        title_tr: "Mobil Etkin Nokta (Hotspot)",
        title_en: "Mobile Hotspot",
        keywords: "hotspot mobil etkin nokta internet paylasimi",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:network-airplanemode",
        title_tr: "Uçak Modu",
        title_en: "Airplane Mode",
        keywords: "ucak modu airplane mode",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:personalization",
        title_tr: "Kişiselleştirme",
        title_en: "Personalization",
        keywords: "kisisellestirme personalization gorunum appearance",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:personalization-background",
        title_tr: "Arka Plan (Duvar Kağıdı)",
        title_en: "Background (Wallpaper)",
        keywords: "arka plan duvar kagidi background wallpaper",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:colors",
        title_tr: "Renkler (Koyu / Açık Tema, Vurgu Rengi)",
        title_en: "Colors (Dark / Light Mode, Accent Color)",
        keywords: "renkler colors koyu dark acik light tema theme vurgu accent saydamlik transparency",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:themes",
        title_tr: "Temalar",
        title_en: "Themes",
        keywords: "tema temalar themes simge icon sesler",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:lockscreen",
        title_tr: "Kilit Ekranı",
        title_en: "Lock Screen",
        keywords: "kilit ekrani lock screen ekran koruyucu screensaver",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:personalization-start",
        title_tr: "Başlat Menüsü",
        title_en: "Start Menu",
        keywords: "baslat start menu klasorler",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:taskbar",
        title_tr: "Görev Çubuğu",
        title_en: "Taskbar",
        keywords: "gorev cubugu taskbar dock sistem tepsisi tray",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:fonts",
        title_tr: "Yazı Tipleri (Fontlar)",
        title_en: "Fonts",
        keywords: "yazi tipleri font fonts ttf otf",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:appsfeatures",
        title_tr: "Yüklü Uygulamalar (Program Ekle/Kaldır)",
        title_en: "Installed Apps (Add or Remove Programs)",
        keywords: "uygulamalar apps program kaldir uninstall yuklu installed features",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:defaultapps",
        title_tr: "Varsayılan Uygulamalar",
        title_en: "Default Apps",
        keywords: "varsayilan uygulamalar default apps tarayici browser explorerrs uzanti extension",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:startupapps",
        title_tr: "Başlangıç Uygulamaları",
        title_en: "Startup Apps",
        keywords: "baslangic startup boot acilis uygulamalari",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:optionalfeatures",
        title_tr: "İsteğe Bağlı Özellikler",
        title_en: "Optional Features",
        keywords: "istege bagli optional features wsl openssh",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:yourinfo",
        title_tr: "Hesaplar (Bilgileriniz)",
        title_en: "Accounts (Your Info)",
        keywords: "hesaplar accounts profil profile kullanici user microsoft",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:signinoptions",
        title_tr: "Oturum Açma Seçenekleri (PIN, Parola, Windows Hello)",
        title_en: "Sign-in Options (PIN, Password, Windows Hello)",
        keywords: "oturum acma sign-in pin parola sifre password parmak izi fingerprint hello",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:otherusers",
        title_tr: "Diğer Kullanıcılar",
        title_en: "Other Users",
        keywords: "diger kullanicilar other users aile family yonetici admin hesap",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:dateandtime",
        title_tr: "Tarih ve Saat",
        title_en: "Date & Time",
        keywords: "tarih saat date time saat dilimi timezone clock",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:regionlanguage",
        title_tr: "Dil ve Bölge (Klavye Dili)",
        title_en: "Language & Region (Keyboard Language)",
        keywords: "dil bolge language region turkce english klavye keyboard layout",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:typing",
        title_tr: "Yazma ve Klavye",
        title_en: "Typing & Keyboard",
        keywords: "yazma klavye typing keyboard otomatik duzeltme",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:gaming-gamemode",
        title_tr: "Oyun Modu",
        title_en: "Game Mode",
        keywords: "oyun modu game mode gaming fps performans",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:gaming-gamedvr",
        title_tr: "Oyun Yakalamaları (Xbox Game Bar)",
        title_en: "Gaming Captures (Xbox Game Bar)",
        keywords: "oyun yakalama game bar xbox dvr kayit",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:easeofaccess-display",
        title_tr: "Erişilebilirlik (Metin Boyutu, Görsel Efektler)",
        title_en: "Accessibility (Text Size, Visual Effects)",
        keywords: "erisilebilirlik accessibility metin boyutu text size kontrast contrast",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:windowsdefender",
        title_tr: "Windows Güvenliği (Defender, Güvenlik Duvarı)",
        title_en: "Windows Security (Defender, Firewall)",
        keywords: "guvenlik security defender antivirus virus firewall guvenlik duvari",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:privacy",
        title_tr: "Gizlilik ve Güvenlik",
        title_en: "Privacy & Security",
        keywords: "gizlilik privacy izinler permissions",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:privacy-microphone",
        title_tr: "Mikrofon Gizlilik İzinleri",
        title_en: "Microphone Privacy Permissions",
        keywords: "mikrofon microphone gizlilik privacy izin",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:privacy-webcam",
        title_tr: "Kamera Gizlilik İzinleri",
        title_en: "Camera Privacy Permissions",
        keywords: "kamera camera webcam gizlilik privacy izin",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:developers",
        title_tr: "Geliştiriciler İçin (Geliştirici Modu, Terminal)",
        title_en: "For Developers (Developer Mode, Terminal)",
        keywords: "gelistirici developer mode sudo terminal powershell",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:windowsupdate",
        title_tr: "Windows Update (Güncelleştirmeler)",
        title_en: "Windows Update",
        keywords: "windows update guncelleme guncellestirme suruculer drivers",
    },
    SettingsCatalogEntry {
        uri: "ms-settings:windowsupdate-history",
        title_tr: "Güncelleştirme Geçmişi",
        title_en: "Update History",
        keywords: "guncellestirme gecmisi update history kb",
    },
];

fn fold_settings_text(input: &str) -> String {
    let base = fold_search_text(input);
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        out.push(match ch {
            'ç' => 'c',
            'ğ' => 'g',
            'ı' => 'i',
            'ö' => 'o',
            'ş' => 's',
            'ü' => 'u',
            other => other,
        });
    }
    out
}

/// Searches the built-in bilingual Windows 11 Settings catalog and returns ranked [`SearchHit`]
/// items whose `path` is the `ms-settings:*` URI.
#[must_use]
pub fn search_windows_settings(query: &str, locale: Locale) -> Vec<SearchHit> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let folded_query = fold_settings_text(trimmed);
    if folded_query.is_empty() {
        return Vec::new();
    }
    let query_tokens: Vec<&str> = folded_query.split_whitespace().collect();

    let mut hits = Vec::new();
    for entry in WINDOWS_SETTINGS_CATALOG {
        let primary_title = match locale {
            Locale::Tr => entry.title_tr,
            Locale::En => entry.title_en,
        };
        let folded_tr = fold_settings_text(entry.title_tr);
        let folded_en = fold_settings_text(entry.title_en);
        let folded_uri = entry.uri.to_ascii_lowercase();
        let combined = format!("{folded_tr} {folded_en} {} {folded_uri}", entry.keywords);

        let all_match = query_tokens.iter().all(|tok| combined.contains(tok));
        if !all_match {
            continue;
        }

        let q = folded_query.as_str();
        let score: u32 = if folded_tr == q || folded_en == q || folded_uri == q {
            10_500
        } else if folded_tr.starts_with(q) || folded_en.starts_with(q) {
            9_500
        } else if folded_tr
            .split_whitespace()
            .chain(folded_en.split_whitespace())
            .any(|word| word.starts_with(q))
        {
            8_500
        } else {
            7_200
        };

        hits.push(SearchHit {
            path: PathBuf::from(entry.uri),
            name: CompactString::from(primary_title),
            size: 0,
            modified_ns: 0,
            flags: EntryFlags::EMPTY,
            score,
        });
    }

    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    hits.truncate(12);
    hits
}

/// Checks if `raw_input` typed in the top address bar is a built-in command (`cmd`, `powershell`,
/// `pwsh`, `wt`, `wsl`, `bash`, `code`, `rscode`, `calc`, `notepad`, `regedit`, `control`,
/// `taskmgr`, `*.msc`, `*.cpl`, `ms-settings:*`) or a user-defined [`AddressBarCommand`], and if
/// so launches it in `active_dir` and returns `true`.
///
/// Returns `false` for filesystem paths, UNC paths, remote URIs, and existing relative folders so
/// normal navigation is never hijacked.
pub fn try_execute_address_bar_command(
    raw_input: &str,
    active_dir: Option<&Path>,
    custom_commands: &[AddressBarCommand],
    owner_hwnd: Option<isize>,
) -> bool {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Direct `ms-settings:*` URI launch.
    if trimmed
        .to_ascii_lowercase()
        .starts_with(WINDOWS_SETTINGS_URI_PREFIX)
    {
        open_shell_target_async(trimmed.to_owned(), owner_hwnd);
        return true;
    }

    // Never intercept filesystem paths, drive paths, UNC paths, shell namespaces, or remote URLs.
    if looks_like_navigation_path(trimmed, active_dir) {
        return false;
    }

    let work_dir = resolve_working_dir(active_dir);
    let (trigger, rest_args) = split_trigger_and_args(trimmed);
    let trigger_lower = trigger.to_ascii_lowercase();

    // 1. User-configured custom address bar commands take precedence.
    if let Some(custom) = custom_commands
        .iter()
        .find(|c| c.enabled && c.trigger.trim().eq_ignore_ascii_case(trigger))
    {
        return launch_custom_address_command(custom, rest_args, &work_dir);
    }

    // 2. Built-in Windows Explorer address bar commands.
    launch_builtin_address_command(&trigger_lower, rest_args, &work_dir, owner_hwnd)
}

fn looks_like_navigation_path(trimmed: &str, active_dir: Option<&Path>) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.starts_with(r"\\")
        || trimmed.starts_with("::")
        || lower.starts_with("shell:")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
        || lower.starts_with("sftp://")
        || lower.starts_with("ssh://")
        || trimmed.contains('\\')
        || trimmed.contains('/')
    {
        return true;
    }
    // Drive letters like `C:` or `D:`.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    // If a child folder or file with this exact name exists in the active directory, prefer navigation.
    if let Some(dir) = active_dir
        && dir.join(trimmed).exists()
    {
        return true;
    }
    false
}

fn resolve_working_dir(active_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = active_dir
        && dir.is_dir()
    {
        return dir.to_path_buf();
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let p = PathBuf::from(home);
        if p.is_dir() {
            return p;
        }
    }
    PathBuf::from(r"C:\")
}

fn split_trigger_and_args(input: &str) -> (&str, &str) {
    match input.find(char::is_whitespace) {
        Some(idx) => (&input[..idx], input[idx..].trim()),
        None => (input, ""),
    }
}

fn split_args_quoted(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn is_console_binary(cmd: &str) -> bool {
    let stem = Path::new(cmd)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd)
        .to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "cmd"
            | "powershell"
            | "pwsh"
            | "wsl"
            | "bash"
            | "sh"
            | "python"
            | "python3"
            | "node"
            | "cargo"
            | "git"
            | "ssh"
            | "nvim"
            | "vim"
            | "lazygit"
            | "yazi"
            | "htop"
            | "btop"
    )
}

fn launch_custom_address_command(
    custom: &AddressBarCommand,
    rest_args: &str,
    work_dir: &Path,
) -> bool {
    let exe = custom.command.trim();
    if exe.is_empty() {
        return false;
    }
    let dir_str = work_dir.to_string_lossy();
    let has_args_placeholder = custom.args.contains("{args}");
    let expanded = custom
        .args
        .replace("{dir}", dir_str.as_ref())
        .replace("{path}", dir_str.as_ref())
        .replace("{args}", rest_args);

    let mut arg_list = split_args_quoted(&expanded);
    if !has_args_placeholder && !rest_args.is_empty() {
        arg_list.extend(split_args_quoted(rest_args));
    }

    let mut cmd = Command::new(exe);
    cmd.args(&arg_list).current_dir(work_dir);
    if is_console_binary(exe) {
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    } else if exe.to_ascii_lowercase().ends_with(".cmd")
        || exe.to_ascii_lowercase().ends_with(".bat")
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    if cmd.spawn().is_ok() {
        return true;
    }

    // Fallback via `cmd.exe /C start ""` for PATH `.cmd` shims or App Execution Aliases.
    let mut fallback = Command::new("cmd.exe");
    fallback
        .arg("/C")
        .arg("start")
        .arg("")
        .arg(exe)
        .args(&arg_list)
        .current_dir(work_dir)
        .creation_flags(CREATE_NO_WINDOW);
    fallback.spawn().is_ok()
}

fn format_wt_dir_arg(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        format!("{trimmed}\\.")
    } else {
        trimmed.to_owned()
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Flat dispatch table for built-in Windows Explorer address bar commands (cmd, powershell, pwsh, wt, wsl, bash, editors, system tools)"
)]
fn launch_builtin_address_command(
    trigger_lower: &str,
    rest_args: &str,
    work_dir: &Path,
    owner_hwnd: Option<isize>,
) -> bool {
    match trigger_lower {
        "cmd" | "cmd.exe" => {
            let mut cmd = Command::new("cmd.exe");
            cmd.arg("/K");
            if !rest_args.is_empty() {
                cmd.arg(rest_args);
            }
            let _ = cmd
                .current_dir(work_dir)
                .creation_flags(CREATE_NEW_CONSOLE)
                .spawn();
            true
        }
        "powershell" | "powershell.exe" | "ps" => {
            let mut cmd = Command::new("powershell.exe");
            cmd.arg("-NoExit");
            if !rest_args.is_empty() {
                cmd.arg("-Command").arg(rest_args);
            }
            let _ = cmd
                .current_dir(work_dir)
                .creation_flags(CREATE_NEW_CONSOLE)
                .spawn();
            true
        }
        "pwsh" | "pwsh.exe" => {
            let mut cmd = Command::new("pwsh.exe");
            cmd.arg("-NoExit");
            if !rest_args.is_empty() {
                cmd.arg("-Command").arg(rest_args);
            }
            if cmd
                .current_dir(work_dir)
                .creation_flags(CREATE_NEW_CONSOLE)
                .spawn()
                .is_err()
            {
                let mut fallback = Command::new("powershell.exe");
                fallback.arg("-NoExit");
                if !rest_args.is_empty() {
                    fallback.arg("-Command").arg(rest_args);
                }
                let _ = fallback
                    .current_dir(work_dir)
                    .creation_flags(CREATE_NEW_CONSOLE)
                    .spawn();
            }
            true
        }
        "wt" | "wt.exe" => {
            let mut cmd = Command::new("wt.exe");
            cmd.arg("-d").arg(format_wt_dir_arg(work_dir));
            if !rest_args.is_empty() {
                cmd.args(split_args_quoted(rest_args));
            }
            let _ = cmd.current_dir(work_dir).spawn();
            true
        }
        "wsl" | "wsl.exe" => {
            let mut cmd = Command::new("wsl.exe");
            if !rest_args.is_empty() {
                cmd.args(split_args_quoted(rest_args));
            }
            let _ = cmd
                .current_dir(work_dir)
                .creation_flags(CREATE_NEW_CONSOLE)
                .spawn();
            true
        }
        "bash" | "git-bash" | "gitbash" => {
            let git_bash = Path::new(r"C:\Program Files\Git\git-bash.exe");
            if git_bash.is_file() {
                let cd_arg = format!("--cd={}", work_dir.display());
                let _ = Command::new(git_bash)
                    .arg(cd_arg)
                    .current_dir(work_dir)
                    .spawn();
            } else {
                let _ = Command::new("bash.exe")
                    .current_dir(work_dir)
                    .creation_flags(CREATE_NEW_CONSOLE)
                    .spawn();
            }
            true
        }
        "code" | "code.cmd" | "rscode" | "cursor" | "windsurf" => {
            let target = if rest_args.is_empty() {
                vec![".".to_owned()]
            } else {
                split_args_quoted(rest_args)
            };
            let direct = Command::new(trigger_lower)
                .args(&target)
                .current_dir(work_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            if direct.is_err() {
                let _ = Command::new("cmd.exe")
                    .arg("/C")
                    .arg(trigger_lower)
                    .args(&target)
                    .current_dir(work_dir)
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
            true
        }
        "notepad" | "notepad.exe" | "calc" | "calc.exe" | "mspaint" | "mspaint.exe" | "regedit"
        | "regedit.exe" | "taskmgr" | "taskmgr.exe" | "control" | "control.exe" | "msconfig"
        | "msinfo32" | "dxdiag" | "snippingtool" | "charmap" | "cleanmgr" | "mstsc" | "winver" => {
            if rest_args.is_empty() {
                open_shell_target_async(trigger_lower.to_owned(), owner_hwnd);
            } else {
                let _ = Command::new(trigger_lower)
                    .args(split_args_quoted(rest_args))
                    .current_dir(work_dir)
                    .spawn();
            }
            true
        }
        other
            if Path::new(other).extension().is_some_and(|e| {
                e.eq_ignore_ascii_case("msc") || e.eq_ignore_ascii_case("cpl")
            }) =>
        {
            open_shell_target_async(other.to_owned(), owner_hwnd);
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_windows_settings_in_turkish_and_english() {
        let tr_hits = search_windows_settings("ekran", Locale::Tr);
        assert!(
            tr_hits
                .iter()
                .any(|h| h.path.to_str() == Some("ms-settings:display")),
            "expected ms-settings:display for Turkish query 'ekran', got {tr_hits:?}"
        );

        let en_hits = search_windows_settings("bluetooth", Locale::En);
        assert!(
            en_hits
                .iter()
                .any(|h| h.path.to_str() == Some("ms-settings:bluetooth"))
        );

        let update_hits = search_windows_settings("güncelleme", Locale::Tr);
        assert!(
            update_hits
                .iter()
                .any(|h| h.path.to_str() == Some("ms-settings:windowsupdate"))
        );

        assert!(is_windows_settings_uri(Path::new("ms-settings:display")));
        assert!(!is_windows_settings_uri(Path::new(
            r"C:\Windows\notepad.exe"
        )));
    }

    #[test]
    fn never_hijacks_filesystem_or_remote_paths() {
        assert!(looks_like_navigation_path(r"C:\Windows", None));
        assert!(looks_like_navigation_path(r"\\server\share", None));
        assert!(looks_like_navigation_path("ftp://test.rebex.net", None));
        assert!(looks_like_navigation_path("shell:RecycleBinFolder", None));
        assert!(!looks_like_navigation_path("cmd", None));
        assert!(!looks_like_navigation_path("powershell", None));
        assert!(!looks_like_navigation_path("devmgmt.msc", None));
    }
}
