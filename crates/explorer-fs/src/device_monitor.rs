//! Real-time Win32 Plug-and-Play device monitor detecting USB drives, removable/external disks,
//! OTG storage, and MTP/PTP portable devices (phones, tablets, cameras) without restarting the app.
//!
//! Uses a lightweight hidden Win32 message-only window (`HWND_MESSAGE`) registered with
//! `RegisterDeviceNotificationW` for Volume, USB, and Windows Portable Device (WPD/MTP) interfaces,
//! paired with a low-overhead `GetLogicalDrives()` bitmask check on a timer to also catch
//! software-mounted/ejected volumes (VHDs, virtual drives, `subst`, mapped drives).

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE, DBT_DEVNODES_CHANGED,
    DBT_DEVTYP_DEVICEINTERFACE, DEV_BROADCAST_DEVICEINTERFACE_W, DEVICE_NOTIFY_WINDOW_HANDLE,
    DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HDEVNOTIFY, HWND_MESSAGE,
    KillTimer, MSG, PostMessageW, RegisterClassW, RegisterDeviceNotificationW, SetTimer,
    TranslateMessage, UnregisterDeviceNotification, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_DEVICECHANGE, WM_QUIT, WM_TIMER, WNDCLASSW,
};
use windows::core::{GUID, w};

// Standard Windows PnP device interface class GUIDs:
// - Volume arrivals/removals (USB sticks, external HDD/SSD, SD cards, OTG mass storage, VHDs)
const GUID_DEVINTERFACE_VOLUME: GUID = GUID::from_u128(0x53f5_630d_b6bf_11d0_94f2_00a0_c91e_fb8b);
// - Windows Portable Devices (Android MTP, iPhone PTP, cameras, OTG phones/tablets)
const GUID_DEVINTERFACE_WPD: GUID = GUID::from_u128(0x6ac2_7878_a6fa_4155_ba85_f98f_491d_4f33);
const GUID_DEVINTERFACE_WPD_PRIVATE: GUID =
    GUID::from_u128(0xba0c_718f_4ded_49b7_bdd3_fabe_2866_1211);
// - Generic USB device interface (USB hubs, OTG adapters, composite devices)
const GUID_DEVINTERFACE_USB_DEVICE: GUID =
    GUID::from_u128(0xa5dc_bf10_6530_11d2_901f_00c0_4fb9_51ed);

const TIMER_DRIVE_POLL_ID: usize = 1;
const TIMER_DEBOUNCE_ID: usize = 2;
const TIMER_MTP_FOLLOWUP_ID: usize = 3;

const DRIVE_POLL_INTERVAL_MS: u32 = 1500;
const DEBOUNCE_INTERVAL_MS: u32 = 280;
const MTP_FOLLOWUP_DELAY_MS: u32 = 1300;

/// Notification emitted whenever a disk, USB drive, or OTG/MTP portable device is attached or
/// removed.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct DeviceChangeEvent {
    /// Current Win32 `GetLogicalDrives()` bitmask at the time of notification.
    pub drive_mask: u32,
    /// `true` when triggered by a removal event (disk/USB/OTG unplugged).
    pub possible_removal: bool,
}

struct MonitorDispatch {
    sink: Sender<DeviceChangeEvent>,
    last_drive_mask: u32,
    pending_removal: bool,
}

static MONITOR_SLOTS: OnceLock<Mutex<Vec<(isize, MonitorDispatch)>>> = OnceLock::new();

fn slots() -> &'static Mutex<Vec<(isize, MonitorDispatch)>> {
    MONITOR_SLOTS.get_or_init(|| Mutex::new(Vec::new()))
}

static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Background Win32 hardware hot-plug monitor that stays alive until dropped.
pub struct DeviceMonitor {
    hwnd: Arc<AtomicIsize>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for DeviceMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceMonitor")
            .field("running", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl DeviceMonitor {
    /// Starts the background Win32 `PnP` device monitor, delivering coalesced [`DeviceChangeEvent`]s
    /// into `sink`.
    #[must_use]
    pub fn start(sink: Sender<DeviceChangeEvent>) -> Self {
        let hwnd_slot = Arc::new(AtomicIsize::new(0));
        let hwnd_bg = Arc::clone(&hwnd_slot);

        let worker = thread::Builder::new()
            .name("explorer-device-monitor".to_owned())
            .spawn(move || run_device_monitor_loop(sink, &hwnd_bg))
            .ok();

        Self {
            hwnd: hwnd_slot,
            worker,
        }
    }
}

impl Drop for DeviceMonitor {
    fn drop(&mut self) {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            #[expect(
                unsafe_code,
                reason = "Posting WM_CLOSE to the hidden device monitor window on drop"
            )]
            // SAFETY: `PostMessageW` is thread-safe for posting `WM_CLOSE` to our monitor HWND.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn current_drives_mask() -> u32 {
    #[expect(
        unsafe_code,
        reason = "Querying active logical drive bitmask via Win32 GetLogicalDrives"
    )]
    // SAFETY: `GetLogicalDrives` takes no arguments and returns a bitmask.
    unsafe {
        GetLogicalDrives()
    }
}

fn ensure_monitor_window_class() -> bool {
    if CLASS_REGISTERED.load(Ordering::Acquire) {
        return true;
    }
    let wc = WNDCLASSW {
        lpfnWndProc: Some(device_monitor_wnd_proc),
        lpszClassName: w!("ExplorerRSDeviceMonitorClass"),
        ..WNDCLASSW::default()
    };
    #[expect(
        unsafe_code,
        reason = "Registering lightweight Win32 message-only window class for WM_DEVICECHANGE"
    )]
    // SAFETY: `wc` references a static class name and a valid `extern "system"` window procedure.
    let atom = unsafe { RegisterClassW(&raw const wc) };
    if atom != 0 {
        CLASS_REGISTERED.store(true, Ordering::Release);
        true
    } else {
        // Class may already exist in this process (ERROR_CLASS_ALREADY_EXISTS).
        CLASS_REGISTERED.store(true, Ordering::Release);
        true
    }
}

fn register_interface_notification(hwnd: HWND, interface_guid: GUID) -> Option<HDEVNOTIFY> {
    #[allow(clippy::cast_possible_truncation)]
    let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
        dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
        dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
        dbcc_reserved: 0,
        dbcc_classguid: interface_guid,
        dbcc_name: [0],
    };

    #[expect(
        unsafe_code,
        reason = "Registering Win32 PnP device interface notification on hidden HWND_MESSAGE window"
    )]
    // SAFETY: `hwnd` is a live window owned by this thread and `filter` has valid `dbcc_size`.
    unsafe {
        RegisterDeviceNotificationW(
            HANDLE(hwnd.0),
            (&raw const filter).cast(),
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    }
    .ok()
}

fn run_device_monitor_loop(sink: Sender<DeviceChangeEvent>, hwnd_slot: &AtomicIsize) {
    if !ensure_monitor_window_class() {
        return;
    }

    #[expect(
        unsafe_code,
        reason = "Creating hidden Win32 HWND_MESSAGE window to receive WM_DEVICECHANGE broadcasts"
    )]
    // SAFETY: Class name is registered and `HWND_MESSAGE` creates a message-only window with no UI.
    let Ok(hwnd) = (unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("ExplorerRSDeviceMonitorClass"),
            w!("ExplorerRSDeviceMonitor"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }) else {
        return;
    };

    let hwnd_key = hwnd.0 as isize;
    hwnd_slot.store(hwnd_key, Ordering::Release);

    {
        let mut guard = slots().lock();
        guard.push((
            hwnd_key,
            MonitorDispatch {
                sink,
                last_drive_mask: current_drives_mask(),
                pending_removal: false,
            },
        ));
    }

    let mut registrations: Vec<HDEVNOTIFY> = Vec::with_capacity(4);
    for guid in [
        GUID_DEVINTERFACE_VOLUME,
        GUID_DEVINTERFACE_WPD,
        GUID_DEVINTERFACE_WPD_PRIVATE,
        GUID_DEVINTERFACE_USB_DEVICE,
    ] {
        if let Some(h) = register_interface_notification(hwnd, guid) {
            registrations.push(h);
        }
    }

    #[expect(
        unsafe_code,
        reason = "Starting periodic logical-drive bitmask poll timer on monitor window"
    )]
    // SAFETY: `hwnd` is a valid window owned by the current thread.
    let _ = unsafe {
        SetTimer(
            Some(hwnd),
            TIMER_DRIVE_POLL_ID,
            DRIVE_POLL_INTERVAL_MS,
            None,
        )
    };

    let mut msg = MSG::default();
    loop {
        #[expect(
            unsafe_code,
            reason = "Blocking Win32 GetMessageW loop on dedicated zero-CPU device monitor thread"
        )]
        // SAFETY: `msg` is stack-allocated and `hwnd` is owned by this thread.
        let status = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if status.0 <= 0 {
            break;
        }
        #[expect(
            unsafe_code,
            reason = "Dispatching Win32 messages for WM_DEVICECHANGE and WM_TIMER"
        )]
        // SAFETY: `msg` was populated by `GetMessageW`.
        unsafe {
            let _ = TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }

    #[expect(
        unsafe_code,
        reason = "Cleaning up Win32 timers, device notifications, and hidden message window"
    )]
    // SAFETY: All resources belong exclusively to this thread and are cleaned up before thread exit.
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_DRIVE_POLL_ID);
        let _ = KillTimer(Some(hwnd), TIMER_DEBOUNCE_ID);
        let _ = KillTimer(Some(hwnd), TIMER_MTP_FOLLOWUP_ID);
        for reg in registrations {
            let _ = UnregisterDeviceNotification(reg);
        }
        let _ = DestroyWindow(hwnd);
    }

    hwnd_slot.store(0, Ordering::Release);
    slots().lock().retain(|(k, _)| *k != hwnd_key);
}

#[expect(
    unsafe_code,
    reason = "Win32 WNDPROC callback invoked by DispatchMessageW for WM_DEVICECHANGE and timers"
)]
unsafe extern "system" fn device_monitor_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hwnd_key = hwnd.0 as isize;

    match msg {
        WM_DEVICECHANGE => {
            #[allow(clippy::cast_possible_truncation)]
            let event_code = wparam.0 as u32;
            if event_code == DBT_DEVICEARRIVAL
                || event_code == DBT_DEVICEREMOVECOMPLETE
                || event_code == DBT_DEVNODES_CHANGED
            {
                let is_removal = event_code == DBT_DEVICEREMOVECOMPLETE;
                {
                    let mut guard = slots().lock();
                    if let Some((_, disp)) = guard.iter_mut().find(|(k, _)| *k == hwnd_key)
                        && is_removal
                    {
                        disp.pending_removal = true;
                    }
                }
                // SAFETY: `hwnd` is the monitor window on this thread.
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_DEBOUNCE_ID, DEBOUNCE_INTERVAL_MS, None);
                    if event_code == DBT_DEVICEARRIVAL || event_code == DBT_DEVNODES_CHANGED {
                        // Schedule a second refresh slightly later because Android/iPhone MTP/OTG
                        // stacks often finish initializing ~0.8-1.3s after initial USB attach.
                        let _ = SetTimer(
                            Some(hwnd),
                            TIMER_MTP_FOLLOWUP_ID,
                            MTP_FOLLOWUP_DELAY_MS,
                            None,
                        );
                    }
                }
            }
            LRESULT(1)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            if timer_id == TIMER_DRIVE_POLL_ID {
                let mask = current_drives_mask();
                let mut emit = None;
                {
                    let mut guard = slots().lock();
                    if let Some((_, disp)) = guard.iter_mut().find(|(k, _)| *k == hwnd_key)
                        && disp.last_drive_mask != mask
                    {
                        let removed = (disp.last_drive_mask & !mask) != 0;
                        disp.last_drive_mask = mask;
                        emit = Some((
                            disp.sink.clone(),
                            DeviceChangeEvent {
                                drive_mask: mask,
                                possible_removal: removed,
                            },
                        ));
                    }
                }
                if let Some((sink, ev)) = emit {
                    let _ = sink.try_send(ev);
                }
            } else if timer_id == TIMER_DEBOUNCE_ID || timer_id == TIMER_MTP_FOLLOWUP_ID {
                // SAFETY: `hwnd` is owned by this thread.
                let _ = unsafe { KillTimer(Some(hwnd), timer_id) };
                let mask = current_drives_mask();
                let mut emit = None;
                {
                    let mut guard = slots().lock();
                    if let Some((_, disp)) = guard.iter_mut().find(|(k, _)| *k == hwnd_key) {
                        let removed = disp.pending_removal || (disp.last_drive_mask & !mask) != 0;
                        disp.last_drive_mask = mask;
                        if timer_id == TIMER_DEBOUNCE_ID {
                            disp.pending_removal = false;
                        }
                        emit = Some((
                            disp.sink.clone(),
                            DeviceChangeEvent {
                                drive_mask: mask,
                                possible_removal: removed,
                            },
                        ));
                    }
                }
                if let Some((sink, ev)) = emit {
                    let _ = sink.try_send(ev);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: Posting `WM_QUIT` cleanly exits `GetMessageW` on this thread.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_QUIT, WPARAM(0), LPARAM(0)) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: Standard fallback window procedure for unhandled messages.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossbeam_channel::bounded;

    use super::{DeviceMonitor, current_drives_mask};

    #[test]
    fn device_monitor_starts_and_drops_cleanly_and_reports_nonzero_drive_mask() {
        let mask = current_drives_mask();
        assert_ne!(
            mask, 0,
            "Windows host should report at least one logical drive"
        );

        let (tx, _rx) = bounded(4);
        let monitor = DeviceMonitor::start(tx);
        std::thread::sleep(std::time::Duration::from_millis(40));
        drop(monitor);
    }
}
