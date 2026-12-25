//! Debounced overlapped Win32 `ReadDirectoryChangesW` directory watcher.

use std::collections::HashSet;
use std::fmt;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{SendTimeoutError, Sender, bounded};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, HANDLE,
    WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::PCWSTR;

use crate::{FsError, to_extended_win32_path};

// 64 KB buffer fits within Windows' SMB/network `ReadDirectoryChangesW` 64 KB ceiling while
// absorbing large bursts of local directory notifications without overflowing.
const WATCH_BUFFER_BYTES: usize = 64 * 1024;
const WATCH_BUFFER_WORDS: usize = WATCH_BUFFER_BYTES / size_of::<u32>();
const WATCH_BUFFER_BYTES_U32: u32 = 64 * 1024;

// Size of the fixed `FILE_NOTIFY_INFORMATION` header (`NextEntryOffset`, `Action`, `FileNameLength`).
const FILE_NOTIFY_HEADER_BYTES: usize = 12;

// Interval used when sending to a potentially bounded `Sender<WatchEvent>` so shutdown remains
// responsive even if the receiver stops draining.
const SEND_POLL_INTERVAL: Duration = Duration::from_millis(10);

// Upper bound on consecutive synchronous `ERROR_NOTIFY_ENUM_DIR` retries before terminating the
// watcher to prevent a hot spin loop.
const MAX_SYNC_OVERFLOW_RETRIES: usize = 3;

// Maximum finite wait duration expressible by Win32 `WaitForMultipleObjects` (`u32::MAX` is
// reserved for `INFINITE`). Clamping `debounce` to this ceiling prevents `Instant` overflow.
const MAX_WAIT_MS: u32 = u32::MAX - 1;
const MAX_DEBOUNCE: Duration = Duration::from_millis(0xFFFF_FFFE);

const NOTIFY_FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(
    FILE_NOTIFY_CHANGE_FILE_NAME.0
        | FILE_NOTIFY_CHANGE_DIR_NAME.0
        | FILE_NOTIFY_CHANGE_ATTRIBUTES.0
        | FILE_NOTIFY_CHANGE_SIZE.0
        | FILE_NOTIFY_CHANGE_LAST_WRITE.0
        | FILE_NOTIFY_CHANGE_CREATION.0,
);

/// Filesystem change notification emitted by [`DirWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// One or more entries inside `root` changed within a debounce window.
    Changed {
        /// Watched directory root path.
        root: PathBuf,
        /// Coalesced, deduplicated relative paths reported by Windows for this batch.
        rel_paths: Vec<CompactString>,
    },
    /// The OS notification buffer overflowed or delivered an empty/unparseable record,
    /// requiring a full directory rescan of `root`.
    RescanRequired {
        /// Watched directory root path.
        root: PathBuf,
    },
}

/// Asynchronous debounced Win32 directory watcher backed by overlapped `ReadDirectoryChangesW`.
///
/// Dropping a [`DirWatcher`] or calling [`DirWatcher::stop`] immediately signals the worker
/// thread, cancels any pending overlapped I/O via `CancelIoEx`, waits for kernel completion via
/// `GetOverlappedResult`, and joins the background thread before releasing resources.
pub struct DirWatcher {
    stop_event: Arc<EventHandle>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for DirWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirWatcher")
            .field("running", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl DirWatcher {
    /// Starts watching direct entries inside `root` (non-recursive) using overlapped
    /// `ReadDirectoryChangesW`, coalescing modified relative paths over `debounce` intervals.
    ///
    /// The directory handle is opened and the initial asynchronous `ReadDirectoryChangesW` call is
    /// armed on the background worker thread before this function returns `Ok`, ensuring that
    /// filesystem changes made immediately afterward are captured.
    ///
    /// # Errors
    ///
    /// - Returns [`FsError::InvalidPath`] if `root` is empty or contains an interior NUL.
    /// - Returns [`FsError::Win32`] if opening `root`, creating Win32 event handles, or arming the
    ///   initial `ReadDirectoryChangesW` request fails.
    /// - Returns [`FsError::Io`] if spawning the watcher worker thread fails.
    pub fn start(
        root: PathBuf,
        debounce: Duration,
        sink: Sender<WatchEvent>,
    ) -> Result<Self, FsError> {
        Self::start_with_mode(root, debounce, sink, false)
    }

    /// Starts watching `root` and all nested subdirectories recursively using overlapped
    /// `ReadDirectoryChangesW` (`bWatchSubtree = true`), coalescing modified relative paths over
    /// `debounce` intervals.
    ///
    /// # Errors
    ///
    /// - Returns [`FsError::InvalidPath`] if `root` is empty or contains an interior NUL.
    /// - Returns [`FsError::Win32`] if opening `root`, creating Win32 event handles, or arming the
    ///   initial `ReadDirectoryChangesW` request fails.
    /// - Returns [`FsError::Io`] if spawning the watcher worker thread fails.
    pub fn start_recursive(
        root: PathBuf,
        debounce: Duration,
        sink: Sender<WatchEvent>,
    ) -> Result<Self, FsError> {
        Self::start_with_mode(root, debounce, sink, true)
    }

    fn start_with_mode(
        root: PathBuf,
        debounce: Duration,
        sink: Sender<WatchEvent>,
        recursive: bool,
    ) -> Result<Self, FsError> {
        if root.as_os_str().is_empty() || root.as_os_str().encode_wide().any(|unit| unit == 0) {
            return Err(FsError::InvalidPath(root));
        }

        let stop_event = Arc::new(EventHandle::new_manual_reset(Some(&root))?);
        let worker_stop_event = Arc::clone(&stop_event);
        let worker_root = root.clone();
        let (ready_tx, ready_rx) = bounded::<Result<(), FsError>>(1);

        let worker = thread::Builder::new()
            .name("explorer-fs-watcher".to_owned())
            .spawn(move || {
                let state = match OverlappedWatchState::init(&worker_root, recursive) {
                    Ok(state) => state,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                if ready_tx.send(Ok(())).is_err() {
                    // Caller dropped the readiness receiver before startup completed; `state`'s
                    // `Drop` implementation cancels and awaits the armed overlapped I/O cleanly.
                    return;
                }

                run_watch_loop(state, &worker_stop_event, &worker_root, debounce, &sink);
            })
            .map_err(|source| FsError::Io { path: root, source })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_event,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(FsError::Cancelled)
            }
        }
    }

    /// Signals the background watcher thread to stop, cancels pending Win32 overlapped I/O, and
    /// joins the thread.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.stop_event.signal();
            let _ = worker.join();
        }
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Thread-safe RAII wrapper around a Win32 manual-reset event `HANDLE` shared between
/// [`DirWatcher`] and its worker thread.
struct EventHandle(HANDLE);

#[expect(
    unsafe_code,
    reason = "Win32 event HANDLEs may be signaled and waited on concurrently from multiple threads"
)]
// SAFETY: Win32 kernel event handles created by `CreateEventW` are thread-safe for concurrent
// `SetEvent` and `WaitFor*` calls, and `CloseHandle` is invoked exactly once when the owning
// `Arc<EventHandle>` drops after all waiters and signalers finish.
unsafe impl Send for EventHandle {}

#[expect(
    unsafe_code,
    reason = "Win32 event HANDLEs support concurrent SetEvent and WaitForMultipleObjects across threads"
)]
// SAFETY: Sharing `&EventHandle` only exposes `SetEvent`, `WaitForSingleObject`, and reading the
// raw handle value for `WaitForMultipleObjects`; `CloseHandle` only runs on unique drop.
unsafe impl Sync for EventHandle {}

impl EventHandle {
    fn new_manual_reset(path: Option<&Path>) -> Result<Self, FsError> {
        create_manual_reset_event(path).map(Self)
    }

    const fn raw(&self) -> HANDLE {
        self.0
    }

    fn signal(&self) {
        #[expect(
            unsafe_code,
            reason = "Signaling manual-reset stop event via Win32 SetEvent"
        )]
        // SAFETY: `self.0` is a valid manual-reset Win32 event handle kept alive by `self`.
        let _ = unsafe { SetEvent(self.0) };
    }

    fn is_signaled(&self) -> bool {
        #[expect(
            unsafe_code,
            reason = "Polling manual-reset stop event with zero timeout via WaitForSingleObject"
        )]
        // SAFETY: `self.0` is a valid manual-reset Win32 event handle kept alive by `self`.
        unsafe {
            WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0
        }
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        #[expect(
            unsafe_code,
            reason = "Closing owned Win32 manual-reset event handle on drop"
        )]
        // SAFETY: `self.0` was created by `CreateEventW`, is owned exclusively by this
        // `EventHandle`, and is closed exactly once here in `Drop`.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Worker-thread-local RAII guard closing a Win32 `HANDLE` on drop.
struct LocalHandle(HANDLE);

impl LocalHandle {
    const fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for LocalHandle {
    fn drop(&mut self) {
        #[expect(
            unsafe_code,
            reason = "Closing owned worker-local Win32 HANDLE on drop"
        )]
        // SAFETY: `self.0` is a valid Win32 handle owned exclusively by this worker thread and
        // closed exactly once here in `Drop`.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Owns all Win32 resources required for overlapped `ReadDirectoryChangesW` on the worker thread.
///
/// The kernel-shared 64 KB buffer and `OVERLAPPED` control block are stored as raw heap pointers
/// (allocated via `Box::into_raw`) rather than `Box<T>` so moving or mutably borrowing this struct
/// while `io_in_flight == true` never triggers Rust `Box` uniqueness (`noalias`) retagging over
/// kernel-mutated memory.
///
/// The [`Drop`] implementation ALWAYS cancels any in-flight overlapped request via `CancelIoEx`
/// and awaits kernel completion via `GetOverlappedResult(..., true)` BEFORE reclaiming both raw
/// allocations via `Box::from_raw` and closing `dir_handle` and `io_event`.
struct OverlappedWatchState {
    dir_handle: LocalHandle,
    io_event: LocalHandle,
    // Heap-allocated 64 KB `[u32]` buffer (guaranteed 4-byte `DWORD` alignment) stored as a raw
    // pointer to avoid `Box` aliasing UB while overlapped I/O is pending.
    buffer: *mut [u32],
    // Heap-allocated `OVERLAPPED` stored as a raw pointer for the same aliasing reason.
    overlapped: *mut OVERLAPPED,
    io_in_flight: bool,
    recursive: bool,
}

impl OverlappedWatchState {
    fn init(root: &Path, recursive: bool) -> Result<Self, FsError> {
        let dir_handle = open_watched_directory(root)?;
        let io_event = LocalHandle(create_manual_reset_event(Some(root))?);
        let buffer_box = vec![0_u32; WATCH_BUFFER_WORDS].into_boxed_slice();
        let overlapped_box = Box::new(OVERLAPPED::default());

        let mut state = Self {
            dir_handle,
            io_event,
            buffer: Box::into_raw(buffer_box),
            overlapped: Box::into_raw(overlapped_box),
            io_in_flight: false,
            recursive,
        };
        state.arm_read(root)?;
        Ok(state)
    }

    fn arm_read(&mut self, root: &Path) -> Result<(), FsError> {
        debug_assert!(!self.io_in_flight);

        #[expect(
            unsafe_code,
            reason = "Resetting manual-reset I/O completion event before queuing overlapped read"
        )]
        // SAFETY: `self.io_event` is a valid manual-reset Win32 event handle owned by `self`.
        unsafe { ResetEvent(self.io_event.raw()) }.map_err(|err| FsError::Win32 {
            api: "ResetEvent",
            code: win32_code_from_error(&err),
            path: Some(root.to_path_buf()),
        })?;

        #[expect(
            unsafe_code,
            reason = "Initializing heap-allocated OVERLAPPED via raw pointer while no I/O is in flight"
        )]
        // SAFETY: `self.io_in_flight` is false so no overlapped kernel I/O is accessing
        // `self.overlapped`; `self.overlapped` is a valid, aligned heap allocation created via
        // `Box::into_raw` in `init` and remains live until `Drop`.
        unsafe {
            ptr::write(
                self.overlapped,
                OVERLAPPED {
                    hEvent: self.io_event.raw(),
                    ..OVERLAPPED::default()
                },
            );
        }

        #[expect(
            unsafe_code,
            reason = "Queuing asynchronous overlapped ReadDirectoryChangesW into raw heap-allocated DWORD-aligned buffer"
        )]
        // SAFETY:
        // - `self.dir_handle` is a valid directory handle opened with `FILE_FLAG_OVERLAPPED`.
        // - `self.buffer` points to a heap-allocated, 4-byte aligned 64 KB `[u32]` buffer stored
        //   as a raw pointer (no `Box` aliasing/retagging on move or `&mut self`).
        // - `self.overlapped` points to a heap-allocated `OVERLAPPED` initialized with
        //   `hEvent = self.io_event` and stored as a raw pointer.
        // - `Self::drop` guarantees `CancelIoEx` + `GetOverlappedResult(..., true)` finishes before
        //   reclaiming `self.overlapped` and `self.buffer` via `Box::from_raw`.
        let read_res = unsafe {
            ReadDirectoryChangesW(
                self.dir_handle.raw(),
                self.buffer.cast(),
                WATCH_BUFFER_BYTES_U32,
                self.recursive,
                NOTIFY_FILTER,
                None,
                Some(self.overlapped),
                None,
            )
        };

        match read_res {
            Ok(()) => {
                self.io_in_flight = true;
                Ok(())
            }
            Err(err) if WIN32_ERROR::from_error(&err) == Some(ERROR_IO_PENDING) => {
                self.io_in_flight = true;
                Ok(())
            }
            Err(err) => Err(FsError::Win32 {
                api: "ReadDirectoryChangesW",
                code: win32_code_from_error(&err),
                path: Some(root.to_path_buf()),
            }),
        }
    }

    fn collect_completed_io(&mut self) -> IoCompletion {
        let mut bytes_transferred = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Collecting bytes transferred from completed overlapped ReadDirectoryChangesW request"
        )]
        // SAFETY: `self.dir_handle` is valid, `self.overlapped` is the raw pointer passed to the
        // signaled `ReadDirectoryChangesW` request, and `bytes_transferred` is a valid stack `u32`.
        let result = unsafe {
            GetOverlappedResult(
                self.dir_handle.raw(),
                self.overlapped.cast_const(),
                &raw mut bytes_transferred,
                true,
            )
        };
        self.io_in_flight = false;

        match result {
            Ok(()) => {
                if bytes_transferred == 0 {
                    IoCompletion::Overflow
                } else {
                    let valid_len = usize::try_from(bytes_transferred)
                        .unwrap_or(WATCH_BUFFER_BYTES)
                        .min(WATCH_BUFFER_BYTES);
                    IoCompletion::Records(valid_len)
                }
            }
            Err(err) => classify_overlapped_error(
                WIN32_ERROR::from_error(&err),
                win32_code_from_error(&err),
            ),
        }
    }

    fn buffer_bytes(&self, valid_len: usize) -> &[u8] {
        debug_assert!(!self.io_in_flight);
        let len = valid_len.min(WATCH_BUFFER_BYTES);
        #[expect(
            unsafe_code,
            reason = "Viewing completed DWORD-aligned watch buffer as immutable byte slice while no I/O is in flight"
        )]
        // SAFETY: `self.io_in_flight` is false so the kernel is not writing to `self.buffer`,
        // `self.buffer` holds `WATCH_BUFFER_BYTES` initialized bytes (`u32` has no padding), and
        // `len <= WATCH_BUFFER_BYTES`. The returned borrow ends before `arm_read` is called again.
        unsafe {
            std::slice::from_raw_parts(self.buffer.cast::<u8>().cast_const(), len)
        }
    }

    fn cancel_pending_io(&mut self) {
        if !self.io_in_flight {
            return;
        }

        #[expect(
            unsafe_code,
            reason = "Cancelling in-flight overlapped ReadDirectoryChangesW before freeing buffer"
        )]
        // SAFETY: `self.dir_handle` is a valid open directory handle and `self.overlapped` is the
        // raw pointer registered with the pending `ReadDirectoryChangesW` request.
        if let Err(err) =
            unsafe { CancelIoEx(self.dir_handle.raw(), Some(self.overlapped.cast_const())) }
        {
            tracing::debug!(
                code = format_args!("0x{:08x}", win32_code_from_error(&err)),
                "CancelIoEx returned error during watcher shutdown"
            );
        }

        let mut bytes_transferred = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Awaiting completion of cancelled overlapped ReadDirectoryChangesW before drop"
        )]
        // SAFETY: `self.dir_handle` is valid and `self.overlapped` is the raw pointer passed to
        // `ReadDirectoryChangesW`. Passing `bWait = true` guarantees the kernel no longer
        // references `self.buffer` or `self.overlapped` once this call returns.
        if let Err(err) = unsafe {
            GetOverlappedResult(
                self.dir_handle.raw(),
                self.overlapped.cast_const(),
                &raw mut bytes_transferred,
                true,
            )
        } && WIN32_ERROR::from_error(&err) != Some(ERROR_OPERATION_ABORTED)
        {
            tracing::debug!(
                code = format_args!("0x{:08x}", win32_code_from_error(&err)),
                "GetOverlappedResult returned non-aborted error during watcher shutdown"
            );
        }

        self.io_in_flight = false;
    }
}

impl Drop for OverlappedWatchState {
    fn drop(&mut self) {
        self.cancel_pending_io();
        debug_assert!(!self.io_in_flight);

        #[expect(
            unsafe_code,
            reason = "Reclaiming raw heap allocations for OVERLAPPED and 64 KB watch buffer after pending I/O completes"
        )]
        // SAFETY:
        // - `self.cancel_pending_io()` has completed `GetOverlappedResult(..., true)` (or no I/O
        //   was in flight), so the Windows kernel no longer accesses `self.overlapped` or
        //   `self.buffer`.
        // - Both pointers were produced by `Box::into_raw` in `OverlappedWatchState::init` and
        //   are reclaimed exactly once here in `Drop`.
        unsafe {
            drop(Box::from_raw(self.overlapped));
            drop(Box::from_raw(self.buffer));
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum IoCompletion {
    Records(usize),
    Overflow,
    Aborted,
    Fatal(u32),
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum ParseOutcome {
    Parsed,
    RescanRequired,
}

fn classify_overlapped_error(win32_err: Option<WIN32_ERROR>, raw_code: u32) -> IoCompletion {
    match win32_err {
        Some(ERROR_NOTIFY_ENUM_DIR) => IoCompletion::Overflow,
        Some(ERROR_OPERATION_ABORTED) => IoCompletion::Aborted,
        _ => IoCompletion::Fatal(raw_code),
    }
}

fn open_watched_directory(root: &Path) -> Result<LocalHandle, FsError> {
    let wide = to_extended_win32_path(root);
    #[expect(
        unsafe_code,
        reason = "Opening watched directory handle with FILE_FLAG_OVERLAPPED via CreateFileW"
    )]
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path produced by `to_extended_win32_path`.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|err| FsError::Win32 {
        api: "CreateFileW",
        code: win32_code_from_error(&err),
        path: Some(root.to_path_buf()),
    })?;

    Ok(LocalHandle(handle))
}

fn create_manual_reset_event(path: Option<&Path>) -> Result<HANDLE, FsError> {
    #[expect(
        unsafe_code,
        reason = "Creating unnamed manual-reset Win32 event via CreateEventW"
    )]
    // SAFETY: Passing `None` security attributes and `PCWSTR::null()` creates an unnamed
    // manual-reset event object initially in the non-signaled state.
    unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|err| FsError::Win32 {
        api: "CreateEventW",
        code: win32_code_from_error(&err),
        path: path.map(Path::to_path_buf),
    })
}

fn run_watch_loop(
    mut state: OverlappedWatchState,
    stop_event: &EventHandle,
    root: &Path,
    debounce: Duration,
    sink: &Sender<WatchEvent>,
) {
    let mut pending_paths: HashSet<CompactString> = HashSet::new();
    let mut flush_deadline: Option<Instant> = None;
    let handles = [stop_event.raw(), state.io_event.raw()];

    loop {
        let wait_ms = match flush_deadline {
            None => INFINITE,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    if !flush_pending_paths(&mut pending_paths, root, sink, stop_event) {
                        break;
                    }
                    flush_deadline = None;
                    INFINITE
                } else {
                    duration_to_wait_ms(remaining)
                }
            }
        };

        #[expect(
            unsafe_code,
            reason = "Waiting on stop_event and overlapped io_event via WaitForMultipleObjects"
        )]
        // SAFETY: `handles` holds two valid manual-reset Win32 event handles that remain live for
        // the entire call (`stop_event` via `Arc`, `io_event` owned by `state`).
        let wait_status = unsafe { WaitForMultipleObjects(&handles, false, wait_ms) };

        if wait_status == WAIT_OBJECT_0 {
            break;
        }

        if wait_status == WAIT_TIMEOUT {
            if !flush_pending_paths(&mut pending_paths, root, sink, stop_event) {
                break;
            }
            flush_deadline = None;
            continue;
        }

        if wait_status == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            if !handle_io_ready(
                &mut state,
                root,
                debounce,
                &mut pending_paths,
                &mut flush_deadline,
                sink,
                stop_event,
            ) {
                break;
            }
            continue;
        }

        let err = WIN32_ERROR::from_thread();
        tracing::debug!(
            root = %root.display(),
            wait_status = wait_status.0,
            code = format_args!("0x{:08x}", err.0),
            "WaitForMultipleObjects failed; stopping directory watcher"
        );
        break;
    }
}

fn handle_io_ready(
    state: &mut OverlappedWatchState,
    root: &Path,
    debounce: Duration,
    pending_paths: &mut HashSet<CompactString>,
    flush_deadline: &mut Option<Instant>,
    sink: &Sender<WatchEvent>,
    stop_event: &EventHandle,
) -> bool {
    match state.collect_completed_io() {
        IoCompletion::Records(valid_len) => {
            match parse_notify_buffer(state.buffer_bytes(valid_len), pending_paths) {
                ParseOutcome::Parsed => {
                    if !pending_paths.is_empty() && flush_deadline.is_none() {
                        *flush_deadline = Some(compute_flush_deadline(Instant::now(), debounce));
                    }
                }
                ParseOutcome::RescanRequired => {
                    if !emit_rescan(root, pending_paths, flush_deadline, sink, stop_event) {
                        return false;
                    }
                }
            }
        }
        IoCompletion::Overflow => {
            if !emit_rescan(root, pending_paths, flush_deadline, sink, stop_event) {
                return false;
            }
        }
        IoCompletion::Aborted => return false,
        IoCompletion::Fatal(code) => {
            tracing::debug!(
                root = %root.display(),
                code = format_args!("0x{code:08x}"),
                "GetOverlappedResult failed; stopping directory watcher"
            );
            return false;
        }
    }

    rearm_watch(state, root, pending_paths, flush_deadline, sink, stop_event)
}

fn emit_rescan(
    root: &Path,
    pending_paths: &mut HashSet<CompactString>,
    flush_deadline: &mut Option<Instant>,
    sink: &Sender<WatchEvent>,
    stop_event: &EventHandle,
) -> bool {
    pending_paths.clear();
    *flush_deadline = None;
    send_event_interruptible(
        sink,
        WatchEvent::RescanRequired {
            root: root.to_path_buf(),
        },
        stop_event,
    )
}

fn rearm_watch(
    state: &mut OverlappedWatchState,
    root: &Path,
    pending_paths: &mut HashSet<CompactString>,
    flush_deadline: &mut Option<Instant>,
    sink: &Sender<WatchEvent>,
    stop_event: &EventHandle,
) -> bool {
    for attempt in 0..=MAX_SYNC_OVERFLOW_RETRIES {
        if stop_event.is_signaled() {
            return false;
        }
        match state.arm_read(root) {
            Ok(()) => return true,
            Err(FsError::Win32 { code, .. })
                if code == ERROR_NOTIFY_ENUM_DIR.0 && attempt < MAX_SYNC_OVERFLOW_RETRIES =>
            {
                if !emit_rescan(root, pending_paths, flush_deadline, sink, stop_event) {
                    return false;
                }
            }
            Err(err) => {
                tracing::debug!(
                    root = %root.display(),
                    error = %err,
                    "failed to re-arm ReadDirectoryChangesW; stopping watcher"
                );
                return false;
            }
        }
    }
    false
}

fn flush_pending_paths(
    pending_paths: &mut HashSet<CompactString>,
    root: &Path,
    sink: &Sender<WatchEvent>,
    stop_event: &EventHandle,
) -> bool {
    if pending_paths.is_empty() {
        return true;
    }
    let rel_paths: Vec<CompactString> = pending_paths.drain().collect();
    send_event_interruptible(
        sink,
        WatchEvent::Changed {
            root: root.to_path_buf(),
            rel_paths,
        },
        stop_event,
    )
}

fn send_event_interruptible(
    sink: &Sender<WatchEvent>,
    event: WatchEvent,
    stop_event: &EventHandle,
) -> bool {
    let mut pending = event;
    loop {
        match sink.send_timeout(pending, SEND_POLL_INTERVAL) {
            Ok(()) => return true,
            Err(SendTimeoutError::Disconnected(_)) => return false,
            Err(SendTimeoutError::Timeout(returned)) => {
                if stop_event.is_signaled() {
                    return false;
                }
                pending = returned;
            }
        }
    }
}

fn parse_notify_buffer(buf: &[u8], out: &mut HashSet<CompactString>) -> ParseOutcome {
    if buf.is_empty() {
        return ParseOutcome::RescanRequired;
    }

    let mut offset = 0_usize;
    loop {
        let Some(header_end) = offset.checked_add(FILE_NOTIFY_HEADER_BYTES) else {
            return ParseOutcome::RescanRequired;
        };
        if header_end > buf.len() {
            return ParseOutcome::RescanRequired;
        }

        let next_entry_offset = u32::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]);
        let file_name_len_bytes = u32::from_le_bytes([
            buf[offset + 8],
            buf[offset + 9],
            buf[offset + 10],
            buf[offset + 11],
        ]);

        if !file_name_len_bytes.is_multiple_of(2) {
            return ParseOutcome::RescanRequired;
        }

        let Ok(name_len) = usize::try_from(file_name_len_bytes) else {
            return ParseOutcome::RescanRequired;
        };
        let Some(name_end) = header_end.checked_add(name_len) else {
            return ParseOutcome::RescanRequired;
        };
        if name_end > buf.len() {
            return ParseOutcome::RescanRequired;
        }

        let name_bytes = &buf[header_end..name_end];
        let rel_path = decode_utf16le_compact(name_bytes);
        if !rel_path.is_empty() {
            out.insert(rel_path);
        }

        if next_entry_offset == 0 {
            return ParseOutcome::Parsed;
        }

        let Ok(step) = usize::try_from(next_entry_offset) else {
            return ParseOutcome::RescanRequired;
        };
        let Some(next_offset) = offset.checked_add(step) else {
            return ParseOutcome::RescanRequired;
        };
        if next_offset < name_end || next_offset >= buf.len() {
            return ParseOutcome::RescanRequired;
        }

        offset = next_offset;
    }
}

fn decode_utf16le_compact(bytes: &[u8]) -> CompactString {
    let utf16_iter = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair));

    let mut out = CompactString::with_capacity(bytes.len() / 2);
    for decoded in char::decode_utf16(utf16_iter) {
        let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
        if ch != '\0' {
            out.push(ch);
        }
    }
    out
}

fn compute_flush_deadline(now: Instant, debounce: Duration) -> Instant {
    let clamped = debounce.min(MAX_DEBOUNCE);
    now.checked_add(clamped).unwrap_or(now)
}

fn duration_to_wait_ms(duration: Duration) -> u32 {
    let millis = duration.as_millis();
    let clamped = if millis == 0 {
        1
    } else {
        millis.min(u128::from(MAX_WAIT_MS))
    };
    u32::try_from(clamped).unwrap_or(MAX_WAIT_MS)
}

fn win32_code_from_error(err: &windows::core::Error) -> u32 {
    WIN32_ERROR::from_error(err).map_or_else(|| err.code().0.cast_unsigned(), |code| code.0)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::time::{Duration, Instant};

    use compact_str::CompactString;
    use tempfile::TempDir;
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED,
    };

    use super::{
        DirWatcher, IoCompletion, MAX_DEBOUNCE, MAX_WAIT_MS, OverlappedWatchState, ParseOutcome,
        WatchEvent, classify_overlapped_error, compute_flush_deadline, duration_to_wait_ms,
        parse_notify_buffer,
    };
    use crate::FsError;

    fn assert_send_sync<T: Send + Sync>() {}

    fn encode_notify_records(records: &[(u32, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (idx, (action, name)) in records.iter().enumerate() {
            let utf16: Vec<u16> = name.encode_utf16().collect();
            let name_byte_len = u32::try_from(utf16.len() * 2).unwrap();
            let raw_record_len = 12 + utf16.len() * 2;
            let padded_len = (raw_record_len + 3) & !3;
            let next_offset = if idx + 1 == records.len() {
                0_u32
            } else {
                u32::try_from(padded_len).unwrap()
            };

            buf.extend_from_slice(&next_offset.to_le_bytes());
            buf.extend_from_slice(&action.to_le_bytes());
            buf.extend_from_slice(&name_byte_len.to_le_bytes());
            for unit in utf16 {
                buf.extend_from_slice(&unit.to_le_bytes());
            }
            if idx + 1 != records.len() {
                buf.resize(buf.len() + (padded_len - raw_record_len), 0);
            }
        }
        buf
    }

    #[test]
    fn dir_watcher_and_watch_event_are_send_and_sync() {
        assert_send_sync::<DirWatcher>();
        assert_send_sync::<WatchEvent>();
    }

    #[test]
    fn parse_notify_buffer_decodes_multiple_unicode_records_and_deduplicates() {
        let buf = encode_notify_records(&[
            (1, "alpha.txt"),
            (3, "İndirilenler\\fatura_şğü.pdf"),
            (3, "alpha.txt"),
            (5, "emoji_🦀.rs"),
        ]);

        let mut out = HashSet::new();
        assert_eq!(parse_notify_buffer(&buf, &mut out), ParseOutcome::Parsed);
        assert_eq!(
            out,
            HashSet::from([
                CompactString::new("alpha.txt"),
                CompactString::new("İndirilenler\\fatura_şğü.pdf"),
                CompactString::new("emoji_🦀.rs"),
            ])
        );
    }

    #[test]
    fn parse_notify_buffer_returns_rescan_required_for_empty_and_malformed_buffers() {
        let mut out = HashSet::new();

        // Empty buffer (equivalent to `bytes_transferred == 0`).
        assert_eq!(
            parse_notify_buffer(&[], &mut out),
            ParseOutcome::RescanRequired
        );

        // Truncated header (< 12 bytes).
        assert_eq!(
            parse_notify_buffer(&[0_u8; 8], &mut out),
            ParseOutcome::RescanRequired
        );

        // Odd `FileNameLength` (invalid UTF-16 byte count).
        let mut odd_len = Vec::new();
        odd_len.extend_from_slice(&0_u32.to_le_bytes());
        odd_len.extend_from_slice(&1_u32.to_le_bytes());
        odd_len.extend_from_slice(&3_u32.to_le_bytes());
        odd_len.extend_from_slice(&[b'a', 0, b'b', 0]);
        assert_eq!(
            parse_notify_buffer(&odd_len, &mut out),
            ParseOutcome::RescanRequired
        );

        // `FileNameLength` exceeds buffer bounds.
        let mut oob_name = Vec::new();
        oob_name.extend_from_slice(&0_u32.to_le_bytes());
        oob_name.extend_from_slice(&1_u32.to_le_bytes());
        oob_name.extend_from_slice(&64_u32.to_le_bytes());
        oob_name.extend_from_slice(&[b'a', 0]);
        assert_eq!(
            parse_notify_buffer(&oob_name, &mut out),
            ParseOutcome::RescanRequired
        );

        // `NextEntryOffset` smaller than current record length (overlapping/cyclic record).
        let mut bad_step = Vec::new();
        bad_step.extend_from_slice(&4_u32.to_le_bytes());
        bad_step.extend_from_slice(&1_u32.to_le_bytes());
        bad_step.extend_from_slice(&4_u32.to_le_bytes());
        bad_step.extend_from_slice(&[b'a', 0, b'b', 0]);
        bad_step.extend_from_slice(&[0_u8; 16]);
        assert_eq!(
            parse_notify_buffer(&bad_step, &mut out),
            ParseOutcome::RescanRequired
        );

        // `NextEntryOffset` points past end of buffer.
        let mut oob_next = Vec::new();
        oob_next.extend_from_slice(&512_u32.to_le_bytes());
        oob_next.extend_from_slice(&1_u32.to_le_bytes());
        oob_next.extend_from_slice(&2_u32.to_le_bytes());
        oob_next.extend_from_slice(&[b'x', 0]);
        assert_eq!(
            parse_notify_buffer(&oob_next, &mut out),
            ParseOutcome::RescanRequired
        );
    }

    #[test]
    fn classify_overlapped_error_maps_notify_enum_dir_and_aborted_cleanly() {
        assert_eq!(
            classify_overlapped_error(Some(ERROR_NOTIFY_ENUM_DIR), ERROR_NOTIFY_ENUM_DIR.0),
            IoCompletion::Overflow
        );
        assert_eq!(
            classify_overlapped_error(Some(ERROR_OPERATION_ABORTED), ERROR_OPERATION_ABORTED.0),
            IoCompletion::Aborted
        );
        assert_eq!(
            classify_overlapped_error(Some(ERROR_ACCESS_DENIED), ERROR_ACCESS_DENIED.0),
            IoCompletion::Fatal(ERROR_ACCESS_DENIED.0)
        );
    }

    #[test]
    fn duration_to_wait_ms_rounds_sub_millisecond_up_and_never_returns_infinite() {
        assert_eq!(duration_to_wait_ms(Duration::from_micros(200)), 1);
        assert_eq!(duration_to_wait_ms(Duration::from_millis(50)), 50);
        assert_eq!(duration_to_wait_ms(Duration::MAX), MAX_WAIT_MS);
    }

    #[test]
    fn compute_flush_deadline_clamps_extreme_durations_without_panicking() {
        assert_eq!(MAX_DEBOUNCE.as_millis(), u128::from(MAX_WAIT_MS));

        let now = Instant::now();
        assert_eq!(compute_flush_deadline(now, Duration::ZERO), now);
        assert_eq!(
            compute_flush_deadline(now, Duration::from_millis(50)),
            now.checked_add(Duration::from_millis(50)).unwrap()
        );

        let clamped_max = compute_flush_deadline(now, Duration::MAX);
        assert_eq!(clamped_max.saturating_duration_since(now), MAX_DEBOUNCE);

        let clamped_secs = compute_flush_deadline(now, Duration::from_secs(u64::MAX));
        assert_eq!(clamped_secs.saturating_duration_since(now), MAX_DEBOUNCE);
    }

    #[test]
    fn overlapped_watch_state_moves_and_drops_cleanly_on_valid_and_invalid_paths() {
        let tmp = TempDir::new().unwrap();

        // Moving `OverlappedWatchState` by value while `io_in_flight == true` and then dropping it
        // must cancel the overlapped I/O and reclaim both raw allocations cleanly.
        let state = OverlappedWatchState::init(tmp.path(), false).unwrap();
        assert!(state.io_in_flight);
        let moved_state = state;
        assert!(moved_state.io_in_flight);
        drop(moved_state);

        // Failing inside `arm_read` (regular file instead of directory) must run `Drop` cleanly
        // with `io_in_flight == false` and reclaim both raw allocations without leaking.
        let file_path = tmp.path().join("not_a_dir.txt");
        fs::write(&file_path, b"data").unwrap();
        let err = OverlappedWatchState::init(&file_path, false);
        assert!(matches!(
            err,
            Err(FsError::Win32 {
                api: "ReadDirectoryChangesW",
                ..
            })
        ));
    }
}
