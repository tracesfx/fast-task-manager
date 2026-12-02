//! Columns of the Details page: label, width, how a process's value is
//! displayed, and a sort key quantized to what is displayed (so rows that
//! look equal never swap places because of hidden precision).
//!
//! Columns whose `source` isn't `Basic` need data the sampler only collects
//! on demand: `ProcExtras` (`Demand::extras`), GPU counters (`Demand::gpu`)
//! or the network trace (`Demand::net`, admin only).

use std::cmp::Ordering;

use crate::format;
use crate::model::{ProcessInfo, Virtualization};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Col {
    Name,
    Pid,
    Status,
    User,
    Session,
    Cpu,
    CpuTime,
    PrivateWs,
    WorkingSet,
    PeakWs,
    Commit,
    PagedPool,
    NonpagedPool,
    PageFaults,
    BasePriority,
    Handles,
    Threads,
    IoReads,
    IoWrites,
    IoOther,
    IoOtherBytes,
    DiskRead,
    DiskWrite,
    ParentPid,
    RunningFor,
    Platform,
    Elevated,
    Uac,
    Dep,
    Description,
    Company,
    Path,
    CommandLine,
    Gpu,
    GpuEngine,
    GpuDedicated,
    GpuShared,
    Network,
    NetSent,
    NetReceived,
}

/// Where a column's data comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Every sample.
    Basic,
    /// `ProcExtras`.
    Extras,
    Gpu,
    /// The ETW network trace; needs admin.
    Net,
}

pub struct ColDef {
    pub col: Col,
    /// Stable id for settings.
    pub id: &'static str,
    pub label: &'static str,
    pub width: f32,
    /// Numbers are right-aligned and sort descending first.
    pub numeric: bool,
    pub source: Source,
}

const fn c(col: Col, id: &'static str, label: &'static str, width: f32, numeric: bool, source: Source) -> ColDef {
    ColDef { col, id, label, width, numeric, source }
}

pub const ALL: &[ColDef] = &[
    c(Col::Name, "name", "Name", 200.0, false, Source::Basic),
    c(Col::Pid, "pid", "PID", 60.0, true, Source::Basic),
    c(Col::Status, "status", "Status", 80.0, false, Source::Basic),
    c(Col::User, "user", "User name", 140.0, false, Source::Extras),
    c(Col::Session, "session", "Session ID", 70.0, true, Source::Basic),
    c(Col::Cpu, "cpu", "CPU", 50.0, true, Source::Basic),
    c(Col::CpuTime, "cpu_time", "CPU time", 80.0, true, Source::Basic),
    c(Col::PrivateWs, "private_ws", "Memory (private working set)", 110.0, true, Source::Basic),
    c(Col::WorkingSet, "working_set", "Working set", 90.0, true, Source::Basic),
    c(Col::PeakWs, "peak_ws", "Peak working set", 100.0, true, Source::Basic),
    c(Col::Commit, "commit", "Commit size", 90.0, true, Source::Basic),
    c(Col::PagedPool, "paged_pool", "Paged pool", 80.0, true, Source::Basic),
    c(Col::NonpagedPool, "nonpaged_pool", "NP pool", 70.0, true, Source::Basic),
    c(Col::PageFaults, "page_faults", "Page faults", 90.0, true, Source::Basic),
    c(Col::BasePriority, "priority", "Base priority", 90.0, false, Source::Basic),
    c(Col::Handles, "handles", "Handles", 65.0, true, Source::Basic),
    c(Col::Threads, "threads", "Threads", 60.0, true, Source::Basic),
    c(Col::IoReads, "io_reads", "I/O reads", 80.0, true, Source::Basic),
    c(Col::IoWrites, "io_writes", "I/O writes", 80.0, true, Source::Basic),
    c(Col::IoOther, "io_other", "I/O other", 80.0, true, Source::Basic),
    c(Col::IoOtherBytes, "io_other_bytes", "I/O other bytes", 100.0, true, Source::Basic),
    c(Col::DiskRead, "disk_read", "Disk read", 80.0, true, Source::Basic),
    c(Col::DiskWrite, "disk_write", "Disk write", 80.0, true, Source::Basic),
    c(Col::ParentPid, "ppid", "Parent PID", 70.0, true, Source::Basic),
    c(Col::RunningFor, "running_for", "Running for", 90.0, true, Source::Basic),
    c(Col::Platform, "platform", "Architecture", 80.0, false, Source::Extras),
    c(Col::Elevated, "elevated", "Elevated", 65.0, false, Source::Extras),
    c(Col::Uac, "uac", "UAC virtualization", 110.0, false, Source::Extras),
    c(Col::Dep, "dep", "Data Execution Prevention", 90.0, false, Source::Extras),
    c(Col::Description, "description", "Description", 220.0, false, Source::Extras),
    c(Col::Company, "company", "Company", 160.0, false, Source::Extras),
    c(Col::Path, "path", "Image path name", 280.0, false, Source::Basic),
    c(Col::CommandLine, "command_line", "Command line", 360.0, false, Source::Extras),
    c(Col::Gpu, "gpu", "GPU", 50.0, true, Source::Gpu),
    c(Col::GpuEngine, "gpu_engine", "GPU engine", 110.0, false, Source::Gpu),
    c(Col::GpuDedicated, "gpu_dedicated", "Dedicated GPU memory", 120.0, true, Source::Gpu),
    c(Col::GpuShared, "gpu_shared", "Shared GPU memory", 110.0, true, Source::Gpu),
    c(Col::Network, "network", "Network", 80.0, true, Source::Net),
    c(Col::NetSent, "net_sent", "Network sent", 90.0, true, Source::Net),
    c(Col::NetReceived, "net_received", "Network received", 100.0, true, Source::Net),
];

/// Task Manager's default Details columns.
pub const DEFAULT: &[Col] = &[
    Col::Name,
    Col::Pid,
    Col::Status,
    Col::User,
    Col::Cpu,
    Col::PrivateWs,
    Col::Platform,
    Col::Description,
];

pub fn def(col: Col) -> &'static ColDef {
    ALL.iter().find(|d| d.col == col).expect("every column has a definition")
}

pub fn from_ids(ids: &str) -> Vec<Col> {
    let mut cols: Vec<Col> = ids
        .split(',')
        .filter_map(|id| ALL.iter().find(|d| d.id == id.trim()))
        .map(|d| d.col)
        .collect();
    if !cols.contains(&Col::Name) {
        cols.insert(0, Col::Name);
    }
    cols.dedup();
    cols
}

pub fn to_ids(cols: &[Col]) -> String {
    cols.iter().map(|&c| def(c).id).collect::<Vec<_>>().join(",")
}

/// Sort key: numbers compare as numbers, text case-insensitively.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Num(i64),
    Text(String),
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Key::Num(a), Key::Num(b)) => a.cmp(b),
            (Key::Text(a), Key::Text(b)) => a.cmp(b),
            (Key::Num(_), Key::Text(_)) => Ordering::Less,
            (Key::Text(_), Key::Num(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn priority_label(base: i32) -> &'static str {
    match base {
        ..=4 => "Low",
        5..=7 => "Below normal",
        8 => "Normal",
        9..=12 => "Above normal",
        13..=23 => "High",
        _ => "Realtime",
    }
}

fn yes_no(b: Option<bool>, yes: &'static str, no: &'static str) -> &'static str {
    match b {
        Some(true) => yes,
        Some(false) => no,
        None => "",
    }
}

/// The text shown for `col`. `now` is the snapshot time (Unix seconds).
pub fn text(col: Col, p: &ProcessInfo, now: u64) -> String {
    let c = &p.counters;
    let x = p.extras.as_deref();
    match col {
        Col::Name => p.name.clone(),
        Col::Pid => p.pid.to_string(),
        Col::Status => if c.suspended {
            "Suspended"
        } else if p.efficiency {
            "Efficiency mode"
        } else {
            "Running"
        }
        .into(),
        Col::User => x.and_then(|x| x.user.clone()).unwrap_or_default(),
        Col::Session => c.session_id.to_string(),
        Col::Cpu => format!("{:02.0}", p.cpu_percent),
        Col::CpuTime => format::elapsed(p.cpu_time.as_secs()),
        Col::PrivateWs => format::mem(c.private_working_set),
        Col::WorkingSet => format::mem(p.working_set),
        Col::PeakWs => format::mem(c.peak_working_set),
        Col::Commit => format::mem(p.private_bytes),
        Col::PagedPool => kb(c.paged_pool),
        Col::NonpagedPool => kb(c.nonpaged_pool),
        Col::PageFaults => format::count(u64::from(c.page_faults)),
        Col::BasePriority => priority_label(c.base_priority).into(),
        Col::Handles => format::count(u64::from(c.handles)),
        Col::Threads => format::count(u64::from(c.threads)),
        Col::IoReads => format::count(c.read_ops),
        Col::IoWrites => format::count(c.write_ops),
        Col::IoOther => format::count(c.other_ops),
        Col::IoOtherBytes => format::bytes(c.other_bytes),
        Col::DiskRead => format::rate(p.disk_read_per_sec),
        Col::DiskWrite => format::rate(p.disk_write_per_sec),
        Col::ParentPid => p.parent_pid.map(|v| v.to_string()).unwrap_or_default(),
        Col::RunningFor if p.start_time != 0 => format::elapsed(now.saturating_sub(p.start_time)),
        Col::RunningFor => String::new(),
        Col::Platform => x.and_then(|x| x.platform).map_or("", |p| p.label()).into(),
        Col::Elevated => yes_no(x.and_then(|x| x.elevated), "Yes", "No").into(),
        Col::Uac => match x.and_then(|x| x.virtualization) {
            Some(Virtualization::NotAllowed) => "Not allowed",
            Some(Virtualization::Disabled) => "Disabled",
            Some(Virtualization::Enabled) => "Enabled",
            None => "",
        }
        .into(),
        Col::Dep => yes_no(x.and_then(|x| x.dep), "Enabled", "Disabled").into(),
        Col::Description => x.and_then(|x| x.description.clone()).unwrap_or_default(),
        Col::Company => x.and_then(|x| x.company.clone()).unwrap_or_default(),
        Col::Path => p.exe.as_ref().map(|e| e.display().to_string()).unwrap_or_default(),
        Col::CommandLine => x.and_then(|x| x.command_line.clone()).unwrap_or_default(),
        Col::Gpu => p.gpu.as_ref().map(|g| format!("{:02.0}", g.util)).unwrap_or_default(),
        Col::GpuEngine => p.gpu.as_ref().and_then(|g| g.engine.clone()).unwrap_or_default(),
        Col::GpuDedicated => p.gpu.as_ref().map(|g| kb(g.dedicated)).unwrap_or_default(),
        Col::GpuShared => p.gpu.as_ref().map(|g| kb(g.shared)).unwrap_or_default(),
        Col::Network => p.net.map(|n| format::bits(n.total_per_sec() as f64 * 8.0)).unwrap_or_default(),
        Col::NetSent => p.net.map(|n| format::bits(n.sent_per_sec as f64 * 8.0)).unwrap_or_default(),
        Col::NetReceived => p.net.map(|n| format::bits(n.received_per_sec as f64 * 8.0)).unwrap_or_default(),
    }
}

fn kb(bytes: u64) -> String {
    format!("{} K", format::count(bytes / 1024))
}

/// Sort key matching what `text` displays.
pub fn key(col: Col, p: &ProcessInfo, now: u64) -> Key {
    let c = &p.counters;
    let n = |v: u64| Key::Num(v.min(i64::MAX as u64) as i64);
    match col {
        Col::Pid => n(u64::from(p.pid)),
        Col::Session => n(u64::from(c.session_id)),
        Col::Cpu => Key::Num(p.cpu_percent.round() as i64),
        Col::CpuTime => n(p.cpu_time.as_secs()),
        Col::PrivateWs => n(format::mem_key(c.private_working_set)),
        Col::WorkingSet => n(format::mem_key(p.working_set)),
        Col::PeakWs => n(format::mem_key(c.peak_working_set)),
        Col::Commit => n(format::mem_key(p.private_bytes)),
        Col::PagedPool => n(c.paged_pool / 1024),
        Col::NonpagedPool => n(c.nonpaged_pool / 1024),
        Col::PageFaults => n(u64::from(c.page_faults)),
        Col::BasePriority => Key::Num(i64::from(c.base_priority)),
        Col::Handles => n(u64::from(c.handles)),
        Col::Threads => n(u64::from(c.threads)),
        Col::IoReads => n(c.read_ops),
        Col::IoWrites => n(c.write_ops),
        Col::IoOther => n(c.other_ops),
        Col::IoOtherBytes => n(c.other_bytes),
        Col::DiskRead => rate_key(p.disk_read_per_sec),
        Col::DiskWrite => rate_key(p.disk_write_per_sec),
        Col::ParentPid => n(u64::from(p.parent_pid.unwrap_or(0))),
        Col::RunningFor => n(if p.start_time == 0 { 0 } else { now.saturating_sub(p.start_time) }),
        Col::Gpu => Key::Num(p.gpu.as_ref().map_or(-1, |g| g.util.round() as i64)),
        Col::GpuDedicated => n(p.gpu.as_ref().map_or(0, |g| g.dedicated / 1024)),
        Col::GpuShared => n(p.gpu.as_ref().map_or(0, |g| g.shared / 1024)),
        Col::Network => bits_key(p.net.map(|n| n.total_per_sec())),
        Col::NetSent => bits_key(p.net.map(|n| n.sent_per_sec)),
        Col::NetReceived => bits_key(p.net.map(|n| n.received_per_sec)),
        _ => Key::Text(text(col, p, now).to_lowercase()),
    }
}

/// Bytes/s shown as bits/s; unknown sorts below zero.
fn bits_key(bytes_per_sec: Option<u64>) -> Key {
    match bytes_per_sec {
        None => Key::Num(-1),
        Some(b) => {
            let (tier, v) = format::bits_key(b as f64 * 8.0);
            Key::Num((i64::from(tier) << 56) | v.min((1 << 56) - 1) as i64)
        }
    }
}

fn rate_key(bps: u64) -> Key {
    let (tier, v) = format::rate_key(bps);
    Key::Num((i64::from(tier) << 56) | v.min((1 << 56) - 1) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProcCounters;

    #[test]
    fn ids_round_trip_and_keep_name() {
        let cols = from_ids(&to_ids(DEFAULT));
        assert_eq!(cols, DEFAULT);
        assert_eq!(from_ids("pid, nope ,cpu"), [Col::Name, Col::Pid, Col::Cpu]);
        // Every id is unique.
        let mut ids: Vec<_> = ALL.iter().map(|d| d.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), ALL.len());
    }

    #[test]
    fn keys_follow_displayed_precision() {
        let p = |ws: u64| ProcessInfo { working_set: ws, ..Default::default() };
        // 10.00 MB and 10.02 MB both show as 10.0 MB: equal keys.
        assert_eq!(key(Col::WorkingSet, &p(10 << 20), 0), key(Col::WorkingSet, &p((10 << 20) + 20_000), 0));
        assert!(key(Col::WorkingSet, &p(10 << 20), 0) < key(Col::WorkingSet, &p(11 << 20), 0));
        assert!(Key::Text("a".into()) < Key::Text("b".into()));
        assert!(rate_key(2_000_000) > rate_key(900_000));
    }

    #[test]
    fn texts() {
        let p = ProcessInfo {
            name: "x.exe".into(),
            pid: 42,
            start_time: 100,
            counters: ProcCounters { paged_pool: 2048 * 1024, base_priority: 8, suspended: true, ..Default::default() },
            ..Default::default()
        };
        assert_eq!(text(Col::Status, &p, 0), "Suspended");
        assert_eq!(text(Col::PagedPool, &p, 0), "2,048 K");
        assert_eq!(text(Col::BasePriority, &p, 0), "Normal");
        assert_eq!(text(Col::RunningFor, &p, 161), "00:01:01");
        assert_eq!(text(Col::User, &p, 0), "");
        assert_eq!(text(Col::Network, &p, 0), "");
        let p = ProcessInfo {
            net: Some(crate::model::ProcNet { sent_per_sec: 1000, received_per_sec: 500 }),
            gpu: Some(crate::model::ProcGpu { util: 7.4, engine: Some("GPU 0 - 3D".into()), dedicated: 2 << 20, shared: 0 }),
            ..Default::default()
        };
        assert_eq!(text(Col::Network, &p, 0), "12.0 Kbps");
        assert_eq!(text(Col::NetSent, &p, 0), "8.0 Kbps");
        assert_eq!(text(Col::Gpu, &p, 0), "07");
        assert_eq!(text(Col::GpuEngine, &p, 0), "GPU 0 - 3D");
        assert_eq!(text(Col::GpuDedicated, &p, 0), "2,048 K");
        assert!(key(Col::Network, &p, 0) > key(Col::Network, &ProcessInfo::default(), 0));
    }
}
