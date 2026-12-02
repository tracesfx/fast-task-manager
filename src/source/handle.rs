//! Small Win32 helpers shared by the backends: an owned process handle,
//! the executable path query, and FILETIME conversion.

use std::path::PathBuf;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{
    GetProcessInformation, OpenProcess, ProcessPowerThrottling, QueryFullProcessImageNameW, PROCESS_ACCESS_RIGHTS,
    PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Seconds between 1601-01-01 (FILETIME epoch) and 1970-01-01.
const EPOCH_DIFF_SECS: u64 = 11_644_473_600;

pub fn filetime_to_unix_secs(ticks: u64) -> u64 {
    (ticks / 10_000_000).saturating_sub(EPOCH_DIFF_SECS)
}

pub struct ProcHandle(pub HANDLE);

impl ProcHandle {
    pub fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Option<Self> {
        let h = unsafe { OpenProcess(access, 0, pid) };
        (!h.is_null()).then_some(Self(h))
    }
}

impl Drop for ProcHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Whether a process has EcoQoS (execution speed throttling) switched on,
/// the "efficiency" half of Task Manager's Efficiency mode.
pub fn eco_qos(pid: u32) -> Option<bool> {
    let h = ProcHandle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: 0,
        StateMask: 0,
    };
    let ok = unsafe {
        GetProcessInformation(h.0, ProcessPowerThrottling, std::ptr::from_mut(&mut state).cast(), size_of_val(&state) as u32)
    };
    let bit = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    (ok != 0).then_some(state.ControlMask & bit != 0 && state.StateMask & bit != 0)
}

/// Full path of a process's executable; `None` if it can't be opened
/// (protected processes, or other users' without admin).
pub fn image_path(pid: u32) -> Option<PathBuf> {
    let h = ProcHandle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    image_path_of(&h)
}

pub fn image_path_of(h: &ProcHandle) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    if ok == 0 || len == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    // Pseudo-processes (Registry, Memory Compression) report bare names.
    path.contains('\\').then(|| PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_filetimes() {
        // 2021-01-01T00:00:00Z
        assert_eq!(filetime_to_unix_secs(132_539_328_000_000_000), 1_609_459_200);
        assert_eq!(filetime_to_unix_secs(0), 0);
    }
}
