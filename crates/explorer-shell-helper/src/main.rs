//! Isolated out-of-process Windows shell context menu helper binary.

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

/// Parses a JSON-encoded [`ShellMenuRequest`] from standard input.
///
/// # Errors
///
/// Returns an error if `json` is not valid [`ShellMenuRequest`] JSON.
pub fn parse_request(json: &str) -> Result<ShellMenuRequest> {
    serde_json::from_str(json).context("failed to parse shell menu request JSON")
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
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("failed to read request JSON from stdin")?;

    let request = parse_request(&input)?;
    let parent_dir = validate_paths_share_parent(&request.paths)?;

    win32::show_context_menu(&request, &parent_dir)
}

#[cfg(windows)]
#[expect(unsafe_code, reason = "Win32 COM and HWND_MESSAGE FFI")]
mod win32 {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;

    use anyhow::{Context as _, Result};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        CMF_EXPLORE, CMF_NORMAL, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX, IContextMenu,
        IContextMenu2, IContextMenu3, ILFindLastID, IShellFolder, SEE_MASK_UNICODE, SHBindToParent,
        SHParseDisplayName,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        GWLP_USERDATA, GetWindowLongPtrW, HMENU, PostMessageW, RegisterClassW, SW_SHOWNORMAL,
        SetForegroundWindow, SetWindowLongPtrW, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
        WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WM_NULL, WNDCLASSW,
        WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::{Interface as _, PCSTR, PCWSTR, w};

    use super::ShellMenuRequest;

    const CMD_ID_FIRST: u32 = 1;
    const CMD_ID_LAST: u32 = 0x7FFF;

    /// RAII guard for STA OLE/COM initialization on the current thread.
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

    /// RAII wrapper for a shell-allocated `ITEMIDLIST`.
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

    /// RAII wrapper for a Win32 `HMENU`.
    struct OwnedMenu(HMENU);

    impl Drop for OwnedMenu {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was created by `CreatePopupMenu` and is owned by this struct.
                let _ = unsafe { DestroyMenu(self.0) };
            }
        }
    }

    /// RAII wrapper for the hidden message-only helper window.
    struct OwnedWindow(HWND);

    impl Drop for OwnedWindow {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Clear user data before destroying the window so `helper_wnd_proc` never
                // dereferences a dangling state pointer during teardown messages.
                unsafe {
                    SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(self.0);
                }
            }
        }
    }

    /// COM interfaces forwarded by `helper_wnd_proc` for owner-drawn and dynamic submenus.
    struct MenuHookState {
        cm2: Option<IContextMenu2>,
        cm3: Option<IContextMenu3>,
    }

    /// RAII guard clearing `GWLP_USERDATA` on drop so `MenuHookState` is never referenced after free.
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
        // standard Windows 10 1903+ / Windows 11 Win32 dark-menu theme APIs.
        let Ok(uxtheme) = (unsafe { LoadLibraryW(w!("uxtheme.dll")) }) else {
            return;
        };
        // SAFETY: Ordinal 135 = `SetPreferredAppMode(2 = ForceDark, 3 = ForceLight)`.
        if let Some(raw_fn) = unsafe { GetProcAddress(uxtheme, PCSTR(135usize as *const u8)) } {
            // SAFETY: Validated Win10/11 signature for uxtheme ordinal 135.
            let set_preferred: SetPreferredAppModeFn = unsafe { std::mem::transmute(raw_fn) };
            let _ = unsafe { set_preferred(if dark_mode { 2 } else { 3 }) };
        }
        // SAFETY: Ordinal 104 = `RefreshImmersiveColorPolicyState()`.
        if let Some(raw_refresh) = unsafe { GetProcAddress(uxtheme, PCSTR(104usize as *const u8)) }
        {
            // SAFETY: Validated Win10/11 signature for uxtheme ordinal 104.
            let refresh_policy: RefreshImmersiveColorPolicyStateFn =
                unsafe { std::mem::transmute(raw_refresh) };
            unsafe { refresh_policy() };
        }
        // SAFETY: Ordinal 133 = `AllowDarkModeForWindow(HWND, BOOL)`.
        if !helper_hwnd.is_invalid()
            && let Some(raw_allow) =
                unsafe { GetProcAddress(uxtheme, PCSTR(133usize as *const u8)) }
        {
            // SAFETY: Validated Win10/11 signature for uxtheme ordinal 133.
            let allow_wnd: AllowDarkModeForWindowFn = unsafe { std::mem::transmute(raw_allow) };
            let _ = unsafe { allow_wnd(helper_hwnd, i32::from(dark_mode)) };
        }
        // SAFETY: Ordinal 136 = `FlushMenuThemes()`.
        if let Some(raw_flush) = unsafe { GetProcAddress(uxtheme, PCSTR(136usize as *const u8)) } {
            // SAFETY: Validated Win10/11 signature for uxtheme ordinal 136.
            let flush_menus: FlushMenuThemesFn = unsafe { std::mem::transmute(raw_flush) };
            unsafe { flush_menus() };
        }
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

        // SAFETY: Setting foreground on the helper window ensures `TrackPopupMenuEx` dismisses
        // cleanly when the user clicks outside the menu.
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

        // Clear the hook pointer before invoking the command or dropping `hook_state`.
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

            // SAFETY: `CMINVOKECOMMANDINFOEX` is a standard Win32 superset of `CMINVOKECOMMANDINFO`
            // with `cbSize` set to `size_of::<CMINVOKECOMMANDINFOEX>()`.
            unsafe {
                context_menu.InvokeCommand((&raw const invoke_info).cast::<CMINVOKECOMMANDINFO>())
            }
            .context("IContextMenu::InvokeCommand failed")?;
        }

        Ok(())
    }

    fn create_helper_window(screen_x: i32, screen_y: i32) -> Result<OwnedWindow> {
        let class_name = w!("ExplorerShellHelperMsgWnd");
        // SAFETY: `GetModuleHandleW(None)` returns the current executable's HMODULE.
        let hinstance = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW failed")?;

        let wnd_class = WNDCLASSW {
            lpfnWndProc: Some(helper_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };

        // SAFETY: `wnd_class` has a valid `lpfnWndProc` and static `lpszClassName`.
        unsafe { RegisterClassW(&raw const wnd_class) };

        // SAFETY: Creates an invisible 0x0 top-level tool popup window (never shown via
        // `ShowWindow`) so `SetForegroundWindow`, `AllowDarkModeForWindow`, and owner-drawn
        // `IContextMenu2`/`IContextMenu3` dark-mode menus work reliably on Windows 11.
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
            // SAFETY: `GWLP_USERDATA` is either 0 or a valid pointer to `MenuHookState`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const MenuHookState;
            if !ptr.is_null() {
                // SAFETY: `MenuHookState` is pinned on the stack for the duration of menu tracking.
                let state = unsafe { &*ptr };
                if let Some(cm3) = &state.cm3 {
                    let mut result = LRESULT(0);
                    // SAFETY: Forwarding menu message to `IContextMenu3::HandleMenuMsg2`.
                    if unsafe { cm3.HandleMenuMsg2(msg, wparam, lparam, Some(&raw mut result)) }
                        .is_ok()
                    {
                        return result;
                    }
                }
                if let Some(cm2) = &state.cm2 {
                    // SAFETY: Forwarding menu message to `IContextMenu2::HandleMenuMsg`.
                    if unsafe { cm2.HandleMenuMsg(msg, wparam, lparam) }.is_ok() {
                        return LRESULT(0);
                    }
                }
            }
        }

        // SAFETY: Default handling for all other window messages.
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
        fn parses_optional_dark_mode_override() {
            let dark_json = r#"{
                "owner_hwnd": 42,
                "screen_x": 100,
                "screen_y": 200,
                "paths": ["C:\\Temp\\a.txt"],
                "dark_mode": true
            }"#;
            let dark_req = parse_request(dark_json).expect("dark_mode payload should parse");
            assert_eq!(dark_req.dark_mode, Some(true));

            let default_json = r#"{
                "owner_hwnd": 42,
                "screen_x": 100,
                "screen_y": 200,
                "paths": ["C:\\Temp\\a.txt"]
            }"#;
            let default_req =
                parse_request(default_json).expect("omitted dark_mode should default");
            assert_eq!(default_req.dark_mode, None);
        }
    }
}
