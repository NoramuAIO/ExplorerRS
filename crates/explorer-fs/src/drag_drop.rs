//! Win32 OLE `IDropTarget` (`CF_HDROP`) and `DoDragDrop` bridge for `ExplorerRS`.

use std::ffi::{OsString, c_void};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_INVALIDARG,
    E_NOTIMPL, GlobalFree, HGLOBAL, HWND, POINTL, S_OK,
};
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC,
    STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
    DoDragDrop, IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl, OleInitialize,
    OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{
    MK_CONTROL, MK_LBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS,
};
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::core::{BOOL, HRESULT, Ref, Result as WinResult, implement};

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

    /// Starts an outbound Win32 `DoDragDrop` operation for `paths` (`CF_HDROP`).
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

        #[expect(
            unsafe_code,
            reason = "Initializing OLE before calling DoDragDrop on the current STA thread"
        )]
        // SAFETY: `OleInitialize(None)` is safe to call on an STA thread.
        let ole_hr = unsafe { OleInitialize(None) };
        let _ole_guard = OleInitGuard(ole_hr.is_ok());

        let hglobal = build_hdrop_hglobal(paths)?;
        let data_object: IDataObject = com_impl::FileDataObject::new(hglobal).into();
        let drop_source: IDropSource = com_impl::FileDropSource.into();

        let mut effect = DROPEFFECT_NONE;
        let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;

        #[expect(
            unsafe_code,
            reason = "Executing Win32 DoDragDrop for outbound CF_HDROP file drag"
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
        BOOL, CF_HDROP, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
        DROPEFFECT, DROPEFFECT_NONE, DV_E_FORMATETC, DropEffect, DropSink, E_INVALIDARG, E_NOTIMPL,
        FORMATETC, GlobalFree, HGLOBAL, HRESULT, IAdviseSink, IDataObject, IDataObject_Impl,
        IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl, IEnumFORMATETC, MK_LBUTTON,
        MODIFIERKEYS_FLAGS, POINTL, Ref, S_OK, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL, WinResult,
        choose_drop_effect, data_object_has_hdrop, duplicate_hglobal, extract_hdrop_paths,
        implement,
    };
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[implement(IDropTarget)]
    pub(super) struct FileDropTarget {
        pub(super) sink: Arc<dyn DropSink>,
        pub(super) accepts: AtomicBool,
    }

    impl IDropTarget_Impl for FileDropTarget_Impl {
        fn DragEnter(
            &self,
            pdataobj: Ref<'_, IDataObject>,
            grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            let accepts = pdataobj.as_ref().is_some_and(data_object_has_hdrop);
            self.accepts.store(accepts, Ordering::Release);
            let effect = if accepts {
                choose_drop_effect(grfkeystate, pdweffect)
            } else {
                DROPEFFECT_NONE
            };
            if !pdweffect.is_null() {
                // SAFETY: `pdweffect` was checked non-null and is provided by OLE `DragEnter`.
                unsafe { *pdweffect = effect };
            }
            self.sink.on_drag_over(accepts);
            Ok(())
        }

        fn DragOver(
            &self,
            grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            let effect = if self.accepts.load(Ordering::Acquire) {
                choose_drop_effect(grfkeystate, pdweffect)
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

            let effect = choose_drop_effect(grfkeystate, pdweffect);
            let paths = extract_hdrop_paths(data_obj);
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
            let _ = dwdirection;
            Err(E_NOTIMPL.into())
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

fn choose_drop_effect(grfkeystate: MODIFIERKEYS_FLAGS, pdweffect: *const DROPEFFECT) -> DROPEFFECT {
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
    } else if (grfkeystate.0 & MK_SHIFT.0) != 0 && (allowed.0 & DROPEFFECT_MOVE.0) != 0 {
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

fn data_object_has_hdrop(data_obj: &IDataObject) -> bool {
    let fmt = cf_hdrop_formatetc();
    #[expect(unsafe_code, reason = "Querying IDataObject for CF_HDROP availability")]
    // SAFETY: `fmt` is a stack-allocated `FORMATETC` for `CF_HDROP`.
    let hr = unsafe { data_obj.QueryGetData(&raw const fmt) };
    hr.is_ok()
}

fn extract_hdrop_paths(data_obj: &IDataObject) -> Vec<PathBuf> {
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

fn build_hdrop_hglobal(paths: &[PathBuf]) -> Result<HGLOBAL, FsError> {
    let mut wide_paths: Vec<u16> = Vec::new();
    for path in paths {
        wide_paths.extend(path.as_os_str().encode_wide());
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
    use windows::Win32::System::Memory::GlobalSize;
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
}
