//! Data sources: the process list and physical memory (one NT call and one
//! Win32 call), and per-process GPU numbers from PDH (only while a GPU view
//! is showing).

use std::collections::HashMap;
use std::ptr;

use windows_sys::Wdk::Graphics::Direct3D::{
    D3DKMTCloseAdapter, D3DKMTEnumAdapters2, D3DKMTQueryAdapterInfo, D3DKMT_ADAPTERINFO, D3DKMT_ADAPTERTYPE,
    D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2, D3DKMT_QUERYADAPTERINFO, D3DKMT_SEGMENTSIZEINFO, KMTQAITYPE_ADAPTERTYPE,
    KMTQAITYPE_GETSEGMENTSIZE,
};
use windows_sys::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

pub struct Proc {
    pub pid: u32,
    pub name: String,
    /// Private working set: memory only this process uses, so the sum over
    /// processes never double-counts shared pages.
    pub private: u64,
}

/// Physical memory (bytes): installed, and available (free + standby cache).
pub fn memory() -> (u64, u64) {
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (0, 0);
    }
    (m.ullTotalPhys, m.ullAvailPhys)
}

/// `SYSTEM_PROCESS_INFORMATION` field offsets (x64, as in phnt).
const OFF_NEXT: usize = 0x00;
const OFF_PRIVATE: usize = 0x08;
const OFF_NAME_LEN: usize = 0x38;
const OFF_NAME_PTR: usize = 0x40;
const OFF_PID: usize = 0x50;
const ENTRY_MIN: usize = 0x58;

#[derive(Default)]
pub struct Procs {
    /// `u64` keeps the buffer 8-byte aligned.
    buf: Vec<u64>,
}

impl Procs {
    pub fn read(&mut self, out: &mut Vec<Proc>) {
        out.clear();
        if self.buf.is_empty() {
            self.buf = vec![0; 256 * 1024 / 8];
        }
        let mut len = 0usize;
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
                len = needed as usize;
                break;
            }
            if status != STATUS_INFO_LENGTH_MISMATCH {
                return;
            }
            self.buf = vec![0; (needed as usize + 64 * 1024).div_ceil(8)];
        }
        let base = self.buf.as_ptr().cast::<u8>();
        let len = len.min(self.buf.len() * 8);
        let (lo, hi) = (base as usize, base as usize + len);
        let mut off = 0usize;
        while off + ENTRY_MIN <= len {
            // SAFETY: bounds checked above; the kernel wrote entries at
            // `next` steps inside the returned length.
            let rd = |o: usize| unsafe { base.add(off + o) };
            let next = unsafe { ptr::read_unaligned(rd(OFF_NEXT).cast::<u32>()) } as usize;
            let private = unsafe { ptr::read_unaligned(rd(OFF_PRIVATE).cast::<i64>()) }.max(0) as u64;
            let name_len = unsafe { ptr::read_unaligned(rd(OFF_NAME_LEN).cast::<u16>()) } as usize / 2;
            let name_ptr = unsafe { ptr::read_unaligned(rd(OFF_NAME_PTR).cast::<usize>()) };
            let pid = unsafe { ptr::read_unaligned(rd(OFF_PID).cast::<usize>()) } as u32;
            if pid != 0 {
                let ok = name_len > 0 && name_ptr >= lo && name_ptr + name_len * 2 <= hi;
                let name = if ok {
                    let w = unsafe { std::slice::from_raw_parts(name_ptr as *const u16, name_len) };
                    String::from_utf16_lossy(w)
                } else if pid == 4 {
                    "System".into()
                } else {
                    format!("pid {pid}")
                };
                out.push(Proc { pid, name, private });
            }
            if next == 0 {
                break;
            }
            off += next;
        }
    }
}

#[derive(Default)]
pub struct GpuSample {
    /// Per process: utilization % (busiest engine).
    pub util: HashMap<u32, f64>,
    /// Per process: bytes of GPU memory.
    pub mem: HashMap<u32, f64>,
    /// Bytes in use on the adapters, and their capacity.
    pub used: f64,
    pub total: u64,
}

pub struct Gpu {
    query: isize,
    engine: isize,
    proc_mem: isize,
    adapter_mem: isize,
    total: u64,
    buf: Vec<u64>,
}

impl Gpu {
    pub fn new() -> Self {
        crate::crash::trace("gpu: adapter_sizes");
        let (dedicated, shared) = adapter_sizes();
        crate::crash::trace("gpu: pdh open");
        // Integrated GPUs may have no dedicated memory at all.
        let use_shared = dedicated == 0;
        let mut g = Gpu { query: 0, engine: 0, proc_mem: 0, adapter_mem: 0, total: if use_shared { shared } else { dedicated }, buf: Vec::new() };
        unsafe {
            if PdhOpenQueryW(ptr::null(), 0, &mut g.query) != 0 {
                g.query = 0;
                return g;
            }
            let kind = if use_shared { "Shared" } else { "Dedicated" };
            g.engine = counter(g.query, r"\GPU Engine(*)\Utilization Percentage");
            g.proc_mem = counter(g.query, &format!(r"\GPU Process Memory(*)\{kind} Usage"));
            g.adapter_mem = counter(g.query, &format!(r"\GPU Adapter Memory(*)\{kind} Usage"));
            crate::crash::trace("gpu: counters added, first collect");
            // Utilization is a rate: the first reading is only a baseline.
            PdhCollectQueryData(g.query);
            crate::crash::trace("gpu: first collect done");
        }
        g
    }

    pub fn has_util(&self) -> bool {
        self.engine != 0
    }

    pub fn has_mem(&self) -> bool {
        self.proc_mem != 0
    }

    pub fn sample(&mut self) -> GpuSample {
        let mut s = GpuSample { total: self.total, ..Default::default() };
        if self.query == 0 || unsafe { PdhCollectQueryData(self.query) } != 0 {
            return s;
        }
        crate::crash::trace("gpu: read engines");
        for (name, v) in read(&mut self.buf, self.engine) {
            if let Some(pid) = pid_of(&name) {
                // Task Manager's per-process figure: the busiest engine.
                let e = s.util.entry(pid).or_insert(0.0);
                *e = e.max(v.clamp(0.0, 100.0));
            }
        }
        crate::crash::trace("gpu: read process memory");
        for (name, v) in read(&mut self.buf, self.proc_mem) {
            if let Some(pid) = pid_of(&name) {
                *s.mem.entry(pid).or_insert(0.0) += v.max(0.0);
            }
        }
        crate::crash::trace("gpu: read adapter memory");
        s.used = read(&mut self.buf, self.adapter_mem).iter().map(|(_, v)| *v).sum();
        crate::crash::trace("gpu: sampled");
        s
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe { PdhCloseQuery(self.query) };
        }
    }
}

/// PID of a per-process instance name (`pid_1234_luid_...`).
fn pid_of(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("pid_")?;
    rest[..rest.find('_')?].parse().ok()
}

fn counter(query: isize, path: &str) -> isize {
    let w: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut c = 0;
    if unsafe { PdhAddEnglishCounterW(query, w.as_ptr(), 0, &mut c) } != 0 {
        return 0;
    }
    c
}

fn read(buf: &mut Vec<u64>, counter: isize) -> Vec<(String, f64)> {
    if counter == 0 {
        return Vec::new();
    }
    let (mut size, mut count) = (0u32, 0u32);
    let rc = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, ptr::null_mut()) };
    if rc != PDH_MORE_DATA || size == 0 {
        return Vec::new();
    }
    buf.resize((size as usize).div_ceil(8), 0);
    let items = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    if unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, items) } != 0 {
        return Vec::new();
    }
    // SAFETY: PDH wrote `count` items; names point into the same buffer.
    let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
    items
        .iter()
        .filter(|i| matches!(i.FmtValue.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA))
        .filter_map(|i| {
            let p = i.szName;
            if p.is_null() {
                return None;
            }
            let mut n = 0;
            while unsafe { *p.add(n) } != 0 {
                n += 1;
            }
            let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) });
            Some((name, unsafe { i.FmtValue.Anonymous.doubleValue }))
        })
        .collect()
}

/// Dedicated and shared video memory summed over hardware render adapters.
fn adapter_sizes() -> (u64, u64) {
    const RENDER_SUPPORTED: u32 = 0x1;
    const SOFTWARE_DEVICE: u32 = 0x4;
    let mut e = D3DKMT_ENUMADAPTERS2 { NumAdapters: 0, pAdapters: ptr::null_mut() };
    if unsafe { D3DKMTEnumAdapters2(&mut e) } < 0 || e.NumAdapters == 0 {
        return (0, 0);
    }
    let mut infos: Vec<D3DKMT_ADAPTERINFO> = vec![unsafe { std::mem::zeroed() }; e.NumAdapters as usize];
    e.pAdapters = infos.as_mut_ptr();
    if unsafe { D3DKMTEnumAdapters2(&mut e) } < 0 {
        return (0, 0);
    }
    infos.truncate(e.NumAdapters as usize);
    let (mut ded, mut sh) = (0, 0);
    for info in &infos {
        let query = |kind, data: *mut core::ffi::c_void, size: usize| {
            let mut q = D3DKMT_QUERYADAPTERINFO {
                hAdapter: info.hAdapter,
                Type: kind,
                pPrivateDriverData: data,
                PrivateDriverDataSize: size as u32,
            };
            (unsafe { D3DKMTQueryAdapterInfo(&mut q) }) >= 0
        };
        let mut kind: D3DKMT_ADAPTERTYPE = unsafe { std::mem::zeroed() };
        let hw = query(KMTQAITYPE_ADAPTERTYPE, ptr::from_mut(&mut kind).cast(), size_of_val(&kind)) && {
            let bits = unsafe { kind.Anonymous.Value };
            bits & RENDER_SUPPORTED != 0 && bits & SOFTWARE_DEVICE == 0
        };
        if hw {
            let mut seg: D3DKMT_SEGMENTSIZEINFO = unsafe { std::mem::zeroed() };
            if query(KMTQAITYPE_GETSEGMENTSIZE, ptr::from_mut(&mut seg).cast(), size_of_val(&seg)) {
                ded += seg.DedicatedVideoMemorySize;
                sh += seg.SharedSystemMemorySize;
            }
        }
        unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: info.hAdapter }) };
    }
    (ded, sh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pid() {
        assert_eq!(pid_of("pid_77_luid_0x0_0xA_phys_0"), Some(77));
        assert_eq!(pid_of("luid_0x0"), None);
    }

    #[test]
    fn reads_processes_and_memory() {
        let mut p = Procs::default();
        let mut v = Vec::new();
        p.read(&mut v);
        assert!(v.iter().any(|x| x.pid == std::process::id()));
        let (total, avail) = memory();
        assert!(total > 0 && avail <= total);
        let mut g = Gpu::new();
        g.sample();
        g.sample(); // runners may have no GPU; only make sure nothing breaks
    }
}
