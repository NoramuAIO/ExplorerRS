//! Byte-bounded Win32 extension icon cache and cloud-safe LRU thumbnail cache.

use std::ffi::c_void;
use std::hash::Hash;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crossbeam_channel::{Sender, bounded, unbounded};
use lru::LruCache;
use parking_lot::Mutex;
use windows::Win32::Foundation::{GetLastError, RPC_E_CHANGED_MODE, S_FALSE, S_OK, SIZE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    ExtractIconExW, IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON,
    SHGFI_LARGEICON, SHGFI_PIDL, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
    SHGetImageList, SHIL_EXTRALARGE, SHIL_JUMBO, SHParseDisplayName, SIIGBF, SIIGBF_BIGGERSIZEOK,
    SIIGBF_ICONONLY, SIIGBF_INCACHEONLY, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::{HRESULT, PCWSTR};

use crate::{EntryFlags, ExtId, FsError};

/// Default byte budget for [`IconCache`] (4 MiB).
pub const DEFAULT_ICON_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Default byte budget for [`ThumbnailCache`] (16 MiB).
pub const DEFAULT_THUMBNAIL_CACHE_BYTES: usize = 16 * 1024 * 1024;

const E_PENDING_CODE: i32 = 0x8000_000A_u32.cast_signed();
const E_FAIL_CODE: i32 = 0x8000_4005_u32.cast_signed();
const E_NOTIMPL_CODE: i32 = 0x8000_4001_u32.cast_signed();
const STG_E_FILENOTFOUND_CODE: i32 = 0x8003_0002_u32.cast_signed();
const WTS_E_EXTRACTIONPENDING_CODE: i32 = 0x8004_B200_u32.cast_signed();
const WTS_E_FAILEDEXTRACTION_CODE: i32 = 0x8004_B201_u32.cast_signed();
const WIN32_FILE_NOT_FOUND_HR: i32 = 0x8007_0002_u32.cast_signed();

/// Decoded 32-bit RGBA8 image buffer shared across cache hits via [`Arc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Tightly packed row-major RGBA8 pixel bytes (`width * height * 4` bytes).
    pub pixels: Arc<[u8]>,
}

impl RgbaImage {
    /// Returns the total byte length of the pixel buffer (`pixels.len()`).
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.pixels.len()
    }
}

/// Selects `IShellItemImageFactory::GetImage` flags for the given [`EntryFlags`].
///
/// Cloud-only placeholders (`EntryFlags::CLOUD_PLACEHOLDER`) always include `SIIGBF_INCACHEONLY`
/// so Windows never hydrates an offline `OneDrive` file to generate a thumbnail.
#[must_use]
pub const fn thumbnail_flags_for(flags: EntryFlags) -> SIIGBF {
    if flags.is_cloud_placeholder() {
        SIIGBF(SIIGBF_THUMBNAILONLY.0 | SIIGBF_INCACHEONLY.0 | SIIGBF_BIGGERSIZEOK.0)
    } else {
        SIIGBF(SIIGBF_THUMBNAILONLY.0 | SIIGBF_BIGGERSIZEOK.0)
    }
}

#[derive(Debug)]
struct BoundedImageCache<K: Hash + Eq> {
    entries: LruCache<K, RgbaImage>,
    current_bytes: usize,
}

impl<K: Hash + Eq> BoundedImageCache<K> {
    fn new() -> Self {
        Self {
            entries: LruCache::unbounded(),
            current_bytes: 0,
        }
    }

    fn get(&mut self, key: &K) -> Option<RgbaImage> {
        self.entries.get(key).cloned()
    }

    fn insert_bounded(&mut self, key: K, image: RgbaImage, max_bytes: usize) {
        let incoming = image.byte_len();
        if incoming > max_bytes {
            return;
        }
        if let Some(prev) = self.entries.pop(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(prev.byte_len());
        }
        while self.current_bytes.saturating_add(incoming) > max_bytes {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                break;
            };
            self.current_bytes = self.current_bytes.saturating_sub(evicted.byte_len());
        }
        self.entries.put(key, image);
        self.current_bytes = self.current_bytes.saturating_add(incoming);
    }

    fn evict_to_budget(&mut self, max_bytes: usize) {
        while self.current_bytes > max_bytes {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                self.current_bytes = 0;
                break;
            };
            self.current_bytes = self.current_bytes.saturating_sub(evicted.byte_len());
        }
    }
}

/// Default edge size in pixels when extracting per-file shell icons (`.lnk`, `.exe`, `.ico`).
const PER_FILE_ICON_EDGE_PX: u32 = 64;

/// Returns `true` when files with `ext` carry unique per-file icons rather than a single shared
/// extension icon (for example Windows `.lnk` shortcuts, executables, icons, and web shortcuts).
#[must_use]
pub fn is_per_file_icon_ext(ext: &str) -> bool {
    let trimmed = ext.trim_start_matches('.');
    trimmed.eq_ignore_ascii_case("lnk")
        || trimmed.eq_ignore_ascii_case("exe")
        || trimmed.eq_ignore_ascii_case("ico")
        || trimmed.eq_ignore_ascii_case("url")
        || trimmed.eq_ignore_ascii_case("cur")
        || trimmed.eq_ignore_ascii_case("scr")
        || trimmed.eq_ignore_ascii_case("msi")
        || trimmed.eq_ignore_ascii_case("appref-ms")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum IconKey {
    Ext(ExtId, bool),
    ExtLarge(ExtId, bool),
    Path(PathBuf),
    Shell(String),
    Spec(String),
}

/// Byte-bounded cache of Win32 shell file-type, directory, and per-file (`.lnk`/`.exe`) icons.
#[derive(Debug)]
pub struct IconCache {
    max_bytes: usize,
    inner: Mutex<BoundedImageCache<IconKey>>,
}

impl IconCache {
    /// Creates a new [`IconCache`] with the given maximum pixel-byte budget.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            inner: Mutex::new(BoundedImageCache::new()),
        }
    }

    /// Returns the cached icon for `(ext_id, is_dir)` or loads it from the Windows Shell.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Win32`] if Win32 icon extraction or GDI bitmap conversion fails.
    pub fn get_or_load_ext(
        &self,
        ext_id: ExtId,
        ext: &str,
        is_dir: bool,
    ) -> Result<RgbaImage, FsError> {
        let key = IconKey::Ext(ext_id, is_dir);
        if let Some(cached) = self.inner.lock().get(&key) {
            return Ok(cached);
        }

        let loaded = load_ext_icon(ext, is_dir)?;
        let mut inner = self.inner.lock();
        if let Some(cached) = inner.get(&key) {
            return Ok(cached);
        }
        inner.insert_bounded(key, loaded.clone(), self.max_bytes);
        Ok(loaded)
    }

    /// Returns the cached high-resolution icon (`SHIL_JUMBO` / `SHIL_EXTRALARGE`) for
    /// `(ext_id, is_dir)` used in Large Icons grid view so folder and file icons stay crisp.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Win32`] if Win32 icon extraction or GDI bitmap conversion fails.
    pub fn get_or_load_ext_large(
        &self,
        ext_id: ExtId,
        ext: &str,
        is_dir: bool,
    ) -> Result<RgbaImage, FsError> {
        let key = IconKey::ExtLarge(ext_id, is_dir);
        if let Some(cached) = self.inner.lock().get(&key) {
            return Ok(cached);
        }

        let loaded = load_ext_icon_large(ext, is_dir)?;
        let mut inner = self.inner.lock();
        if let Some(cached) = inner.get(&key) {
            return Ok(cached);
        }
        inner.insert_bounded(key, loaded.clone(), self.max_bytes);
        Ok(loaded)
    }

    /// Returns the cached per-file icon for `path` (such as a `.lnk` shortcut or `.exe` binary),
    /// loading it from the Windows Shell on miss.
    ///
    /// Cloud-only placeholders (`EntryFlags::CLOUD_PLACEHOLDER`) are queried with
    /// `SIIGBF_INCACHEONLY` and fall back to a generic extension icon without hydrating the file.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if `path` is empty or contains an interior NUL, or
    /// [`FsError::Win32`] if all Win32 icon extraction paths fail.
    pub fn get_or_load_path(&self, path: &Path, flags: EntryFlags) -> Result<RgbaImage, FsError> {
        if path.as_os_str().is_empty() || path.as_os_str().encode_wide().any(|unit| unit == 0) {
            return Err(FsError::InvalidPath(path.to_path_buf()));
        }

        let key = IconKey::Path(path.to_path_buf());
        if let Some(cached) = self.inner.lock().get(&key) {
            return Ok(cached);
        }

        let loaded = load_path_icon(path, flags)?;
        let mut inner = self.inner.lock();
        if let Some(cached) = inner.get(&key) {
            return Ok(cached);
        }
        inner.insert_bounded(key, loaded.clone(), self.max_bytes);
        Ok(loaded)
    }

    /// Returns the cached Windows Shell icon for a virtual Shell parsing name (such as a Network
    /// SSDP/DLNA device, Media Server folder, or Recycle Bin item), extracting it via
    /// `IShellItemImageFactory` (falling back to `SHParseDisplayName` + `SHGetFileInfoW(SHGFI_PIDL)`).
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if `parsing_name` is empty or contains NUL, or
    /// [`FsError::Win32`] if Win32 Shell icon extraction fails.
    pub fn get_or_load_shell_icon(&self, parsing_name: &str) -> Result<RgbaImage, FsError> {
        if parsing_name.is_empty() || parsing_name.contains('\0') {
            return Err(FsError::InvalidPath(PathBuf::from(parsing_name)));
        }

        let key = IconKey::Shell(parsing_name.to_owned());
        if let Some(cached) = self.inner.lock().get(&key) {
            return Ok(cached);
        }

        let loaded = load_shell_icon(parsing_name)?;
        let mut inner = self.inner.lock();
        if let Some(cached) = inner.get(&key) {
            return Ok(cached);
        }
        inner.insert_bounded(key, loaded.clone(), self.max_bytes);
        Ok(loaded)
    }

    /// Returns the cached Windows application/resource icon described by a Registry `Icon` spec
    /// (such as `"C:\Program Files\RSCode\rscode.exe"`, `"\"C:\...\vlc.exe\",0"`,
    /// `"C:\...\VSLauncher.exe,-105"`, or `"cmd.exe"`), extracting via Win32 `ExtractIconExW`
    /// with fallback to Shell path icon extraction.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if `icon_spec` is empty or contains NUL, or
    /// [`FsError::Win32`] if icon extraction fails.
    pub fn get_or_load_icon_spec(&self, icon_spec: &str) -> Result<RgbaImage, FsError> {
        let trimmed = icon_spec.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(FsError::InvalidPath(PathBuf::from(icon_spec)));
        }

        let key = IconKey::Spec(trimmed.to_ascii_lowercase());
        if let Some(cached) = self.inner.lock().get(&key) {
            return Ok(cached);
        }

        let loaded = load_icon_spec(trimmed)?;
        let mut inner = self.inner.lock();
        if let Some(cached) = inner.get(&key) {
            return Ok(cached);
        }
        inner.insert_bounded(key, loaded.clone(), self.max_bytes);
        Ok(loaded)
    }

    /// Returns the current total pixel bytes stored in the cache.
    #[must_use]
    pub fn current_bytes(&self) -> usize {
        self.inner.lock().current_bytes
    }
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new(DEFAULT_ICON_CACHE_BYTES)
    }
}

/// Byte-bounded, cloud-safe LRU cache of Win32 shell thumbnails keyed by `(PathBuf, edge_px)`.
#[derive(Debug)]
pub struct ThumbnailCache {
    max_bytes: usize,
    inner: Mutex<BoundedImageCache<(PathBuf, u32)>>,
}

impl ThumbnailCache {
    /// Creates a new [`ThumbnailCache`] with the given maximum pixel-byte budget.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            inner: Mutex::new(BoundedImageCache::new()),
        }
    }

    /// Returns the cached thumbnail for `(path, edge_px)` or loads it from the Windows Shell.
    ///
    /// Cloud-only placeholders (`EntryFlags::CLOUD_PLACEHOLDER`) are queried exclusively with
    /// `SIIGBF_INCACHEONLY` so offline files are never hydrated. Returns `Ok(None)` if `edge_px`
    /// is `0` or if no thumbnail is available (for example an uncached cloud placeholder).
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if `path` is empty or contains an interior NUL character,
    /// or [`FsError::Win32`] if a Win32 shell or GDI call fails unexpectedly.
    pub fn get_or_load(
        &self,
        path: &Path,
        flags: EntryFlags,
        edge_px: u32,
    ) -> Result<Option<RgbaImage>, FsError> {
        if path.as_os_str().is_empty() || path.as_os_str().encode_wide().any(|unit| unit == 0) {
            return Err(FsError::InvalidPath(path.to_path_buf()));
        }
        if edge_px == 0 {
            return Ok(None);
        }

        let key = (path.to_path_buf(), edge_px);
        if let Some(cached) = self.inner.lock().get(&key) {
            return Ok(Some(cached));
        }

        let siigbf = thumbnail_flags_for(flags);
        let Some(loaded) = load_shell_thumbnail(path, edge_px, siigbf)? else {
            return Ok(None);
        };

        let mut inner = self.inner.lock();
        if let Some(cached) = inner.get(&key) {
            return Ok(Some(cached));
        }
        inner.insert_bounded(key, loaded.clone(), self.max_bytes);
        Ok(Some(loaded))
    }

    /// Evicts least-recently-used entries until `current_bytes() <= max_bytes`.
    pub fn evict_to_budget(&self) {
        self.inner.lock().evict_to_budget(self.max_bytes);
    }

    /// Returns the current total pixel bytes stored in the cache.
    #[must_use]
    pub fn current_bytes(&self) -> usize {
        self.inner.lock().current_bytes
    }

    #[cfg(test)]
    fn insert_synthetic(&self, path: PathBuf, edge_px: u32, image: RgbaImage) {
        let mut inner = self.inner.lock();
        let incoming = image.byte_len();
        if let Some(prev) = inner.entries.put((path, edge_px), image) {
            inner.current_bytes = inner.current_bytes.saturating_sub(prev.byte_len());
        }
        inner.current_bytes = inner.current_bytes.saturating_add(incoming);
    }

    #[cfg(test)]
    fn contains_key(&self, path: &Path, edge_px: u32) -> bool {
        self.inner
            .lock()
            .entries
            .contains(&(path.to_path_buf(), edge_px))
    }
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self::new(DEFAULT_THUMBNAIL_CACHE_BYTES)
    }
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Result<Self, FsError> {
        #[expect(
            unsafe_code,
            reason = "Initializing thread-local COM apartment for Windows Shell APIs"
        )]
        // SAFETY: `CoInitializeEx` with `None` reserved pointer and `COINIT_APARTMENTTHREADED`
        // is safe on any thread; `should_uninit` records whether this guard incremented the COM
        // initialization count so `Drop` only uninitializes matching calls.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(FsError::Win32 {
                api: "CoInitializeEx",
                code: hr.0.cast_unsigned(),
                path: None,
            })
        }
    }
}

enum ShellImageRequest {
    ExtIcon {
        ext: String,
        is_dir: bool,
        reply: Sender<Result<RgbaImage, FsError>>,
    },
    ExtIconLarge {
        ext: String,
        is_dir: bool,
        reply: Sender<Result<RgbaImage, FsError>>,
    },
    PathIcon {
        path: PathBuf,
        flags: EntryFlags,
        reply: Sender<Result<RgbaImage, FsError>>,
    },
    ShellIcon {
        parsing_name: String,
        reply: Sender<Result<RgbaImage, FsError>>,
    },
    IconSpec {
        spec: String,
        reply: Sender<Result<RgbaImage, FsError>>,
    },
    Thumbnail {
        path: PathBuf,
        edge_px: u32,
        flags: SIIGBF,
        reply: Sender<Result<Option<RgbaImage>, FsError>>,
    },
}

static SHELL_IMAGE_WORKER: OnceLock<Sender<ShellImageRequest>> = OnceLock::new();

fn shell_image_worker() -> &'static Sender<ShellImageRequest> {
    SHELL_IMAGE_WORKER.get_or_init(|| {
        let (tx, rx) = unbounded::<ShellImageRequest>();
        if let Err(err) = std::thread::Builder::new()
            .name("explorer-shell-img-sta".to_owned())
            .spawn(move || {
                // Keep a single STA COM apartment alive for all Win32 Shell icon/thumbnail calls
                // so concurrent worker threads never race on `SHGetFileInfoW` or `CoUninitialize`.
                let _com = ComGuard::init_sta();
                while let Ok(req) = rx.recv() {
                    match req {
                        ShellImageRequest::ExtIcon { ext, is_dir, reply } => {
                            let _ = reply.send(load_ext_icon_on_sta(&ext, is_dir));
                        }
                        ShellImageRequest::ExtIconLarge { ext, is_dir, reply } => {
                            let _ = reply.send(load_ext_icon_large_on_sta(&ext, is_dir));
                        }
                        ShellImageRequest::PathIcon { path, flags, reply } => {
                            let _ = reply.send(load_path_icon_on_sta(&path, flags));
                        }
                        ShellImageRequest::ShellIcon {
                            parsing_name,
                            reply,
                        } => {
                            let _ = reply.send(load_shell_icon_on_sta(&parsing_name));
                        }
                        ShellImageRequest::IconSpec { spec, reply } => {
                            let _ = reply.send(load_icon_spec_on_sta(&spec));
                        }
                        ShellImageRequest::Thumbnail {
                            path,
                            edge_px,
                            flags,
                            reply,
                        } => {
                            let _ = reply.send(load_shell_thumbnail_on_sta(&path, edge_px, flags));
                        }
                    }
                }
            })
        {
            tracing::error!(?err, "failed to spawn STA shell image worker thread");
        }
        tx
    })
}

fn worker_unavailable_err(path: Option<&Path>) -> FsError {
    FsError::Io {
        path: path.map_or_else(
            || PathBuf::from("explorer-shell-img-sta"),
            Path::to_path_buf,
        ),
        source: io::Error::new(
            io::ErrorKind::BrokenPipe,
            "STA shell image worker unavailable",
        ),
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            #[expect(unsafe_code, reason = "Balancing CoInitializeEx on the current thread")]
            // SAFETY: `should_uninit` is true only when `CoInitializeEx` returned `S_OK` or
            // `S_FALSE` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct IconGuard(HICON);

impl Drop for IconGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Releasing Win32 HICON handle on drop")]
            // SAFETY: `self.0` is a valid owned `HICON` returned by `SHGetFileInfoW`.
            let _ = unsafe { DestroyIcon(self.0) };
        }
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Releasing Win32 GDI HBITMAP handle on drop")]
            // SAFETY: `self.0` is a valid owned `HBITMAP` returned by `GetIconInfo` or
            // `IShellItemImageFactory::GetImage`.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
        }
    }
}

struct DcGuard(HDC);

impl DcGuard {
    fn create_compatible() -> Result<Self, FsError> {
        #[expect(
            unsafe_code,
            reason = "Creating memory device context for GetDIBits bitmap extraction"
        )]
        // SAFETY: `CreateCompatibleDC(None)` creates a memory DC compatible with the screen.
        let hdc = unsafe { CreateCompatibleDC(None) };
        if hdc.is_invalid() {
            return Err(FsError::Win32 {
                api: "CreateCompatibleDC",
                code: last_win32_error(),
                path: None,
            });
        }
        Ok(Self(hdc))
    }
}

impl Drop for DcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Releasing Win32 GDI memory HDC on drop")]
            // SAFETY: `self.0` is a valid owned `HDC` created by `CreateCompatibleDC`.
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

fn last_win32_error() -> u32 {
    #[expect(unsafe_code, reason = "Reading GetLastError after a failed Win32 call")]
    // SAFETY: `GetLastError` reads the calling thread's last-error code.
    unsafe {
        GetLastError().0
    }
}

fn load_ext_icon(ext: &str, is_dir: bool) -> Result<RgbaImage, FsError> {
    let (reply_tx, reply_rx) = bounded(1);
    shell_image_worker()
        .send(ShellImageRequest::ExtIcon {
            ext: ext.to_owned(),
            is_dir,
            reply: reply_tx,
        })
        .map_err(|_| worker_unavailable_err(None))?;
    reply_rx.recv().map_err(|_| worker_unavailable_err(None))?
}

fn load_ext_icon_large(ext: &str, is_dir: bool) -> Result<RgbaImage, FsError> {
    let (reply_tx, reply_rx) = bounded(1);
    shell_image_worker()
        .send(ShellImageRequest::ExtIconLarge {
            ext: ext.to_owned(),
            is_dir,
            reply: reply_tx,
        })
        .map_err(|_| worker_unavailable_err(None))?;
    reply_rx.recv().map_err(|_| worker_unavailable_err(None))?
}

fn load_path_icon(path: &Path, flags: EntryFlags) -> Result<RgbaImage, FsError> {
    let (reply_tx, reply_rx) = bounded(1);
    shell_image_worker()
        .send(ShellImageRequest::PathIcon {
            path: path.to_path_buf(),
            flags,
            reply: reply_tx,
        })
        .map_err(|_| worker_unavailable_err(Some(path)))?;
    reply_rx
        .recv()
        .map_err(|_| worker_unavailable_err(Some(path)))?
}

fn load_shell_icon(parsing_name: &str) -> Result<RgbaImage, FsError> {
    let (reply_tx, reply_rx) = bounded(1);
    shell_image_worker()
        .send(ShellImageRequest::ShellIcon {
            parsing_name: parsing_name.to_owned(),
            reply: reply_tx,
        })
        .map_err(|_| worker_unavailable_err(Some(Path::new(parsing_name))))?;
    reply_rx
        .recv()
        .map_err(|_| worker_unavailable_err(Some(Path::new(parsing_name))))?
}

fn load_icon_spec(icon_spec: &str) -> Result<RgbaImage, FsError> {
    let (reply_tx, reply_rx) = bounded(1);
    shell_image_worker()
        .send(ShellImageRequest::IconSpec {
            spec: icon_spec.to_owned(),
            reply: reply_tx,
        })
        .map_err(|_| worker_unavailable_err(Some(Path::new(icon_spec))))?;
    reply_rx
        .recv()
        .map_err(|_| worker_unavailable_err(Some(Path::new(icon_spec))))?
}

fn load_shell_thumbnail(
    path: &Path,
    edge_px: u32,
    flags: SIIGBF,
) -> Result<Option<RgbaImage>, FsError> {
    let (reply_tx, reply_rx) = bounded(1);
    shell_image_worker()
        .send(ShellImageRequest::Thumbnail {
            path: path.to_path_buf(),
            edge_px,
            flags,
            reply: reply_tx,
        })
        .map_err(|_| worker_unavailable_err(Some(path)))?;
    reply_rx
        .recv()
        .map_err(|_| worker_unavailable_err(Some(path)))?
}

fn load_ext_icon_on_sta(ext: &str, is_dir: bool) -> Result<RgbaImage, FsError> {
    let (dummy_name, attrs) = if is_dir {
        ("folder".to_owned(), FILE_ATTRIBUTE_DIRECTORY)
    } else {
        let trimmed = ext.trim_start_matches('.');
        if trimmed.is_empty() {
            ("file".to_owned(), FILE_ATTRIBUTE_NORMAL)
        } else {
            (format!("file.{trimmed}"), FILE_ATTRIBUTE_NORMAL)
        }
    };

    let mut wide: Vec<u16> = dummy_name.encode_utf16().collect();
    wide.push(0);

    let mut shfi = SHFILEINFOW::default();
    let cb_size = u32::try_from(size_of::<SHFILEINFOW>()).unwrap_or(0);

    #[expect(
        unsafe_code,
        reason = "Querying Shell file-type icon without touching disk via SHGFI_USEFILEATTRIBUTES"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `shfi` is zero-initialized with its exact byte
    // size passed in `cb_size`. Runs on the dedicated STA shell image worker thread.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&raw mut shfi),
            cb_size,
            SHGFI_ICON | SHGFI_USEFILEATTRIBUTES | SHGFI_LARGEICON,
        )
    };

    if res == 0 || shfi.hIcon.is_invalid() {
        return Err(FsError::Win32 {
            api: "SHGetFileInfoW",
            code: last_win32_error(),
            path: None,
        });
    }

    let icon = IconGuard(shfi.hIcon);
    hicon_to_rgba(icon.0)
}

fn load_ext_icon_large_on_sta(ext: &str, is_dir: bool) -> Result<RgbaImage, FsError> {
    let (dummy_name, attrs) = if is_dir {
        ("folder".to_owned(), FILE_ATTRIBUTE_DIRECTORY)
    } else {
        let trimmed = ext.trim_start_matches('.');
        if trimmed.is_empty() {
            ("file".to_owned(), FILE_ATTRIBUTE_NORMAL)
        } else {
            (format!("file.{trimmed}"), FILE_ATTRIBUTE_NORMAL)
        }
    };

    let mut wide: Vec<u16> = dummy_name.encode_utf16().collect();
    wide.push(0);

    let mut shfi = SHFILEINFOW::default();
    let cb_size = u32::try_from(size_of::<SHFILEINFOW>()).unwrap_or(0);

    #[expect(
        unsafe_code,
        reason = "Querying Shell system image list index without touching disk"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `shfi` has exact size `cb_size`.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&raw mut shfi),
            cb_size,
            SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
        )
    };

    if res != 0 {
        for shil in [SHIL_JUMBO, SHIL_EXTRALARGE] {
            let shil_i32 = shil.cast_signed();
            #[expect(
                unsafe_code,
                reason = "Retrieving high-resolution Windows Shell IImageList via SHGetImageList"
            )]
            // SAFETY: Running on dedicated STA shell worker thread; `SHIL_*` is valid.
            if let Ok(image_list) = unsafe { SHGetImageList::<IImageList>(shil_i32) } {
                #[expect(
                    unsafe_code,
                    reason = "Extracting high-resolution HICON from Shell IImageList"
                )]
                // SAFETY: `image_list` is valid and `shfi.iIcon` came from `SHGetFileInfoW`.
                if let Ok(hicon) = unsafe { image_list.GetIcon(shfi.iIcon, ILD_TRANSPARENT.0) }
                    && !hicon.is_invalid()
                {
                    let guard = IconGuard(hicon);
                    if let Ok(img) = hicon_to_rgba(guard.0) {
                        return Ok(crop_jumbo_corner_if_small(img));
                    }
                }
            }
        }
    }

    load_ext_icon_on_sta(ext, is_dir)
}

/// Windows `SHIL_JUMBO` (256x256) places legacy 48x48 icons in the top-left corner with empty
/// transparent padding. Cropping to the occupied top-left square keeps legacy icons centered and
/// full-size while preserving native 256x256 Fluent icons untouched.
fn crop_jumbo_corner_if_small(img: RgbaImage) -> RgbaImage {
    if img.width < 128 || img.height < 128 {
        return img;
    }
    let w = img.width as usize;
    let h = img.height as usize;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..h {
        let row_start = y * w * 4;
        for x in 0..w {
            if img.pixels[row_start + x * 4 + 3] > 8 {
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    let used_edge = (max_x.max(max_y) + 1).max(32);
    if used_edge * 2 > w.min(h) {
        return img;
    }
    let crop_edge = used_edge.min(w).min(h);
    let mut cropped = Vec::with_capacity(crop_edge * crop_edge * 4);
    for y in 0..crop_edge {
        let start = y * w * 4;
        cropped.extend_from_slice(&img.pixels[start..start + crop_edge * 4]);
    }
    let edge_u32 = u32::try_from(crop_edge).unwrap_or(img.width);
    RgbaImage {
        width: edge_u32,
        height: edge_u32,
        pixels: Arc::from(cropped),
    }
}

fn load_path_icon_on_sta(path: &Path, flags: EntryFlags) -> Result<RgbaImage, FsError> {
    let siigbf = if flags.is_cloud_placeholder() {
        SIIGBF(SIIGBF_ICONONLY.0 | SIIGBF_INCACHEONLY.0 | SIIGBF_BIGGERSIZEOK.0)
    } else {
        SIIGBF(SIIGBF_ICONONLY.0 | SIIGBF_BIGGERSIZEOK.0)
    };

    if let Ok(Some(img)) = load_shell_thumbnail_on_sta(path, PER_FILE_ICON_EDGE_PX, siigbf) {
        return Ok(ensure_visible_alpha(img));
    }

    if !flags.is_cloud_placeholder()
        && let Ok(img) = load_path_hicon_on_sta(path)
    {
        return Ok(img);
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    load_ext_icon_on_sta(ext, false)
}

fn load_path_hicon_on_sta(path: &Path) -> Result<RgbaImage, FsError> {
    let wide = crate::ops::to_shell_wide_path(path)?;

    let mut shfi = SHFILEINFOW::default();
    let cb_size = u32::try_from(size_of::<SHFILEINFOW>()).unwrap_or(0);

    #[expect(
        unsafe_code,
        reason = "Querying per-file Shell icon via SHGetFileInfoW for an existing local path"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `shfi` is zero-initialized with exact byte size.
    // Runs on the dedicated STA shell image worker thread.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&raw mut shfi),
            cb_size,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };

    if res == 0 || shfi.hIcon.is_invalid() {
        return Err(FsError::Win32 {
            api: "SHGetFileInfoW",
            code: last_win32_error(),
            path: Some(path.to_path_buf()),
        });
    }

    let icon = IconGuard(shfi.hIcon);
    hicon_to_rgba(icon.0)
}

struct ShellPidlGuard(*mut ITEMIDLIST);

impl Drop for ShellPidlGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing SHParseDisplayName PIDL via CoTaskMemFree"
            )]
            // SAFETY: `self.0` was allocated by `SHParseDisplayName` and is freed once.
            unsafe {
                CoTaskMemFree(Some(self.0.cast()));
            }
        }
    }
}

fn load_shell_icon_on_sta(parsing_name: &str) -> Result<RgbaImage, FsError> {
    let mut wide: Vec<u16> = parsing_name.encode_utf16().collect();
    wide.push(0);

    // Primary: `IShellItemImageFactory::GetImage` with `SIIGBF_ICONONLY` renders native high-res
    // Windows 11 icons for Network devices, Media Servers, TVs, and Recycle Bin items.
    #[expect(
        unsafe_code,
        reason = "Binding virtual Shell parsing name to IShellItemImageFactory for icon extraction"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and runs on the dedicated STA worker thread.
    if let Ok(factory) = unsafe {
        SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wide.as_ptr()), None)
    } {
        let edge_i32 = i32::try_from(PER_FILE_ICON_EDGE_PX).unwrap_or(64);
        let size = SIZE {
            cx: edge_i32,
            cy: edge_i32,
        };
        let flags = SIIGBF(SIIGBF_ICONONLY.0 | SIIGBF_BIGGERSIZEOK.0);
        #[expect(
            unsafe_code,
            reason = "Extracting native Shell item icon via IShellItemImageFactory::GetImage"
        )]
        // SAFETY: `factory` is a valid COM interface pointer on this STA thread.
        if let Ok(hbm) = unsafe { factory.GetImage(size, flags) }
            && !hbm.is_invalid()
        {
            let guard = BitmapGuard(hbm);
            if let Ok((width, height, pixels)) = hbitmap_to_rgba_vec(guard.0) {
                return Ok(ensure_visible_alpha(RgbaImage {
                    width,
                    height,
                    pixels: Arc::from(pixels),
                }));
            }
        }
    }

    // Fallback: parse into a PIDL and query `SHGetFileInfoW(SHGFI_PIDL | SHGFI_ICON | SHGFI_LARGEICON)`.
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    #[expect(
        unsafe_code,
        reason = "Parsing virtual Shell parsing name into PIDL via SHParseDisplayName"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `pidl` receives an owned `ITEMIDLIST`.
    unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &raw mut pidl, 0, None) }.map_err(
        |err| FsError::Win32 {
            api: "SHParseDisplayName",
            code: err.code().0.cast_unsigned(),
            path: Some(PathBuf::from(parsing_name)),
        },
    )?;
    let pidl_guard = ShellPidlGuard(pidl);

    let mut shfi = SHFILEINFOW::default();
    let cb_size = u32::try_from(size_of::<SHFILEINFOW>()).unwrap_or(0);
    #[expect(
        unsafe_code,
        reason = "Extracting virtual Shell item HICON by PIDL via SHGetFileInfoW(SHGFI_PIDL)"
    )]
    #[expect(
        clippy::cast_ptr_alignment,
        reason = "Win32 SHGetFileInfoW(SHGFI_PIDL) takes a COM ITEMIDLIST pointer cast to PCWSTR"
    )]
    // SAFETY: `pidl_guard.0` is a valid PIDL and `SHGFI_PIDL` instructs `SHGetFileInfoW` to treat
    // `pszPath` as an `ITEMIDLIST` pointer without dereferencing it as aligned UTF-16.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(pidl_guard.0.cast_const().cast::<u16>()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&raw mut shfi),
            cb_size,
            SHGFI_PIDL | SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if res == 0 || shfi.hIcon.is_invalid() {
        return Err(FsError::Win32 {
            api: "SHGetFileInfoW(SHGFI_PIDL)",
            code: last_win32_error(),
            path: Some(PathBuf::from(parsing_name)),
        });
    }
    let icon = IconGuard(shfi.hIcon);
    hicon_to_rgba(icon.0)
}

fn expand_env_vars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push('%');
            out.push_str(after);
            return out;
        };
        let var_name = &after[..end];
        if !var_name.is_empty()
            && let Ok(val) = std::env::var(var_name)
        {
            out.push_str(&val);
        } else {
            out.push('%');
            out.push_str(var_name);
            out.push('%');
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Parses a Windows Registry icon specification such as `"\"C:\\...\\vlc.exe\",0"`,
/// `"C:\\...\\VSLauncher.exe,-105"`, `"%SystemRoot%\\system32\\cmd.exe"`, or `"wt.exe"` into
/// `(path_string, icon_index)`.
fn parse_icon_spec(raw: &str) -> Option<(String, i32)> {
    let expanded = expand_env_vars(raw.trim());
    let s = expanded.trim();
    if s.is_empty() {
        return None;
    }

    if let Some(after_quote) = s.strip_prefix('"') {
        if let Some(end_quote) = after_quote.find('"') {
            let path = after_quote[..end_quote].trim();
            if path.is_empty() {
                return None;
            }
            let tail = after_quote[end_quote + 1..].trim();
            let index = tail
                .strip_prefix(',')
                .and_then(|num| num.trim().parse::<i32>().ok())
                .unwrap_or(0);
            return Some((path.to_owned(), index));
        }
        let cleaned = after_quote.trim();
        return (!cleaned.is_empty()).then(|| (cleaned.to_owned(), 0));
    }

    if let Some(comma) = s.rfind(',') {
        let maybe_idx = s[comma + 1..].trim();
        if let Ok(index) = maybe_idx.parse::<i32>() {
            let path = s[..comma].trim().trim_matches('"');
            if !path.is_empty() {
                return Some((path.to_owned(), index));
            }
        }
    }

    Some((s.trim_matches('"').to_owned(), 0))
}

fn resolve_icon_file_path(raw_path: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(raw_path);
    if direct.is_file() {
        return Some(direct);
    }
    // Bare executable or DLL names (`cmd.exe`, `wt.exe`, `shell32.dll`) -> search System32,
    // Windows, WindowsApps, and PATH entries.
    if !raw_path.contains('\\') && !raw_path.contains('/') {
        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
            search_dirs.push(PathBuf::from(local_app).join(r"Microsoft\WindowsApps"));
        }
        if let Some(sys_root) = std::env::var_os("SystemRoot") {
            let root = PathBuf::from(sys_root);
            search_dirs.push(root.join("System32"));
            search_dirs.push(root);
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            search_dirs.extend(std::env::split_paths(&path_var));
        }
        let has_ext = Path::new(raw_path).extension().is_some();
        for dir in search_dirs {
            let candidate = dir.join(raw_path);
            if candidate.is_file() {
                return Some(candidate);
            }
            if !has_ext {
                let exe_cand = dir.join(format!("{raw_path}.exe"));
                if exe_cand.is_file() {
                    return Some(exe_cand);
                }
            }
        }
    }
    None
}

fn extract_icon_ex_on_sta(path: &Path, icon_index: i32) -> Result<RgbaImage, FsError> {
    let wide = crate::ops::to_shell_wide_path(path)?;
    let mut large_icon = HICON::default();
    let mut small_icon = HICON::default();

    #[expect(
        unsafe_code,
        reason = "Extracting native application/DLL resource icon via Win32 ExtractIconExW"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `large_icon` / `small_icon` are stack-allocated
    // `HICON` pointers owned and destroyed by `IconGuard` on return.
    let extracted = unsafe {
        ExtractIconExW(
            PCWSTR(wide.as_ptr()),
            icon_index,
            Some(&raw mut large_icon),
            Some(&raw mut small_icon),
            1,
        )
    };

    let large_guard = IconGuard(large_icon);
    let small_guard = IconGuard(small_icon);

    if extracted == 0 || extracted == u32::MAX {
        return Err(FsError::Win32 {
            api: "ExtractIconExW",
            code: last_win32_error(),
            path: Some(path.to_path_buf()),
        });
    }

    if !large_guard.0.is_invalid()
        && let Ok(img) = hicon_to_rgba(large_guard.0)
    {
        return Ok(img);
    }
    if !small_guard.0.is_invalid() {
        return hicon_to_rgba(small_guard.0);
    }

    Err(FsError::Win32 {
        api: "ExtractIconExW",
        code: last_win32_error(),
        path: Some(path.to_path_buf()),
    })
}

fn load_icon_spec_on_sta(icon_spec: &str) -> Result<RgbaImage, FsError> {
    let (raw_path, icon_index) =
        parse_icon_spec(icon_spec).ok_or_else(|| FsError::InvalidPath(PathBuf::from(icon_spec)))?;
    let resolved = resolve_icon_file_path(&raw_path)
        .ok_or_else(|| FsError::InvalidPath(PathBuf::from(&raw_path)))?;

    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let is_resource_lib = matches!(ext.as_deref(), Some("dll" | "mun" | "icl" | "ocx" | "cpl"));

    // Specific resource indices (`VSLauncher.exe,-105`, `shell32.dll,4`) and DLL resource libraries
    // must use `ExtractIconExW` first so we fetch the exact requested icon resource.
    if icon_index != 0 || is_resource_lib {
        if let Ok(img) = extract_icon_ex_on_sta(&resolved, icon_index) {
            return Ok(img);
        }
        return load_path_icon_on_sta(&resolved, EntryFlags::EMPTY);
    }

    // Default executable / `.ico` paths: prefer high-res `IShellItemImageFactory` (which also
    // resolves Store App Execution Aliases like `wt.exe`) and fall back to `ExtractIconExW`.
    if let Ok(img) = load_path_icon_on_sta(&resolved, EntryFlags::EMPTY) {
        return Ok(img);
    }
    extract_icon_ex_on_sta(&resolved, 0)
}

fn ensure_visible_alpha(img: RgbaImage) -> RgbaImage {
    let has_alpha = img.pixels.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
    if has_alpha {
        return img;
    }
    let mut pixels = img.pixels.to_vec();
    for px in pixels.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    RgbaImage {
        width: img.width,
        height: img.height,
        pixels: Arc::from(pixels),
    }
}

fn load_shell_thumbnail_on_sta(
    path: &Path,
    edge_px: u32,
    flags: SIIGBF,
) -> Result<Option<RgbaImage>, FsError> {
    let wide = crate::ops::to_shell_wide_path(path)?;

    #[expect(
        unsafe_code,
        reason = "Creating IShellItemImageFactory for thumbnail extraction"
    )]
    // SAFETY: `wide` is a NUL-terminated UTF-16 path produced by `to_shell_wide_path`.
    let factory: IShellItemImageFactory = unsafe {
        SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)
    }
    .map_err(|err| FsError::Win32 {
        api: "SHCreateItemFromParsingName",
        code: err.code().0.cast_unsigned(),
        path: Some(path.to_path_buf()),
    })?;

    let edge_i32 = i32::try_from(edge_px).unwrap_or(i32::MAX);
    let size = SIZE {
        cx: edge_i32,
        cy: edge_i32,
    };

    let cache_only = (flags.0 & SIIGBF_INCACHEONLY.0) != 0;
    #[expect(
        unsafe_code,
        reason = "Extracting shell thumbnail bitmap via IShellItemImageFactory::GetImage"
    )]
    // SAFETY: `factory` is a valid COM interface pointer initialized on this STA thread.
    let first_attempt = unsafe { factory.GetImage(size, flags) };

    let hbm = match first_attempt {
        Ok(hbm) => BitmapGuard(hbm),
        Err(err) if is_no_thumbnail_hresult(err.code()) => {
            if cache_only {
                return Ok(None);
            }
            // Some video codecs (e.g. MP4/HEVC/AV1) fail `SIIGBF_THUMBNAILONLY` at large edges
            // (512px) or return `WTS_E_EXTRACTIONPENDING` until queried at 256px / `RESIZETOFIT`.
            let retry_edge = edge_i32.min(256);
            let retry_size = SIZE {
                cx: retry_edge,
                cy: retry_edge,
            };
            let retry_flags = SIIGBF(SIIGBF_THUMBNAILONLY.0 | SIIGBF_RESIZETOFIT.0);
            #[expect(
                unsafe_code,
                reason = "Retrying shell thumbnail extraction at 256px RESIZETOFIT for video/media codecs"
            )]
            // SAFETY: `factory` is a valid COM interface pointer on this STA thread.
            let second = unsafe { factory.GetImage(retry_size, retry_flags) }.or_else(|_| {
                let fallback_flags = SIIGBF(SIIGBF_RESIZETOFIT.0);
                #[expect(
                    unsafe_code,
                    reason = "Final fallback shell thumbnail extraction with SIIGBF_RESIZETOFIT"
                )]
                // SAFETY: `factory` is a valid COM interface pointer on this STA thread.
                unsafe {
                    factory.GetImage(retry_size, fallback_flags)
                }
            });
            match second {
                Ok(hbm) => BitmapGuard(hbm),
                Err(_) => return Ok(None),
            }
        }
        Err(err) => {
            return Err(FsError::Win32 {
                api: "IShellItemImageFactory::GetImage",
                code: err.code().0.cast_unsigned(),
                path: Some(path.to_path_buf()),
            });
        }
    };

    if hbm.0.is_invalid() {
        return Ok(None);
    }

    let (width, height, pixels) = hbitmap_to_rgba_vec(hbm.0)?;
    Ok(Some(ensure_visible_alpha(RgbaImage {
        width,
        height,
        pixels: Arc::from(pixels),
    })))
}

const fn is_no_thumbnail_hresult(hr: HRESULT) -> bool {
    matches!(
        hr.0,
        WTS_E_EXTRACTIONPENDING_CODE
            | WTS_E_FAILEDEXTRACTION_CODE
            | STG_E_FILENOTFOUND_CODE
            | WIN32_FILE_NOT_FOUND_HR
            | E_PENDING_CODE
            | E_FAIL_CODE
            | E_NOTIMPL_CODE
    )
}

fn hicon_to_rgba(hicon: HICON) -> Result<RgbaImage, FsError> {
    let mut icon_info = ICONINFO::default();

    #[expect(
        unsafe_code,
        reason = "Extracting color and mask HBITMAPs from Win32 HICON"
    )]
    // SAFETY: `hicon` is a valid `HICON` and `icon_info` is a stack-allocated `ICONINFO`.
    unsafe { GetIconInfo(hicon, &raw mut icon_info) }.map_err(|err| FsError::Win32 {
        api: "GetIconInfo",
        code: err.code().0.cast_unsigned(),
        path: None,
    })?;

    let color_bm = BitmapGuard(icon_info.hbmColor);
    let mask_bm = BitmapGuard(icon_info.hbmMask);

    if color_bm.0.is_invalid() {
        if mask_bm.0.is_invalid() {
            return Err(FsError::Win32 {
                api: "GetIconInfo",
                code: 0,
                path: None,
            });
        }
        let (width, height, pixels) = hbitmap_to_rgba_vec(mask_bm.0)?;
        return Ok(RgbaImage {
            width,
            height,
            pixels: Arc::from(pixels),
        });
    }

    let (width, height, mut pixels) = hbitmap_to_rgba_vec(color_bm.0)?;
    let has_alpha = pixels.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
    if !has_alpha {
        if !mask_bm.0.is_invalid()
            && let Ok((mask_w, mask_h, mask_pixels)) = hbitmap_to_rgba_vec(mask_bm.0)
            && mask_w == width
            && mask_h >= height
        {
            for (dst, src) in pixels
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(mask_pixels.as_chunks::<4>().0.iter())
            {
                dst[3] = if src[0] == 0 { 255 } else { 0 };
            }
        } else {
            for px in pixels.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
    }

    Ok(RgbaImage {
        width,
        height,
        pixels: Arc::from(pixels),
    })
}

fn hbitmap_to_rgba_vec(hbm: HBITMAP) -> Result<(u32, u32, Vec<u8>), FsError> {
    let mut bmp = BITMAP::default();
    let bmp_size = i32::try_from(size_of::<BITMAP>()).unwrap_or(0);

    #[expect(unsafe_code, reason = "Querying HBITMAP dimensions via GetObjectW")]
    // SAFETY: `hbm` is a valid `HBITMAP` and `bmp` has exact size `bmp_size`.
    let written = unsafe { GetObjectW(HGDIOBJ(hbm.0), bmp_size, Some((&raw mut bmp).cast())) };
    if written == 0 || bmp.bmWidth <= 0 || bmp.bmHeight == 0 {
        return Err(FsError::Win32 {
            api: "GetObjectW",
            code: last_win32_error(),
            path: None,
        });
    }

    let width = u32::try_from(bmp.bmWidth).map_err(|_| FsError::Win32 {
        api: "GetObjectW",
        code: 0,
        path: None,
    })?;
    let height = bmp.bmHeight.unsigned_abs();
    let height_i32 = i32::try_from(height).map_err(|_| FsError::Win32 {
        api: "GetObjectW",
        code: 0,
        path: None,
    })?;

    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or(FsError::Win32 {
            api: "GetDIBits",
            code: 0,
            path: None,
        })?;
    let byte_len = pixel_count.checked_mul(4).ok_or(FsError::Win32 {
        api: "GetDIBits",
        code: 0,
        path: None,
    })?;

    let mut pixels = vec![0_u8; byte_len];
    let dc = DcGuard::create_compatible()?;

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0);
    bmi.bmiHeader.biWidth = bmp.bmWidth;
    // Negative height requests a top-down DIB so row 0 is the top of the image.
    bmi.bmiHeader.biHeight = -height_i32;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;

    #[expect(unsafe_code, reason = "Reading 32-bit BGRA pixels via GetDIBits")]
    // SAFETY: `dc.0` is a valid memory DC, `hbm` is a valid bitmap, `pixels` is sized for
    // `width * height * 4` bytes matching `bmi`, and `bmi` is properly initialized.
    let scanlines = unsafe {
        GetDIBits(
            dc.0,
            hbm,
            0,
            height,
            Some(pixels.as_mut_ptr().cast::<c_void>()),
            &raw mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if scanlines == 0 {
        return Err(FsError::Win32 {
            api: "GetDIBits",
            code: last_win32_error(),
            path: None,
        });
    }

    // Convert BGRA -> RGBA in place.
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }

    Ok((width, height, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExtInterner;

    fn synthetic_image(width: u32, height: u32) -> RgbaImage {
        let len = (width as usize) * (height as usize) * 4;
        RgbaImage {
            width,
            height,
            pixels: Arc::from(vec![0xFF_u8; len]),
        }
    }

    mod thumbnail_cache {
        use super::*;

        #[test]
        fn evicts_lru_entries_when_byte_budget_exceeded() {
            const BUDGET: usize = 1_048_576; // 1 MiB
            let cache = ThumbnailCache::new(BUDGET);

            // 400 * 400 * 4 = 640,000 bytes each; two entries = 1,280,000 > 1 MiB.
            let img1 = synthetic_image(400, 400);
            let img2 = synthetic_image(400, 400);
            let p1 = PathBuf::from(r"C:\test\oldest.png");
            let p2 = PathBuf::from(r"C:\test\newest.png");

            cache.insert_synthetic(p1.clone(), 128, img1);
            cache.insert_synthetic(p2.clone(), 128, img2);
            cache.evict_to_budget();

            assert!(
                cache.current_bytes() <= BUDGET,
                "cache exceeded budget: {} > {}",
                cache.current_bytes(),
                BUDGET
            );
            assert!(
                !cache.contains_key(&p1, 128),
                "oldest entry should be evicted"
            );
            assert!(cache.contains_key(&p2, 128), "newest entry should remain");
        }

        #[test]
        fn selects_incacheonly_flag_for_cloud_placeholders() {
            let cloud_flags = thumbnail_flags_for(EntryFlags::CLOUD_PLACEHOLDER);
            assert_ne!(
                cloud_flags.0 & SIIGBF_INCACHEONLY.0,
                0,
                "cloud placeholders must set SIIGBF_INCACHEONLY"
            );

            let local_flags = thumbnail_flags_for(EntryFlags::ARCHIVE);
            assert_eq!(
                local_flags.0 & SIIGBF_INCACHEONLY.0,
                0,
                "normal local files should not restrict to cache-only"
            );
            assert_eq!(
                local_flags.0,
                SIIGBF_THUMBNAILONLY.0 | SIIGBF_BIGGERSIZEOK.0
            );
        }

        #[test]
        fn rejects_empty_path_and_returns_none_for_zero_edge() {
            let cache = ThumbnailCache::default();
            assert!(matches!(
                cache.get_or_load(Path::new(""), EntryFlags::EMPTY, 64),
                Err(FsError::InvalidPath(_))
            ));
            assert!(matches!(
                cache.get_or_load(
                    Path::new(r"C:\Windows\System32\notepad.exe"),
                    EntryFlags::EMPTY,
                    0
                ),
                Ok(None)
            ));
        }

        #[test]
        fn uncached_cloud_placeholder_returns_none_without_error() {
            let dir = match tempfile::tempdir() {
                Ok(d) => d,
                Err(err) => panic!("tempdir failed: {err}"),
            };
            let file_path = dir.path().join("cloud-only.txt");
            if let Err(err) = std::fs::write(&file_path, b"stub") {
                panic!("write failed: {err}");
            }

            let cache = ThumbnailCache::default();
            let result = cache.get_or_load(&file_path, EntryFlags::CLOUD_PLACEHOLDER, 128);
            assert!(
                matches!(result, Ok(None)),
                "uncached cloud placeholder should return Ok(None), got {result:?}"
            );
        }
    }

    mod icon_cache {
        use super::*;

        #[test]
        fn loads_windows_directory_and_txt_icons_within_budget() {
            let interner = ExtInterner::new();
            let cache = IconCache::default();

            let dir_icon = match cache.get_or_load_ext(ExtId::NONE, "", true) {
                Ok(img) => img,
                Err(err) => panic!("failed to load directory icon: {err}"),
            };
            assert!(dir_icon.width > 0 && dir_icon.height > 0);
            assert_eq!(
                dir_icon.byte_len(),
                (dir_icon.width as usize) * (dir_icon.height as usize) * 4
            );

            let txt_id = interner.intern("txt");
            let txt_icon = match cache.get_or_load_ext(txt_id, "txt", false) {
                Ok(img) => img,
                Err(err) => panic!("failed to load .txt icon: {err}"),
            };
            assert!(txt_icon.width > 0 && txt_icon.height > 0);
            assert_eq!(
                txt_icon.byte_len(),
                (txt_icon.width as usize) * (txt_icon.height as usize) * 4
            );

            assert!(cache.current_bytes() > 0);
            assert!(cache.current_bytes() <= DEFAULT_ICON_CACHE_BYTES);
        }

        #[test]
        fn recognizes_per_file_icon_extensions_case_insensitively() {
            assert!(is_per_file_icon_ext("lnk"));
            assert!(is_per_file_icon_ext(".LNK"));
            assert!(is_per_file_icon_ext("EXE"));
            assert!(is_per_file_icon_ext("ico"));
            assert!(is_per_file_icon_ext("url"));
            assert!(!is_per_file_icon_ext("txt"));
            assert!(!is_per_file_icon_ext("pdf"));
            assert!(!is_per_file_icon_ext(""));
        }

        #[test]
        fn loads_per_file_icon_for_windows_executable() {
            let cache = IconCache::default();
            let exe = Path::new(r"C:\Windows\explorer.exe");
            let icon = match cache.get_or_load_path(exe, EntryFlags::EMPTY) {
                Ok(img) => img,
                Err(err) => panic!("failed to load per-file icon: {err}"),
            };
            assert!(icon.width > 0 && icon.height > 0);
            assert_eq!(
                icon.byte_len(),
                (icon.width as usize) * (icon.height as usize) * 4
            );
            assert!(
                icon.pixels.as_chunks::<4>().0.iter().any(|px| px[3] != 0),
                "per-file icon must contain visible non-transparent pixels"
            );
        }

        #[test]
        fn loads_real_shortcut_icon_distinct_from_generic_extension_icon() {
            let candidates = [
                std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Desktop")),
                std::env::var_os("PUBLIC").map(|p| PathBuf::from(p).join("Desktop")),
                Some(PathBuf::from(
                    r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs",
                )),
            ];
            let lnk_paths: Vec<PathBuf> = candidates
                .into_iter()
                .flatten()
                .filter_map(|dir| std::fs::read_dir(dir).ok())
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")))
                .take(5)
                .collect();

            if lnk_paths.is_empty() {
                return;
            }

            let cache = IconCache::default();
            let generic = match cache.get_or_load_ext(ExtId::NONE, "lnk", false) {
                Ok(img) => img,
                Err(err) => panic!("failed to load generic .lnk icon: {err}"),
            };
            let mut distinct_count = 0usize;
            for lnk_path in &lnk_paths {
                let icon = match cache.get_or_load_path(lnk_path, EntryFlags::EMPTY) {
                    Ok(img) => img,
                    Err(err) => {
                        panic!("failed to load .lnk icon for {}: {err}", lnk_path.display())
                    }
                };
                assert!(icon.width >= 32 && icon.height >= 32);
                assert!(
                    icon.pixels.as_chunks::<4>().0.iter().any(|px| px[3] != 0),
                    "shortcut icon for {} must contain visible pixels",
                    lnk_path.display()
                );
                if icon.pixels != generic.pixels {
                    distinct_count += 1;
                }
            }
            assert!(
                distinct_count > 0,
                "at least one .lnk shortcut should resolve a distinct per-file icon"
            );
        }

        #[test]
        fn parses_registry_icon_specs_and_extracts_native_windows_app_icons() {
            assert_eq!(
                parse_icon_spec(r#""C:\Program Files\VideoLAN\VLC\vlc.exe",0"#),
                Some((r"C:\Program Files\VideoLAN\VLC\vlc.exe".to_owned(), 0))
            );
            assert_eq!(
                parse_icon_spec(
                    r"C:\Program Files (x86)\Common Files\Microsoft Shared\MSEnv\VSLauncher.exe,-105"
                ),
                Some((
                    r"C:\Program Files (x86)\Common Files\Microsoft Shared\MSEnv\VSLauncher.exe"
                        .to_owned(),
                    -105
                ))
            );
            assert_eq!(
                parse_icon_spec(r"C:\Windows\System32\cmd.exe"),
                Some((r"C:\Windows\System32\cmd.exe".to_owned(), 0))
            );

            let cache = IconCache::default();
            let cmd_icon = match cache.get_or_load_icon_spec(r"C:\Windows\System32\cmd.exe") {
                Ok(img) => img,
                Err(err) => panic!("failed to extract cmd.exe icon: {err}"),
            };
            assert!(cmd_icon.width >= 16 && cmd_icon.height >= 16);
            assert!(
                cmd_icon
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] != 0),
                "extracted app icon must contain visible pixels"
            );

            let ps_icon = match cache.get_or_load_icon_spec(
                r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe,0",
            ) {
                Ok(img) => img,
                Err(err) => panic!("failed to extract powershell.exe icon: {err}"),
            };
            assert!(ps_icon.width >= 16 && ps_icon.height >= 16);
        }
    }
}
