//! System path, atomic project/app unit, and secret-file guards.

use std::path::{Component, Path};

use explorer_fs::FileEntry;

/// Category of an atomic directory unit whose internal files must not be split or rearranged.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum AtomicUnitKind {
    /// Git repository (`.git`).
    GitRepo,
    /// Rust crate or Cargo workspace (`Cargo.toml`).
    RustCrate,
    /// Node.js project (`package.json`).
    NodeProject,
    /// Python project (`pyproject.toml`, `setup.py`, or `requirements.txt` with `.venv`).
    PythonProject,
    /// Go module (`go.mod`).
    GoModule,
    /// .NET solution or project (`*.sln`, `*.csproj`, `*.fsproj`, `*.vbproj`).
    DotNetSolution,
    /// Obsidian knowledge vault (`.obsidian`).
    ObsidianVault,
    /// Installed application or game directory (`*.exe` alongside `*.dll` or `unins000.exe`).
    InstalledApp,
}

const ROOT_FORBIDDEN_DIRS: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "system volume information",
    "$recycle.bin",
    "recovery",
    "perflogs",
    "boot",
    "efi",
    "msocache",
];

const ANYWHERE_FORBIDDEN_DIRS: &[&str] = &["appdata", "$recycle.bin", "system volume information"];

const SECRET_EXTENSIONS: &[&str] = &[
    "pem", "key", "p12", "pfx", "jks", "keystore", "kdbx", "kdb", "ppk", "asc", "gpg", "pgp",
    "ovpn", "rdp", "env",
];

const SECRET_EXACT_NAMES: &[&str] = &[
    ".env",
    "authorized_keys",
    "known_hosts",
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    "htpasswd",
    ".htpasswd",
    "master.key",
    "credentials.json",
    "service-account.json",
    "secrets.yaml",
    "secrets.yml",
    "secrets.json",
    "login data",
    "cookies",
    "key4.db",
    "logins.json",
];

const SECRET_PREFIXES: &[&str] = &[".env", "id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"];

const SECRET_KEYWORDS: &[&str] = &[
    "sifre",
    "parola",
    "password",
    "passwd",
    "token",
    "secret",
    "apikey",
    "api_key",
    "api-key",
    "private_key",
    "private-key",
    "recovery_key",
    "seed_phrase",
    "mnemonic",
];

/// Returns `true` if `path` points to or inside a forbidden OS/system directory.
#[must_use]
pub fn is_forbidden_system_path(path: &Path) -> bool {
    let mut normal_index = 0usize;
    for component in path.components() {
        if let Component::Normal(segment) = component {
            let lower = segment.to_string_lossy().to_ascii_lowercase();
            if normal_index == 0 && ROOT_FORBIDDEN_DIRS.contains(&lower.as_str()) {
                return true;
            }
            if ANYWHERE_FORBIDDEN_DIRS.contains(&lower.as_str()) {
                return true;
            }
            normal_index += 1;
        }
    }
    false
}

/// Detects whether a directory's immediate entries mark it as an atomic unit.
#[must_use]
pub fn detect_atomic_unit(entries: &[FileEntry]) -> Option<AtomicUnitKind> {
    let mut has_git = false;
    let mut has_obsidian = false;
    let mut has_cargo = false;
    let mut has_package_json = false;
    let mut has_node_modules = false;
    let mut has_go_mod = false;
    let mut has_python_marker = false;
    let mut has_venv = false;
    let mut has_dotnet = false;
    let mut has_exe = false;
    let mut has_dll = false;
    let mut has_unins = false;

    for entry in entries {
        let name = entry.name_fold.as_str();
        let is_dir = entry.flags.is_dir();

        if is_dir {
            match name {
                ".git" => has_git = true,
                ".obsidian" => has_obsidian = true,
                "node_modules" => has_node_modules = true,
                ".venv" | "venv" => has_venv = true,
                _ => {}
            }
            continue;
        }

        match name {
            "cargo.toml" => has_cargo = true,
            "package.json" => has_package_json = true,
            "go.mod" => has_go_mod = true,
            "pyproject.toml" | "setup.py" => has_python_marker = true,
            "unins000.exe" => has_unins = true,
            _ => {}
        }

        if let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) {
            if ext.eq_ignore_ascii_case("sln")
                || ext.eq_ignore_ascii_case("csproj")
                || ext.eq_ignore_ascii_case("fsproj")
                || ext.eq_ignore_ascii_case("vbproj")
            {
                has_dotnet = true;
            } else if ext.eq_ignore_ascii_case("exe") {
                has_exe = true;
            } else if ext.eq_ignore_ascii_case("dll") {
                has_dll = true;
            }
        }
    }

    if has_git {
        Some(AtomicUnitKind::GitRepo)
    } else if has_obsidian {
        Some(AtomicUnitKind::ObsidianVault)
    } else if has_cargo {
        Some(AtomicUnitKind::RustCrate)
    } else if has_package_json || has_node_modules {
        Some(AtomicUnitKind::NodeProject)
    } else if has_go_mod {
        Some(AtomicUnitKind::GoModule)
    } else if has_python_marker || has_venv {
        Some(AtomicUnitKind::PythonProject)
    } else if has_dotnet {
        Some(AtomicUnitKind::DotNetSolution)
    } else if has_unins || (has_exe && has_dll) {
        Some(AtomicUnitKind::InstalledApp)
    } else {
        None
    }
}

/// Returns `true` if `path` looks like a secret, key, credential, browser profile, or password file.
#[must_use]
pub fn is_secret_file(path: &Path) -> bool {
    if is_browser_profile_path(path) {
        return true;
    }

    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };

    let lower = fold_turkish_lower(file_name);

    if SECRET_EXACT_NAMES.contains(&lower.as_str())
        || SECRET_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }

    if let Some((_, ext)) = lower.rsplit_once('.')
        && SECRET_EXTENSIONS.contains(&ext)
    {
        return true;
    }

    let stem = lower.rsplit_once('.').map_or(lower.as_str(), |(s, _)| s);
    SECRET_KEYWORDS.iter().any(|kw| stem.contains(kw))
}

fn is_browser_profile_path(path: &Path) -> bool {
    let mut prev_user_data = false;
    let mut prev_firefox = false;
    for component in path.components() {
        if let Component::Normal(seg) = component {
            let lower = seg.to_string_lossy().to_ascii_lowercase();
            if prev_user_data && (lower == "default" || lower.starts_with("profile")) {
                return true;
            }
            if prev_firefox && lower == "profiles" {
                return true;
            }
            prev_user_data = lower == "user data";
            prev_firefox = lower == "firefox" || lower == "mozilla";
        }
    }
    false
}

fn fold_turkish_lower(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'Ş' | 'ş' => out.push('s'),
            'Ğ' | 'ğ' => out.push('g'),
            'İ' | 'I' | 'ı' => out.push('i'),
            'Ö' | 'ö' => out.push('o'),
            'Ü' | 'ü' => out.push('u'),
            'Ç' | 'ç' => out.push('c'),
            c if c.is_ascii() => out.push(c.to_ascii_lowercase()),
            c => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use compact_str::CompactString;
    use explorer_fs::{EntryFlags, ExtId};

    use super::*;

    fn make_entry(name: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            name: CompactString::from(name),
            name_fold: CompactString::from(name.to_lowercase()),
            ext_id: ExtId::NONE,
            size: 0,
            modified_ns: 0,
            created_ns: 0,
            flags: if is_dir {
                EntryFlags::DIR
            } else {
                EntryFlags::EMPTY
            },
        }
    }

    #[test]
    fn blocks_windows_program_files_appdata_and_recycle_bin() {
        assert!(is_forbidden_system_path(Path::new(r"C:\Windows")));
        assert!(is_forbidden_system_path(Path::new(r"C:\Windows\System32")));
        assert!(is_forbidden_system_path(Path::new(r"C:\Program Files")));
        assert!(is_forbidden_system_path(Path::new(
            r"C:\Program Files (x86)\Steam"
        )));
        assert!(is_forbidden_system_path(Path::new(
            r"C:\Users\Mustafa\AppData\Roaming"
        )));
        assert!(is_forbidden_system_path(Path::new(r"D:\$Recycle.Bin")));
        assert!(is_forbidden_system_path(Path::new(
            r"C:\System Volume Information"
        )));
        assert!(is_forbidden_system_path(Path::new(r"C:\ProgramData")));
        assert!(!is_forbidden_system_path(Path::new(
            r"C:\Users\Mustafa\Documents\Faturalar"
        )));
    }

    #[test]
    fn detects_git_cargo_node_and_obsidian_atomic_units() {
        assert_eq!(
            detect_atomic_unit(&[make_entry(".git", true), make_entry("README.md", false)]),
            Some(AtomicUnitKind::GitRepo)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry("Cargo.toml", false), make_entry("src", true)]),
            Some(AtomicUnitKind::RustCrate)
        );
        assert_eq!(
            detect_atomic_unit(&[
                make_entry("package.json", false),
                make_entry("node_modules", true)
            ]),
            Some(AtomicUnitKind::NodeProject)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry(".obsidian", true), make_entry("Notes.md", false)]),
            Some(AtomicUnitKind::ObsidianVault)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry("go.mod", false)]),
            Some(AtomicUnitKind::GoModule)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry("pyproject.toml", false)]),
            Some(AtomicUnitKind::PythonProject)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry("App.sln", false)]),
            Some(AtomicUnitKind::DotNetSolution)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry("game.exe", false), make_entry("core.dll", false)]),
            Some(AtomicUnitKind::InstalledApp)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry("node_modules", true)]),
            Some(AtomicUnitKind::NodeProject)
        );
        assert_eq!(
            detect_atomic_unit(&[make_entry(".venv", true)]),
            Some(AtomicUnitKind::PythonProject)
        );
        assert_eq!(
            detect_atomic_unit(&[
                make_entry("photo.jpg", false),
                make_entry("invoice.pdf", false)
            ]),
            None
        );
    }

    #[test]
    fn flags_env_pem_key_id_rsa_kdbx_and_turkish_sifre_as_secret() {
        assert!(is_secret_file(Path::new(".env")));
        assert!(is_secret_file(Path::new(".env.production")));
        assert!(is_secret_file(Path::new(".envrc")));
        assert!(is_secret_file(Path::new("server.pem")));
        assert!(is_secret_file(Path::new("private.key")));
        assert!(is_secret_file(Path::new("id_rsa")));
        assert!(is_secret_file(Path::new("id_rsa_work")));
        assert!(is_secret_file(Path::new("id_ed25519")));
        assert!(is_secret_file(Path::new("id_ed25519.bak")));
        assert!(is_secret_file(Path::new("vault.kdbx")));
        assert!(is_secret_file(Path::new("banka_sifre.txt")));
        assert!(is_secret_file(Path::new("şifreler.docx")));
        assert!(is_secret_file(Path::new("parola_yedek.txt")));
        assert!(is_secret_file(Path::new("my_token.txt")));
        assert!(is_secret_file(Path::new("Login Data")));
        assert!(is_secret_file(Path::new("Cookies")));
        assert!(is_secret_file(Path::new("key4.db")));
        assert!(is_secret_file(Path::new("logins.json")));
        assert!(is_secret_file(Path::new(
            r"D:\Backup\Chrome\User Data\Default\Preferences"
        )));
        assert!(is_secret_file(Path::new(
            r"D:\Backup\Firefox\Profiles\abc.default-release\prefs.js"
        )));
        assert!(!is_secret_file(Path::new("2026_Mart_Kira_Faturasi.pdf")));
    }
}
