//! Which processes own a top-level application window, the test Task
//! Manager uses to put a process under "Apps" rather than "Background
//! processes". One `EnumWindows` pass per sample (only while the process
//! list is wanted).

use std::collections::HashSet;

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
    GWL_EXSTYLE, GW_OWNER, WS_EX_TOOLWINDOW,
};

/// PIDs owning at least one visible, unowned, titled, non-tool, uncloaked
/// top-level window.
pub fn app_pids() -> HashSet<u32> {
    let mut pids = HashSet::new();
    unsafe { EnumWindows(Some(visit), std::ptr::from_mut(&mut pids) as LPARAM) };
    pids
}

unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `HashSet` passed by `app_pids`, alive for the call.
    let pids = &mut *(lparam as *mut HashSet<u32>);
    if IsWindowVisible(hwnd) == 0
        || !GetWindow(hwnd, GW_OWNER).is_null()
        || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0
        || GetWindowTextLengthW(hwnd) == 0
    {
        return 1;
    }
    // Suspended Store apps keep "visible" windows that are cloaked.
    let mut cloaked = 0u32;
    let hr = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, std::ptr::from_mut(&mut cloaked).cast(), 4);
    if hr >= 0 && cloaked != 0 {
        return 1;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid != 0 {
        pids.insert(pid);
    }
    1
}
