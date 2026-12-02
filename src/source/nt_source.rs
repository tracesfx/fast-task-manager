//! Native backend: one `NtQuerySystemInformation(SystemProcessInformation)`
//! call returns every process with its CPU times, memory, I/O counters,
//! handle/thread counts and threads, so a sample costs one syscall instead of
//! opening each process. The executable path is the only per-process query,
//! made once per process lifetime and cached.
//!
//! System CPU comes from `SystemProcessorPerformanceInformation` (per-core
//! idle/kernel/user times; percentages are computed here from deltas), and
//! memory from `GlobalMemoryStatusEx` + `GetPerformanceInfo`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation, SystemProcessorPerformanceInformation,
};
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;

use super::handle::{image_path, filetime_to_unix_secs};
use super::{ProcessSource, RawProcess, RawSample};
use crate::model::{ProcCounters, SystemTotals};

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
/// Thread state "Waiting" with wait reason "Suspended".
const THREAD_STATE_WAITING: u32 = 5;
const WAIT_REASON_SUSPENDED: u32 = 5;
/// The process list grows; ask for this much more than the last size.
const BUFFER_SLACK: usize = 64 * 1024;
const MAX_CORES: usize = 256;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

/// `SYSTEM_PROCESS_INFORMATION` with the fields the SDK header leaves
/// "reserved" spelled out (layout as in Process Hacker's phnt).
#[repr(C)]
#[allow(dead_code)]
struct ProcessEntry {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UnicodeString,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
    handle_count: u32,
    session_id: u32,
    unique_process_key: usize,
    peak_virtual_size: usize,
    virtual_size: usize,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_page_count: usize,
    read_operation_count: i64,
    write_operation_count: i64,
    other_operation_count: i64,
    read_transfer_count: i64,
    write_transfer_count: i64,
    other_transfer_count: i64,
}

/// `SYSTEM_THREAD_INFORMATION`; one per thread, right after its process.
#[repr(C)]
#[allow(dead_code)]
struct ThreadEntry {
    kernel_time: i64,
    user_time: i64,
    create_time: i64,
    wait_time: u32,
    start_address: usize,
    client_process: usize,
    client_thread: usize,
    priority: i32,
    base_priority: i32,
    context_switches: u32,
    thread_state: u32,
    wait_reason: u32,
}

// The layouts above must match what the kernel writes (x64).
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ProcessEntry>() == 0x100);
    assert!(std::mem::offset_of!(ProcessEntry, image_name) == 0x38);
    assert!(std::mem::offset_of!(ProcessEntry, unique_process_id) == 0x50);
    assert!(std::mem::offset_of!(ProcessEntry, page_fault_count) == 0x80);
    assert!(std::mem::offset_of!(ProcessEntry, read_operation_count) == 0xD0);
    assert!(size_of::<ThreadEntry>() == 0x50);
    assert!(std::mem::offset_of!(ThreadEntry, thread_state) == 0x44);
};

struct Known {
    name: String,
    exe: Option<PathBuf>,
    /// Sample generation in which the process was last seen.
    seen: u64,
}

/// Per-core times from the previous sample, in 100 ns units.
#[derive(Clone, Copy, Default)]
struct CoreTimes {
    idle: i64,
    total: i64,
}

pub struct NtSource {
    /// Holds the process list; `u64` keeps it 8-byte aligned.
    buf: Vec<u64>,
    known: HashMap<(u32, u64), Known>,
    generation: u64,
    prev_cores: Vec<CoreTimes>,
}

impl NtSource {
    pub fn new() -> Self {
        let mut s = Self {
            buf: vec![0; 512 * 1024 / 8],
            known: HashMap::new(),
            generation: 0,
            prev_cores: Vec::new(),
        };
        // Baseline for the first CPU percentages.
        let mut scratch = SystemTotals::default();
        s.cpu(&mut scratch);
        s
    }

    /// Fills `buf` with the process list. Returns its length in bytes.
    fn query_processes(&mut self) -> Option<usize> {
        for _ in 0..8 {
            let mut needed = 0u32;
            let status = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    self.buf.as_mut_ptr().cast(),
                    (self.buf.len() * 8) as u32,
                    &mut needed,
                )
            };
            if status >= 0 {
                return Some(needed as usize);
            }
            if status != STATUS_INFO_LENGTH_MISMATCH {
                return None;
            }
            let bytes = (needed as usize).max(self.buf.len() * 8) + BUFFER_SLACK;
            self.buf = vec![0; bytes.div_ceil(8)];
        }
        None
    }

    fn processes(&mut self, out: &mut Vec<RawProcess>) {
        out.clear();
        let Some(len) = self.query_processes() else { return };
        self.generation += 1;
        let gen = self.generation;
        let base = self.buf.as_ptr().cast::<u8>();
        let start = base as usize;
        let end = start + len.min(self.buf.len() * 8);
        let mut off = 0usize;
        loop {
            if off + size_of::<ProcessEntry>() > len {
                break;
            }
            // SAFETY: bounds checked above; the kernel writes entries at
            // `next_entry_offset` steps inside the returned length.
            let e = unsafe { std::ptr::read_unaligned(base.add(off).cast::<ProcessEntry>()) };
            let pid = e.unique_process_id as u32;

            let threads_at = off + size_of::<ProcessEntry>();
            let thread_count = e.number_of_threads as usize;
            let suspended = thread_count > 0
                && threads_at + thread_count * size_of::<ThreadEntry>() <= len
                && (0..thread_count).all(|i| {
                    let t = unsafe {
                        std::ptr::read_unaligned(
                            base.add(threads_at + i * size_of::<ThreadEntry>()).cast::<ThreadEntry>(),
                        )
                    };
                    t.thread_state == THREAD_STATE_WAITING && t.wait_reason == WAIT_REASON_SUSPENDED
                });

            let start_time = if e.create_time > 0 { filetime_to_unix_secs(e.create_time as u64) } else { 0 };
            let known = self.known.entry((pid, start_time)).or_insert_with(|| {
                let name = image_name(&e.image_name, start, end, pid);
                let exe = if pid <= 4 { None } else { image_path(pid) };
                Known { name, exe, seen: gen }
            });
            known.seen = gen;

            let parent = e.inherited_from_unique_process_id as u32;
            out.push(RawProcess {
                pid,
                // PID 0 is the idle process, not anyone's real parent.
                parent_pid: (parent != 0 && parent != pid).then_some(parent),
                name: known.name.clone(),
                exe: known.exe.clone(),
                cpu_time: Duration::from_nanos((e.user_time.max(0) as u64 + e.kernel_time.max(0) as u64) * 100),
                working_set: e.working_set_size as u64,
                private_bytes: e.pagefile_usage as u64,
                read_bytes_total: e.read_transfer_count.max(0) as u64,
                write_bytes_total: e.write_transfer_count.max(0) as u64,
                start_time,
                counters: ProcCounters {
                    threads: e.number_of_threads,
                    handles: e.handle_count,
                    session_id: e.session_id,
                    base_priority: e.base_priority,
                    private_working_set: e.working_set_private_size.max(0) as u64,
                    peak_working_set: e.peak_working_set_size as u64,
                    paged_pool: e.quota_paged_pool_usage as u64,
                    nonpaged_pool: e.quota_non_paged_pool_usage as u64,
                    page_faults: e.page_fault_count,
                    read_ops: e.read_operation_count.max(0) as u64,
                    write_ops: e.write_operation_count.max(0) as u64,
                    other_ops: e.other_operation_count.max(0) as u64,
                    other_bytes: e.other_transfer_count.max(0) as u64,
                    suspended,
                },
            });

            if e.next_entry_offset == 0 {
                break;
            }
            off += e.next_entry_offset as usize;
        }
        self.known.retain(|_, k| k.seen == gen);
    }

    fn cpu(&mut self, system: &mut SystemTotals) {
        let mut cores = [SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION {
            IdleTime: 0,
            KernelTime: 0,
            UserTime: 0,
            Reserved1: [0; 2],
            Reserved2: 0,
        }; MAX_CORES];
        let mut len = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessorPerformanceInformation,
                cores.as_mut_ptr().cast(),
                size_of_val(&cores) as u32,
                &mut len,
            )
        };
        system.per_core_percent.clear();
        if status < 0 {
            system.cpu_percent = 0.0;
            return;
        }
        let count = (len as usize / size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>()).min(MAX_CORES);
        let now: Vec<CoreTimes> = cores[..count]
            .iter()
            .map(|c| CoreTimes {
                idle: c.IdleTime,
                // Kernel time includes idle time.
                total: c.KernelTime + c.UserTime,
            })
            .collect();
        let fresh = self.prev_cores.len() != count;
        let (mut idle_sum, mut total_sum) = (0i64, 0i64);
        for (i, cur) in now.iter().enumerate() {
            let prev = if fresh { *cur } else { self.prev_cores[i] };
            let (idle, total) = (cur.idle - prev.idle, cur.total - prev.total);
            idle_sum += idle;
            total_sum += total;
            system.per_core_percent.push(busy_percent(idle, total));
        }
        system.cpu_percent = busy_percent(idle_sum, total_sum);
        self.prev_cores = now;
    }
}

fn busy_percent(idle: i64, total: i64) -> f32 {
    if total <= 0 {
        return 0.0;
    }
    ((total - idle.clamp(0, total)) as f64 * 100.0 / total as f64) as f32
}

/// Decodes the process image name, which points into our own buffer.
fn image_name(s: &UnicodeString, start: usize, end: usize, pid: u32) -> String {
    let p = s.buffer as usize;
    let bytes = usize::from(s.length);
    if pid == 0 {
        return "System Idle Process".into();
    }
    if s.buffer.is_null() || bytes == 0 || p < start || p + bytes > end || !p.is_multiple_of(2) {
        return if pid == 4 { "System".into() } else { format!("PID {pid}") };
    }
    // SAFETY: checked to lie inside the buffer the kernel filled.
    let units = unsafe { std::slice::from_raw_parts(s.buffer, bytes / 2) };
    String::from_utf16_lossy(units)
}

fn memory(system: &mut SystemTotals) {
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        system.total_memory = status.ullTotalPhys;
        system.used_memory = status.ullTotalPhys.saturating_sub(status.ullAvailPhys);
    }
    let mut perf: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetPerformanceInfo(&mut perf, size_of::<PERFORMANCE_INFORMATION>() as u32) } != 0 {
        let page = perf.PageSize as u64;
        system.commit_total = perf.CommitTotal as u64 * page;
        system.commit_limit = perf.CommitLimit as u64 * page;
        system.cached = perf.SystemCache as u64 * page;
        system.paged_pool = perf.KernelPaged as u64 * page;
        system.nonpaged_pool = perf.KernelNonpaged as u64 * page;
        system.handles = perf.HandleCount;
        system.threads = perf.ThreadCount;
        system.processes = perf.ProcessCount;
    }
}

impl ProcessSource for NtSource {
    fn sample(&mut self, out: &mut RawSample, processes: bool) {
        self.cpu(&mut out.system);
        if processes {
            self.processes(&mut out.processes);
        } else {
            out.processes.clear();
        }
        memory(&mut out.system);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_percent_handles_edges() {
        assert_eq!(busy_percent(0, 0), 0.0);
        assert_eq!(busy_percent(50, 100), 50.0);
        assert_eq!(busy_percent(150, 100), 0.0);
        assert_eq!(busy_percent(-5, 100), 100.0);
    }

    #[test]
    fn samples_this_process() {
        let mut src = NtSource::new();
        let mut raw = RawSample::default();
        src.sample(&mut raw, true);
        let me = std::process::id();
        let p = raw.processes.iter().find(|p| p.pid == me).expect("own process missing");
        assert!(p.counters.threads >= 1);
        assert!(p.counters.handles > 0);
        assert!(p.working_set > 0 && p.private_bytes > 0);
        assert!(p.counters.private_working_set <= p.working_set);
        assert!(p.start_time > 1_600_000_000);
        assert!(!p.counters.suspended);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(p.exe.as_deref().map(|e| e.file_name()), Some(exe.file_name()));
        assert!(p.name.eq_ignore_ascii_case(&exe.file_name().unwrap().to_string_lossy()));
        // The parent (cargo / the test harness) is in the list too.
        let parent = p.parent_pid.expect("no parent");
        assert!(raw.processes.iter().any(|q| q.pid == parent));

        let names: Vec<&str> = raw.processes.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"System Idle Process"));
        assert!(names.contains(&"System"));

        let sys = &raw.system;
        assert!(!sys.per_core_percent.is_empty());
        assert!(sys.total_memory > 0 && sys.used_memory <= sys.total_memory);
        assert!(sys.commit_total > 0 && sys.commit_total <= sys.commit_limit);
        assert!(sys.handles > 0 && sys.threads > 0);
    }

    /// Prints the average cost of a sample for both backends (CI shows it).
    #[cfg(feature = "sysinfo")]
    #[test]
    fn sample_cost_vs_sysinfo() {
        fn avg(src: &mut dyn ProcessSource) -> (Duration, usize) {
            let mut raw = RawSample::default();
            src.sample(&mut raw, true); // warm caches (exe paths)
            let started = std::time::Instant::now();
            const N: u32 = 20;
            for _ in 0..N {
                src.sample(&mut raw, true);
            }
            (started.elapsed() / N, raw.processes.len())
        }
        let (nt, n1) = avg(&mut NtSource::new());
        let (si, n2) = avg(&mut crate::source::SysinfoSource::new());
        eprintln!("sample cost: native {nt:?} ({n1} processes), sysinfo {si:?} ({n2} processes)");
        assert!(n1 > 0 && n2 > 0);
    }

    #[test]
    fn cpu_time_grows_with_work() {
        let mut src = NtSource::new();
        let mut raw = RawSample::default();
        let me = std::process::id();
        src.sample(&mut raw, true);
        let before = raw.processes.iter().find(|p| p.pid == me).unwrap().cpu_time;
        let spin = std::time::Instant::now();
        let mut x = 0u64;
        while spin.elapsed() < Duration::from_millis(200) {
            x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
        }
        src.sample(&mut raw, true);
        let after = raw.processes.iter().find(|p| p.pid == me).unwrap().cpu_time;
        assert!(after > before, "{before:?} -> {after:?}");
        assert!(raw.system.cpu_percent > 0.0);
    }
}
