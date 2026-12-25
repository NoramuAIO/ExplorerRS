//! Single-instance Named Mutex and Named Pipe IPC for `ExplorerRS`.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    GENERIC_WRITE, GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE,
    FlushFileBuffers, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, INFINITE, OpenProcessToken, ResetEvent,
    SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

const MAX_FRAME_BYTES: usize = 1024 * 1024;
const PIPE_BUFFER_BYTES: u32 = 4096;
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;

/// Command sent from a secondary instance to the primary `ExplorerRS` instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcCommand {
    /// Open a new tab in the primary window (or focus it if `path` is `None`).
    OpenTab {
        /// Optional initial directory path to open in the new tab.
        path: Option<PathBuf>,
    },
    /// Open a new top-level window in the primary process.
    OpenWindow {
        /// Optional initial directory path to open in the new window.
        path: Option<PathBuf>,
    },
}

/// Result of attempting to acquire the single-instance mutex or forward to an existing instance.
pub enum InstanceRole {
    /// This process is the primary instance and owns the IPC server.
    Primary(IpcServer),
    /// Another instance is already running and received the forwarded command.
    Secondary,
}

struct OwnedHandle(HANDLE);

// SAFETY: Win32 kernel `HANDLE`s (mutexes, pipes, events) are safe to send across threads.
unsafe impl Send for OwnedHandle {}
// SAFETY: Shared event handles are only signaled/waited on concurrently and closed on final drop.
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is a valid Win32 handle owned exclusively by this wrapper.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Active Win32 Named Pipe server receiving [`IpcCommand`]s from secondary processes.
pub struct IpcServer {
    #[allow(dead_code)]
    rx: Receiver<IpcCommand>,
    shutdown_event: Arc<OwnedHandle>,
    listener_thread: Option<JoinHandle<()>>,
    _mutex: Option<OwnedHandle>,
}

impl IpcServer {
    /// Starts a Named Pipe server listening on `pipe_name`.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial pipe instance cannot be created or the listener thread
    /// fails to spawn.
    #[allow(dead_code)]
    pub fn bind(pipe_name: &str) -> Result<Self> {
        Self::bind_with_mutex(pipe_name, None)
    }

    fn bind_with_mutex(pipe_name: &str, mutex: Option<OwnedHandle>) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        // SAFETY: Creating an unnamed manual-reset, initially non-signaled Win32 event.
        let shutdown_event = Arc::new(OwnedHandle(
            unsafe { CreateEventW(None, true, false, None) }.context("CreateEventW failed")?,
        ));
        let pipe_owned = pipe_name.to_owned();
        let shutdown_event_thread = Arc::clone(&shutdown_event);

        // Create the first pipe instance and I/O event synchronously so `bind` guarantees the
        // pipe exists before returning to callers/tests.
        let initial_pipe = create_pipe_instance(&pipe_owned)?;
        // SAFETY: Creating an unnamed manual-reset, initially non-signaled Win32 event.
        let io_event = OwnedHandle(
            unsafe { CreateEventW(None, true, false, None) }
                .context("CreateEventW for overlapped I/O failed")?,
        );

        let listener_thread = thread::Builder::new()
            .name("explorer-ipc-pipe".to_owned())
            .spawn(move || {
                let mut next_pipe = Some(initial_pipe);
                while !is_event_signaled(shutdown_event_thread.raw()) {
                    let pipe = match next_pipe.take() {
                        Some(handle) => handle,
                        None => match create_pipe_instance(&pipe_owned) {
                            Ok(handle) => handle,
                            Err(err) => {
                                tracing::warn!(?err, "failed to create named pipe instance");
                                break;
                            }
                        },
                    };

                    let connected = connect_pipe_overlapped(
                        pipe.raw(),
                        io_event.raw(),
                        shutdown_event_thread.raw(),
                    );

                    if is_event_signaled(shutdown_event_thread.raw()) {
                        // SAFETY: `pipe.raw()` is valid; ignore disconnect errors during shutdown.
                        let _ = unsafe { DisconnectNamedPipe(pipe.raw()) };
                        break;
                    }

                    if connected {
                        match read_frame(pipe.raw(), io_event.raw(), shutdown_event_thread.raw()) {
                            Ok(cmd) => {
                                if tx.send(cmd).is_err() {
                                    // SAFETY: `pipe.raw()` is a connected server pipe handle.
                                    let _ = unsafe { DisconnectNamedPipe(pipe.raw()) };
                                    break;
                                }
                            }
                            Err(err) => {
                                tracing::debug!(?err, "failed to read IPC frame from named pipe");
                            }
                        }
                        // SAFETY: `pipe.raw()` is a connected server pipe handle.
                        let _ = unsafe { DisconnectNamedPipe(pipe.raw()) };
                    }
                }
            })
            .context("failed to spawn IPC pipe listener thread")?;

        Ok(Self {
            rx,
            shutdown_event,
            listener_thread: Some(listener_thread),
            _mutex: mutex,
        })
    }

    /// Returns a reference to the receiver of incoming [`IpcCommand`]s.
    #[must_use]
    #[allow(dead_code)]
    pub fn receiver(&self) -> &Receiver<IpcCommand> {
        &self.rx
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        // SAFETY: `self.shutdown_event.0` is a valid manual-reset Win32 event handle.
        let _ = unsafe { SetEvent(self.shutdown_event.0) };
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Returns the per-user default Named Pipe path for `ExplorerRS`.
#[must_use]
pub fn default_pipe_name() -> String {
    let sid = current_user_sid_string().unwrap_or_else(|| "default".to_owned());
    format!(r"\\.\pipe\ExplorerRS-{sid}")
}

/// Sends a single [`IpcCommand`] to an existing Named Pipe server at `pipe_name`.
///
/// # Errors
///
/// Returns an error if the payload exceeds 1 MiB, the pipe cannot be opened, or writing fails.
pub fn send_command(pipe_name: &str, cmd: &IpcCommand) -> Result<()> {
    let payload = serde_json::to_vec(cmd).context("failed to serialize IPC command")?;
    if payload.len() > MAX_FRAME_BYTES {
        bail!("IPC command payload exceeds {MAX_FRAME_BYTES} bytes");
    }
    let len_u32 = u32::try_from(payload.len()).context("IPC payload length overflow")?;

    let wide = to_wide_null(pipe_name);
    let handle = open_pipe_client(&wide)?;
    let _guard = OwnedHandle(handle);

    let len_bytes = len_u32.to_le_bytes();
    write_all_pipe(handle, &len_bytes)?;
    write_all_pipe(handle, &payload)?;
    // SAFETY: `handle` is a valid writable pipe handle.
    unsafe { FlushFileBuffers(handle) }.context("FlushFileBuffers failed")?;
    Ok(())
}

/// Acquires the per-user single-instance mutex, or forwards `cmd` to the existing primary
/// instance over `pipe_name`.
///
/// # Errors
///
/// Returns an error if the mutex cannot be created, binding the pipe server fails, or forwarding
/// to the existing primary instance fails.
pub fn acquire_or_forward(pipe_name: &str, cmd: &IpcCommand) -> Result<InstanceRole> {
    let mutex_name = mutex_name_for_pipe(pipe_name);
    let wide_mutex = to_wide_null(&mutex_name);

    // SAFETY: `wide_mutex` is a NUL-terminated UTF-16 string.
    let mutex_handle = unsafe { CreateMutexW(None, false, PCWSTR(wide_mutex.as_ptr())) }
        .context("CreateMutexW failed")?;
    // SAFETY: `GetLastError` reads the calling thread's last-error code set by `CreateMutexW`.
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let owned_mutex = OwnedHandle(mutex_handle);

    if already_exists {
        drop(owned_mutex);
        // Retry briefly in case the primary instance created the mutex and is still binding the pipe.
        let mut last_err = None;
        for _ in 0..10 {
            match send_command(pipe_name, cmd) {
                Ok(()) => return Ok(InstanceRole::Secondary),
                Err(err) => {
                    last_err = Some(err);
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
        return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to forward IPC command")));
    }

    let server = IpcServer::bind_with_mutex(pipe_name, Some(owned_mutex))?;
    Ok(InstanceRole::Primary(server))
}

fn mutex_name_for_pipe(pipe_name: &str) -> String {
    let sanitized: String = pipe_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("Local\\ExplorerRS-Mutex-{sanitized}")
}

fn create_pipe_instance(pipe_name: &str) -> Result<OwnedHandle> {
    let wide = to_wide_null(pipe_name);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 pipe path and all buffer sizes are bounded.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_DUPLEX) | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            None,
        )
    };
    if handle.is_invalid() {
        return Err(windows::core::Error::from_thread()).context("CreateNamedPipeW failed");
    }
    Ok(OwnedHandle(handle))
}

fn is_event_signaled(event: HANDLE) -> bool {
    // SAFETY: `event` is a valid Win32 event handle.
    unsafe { WaitForSingleObject(event, 0) == WAIT_OBJECT_0 }
}

fn connect_pipe_overlapped(pipe: HANDLE, io_event: HANDLE, shutdown_event: HANDLE) -> bool {
    // SAFETY: `io_event` is a valid manual-reset Win32 event handle.
    let _ = unsafe { ResetEvent(io_event) };
    let mut overlapped = OVERLAPPED {
        hEvent: io_event,
        ..Default::default()
    };

    // SAFETY: `pipe` is a valid overlapped Named Pipe handle and `overlapped` outlives any pending I/O.
    match unsafe { ConnectNamedPipe(pipe, Some(&raw mut overlapped)) } {
        Ok(()) => true,
        Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            let handles = [io_event, shutdown_event];
            // SAFETY: `handles` contains two valid Win32 event handles.
            let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                let mut transferred = 0u32;
                // SAFETY: `pipe` and `overlapped` are valid and `io_event` is signaled.
                unsafe {
                    GetOverlappedResult(pipe, &raw const overlapped, &raw mut transferred, false)
                }
                .is_ok()
            } else {
                // SAFETY: Cancel pending overlapped connect before `overlapped` leaves scope.
                let _ = unsafe { CancelIoEx(pipe, Some(&raw const overlapped)) };
                let mut transferred = 0u32;
                // SAFETY: Wait for cancellation completion so kernel no longer references `overlapped`.
                let _ = unsafe {
                    GetOverlappedResult(pipe, &raw const overlapped, &raw mut transferred, true)
                };
                false
            }
        }
        Err(err) => {
            tracing::debug!(?err, "ConnectNamedPipe failed");
            false
        }
    }
}

fn open_pipe_client(wide_pipe: &[u16]) -> Result<HANDLE> {
    for _ in 0..5 {
        // SAFETY: `wide_pipe` is a valid NUL-terminated UTF-16 pipe path.
        match unsafe {
            CreateFileW(
                PCWSTR(wide_pipe.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        } {
            Ok(handle) => return Ok(handle),
            Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                // SAFETY: `wide_pipe` is a valid NUL-terminated UTF-16 pipe path.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(wide_pipe.as_ptr()), 500) };
            }
            Err(err) => return Err(err).context("CreateFileW failed on named pipe"),
        }
    }
    bail!("named pipe remained busy after retries")
}

fn write_all_pipe(handle: HANDLE, mut buf: &[u8]) -> Result<()> {
    while !buf.is_empty() {
        let mut written = 0u32;
        // SAFETY: `handle` is valid and `buf` is a valid byte slice for the duration of the call.
        unsafe { WriteFile(handle, Some(buf), Some(&raw mut written), None) }
            .context("WriteFile failed on named pipe")?;
        if written == 0 {
            bail!("WriteFile wrote 0 bytes to named pipe");
        }
        buf = &buf[written as usize..];
    }
    Ok(())
}

fn read_exact_pipe(
    handle: HANDLE,
    buf: &mut [u8],
    io_event: HANDLE,
    shutdown_event: HANDLE,
) -> Result<()> {
    let mut offset = 0usize;
    while offset < buf.len() {
        // SAFETY: `io_event` is a valid manual-reset Win32 event handle.
        let _ = unsafe { ResetEvent(io_event) };
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let mut read = 0u32;
        // SAFETY: `handle` is valid, `&mut buf[offset..]` is valid, and `overlapped` outlives any pending I/O.
        let res = unsafe {
            ReadFile(
                handle,
                Some(&mut buf[offset..]),
                Some(&raw mut read),
                Some(&raw mut overlapped),
            )
        };
        if let Err(err) = res {
            if err.code() == ERROR_IO_PENDING.to_hresult() {
                const IPC_READ_TIMEOUT_MS: u32 = 2_000;
                let handles = [io_event, shutdown_event];
                // SAFETY: `handles` contains two valid Win32 event handles.
                let wait = unsafe { WaitForMultipleObjects(&handles, false, IPC_READ_TIMEOUT_MS) };
                if wait == WAIT_OBJECT_0 {
                    // SAFETY: `handle` and `overlapped` are valid and `io_event` is signaled.
                    unsafe {
                        GetOverlappedResult(handle, &raw const overlapped, &raw mut read, false)
                    }
                    .context("GetOverlappedResult failed on named pipe read")?;
                } else {
                    // SAFETY: Cancel pending overlapped read before `overlapped` and `buf` leave scope.
                    let _ = unsafe { CancelIoEx(handle, Some(&raw const overlapped)) };
                    let mut ignored = 0u32;
                    // SAFETY: Wait for cancellation completion so kernel no longer references `overlapped`.
                    let _ = unsafe {
                        GetOverlappedResult(handle, &raw const overlapped, &raw mut ignored, true)
                    };
                    if wait == windows::Win32::Foundation::WAIT_TIMEOUT {
                        bail!("named pipe read timed out after {IPC_READ_TIMEOUT_MS}ms");
                    }
                    bail!("named pipe read cancelled due to shutdown");
                }
            } else {
                return Err(err).context("ReadFile failed on named pipe");
            }
        }
        if read == 0 {
            bail!("unexpected EOF reading from named pipe");
        }
        offset += read as usize;
    }
    Ok(())
}

fn read_frame(handle: HANDLE, io_event: HANDLE, shutdown_event: HANDLE) -> Result<IpcCommand> {
    let mut len_buf = [0u8; 4];
    read_exact_pipe(handle, &mut len_buf, io_event, shutdown_event)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("invalid IPC frame length {len}");
    }
    let mut payload = vec![0u8; len];
    read_exact_pipe(handle, &mut payload, io_event, shutdown_event)?;
    serde_json::from_slice(&payload).context("failed to deserialize IPC command JSON")
}

fn current_user_sid_string() -> Option<String> {
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that does not need closing.
    let process = unsafe { GetCurrentProcess() };
    let mut token = HANDLE::default();
    // SAFETY: `process` is valid and `token` receives the opened process token.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }.ok()?;
    let _token_guard = OwnedHandle(token);

    let mut needed = 0u32;
    // SAFETY: Querying required buffer length with `None` buffer is the documented Win32 pattern.
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &raw mut needed) };
    if needed == 0 {
        return None;
    }

    let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    // SAFETY: `buffer` is 8-byte aligned and has at least `needed` bytes as reported by `GetTokenInformation`.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            needed,
            &raw mut needed,
        )
    }
    .ok()?;

    // SAFETY: `buffer` is `u64`-aligned and contains a valid `TOKEN_USER` struct populated by `GetTokenInformation`.
    let token_user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid_pwstr = PWSTR::null();
    // SAFETY: `token_user.User.Sid` is valid for the lifetime of `buffer`.
    unsafe { ConvertSidToStringSidW(token_user.User.Sid, &raw mut sid_pwstr) }.ok()?;
    if sid_pwstr.is_null() {
        return None;
    }

    // SAFETY: `sid_pwstr` is a NUL-terminated UTF-16 string allocated by `ConvertSidToStringSidW`.
    let sid_str = unsafe { sid_pwstr.to_string() }.ok();
    // SAFETY: `sid_pwstr` was allocated by `ConvertSidToStringSidW` and must be freed via `LocalFree`.
    let _ = unsafe { LocalFree(Some(HLOCAL(sid_pwstr.0.cast::<c_void>()))) };
    sid_str
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::*;

    fn unique_test_pipe_name(suffix: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!(
            r"\\.\pipe\ExplorerRS-Test-{suffix}-{nanos}-{}",
            std::process::id()
        )
    }

    #[test]
    fn secondary_forwards_turkish_unicode_path_to_primary_server() -> Result<()> {
        let pipe_name = unique_test_pipe_name("unicode");
        let server = IpcServer::bind(&pipe_name)?;

        let expected = IpcCommand::OpenTab {
            path: Some(PathBuf::from(r"C:\Users\İsim\Yeni Klasör")),
        };
        send_command(&pipe_name, &expected)?;

        let received = server
            .receiver()
            .recv_timeout(Duration::from_millis(250))
            .context("receive command within 250ms")?;
        assert_eq!(received, expected);
        Ok(())
    }

    #[test]
    fn drop_shuts_down_idle_and_active_servers_without_blocking() -> Result<()> {
        // Drop immediately while idle in `ConnectNamedPipe`.
        let idle_pipe = unique_test_pipe_name("drop-idle");
        let idle_server = IpcServer::bind(&idle_pipe)?;
        let start = Instant::now();
        drop(idle_server);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "idle IpcServer::drop took too long: {:?}",
            start.elapsed()
        );

        // Repeatedly send a command and drop immediately to exercise the post-disconnect window.
        for i in 0..10 {
            let pipe_name = unique_test_pipe_name(&format!("drop-active-{i}"));
            let server = IpcServer::bind(&pipe_name)?;
            let cmd = IpcCommand::OpenWindow {
                path: Some(PathBuf::from(r"C:\Windows")),
            };
            send_command(&pipe_name, &cmd)?;
            let received = server
                .receiver()
                .recv_timeout(Duration::from_millis(250))
                .context("receive command before drop")?;
            assert_eq!(received, cmd);

            let drop_start = Instant::now();
            drop(server);
            assert!(
                drop_start.elapsed() < Duration::from_secs(1),
                "active IpcServer::drop iteration {i} took too long: {:?}",
                drop_start.elapsed()
            );
        }
        Ok(())
    }
}
