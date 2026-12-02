//! Per-process network traffic from ETW.
//!
//! Network bytes aren't in any per-process counter, so this runs a private
//! real-time trace session with the "Microsoft-Windows-Kernel-Network"
//! provider (TCP and UDP send/receive over IPv4 and IPv6) and adds up the
//! bytes of each event per PID on a consumer thread. The sampler drains the
//! totals every sample and turns them into rates.
//!
//! Starting a trace session needs administrator rights (or the Performance
//! Log Users group). A `NetTracer` exists only while elevated **and** a
//! network column is visible; dropping it stops the session and its thread.
//! Each instance names its session after its PID, so two elevated instances
//! don't stop each other's trace. A session left behind by a crash
//! (`panic = "abort"`) keeps running in the kernel, so `stop_stale` stops
//! sessions of ours whose process is gone at startup.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, QueryAllTracesW, StartTraceW,
    CONTROLTRACE_HANDLE,
    EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, WNODE_FLAG_TRACED_GUID,
};

use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;

use super::handle;
use crate::shell::wide;

/// Followed by the owning process's PID.
const SESSION_PREFIX: &str = "FastTaskManager-Network-";
/// Longest session name `stop_stale` reads, in UTF-16 units.
const MAX_NAME: usize = 1024;
/// Microsoft-Windows-Kernel-Network.
const KERNEL_NETWORK: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
const KEYWORD_IPV4: u64 = 0x10;
const KEYWORD_IPV6: u64 = 0x20;
const TRACE_LEVEL_INFORMATION: u8 = 4;
/// `OpenTraceW`'s failure value on 64-bit Windows.
const INVALID_PROCESSTRACE_HANDLE: u64 = u64::MAX;

/// Bytes moved by one process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bytes {
    pub sent: u64,
    pub received: u64,
}

/// Whether a Kernel-Network event id is a send (`true`) or receive
/// (`false`); `None` for connects, disconnects, retransmits and the rest.
/// TCP: 10/11 (IPv4), 26/27 (IPv6). UDP: 42/43 (IPv4), 58/59 (IPv6).
pub fn direction(id: u16) -> Option<bool> {
    match id {
        10 | 26 | 42 | 58 => Some(true),
        11 | 27 | 43 | 59 => Some(false),
        _ => None,
    }
}

/// PID and byte count, the first two `UInt32` fields of every transfer
/// event's payload. (The event header's process id is often System for
/// received data, so the payload's is the one to use.)
pub fn parse_payload(data: &[u8]) -> Option<(u32, u32)> {
    let pid = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
    let size = u32::from_le_bytes(data.get(4..8)?.try_into().ok()?);
    Some((pid, size))
}

type Totals = Mutex<HashMap<u32, Bytes>>;

fn session_name(pid: u32) -> String {
    format!("{SESSION_PREFIX}{pid}")
}

/// The PID in one of our session names.
pub fn session_pid(name: &str) -> Option<u32> {
    name.strip_prefix(SESSION_PREFIX)?.parse().ok()
}

/// An `EVENT_TRACE_PROPERTIES` followed by room for a session name of
/// `name_len` UTF-16 units, as the trace APIs want it (8-byte aligned).
fn properties(name_len: usize) -> Vec<u64> {
    let base = size_of::<EVENT_TRACE_PROPERTIES>();
    let total = base + (name_len + 1) * 2;
    let mut buf = vec![0u64; total.div_ceil(8)];
    let p = buf.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>();
    // SAFETY: the buffer is zeroed, aligned and at least `base` bytes long.
    unsafe {
        (*p).Wnode.BufferSize = (buf.len() * 8) as u32;
        (*p).LoggerNameOffset = base as u32;
    }
    buf
}

fn stop_session(session: CONTROLTRACE_HANDLE, name: &[u16]) -> u32 {
    let mut props = properties(name.len());
    unsafe { ControlTraceW(session, name.as_ptr(), props.as_mut_ptr().cast(), EVENT_TRACE_CONTROL_STOP) }
}

/// Whether `pid` is (probably) still a running copy of this app. Unknown
/// counts as yes, so we never stop a session that may be in use.
fn owner_alive(pid: u32) -> bool {
    if handle::ProcHandle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION).is_none() {
        // Gone, or protected (not one of ours, so its PID was reused).
        return pid == 0;
    }
    let ours = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_ascii_lowercase()));
    let theirs = handle::image_path(pid).and_then(|p| p.file_name().map(|n| n.to_ascii_lowercase()));
    match (ours, theirs) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Stops sessions of ours left running by instances that crashed. Does
/// nothing useful (and harmlessly fails) when not elevated.
pub fn stop_stale() {
    const SLOTS: usize = 64;
    let mut bufs: Vec<Vec<u64>> = (0..SLOTS).map(|_| properties(MAX_NAME)).collect();
    let mut ptrs: Vec<*mut EVENT_TRACE_PROPERTIES> = bufs.iter_mut().map(|b| b.as_mut_ptr().cast()).collect();
    let mut count = 0u32;
    let rc = unsafe { QueryAllTracesW(ptrs.as_mut_ptr(), SLOTS as u32, &mut count) };
    // ERROR_MORE_DATA still fills the first SLOTS sessions.
    if rc != 0 && rc != 234 {
        return;
    }
    let own = std::process::id();
    for buf in bufs.iter().take(count as usize) {
        let p = buf.as_ptr().cast::<EVENT_TRACE_PROPERTIES>();
        let offset = unsafe { (*p).LoggerNameOffset } as usize;
        if offset == 0 || offset >= buf.len() * 8 {
            continue;
        }
        // SAFETY: the name is a NUL-terminated string inside the buffer.
        let units = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>().add(offset).cast::<u16>(), (buf.len() * 8 - offset) / 2) };
        let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        let name = String::from_utf16_lossy(&units[..len]);
        if let Some(pid) = session_pid(&name) {
            if pid != own && !owner_alive(pid) {
                stop_session(CONTROLTRACE_HANDLE { Value: 0 }, &wide(&name));
            }
        }
    }
}

pub struct NetTracer {
    name: Vec<u16>,
    session: CONTROLTRACE_HANDLE,
    trace: u64,
    thread: Option<JoinHandle<()>>,
    totals: Arc<Totals>,
}

impl NetTracer {
    /// Starts the session and its consumer thread. The error is a Win32
    /// error code (5 = access denied when not elevated).
    pub fn start() -> Result<Self, u32> {
        let mut name = wide(session_name(std::process::id()));
        let mut session = CONTROLTRACE_HANDLE { Value: 0 };
        let start = |session: &mut CONTROLTRACE_HANDLE| {
            let mut props = properties(name.len());
            let p = props.as_mut_ptr().cast::<EVENT_TRACE_PROPERTIES>();
            unsafe {
                (*p).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
                (*p).Wnode.ClientContext = 1; // QueryPerformanceCounter timestamps
                (*p).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
                (*p).FlushTimer = 1; // seconds: deliver at least once per sample
                (*p).BufferSize = 64; // KB
                (*p).MinimumBuffers = 4;
                (*p).MaximumBuffers = 32;
                StartTraceW(session, name.as_ptr(), p)
            }
        };
        let mut rc = start(&mut session);
        if rc == ERROR_ALREADY_EXISTS {
            // Ours, from a tracer that didn't stop cleanly.
            stop_session(CONTROLTRACE_HANDLE { Value: 0 }, &name);
            rc = start(&mut session);
        }
        if rc != 0 {
            return Err(rc);
        }
        let rc = unsafe {
            EnableTraceEx2(
                session,
                &KERNEL_NETWORK,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                TRACE_LEVEL_INFORMATION,
                KEYWORD_IPV4 | KEYWORD_IPV6,
                0,
                0,
                ptr::null(),
            )
        };
        if rc != 0 {
            stop_session(session, &name);
            return Err(rc);
        }

        let totals: Arc<Totals> = Arc::default();
        let mut logfile: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
        logfile.LoggerName = name.as_mut_ptr();
        logfile.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.Anonymous2.EventRecordCallback = Some(on_event);
        logfile.Context = Arc::as_ptr(&totals).cast_mut().cast::<c_void>();
        let trace = unsafe { OpenTraceW(&mut logfile) }.Value;
        if trace == INVALID_PROCESSTRACE_HANDLE {
            let err = unsafe { GetLastError() };
            stop_session(session, &name);
            return Err(err);
        }

        // The callback reads `totals` through the context pointer; the
        // thread keeps it alive for as long as events can arrive.
        let keep = Arc::clone(&totals);
        let thread = thread::Builder::new()
            .name("net-trace".into())
            .spawn(move || {
                let handle = PROCESSTRACE_HANDLE { Value: trace };
                unsafe { ProcessTrace(&handle, 1, ptr::null(), ptr::null()) };
                drop(keep);
            });
        match thread {
            Ok(thread) => Ok(Self { name, session, trace, thread: Some(thread), totals }),
            Err(_) => {
                unsafe { CloseTrace(PROCESSTRACE_HANDLE { Value: trace }) };
                stop_session(session, &name);
                Err(u32::MAX)
            }
        }
    }

    /// Moves the bytes counted since the last call into `out` (cleared first).
    pub fn take(&self, out: &mut HashMap<u32, Bytes>) {
        out.clear();
        if let Ok(mut totals) = self.totals.lock() {
            std::mem::swap(&mut *totals, out);
        }
    }
}

impl Drop for NetTracer {
    fn drop(&mut self) {
        // Stopping the session ends `ProcessTrace` (after the last buffers
        // are delivered); closing the trace makes sure it does.
        stop_session(self.session, &self.name);
        unsafe { CloseTrace(PROCESSTRACE_HANDLE { Value: self.trace }) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let Some(r) = (unsafe { record.as_ref() }) else { return };
    let g = &r.EventHeader.ProviderId;
    let ours = (g.data1, g.data2, g.data3, g.data4) == (KERNEL_NETWORK.data1, KERNEL_NETWORK.data2, KERNEL_NETWORK.data3, KERNEL_NETWORK.data4);
    if !ours || r.UserContext.is_null() || r.UserData.is_null() {
        return;
    }
    let Some(sent) = direction(r.EventHeader.EventDescriptor.Id) else { return };
    // SAFETY: ETW hands us `UserDataLength` bytes at `UserData`, and the
    // context is the `Totals` kept alive by the consumer thread.
    let data = unsafe { std::slice::from_raw_parts(r.UserData.cast::<u8>(), usize::from(r.UserDataLength)) };
    let Some((pid, size)) = parse_payload(data) else { return };
    let totals = unsafe { &*r.UserContext.cast::<Totals>() };
    if let Ok(mut totals) = totals.lock() {
        let b = totals.entry(pid).or_default();
        if sent {
            b.sent += u64::from(size);
        } else {
            b.received += u64::from(size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events() {
        assert_eq!(direction(10), Some(true));
        assert_eq!(direction(59), Some(false));
        assert_eq!(direction(12), None);
        let mut data = 1234u32.to_le_bytes().to_vec();
        data.extend(1500u32.to_le_bytes());
        data.extend([0u8; 16]);
        assert_eq!(parse_payload(&data), Some((1234, 1500)));
        assert_eq!(parse_payload(&data[..6]), None);
        assert_eq!(session_pid(&session_name(42)), Some(42));
        assert_eq!(session_pid("NT Kernel Logger"), None);
    }

    /// Needs admin (the CI runner is elevated); skipped otherwise.
    #[test]
    fn traces_own_traffic_when_elevated() {
        use std::io::{Read, Write};
        if !crate::shell::is_elevated() {
            eprintln!("not elevated: skipping");
            return;
        }
        let tracer = NetTracer::start().expect("trace session starts when elevated");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 1 << 16];
            while s.read(&mut buf).unwrap_or(0) > 0 {}
        });
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.write_all(&vec![7u8; 4 << 20]).unwrap();
        drop(c);
        server.join().unwrap();
        thread::sleep(std::time::Duration::from_millis(2500));
        let mut out = HashMap::new();
        tracer.take(&mut out);
        let me = out.get(&std::process::id()).copied().unwrap_or_default();
        eprintln!("own traffic: {me:?}; {} processes seen", out.len());
        // Our own live session is left alone.
        stop_stale();
        drop(tracer);
        // A second session starts cleanly once the first is gone.
        drop(NetTracer::start().expect("restarts"));
    }
}
