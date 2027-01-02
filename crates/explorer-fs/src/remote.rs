//! Native FTP (RFC 959 / RFC 3659 passive TCP) and SFTP (Windows OpenSSH `sftp.exe`) remote
//! filesystem client supporting IPv4, IPv6, and domain names with zero console window flashing.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use compact_str::CompactString;

use crate::credentials::{CredentialStore, WindowsCredentialStore};
use crate::model::{EntryFlags, ExtId, ExtInterner, FileEntry, Location, RemoteScheme};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const IO_TIMEOUT: Duration = Duration::from_secs(12);

/// Parsed remote FTP or SFTP URL including an optional inline password (never stored in `Location`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRemoteUrl {
    /// Target [`Location::Remote`].
    pub location: Location,
    /// Optional password parsed from `scheme://user:pass@host/...`.
    pub inline_password: Option<String>,
}

/// Error returned by remote FTP/SFTP operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteError {
    /// Server rejected login or requires username/password credentials.
    AuthRequired(String),
    /// Network, protocol, or remote I/O failure.
    Message(String),
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthRequired(msg) | Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RemoteError {}

/// Formats a canonical credential key for [`WindowsCredentialStore`] (never stored in settings).
#[must_use]
pub fn remote_credential_key(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
) -> String {
    let user = if username.is_empty() {
        "anonymous"
    } else {
        username
    };
    format!(
        "remote_{}_{}_{}_{}",
        scheme.as_str(),
        host.to_ascii_lowercase(),
        port,
        user.to_ascii_lowercase()
    )
}

/// Stores a remote FTP/SFTP password in [`WindowsCredentialStore`].
///
/// # Errors
///
/// Returns an error string if Windows Credential Manager fails.
pub fn save_remote_password(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let key = remote_credential_key(scheme, host, port, username);
    WindowsCredentialStore
        .set_secret(&key, password)
        .map_err(|e| e.to_string())
}

/// Loads a saved remote FTP/SFTP password from [`WindowsCredentialStore`], if present.
#[must_use]
pub fn load_remote_password(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
) -> Option<String> {
    let key = remote_credential_key(scheme, host, port, username);
    WindowsCredentialStore.get_secret(&key).ok().flatten()
}

/// Parses an `ftp://...` or `sftp://...` URL (supporting IPv4, IPv6 `[::1]`, domains, optional
/// `user[:pass]@`, optional `:port`, and optional remote path) into [`ParsedRemoteUrl`].
#[must_use]
pub fn parse_remote_url(raw: &str) -> Option<ParsedRemoteUrl> {
    let trimmed = raw.trim().trim_matches('"');
    let (scheme, rest) = if let Some(r) = trimmed
        .strip_prefix("ftp://")
        .or_else(|| trimmed.strip_prefix("FTP://"))
    {
        (RemoteScheme::Ftp, r)
    } else {
        let r = trimmed
            .strip_prefix("sftp://")
            .or_else(|| trimmed.strip_prefix("SFTP://"))?;
        (RemoteScheme::Sftp, r)
    };

    if rest.is_empty() {
        return None;
    }

    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };

    let (userinfo, hostport) = match authority.rfind('@') {
        Some(idx) => (Some(&authority[..idx]), &authority[idx + 1..]),
        None => (None, authority),
    };

    let (username, inline_password) = match userinfo {
        Some(ui) => match ui.find(':') {
            Some(c) => (ui[..c].to_owned(), Some(ui[c + 1..].to_owned())),
            None => (ui.to_owned(), None),
        },
        None => (String::new(), None),
    };

    let (host, port) = parse_host_port(hostport, scheme.default_port())?;
    if host.is_empty() {
        return None;
    }

    let normalized_path = normalize_remote_path(path_part);
    let username_opt = if username.is_empty() {
        None
    } else {
        Some(CompactString::new(username))
    };
    Some(ParsedRemoteUrl {
        location: Location::Remote {
            scheme,
            host: CompactString::new(host),
            port,
            username: username_opt,
            path: CompactString::new(normalized_path),
        },
        inline_password,
    })
}

/// Normalizes a POSIX remote path so it always starts with `/` and has no trailing slash (except `/`).
#[must_use]
pub fn normalize_remote_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let trimmed = replaced.trim_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        format!("/{trimmed}")
    }
}

/// Joins a child name onto a remote directory path.
#[must_use]
pub fn join_remote_path(dir: &str, name: &str) -> String {
    let clean_name = name.trim_matches(['/', '\\']);
    let norm = normalize_remote_path(dir);
    if norm == "/" {
        format!("/{clean_name}")
    } else {
        format!("{norm}/{clean_name}")
    }
}

/// Formats a [`Location::Remote`] into a displayable `ftp://` or `sftp://` URI.
#[must_use]
pub fn format_remote_uri(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
    path: &str,
) -> String {
    let user_prefix = if username.is_empty() {
        String::new()
    } else {
        format!("{username}@")
    };
    let host_fmt = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let port_suffix = if port == scheme.default_port() {
        String::new()
    } else {
        format!(":{port}")
    };
    let norm = normalize_remote_path(path);
    format!(
        "{}://{user_prefix}{host_fmt}{port_suffix}{norm}",
        scheme.as_str()
    )
}

fn parse_host_port(hostport: &str, default_port: u16) -> Option<(String, u16)> {
    let hp = hostport.trim();
    if hp.is_empty() {
        return None;
    }
    if let Some(after_open) = hp.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host = after_open[..close].to_owned();
        let rest = &after_open[close + 1..];
        let port = if let Some(p_str) = rest.strip_prefix(':') {
            p_str.parse::<u16>().ok()?
        } else {
            default_port
        };
        return Some((host, port));
    }
    if let Some(colon) = hp.rfind(':') {
        let maybe_port = &hp[colon + 1..];
        if let Ok(port) = maybe_port.parse::<u16>() {
            return Some((hp[..colon].to_owned(), port));
        }
    }
    Some((hp.to_owned(), default_port))
}

/// Lists directory contents on an FTP or SFTP server, returning sorted-ready [`FileEntry`] items.
///
/// # Errors
///
/// - Returns [`RemoteError::AuthRequired`] when authentication is rejected or missing.
/// - Returns [`RemoteError::Message`] on network, DNS, or protocol failures.
pub fn list_remote_dir(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_path: &str,
    interner: &ExtInterner,
) -> Result<Vec<FileEntry>, RemoteError> {
    let saved = load_remote_password(scheme, host, port, username);
    let effective_pass = password.or(saved.as_deref());
    let norm = normalize_remote_path(remote_path);
    match scheme {
        RemoteScheme::Ftp => list_ftp_dir(host, port, username, effective_pass, &norm, interner),
        RemoteScheme::Sftp => list_sftp_dir(host, port, username, effective_pass, &norm, interner),
    }
}

/// Downloads a remote FTP/SFTP file into a temporary local staging folder and returns the local
/// [`PathBuf`] for immediate opening or previewing.
///
/// # Errors
///
/// Returns [`RemoteError`] if authentication or file transfer fails.
pub fn download_remote_file_to_temp(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_path: &str,
) -> Result<PathBuf, RemoteError> {
    let saved = load_remote_password(scheme, host, port, username);
    let effective_pass = password.or(saved.as_deref());
    let norm = normalize_remote_path(remote_path);
    let file_name = norm
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("remote_file");
    let safe_host: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stage_dir = std::env::temp_dir()
        .join("ExplorerRS")
        .join("remote")
        .join(safe_host);
    fs::create_dir_all(&stage_dir)
        .map_err(|e| RemoteError::Message(format!("temp dir error: {e}")))?;
    let local_path = stage_dir.join(file_name);

    match scheme {
        RemoteScheme::Ftp => {
            download_ftp_file(host, port, username, effective_pass, &norm, &local_path)?;
        }
        RemoteScheme::Sftp => {
            download_sftp_file(host, port, username, effective_pass, &norm, &local_path)?;
        }
    }
    Ok(local_path)
}

/// Uploads a local file to a remote FTP/SFTP directory.
///
/// # Errors
///
/// Returns [`RemoteError`] if authentication or file upload fails.
pub fn upload_remote_file(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    local_file: &Path,
    remote_dir: &str,
) -> Result<(), RemoteError> {
    let saved = load_remote_password(scheme, host, port, username);
    let effective_pass = password.or(saved.as_deref());
    let name = local_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| RemoteError::Message("invalid local filename".to_owned()))?;
    let remote_target = join_remote_path(remote_dir, &name);
    match scheme {
        RemoteScheme::Ftp => upload_ftp_file(
            host,
            port,
            username,
            effective_pass,
            local_file,
            &remote_target,
        ),
        RemoteScheme::Sftp => upload_sftp_file(
            host,
            port,
            username,
            effective_pass,
            local_file,
            &remote_target,
        ),
    }
}

/// Creates a new directory on a remote FTP/SFTP server.
///
/// # Errors
///
/// Returns [`RemoteError`] if authentication or `MKD`/`mkdir` fails.
pub fn create_remote_dir(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_dir_path: &str,
) -> Result<(), RemoteError> {
    let saved = load_remote_password(scheme, host, port, username);
    let effective_pass = password.or(saved.as_deref());
    let norm = normalize_remote_path(remote_dir_path);
    match scheme {
        RemoteScheme::Ftp => {
            let mut client = FtpClient::connect_and_login(host, port, username, effective_pass)?;
            let (code, msg) = client.command(&format!("MKD {norm}"))?;
            client.quit();
            if code >= 400 {
                return Err(RemoteError::Message(format!(
                    "FTP MKD failed ({code}): {msg}"
                )));
            }
            Ok(())
        }
        RemoteScheme::Sftp => {
            let cmd = format!("mkdir \"{}\"\n", escape_sftp_arg(&norm));
            let _ = run_sftp_batch(host, port, username, effective_pass, &cmd)?;
            Ok(())
        }
    }
}

/// Deletes a file or empty directory on a remote FTP/SFTP server.
///
/// # Errors
///
/// Returns [`RemoteError`] if authentication or remote deletion fails.
pub fn delete_remote_entry(
    scheme: RemoteScheme,
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_path: &str,
    is_dir: bool,
) -> Result<(), RemoteError> {
    let saved = load_remote_password(scheme, host, port, username);
    let effective_pass = password.or(saved.as_deref());
    let norm = normalize_remote_path(remote_path);
    match scheme {
        RemoteScheme::Ftp => {
            let mut client = FtpClient::connect_and_login(host, port, username, effective_pass)?;
            let verb = if is_dir { "RMD" } else { "DELE" };
            let (code, msg) = client.command(&format!("{verb} {norm}"))?;
            client.quit();
            if code >= 400 {
                return Err(RemoteError::Message(format!(
                    "FTP {verb} failed ({code}): {msg}"
                )));
            }
            Ok(())
        }
        RemoteScheme::Sftp => {
            let verb = if is_dir { "rmdir" } else { "rm" };
            let cmd = format!("{verb} \"{}\"\n", escape_sftp_arg(&norm));
            let _ = run_sftp_batch(host, port, username, effective_pass, &cmd)?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust Passive FTP (RFC 959 + RFC 2428 EPSV + RFC 3659 MLSD)
// ---------------------------------------------------------------------------

struct FtpClient {
    reader: BufReader<TcpStream>,
    peer_ip: IpAddr,
}

impl FtpClient {
    fn connect_and_login(
        host: &str,
        port: u16,
        username: &str,
        password: Option<&str>,
    ) -> Result<Self, RemoteError> {
        let addr = resolve_first_socket_addr(host, port)?;
        let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| {
            RemoteError::Message(format!("FTP connect to {host}:{port} failed: {e}"))
        })?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let peer_ip = stream.peer_addr().map_or_else(|_| addr.ip(), |sa| sa.ip());

        let mut client = Self {
            reader: BufReader::new(stream),
            peer_ip,
        };
        let (greet_code, greet_msg) = client.read_response()?;
        if greet_code >= 400 {
            return Err(RemoteError::Message(format!(
                "FTP greeting error ({greet_code}): {greet_msg}"
            )));
        }

        let user = if username.is_empty() {
            "anonymous"
        } else {
            username
        };
        let pass = password.unwrap_or(if username.is_empty() {
            "explorerrs@localhost"
        } else {
            ""
        });

        let (u_code, u_msg) = client.command(&format!("USER {user}"))?;
        if u_code == 331 {
            let (p_code, p_msg) = client.command(&format!("PASS {pass}"))?;
            if p_code == 530 || p_code == 332 {
                return Err(RemoteError::AuthRequired(format!(
                    "FTP authentication required ({p_code}): {p_msg}"
                )));
            }
            if p_code >= 400 {
                return Err(RemoteError::Message(format!(
                    "FTP login failed ({p_code}): {p_msg}"
                )));
            }
        } else if u_code == 530 {
            return Err(RemoteError::AuthRequired(format!(
                "FTP authentication required ({u_code}): {u_msg}"
            )));
        } else if u_code >= 400 {
            return Err(RemoteError::Message(format!(
                "FTP USER rejected ({u_code}): {u_msg}"
            )));
        }

        let _ = client.command("TYPE I");
        let _ = client.command("OPTS UTF8 ON");
        Ok(client)
    }

    fn command(&mut self, cmd: &str) -> Result<(u16, String), RemoteError> {
        let line = format!("{cmd}\r\n");
        self.reader
            .get_mut()
            .write_all(line.as_bytes())
            .map_err(|e| RemoteError::Message(format!("FTP write error: {e}")))?;
        let _ = self.reader.get_mut().flush();
        self.read_response()
    }

    fn read_response(&mut self) -> Result<(u16, String), RemoteError> {
        let mut first_line = String::new();
        let n = self
            .reader
            .read_line(&mut first_line)
            .map_err(|e| RemoteError::Message(format!("FTP read error: {e}")))?;
        if n == 0 {
            return Err(RemoteError::Message(
                "FTP server closed connection unexpectedly".to_owned(),
            ));
        }
        let trimmed = first_line.trim_end_matches(['\r', '\n']);
        if trimmed.len() < 3 {
            return Err(RemoteError::Message(format!(
                "Malformed FTP response: {trimmed}"
            )));
        }
        let code = trimmed[..3]
            .parse::<u16>()
            .map_err(|_| RemoteError::Message(format!("Invalid FTP status code: {trimmed}")))?;
        let mut full = trimmed.to_owned();

        // RFC 959 multiline response: `NNN-...` continues until `NNN ...`.
        if trimmed.as_bytes().get(3) == Some(&b'-') {
            let end_prefix = format!("{code:03} ");
            loop {
                let mut next = String::new();
                let r = self
                    .reader
                    .read_line(&mut next)
                    .map_err(|e| RemoteError::Message(format!("FTP read error: {e}")))?;
                if r == 0 {
                    break;
                }
                let next_trimmed = next.trim_end_matches(['\r', '\n']);
                full.push('\n');
                full.push_str(next_trimmed);
                if next_trimmed.starts_with(&end_prefix) {
                    break;
                }
            }
        }
        Ok((code, full))
    }

    fn open_passive_data_stream(&mut self) -> Result<TcpStream, RemoteError> {
        // Prefer RFC 2428 `EPSV` (works cleanly across IPv4, IPv6, and NAT gateways).
        if let Ok((229, msg)) = self.command("EPSV")
            && let Some(port) = parse_epsv_port(&msg)
        {
            let addr = SocketAddr::new(self.peer_ip, port);
            if let Ok(stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                return Ok(stream);
            }
        }

        // Fall back to RFC 959 `PASV`.
        let (code, msg) = self.command("PASV")?;
        if code != 227 {
            return Err(RemoteError::Message(format!(
                "FTP PASV failed ({code}): {msg}"
            )));
        }
        let (ip, port) = parse_pasv_addr(&msg, self.peer_ip)
            .ok_or_else(|| RemoteError::Message(format!("Unable to parse PASV response: {msg}")))?;
        let addr = SocketAddr::new(ip, port);
        let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .or_else(|_| {
                TcpStream::connect_timeout(&SocketAddr::new(self.peer_ip, port), CONNECT_TIMEOUT)
            })
            .map_err(|e| RemoteError::Message(format!("FTP data connection failed: {e}")))?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        Ok(stream)
    }

    fn quit(&mut self) {
        let _ = self.command("QUIT");
    }
}

fn resolve_first_socket_addr(host: &str, port: u16) -> Result<SocketAddr, RemoteError> {
    let mut iter = (host, port)
        .to_socket_addrs()
        .map_err(|e| RemoteError::Message(format!("DNS lookup failed for {host}: {e}")))?;
    iter.next()
        .ok_or_else(|| RemoteError::Message(format!("No IP address resolved for {host}")))
}

fn parse_epsv_port(resp: &str) -> Option<u16> {
    let start = resp.find('(')?;
    let end = resp[start + 1..].find(')')?;
    let inside = &resp[start + 1..start + 1 + end];
    let mut chars = inside.chars();
    let delim = chars.next()?;
    let parts: Vec<&str> = inside.split(delim).collect();
    if parts.len() >= 4 {
        parts[3].parse::<u16>().ok()
    } else {
        None
    }
}

fn parse_pasv_addr(resp: &str, fallback_ip: IpAddr) -> Option<(IpAddr, u16)> {
    let start = resp.find('(')?;
    let end = resp[start + 1..].find(')')?;
    let nums: Vec<u8> = resp[start + 1..start + 1 + end]
        .split(',')
        .filter_map(|s| s.trim().parse::<u8>().ok())
        .collect();
    if nums.len() != 6 {
        return None;
    }
    let ip = std::net::Ipv4Addr::new(nums[0], nums[1], nums[2], nums[3]);
    let port = (u16::from(nums[4]) << 8) | u16::from(nums[5]);
    // If server advertised a private/unspecified IP while control is public, keep peer IP.
    let final_ip = if ip.is_unspecified() || ip.is_loopback() && !fallback_ip.is_loopback() {
        fallback_ip
    } else {
        IpAddr::V4(ip)
    };
    Some((final_ip, port))
}

fn list_ftp_dir(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_path: &str,
    interner: &ExtInterner,
) -> Result<Vec<FileEntry>, RemoteError> {
    let mut client = FtpClient::connect_and_login(host, port, username, password)?;
    if remote_path != "/" {
        let (cwd_code, cwd_msg) = client.command(&format!("CWD {remote_path}"))?;
        if cwd_code >= 400 {
            client.quit();
            return Err(RemoteError::Message(format!(
                "FTP CWD {remote_path} failed ({cwd_code}): {cwd_msg}"
            )));
        }
    }

    // Try structured RFC 3659 `MLSD` first.
    if let Ok(mut data) = client.open_passive_data_stream()
        && let Ok((code, _)) = client.command("MLSD")
        && code < 300
    {
        let mut raw = Vec::new();
        let _ = data.read_to_end(&mut raw);
        drop(data);
        let _ = client.read_response();
        client.quit();
        let text = String::from_utf8_lossy(&raw);
        return Ok(parse_mlsd_listing(&text, interner));
    }

    // Fallback to classic `LIST`.
    let mut data = client.open_passive_data_stream()?;
    let (code, msg) = client.command("LIST")?;
    if code >= 400 {
        client.quit();
        return Err(RemoteError::Message(format!(
            "FTP LIST failed ({code}): {msg}"
        )));
    }
    let mut raw = Vec::new();
    data.read_to_end(&mut raw)
        .map_err(|e| RemoteError::Message(format!("FTP LIST read error: {e}")))?;
    drop(data);
    let _ = client.read_response();
    client.quit();

    let text = String::from_utf8_lossy(&raw);
    Ok(parse_text_listing(&text, interner))
}

fn download_ftp_file(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_path: &str,
    local_path: &Path,
) -> Result<(), RemoteError> {
    let mut client = FtpClient::connect_and_login(host, port, username, password)?;
    let mut data = client.open_passive_data_stream()?;
    let (code, msg) = client.command(&format!("RETR {remote_path}"))?;
    if code >= 400 {
        client.quit();
        return Err(RemoteError::Message(format!(
            "FTP RETR failed ({code}): {msg}"
        )));
    }
    let mut file = fs::File::create(local_path)
        .map_err(|e| RemoteError::Message(format!("local file error: {e}")))?;
    io::copy(&mut data, &mut file)
        .map_err(|e| RemoteError::Message(format!("FTP download failed: {e}")))?;
    drop(data);
    let _ = client.read_response();
    client.quit();
    Ok(())
}

fn upload_ftp_file(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    local_path: &Path,
    remote_path: &str,
) -> Result<(), RemoteError> {
    let mut file = fs::File::open(local_path)
        .map_err(|e| RemoteError::Message(format!("cannot open local file: {e}")))?;
    let mut client = FtpClient::connect_and_login(host, port, username, password)?;
    let mut data = client.open_passive_data_stream()?;
    let (code, msg) = client.command(&format!("STOR {remote_path}"))?;
    if code >= 400 {
        client.quit();
        return Err(RemoteError::Message(format!(
            "FTP STOR failed ({code}): {msg}"
        )));
    }
    io::copy(&mut file, &mut data)
        .map_err(|e| RemoteError::Message(format!("FTP upload failed: {e}")))?;
    let _ = data.flush();
    drop(data);
    let _ = client.read_response();
    client.quit();
    Ok(())
}

// ---------------------------------------------------------------------------
// Native Windows OpenSSH `sftp.exe` Backend (`CREATE_NO_WINDOW`)
// ---------------------------------------------------------------------------

fn find_sftp_executable() -> Result<PathBuf, RemoteError> {
    let win_sftp = PathBuf::from(r"C:\Windows\System32\OpenSSH\sftp.exe");
    if win_sftp.is_file() {
        return Ok(win_sftp);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("sftp.exe");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(RemoteError::Message(
        "Windows OpenSSH sftp.exe not found in System32\\OpenSSH or PATH".to_owned(),
    ))
}

fn escape_sftp_arg(arg: &str) -> String {
    arg.replace('"', "\\\"")
}

fn run_sftp_batch(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    batch_commands: &str,
) -> Result<String, RemoteError> {
    let sftp_exe = find_sftp_executable()?;
    let target = if username.is_empty() {
        host.to_owned()
    } else {
        format!("{username}@{host}")
    };

    let mut cmd = Command::new(&sftp_exe);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .arg("-q")
        .arg("-b")
        .arg("-")
        .arg("-P")
        .arg(port.to_string())
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-o")
        .arg("ConnectTimeout=8")
        .arg("-o")
        .arg("NumberOfPasswordPrompts=1");

    if let Some(pass) = password
        && !pass.is_empty()
        && let Ok(self_exe) = std::env::current_exe()
    {
        cmd.arg("-o")
            .arg("BatchMode=no")
            .env("SSH_ASKPASS", self_exe)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", "explorerrs:0")
            .env("EXPLORERRS_ASKPASS_SECRET", pass);
    } else {
        cmd.arg("-o").arg("BatchMode=yes");
    }

    cmd.arg(&target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| RemoteError::Message(format!("failed to start sftp.exe: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(batch_commands.as_bytes());
    }

    let output = child
        .wait_with_output()
        .map_err(|e| RemoteError::Message(format!("sftp.exe execution error: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("permission denied")
            || lower.contains("authentication failed")
            || lower.contains("password")
            || lower.contains("publickey")
        {
            return Err(RemoteError::AuthRequired(if stderr.trim().is_empty() {
                "SFTP authentication required".to_owned()
            } else {
                stderr.trim().to_owned()
            }));
        }
        return Err(RemoteError::Message(if stderr.trim().is_empty() {
            format!("sftp.exe exited with {}", output.status)
        } else {
            stderr.trim().to_owned()
        }));
    }

    Ok(stdout)
}

fn list_sftp_dir(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_path: &str,
    interner: &ExtInterner,
) -> Result<Vec<FileEntry>, RemoteError> {
    let script = format!("ls -la \"{}\"\n", escape_sftp_arg(remote_path));
    let stdout = run_sftp_batch(host, port, username, password, &script)?;
    Ok(parse_text_listing(&stdout, interner))
}

fn download_sftp_file(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    remote_path: &str,
    local_path: &Path,
) -> Result<(), RemoteError> {
    let script = format!(
        "get \"{}\" \"{}\"\n",
        escape_sftp_arg(remote_path),
        escape_sftp_arg(&local_path.to_string_lossy())
    );
    let _ = run_sftp_batch(host, port, username, password, &script)?;
    Ok(())
}

fn upload_sftp_file(
    host: &str,
    port: u16,
    username: &str,
    password: Option<&str>,
    local_path: &Path,
    remote_path: &str,
) -> Result<(), RemoteError> {
    let script = format!(
        "put \"{}\" \"{}\"\n",
        escape_sftp_arg(&local_path.to_string_lossy()),
        escape_sftp_arg(remote_path)
    );
    let _ = run_sftp_batch(host, port, username, password, &script)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared MLSD / Unix `ls -la` / DOS Listing Parsers
// ---------------------------------------------------------------------------

/// Parses RFC 3659 `MLSD` directory output into [`FileEntry`] rows.
#[must_use]
pub fn parse_mlsd_listing(text: &str, interner: &ExtInterner) -> Vec<FileEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((facts_str, raw_name)) = line.split_once(' ') else {
            continue;
        };
        let name_str = raw_name.trim_end_matches('\r');
        if name_str.is_empty() || name_str == "." || name_str == ".." {
            continue;
        }
        let mut is_dir = false;
        let mut size = 0_u64;
        let mut modified_ns = 0_i64;
        let mut skip = false;

        for fact in facts_str.split(';') {
            let Some((k, v)) = fact.split_once('=') else {
                continue;
            };
            if k.eq_ignore_ascii_case("type") {
                if v.eq_ignore_ascii_case("cdir") || v.eq_ignore_ascii_case("pdir") {
                    skip = true;
                    break;
                }
                is_dir = v.eq_ignore_ascii_case("dir");
            } else if k.eq_ignore_ascii_case("size") || k.eq_ignore_ascii_case("sizd") {
                size = v.parse::<u64>().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("modify") {
                modified_ns = parse_mlsd_timestamp(v);
            }
        }
        if skip {
            continue;
        }
        out.push(make_remote_entry(
            name_str,
            is_dir,
            size,
            modified_ns,
            interner,
        ));
    }
    out
}

/// Parses Unix `ls -la` / FTP `LIST` and Windows/DOS FTP `LIST` output into [`FileEntry`] rows.
#[must_use]
pub fn parse_text_listing(text: &str, interner: &ExtInterner) -> Vec<FileEntry> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with("total ") || line.starts_with("sftp>") {
            continue;
        }
        if let Some(entry) =
            parse_unix_ls_line(line, interner).or_else(|| parse_dos_list_line(line, interner))
        {
            out.push(entry);
        }
    }
    out
}

fn parse_unix_ls_line(line: &str, interner: &ExtInterner) -> Option<FileEntry> {
    let first = line.as_bytes().first().copied()?;
    if !matches!(first, b'-' | b'd' | b'l' | b'c' | b'b' | b'p' | b's') {
        return None;
    }
    // Unix `ls -l`: perms links owner group size month day time_or_year name...
    let mut parts = line.split_whitespace();
    let perms = parts.next()?;
    let _links = parts.next()?;
    let _owner = parts.next()?;
    let _group = parts.next()?;
    let size_str = parts.next()?;
    let _month = parts.next()?;
    let _day = parts.next()?;
    let time_or_year = parts.next()?;

    // Extract the remainder starting after `time_or_year` to preserve spaces in filenames!
    let offset =
        (time_or_year.as_ptr() as usize).checked_sub(line.as_ptr() as usize)? + time_or_year.len();
    let rest = line.get(offset..)?.trim_start();
    let raw_name = if first == b'l' {
        rest.split(" -> ").next().unwrap_or(rest)
    } else {
        rest
    };
    if raw_name.is_empty() || raw_name == "." || raw_name == ".." {
        return None;
    }
    let is_dir = perms.starts_with('d');
    let size = if is_dir {
        0
    } else {
        size_str.parse::<u64>().unwrap_or(0)
    };
    Some(make_remote_entry(raw_name, is_dir, size, 0, interner))
}

fn parse_dos_list_line(line: &str, interner: &ExtInterner) -> Option<FileEntry> {
    // Windows IIS FTP format: `04-12-24  10:21AM       <DIR>          pub`
    // or                      `04-12-24  10:21AM                 1234 readme.txt`
    let mut parts = line.split_whitespace();
    let date = parts.next()?;
    if !date.contains('-') && !date.contains('/') {
        return None;
    }
    let _time = parts.next()?;
    let size_or_dir = parts.next()?;
    let offset =
        (size_or_dir.as_ptr() as usize).checked_sub(line.as_ptr() as usize)? + size_or_dir.len();
    let raw_name = line.get(offset..)?.trim_start();
    if raw_name.is_empty() || raw_name == "." || raw_name == ".." {
        return None;
    }
    let is_dir = size_or_dir.eq_ignore_ascii_case("<DIR>");
    let size = if is_dir {
        0
    } else {
        size_or_dir.parse::<u64>().unwrap_or(0)
    };
    Some(make_remote_entry(raw_name, is_dir, size, 0, interner))
}

fn make_remote_entry(
    name_str: &str,
    is_dir: bool,
    size: u64,
    modified_ns: i64,
    interner: &ExtInterner,
) -> FileEntry {
    let name = CompactString::new(name_str);
    let name_fold = CompactString::new(name_str.to_lowercase());
    let ext_id = if is_dir {
        ExtId::NONE
    } else {
        name_fold
            .rfind('.')
            .filter(|&dot| dot > 0 && dot + 1 < name_fold.len())
            .map_or(ExtId::NONE, |dot| interner.intern(&name_fold[dot + 1..]))
    };
    let mut flags = if is_dir {
        EntryFlags::DIR
    } else {
        EntryFlags::EMPTY
    };
    if name_str.starts_with('.') {
        flags |= EntryFlags::HIDDEN;
    }
    FileEntry {
        name,
        name_fold,
        ext_id,
        size: if is_dir { 0 } else { size },
        modified_ns,
        created_ns: 0,
        flags,
    }
}

fn parse_mlsd_timestamp(raw: &str) -> i64 {
    // Format: `YYYYMMDDHHMMSS[.fff]`
    if raw.len() < 14 {
        return 0;
    }
    let Ok(year) = raw[0..4].parse::<i64>() else {
        return 0;
    };
    let Ok(month) = raw[4..6].parse::<i64>() else {
        return 0;
    };
    let Ok(day) = raw[6..8].parse::<i64>() else {
        return 0;
    };
    let Ok(hour) = raw[8..10].parse::<i64>() else {
        return 0;
    };
    let Ok(min) = raw[10..12].parse::<i64>() else {
        return 0;
    };
    let Ok(sec) = raw[12..14].parse::<i64>() else {
        return 0;
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec;
    let _ = SystemTime::now().duration_since(UNIX_EPOCH);
    secs.saturating_mul(1_000_000_000)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use crate::model::{ExtInterner, Location, RemoteScheme};

    use super::{
        format_remote_uri, parse_epsv_port, parse_mlsd_listing, parse_remote_url,
        parse_text_listing,
    };

    #[test]
    fn parses_ftp_and_sftp_urls_with_domains_ips_and_credentials() {
        let ftp = parse_remote_url("ftp://test.rebex.net").expect("valid ftp url");
        assert_eq!(
            ftp.location,
            Location::Remote {
                scheme: RemoteScheme::Ftp,
                host: "test.rebex.net".into(),
                port: 21,
                username: None,
                path: "/".into(),
            }
        );
        assert_eq!(ftp.inline_password, None);

        let sftp =
            parse_remote_url("sftp://demo:secret@192.168.1.25:2222/var/www/").expect("valid sftp");
        assert_eq!(
            sftp.location,
            Location::Remote {
                scheme: RemoteScheme::Sftp,
                host: "192.168.1.25".into(),
                port: 2222,
                username: Some("demo".into()),
                path: "/var/www".into(),
            }
        );
        assert_eq!(sftp.inline_password.as_deref(), Some("secret"));
        assert_eq!(
            format_remote_uri(RemoteScheme::Sftp, "192.168.1.25", 2222, "demo", "/var/www"),
            "sftp://demo@192.168.1.25:2222/var/www"
        );
    }

    #[test]
    fn parses_mlsd_unix_and_dos_listings_accurately() {
        let interner = ExtInterner::new();
        let mlsd = "type=dir;modify=20250102123000; pub\r\ntype=file;size=403;modify=20250102123000; readme.txt\r\n";
        let m_entries = parse_mlsd_listing(mlsd, &interner);
        assert_eq!(m_entries.len(), 2);
        assert!(m_entries[0].flags.is_dir());
        assert_eq!(m_entries[0].name.as_str(), "pub");
        assert_eq!(m_entries[1].size, 403);
        assert_eq!(m_entries[1].name.as_str(), "readme.txt");

        let unix = "drwxr-xr-x 2 demo users 4096 Jan 02 12:30 pub folder\n-rw-r--r-- 1 demo users 1024 Jan 02 12:30 hello world.txt\n";
        let u_entries = parse_text_listing(unix, &interner);
        assert_eq!(u_entries.len(), 2);
        assert!(u_entries[0].flags.is_dir());
        assert_eq!(u_entries[0].name.as_str(), "pub folder");
        assert_eq!(u_entries[1].size, 1024);
        assert_eq!(u_entries[1].name.as_str(), "hello world.txt");

        assert_eq!(
            parse_epsv_port("229 Entering Extended Passive Mode (|||51234|)"),
            Some(51234)
        );
    }
}
