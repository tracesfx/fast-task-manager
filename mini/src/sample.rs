//! Two cheap data sources:
//!
//! * one `NtQuerySystemInformation(SystemProcessInformation)` call for every
//!   process name and working set (no per-process `OpenProcess`), and
//! * PDH wildcard counters for per-process GPU utilization and GPU memory,
//!   plus adapter-level used memory.
//!
//! Rows are grouped by image name so the treemaps show one tile per app
//! rather than dozens of `chrome.exe` tiles. `Totals` also carries RAM and
//! GPU-memory capacity so the UI can show free and unattributed space.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use windows_sys::Wdk::Graphics::Direct3D::{
    D3DKMTCloseAdapter, D3DKMTEnumAdapters2, D3DKMTQueryAdapterInfo, D3DKMT_ADAPTERINFO,
    D3DKMT_ADAPTERTYPE, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2, D3DKMT_QUERYADAPTERINFO,
    D3DKMT_SEGMENTSIZEINFO, KMTQAITYPE_ADAPTERTYPE, KMTQAITYPE_GETSEGMENTSIZE,
};
use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_MORE_DATA,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const BUFFER_SLACK: usize = 64 * 1024;
const RENDER_SUPPORTED: u32 = 0x1;
const SOFTWARE_DEVICE: u32 = 0x4;

#[derive(Clone, Debug, Default)]
pub struct Row {
    /// Display name (image name without `.exe`).
    pub name: String,
    /// Processes folded into this row, so a tile can end the whole group.
    pub pids: Vec<u32>,
    /// Busiest GPU engine, percent; summed per group and capped at 100.
    pub gpu: f32,
    /// Dedicated + shared GPU memory, bytes.
    pub gpu_mem: u64,
    /// Private working set, bytes.
    pub ram: u64,
}

/// Capacity numbers used to draw the "Empty" (unused) and "System / shared"
/// (used but not attributed to a process) tiles.
#[derive(Clone, Debug, Default)]
pub struct Totals {
    pub ram_total: u64,
    pub ram_avail: u64,
    /// Sum of dedicated + shared memory across hardware adapters.
    pub gpu_mem_total: u64,
    /// Adapter-level dedicated + shared usage (PDH).
    pub gpu_mem_used: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub rows: Vec<Row>,
    pub totals: Totals,
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

/// `SYSTEM_PROCESS_INFORMATION` with the reserved fields spelled out.
/// Layout is the stable x64 one used by Process Hacker's phnt.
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

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ProcessEntry>() == 0x100);
    assert!(std::mem::offset_of!(ProcessEntry, image_name) == 0x38);
    assert!(std::mem::offset_of!(ProcessEntry, unique_process_id) == 0x50);
    assert!(std::mem::offset_of!(ProcessEntry, working_set_private_size) == 0x8);
};

pub struct Sampler {
    /// Holds the kernel's process list; `u64` keeps it 8-byte aligned.
    buf: Vec<u64>,
    pdh: Pdh,
    /// Dedicated + shared capacity, from D3DKMT; 0 if unavailable.
    gpu_mem_total: u64,
}

impl Sampler {
    pub fn new() -> Self {
        let (dedicated, shared) = adapter_memory_totals();
        Self {
            buf: vec![0; 512 * 1024 / 8],
            pdh: Pdh::new(),
            gpu_mem_total: dedicated.saturating_add(shared),
        }
    }

    /// Reads memory/names, then merges GPU counters into the same rows.
    pub fn sample(&mut self) -> Snapshot {
        let mut names: HashMap<u32, String> = HashMap::new();
        let mut rows: HashMap<String, Row> = HashMap::new();
        self.read_processes(&mut names, &mut rows);

        let mut gpu_mem_used = 0u64;
        let query = self.pdh.query;
        if query != 0 && unsafe { PdhCollectQueryData(query) } == 0 {
            let mut gpu: HashMap<u32, f32> = HashMap::new();
            let engine = self.pdh.engine;
            for (instance, value) in self.pdh.read(engine) {
                let Some(pid) = parse_pid(&instance) else { continue };
                let v = value.clamp(0.0, 100.0) as f32;
                let slot = gpu.entry(pid).or_insert(0.0);
                if v > *slot {
                    *slot = v;
                }
            }

            let mut mem: HashMap<u32, u64> = HashMap::new();
            for counter in [self.pdh.dedicated, self.pdh.shared] {
                for (instance, value) in self.pdh.read(counter) {
                    let Some(pid) = parse_pid(&instance) else { continue };
                    *mem.entry(pid).or_insert(0) += value.max(0.0) as u64;
                }
            }

            for (pid, v) in gpu {
                let name = names.get(&pid).cloned().unwrap_or_else(|| fallback_name(pid));
                let row = row_for_pid(&mut rows, &name, pid);
                row.gpu = (row.gpu + v).min(100.0);
            }
            for (pid, bytes) in mem {
                let name = names.get(&pid).cloned().unwrap_or_else(|| fallback_name(pid));
                let row = row_for_pid(&mut rows, &name, pid);
                row.gpu_mem = row.gpu_mem.saturating_add(bytes);
            }

            // Adapter-level totals, so "System / shared" and "Empty" are not
            // guesses from the process list alone.
            for counter in [self.pdh.adapter_dedicated, self.pdh.adapter_shared] {
                for (_, value) in self.pdh.read(counter) {
                    gpu_mem_used = gpu_mem_used.saturating_add(value.max(0.0) as u64);
                }
            }
        }

        let mut out: Vec<Row> = rows
            .into_values()
            .filter(|r| r.ram > 0 || r.gpu > 0.0 || r.gpu_mem > 0)
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.ram));

        let (ram_total, ram_avail) = memory_totals();
        Snapshot {
            rows: out,
            totals: Totals {
                ram_total,
                ram_avail,
                gpu_mem_total: self.gpu_mem_total,
                gpu_mem_used,
            },
        }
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

    fn read_processes(&mut self, names: &mut HashMap<u32, String>, rows: &mut HashMap<String, Row>) {
        let Some(len) = self.query_processes() else { return };
        let capacity = self.buf.len() * 8;
        let len = len.min(capacity);
        let base = self.buf.as_ptr().cast::<u8>();
        let start = base as usize;
        let end = start + len;
        let mut off = 0usize;

        while off + size_of::<ProcessEntry>() <= len {
            // SAFETY: bounds checked above; the kernel writes entries at
            // `next_entry_offset` steps inside the returned length.
            let e = unsafe { ptr::read_unaligned(base.add(off).cast::<ProcessEntry>()) };
            let pid = e.unique_process_id as u32;
            if pid != 0 {
                let display = display_name(&image_name(&e.image_name, start, end, pid));
                names.insert(pid, display.clone());

                let private = e.working_set_private_size.max(0) as u64;
                let bytes = if private > 0 {
                    private
                } else {
                    e.working_set_size as u64
                };
                if bytes > 0 {
                    let row = row_for_pid(rows, &display, pid);
                    row.ram = row.ram.saturating_add(bytes);
                }
            }
            if e.next_entry_offset == 0 {
                break;
            }
            off += e.next_entry_offset as usize;
        }
    }
}

fn row_for<'a>(rows: &'a mut HashMap<String, Row>, name: &str) -> &'a mut Row {
    let key = name.to_ascii_lowercase();
    rows.entry(key).or_insert_with(|| Row {
        name: name.to_owned(),
        ..Row::default()
    })
}

/// Like `row_for`, remembering which process contributed to the row.
fn row_for_pid<'a>(rows: &'a mut HashMap<String, Row>, name: &str, pid: u32) -> &'a mut Row {
    let row = row_for(rows, name);
    if !row.pids.contains(&pid) {
        row.pids.push(pid);
    }
    row
}

fn fallback_name(pid: u32) -> String {
    if pid == 4 {
        "System".into()
    } else {
        format!("PID {pid}")
    }
}

/// `pid_1234_luid_..._engtype_3D` -> `1234`.
fn parse_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("pid_")?;
    rest[..rest.find('_')?].parse().ok()
}

/// Decodes the process image name, which points into our own buffer.
fn image_name(s: &UnicodeString, start: usize, end: usize, pid: u32) -> String {
    if pid == 0 {
        return "System Idle Process".into();
    }
    let p = s.buffer as usize;
    let bytes = usize::from(s.length);
    if s.buffer.is_null() || bytes == 0 || p < start || p + bytes > end || !p.is_multiple_of(2) {
        return if pid == 4 {
            "System".into()
        } else {
            format!("PID {pid}")
        };
    }
    // SAFETY: checked to lie inside the buffer the kernel filled.
    let units = unsafe { std::slice::from_raw_parts(s.buffer, bytes / 2) };
    String::from_utf16_lossy(units)
}

/// `chrome.exe` -> `chrome`; leaves odd names alone.
fn display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".exe") {
        trimmed[..trimmed.len() - 4].to_owned()
    } else if trimmed.is_empty() {
        "System".into()
    } else {
        trimmed.to_owned()
    }
}

fn memory_totals() -> (u64, u64) {
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        (status.ullTotalPhys, status.ullAvailPhys)
    } else {
        (0, 0)
    }
}

/// Dedicated + shared capacity of the hardware render adapters.
fn adapter_memory_totals() -> (u64, u64) {
    let mut enumerate = D3DKMT_ENUMADAPTERS2 {
        NumAdapters: 0,
        pAdapters: ptr::null_mut(),
    };
    if unsafe { D3DKMTEnumAdapters2(&mut enumerate) } < 0 || enumerate.NumAdapters == 0 {
        return (0, 0);
    }
    let mut infos: Vec<D3DKMT_ADAPTERINFO> =
        vec![unsafe { std::mem::zeroed() }; enumerate.NumAdapters as usize];
    enumerate.pAdapters = infos.as_mut_ptr();
    if unsafe { D3DKMTEnumAdapters2(&mut enumerate) } < 0 {
        return (0, 0);
    }
    infos.truncate(enumerate.NumAdapters as usize);

    let mut dedicated = 0u64;
    let mut shared = 0u64;
    for info in &infos {
        let query = |kind, data: *mut c_void, size: usize| {
            let mut q = D3DKMT_QUERYADAPTERINFO {
                hAdapter: info.hAdapter,
                Type: kind,
                pPrivateDriverData: data,
                PrivateDriverDataSize: size as u32,
            };
            unsafe { D3DKMTQueryAdapterInfo(&mut q) >= 0 }
        };
        let mut adapter_type: D3DKMT_ADAPTERTYPE = unsafe { std::mem::zeroed() };
        let is_render_hw = query(
            KMTQAITYPE_ADAPTERTYPE,
            ptr::from_mut(&mut adapter_type).cast(),
            size_of::<D3DKMT_ADAPTERTYPE>(),
        ) && {
            let bits = unsafe { adapter_type.Anonymous.Value };
            bits & RENDER_SUPPORTED != 0 && bits & SOFTWARE_DEVICE == 0
        };
        if is_render_hw {
            let mut seg: D3DKMT_SEGMENTSIZEINFO = unsafe { std::mem::zeroed() };
            if query(
                KMTQAITYPE_GETSEGMENTSIZE,
                ptr::from_mut(&mut seg).cast(),
                size_of::<D3DKMT_SEGMENTSIZEINFO>(),
            ) {
                dedicated = dedicated.saturating_add(seg.DedicatedVideoMemorySize);
                shared = shared.saturating_add(seg.SharedSystemMemorySize);
            }
        }
        let close = D3DKMT_CLOSEADAPTER {
            hAdapter: info.hAdapter,
        };
        unsafe { D3DKMTCloseAdapter(&close) };
    }
    (dedicated, shared)
}

/// PDH GPU counters. Kept alive for the life of the process; the wildcard
/// queries are only collected once per sample, not on repaint.
struct Pdh {
    query: isize,
    engine: isize,
    dedicated: isize,
    shared: isize,
    adapter_dedicated: isize,
    adapter_shared: isize,
    /// Backing storage for `PDH_FMT_COUNTERVALUE_ITEM_W` arrays.
    buf: Vec<u64>,
}

impl Pdh {
    fn new() -> Self {
        let mut p = Self {
            query: 0,
            engine: 0,
            dedicated: 0,
            shared: 0,
            adapter_dedicated: 0,
            adapter_shared: 0,
            buf: Vec::new(),
        };
        unsafe {
            if PdhOpenQueryW(ptr::null(), 0, &mut p.query) != 0 {
                p.query = 0;
                return p;
            }
            p.engine = add_counter(p.query, r"\GPU Engine(*)\Utilization Percentage");
            p.dedicated = add_counter(p.query, r"\GPU Process Memory(*)\Dedicated Usage");
            p.shared = add_counter(p.query, r"\GPU Process Memory(*)\Shared Usage");
            p.adapter_dedicated = add_counter(p.query, r"\GPU Adapter Memory(*)\Dedicated Usage");
            p.adapter_shared = add_counter(p.query, r"\GPU Adapter Memory(*)\Shared Usage");
            // Utilization is a rate; take a baseline now so the first real
            // sample (a fraction of a second later) has valid data.
            PdhCollectQueryData(p.query);
        }
        p
    }

    fn read(&mut self, counter: isize) -> Vec<(String, f64)> {
        if counter == 0 {
            return Vec::new();
        }
        let (mut size, mut count) = (0u32, 0u32);
        let rc = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                ptr::null_mut(),
            )
        };
        if rc != PDH_MORE_DATA || size == 0 {
            return Vec::new();
        }
        self.buf.resize((size as usize).div_ceil(8), 0);
        let items = self.buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        if unsafe {
            PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, items)
        } != 0
        {
            return Vec::new();
        }
        // SAFETY: PDH wrote `count` items; names point into the same buffer.
        let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
        items
            .iter()
            .filter(|i| matches!(i.FmtValue.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA))
            .filter_map(|i| {
                let name = unsafe { pwstr(i.szName) }?;
                Some((name, unsafe { i.FmtValue.Anonymous.doubleValue }))
            })
            .collect()
    }
}

impl Drop for Pdh {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe { PdhCloseQuery(self.query) };
        }
    }
}

fn add_counter(query: isize, path: &str) -> isize {
    let w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut counter = 0;
    if unsafe { PdhAddEnglishCounterW(query, w.as_ptr(), 0, &mut counter) } != 0 {
        return 0;
    }
    counter
}

/// # Safety
/// `p` must be null or a NUL-terminated UTF-16 string.
unsafe fn pwstr(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pid_from_instances() {
        assert_eq!(
            parse_pid("pid_1234_luid_0x0_0xA_phys_0_eng_1_engtype_3D"),
            Some(1234)
        );
        assert_eq!(parse_pid("luid_0x0_0xA_phys_0"), None);
        assert_eq!(parse_pid("pid_77_luid_0x0"), Some(77));
    }

    #[test]
    fn strips_exe_case_insensitively() {
        assert_eq!(display_name("chrome.exe"), "chrome");
        assert_eq!(display_name("Code.EXE"), "Code");
        assert_eq!(display_name("svchost"), "svchost");
    }
}
