//! Network adapters: send/receive throughput from the interface octet
//! counters, plus name, type, link speed and IP addresses.
//!
//! Only physical adapters with a connector are shown (as Task Manager does),
//! so virtual switches, filters and loopback are left out. Adapters are
//! listed every `REDISCOVER_EVERY` samples; in between, each tracked adapter
//! is read with one `GetIfEntry2` call.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ptr;
use std::time::Instant;

use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetAdaptersAddresses, GetIfEntry2, GetIfTable2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2, MIB_IF_TABLE2,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR};

use super::Series;

const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_TYPE_WIFI: u32 = 71;
const IF_TYPE_WWAN: u32 = 243;
const IF_TYPE_WWAN_CDMA: u32 = 244;
const OPER_STATUS_UP: i32 = 1;
// Bits of MIB_IF_ROW2::InterfaceAndOperStatusFlags.
const FLAG_HARDWARE: u8 = 0x01;
const FLAG_FILTER: u8 = 0x02;
const FLAG_CONNECTOR: u8 = 0x04;

#[derive(Clone, Debug, Default)]
pub struct NetPerf {
    pub luid: u64,
    /// "Wi-Fi", "Ethernet 2" (the name shown in Settings).
    pub name: String,
    /// Driver description, e.g. "Intel(R) Wi-Fi 6 AX201 160MHz".
    pub description: String,
    pub kind: &'static str,
    pub connected: bool,
    /// Bits per second.
    pub link_speed: u64,
    /// Bits per second.
    pub send: Series,
    pub receive: Series,
    pub ipv4: Vec<String>,
    pub ipv6: Vec<String>,
}

struct Tracked {
    luid: u64,
    prev: Option<(Instant, u64, u64)>,
}

pub struct NetCollector {
    tracked: Vec<Tracked>,
}

impl NetCollector {
    pub fn new() -> Self {
        Self { tracked: Vec::new() }
    }

    pub fn sample(&mut self, out: &mut Vec<NetPerf>, rediscover: bool) {
        if rediscover {
            self.rediscover(out);
        }
        for (t, perf) in self.tracked.iter_mut().zip(out.iter_mut()) {
            let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
            row.InterfaceLuid.Value = t.luid;
            if unsafe { GetIfEntry2(&mut row) } != 0 {
                continue;
            }
            let now = Instant::now();
            update(perf, &row);
            if let Some((then, rx, tx)) = t.prev {
                let secs = (now - then).as_secs_f64();
                if secs > 0.0 {
                    perf.receive.push((row.InOctets.saturating_sub(rx) as f64 * 8.0 / secs) as f32);
                    perf.send.push((row.OutOctets.saturating_sub(tx) as f64 * 8.0 / secs) as f32);
                }
            }
            t.prev = Some((now, row.InOctets, row.OutOctets));
        }
    }

    fn rediscover(&mut self, out: &mut Vec<NetPerf>) {
        let mut table: *mut MIB_IF_TABLE2 = ptr::null_mut();
        if unsafe { GetIfTable2(&mut table) } != 0 || table.is_null() {
            return;
        }
        // SAFETY: GetIfTable2 returned a table of NumEntries rows.
        let rows = unsafe { std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize) };
        let addresses = ip_addresses();
        let mut tracked = Vec::new();
        let mut perfs = Vec::new();
        for row in rows.iter().filter(|r| is_physical(r)) {
            let luid = unsafe { row.InterfaceLuid.Value };
            let (prev, mut perf) = match self.tracked.iter().position(|t| t.luid == luid) {
                Some(i) => (self.tracked[i].prev, out.get(i).cloned().unwrap_or_default()),
                None => (None, NetPerf::default()),
            };
            perf.luid = luid;
            perf.name = from_wide(&row.Alias);
            perf.description = from_wide(&row.Description);
            perf.kind = match row.Type {
                IF_TYPE_WIFI => "Wi-Fi",
                IF_TYPE_ETHERNET => "Ethernet",
                IF_TYPE_WWAN | IF_TYPE_WWAN_CDMA => "Cellular",
                _ => "Network",
            };
            (perf.ipv4, perf.ipv6) = addresses.get(&luid).cloned().unwrap_or_default();
            update(&mut perf, row);
            tracked.push(Tracked { luid, prev });
            perfs.push(perf);
        }
        unsafe { FreeMibTable(table.cast()) };
        // Connected adapters first, then by name.
        let mut order: Vec<usize> = (0..perfs.len()).collect();
        order.sort_by(|&a, &b| perfs[b].connected.cmp(&perfs[a].connected).then(perfs[a].name.cmp(&perfs[b].name)));
        self.tracked = order.iter().map(|&i| Tracked { luid: tracked[i].luid, prev: tracked[i].prev }).collect();
        *out = order.into_iter().map(|i| std::mem::take(&mut perfs[i])).collect();
    }
}

fn is_physical(row: &MIB_IF_ROW2) -> bool {
    let flags = row.InterfaceAndOperStatusFlags._bitfield;
    flags & FLAG_HARDWARE != 0
        && flags & FLAG_CONNECTOR != 0
        && flags & FLAG_FILTER == 0
        && row.Type != IF_TYPE_SOFTWARE_LOOPBACK
}

fn update(perf: &mut NetPerf, row: &MIB_IF_ROW2) {
    perf.connected = row.OperStatus == OPER_STATUS_UP;
    perf.link_speed = row.ReceiveLinkSpeed.max(row.TransmitLinkSpeed);
    if perf.link_speed == u64::MAX {
        perf.link_speed = 0; // unknown
    }
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// IPv4 and IPv6 unicast addresses per interface LUID.
fn ip_addresses() -> HashMap<u64, (Vec<String>, Vec<String>)> {
    let mut map = HashMap::new();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buf: Vec<u64>;
    loop {
        buf = vec![0; (size as usize).div_ceil(8)];
        let rc = unsafe {
            GetAdaptersAddresses(u32::from(AF_UNSPEC), flags, ptr::null(), buf.as_mut_ptr().cast(), &mut size)
        };
        match rc {
            0 => break,
            111 => continue, // ERROR_BUFFER_OVERFLOW: `size` now holds what is needed
            _ => return map,
        }
    }
    let mut adapter = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !adapter.is_null() {
        // SAFETY: a linked list inside `buf`, built by the API.
        let a = unsafe { &*adapter };
        let entry: &mut (Vec<String>, Vec<String>) = map.entry(unsafe { a.Luid.Value }).or_default();
        let mut u = a.FirstUnicastAddress;
        while !u.is_null() {
            let ua = unsafe { &*u };
            if let Some(addr) = unsafe { format_sockaddr(ua.Address.lpSockaddr) } {
                match addr {
                    Ip::V4(s) => entry.0.push(s),
                    Ip::V6(s) => entry.1.push(s),
                }
            }
            u = ua.Next;
        }
        adapter = a.Next;
    }
    map
}

enum Ip {
    V4(String),
    V6(String),
}

/// # Safety
/// `sa` must be null or point to a valid socket address.
unsafe fn format_sockaddr(sa: *const SOCKADDR) -> Option<Ip> {
    if sa.is_null() {
        return None;
    }
    let family = (*sa).sa_family;
    let bytes = sa.cast::<u8>();
    if family == AF_INET {
        // sockaddr_in: family (2), port (2), address (4)
        let a = std::slice::from_raw_parts(bytes.add(4), 4);
        Some(Ip::V4(Ipv4Addr::new(a[0], a[1], a[2], a[3]).to_string()))
    } else if family == AF_INET6 {
        // sockaddr_in6: family (2), port (2), flowinfo (4), address (16)
        let mut a = [0u8; 16];
        a.copy_from_slice(std::slice::from_raw_parts(bytes.add(8), 16));
        Some(Ip::V6(Ipv6Addr::from(a).to_string()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_adapters_and_measures() {
        let mut c = NetCollector::new();
        let mut out = Vec::new();
        c.sample(&mut out, true);
        std::thread::sleep(std::time::Duration::from_millis(50));
        c.sample(&mut out, false);
        // CI runners have at least one physical (virtualized) NIC; tolerate
        // none rather than fail on unusual hosts.
        for n in &out {
            assert!(!n.name.is_empty());
            if n.connected {
                assert_eq!(n.receive.values().len(), 1);
            }
        }
        eprintln!(
            "adapters: {:?}",
            out.iter().map(|n| (&n.name, n.kind, n.connected, &n.ipv4)).collect::<Vec<_>>()
        );
    }
}
