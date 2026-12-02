//! Process actions: end, set priority and affinity, suspend/resume, create
//! a dump file, open file location, Properties, search online.
//!
//! Each request runs on its own short-lived thread so the UI never waits on
//! a Win32 call, and reports back a human-readable `Outcome` for a toast.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    MiniDumpWithFullMemory, MiniDumpWithFullMemoryInfo, MiniDumpWithHandleData,
    MiniDumpWithThreadInfo, MiniDumpWithUnloadedModules, MiniDumpWriteDump,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    GetProcessAffinityMask, GetProcessTimes, OpenProcess, ProcessPowerThrottling, SetPriorityClass,
    SetProcessAffinityMask, SetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    TerminateProcess, WaitForSingleObject, ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS,
    HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_ACCESS_RIGHTS,
    PROCESS_CREATION_FLAGS, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SET_INFORMATION, PROCESS_SUSPEND_RESUME, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    PROCESS_VM_READ,
};
use windows_sys::Win32::UI::Shell::{SHObjectProperties, SHOP_FILEPATH};

use crate::shell::wide;

use crate::model::ProcessInfo;

/// Processes whose termination would crash or log off Windows. Ending them
/// requires admin anyway; we refuse outright instead of trying.
const CRITICAL: [&str; 10] = [
    "System",
    "System Idle Process",
    "Registry",
    "Secure System",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
];

/// How long to wait for ended processes to actually exit before reporting.
const EXIT_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct ProcTarget {
    pub pid: u32,
    /// Unix seconds; checked against the live process to avoid acting on a
    /// reused PID. 0 = unknown, check skipped.
    pub start_time: u64,
    pub name: String,
}

impl ProcTarget {
    pub fn of(p: &ProcessInfo) -> Self {
        Self {
            pid: p.pid,
            start_time: p.start_time,
            name: p.name.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Idle,
    BelowNormal,
    Normal,
    AboveNormal,
    High,
}

impl Priority {
    pub const ALL: [Priority; 5] = [
        Self::High,
        Self::AboveNormal,
        Self::Normal,
        Self::BelowNormal,
        Self::Idle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Low",
            Self::BelowNormal => "Below normal",
            Self::Normal => "Normal",
            Self::AboveNormal => "Above normal",
            Self::High => "High",
        }
    }

    fn class(self) -> PROCESS_CREATION_FLAGS {
        match self {
            Self::Idle => IDLE_PRIORITY_CLASS,
            Self::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
            Self::Normal => NORMAL_PRIORITY_CLASS,
            Self::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
            Self::High => HIGH_PRIORITY_CLASS,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Request {
    End(Vec<ProcTarget>),
    SetPriority(Vec<ProcTarget>, Priority),
    /// Bit mask of logical processors (current processor group).
    SetAffinity(Vec<ProcTarget>, usize),
    Suspend(Vec<ProcTarget>),
    Resume(Vec<ProcTarget>),
    /// Full memory dump into the temp folder.
    Dump(ProcTarget),
    OpenLocation(PathBuf),
    /// The file's Properties dialog.
    Properties(PathBuf),
    /// Web search for a process name.
    SearchOnline(String),
    /// Turn Efficiency mode on (EcoQoS + Low priority) or off (system-managed
    /// QoS + Normal priority).
    Efficiency(Vec<ProcTarget>, bool),
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub message: String,
    pub is_error: bool,
}

/// Run `request` in the background; `done` receives the outcome (`None` if
/// there is nothing worth telling the user).
pub fn spawn(request: Request, done: impl FnOnce(Option<Outcome>) + Send + 'static) {
    thread::Builder::new()
        .name("process-action".into())
        .spawn(move || done(run(request)))
        .expect("failed to spawn action thread");
}

fn run(request: Request) -> Option<Outcome> {
    match request {
        Request::End(targets) => Some(end_processes(&targets)),
        Request::SetPriority(targets, priority) => Some(set_priority(&targets, priority)),
        Request::SetAffinity(targets, mask) => Some(set_affinity(&targets, mask)),
        Request::Suspend(targets) => Some(suspend_resume(&targets, true)),
        Request::Resume(targets) => Some(suspend_resume(&targets, false)),
        Request::Dump(target) => Some(dump(&target)),
        Request::OpenLocation(path) => open_location(&path),
        Request::Properties(path) => properties(&path),
        Request::SearchOnline(query) => search_online(&query),
        Request::Efficiency(targets, on) => Some(set_efficiency(&targets, on)),
    }
}

/// (process mask, system mask) of a process, for the affinity dialog. Fast
/// enough to call on the UI thread.
pub fn affinity(t: &ProcTarget) -> Option<(usize, usize)> {
    let h = open(t, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let (mut process, mut system) = (0usize, 0usize);
    (unsafe { GetProcessAffinityMask(h.0, &mut process, &mut system) } != 0).then_some((process, system))
}

fn set_affinity(targets: &[ProcTarget], mask: usize) -> Outcome {
    let results: Vec<_> = targets
        .iter()
        .map(|t| {
            if is_critical(t) {
                return Err(Failure::Critical);
            }
            let h = open(t, PROCESS_SET_INFORMATION)?;
            if unsafe { SetProcessAffinityMask(h.0, mask) } != 0 {
                Ok(())
            } else {
                Err(Failure::last_error())
            }
        })
        .collect();
    summarize(targets, &results, "Set affinity for", "set the affinity of")
}

type NtProcessFn = unsafe extern "system" fn(HANDLE) -> i32;

/// `NtSuspendProcess` / `NtResumeProcess`, looked up in ntdll at run time
/// (they have no import library entry in the SDK bindings).
fn nt_process_fn(name: &str) -> Option<NtProcessFn> {
    let ntdll = wide("ntdll.dll");
    let module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if module.is_null() {
        return None;
    }
    let cname = std::ffi::CString::new(name).ok()?;
    let f = unsafe { GetProcAddress(module, cname.as_ptr().cast()) }?;
    // SAFETY: both functions take a process handle and return NTSTATUS.
    Some(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, NtProcessFn>(f) })
}

fn suspend_resume(targets: &[ProcTarget], suspend: bool) -> Outcome {
    let name = if suspend { "NtSuspendProcess" } else { "NtResumeProcess" };
    let Some(f) = nt_process_fn(name) else {
        return Outcome { message: format!("{name} is not available"), is_error: true };
    };
    let me = std::process::id();
    let results: Vec<_> = targets
        .iter()
        .map(|t| {
            // Suspending this app would freeze the window you'd resume it from.
            if is_critical(t) || t.pid == me {
                return Err(Failure::Critical);
            }
            let h = open(t, PROCESS_SUSPEND_RESUME)?;
            if unsafe { f(h.0) } >= 0 {
                Ok(())
            } else {
                Err(Failure::AccessDenied)
            }
        })
        .collect();
    let (done, attempt) = if suspend { ("Suspended", "suspend") } else { ("Resumed", "resume") };
    summarize(targets, &results, done, attempt)
}

/// Writes a full memory dump to `%TEMP%\<name>.DMP` (or `<name> (2).DMP`, ...).
fn dump(t: &ProcTarget) -> Outcome {
    let fail = |why: String| Outcome { message: format!("Could not create a dump of {}: {why}", t.name), is_error: true };
    if is_critical(t) {
        return fail(Failure::Critical.describe());
    }
    let h = match open(t, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ) {
        Ok(h) => h,
        Err(f) => return fail(f.describe()),
    };
    let stem = Path::new(&t.name).file_stem().map_or_else(|| t.name.clone(), |s| s.to_string_lossy().into_owned());
    let dir = std::env::temp_dir();
    let mut path = dir.join(format!("{stem}.DMP"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} ({n}).DMP"));
        n += 1;
    }
    let wpath = wide(path.as_os_str());
    let file = unsafe {
        CreateFileW(wpath.as_ptr(), FILE_GENERIC_WRITE, 0, std::ptr::null(), CREATE_NEW, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut())
    };
    if file == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return fail(format!("can't create {}", path.display()));
    }
    let file = OwnedHandle(file);
    let kind = MiniDumpWithFullMemory
        | MiniDumpWithHandleData
        | MiniDumpWithUnloadedModules
        | MiniDumpWithFullMemoryInfo
        | MiniDumpWithThreadInfo;
    let ok = unsafe { MiniDumpWriteDump(h.0, t.pid, file.0, kind, std::ptr::null(), std::ptr::null(), std::ptr::null()) };
    drop(file);
    if ok == 0 {
        let _ = std::fs::remove_file(&path);
        return fail(Failure::last_error().describe());
    }
    Outcome { message: format!("Dump file of {} written to {}", t.name, path.display()), is_error: false }
}

fn properties(path: &Path) -> Option<Outcome> {
    let w = wide(path.as_os_str());
    let ok = unsafe { SHObjectProperties(std::ptr::null_mut(), SHOP_FILEPATH as u32, w.as_ptr(), std::ptr::null()) };
    (ok == 0).then(|| Outcome { message: format!("Could not show properties of {}", path.display()), is_error: true })
}

fn search_online(query: &str) -> Option<Outcome> {
    let encoded: String = query
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    crate::shell::run_task(&format!("https://www.bing.com/search?q={encoded}"), false)
        .err()
        .map(|e| Outcome { message: e, is_error: true })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    AccessDenied,
    Gone,
    Critical,
    Other(u32),
}

impl Failure {
    fn last_error() -> Self {
        match unsafe { GetLastError() } {
            ERROR_ACCESS_DENIED => Self::AccessDenied,
            // OpenProcess reports a PID that no longer exists this way.
            ERROR_INVALID_PARAMETER => Self::Gone,
            code => Self::Other(code),
        }
    }

    fn describe(self) -> String {
        match self {
            Self::AccessDenied => "access denied (try running as administrator)".into(),
            Self::Gone => "the process has already exited".into(),
            Self::Critical => "it is a critical system process".into(),
            Self::Other(code) => format!("Windows error {code}"),
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn is_critical(t: &ProcTarget) -> bool {
    t.pid == 0 || t.pid == 4 || CRITICAL.iter().any(|c| c.eq_ignore_ascii_case(&t.name))
}

/// Open `t` with `access`, verifying it is still the same process.
fn open(t: &ProcTarget, access: PROCESS_ACCESS_RIGHTS) -> Result<OwnedHandle, Failure> {
    let handle = unsafe { OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, t.pid) };
    if handle.is_null() {
        return Err(Failure::last_error());
    }
    let handle = OwnedHandle(handle);
    if t.start_time != 0 {
        if let Some(created) = creation_unix_secs(&handle) {
            if created.abs_diff(t.start_time) > 1 {
                return Err(Failure::Gone);
            }
        }
    }
    Ok(handle)
}

fn creation_unix_secs(handle: &OwnedHandle) -> Option<u64> {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600; // 1601-01-01 -> 1970-01-01
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let ok = unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Some((ticks / 10_000_000).saturating_sub(EPOCH_DIFF_SECS))
}

fn end_processes(targets: &[ProcTarget]) -> Outcome {
    let mut results = Vec::with_capacity(targets.len());
    let mut ended = Vec::new();
    for t in targets {
        if is_critical(t) {
            results.push(Err(Failure::Critical));
            continue;
        }
        let result = open(t, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE).and_then(|h| {
            if unsafe { TerminateProcess(h.0, 1) } != 0 {
                ended.push(h);
                Ok(())
            } else {
                Err(Failure::last_error())
            }
        });
        results.push(result);
    }

    // Termination is asynchronous; wait (bounded) so the refresh that
    // follows no longer shows the processes.
    let deadline = Instant::now() + EXIT_WAIT;
    for h in &ended {
        let left = deadline.saturating_duration_since(Instant::now());
        unsafe { WaitForSingleObject(h.0, left.as_millis() as u32) };
    }

    summarize(targets, &results, "Ended", "end")
}

fn set_priority(targets: &[ProcTarget], priority: Priority) -> Outcome {
    let results: Vec<_> = targets
        .iter()
        .map(|t| {
            let h = open(t, PROCESS_SET_INFORMATION)?;
            if unsafe { SetPriorityClass(h.0, priority.class()) } != 0 {
                Ok(())
            } else {
                Err(Failure::last_error())
            }
        })
        .collect();
    let done = format!("Set {} priority for", priority.label());
    summarize(targets, &results, &done, "change the priority of")
}

fn set_efficiency(targets: &[ProcTarget], on: bool) -> Outcome {
    let results: Vec<_> = targets
        .iter()
        .map(|t| {
            if is_critical(t) {
                return Err(Failure::Critical);
            }
            let h = open(t, PROCESS_SET_INFORMATION)?;
            // Off: hand QoS back to the system rather than forcing HighQoS.
            let bit = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: if on { bit } else { 0 },
                StateMask: if on { bit } else { 0 },
            };
            let size = size_of_val(&state) as u32;
            if unsafe { SetProcessInformation(h.0, ProcessPowerThrottling, std::ptr::from_ref(&state).cast(), size) } == 0 {
                return Err(Failure::last_error());
            }
            let class = if on { IDLE_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS };
            if unsafe { SetPriorityClass(h.0, class) } == 0 {
                return Err(Failure::last_error());
            }
            Ok(())
        })
        .collect();
    let done = if on { "Turned on Efficiency mode for" } else { "Turned off Efficiency mode for" };
    summarize(targets, &results, done, "change Efficiency mode of")
}

/// Efficiency mode's EcoQoS only takes effect on Windows 11; on Windows 10
/// only the priority part does.
pub fn efficiency_label() -> &'static str {
    static LABEL: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    LABEL.get_or_init(|| {
        if crate::registry::windows_build() >= 22_000 {
            "Efficiency mode"
        } else {
            "Efficiency mode (priority only on Windows 10)"
        }
    })
}

fn open_location(path: &Path) -> Option<Outcome> {
    // explorer needs the quotes inside the /select argument, so build the
    // command line ourselves instead of letting std quote it.
    match Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
    {
        Ok(_) => None,
        Err(e) => Some(Outcome {
            message: format!("Could not open file location: {e}"),
            is_error: true,
        }),
    }
}

fn summarize(
    targets: &[ProcTarget],
    results: &[Result<(), Failure>],
    done: &str,
    attempt: &str,
) -> Outcome {
    if let ([t], [result]) = (targets, results) {
        let what = format!("{} (PID {})", t.name, t.pid);
        return match result {
            Ok(()) => Outcome {
                message: format!("{done} {what}"),
                is_error: false,
            },
            Err(f) => Outcome {
                message: format!("Could not {attempt} {what}: {}", f.describe()),
                is_error: *f != Failure::Gone,
            },
        };
    }

    let ok = results.iter().filter(|r| r.is_ok()).count();
    let count = |want: fn(&Failure) -> bool| {
        results
            .iter()
            .filter(|r| matches!(r, Err(f) if want(f)))
            .count()
    };
    let denied = count(|f| *f == Failure::AccessDenied);
    let gone = count(|f| *f == Failure::Gone);
    let critical = count(|f| *f == Failure::Critical);
    let other = count(|f| matches!(f, Failure::Other(_)));

    let mut message = format!("{done} {ok} of {} processes", targets.len());
    let mut notes = Vec::new();
    if denied > 0 {
        notes.push(format!("{denied} access denied (try running as administrator)"));
    }
    if critical > 0 {
        notes.push(format!("{critical} critical system processes skipped"));
    }
    if gone > 0 {
        notes.push(format!("{gone} already exited"));
    }
    if other > 0 {
        notes.push(format!("{other} failed"));
    }
    if !notes.is_empty() {
        message.push_str(" — ");
        message.push_str(&notes.join(", "));
    }
    Outcome {
        message,
        is_error: denied + critical + other > 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{NtSource, ProcessSource, RawSample};

    fn suspended(pid: u32) -> bool {
        let mut src = NtSource::new();
        let mut raw = RawSample::default();
        src.sample(&mut raw, true);
        raw.processes.iter().find(|p| p.pid == pid).expect("child missing").counters.suspended
    }

    #[test]
    fn suspend_resume_affinity_and_dump_a_child() {
        let mut child = Command::new("cmd").args(["/c", "ping -n 30 127.0.0.1 >nul"]).spawn().unwrap();
        let t = ProcTarget { pid: child.id(), start_time: 0, name: "cmd.exe".into() };

        let o = suspend_resume(std::slice::from_ref(&t), true);
        assert!(!o.is_error, "{}", o.message);
        assert!(suspended(t.pid));
        let o = suspend_resume(std::slice::from_ref(&t), false);
        assert!(!o.is_error, "{}", o.message);
        assert!(!suspended(t.pid));

        let (_, system) = affinity(&t).expect("affinity");
        let one = system.isolate_lowest_one(); // lowest available CPU
        let o = set_affinity(std::slice::from_ref(&t), one);
        assert!(!o.is_error, "{}", o.message);
        assert_eq!(affinity(&t).unwrap().0, one);

        let o = dump(&t);
        assert!(!o.is_error, "{}", o.message);
        let path = PathBuf::from(o.message.rsplit_once(" written to ").unwrap().1);
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let _ = std::fs::remove_file(path);

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn refuses_to_suspend_itself_or_critical_processes() {
        let me = ProcTarget { pid: std::process::id(), start_time: 0, name: "test.exe".into() };
        let lsass = ProcTarget { pid: 4, start_time: 0, name: "System".into() };
        assert!(suspend_resume(&[me], true).is_error);
        assert!(suspend_resume(&[lsass], true).is_error);
    }
}
