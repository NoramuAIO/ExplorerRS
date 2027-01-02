//! Isolated out-of-process Windows shell helper binary hosting:
//! 1. Classic Windows Shell context menus (`explorer-shell-helper.exe`) in dark/light mode.
//! 2. Native Windows Properties dialogs (`explorer-shell-helper.exe --properties`) rendered in
//!    full Windows 11 dark mode via `uxtheme` + `DwmSetWindowAttribute` + `SetWinEventHook` +
//!    per-dialog dark brush subclassing.

#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::io::Read as _;
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

/// Request payload read from standard input to display a Windows shell context menu.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ShellMenuRequest {
    /// Owner window handle (`HWND` as `isize`).
    pub owner_hwnd: isize,
    /// Horizontal screen coordinate in physical pixels.
    pub screen_x: i32,
    /// Vertical screen coordinate in physical pixels.
    pub screen_y: i32,
    /// Target filesystem paths for the context menu.
    pub paths: Vec<PathBuf>,
    /// Optional dark-mode override matching the caller's Fluent 2 theme (`None` = follow Windows).
    #[serde(default)]
    pub dark_mode: Option<bool>,
}

/// Request payload read from standard input to display native Windows Properties in dark/light mode.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ShellPropertiesRequest {
    /// Owner window handle (`HWND` as `isize`).
    pub owner_hwnd: isize,
    /// Target filesystem path(s) to inspect in Windows Properties.
    pub paths: Vec<PathBuf>,
    /// Optional dark-mode override matching the caller's Fluent 2 theme (`None` = follow Windows).
    #[serde(default)]
    pub dark_mode: Option<bool>,
}

/// Parses a JSON-encoded [`ShellMenuRequest`] from standard input.
///
/// # Errors
///
/// Returns an error if `json` is not valid [`ShellMenuRequest`] JSON.
pub fn parse_request(json: &str) -> Result<ShellMenuRequest> {
    serde_json::from_str(json).context("failed to parse shell menu request JSON")
}

/// Parses a JSON-encoded [`ShellPropertiesRequest`] from standard input.
///
/// # Errors
///
/// Returns an error if `json` is not valid [`ShellPropertiesRequest`] JSON.
pub fn parse_properties_request(json: &str) -> Result<ShellPropertiesRequest> {
    serde_json::from_str(json).context("failed to parse shell properties request JSON")
}

/// Validates that `paths` is non-empty and that all paths share the same parent directory.
///
/// # Errors
///
/// Returns an error if `paths` is empty, any path has no parent directory, or paths do not share
/// the same parent directory.
pub fn validate_paths_share_parent(paths: &[PathBuf]) -> Result<PathBuf> {
    let Some(first) = paths.first() else {
        bail!("path list must not be empty");
    };

    let parent = first
        .parent()
        .with_context(|| format!("path has no parent directory: {}", first.display()))?;

    for path in &paths[1..] {
        let other_parent = path
            .parent()
            .with_context(|| format!("path has no parent directory: {}", path.display()))?;
        if other_parent != parent {
            bail!(
                "all paths must share the same parent directory (expected {}, got {})",
                parent.display(),
                other_parent.display()
            );
        }
    }

    Ok(parent.to_path_buf())
}

fn main() -> Result<()> {
    let is_properties_mode = std::env::args().skip(1).any(|a| a == "--properties");
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("failed to read request JSON from stdin")?;

    if is_properties_mode {
        let req = parse_properties_request(&input)?;
        if req.paths.is_empty() {
            bail!("properties path list must not be empty");
        }
        return win32::show_properties_dialog(&req);
    }

    let request = parse_request(&input)?;
    let parent_dir = validate_paths_share_parent(&request.paths)?;
    win32::show_context_menu(&request, &parent_dir)
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "Win32 COM, uxtheme, DWM, and dialog subclassing FFI"
)]
mod win32 {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use anyhow::{Context as _, Result};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        CreateSolidBrush, FillRect, HBRUSH, HDC, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME,
        RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, SetBkColor, SetBkMode, SetTextColor,
        TRANSPARENT,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::Controls::SetWindowTheme;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        CMF_EXPLORE, CMF_NORMAL, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, IContextMenu,
        IContextMenu2, IContextMenu3, ILFindLastID, IShellFolder, SEE_MASK_UNICODE, SHBindToParent,
        SHMultiFileProperties, SHOP_FILEPATH, SHObjectProperties, SHParseDisplayName,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
        DestroyWindow, DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, EnumChildWindows,
        EnumWindows, GWLP_USERDATA, GWLP_WNDPROC, GetClassNameW, GetClientRect, GetWindowLongPtrW,
        GetWindowThreadProcessId, HMENU, IsWindow, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW,
        PostMessageW, RegisterClassW, SW_SHOWNORMAL, SetForegroundWindow, SetWindowLongPtrW,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WINEVENT_OUTOFCONTEXT,
        WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC,
        WM_DRAWITEM, WM_ERASEBKGND, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WM_NCDESTROY,
        WM_NULL, WNDCLASSW, WNDPROC, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::{BOOL, Interface as _, PCSTR, PCWSTR, w};

    use super::{ShellMenuRequest, ShellPropertiesRequest};

    const CMD_ID_FIRST: u32 = 1;
    const CMD_ID_LAST: u32 = 0x7FFF;

    // Fluent 2 Dark charcoal palette for native Windows Properties dialogs (RGB in 0x00BBGGRR).
    const DARK_BG_COLOR: COLORREF = COLORREF(0x0024_1D1B); // #1B1D24
    const DARK_SURFACE_COLOR: COLORREF = COLORREF(0x002E_2522); // #22252E
    const DARK_TEXT_COLOR: COLORREF = COLORREF(0x00F6_F4F3); // #F3F4F6

    static DARK_BG_BRUSH: AtomicIsize = AtomicIsize::new(0);
    static DARK_SURFACE_BRUSH: AtomicIsize = AtomicIsize::new(0);
    static DARK_PROPS_ACTIVE: AtomicBool = AtomicBool::new(false);
    static SEEN_PROPS_WINDOW: AtomicBool = AtomicBool::new(false);
    static OPEN_PROPS_COUNT: AtomicUsize = AtomicUsize::new(0);

    fn orig_wndprocs() -> &'static Mutex<std::collections::HashMap<isize, isize>> {
        static MAP: OnceLock<Mutex<std::collections::HashMap<isize, isize>>> = OnceLock::new();
        MAP.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
    }

    struct OleInitGuard;

    impl OleInitGuard {
        fn new() -> Result<Self> {
            // SAFETY: Called once on the helper's main STA thread before any COM/Shell APIs.
            unsafe { OleInitialize(None) }.context("OleInitialize failed")?;
            Ok(Self)
        }
    }

    impl Drop for OleInitGuard {
        fn drop(&mut self) {
            // SAFETY: Balances the successful `OleInitialize` call in `OleInitGuard::new`.
            unsafe { OleUninitialize() };
        }
    }

    struct OwnedPidl(*mut ITEMIDLIST);

    impl OwnedPidl {
        fn from_path(path: &Path) -> Result<Self> {
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            // SAFETY: `wide` is null-terminated UTF-16 and `pidl` is a valid out-pointer.
            unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &raw mut pidl, 0, None) }
                .with_context(|| format!("SHParseDisplayName failed for {}", path.display()))?;
            Ok(Self(pidl))
        }

        const fn as_ptr(&self) -> *const ITEMIDLIST {
            self.0
        }
    }

    impl Drop for OwnedPidl {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `SHParseDisplayName` via COM task allocator.
                unsafe { CoTaskMemFree(Some(self.0.cast::<c_void>())) };
            }
        }
    }

    struct OwnedMenu(HMENU);

    impl Drop for OwnedMenu {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was created by `CreatePopupMenu` and is owned by this struct.
                let _ = unsafe { DestroyMenu(self.0) };
            }
        }
    }

    struct OwnedWindow(HWND);

    impl Drop for OwnedWindow {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Clear user data before destroying the window.
                unsafe {
                    SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(self.0);
                }
            }
        }
    }

    struct WinEventHookGuard(HWINEVENTHOOK);

    impl Drop for WinEventHookGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was returned by `SetWinEventHook`.
                let _ = unsafe { UnhookWinEvent(self.0) };
            }
        }
    }

    struct MenuHookState {
        cm2: Option<IContextMenu2>,
        cm3: Option<IContextMenu3>,
    }

    struct HookUserDataGuard(HWND);

    impl Drop for HookUserDataGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` (`helper_hwnd`) outlives this guard and `hook_state`.
            unsafe { SetWindowLongPtrW(self.0, GWLP_USERDATA, 0) };
        }
    }

    fn system_prefers_dark_mode() -> bool {
        let mut value: u32 = 1;
        let mut size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
        // SAFETY: `RegGetValueW` writes a DWORD into `value` when the key exists.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                w!("AppsUseLightTheme"),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast::<c_void>()),
                Some(&raw mut size),
            )
        };
        status.is_ok() && value == 0
    }

    fn apply_menu_dark_mode(helper_hwnd: HWND, dark_mode: bool) {
        type AllowDarkModeForWindowFn = unsafe extern "system" fn(HWND, i32) -> i32;
        type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
        type RefreshImmersiveColorPolicyStateFn = unsafe extern "system" fn();
        type FlushMenuThemesFn = unsafe extern "system" fn();

        // SAFETY: `uxtheme.dll` is a core Windows system DLL; ordinals 104/133/135/136 are the
        // standard Windows 10 1903+ / Windows 11 Win32 dark theme APIs.
        let Ok(uxtheme) = (unsafe { LoadLibraryW(w!("uxtheme.dll")) }) else {
            return;
        };
        if let Some(raw_fn) = unsafe { GetProcAddress(uxtheme, PCSTR(135usize as *const u8)) } {
            let set_preferred: SetPreferredAppModeFn = unsafe { std::mem::transmute(raw_fn) };
            let _ = unsafe { set_preferred(if dark_mode { 2 } else { 3 }) };
        }
        if let Some(raw_refresh) = unsafe { GetProcAddress(uxtheme, PCSTR(104usize as *const u8)) }
        {
            let refresh_policy: RefreshImmersiveColorPolicyStateFn =
                unsafe { std::mem::transmute(raw_refresh) };
            unsafe { refresh_policy() };
        }
        if !helper_hwnd.is_invalid()
            && let Some(raw_allow) =
                unsafe { GetProcAddress(uxtheme, PCSTR(133usize as *const u8)) }
        {
            let allow_wnd: AllowDarkModeForWindowFn = unsafe { std::mem::transmute(raw_allow) };
            let _ = unsafe { allow_wnd(helper_hwnd, i32::from(dark_mode)) };
        }
        if let Some(raw_flush) = unsafe { GetProcAddress(uxtheme, PCSTR(136usize as *const u8)) } {
            let flush_menus: FlushMenuThemesFn = unsafe { std::mem::transmute(raw_flush) };
            unsafe { flush_menus() };
        }
    }

    fn ensure_dark_brushes() {
        if DARK_BG_BRUSH.load(Ordering::Relaxed) == 0 {
            let bg = unsafe { CreateSolidBrush(DARK_BG_COLOR) };
            DARK_BG_BRUSH.store(bg.0 as isize, Ordering::Release);
        }
        if DARK_SURFACE_BRUSH.load(Ordering::Relaxed) == 0 {
            let surf = unsafe { CreateSolidBrush(DARK_SURFACE_COLOR) };
            DARK_SURFACE_BRUSH.store(surf.0 as isize, Ordering::Release);
        }
    }

    fn window_class_name(hwnd: HWND) -> String {
        let mut buf = [0_u16; 128];
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        if len <= 0 {
            return String::new();
        }
        #[allow(clippy::cast_sign_loss)]
        String::from_utf16_lossy(&buf[..len as usize])
    }

    fn apply_dark_to_window(hwnd: HWND) {
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return;
        }
        let class = window_class_name(hwnd);
        apply_menu_dark_mode(hwnd, true);

        let dark_val: i32 = 1;
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark_val).cast(),
                u32::try_from(std::mem::size_of::<i32>()).unwrap_or(4),
            )
        };

        match class.as_str() {
            "#32770" => {
                SEEN_PROPS_WINDOW.store(true, Ordering::Release);
                subclass_dialog_dark(hwnd);
                let _ = unsafe { SetWindowTheme(hwnd, w!("DarkMode_Explorer"), None) };
            }
            "ComboBox" => {
                let _ = unsafe { SetWindowTheme(hwnd, w!("DarkMode_CFD"), None) };
            }
            "SysTabControl32" => {
                // Disable light Aero theme bitmap on tab strip so it picks up the dark dialog background.
                let _ = unsafe { SetWindowTheme(hwnd, w!(""), w!("")) };
            }
            _ => {
                let _ = unsafe { SetWindowTheme(hwnd, w!("DarkMode_Explorer"), None) };
            }
        }

        let _ = unsafe { EnumChildWindows(Some(hwnd), Some(enum_dark_child_cb), LPARAM(0)) };
        let _ = unsafe {
            RedrawWindow(
                Some(hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW,
            )
        };
    }

    unsafe extern "system" fn enum_dark_child_cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        let class = window_class_name(hwnd);
        apply_menu_dark_mode(hwnd, true);
        match class.as_str() {
            "#32770" => {
                subclass_dialog_dark(hwnd);
                let _ = unsafe { SetWindowTheme(hwnd, w!("DarkMode_Explorer"), None) };
            }
            "ComboBox" => {
                let _ = unsafe { SetWindowTheme(hwnd, w!("DarkMode_CFD"), None) };
            }
            "SysTabControl32" => {
                let _ = unsafe { SetWindowTheme(hwnd, w!(""), w!("")) };
            }
            _ => {
                let _ = unsafe { SetWindowTheme(hwnd, w!("DarkMode_Explorer"), None) };
            }
        }
        BOOL(1)
    }

    fn subclass_dialog_dark(hwnd: HWND) {
        let key = hwnd.0 as isize;
        let Ok(mut map) = orig_wndprocs().lock() else {
            return;
        };
        if map.contains_key(&key) {
            return;
        }
        let prev = unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_WNDPROC,
                (dark_dialog_wnd_proc as *const () as usize).cast_signed(),
            )
        };
        if prev != 0 {
            map.insert(key, prev);
        }
    }

    unsafe extern "system" fn dark_dialog_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let key = hwnd.0 as isize;
        let orig = orig_wndprocs()
            .lock()
            .ok()
            .and_then(|m| m.get(&key).copied())
            .unwrap_or(0);

        match msg {
            WM_ERASEBKGND => {
                let hdc = HDC(wparam.0 as *mut c_void);
                let brush = HBRUSH(DARK_BG_BRUSH.load(Ordering::Acquire) as *mut c_void);
                if !hdc.is_invalid() && !brush.is_invalid() {
                    let mut rc = RECT::default();
                    if unsafe { GetClientRect(hwnd, &raw mut rc) }.is_ok() {
                        let _ = unsafe { FillRect(hdc, &raw const rc, brush) };
                        return LRESULT(1);
                    }
                }
            }
            WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let hdc = HDC(wparam.0 as *mut c_void);
                let brush_raw = DARK_BG_BRUSH.load(Ordering::Acquire);
                if !hdc.is_invalid() && brush_raw != 0 {
                    unsafe {
                        SetTextColor(hdc, DARK_TEXT_COLOR);
                        SetBkColor(hdc, DARK_BG_COLOR);
                        SetBkMode(hdc, TRANSPARENT);
                    }
                    return LRESULT(brush_raw);
                }
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                let hdc = HDC(wparam.0 as *mut c_void);
                let brush_raw = DARK_SURFACE_BRUSH.load(Ordering::Acquire);
                if !hdc.is_invalid() && brush_raw != 0 {
                    unsafe {
                        SetTextColor(hdc, DARK_TEXT_COLOR);
                        SetBkColor(hdc, DARK_SURFACE_COLOR);
                    }
                    return LRESULT(brush_raw);
                }
            }
            WM_NCDESTROY => {
                if let Ok(mut m) = orig_wndprocs().lock() {
                    m.remove(&key);
                }
            }
            _ => {}
        }

        if orig != 0 {
            let proc_fn: WNDPROC = unsafe { std::mem::transmute(orig) };
            unsafe { CallWindowProcW(proc_fn, hwnd, msg, wparam, lparam) }
        } else {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }

    unsafe extern "system" fn win_event_dark_cb(
        _hook: HWINEVENTHOOK,
        _event: u32,
        hwnd: HWND,
        id_object: i32,
        _id_child: i32,
        _thread: u32,
        _time: u32,
    ) {
        // `OBJID_WINDOW == 0`
        if id_object != 0 || hwnd.is_invalid() || !DARK_PROPS_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        apply_dark_to_window(hwnd);
    }

    unsafe extern "system" fn count_own_visible_dialogs_cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        let target_pid = unsafe { GetCurrentProcessId() };
        let mut pid = 0_u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        if pid == target_pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let class = window_class_name(hwnd);
            if class == "#32770" {
                OPEN_PROPS_COUNT.fetch_add(1, Ordering::Relaxed);
                if DARK_PROPS_ACTIVE.load(Ordering::Acquire) {
                    apply_dark_to_window(hwnd);
                }
            }
        }
        BOOL(1)
    }

    /// Launches the REAL native Windows Properties sheet for `request.paths` and themes it in
    /// dark mode while keeping the helper process alive until the user closes the Properties window.
    pub fn show_properties_dialog(request: &ShellPropertiesRequest) -> Result<()> {
        let use_dark = request.dark_mode.unwrap_or_else(system_prefers_dark_mode);
        apply_menu_dark_mode(HWND::default(), use_dark);
        let _ole = OleInitGuard::new()?;

        if use_dark {
            ensure_dark_brushes();
            DARK_PROPS_ACTIVE.store(true, Ordering::Release);
        }

        let pid = unsafe { GetCurrentProcessId() };
        let _hook = if use_dark {
            let h = unsafe {
                SetWinEventHook(
                    EVENT_OBJECT_CREATE,
                    EVENT_OBJECT_SHOW,
                    None,
                    Some(win_event_dark_cb),
                    pid,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            Some(WinEventHookGuard(h))
        } else {
            None
        };

        let owner = if request.owner_hwnd != 0 {
            Some(HWND(request.owner_hwnd as *mut c_void))
        } else {
            None
        };

        if request.paths.len() == 1 {
            let path = &request.paths[0];
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let ok = unsafe {
                SHObjectProperties(owner, SHOP_FILEPATH, PCWSTR(wide.as_ptr()), PCWSTR::null())
            };
            if !ok.as_bool() {
                anyhow::bail!("SHObjectProperties failed for {}", path.display());
            }
        } else {
            // Multiple selected items: open multi-file Windows Properties via IDataObject.
            let pidls: Vec<OwnedPidl> = request
                .paths
                .iter()
                .map(|p| OwnedPidl::from_path(p))
                .collect::<Result<Vec<_>>>()?;
            let first = pidls
                .first()
                .context("expected at least one path")?
                .as_ptr();
            let parent_folder: IShellFolder =
                unsafe { SHBindToParent(first, None) }.context("SHBindToParent failed")?;
            let children: Vec<*const ITEMIDLIST> = pidls
                .iter()
                .map(|p| unsafe { ILFindLastID(p.as_ptr()).cast_const() })
                .collect();
            let data_obj: windows::Win32::System::Com::IDataObject =
                unsafe { parent_folder.GetUIObjectOf(owner.unwrap_or_default(), &children, None) }
                    .context("GetUIObjectOf(IDataObject) failed")?;
            unsafe { SHMultiFileProperties(&data_obj, 0) }
                .context("SHMultiFileProperties failed")?;
        }

        // Pump messages and re-theme lazily-created property tabs until all `#32770` Properties
        // windows owned by this helper process have been closed by the user.
        let started = Instant::now();
        let mut msg = MSG::default();
        loop {
            while unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                let _ = unsafe { TranslateMessage(&raw const msg) };
                unsafe { DispatchMessageW(&raw const msg) };
            }

            OPEN_PROPS_COUNT.store(0, Ordering::Relaxed);
            let _ = unsafe { EnumWindows(Some(count_own_visible_dialogs_cb), LPARAM(0)) };
            let open_now = OPEN_PROPS_COUNT.load(Ordering::Relaxed);
            if open_now > 0 {
                SEEN_PROPS_WINDOW.store(true, Ordering::Release);
            } else if SEEN_PROPS_WINDOW.load(Ordering::Acquire)
                || started.elapsed() > Duration::from_secs(5)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        Ok(())
    }

    /// Displays the Windows shell context menu for `request.paths` and invokes the chosen command.
    pub fn show_context_menu(request: &ShellMenuRequest, _parent_dir: &Path) -> Result<()> {
        let use_dark = request.dark_mode.unwrap_or_else(system_prefers_dark_mode);
        apply_menu_dark_mode(HWND::default(), use_dark);

        let _ole = OleInitGuard::new()?;

        let helper_hwnd = create_helper_window(request.screen_x, request.screen_y)?;
        apply_menu_dark_mode(helper_hwnd.0, use_dark);
        let pidls: Vec<OwnedPidl> = request
            .paths
            .iter()
            .map(|p| OwnedPidl::from_path(p))
            .collect::<Result<Vec<_>>>()?;

        let first_pidl = pidls
            .first()
            .context("expected at least one parsed PIDL")?
            .as_ptr();

        // SAFETY: `first_pidl` is a valid full PIDL returned by `SHParseDisplayName`.
        let parent_folder: IShellFolder =
            unsafe { SHBindToParent(first_pidl, None) }.context("SHBindToParent failed")?;

        let child_pidls: Vec<*const ITEMIDLIST> = pidls
            .iter()
            .map(|pidl| {
                // SAFETY: `pidl.as_ptr()` is a valid full PIDL alive for the duration of `pidls`.
                unsafe { ILFindLastID(pidl.as_ptr()).cast_const() }
            })
            .collect();

        // SAFETY: `helper_hwnd.0` is a valid window and all `child_pidls` point into `pidls`.
        let context_menu: IContextMenu =
            unsafe { parent_folder.GetUIObjectOf(helper_hwnd.0, &child_pidls, None) }
                .context("IShellFolder::GetUIObjectOf(IContextMenu) failed")?;

        let hook_state = MenuHookState {
            cm2: context_menu.cast::<IContextMenu2>().ok(),
            cm3: context_menu.cast::<IContextMenu3>().ok(),
        };

        // SAFETY: `hook_state` outlives `hook_guard` and is cleared on any early return or unwind.
        unsafe {
            SetWindowLongPtrW(
                helper_hwnd.0,
                GWLP_USERDATA,
                (&raw const hook_state) as isize,
            );
        }
        let hook_guard = HookUserDataGuard(helper_hwnd.0);

        // SAFETY: Creating an empty popup menu on the STA UI thread.
        let hmenu = OwnedMenu(unsafe { CreatePopupMenu() }.context("CreatePopupMenu failed")?);

        // SAFETY: `hmenu.0` is a valid popup menu; command IDs are bounded to `[CMD_ID_FIRST, CMD_ID_LAST]`.
        unsafe {
            context_menu.QueryContextMenu(
                hmenu.0,
                0,
                CMD_ID_FIRST,
                CMD_ID_LAST,
                CMF_NORMAL | CMF_EXPLORE,
            )
        }
        .ok()
        .context("IContextMenu::QueryContextMenu failed")?;

        let owner_hwnd = if request.owner_hwnd != 0 {
            HWND(request.owner_hwnd as *mut c_void)
        } else {
            helper_hwnd.0
        };

        // SAFETY: Setting foreground on the helper window ensures `TrackPopupMenuEx` dismisses cleanly.
        let _ = unsafe { SetForegroundWindow(helper_hwnd.0) };

        // SAFETY: `hmenu.0` and `helper_hwnd.0` are valid; `TPM_RETURNCMD` returns the chosen ID.
        let selected_cmd = unsafe {
            TrackPopupMenuEx(
                hmenu.0,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                request.screen_x,
                request.screen_y,
                helper_hwnd.0,
                None,
            )
        };

        // SAFETY: Required by Win32 `TrackPopupMenuEx` documentation after `SetForegroundWindow`.
        let _ = unsafe { PostMessageW(Some(helper_hwnd.0), WM_NULL, WPARAM(0), LPARAM(0)) };

        drop(hook_guard);

        if selected_cmd.0 >= CMD_ID_FIRST.cast_signed() {
            let verb_offset = (selected_cmd.0.cast_unsigned() - CMD_ID_FIRST) as usize;
            let invoke_info = CMINVOKECOMMANDINFOEX {
                cbSize: u32::try_from(std::mem::size_of::<CMINVOKECOMMANDINFOEX>())
                    .context("CMINVOKECOMMANDINFOEX size exceeds u32")?,
                fMask: SEE_MASK_UNICODE,
                hwnd: owner_hwnd,
                lpVerb: PCSTR(verb_offset as *const u8),
                lpVerbW: PCWSTR(verb_offset as *const u16),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };

            // SAFETY: `CMINVOKECOMMANDINFOEX` has valid `cbSize`.
            unsafe {
                context_menu.InvokeCommand((&raw const invoke_info).cast::<CMINVOKECOMMANDINFO>())
            }
            .context("IContextMenu::InvokeCommand failed")?;
        }

        Ok(())
    }

    fn create_helper_window(screen_x: i32, screen_y: i32) -> Result<OwnedWindow> {
        let class_name = w!("ExplorerShellHelperMsgWnd");
        let hinstance = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW failed")?;

        let wnd_class = WNDCLASSW {
            lpfnWndProc: Some(helper_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };

        unsafe { RegisterClassW(&raw const wnd_class) };

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name,
                w!(""),
                WS_POPUP,
                screen_x,
                screen_y,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        }
        .context("CreateWindowExW(helper) failed")?;

        Ok(OwnedWindow(hwnd))
    }

    unsafe extern "system" fn helper_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if matches!(
            msg,
            WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
        ) {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const MenuHookState;
            if !ptr.is_null() {
                let state = unsafe { &*ptr };
                if let Some(cm3) = &state.cm3 {
                    let mut result = LRESULT(0);
                    if unsafe { cm3.HandleMenuMsg2(msg, wparam, lparam, Some(&raw mut result)) }
                        .is_ok()
                    {
                        return result;
                    }
                }
                if let Some(cm2) = &state.cm2
                    && unsafe { cm2.HandleMenuMsg(msg, wparam, lparam) }.is_ok()
                {
                    return LRESULT(0);
                }
            }
        }

        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod request_parser {
        use super::*;

        #[test]
        fn deserializes_turkish_unicode_paths_from_json() {
            let json = r#"{
                "owner_hwnd": 123456,
                "screen_x": 420,
                "screen_y": 310,
                "paths": [
                    "C:\\Kullanıcılar\\Mustafa\\Belgeler\\Örnek Dosya (şğüöçıİ).txt",
                    "C:\\Kullanıcılar\\Mustafa\\Belgeler\\İkinci_Rapor.pdf"
                ]
            }"#;

            let req = parse_request(json).expect("valid Turkish Unicode JSON should parse");
            assert_eq!(req.owner_hwnd, 123_456);
            assert_eq!(req.screen_x, 420);
            assert_eq!(req.screen_y, 310);
            assert_eq!(req.paths.len(), 2);
            assert_eq!(
                req.paths[0],
                PathBuf::from("C:\\Kullanıcılar\\Mustafa\\Belgeler\\Örnek Dosya (şğüöçıİ).txt")
            );
            assert_eq!(
                req.paths[1],
                PathBuf::from("C:\\Kullanıcılar\\Mustafa\\Belgeler\\İkinci_Rapor.pdf")
            );
        }

        #[test]
        fn rejects_empty_path_list() {
            let json = r#"{
                "owner_hwnd": 1,
                "screen_x": 0,
                "screen_y": 0,
                "paths": []
            }"#;

            let req = parse_request(json).expect("JSON with empty paths should deserialize");
            let err = validate_paths_share_parent(&req.paths)
                .expect_err("empty path list must be rejected");
            assert!(
                err.to_string().to_lowercase().contains("empty"),
                "unexpected error message: {err}"
            );
        }

        #[test]
        fn groups_sibling_paths_under_common_parent_directory() {
            let sibling_paths = vec![
                PathBuf::from("C:\\Projeler\\Örnek\\dosya_a.txt"),
                PathBuf::from("C:\\Projeler\\Örnek\\dosya_b.rs"),
            ];

            let parent = validate_paths_share_parent(&sibling_paths)
                .expect("sibling paths should share common parent");
            assert_eq!(parent, PathBuf::from("C:\\Projeler\\Örnek"));

            let mismatched_paths = vec![
                PathBuf::from("C:\\Projeler\\A\\dosya_a.txt"),
                PathBuf::from("C:\\Projeler\\B\\dosya_b.txt"),
            ];
            validate_paths_share_parent(&mismatched_paths)
                .expect_err("paths with different parents must be rejected");
        }

        #[test]
        fn parses_optional_dark_mode_override_and_properties_request() {
            let dark_json = r#"{
                "owner_hwnd": 42,
                "screen_x": 100,
                "screen_y": 200,
                "paths": ["C:\\Temp\\a.txt"],
                "dark_mode": true
            }"#;
            let dark_req = parse_request(dark_json).expect("dark_mode payload should parse");
            assert_eq!(dark_req.dark_mode, Some(true));

            let props_json = r#"{
                "owner_hwnd": 99,
                "paths": ["C:\\Temp\\demo"],
                "dark_mode": true
            }"#;
            let props_req =
                parse_properties_request(props_json).expect("properties payload should parse");
            assert_eq!(props_req.owner_hwnd, 99);
            assert_eq!(props_req.dark_mode, Some(true));
            assert_eq!(props_req.paths, vec![PathBuf::from("C:\\Temp\\demo")]);
        }
    }
}
