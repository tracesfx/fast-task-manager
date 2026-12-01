//! GPUs: per-engine utilization and dedicated/shared memory use from the
//! PDH "GPU Engine" and "GPU Adapter Memory" counters (the same source Task
//! Manager uses), and adapter names and memory sizes from D3DKMT.
//!
//! PDH is comparatively expensive (it walks every process's engine
//! instances), so a `GpuCollector` only exists while the Performance page is
//! visible.

use std::collections::{BTreeMap, HashMap};
use std::ptr;

use windows_sys::Wdk::Graphics::Direct3D::{
    D3DKMTCloseAdapter, D3DKMTEnumAdapters2, D3DKMTQueryAdapterInfo, D3DKMT_ADAPTERINFO, D3DKMT_ADAPTERREGISTRYINFO,
    D3DKMT_ADAPTERTYPE, D3DKMT_CLOSEADAPTER, D3DKMT_ENUMADAPTERS2, D3DKMT_QUERYADAPTERINFO, D3DKMT_SEGMENTSIZEINFO,
    KMTQAITYPE_ADAPTERREGISTRYINFO, KMTQAITYPE_ADAPTERTYPE, KMTQAITYPE_GETSEGMENTSIZE,
};
use windows_sys::Win32::Foundation::LUID;
use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA,
};

use super::Series;
use crate::shell::wide;

// D3DKMT_ADAPTERTYPE bits.
const RENDER_SUPPORTED: u32 = 0x1;
const SOFTWARE_DEVICE: u32 = 0x4;

#[derive(Clone, Debug, Default)]
pub struct GpuPerf {
    /// "0x00000000_0x0000C3A1", as in PDH instance names.
    pub luid: String,
    pub name: String,
    /// Highest engine utilization, 0..=100 (Task Manager's headline number).
    pub util: Series,
    /// Utilization per engine type ("3D", "Copy", "VideoDecode", ...), the
    /// busiest engine of each type.
    pub engines: Vec<(String, Series)>,
    pub dedicated_total: u64,
    pub shared_total: u64,
    /// Bytes in use.
    pub dedicated_used: Series,
    pub shared_used: Series,
}

/// A parsed "GPU Engine" instance name:
/// `pid_1234_luid_0x00000000_0x0000C3A1_phys_0_eng_3_engtype_VideoDecode`.
#[derive(Debug, PartialEq, Eq)]
pub struct EngineInstance<'a> {
    pub luid: &'a str,
    pub phys: u32,
    pub eng: u32,
    pub engtype: &'a str,
}

pub fn parse_engine(name: &str) -> Option<EngineInstance<'_>> {
    let rest = &name[name.find("luid_")? + 5..];
    let (luid, rest) = rest.split_at(rest.find("_phys_")?);
    let rest = &rest[6..];
    let (phys, rest) = rest.split_once("_eng_")?;
    let (eng, engtype) = rest.split_once("_engtype_")?;
    Some(EngineInstance { luid, phys: phys.parse().ok()?, eng: eng.parse().ok()?, engtype })
}

/// The LUID part of a "GPU Adapter Memory" instance:
/// `luid_0x00000000_0x0000C3A1_phys_0`.
pub fn parse_adapter(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("luid_")?;
    Some(&rest[..rest.find("_phys_")?])
}

pub fn luid_string(l: LUID) -> String {
    format!("0x{:08X}_0x{:08X}", l.HighPart as u32, l.LowPart)
}

/// Turns the engine instance values into per-adapter numbers: the overall
/// utilization (busiest engine) and the busiest engine of each type. Values
/// of the same engine from different processes add up.
pub fn aggregate_engines<'a>(items: impl Iterator<Item = (&'a str, f64)>) -> HashMap<String, (f32, BTreeMap<String, f32>)> {
    let mut per_engine: HashMap<(String, u32, u32), (String, f64)> = HashMap::new();
    for (name, value) in items {
        let Some(e) = parse_engine(name) else { continue };
        let entry = per_engine
            .entry((e.luid.to_ascii_uppercase(), e.phys, e.eng))
            .or_insert_with(|| (e.engtype.to_owned(), 0.0));
        entry.1 += value;
    }
    let mut out: HashMap<String, (f32, BTreeMap<String, f32>)> = HashMap::new();
    for ((luid, _, _), (engtype, value)) in per_engine {
        let v = value.clamp(0.0, 100.0) as f32;
        let adapter = out.entry(luid).or_default();
        adapter.0 = adapter.0.max(v);
        let t = adapter.1.entry(engtype).or_insert(0.0);
        *t = t.max(v);
    }
    out
}

struct Adapter {
    luid: String,
    name: String,
    dedicated: u64,
    shared: u64,
}

/// Hardware render adapters known to the graphics kernel.
fn adapters() -> Vec<Adapter> {
    let mut enumerate = D3DKMT_ENUMADAPTERS2 { NumAdapters: 0, pAdapters: ptr::null_mut() };
    if unsafe { D3DKMTEnumAdapters2(&mut enumerate) } < 0 || enumerate.NumAdapters == 0 {
        return Vec::new();
    }
    let mut infos: Vec<D3DKMT_ADAPTERINFO> = vec![unsafe { std::mem::zeroed() }; enumerate.NumAdapters as usize];
    enumerate.pAdapters = infos.as_mut_ptr();
    if unsafe { D3DKMTEnumAdapters2(&mut enumerate) } < 0 {
        return Vec::new();
    }
    infos.truncate(enumerate.NumAdapters as usize);

    let mut out = Vec::new();
    for info in &infos {
        let query = |kind, data: *mut core::ffi::c_void, size: usize| {
            let mut q = D3DKMT_QUERYADAPTERINFO {
                hAdapter: info.hAdapter,
                Type: kind,
                pPrivateDriverData: data,
                PrivateDriverDataSize: size as u32,
            };
            let status = unsafe { D3DKMTQueryAdapterInfo(&mut q) };
            status >= 0
        };
        let mut kind: D3DKMT_ADAPTERTYPE = unsafe { std::mem::zeroed() };
        let is_render_hw = query(KMTQAITYPE_ADAPTERTYPE, ptr::from_mut(&mut kind).cast(), size_of_val(&kind)) && {
            let bits = unsafe { kind.Anonymous.Value };
            bits & RENDER_SUPPORTED != 0 && bits & SOFTWARE_DEVICE == 0
        };
        if is_render_hw {
            let mut reg: D3DKMT_ADAPTERREGISTRYINFO = unsafe { std::mem::zeroed() };
            let name = if query(KMTQAITYPE_ADAPTERREGISTRYINFO, ptr::from_mut(&mut reg).cast(), size_of_val(&reg)) {
                let end = reg.AdapterString.iter().position(|&c| c == 0).unwrap_or(reg.AdapterString.len());
                String::from_utf16_lossy(&reg.AdapterString[..end]).trim().to_owned()
            } else {
                String::new()
            };
            let mut seg: D3DKMT_SEGMENTSIZEINFO = unsafe { std::mem::zeroed() };
            let have_seg = query(KMTQAITYPE_GETSEGMENTSIZE, ptr::from_mut(&mut seg).cast(), size_of_val(&seg));
            out.push(Adapter {
                luid: luid_string(info.AdapterLuid),
                name: if name.is_empty() { "GPU".into() } else { name },
                dedicated: if have_seg { seg.DedicatedVideoMemorySize } else { 0 },
                shared: if have_seg { seg.SharedSystemMemorySize } else { 0 },
            });
        }
        let close = D3DKMT_CLOSEADAPTER { hAdapter: info.hAdapter };
        unsafe { D3DKMTCloseAdapter(&close) };
    }
    out
}

pub struct GpuCollector {
    query: isize,
    engine: isize,
    dedicated: isize,
    shared: isize,
    adapters: Vec<Adapter>,
    buf: Vec<u64>,
}

impl GpuCollector {
    pub fn new() -> Self {
        let mut c = Self { query: 0, engine: 0, dedicated: 0, shared: 0, adapters: adapters(), buf: Vec::new() };
        unsafe {
            if PdhOpenQueryW(ptr::null(), 0, &mut c.query) != 0 {
                c.query = 0;
                return c;
            }
            let add = |path: &str, out: &mut isize| {
                let w = wide(path);
                if PdhAddEnglishCounterW(c.query, w.as_ptr(), 0, out) != 0 {
                    *out = 0;
                }
            };
            let (mut e, mut d, mut s) = (0, 0, 0);
            add(r"\GPU Engine(*)\Utilization Percentage", &mut e);
            add(r"\GPU Adapter Memory(*)\Dedicated Usage", &mut d);
            add(r"\GPU Adapter Memory(*)\Shared Usage", &mut s);
            (c.engine, c.dedicated, c.shared) = (e, d, s);
            // Utilization is a rate: it needs a first reading to diff against.
            PdhCollectQueryData(c.query);
        }
        c
    }

    pub fn sample(&mut self, out: &mut Vec<GpuPerf>) {
        if out.len() != self.adapters.len() {
            *out = self
                .adapters
                .iter()
                .map(|a| GpuPerf {
                    luid: a.luid.clone(),
                    name: a.name.clone(),
                    dedicated_total: a.dedicated,
                    shared_total: a.shared,
                    ..Default::default()
                })
                .collect();
        }
        if self.query == 0 || unsafe { PdhCollectQueryData(self.query) } != 0 {
            return;
        }

        let engines = {
            let items = self.read(self.engine);
            aggregate_engines(items.iter().map(|(n, v)| (n.as_str(), *v)))
        };
        let mem = |items: Vec<(String, f64)>| -> HashMap<String, f64> {
            let mut m = HashMap::new();
            for (name, v) in items {
                if let Some(luid) = parse_adapter(&name) {
                    *m.entry(luid.to_ascii_uppercase()).or_insert(0.0) += v;
                }
            }
            m
        };
        let dedicated = mem(self.read(self.dedicated));
        let shared = mem(self.read(self.shared));

        for gpu in out.iter_mut() {
            let key = gpu.luid.to_ascii_uppercase();
            let (util, types) = engines.get(&key).cloned().unwrap_or_default();
            gpu.util.push(util);
            for (engtype, v) in &types {
                match gpu.engines.iter_mut().find(|(t, _)| t == engtype) {
                    Some((_, s)) => s.push(*v),
                    None => {
                        let mut s = Series::default();
                        s.push(*v);
                        gpu.engines.push((engtype.clone(), s));
                    }
                }
            }
            // Engines with no instance this time (idle, no process using them).
            for (t, s) in &mut gpu.engines {
                if !types.contains_key(t) {
                    s.push(0.0);
                }
            }
            gpu.dedicated_used.push(dedicated.get(&key).copied().unwrap_or(0.0) as f32);
            gpu.shared_used.push(shared.get(&key).copied().unwrap_or(0.0) as f32);
        }
    }

    /// Current (instance name, value) pairs of a wildcard counter.
    fn read(&mut self, counter: isize) -> Vec<(String, f64)> {
        if counter == 0 {
            return Vec::new();
        }
        let (mut size, mut count) = (0u32, 0u32);
        let rc = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, ptr::null_mut()) };
        if rc != PDH_MORE_DATA || size == 0 {
            return Vec::new();
        }
        self.buf.resize((size as usize).div_ceil(8), 0);
        let items = self.buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        if unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, items) } != 0 {
            return Vec::new();
        }
        // SAFETY: PDH wrote `count` items (names point into the same buffer).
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

impl Drop for GpuCollector {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe { PdhCloseQuery(self.query) };
        }
    }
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
    fn parses_instance_names() {
        let e = parse_engine("pid_1234_luid_0x00000000_0x0000C3A1_phys_0_eng_3_engtype_VideoDecode").unwrap();
        assert_eq!(e, EngineInstance { luid: "0x00000000_0x0000C3A1", phys: 0, eng: 3, engtype: "VideoDecode" });
        assert!(parse_engine("garbage").is_none());
        assert_eq!(parse_adapter("luid_0x00000000_0x0000C3A1_phys_0"), Some("0x00000000_0x0000C3A1"));
        assert_eq!(parse_adapter("nope"), None);
        assert_eq!(luid_string(LUID { LowPart: 0xC3A1, HighPart: 0 }), "0x00000000_0x0000C3A1");
    }

    #[test]
    fn aggregates_engines() {
        let items = [
            ("pid_1_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 30.0),
            ("pid_2_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 25.0),
            ("pid_2_luid_0x0_0xA_phys_0_eng_1_engtype_Copy", 10.0),
            ("pid_3_luid_0x0_0xa_phys_0_eng_5_engtype_3D", 70.0),
            ("pid_9_luid_0x0_0xB_phys_0_eng_0_engtype_3D", 90.0),
        ];
        let a = aggregate_engines(items.into_iter());
        let (util, types) = &a["0X0_0XA"];
        assert_eq!(*util, 70.0); // engine 5 alone; engine 0 is 55
        assert_eq!(types["3D"], 70.0);
        assert_eq!(types["Copy"], 10.0);
        assert_eq!(a["0X0_0XB"].0, 90.0);
    }

    #[test]
    fn collector_runs() {
        let mut c = GpuCollector::new();
        let mut out = Vec::new();
        c.sample(&mut out);
        c.sample(&mut out);
        // CI runners may have no GPU at all; just make sure nothing breaks.
        for g in &out {
            assert!(!g.name.is_empty());
        }
        eprintln!("gpus: {:?}", out.iter().map(|g| (&g.name, g.dedicated_total)).collect::<Vec<_>>());
    }
}
