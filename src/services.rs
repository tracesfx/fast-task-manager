//! Windows services: listing (one `EnumServicesStatusExW` call returns every
//! service with its state and process ID), per-service details
//! (description, svchost group; fetched once and cached by the Services
//! page), and start / stop / restart.

use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, EnumServicesStatusExW, OpenSCManagerW, OpenServiceW, QueryServiceConfig2W,
    QueryServiceConfigW, QueryServiceStatusEx, StartServiceW, ENUM_SERVICE_STATUS_PROCESSW, QUERY_SERVICE_CONFIGW,
    SC_ENUM_PROCESS_INFO, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE, SC_STATUS_PROCESS_INFO,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_PAUSED, SERVICE_QUERY_CONFIG,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STATE_ALL, SERVICE_STATUS,
    SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_WIN32,
};

use crate::shell::wide;

/// How long a restart waits for the service to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Stopped,
    Starting,
    Stopping,
    Running,
    Paused,
    Other,
}

impl State {
    fn from_raw(s: u32) -> Self {
        match s {
            SERVICE_STOPPED => Self::Stopped,
            SERVICE_START_PENDING => Self::Starting,
            SERVICE_STOP_PENDING => Self::Stopping,
            SERVICE_RUNNING => Self::Running,
            SERVICE_PAUSED => Self::Paused,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "Stopped",
            Self::Starting => "Starting",
            Self::Stopping => "Stopping",
            Self::Running => "Running",
            Self::Paused => "Paused",
            Self::Other => "Other",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceEntry {
    pub name: String,
    pub display_name: String,
    pub state: State,
    /// 0 when not running.
    pub pid: u32,
}

/// Details that need a per-service query; fetched lazily.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceDetails {
    pub description: String,
    /// The svchost group (`-k <group>`), or empty for its own process.
    pub group: String,
}

struct Scm(SC_HANDLE);

impl Scm {
    fn open(access: u32) -> Result<Self, String> {
        let h = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
        if h.is_null() {
            Err(last_error_text())
        } else {
            Ok(Self(h))
        }
    }

    fn service(&self, name: &str, access: u32) -> Result<Scm, String> {
        let w = wide(name);
        let h = unsafe { OpenServiceW(self.0, w.as_ptr(), access) };
        if h.is_null() {
            Err(last_error_text())
        } else {
            Ok(Scm(h))
        }
    }
}

impl Drop for Scm {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn last_error_text() -> String {
    match unsafe { GetLastError() } {
        ERROR_ACCESS_DENIED => "access denied (restart as administrator)".into(),
        1056 => "the service is already running".into(),
        1062 => "the service has not been started".into(),
        1058 => "the service is disabled".into(),
        1051 => "other running services depend on it".into(),
        1053 => "the service did not respond in time".into(),
        code => format!("Windows error {code}"),
    }
}

/// Every Win32 service with its state and process ID.
pub fn list() -> Vec<ServiceEntry> {
    let Ok(scm) = Scm::open(SC_MANAGER_ENUMERATE_SERVICE) else { return Vec::new() };
    let mut out = Vec::new();
    let mut buf: Vec<u64> = vec![0; 64 * 1024 / 8];
    let mut resume = 0u32;
    loop {
        let (mut needed, mut count) = (0u32, 0u32);
        let ok = unsafe {
            EnumServicesStatusExW(
                scm.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut needed,
                &mut count,
                &mut resume,
                ptr::null(),
            )
        };
        let more = ok == 0 && unsafe { GetLastError() } == ERROR_MORE_DATA;
        if ok == 0 && !more {
            break;
        }
        // SAFETY: the API wrote `count` entries; their strings point into `buf`.
        let entries = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(), count as usize) };
        for e in entries {
            out.push(ServiceEntry {
                name: unsafe { pwstr(e.lpServiceName) },
                display_name: unsafe { pwstr(e.lpDisplayName) },
                state: State::from_raw(e.ServiceStatusProcess.dwCurrentState),
                pid: e.ServiceStatusProcess.dwProcessId,
            });
        }
        if !more {
            break;
        }
        if needed as usize > buf.len() * 8 {
            buf = vec![0; (needed as usize).div_ceil(8)];
        }
    }
    out
}

/// Description and group of one service. Empty fields if they can't be read.
pub fn details(name: &str) -> ServiceDetails {
    let mut d = ServiceDetails::default();
    let Ok(scm) = Scm::open(SC_MANAGER_CONNECT) else { return d };
    let Ok(svc) = scm.service(name, SERVICE_QUERY_CONFIG) else { return d };

    if let Some(buf) = query_buf(|p, len, needed| unsafe { QueryServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, p, len, needed) }) {
        let desc = unsafe { &*buf.as_ptr().cast::<SERVICE_DESCRIPTIONW>() };
        d.description = unsafe { pwstr(desc.lpDescription) };
        // Many descriptions are resource references ("@%SystemRoot%\x.dll,-101")
        // that QueryServiceConfig2W already resolves; drop any that aren't.
        if d.description.starts_with('@') {
            d.description.clear();
        }
    }
    if let Some(buf) = query_buf(|p, len, needed| unsafe { QueryServiceConfigW(svc.0, p.cast(), len, needed) }) {
        let cfg = unsafe { &*buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>() };
        d.group = svchost_group(&unsafe { pwstr(cfg.lpBinaryPathName) });
    }
    d
}

/// Calls a "size first, then fill" query. Returns the 8-aligned buffer.
fn query_buf(mut f: impl FnMut(*mut u8, u32, *mut u32) -> i32) -> Option<Vec<u64>> {
    let mut needed = 0u32;
    if f(ptr::null_mut(), 0, &mut needed) == 0 && unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
        return None;
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    (f(buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut needed) != 0).then_some(buf)
}

/// `C:\Windows\system32\svchost.exe -k netsvcs -p` → `netsvcs`.
pub fn svchost_group(binary_path: &str) -> String {
    let mut words = binary_path.split_whitespace();
    while let Some(w) = words.next() {
        if w.eq_ignore_ascii_case("-k") {
            return words.next().unwrap_or("").to_owned();
        }
    }
    String::new()
}

pub fn start(name: &str) -> Result<(), String> {
    let scm = Scm::open(SC_MANAGER_CONNECT)?;
    let svc = scm.service(name, SERVICE_START)?;
    if unsafe { StartServiceW(svc.0, 0, ptr::null()) } == 0 {
        return Err(last_error_text());
    }
    Ok(())
}

pub fn stop(name: &str) -> Result<(), String> {
    let scm = Scm::open(SC_MANAGER_CONNECT)?;
    let svc = scm.service(name, SERVICE_STOP | SERVICE_QUERY_STATUS)?;
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut status) } == 0 {
        return Err(last_error_text());
    }
    Ok(())
}

/// Stops the service, waits until it has stopped, then starts it again.
pub fn restart(name: &str) -> Result<(), String> {
    match stop(name) {
        Ok(()) => {}
        // Not running: just start it.
        Err(e) if e.contains("has not been started") => return start(name),
        Err(e) => return Err(e),
    }
    let scm = Scm::open(SC_MANAGER_CONNECT)?;
    let svc = scm.service(name, SERVICE_QUERY_STATUS)?;
    let deadline = Instant::now() + STOP_TIMEOUT;
    loop {
        let mut status: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
        let mut needed = 0u32;
        let ok = unsafe {
            QueryServiceStatusEx(
                svc.0,
                SC_STATUS_PROCESS_INFO,
                ptr::from_mut(&mut status).cast(),
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(last_error_text());
        }
        if status.dwCurrentState == SERVICE_STOPPED {
            break;
        }
        if Instant::now() > deadline {
            return Err("it did not stop within 30 seconds".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    start(name)
}

/// # Safety
/// `p` must be null or a NUL-terminated UTF-16 string.
unsafe fn pwstr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_svchost_groups() {
        assert_eq!(svchost_group(r"C:\Windows\system32\svchost.exe -k netsvcs -p"), "netsvcs");
        assert_eq!(svchost_group(r#""C:\Program Files\x\svc.exe""#), "");
        assert_eq!(svchost_group("svchost.exe -K"), "");
    }

    #[test]
    fn lists_services_with_details() {
        let all = list();
        assert!(all.len() > 50, "only {} services", all.len());
        let rpc = all.iter().find(|s| s.name.eq_ignore_ascii_case("RpcSs")).expect("RpcSs missing");
        assert_eq!(rpc.state, State::Running);
        assert!(rpc.pid > 0);
        let d = details("RpcSs");
        assert!(!d.description.is_empty());
        assert!(!d.group.is_empty());
    }
}
