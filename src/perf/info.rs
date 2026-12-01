//! Hardware facts that don't change while the app runs: CPU model, base
//! speed, topology and caches; installed memory, speed, slots and form
//! factor. Gathered once, off the UI thread, when the Performance page first
//! opens.

use std::ptr;

use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, GetPhysicallyInstalledSystemMemory, GetSystemFirmwareTable, RelationAll,
};
use windows_sys::Win32::System::Threading::{IsProcessorFeaturePresent, PF_VIRT_FIRMWARE_ENABLED};

use crate::shell::wide;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuInfo {
    pub name: String,
    pub base_mhz: u32,
    pub sockets: u32,
    pub cores: u32,
    pub logical: u32,
    /// Total bytes across all cores (L1 = data + instruction).
    pub l1: u64,
    pub l2: u64,
    pub l3: u64,
    pub virtualization: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemInfo {
    /// Installed RAM (including what the hardware reserves).
    pub installed: u64,
    pub modules: MemModules,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemModules {
    pub slots_total: u32,
    pub slots_used: u32,
    /// Configured speed in MT/s.
    pub speed_mts: Option<u32>,
    pub form_factor: Option<&'static str>,
}

#[derive(Clone, Debug, Default)]
pub struct StaticInfo {
    pub cpu: CpuInfo,
    pub mem: MemInfo,
}

pub fn gather() -> StaticInfo {
    let mut cpu = CpuInfo::default();
    let key = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
    cpu.name = reg_string(key, "ProcessorNameString").unwrap_or_default().trim().to_owned();
    cpu.base_mhz = reg_dword(key, "~MHz").unwrap_or(0);
    cpu.virtualization = unsafe { IsProcessorFeaturePresent(PF_VIRT_FIRMWARE_ENABLED) } != 0;
    if let Some(buf) = processor_info() {
        parse_processor_info(&buf, &mut cpu);
    }

    let mut mem = MemInfo::default();
    let mut kb = 0u64;
    if unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) } != 0 {
        mem.installed = kb * 1024;
    }
    if let Some(table) = smbios() {
        mem.modules = parse_smbios_memory(&table);
    }
    StaticInfo { cpu, mem }
}

fn reg_string(key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = [0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len)
    };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn reg_dword(key: &str, value: &str) -> Option<u32> {
    let (k, v) = (wide(key), wide(value));
    let mut out = 0u32;
    let mut len = 4u32;
    let rc = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_DWORD, ptr::null_mut(), ptr::from_mut(&mut out).cast(), &mut len)
    };
    (rc == 0).then_some(out)
}

fn processor_info() -> Option<Vec<u8>> {
    let mut len = 0u32;
    unsafe { GetLogicalProcessorInformationEx(RelationAll, ptr::null_mut(), &mut len) };
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let ok = unsafe { GetLogicalProcessorInformationEx(RelationAll, buf.as_mut_ptr().cast(), &mut len) };
    (ok != 0).then(|| {
        buf.truncate(len as usize);
        buf
    })
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// Parses `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` records (x64 layout):
/// counts packages and cores, logical processors from the core masks, and
/// totals the caches by level.
pub fn parse_processor_info(buf: &[u8], cpu: &mut CpuInfo) {
    const CORE: u32 = 0;
    const CACHE: u32 = 2;
    const PACKAGE: u32 = 3;
    const GROUP_AFFINITY: usize = 16;
    let mut off = 0;
    while let (Some(kind), Some(size)) = (u32_at(buf, off), u32_at(buf, off + 4)) {
        let size = size as usize;
        if size < 8 || off + size > buf.len() {
            break;
        }
        let rec = &buf[off..off + size];
        match kind {
            CORE => {
                cpu.cores += 1;
                // PROCESSOR_RELATIONSHIP: GroupCount at 8+22, masks at 8+24.
                let groups = u16_at(rec, 30).unwrap_or(0) as usize;
                for g in 0..groups {
                    cpu.logical += u64_at(rec, 32 + g * GROUP_AFFINITY).map_or(0, |m| m.count_ones());
                }
            }
            PACKAGE => cpu.sockets += 1,
            CACHE => {
                // CACHE_RELATIONSHIP: Level at 8, CacheSize at 12.
                let size = u64::from(u32_at(rec, 12).unwrap_or(0));
                match rec.get(8) {
                    Some(1) => cpu.l1 += size,
                    Some(2) => cpu.l2 += size,
                    Some(3) => cpu.l3 += size,
                    _ => {}
                }
            }
            _ => {}
        }
        off += size;
    }
}

fn smbios() -> Option<Vec<u8>> {
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    let len = unsafe { GetSystemFirmwareTable(RSMB, 0, ptr::null_mut(), 0) };
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let got = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr().cast(), len) };
    // RawSMBIOSData: 8-byte header (versions, length), then the table.
    let table_len = u32_at(&buf, 4)? as usize;
    (got == len && 8 + table_len <= buf.len()).then(|| buf[8..8 + table_len].to_vec())
}

/// Reads the Memory Device (type 17) structures of an SMBIOS table.
pub fn parse_smbios_memory(table: &[u8]) -> MemModules {
    let mut m = MemModules::default();
    let mut off = 0;
    while off + 4 <= table.len() {
        let kind = table[off];
        let len = usize::from(table[off + 1]);
        if len < 4 || off + len > table.len() {
            break;
        }
        let s = &table[off..off + len];
        if kind == 17 {
            m.slots_total += 1;
            let size = u16_at(s, 0x0C).unwrap_or(0);
            if size != 0 && size != 0xFFFF {
                m.slots_used += 1;
                if m.form_factor.is_none() {
                    m.form_factor = s.get(0x0E).and_then(|&f| form_factor(f));
                }
                // Prefer the configured speed (SMBIOS 2.7+), else the rated one.
                let speed = u16_at(s, 0x20).filter(|&v| v != 0 && v != 0xFFFF).or(u16_at(s, 0x15));
                if let Some(v) = speed.filter(|&v| v != 0 && v != 0xFFFF) {
                    m.speed_mts = Some(m.speed_mts.map_or(u32::from(v), |cur| cur.min(u32::from(v))));
                }
            }
        }
        if kind == 127 {
            break; // end of table
        }
        // Skip the string set after the formatted area: ends with two NULs.
        let mut p = off + len;
        while p + 1 < table.len() && !(table[p] == 0 && table[p + 1] == 0) {
            p += 1;
        }
        off = p + 2;
    }
    m
}

fn form_factor(code: u8) -> Option<&'static str> {
    Some(match code {
        0x09 => "DIMM",
        0x0D => "SODIMM",
        0x0F => "FB-DIMM",
        0x0B => "Row of chips",
        0x10 => "Die",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&kind.to_le_bytes());
        r.extend_from_slice(&((8 + body.len()) as u32).to_le_bytes());
        r.extend_from_slice(body);
        r
    }

    fn core(mask: u64) -> Vec<u8> {
        let mut b = vec![0u8; 24 + 16];
        b[22..24].copy_from_slice(&1u16.to_le_bytes()); // GroupCount
        b[24..32].copy_from_slice(&mask.to_le_bytes());
        record(0, &b)
    }

    fn cache(level: u8, size: u32) -> Vec<u8> {
        let mut b = vec![0u8; 32 + 16];
        b[0] = level;
        b[4..8].copy_from_slice(&size.to_le_bytes());
        record(2, &b)
    }

    #[test]
    fn parses_processor_topology() {
        let mut buf = Vec::new();
        buf.extend(record(3, &[0u8; 40])); // one package
        buf.extend(core(0b11)); // hyper-threaded core
        buf.extend(core(0b1100));
        buf.extend(cache(1, 32 * 1024));
        buf.extend(cache(1, 32 * 1024));
        buf.extend(cache(2, 512 * 1024));
        buf.extend(cache(3, 8 << 20));
        let mut cpu = CpuInfo::default();
        parse_processor_info(&buf, &mut cpu);
        assert_eq!((cpu.sockets, cpu.cores, cpu.logical), (1, 2, 4));
        assert_eq!((cpu.l1, cpu.l2, cpu.l3), (64 * 1024, 512 * 1024, 8 << 20));
    }

    fn mem_device(size_mb: u16, form: u8, speed: u16, configured: u16) -> Vec<u8> {
        let mut s = vec![0u8; 0x22];
        s[0] = 17;
        s[1] = 0x22;
        s[0x0C..0x0E].copy_from_slice(&size_mb.to_le_bytes());
        s[0x0E] = form;
        s[0x15..0x17].copy_from_slice(&speed.to_le_bytes());
        s[0x20..0x22].copy_from_slice(&configured.to_le_bytes());
        s.extend_from_slice(b"DIMM_A1\0\0");
        s
    }

    #[test]
    fn parses_memory_devices() {
        let mut t = Vec::new();
        t.extend(mem_device(8192, 0x0D, 3200, 2933));
        t.extend(mem_device(0, 0x02, 0, 0)); // empty slot
        t.extend(mem_device(8192, 0x0D, 3200, 0)); // no configured speed
        t.extend([127u8, 4, 0, 0, 0, 0]);
        let m = parse_smbios_memory(&t);
        assert_eq!((m.slots_used, m.slots_total), (2, 3));
        assert_eq!(m.form_factor, Some("SODIMM"));
        assert_eq!(m.speed_mts, Some(2933));
    }

    #[test]
    fn gathers_on_this_machine() {
        let info = gather();
        assert!(info.cpu.logical >= 1 && info.cpu.cores >= 1);
        assert!(info.cpu.logical >= info.cpu.cores);
        assert!(!info.cpu.name.is_empty());
        eprintln!("{info:?}");
    }
}
