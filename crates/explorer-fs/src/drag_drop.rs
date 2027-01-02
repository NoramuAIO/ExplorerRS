//! Win32 OLE `IDropTarget` (`CF_HDROP`) and `DoDragDrop` bridge for `ExplorerRS`.

use std::ffi::{OsString, c_void};
use std::fs::{self, File};
use std::io::Write as _;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_INVALIDARG,
    E_NOTIMPL, GlobalFree, HGLOBAL, HWND, POINTL, S_OK,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::System::Com::{
    CoTaskMemFree, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
    IDataObject_Impl, IEnumFORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
    DoDragDrop, IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl, OleInitialize,
    OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{
    MK_CONTROL, MK_LBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RWIN,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    DROPFILES, DragQueryFileW, FD_ATTRIBUTES, FILEDESCRIPTORW, FILEGROUPDESCRIPTORW, HDROP,
    ILFindLastID, IShellFolder, SHBindToParent, SHCreateStdEnumFmtEtc, SHParseDisplayName,
};
use windows::core::{BOOL, HRESULT, PCWSTR, Ref, Result as WinResult, implement, w};

use crate::FsError;

/// Resolved OLE drag-and-drop effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DropEffect {
    /// No drop accepted or operation cancelled.
    None,
    /// Copy dropped items to the destination.
    Copy,
    /// Move dropped items to the destination.
    Move,
    /// Create a link/shortcut to dropped items.
    Link,
}

impl DropEffect {
    const fn from_win32(effect: DROPEFFECT) -> Self {
        if (effect.0 & DROPEFFECT_MOVE.0) != 0 {
            Self::Move
        } else if (effect.0 & DROPEFFECT_COPY.0) != 0 {
            Self::Copy
        } else if (effect.0 & DROPEFFECT_LINK.0) != 0 {
            Self::Link
        } else {
            Self::None
        }
    }
}

/// Callback sink receiving OLE `IDropTarget` hover and drop events.
pub trait DropSink: Send + Sync + 'static {
    /// Called when an external drag enters or leaves the window (`active = true` / `false`).
    fn on_drag_over(&self, active: bool);

    /// Called when the user drops `CF_HDROP` filesystem paths onto the window.
    fn on_drop(&self, paths: Vec<PathBuf>, effect: DropEffect);

    /// Returns the active filesystem folder currently open in the target window, used to match
    /// Windows Explorer's same-volume Move vs. cross-volume Copy default drag semantics.
    fn active_destination(&self) -> Option<PathBuf> {
        None
    }
}

/// RAII registration guard that revokes an OLE drop target when dropped.
pub struct DropTargetRegistration {
    hwnd: HWND,
    ole_initialized: bool,
}

impl DropTargetRegistration {
    /// Returns the Win32 `HWND` value associated with this drop target.
    #[must_use]
    pub fn hwnd(&self) -> isize {
        self.hwnd.0 as isize
    }
}

impl Drop for DropTargetRegistration {
    fn drop(&mut self) {
        if !self.hwnd.is_invalid() {
            #[expect(
                unsafe_code,
                reason = "Revoking Win32 OLE IDropTarget registration on Drop"
            )]
            // SAFETY: `self.hwnd` was successfully registered with `RegisterDragDrop` in
            // `OleDragDropBridge::register_drop_target`.
            let _ = unsafe { RevokeDragDrop(self.hwnd) };
        }
        if self.ole_initialized {
            #[expect(
                unsafe_code,
                reason = "Balancing OleInitialize call made during drop target registration"
            )]
            // SAFETY: `ole_initialized` is only true when `OleInitialize` succeeded on this thread.
            unsafe {
                OleUninitialize();
            }
        }
    }
}

/// Bridge for Win32 OLE drag-and-drop (`IDropTarget` registration and `DoDragDrop` initiation).
#[derive(Debug, Default, Clone, Copy)]
pub struct OleDragDropBridge;

impl OleDragDropBridge {
    /// Registers an OLE `IDropTarget` accepting `CF_HDROP` file drops on `hwnd`.
    ///
    /// # Errors
    ///
    /// - Returns [`FsError::InvalidPath`] if `hwnd == 0`.
    /// - Returns [`FsError::Win32`] if `OleInitialize` or `RegisterDragDrop` fails.
    pub fn register_drop_target<S: DropSink>(
        hwnd: isize,
        sink: Arc<S>,
    ) -> Result<DropTargetRegistration, FsError> {
        if hwnd == 0 {
            return Err(FsError::InvalidPath(PathBuf::from("HWND(0)")));
        }
        let win_hwnd = HWND(hwnd as *mut c_void);

        #[expect(
            unsafe_code,
            reason = "Ensuring OLE is initialized on the UI thread before RegisterDragDrop"
        )]
        // SAFETY: `OleInitialize(None)` is safe to call on the STA UI thread.
        let ole_hr = unsafe { OleInitialize(None) };
        let ole_initialized = ole_hr.is_ok();

        let target: IDropTarget = com_impl::FileDropTarget {
            sink: sink as Arc<dyn DropSink>,
            accepts: AtomicBool::new(false),
            same_volume_default: AtomicBool::new(false),
            is_self_parent: AtomicBool::new(false),
        }
        .into();

        #[expect(
            unsafe_code,
            reason = "Revoking any prior IDropTarget (e.g., GPUI's default target) and registering ours"
        )]
        // SAFETY: `win_hwnd` is a non-null window handle and `target` is a valid `IDropTarget` COM object.
        unsafe {
            let _ = RevokeDragDrop(win_hwnd);
            RegisterDragDrop(win_hwnd, &target)
        }
        .map_err(|err| {
            if ole_initialized {
                // SAFETY: Balances the `OleInitialize` call above on registration failure.
                unsafe { OleUninitialize() };
            }
            FsError::Win32 {
                api: "RegisterDragDrop",
                code: err.code().0.cast_unsigned(),
                path: None,
            }
        })?;

        Ok(DropTargetRegistration {
            hwnd: win_hwnd,
            ole_initialized,
        })
    }

    /// Starts an outbound Win32 `DoDragDrop` operation for `paths` so files and folders can be
    /// dragged seamlessly from `ExplorerRS` into Windows Explorer, Desktop, Discord, browsers,
    /// editors, or archive tools.
    ///
    /// Releases any active GPUI Win32 mouse capture before entering OLE's modal drag loop, uses
    /// Windows Shell's authentic `IShellFolder::GetUIObjectOf(IDataObject)` whenever all paths
    /// share a parent folder (matching Windows Explorer's exact formats), and falls back to a
    /// standard `CF_HDROP` + `SHCreateStdEnumFmtEtc` `IDataObject` for multi-folder selections.
    ///
    /// Returns the resulting [`DropEffect`] (`Copy`, `Move`, `Link`, or `None` if cancelled).
    ///
    /// # Errors
    ///
    /// - Returns [`FsError::InvalidPath`] if `paths` is empty.
    /// - Returns [`FsError::Win32`] if `GlobalAlloc`, `OleInitialize`, or `DoDragDrop` fails.
    pub fn start_file_drag(paths: &[PathBuf]) -> Result<DropEffect, FsError> {
        if paths.is_empty() {
            return Err(FsError::InvalidPath(PathBuf::new()));
        }

        // Release any GPUI mouse capture so OLE's `DoDragDrop` modal loop can own mouse tracking.
        #[expect(
            unsafe_code,
            reason = "Releasing Win32 mouse capture and checking left-button state before DoDragDrop"
        )]
        let left_still_down = unsafe {
            let _ = ReleaseCapture();
            (GetAsyncKeyState(i32::from(VK_LBUTTON.0)).cast_unsigned() & 0x8000) != 0
        };
        if !left_still_down {
            return Ok(DropEffect::None);
        }

        #[expect(
            unsafe_code,
            reason = "Initializing OLE before calling DoDragDrop on the current STA thread"
        )]
        // SAFETY: `OleInitialize(None)` is safe to call on an STA thread.
        let ole_hr = unsafe { OleInitialize(None) };
        let _ole_guard = OleInitGuard(ole_hr.is_ok());

        let data_object: IDataObject = if let Some(shell_obj) = try_build_shell_data_object(paths) {
            shell_obj
        } else {
            let hglobal = build_hdrop_hglobal(paths)?;
            com_impl::FileDataObject::new(hglobal).into()
        };
        let drop_source: IDropSource = com_impl::FileDropSource.into();

        let mut effect = DROPEFFECT_NONE;
        let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;

        #[expect(
            unsafe_code,
            reason = "Executing Win32 DoDragDrop for outbound CF_HDROP/Shell file drag"
        )]
        // SAFETY: `data_object` and `drop_source` are valid COM interfaces and `effect` is a valid out-pointer.
        let hr = unsafe { DoDragDrop(&data_object, &drop_source, allowed, &raw mut effect) };

        if hr == DRAGDROP_S_DROP || hr == S_OK {
            Ok(DropEffect::from_win32(effect))
        } else if hr == DRAGDROP_S_CANCEL {
            Ok(DropEffect::None)
        } else {
            Err(FsError::Win32 {
                api: "DoDragDrop",
                code: hr.0.cast_unsigned(),
                path: None,
            })
        }
    }
}

struct OleInitGuard(bool);

/// Returns `true` while the physical `Alt` (`VK_MENU`) or Windows (`VK_LWIN`/`VK_RWIN`) key is
/// currently depressed, used to promote an in-progress drag to native Win32 OLE `DoDragDrop`
/// immediately before `Alt+Tab` / `Win+Tab` / `Win+D` switches focus away from `ExplorerRS`.
#[must_use]
pub fn is_alt_or_win_key_down() -> bool {
    #[expect(
        unsafe_code,
        reason = "Querying live Win32 Alt/Win key state via GetAsyncKeyState for Alt+Tab drag promotion"
    )]
    // SAFETY: `GetAsyncKeyState` is a pure read-only Win32 key-state query.
    unsafe {
        let alt = (GetAsyncKeyState(i32::from(VK_MENU.0)).cast_unsigned() & 0x8000) != 0;
        let lwin = (GetAsyncKeyState(i32::from(VK_LWIN.0)).cast_unsigned() & 0x8000) != 0;
        let rwin = (GetAsyncKeyState(i32::from(VK_RWIN.0)).cast_unsigned() & 0x8000) != 0;
        alt || lwin || rwin
    }
}

impl Drop for OleInitGuard {
    fn drop(&mut self) {
        if self.0 {
            #[expect(unsafe_code, reason = "Balancing OleInitialize on STA thread")]
            // SAFETY: `self.0` is true only when `OleInitialize` succeeded on this thread.
            unsafe {
                OleUninitialize();
            }
        }
    }
}

#[allow(unsafe_code, clippy::inline_always)]
mod com_impl {
    use super::{
        BOOL, CF_HDROP, DATADIR_GET, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP,
        DRAGDROP_S_USEDEFAULTCURSORS, DROPEFFECT, DROPEFFECT_NONE, DV_E_FORMATETC, DropEffect,
        DropSink, E_INVALIDARG, E_NOTIMPL, FORMATETC, GlobalFree, HGLOBAL, HRESULT, IAdviseSink,
        IDataObject, IDataObject_Impl, IDropSource, IDropSource_Impl, IDropTarget,
        IDropTarget_Impl, IEnumFORMATETC, MK_LBUTTON, MODIFIERKEYS_FLAGS, POINTL, Ref, S_OK,
        SHCreateStdEnumFmtEtc, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL, WinResult,
        cf_hdrop_formatetc, choose_drop_effect, data_object_has_files, duplicate_hglobal,
        extract_hdrop_paths, extract_virtual_files_from_data_object, implement, is_same_parent_all,
        paths_share_volume,
    };
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[implement(IDropTarget)]
    pub(super) struct FileDropTarget {
        pub(super) sink: Arc<dyn DropSink>,
        pub(super) accepts: AtomicBool,
        pub(super) same_volume_default: AtomicBool,
        pub(super) is_self_parent: AtomicBool,
    }

    impl IDropTarget_Impl for FileDropTarget_Impl {
        fn DragEnter(
            &self,
            pdataobj: Ref<'_, IDataObject>,
            grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            let dst_dir = self.sink.active_destination();
            let accepts = dst_dir.is_some() && pdataobj.as_ref().is_some_and(data_object_has_files);
            self.accepts.store(accepts, Ordering::Release);

            let (same_vol, self_parent) = if accepts
                && let Some(dst) = dst_dir.as_deref()
                && let Some(obj) = pdataobj.as_ref()
            {
                let paths = extract_hdrop_paths(obj);
                let same_v = paths
                    .first()
                    .is_some_and(|first| paths_share_volume(first, dst));
                let self_p = !paths.is_empty() && is_same_parent_all(&paths, dst);
                (same_v, self_p)
            } else {
                (false, false)
            };
            self.same_volume_default.store(same_vol, Ordering::Release);
            self.is_self_parent.store(self_parent, Ordering::Release);

            let effect = if accepts {
                choose_drop_effect(grfkeystate, pdweffect, same_vol, self_parent)
            } else {
                DROPEFFECT_NONE
            };
            if !pdweffect.is_null() {
                // SAFETY: `pdweffect` was checked non-null and is provided by OLE `DragEnter`.
                unsafe { *pdweffect = effect };
            }
            self.sink.on_drag_over(effect != DROPEFFECT_NONE);
            Ok(())
        }

        fn DragOver(
            &self,
            grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            let effect = if self.accepts.load(Ordering::Acquire) {
                choose_drop_effect(
                    grfkeystate,
                    pdweffect,
                    self.same_volume_default.load(Ordering::Acquire),
                    self.is_self_parent.load(Ordering::Acquire),
                )
            } else {
                DROPEFFECT_NONE
            };
            if !pdweffect.is_null() {
                // SAFETY: `pdweffect` was checked non-null and is provided by OLE `DragOver`.
                unsafe { *pdweffect = effect };
            }
            Ok(())
        }

        fn DragLeave(&self) -> WinResult<()> {
            self.accepts.store(false, Ordering::Release);
            self.sink.on_drag_over(false);
            Ok(())
        }

        fn Drop(
            &self,
            pdataobj: Ref<'_, IDataObject>,
            grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            let accepted = self.accepts.swap(false, Ordering::AcqRel);
            let same_vol = self.same_volume_default.load(Ordering::Acquire);
            let self_parent = self.is_self_parent.load(Ordering::Acquire);
            self.sink.on_drag_over(false);
            if !accepted {
                if !pdweffect.is_null() {
                    // SAFETY: `pdweffect` is non-null.
                    unsafe { *pdweffect = DROPEFFECT_NONE };
                }
                return Ok(());
            }
            let Some(data_obj) = pdataobj.as_ref() else {
                if !pdweffect.is_null() {
                    // SAFETY: `pdweffect` is non-null.
                    unsafe { *pdweffect = DROPEFFECT_NONE };
                }
                return Ok(());
            };

            let effect = choose_drop_effect(grfkeystate, pdweffect, same_vol, self_parent);
            if effect == DROPEFFECT_NONE {
                if !pdweffect.is_null() {
                    // SAFETY: `pdweffect` is non-null.
                    unsafe { *pdweffect = DROPEFFECT_NONE };
                }
                return Ok(());
            }
            let mut paths = extract_hdrop_paths(data_obj);
            if paths.is_empty() {
                paths = extract_virtual_files_from_data_object(data_obj);
            }
            if paths.is_empty() {
                if !pdweffect.is_null() {
                    // SAFETY: `pdweffect` is non-null.
                    unsafe { *pdweffect = DROPEFFECT_NONE };
                }
                return Ok(());
            }

            if !pdweffect.is_null() {
                // SAFETY: `pdweffect` is non-null.
                unsafe { *pdweffect = effect };
            }
            self.sink.on_drop(paths, DropEffect::from_win32(effect));
            Ok(())
        }
    }

    #[implement(IDropSource)]
    pub(super) struct FileDropSource;

    impl IDropSource_Impl for FileDropSource_Impl {
        fn QueryContinueDrag(
            &self,
            fescapepressed: BOOL,
            grfkeystate: MODIFIERKEYS_FLAGS,
        ) -> HRESULT {
            if fescapepressed.as_bool() {
                DRAGDROP_S_CANCEL
            } else if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
                DRAGDROP_S_DROP
            } else {
                S_OK
            }
        }

        fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    #[implement(IDataObject)]
    pub(super) struct FileDataObject {
        hglobal_addr: usize,
    }

    impl FileDataObject {
        pub(super) fn new(hglobal: HGLOBAL) -> Self {
            Self {
                hglobal_addr: hglobal.0 as usize,
            }
        }

        fn hglobal(&self) -> HGLOBAL {
            HGLOBAL(self.hglobal_addr as *mut c_void)
        }
    }

    impl Drop for FileDataObject {
        fn drop(&mut self) {
            let hglobal = self.hglobal();
            if !hglobal.is_invalid() {
                // SAFETY: `self.hglobal_addr` is owned by `FileDataObject` until transferred.
                let _ = unsafe { GlobalFree(Some(hglobal)) };
            }
        }
    }

    impl IDataObject_Impl for FileDataObject_Impl {
        fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
            if pformatetcin.is_null() {
                return Err(E_INVALIDARG.into());
            }
            // SAFETY: `pformatetcin` was checked non-null.
            let fmt = unsafe { &*pformatetcin };
            let tymed_hglobal = u32::try_from(TYMED_HGLOBAL.0).unwrap_or(1);
            if fmt.cfFormat != CF_HDROP.0 || (fmt.tymed & tymed_hglobal) == 0 {
                return Err(DV_E_FORMATETC.into());
            }

            // SAFETY: `self.hglobal()` is a valid global memory handle.
            let copy = unsafe { duplicate_hglobal(self.hglobal()) }.ok_or(E_INVALIDARG)?;
            Ok(STGMEDIUM {
                tymed: tymed_hglobal,
                u: STGMEDIUM_0 { hGlobal: copy },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            })
        }

        fn GetDataHere(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *mut STGMEDIUM,
        ) -> WinResult<()> {
            Err(E_NOTIMPL.into())
        }

        fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
            if pformatetc.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `pformatetc` was checked non-null.
            let fmt = unsafe { &*pformatetc };
            let tymed_hglobal = u32::try_from(TYMED_HGLOBAL.0).unwrap_or(1);
            if fmt.cfFormat == CF_HDROP.0 && (fmt.tymed & tymed_hglobal) != 0 {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        }

        fn GetCanonicalFormatEtc(
            &self,
            _pformatectin: *const FORMATETC,
            _pformatetcout: *mut FORMATETC,
        ) -> HRESULT {
            E_NOTIMPL
        }

        fn SetData(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *const STGMEDIUM,
            _frelease: BOOL,
        ) -> WinResult<()> {
            Err(E_NOTIMPL.into())
        }

        fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
            if dwdirection == u32::try_from(DATADIR_GET.0).unwrap_or(1) {
                let formats = [cf_hdrop_formatetc()];
                // SAFETY: `formats` is a valid stack slice of `FORMATETC`.
                unsafe { SHCreateStdEnumFmtEtc(&formats) }
            } else {
                Err(E_NOTIMPL.into())
            }
        }

        fn DAdvise(
            &self,
            _pformatetc: *const FORMATETC,
            _advf: u32,
            _padvsink: Ref<'_, IAdviseSink>,
        ) -> WinResult<u32> {
            Err(E_NOTIMPL.into())
        }

        fn DUnadvise(&self, _dwconnection: u32) -> WinResult<()> {
            Err(E_NOTIMPL.into())
        }

        fn EnumDAdvise(&self) -> WinResult<windows::Win32::System::Com::IEnumSTATDATA> {
            Err(E_NOTIMPL.into())
        }
    }
}

struct OwnedPidl(*mut ITEMIDLIST);

impl Drop for OwnedPidl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing SHParseDisplayName PIDL via CoTaskMemFree"
            )]
            // SAFETY: `self.0` was allocated by `SHParseDisplayName`.
            unsafe {
                CoTaskMemFree(Some(self.0.cast()));
            }
        }
    }
}

/// Builds Windows Shell's authentic `IDataObject` via `IShellFolder::GetUIObjectOf` when all
/// `paths` share a single parent directory (supporting `CF_HDROP`, `Shell IDList Array`,
/// `FileNameW`, async drop, and native Windows Explorer Move/Copy semantics).
fn try_build_shell_data_object(paths: &[PathBuf]) -> Option<IDataObject> {
    let first_norm = strip_extended_prefix(paths.first()?);
    let common_parent = first_norm.parent()?;
    let common_key = normalize_path_key(common_parent);

    let mut normalized = Vec::with_capacity(paths.len());
    for p in paths {
        let norm = strip_extended_prefix(p);
        let parent = norm.parent()?;
        if normalize_path_key(parent) != common_key {
            return None;
        }
        normalized.push(norm);
    }

    let mut pidls = Vec::with_capacity(normalized.len());
    for p in &normalized {
        let wide: Vec<u16> = p
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut raw: *mut ITEMIDLIST = std::ptr::null_mut();
        #[expect(
            unsafe_code,
            reason = "Parsing dragged filesystem path into PIDL for Windows Shell IDataObject"
        )]
        // SAFETY: `wide` is NUL-terminated UTF-16 and `raw` receives a COM-allocated PIDL.
        unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &raw mut raw, 0, None) }.ok()?;
        if raw.is_null() {
            return None;
        }
        pidls.push(OwnedPidl(raw));
    }

    let first_pidl = pidls.first()?.0.cast_const();
    #[expect(
        unsafe_code,
        reason = "Binding parent IShellFolder from full PIDL for GetUIObjectOf(IDataObject)"
    )]
    // SAFETY: `first_pidl` is a valid absolute PIDL alive for the duration of `pidls`.
    let parent_folder: IShellFolder = unsafe { SHBindToParent(first_pidl, None) }.ok()?;

    let child_pidls: Vec<*const ITEMIDLIST> = pidls
        .iter()
        .map(|pidl| {
            #[expect(
                unsafe_code,
                reason = "Extracting child relative PIDL via ILFindLastID"
            )]
            // SAFETY: `pidl.0` is a valid full PIDL alive across `GetUIObjectOf`.
            unsafe {
                ILFindLastID(pidl.0.cast_const()).cast_const()
            }
        })
        .collect();

    #[expect(
        unsafe_code,
        reason = "Requesting authentic Windows Shell IDataObject via IShellFolder::GetUIObjectOf"
    )]
    // SAFETY: `parent_folder` and every child PIDL (pointing into `pidls`) are valid.
    unsafe { parent_folder.GetUIObjectOf(HWND::default(), &child_pidls, None) }.ok()
}

fn strip_extended_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn normalize_path_key(path: &Path) -> String {
    let clean = strip_extended_prefix(path);
    let raw = clean.to_string_lossy().replace('/', "\\");
    let trimmed = raw.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{}\\", trimmed.to_ascii_lowercase())
    } else {
        trimmed.to_ascii_lowercase()
    }
}

fn volume_root_key(path: &Path) -> Option<String> {
    let clean = strip_extended_prefix(path);
    let raw = clean.to_string_lossy().replace('/', "\\");
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Some(raw[..2].to_ascii_lowercase());
    }
    if let Some(rest) = raw.strip_prefix(r"\\") {
        let mut parts = rest.split('\\');
        let server = parts.next()?;
        let share = parts.next()?;
        if !server.is_empty() && !share.is_empty() {
            return Some(format!(
                "\\\\{}\\{}",
                server.to_ascii_lowercase(),
                share.to_ascii_lowercase()
            ));
        }
    }
    None
}

fn paths_share_volume(a: &Path, b: &Path) -> bool {
    match (volume_root_key(a), volume_root_key(b)) {
        (Some(va), Some(vb)) => va == vb,
        _ => false,
    }
}

fn is_same_parent_all(srcs: &[PathBuf], dst_dir: &Path) -> bool {
    let dst_key = normalize_path_key(dst_dir);
    srcs.iter()
        .all(|s| s.parent().is_some_and(|p| normalize_path_key(p) == dst_key))
}

fn choose_drop_effect(
    grfkeystate: MODIFIERKEYS_FLAGS,
    pdweffect: *const DROPEFFECT,
    default_move: bool,
    is_self_parent: bool,
) -> DROPEFFECT {
    let allowed = if pdweffect.is_null() {
        DROPEFFECT_COPY | DROPEFFECT_MOVE
    } else {
        #[expect(
            unsafe_code,
            reason = "Reading allowed DROPEFFECT mask from COM pointer"
        )]
        // SAFETY: `pdweffect` was checked non-null.
        unsafe {
            *pdweffect
        }
    };

    if (grfkeystate.0 & MK_CONTROL.0) != 0 && (allowed.0 & DROPEFFECT_COPY.0) != 0 {
        DROPEFFECT_COPY
    } else if (grfkeystate.0 & MK_SHIFT.0) != 0
        && !is_self_parent
        && (allowed.0 & DROPEFFECT_MOVE.0) != 0
    {
        DROPEFFECT_MOVE
    } else if is_self_parent {
        DROPEFFECT_NONE
    } else if default_move && (allowed.0 & DROPEFFECT_MOVE.0) != 0 {
        DROPEFFECT_MOVE
    } else if (allowed.0 & DROPEFFECT_COPY.0) != 0 {
        DROPEFFECT_COPY
    } else if (allowed.0 & DROPEFFECT_MOVE.0) != 0 {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_NONE
    }
}

fn cf_hdrop_formatetc() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: u32::try_from(TYMED_HGLOBAL.0).unwrap_or(1),
    }
}

pub(crate) fn file_group_descriptor_w_format() -> u16 {
    static FORMAT_ID: OnceLock<u16> = OnceLock::new();
    *FORMAT_ID.get_or_init(|| {
        #[expect(
            unsafe_code,
            reason = "Registering standard Windows Shell FileGroupDescriptorW clipboard format"
        )]
        // SAFETY: Static NUL-terminated UTF-16 string literal.
        let id = unsafe { RegisterClipboardFormatW(w!("FileGroupDescriptorW")) };
        u16::try_from(id).unwrap_or(0)
    })
}

fn file_contents_format() -> u16 {
    static FORMAT_ID: OnceLock<u16> = OnceLock::new();
    *FORMAT_ID.get_or_init(|| {
        #[expect(
            unsafe_code,
            reason = "Registering standard Windows Shell FileContents clipboard format"
        )]
        // SAFETY: Static NUL-terminated UTF-16 string literal.
        let id = unsafe { RegisterClipboardFormatW(w!("FileContents")) };
        u16::try_from(id).unwrap_or(0)
    })
}

fn cf_file_group_descriptor_formatetc() -> FORMATETC {
    FORMATETC {
        cfFormat: file_group_descriptor_w_format(),
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: u32::try_from(TYMED_HGLOBAL.0).unwrap_or(1),
    }
}

fn data_object_has_files(data_obj: &IDataObject) -> bool {
    let hdrop_fmt = cf_hdrop_formatetc();
    #[expect(unsafe_code, reason = "Querying IDataObject for CF_HDROP availability")]
    // SAFETY: `hdrop_fmt` is a stack-allocated `FORMATETC` for `CF_HDROP`.
    if unsafe { data_obj.QueryGetData(&raw const hdrop_fmt) }.is_ok() {
        return true;
    }
    let fgd_fmt = cf_file_group_descriptor_formatetc();
    if fgd_fmt.cfFormat == 0 {
        return false;
    }
    #[expect(
        unsafe_code,
        reason = "Querying IDataObject for FileGroupDescriptorW virtual file availability"
    )]
    // SAFETY: `fgd_fmt` is a stack-allocated `FORMATETC` for `FileGroupDescriptorW`.
    unsafe { data_obj.QueryGetData(&raw const fgd_fmt) }.is_ok()
}

pub(crate) fn extract_hdrop_paths(data_obj: &IDataObject) -> Vec<PathBuf> {
    let fmt = cf_hdrop_formatetc();
    #[expect(unsafe_code, reason = "Extracting CF_HDROP STGMEDIUM from IDataObject")]
    // SAFETY: `fmt` is a valid `FORMATETC` and `GetData` initializes `medium` on success.
    let Ok(mut medium) = (unsafe { data_obj.GetData(&raw const fmt) }) else {
        return Vec::new();
    };

    let mut paths = Vec::new();
    #[expect(unsafe_code, reason = "Reading CF_HDROP file paths via DragQueryFileW")]
    // SAFETY: `medium.u.hGlobal` is a valid `HDROP` when `tymed == TYMED_HGLOBAL`.
    unsafe {
        if medium.tymed == u32::try_from(TYMED_HGLOBAL.0).unwrap_or(1) {
            let hdrop = HDROP(medium.u.hGlobal.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            for idx in 0..count {
                let len = DragQueryFileW(hdrop, idx, None);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; usize::try_from(len).unwrap_or(0) + 1];
                let copied = DragQueryFileW(hdrop, idx, Some(&mut buf));
                if copied > 0 {
                    let slice = &buf[..usize::try_from(copied).unwrap_or(0)];
                    paths.push(PathBuf::from(OsString::from_wide(slice)));
                }
            }
        }
        ReleaseStgMedium(&raw mut medium);
    }
    paths
}

/// Extracts virtual files provided via Windows Shell `FileGroupDescriptorW` + `FileContents`
/// (used by 7-Zip, `WinRAR`, Windows Explorer `.zip` folders, Outlook attachments, and MTP devices)
/// into a temporary staging directory and returns the top-level extracted paths.
pub(crate) fn extract_virtual_files_from_data_object(data_obj: &IDataObject) -> Vec<PathBuf> {
    let fgd_fmt = cf_file_group_descriptor_formatetc();
    let contents_cf = file_contents_format();
    if fgd_fmt.cfFormat == 0 || contents_cf == 0 {
        return Vec::new();
    }

    #[expect(
        unsafe_code,
        reason = "Reading FileGroupDescriptorW metadata from COM IDataObject"
    )]
    // SAFETY: `fgd_fmt` is a valid stack `FORMATETC`.
    let Ok(mut fgd_med) = (unsafe { data_obj.GetData(&raw const fgd_fmt) }) else {
        return Vec::new();
    };

    let descriptors = parse_file_group_descriptors(&fgd_med);
    #[expect(unsafe_code, reason = "Releasing FileGroupDescriptorW STGMEDIUM")]
    // SAFETY: `fgd_med` was returned by `IDataObject::GetData`.
    unsafe {
        ReleaseStgMedium(&raw mut fgd_med);
    }
    if descriptors.is_empty() {
        return Vec::new();
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let staging = std::env::temp_dir().join(format!("ExplorerRS_vdrop_{pid}_{stamp:x}"));
    if fs::create_dir_all(&staging).is_err() {
        return Vec::new();
    }

    let mut top_level: Vec<PathBuf> = Vec::new();
    let mut seen_top: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for (idx, (rel_path, is_dir)) in descriptors.into_iter().enumerate() {
        let Some(clean_rel) = sanitize_virtual_rel_path(&rel_path) else {
            continue;
        };
        let target = staging.join(&clean_rel);
        if let Some(first_comp) = clean_rel.components().next() {
            let root_item = staging.join(first_comp.as_os_str());
            if seen_top.insert(root_item.clone()) {
                top_level.push(root_item);
            }
        }

        if is_dir {
            let _ = fs::create_dir_all(&target);
            continue;
        }
        if let Some(parent) = target.parent()
            && fs::create_dir_all(parent).is_err()
        {
            continue;
        }
        let Ok(lindex) = i32::try_from(idx) else {
            continue;
        };
        let _ = write_virtual_file_content(data_obj, contents_cf, lindex, &target);
    }

    top_level.into_iter().filter(|p| p.exists()).collect()
}

fn parse_file_group_descriptors(med: &STGMEDIUM) -> Vec<(String, bool)> {
    if med.tymed != u32::try_from(TYMED_HGLOBAL.0).unwrap_or(1) {
        return Vec::new();
    }
    #[expect(
        unsafe_code,
        reason = "Locking FILEGROUPDESCRIPTORW HGLOBAL to read virtual file entries"
    )]
    // SAFETY: `med.tymed == TYMED_HGLOBAL`, so `med.u.hGlobal` is active.
    unsafe {
        let hglobal = med.u.hGlobal;
        let byte_size = GlobalSize(hglobal);
        if byte_size < size_of::<u32>() {
            return Vec::new();
        }
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            return Vec::new();
        }

        let mut out = Vec::new();
        let header = ptr.cast::<FILEGROUPDESCRIPTORW>();
        let count = (*header).cItems as usize;
        let items_base = std::ptr::addr_of!((*header).fgd).cast::<FILEDESCRIPTORW>();
        let items_offset = items_base.cast::<u8>().offset_from(ptr.cast::<u8>());
        let max_items = if items_offset >= 0 {
            byte_size.saturating_sub(items_offset.cast_unsigned()) / size_of::<FILEDESCRIPTORW>()
        } else {
            0
        };
        let safe_count = count.min(max_items);

        for i in 0..safe_count {
            let desc = std::ptr::read_unaligned(items_base.add(i));
            let name_slice = desc.cFileName;
            let nul = name_slice
                .iter()
                .position(|&u| u == 0)
                .unwrap_or(name_slice.len());
            let name = String::from_utf16_lossy(&name_slice[..nul]);
            let is_dir = (desc.dwFlags & u32::try_from(FD_ATTRIBUTES.0).unwrap_or(0)) != 0
                && (desc.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            if !name.is_empty() {
                out.push((name, is_dir));
            }
        }

        let _ = GlobalUnlock(hglobal);
        out
    }
}

fn write_virtual_file_content(
    data_obj: &IDataObject,
    contents_cf: u16,
    lindex: i32,
    dst: &Path,
) -> bool {
    let tymed_stream = u32::try_from(TYMED_ISTREAM.0).unwrap_or(4);
    let tymed_hglobal = u32::try_from(TYMED_HGLOBAL.0).unwrap_or(1);
    let fmt = FORMATETC {
        cfFormat: contents_cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex,
        tymed: tymed_stream | tymed_hglobal,
    };

    #[expect(
        unsafe_code,
        reason = "Requesting FileContents IStream or HGLOBAL from COM IDataObject"
    )]
    // SAFETY: `fmt` is a valid stack `FORMATETC` for `FileContents`.
    let Ok(mut med) = (unsafe { data_obj.GetData(&raw const fmt) }) else {
        return false;
    };

    let Ok(mut file) = File::create(dst) else {
        #[expect(
            unsafe_code,
            reason = "Releasing FileContents STGMEDIUM after File::create failure"
        )]
        // SAFETY: `med` was returned by `IDataObject::GetData`.
        unsafe {
            ReleaseStgMedium(&raw mut med);
        }
        return false;
    };

    let wrote_ok = if med.tymed == tymed_stream {
        #[expect(
            unsafe_code,
            reason = "Streaming FileContents COM IStream into staged destination file"
        )]
        // SAFETY: `med.tymed == TYMED_ISTREAM`, so `med.u.pstm` is active.
        unsafe {
            if let Some(stream) = (*med.u.pstm).as_ref() {
                let mut buf = vec![0_u8; 64 * 1024];
                let mut ok = true;
                loop {
                    let mut read_bytes = 0_u32;
                    let hr = stream.Read(
                        buf.as_mut_ptr().cast(),
                        u32::try_from(buf.len()).unwrap_or(65_536),
                        Some(&raw mut read_bytes),
                    );
                    if hr.is_err() {
                        ok = false;
                        break;
                    }
                    if read_bytes == 0 {
                        break;
                    }
                    if file.write_all(&buf[..read_bytes as usize]).is_err() {
                        ok = false;
                        break;
                    }
                }
                ok
            } else {
                false
            }
        }
    } else if med.tymed == tymed_hglobal {
        #[expect(
            unsafe_code,
            reason = "Writing FileContents HGLOBAL buffer into staged destination file"
        )]
        // SAFETY: `med.tymed == TYMED_HGLOBAL`, so `med.u.hGlobal` is active.
        unsafe {
            let hglobal = med.u.hGlobal;
            let len = GlobalSize(hglobal);
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                false
            } else {
                let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), len);
                let res = file.write_all(bytes).is_ok();
                let _ = GlobalUnlock(hglobal);
                res
            }
        }
    } else {
        false
    };

    #[expect(unsafe_code, reason = "Releasing FileContents STGMEDIUM")]
    // SAFETY: `med` was returned by `IDataObject::GetData`.
    unsafe {
        ReleaseStgMedium(&raw mut med);
    }
    wrote_ok
}

fn sanitize_virtual_rel_path(raw: &str) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in Path::new(&raw.replace('/', "\\")).components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.is_empty() || s.contains('\0') || s.contains(':') {
                    return None;
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn build_hdrop_hglobal(paths: &[PathBuf]) -> Result<HGLOBAL, FsError> {
    let mut wide_paths: Vec<u16> = Vec::new();
    for path in paths {
        let clean = strip_extended_prefix(path);
        wide_paths.extend(clean.as_os_str().encode_wide());
        wide_paths.push(0);
    }
    wide_paths.push(0);

    let header_bytes = size_of::<DROPFILES>();
    let payload_bytes = wide_paths.len().saturating_mul(size_of::<u16>());
    let total_bytes = header_bytes.saturating_add(payload_bytes);

    #[expect(
        unsafe_code,
        reason = "Allocating global memory block for CF_HDROP DROPFILES payload"
    )]
    // SAFETY: `GlobalAlloc` returns either a valid `HGLOBAL` or an error.
    let hglobal =
        unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes) }.map_err(|err| {
            FsError::Win32 {
                api: "GlobalAlloc",
                code: err.code().0.cast_unsigned(),
                path: None,
            }
        })?;

    #[expect(
        unsafe_code,
        reason = "Locking HGLOBAL to write DROPFILES header and UTF-16 paths"
    )]
    // SAFETY: `hglobal` was just allocated with `total_bytes` capacity.
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        #[expect(unsafe_code, reason = "Freeing HGLOBAL after GlobalLock failure")]
        // SAFETY: `hglobal` is owned and not yet transferred.
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(FsError::Win32 {
            api: "GlobalLock",
            code: 0,
            path: None,
        });
    }

    #[expect(
        unsafe_code,
        reason = "Populating DROPFILES header and UTF-16 path list in HGLOBAL"
    )]
    // SAFETY: `ptr` points to at least `header_bytes + payload_bytes` zeroed bytes.
    unsafe {
        let header = ptr.cast::<DROPFILES>();
        (*header).pFiles = u32::try_from(header_bytes).unwrap_or(20);
        (*header).fWide = BOOL::from(true);

        let dst = ptr.cast::<u8>().add(header_bytes);
        std::ptr::copy_nonoverlapping(wide_paths.as_ptr().cast::<u8>(), dst, payload_bytes);
        let _ = GlobalUnlock(hglobal);
    }

    Ok(hglobal)
}

#[expect(
    unsafe_code,
    reason = "Cloning an HGLOBAL buffer for IDataObject::GetData"
)]
unsafe fn duplicate_hglobal(src: HGLOBAL) -> Option<HGLOBAL> {
    // SAFETY: Caller guarantees `src` is a valid `HGLOBAL`.
    let size = unsafe { GlobalSize(src) };
    if size == 0 {
        return None;
    }
    // SAFETY: Allocating `size` bytes for the cloned handle.
    let dst = unsafe { GlobalAlloc(GMEM_MOVEABLE, size) }.ok()?;
    // SAFETY: Locking both handles for a non-overlapping byte copy.
    let src_ptr = unsafe { GlobalLock(src) };
    if src_ptr.is_null() {
        // SAFETY: `dst` is owned and unused.
        let _ = unsafe { GlobalFree(Some(dst)) };
        return None;
    }
    // SAFETY: Locking `dst` for writing.
    let dst_ptr = unsafe { GlobalLock(dst) };
    if dst_ptr.is_null() {
        // SAFETY: Balancing `GlobalLock(src)` and freeing `dst`.
        unsafe {
            let _ = GlobalUnlock(src);
            let _ = GlobalFree(Some(dst));
        }
        return None;
    }
    // SAFETY: Both pointers are valid for `size` bytes and do not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(src_ptr.cast::<u8>(), dst_ptr.cast::<u8>(), size);
        let _ = GlobalUnlock(src);
        let _ = GlobalUnlock(dst);
    }
    Some(dst)
}

/// Returns `true` while the physical Win32 primary mouse button (`VK_LBUTTON`) is held down.
///
/// Used by marquee drag selection to immediately cancel a stale rubber-band box if the button was
/// released outside the application window.
#[must_use]
pub fn is_left_mouse_button_down() -> bool {
    #[expect(
        unsafe_code,
        reason = "Querying physical left mouse button state via Win32 GetAsyncKeyState(VK_LBUTTON)"
    )]
    // SAFETY: `GetAsyncKeyState` takes a virtual key integer and has no pointer preconditions.
    let state = unsafe {
        windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(
            windows::Win32::UI::Input::KeyboardAndMouse::VK_LBUTTON.0,
        ))
    };
    state < 0
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use windows::Win32::Foundation::POINTL;
    use windows::Win32::System::Ole::{
        DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;

    use super::{DropEffect, DropSink, com_impl::FileDropTarget};

    struct NoopDropSink;

    impl DropSink for NoopDropSink {
        fn on_drag_over(&self, _active: bool) {}
        fn on_drop(&self, _paths: Vec<PathBuf>, _effect: DropEffect) {}
    }

    #[test]
    fn drag_over_returns_dropeffect_none_when_drag_enter_rejected() {
        let target: IDropTarget = FileDropTarget {
            sink: Arc::new(NoopDropSink),
            accepts: AtomicBool::new(false),
            same_volume_default: AtomicBool::new(false),
            is_self_parent: AtomicBool::new(false),
        }
        .into();

        let mut effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
        #[expect(
            unsafe_code,
            reason = "Invoking IDropTarget::DragOver directly in unit test"
        )]
        // SAFETY: `target` is a valid `IDropTarget` COM object and `effect` is a valid out-pointer.
        let res = unsafe {
            target.DragOver(
                MODIFIERKEYS_FLAGS(0),
                POINTL { x: 10, y: 20 },
                &raw mut effect,
            )
        };
        assert!(res.is_ok());
        assert_eq!(effect, DROPEFFECT_NONE);
    }

    #[test]
    fn volume_and_drop_effect_match_windows_explorer_semantics() {
        use std::path::Path;
        use windows::Win32::System::SystemServices::{MK_CONTROL, MK_SHIFT};

        use super::{choose_drop_effect, is_same_parent_all, paths_share_volume};

        assert!(paths_share_volume(
            Path::new(r"C:\Users\Mustafa\Desktop\a.txt"),
            Path::new(r"C:\Users\Mustafa\Downloads")
        ));
        assert!(!paths_share_volume(
            Path::new(r"C:\Users\Mustafa\Desktop\a.txt"),
            Path::new(r"F:\Games")
        ));
        assert!(paths_share_volume(
            Path::new(r"\\wsl.localhost\Ubuntu\home\a.txt"),
            Path::new(r"\\wsl.localhost\ubuntu\tmp")
        ));
        assert!(is_same_parent_all(
            &[PathBuf::from(r"C:\Temp\a.txt")],
            Path::new(r"C:\Temp")
        ));

        let both = DROPEFFECT_COPY | DROPEFFECT_MOVE;
        // Same volume with no modifiers -> Move
        assert_eq!(
            choose_drop_effect(MODIFIERKEYS_FLAGS(0), &raw const both, true, false),
            DROPEFFECT_MOVE
        );
        // Cross volume with no modifiers -> Copy
        assert_eq!(
            choose_drop_effect(MODIFIERKEYS_FLAGS(0), &raw const both, false, false),
            DROPEFFECT_COPY
        );
        // Ctrl held on same volume -> Copy
        assert_eq!(
            choose_drop_effect(MK_CONTROL, &raw const both, true, false),
            DROPEFFECT_COPY
        );
        // Shift held across volumes -> Move
        assert_eq!(
            choose_drop_effect(MK_SHIFT, &raw const both, false, false),
            DROPEFFECT_MOVE
        );
        // Dropping onto same parent folder without Ctrl -> None
        assert_eq!(
            choose_drop_effect(MODIFIERKEYS_FLAGS(0), &raw const both, true, true),
            DROPEFFECT_NONE
        );
        // Dropping onto same parent folder WITH Ctrl -> Copy
        assert_eq!(
            choose_drop_effect(MK_CONTROL, &raw const both, true, true),
            DROPEFFECT_COPY
        );
    }
}
