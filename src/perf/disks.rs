//! Physical disks: activity from `IOCTL_DISK_PERFORMANCE` (cumulative
//! counters, turned into rates here), plus model, bus, SSD/HDD, capacity and
//! which drive letters live on each disk. Disks are opened with no access
//! rights, which needs no admin, and the handles are kept between samples.

use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BusTypeNvme, BusTypeSata, BusTypeUsb, CreateFileW, GetFileAttributesW, FILE_SHARE_READ, FILE_SHARE_WRITE,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
};
use windows_sys::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
    DISK_GEOMETRY_EX, DISK_PERFORMANCE, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_PERFORMANCE,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_DESCRIPTOR, STORAGE_DEVICE_NUMBER,
    STORAGE_PROPERTY_QUERY,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::Series;
use crate::disk::volumes;
use crate::shell::wide;

const MAX_DISKS: u32 = 32;

#[derive(Clone, Debug, Default)]
pub struct DiskPerf {
    pub index: u32,
    /// Model, e.g. "Samsung SSD 980 PRO 1TB".
    pub model: String,
    /// "SSD (NVMe)", "HDD", "Removable (USB)", ...
    pub kind: String,
    /// "C: D:"
    pub letters: String,
    pub capacity: u64,
    /// Total size of its volumes.
    pub formatted: u64,
    pub system_disk: bool,
    pub page_file: bool,
    /// Active time, 0..=100.
    pub active: Series,
    /// Bytes per second.
    pub read: Series,
    pub write: Series,
    /// Average time per I/O over the last sample, in milliseconds.
    pub response_ms: f32,
}

/// The cumulative counters we use from `DISK_PERFORMANCE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub bytes_read: i64,
    pub bytes_written: i64,
    /// Time spent on reads / writes / idle, and the query timestamp, all in
    /// 100 ns units.
    pub read_time: i64,
    pub write_time: i64,
    pub idle_time: i64,
    pub query_time: i64,
    pub reads: u32,
    pub writes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rates {
    pub active_pct: f32,
    pub read_bps: f32,
    pub write_bps: f32,
    pub response_ms: f32,
}

/// Rates between two readings of the same disk.
pub fn rates(prev: &Counters, cur: &Counters) -> Rates {
    let span = (cur.query_time - prev.query_time).max(0);
    if span == 0 {
        return Rates { active_pct: 0.0, read_bps: 0.0, write_bps: 0.0, response_ms: 0.0 };
    }
    let secs = span as f64 / 1e7;
    let idle = (cur.idle_time - prev.idle_time).clamp(0, span);
    let ios = u64::from(cur.reads.wrapping_sub(prev.reads)) + u64::from(cur.writes.wrapping_sub(prev.writes));
    let busy = (cur.read_time - prev.read_time).max(0) + (cur.write_time - prev.write_time).max(0);
    Rates {
        active_pct: ((1.0 - idle as f64 / span as f64) * 100.0).clamp(0.0, 100.0) as f32,
        read_bps: ((cur.bytes_read - prev.bytes_read).max(0) as f64 / secs) as f32,
        write_bps: ((cur.bytes_written - prev.bytes_written).max(0) as f64 / secs) as f32,
        response_ms: if ios > 0 { (busy as f64 / ios as f64 / 1e4) as f32 } else { 0.0 },
    }
}

struct Disk {
    handle: OwnedHandle,
    index: u32,
    prev: Option<Counters>,
}

pub struct DiskCollector {
    disks: Vec<Disk>,
}

impl DiskCollector {
    pub fn new() -> Self {
        Self { disks: Vec::new() }
    }

    /// Updates `out` with a new reading of every disk; `rediscover` re-lists
    /// disks and their volumes (disks come and go rarely).
    pub fn sample(&mut self, out: &mut Vec<DiskPerf>, rediscover: bool) {
        if rediscover {
            self.rediscover(out);
        }
        for (disk, perf) in self.disks.iter_mut().zip(out.iter_mut()) {
            let Some(cur) = read_counters(disk.handle.as_raw_handle() as HANDLE) else {
                continue;
            };
            if let Some(prev) = &disk.prev {
                let r = rates(prev, &cur);
                perf.active.push(r.active_pct);
                perf.read.push(r.read_bps);
                perf.write.push(r.write_bps);
                perf.response_ms = r.response_ms;
            }
            disk.prev = Some(cur);
        }
    }

    fn rediscover(&mut self, out: &mut Vec<DiskPerf>) {
        let mut disks = Vec::new();
        let mut perfs = Vec::new();
        for index in 0..MAX_DISKS {
            let Some(handle) = open(&format!(r"\\.\PhysicalDrive{index}")) else { continue };
            let h = handle.as_raw_handle() as HANDLE;
            // Disks without performance counters (some virtual ones) are skipped.
            if read_counters(h).is_none() {
                continue;
            }
            // Keep history and the last reading of disks we already had.
            let (prev, mut perf) = match self.disks.iter().position(|d| d.index == index) {
                Some(i) => (self.disks[i].prev, out.get(i).cloned().unwrap_or_default()),
                None => (None, DiskPerf::default()),
            };
            perf.index = index;
            describe(h, &mut perf);
            disks.push(Disk { handle, index, prev });
            perfs.push(perf);
        }
        assign_volumes(&mut perfs);
        self.disks = disks;
        *out = perfs;
    }
}

fn open(path: &str) -> Option<OwnedHandle> {
    let w = wide(path);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            0, // no access needed for these IOCTLs, and none needs admin
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: a valid handle we own from here on.
    Some(unsafe { <OwnedHandle as std::os::windows::io::FromRawHandle>::from_raw_handle(h as _) })
}

/// Runs an IOCTL into `out`. Returns the bytes written.
fn ioctl<I>(h: HANDLE, code: u32, input: Option<&I>, out: &mut [u8]) -> Option<usize> {
    let mut returned = 0u32;
    let (inp, in_len) = match input {
        Some(i) => (ptr::from_ref(i).cast(), size_of::<I>() as u32),
        None => (ptr::null(), 0),
    };
    let ok = unsafe {
        DeviceIoControl(h, code, inp, in_len, out.as_mut_ptr().cast(), out.len() as u32, &mut returned, ptr::null_mut())
    };
    (ok != 0).then_some(returned as usize)
}

/// Reads a plain struct out of an IOCTL result.
fn ioctl_struct<T: Copy, I>(h: HANDLE, code: u32, input: Option<&I>) -> Option<T> {
    let mut buf = vec![0u64; size_of::<T>().div_ceil(8) + 64];
    let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 8) };
    let n = ioctl(h, code, input, bytes)?;
    // SAFETY: the buffer is 8-aligned and at least `size_of::<T>()` long.
    (n >= size_of::<T>()).then(|| unsafe { ptr::read(buf.as_ptr().cast::<T>()) })
}

fn read_counters(h: HANDLE) -> Option<Counters> {
    let p: DISK_PERFORMANCE = ioctl_struct::<_, ()>(h, IOCTL_DISK_PERFORMANCE, None)?;
    Some(Counters {
        bytes_read: p.BytesRead,
        bytes_written: p.BytesWritten,
        read_time: p.ReadTime,
        write_time: p.WriteTime,
        idle_time: p.IdleTime,
        query_time: p.QueryTime,
        reads: p.ReadCount,
        writes: p.WriteCount,
    })
}

fn describe(h: HANDLE, perf: &mut DiskPerf) {
    let query = |id| STORAGE_PROPERTY_QUERY { PropertyId: id, QueryType: PropertyStandardQuery, AdditionalParameters: [0] };

    let mut buf = vec![0u8; 1024];
    let mut bus = None;
    let mut removable = false;
    if let Some(n) = ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query(StorageDeviceProperty)), &mut buf) {
        if n >= size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
            // SAFETY: checked length; read unaligned from the byte buffer.
            let d: STORAGE_DEVICE_DESCRIPTOR = unsafe { ptr::read_unaligned(buf.as_ptr().cast()) };
            let field = |off: u32| ascii_at(&buf[..n], off as usize);
            let vendor = field(d.VendorIdOffset);
            let product = field(d.ProductIdOffset);
            perf.model = match (vendor.as_str(), product.as_str()) {
                ("", p) => p.to_owned(),
                (v, p) if p.starts_with(v) => p.to_owned(),
                (v, p) => format!("{v} {p}"),
            };
            bus = Some(d.BusType);
            removable = d.RemovableMedia != 0;
        }
    }
    let seek: Option<DEVICE_SEEK_PENALTY_DESCRIPTOR> =
        ioctl_struct(h, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query(StorageDeviceSeekPenaltyProperty)));
    let media = match seek.map(|s| s.IncursSeekPenalty != 0) {
        Some(false) => "SSD",
        Some(true) => "HDD",
        None if removable => "Removable",
        None => "Disk",
    };
    let bus = match bus {
        Some(b) if b == BusTypeNvme => " (NVMe)",
        Some(b) if b == BusTypeSata => " (SATA)",
        Some(b) if b == BusTypeUsb => " (USB)",
        _ => "",
    };
    perf.kind = format!("{media}{bus}");
    let geometry: Option<DISK_GEOMETRY_EX> = ioctl_struct::<_, ()>(h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, None);
    perf.capacity = geometry.map_or(0, |g| g.DiskSize.max(0) as u64);
}

/// The NUL-terminated ASCII string at `off` in an IOCTL result, trimmed.
fn ascii_at(buf: &[u8], off: usize) -> String {
    if off == 0 || off >= buf.len() {
        return String::new();
    }
    let s = &buf[off..];
    let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..end]).trim().to_owned()
}

/// Fills letters, formatted size, system disk and page file from the
/// mounted volumes.
fn assign_volumes(perfs: &mut [DiskPerf]) {
    for p in perfs.iter_mut() {
        p.letters.clear();
        p.formatted = 0;
        p.system_disk = false;
        p.page_file = false;
    }
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    for v in volumes::list() {
        let letter = v.letter();
        let Some(h) = open(&format!(r"\\.\{letter}")) else { continue };
        let number: Option<STORAGE_DEVICE_NUMBER> =
            ioctl_struct::<_, ()>(h.as_raw_handle() as HANDLE, IOCTL_STORAGE_GET_DEVICE_NUMBER, None);
        let Some(p) = number.and_then(|n| perfs.iter_mut().find(|p| p.index == n.DeviceNumber)) else {
            continue; // e.g. a volume spanning disks, or a network drive
        };
        if !p.letters.is_empty() {
            p.letters.push(' ');
        }
        p.letters.push_str(&letter);
        p.formatted += v.total;
        p.system_disk |= letter.eq_ignore_ascii_case(&system_drive);
        let pagefile = wide(format!(r"{letter}\pagefile.sys"));
        p.page_file |= unsafe { GetFileAttributesW(pagefile.as_ptr()) } != INVALID_FILE_ATTRIBUTES;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_rates() {
        let prev = Counters { query_time: 0, idle_time: 0, ..Default::default() };
        let cur = Counters {
            query_time: 10_000_000, // 1 s
            idle_time: 7_500_000,
            bytes_read: 2_000_000,
            bytes_written: 500_000,
            reads: 3,
            writes: 1,
            read_time: 30_000, // 3 ms
            write_time: 10_000,
        };
        let r = rates(&prev, &cur);
        assert!((r.active_pct - 25.0).abs() < 1e-3);
        assert_eq!(r.read_bps, 2_000_000.0);
        assert_eq!(r.write_bps, 500_000.0);
        assert!((r.response_ms - 1.0).abs() < 1e-6);
        // No time passed: nothing to report.
        assert_eq!(rates(&cur, &cur).active_pct, 0.0);
    }

    #[test]
    fn reads_ascii_fields() {
        let buf = b"\0\0\0\0  Samsung SSD  \0rest";
        assert_eq!(ascii_at(buf, 4), "Samsung SSD");
        assert_eq!(ascii_at(buf, 0), "");
        assert_eq!(ascii_at(buf, 99), "");
    }

    #[test]
    fn finds_the_system_disk() {
        let mut c = DiskCollector::new();
        let mut out = Vec::new();
        c.sample(&mut out, true);
        c.sample(&mut out, false);
        assert!(!out.is_empty(), "no physical disks found");
        let sys = out.iter().find(|d| d.system_disk).expect("no system disk");
        assert!(sys.capacity > 0 && sys.formatted > 0);
        assert!(sys.letters.contains(':'));
        assert_eq!(sys.active.values().len(), 1);
        eprintln!("{:?}", out.iter().map(|d| (&d.model, &d.kind, &d.letters)).collect::<Vec<_>>());
    }
}
