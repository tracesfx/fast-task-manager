//! Immutable data published by the sampler and read by the UI.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Per-process values a backend reads as-is (no deltas needed). All come
/// from the one `SystemProcessInformation` call in the native backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcCounters {
    pub threads: u32,
    pub handles: u32,
    pub session_id: u32,
    pub base_priority: i32,
    /// Private working set: what Task Manager's Processes tab calls "Memory".
    pub private_working_set: u64,
    pub peak_working_set: u64,
    pub paged_pool: u64,
    pub nonpaged_pool: u64,
    /// Cumulative since the process started.
    pub page_faults: u32,
    pub read_ops: u64,
    pub write_ops: u64,
    pub other_ops: u64,
    pub other_bytes: u64,
    /// Every thread is suspended.
    pub suspended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    X86,
    X64,
    Arm64,
    Other,
}

impl Platform {
    #[allow(dead_code)] // shown by the Details page (Phase 4)
    pub fn label(self) -> &'static str {
        match self {
            Self::X86 => "32-bit",
            Self::X64 => "64-bit",
            Self::Arm64 => "ARM64",
            Self::Other => "Other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Virtualization {
    NotAllowed,
    Disabled,
    Enabled,
}

/// Details that cost a handle open and several queries per process, so they
/// are fetched once per process, and only while something shows them
/// (`Demand::extras`). `None` fields could not be read (usually access
/// denied for protected or other users' processes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcExtras {
    pub command_line: Option<String>,
    /// `DOMAIN\user`.
    pub user: Option<String>,
    /// From the executable's version resource.
    pub description: Option<String>,
    pub company: Option<String>,
    pub platform: Option<Platform>,
    pub elevated: Option<bool>,
    pub virtualization: Option<Virtualization>,
    pub dep: Option<bool>,
}

/// A process's GPU use, from the PDH "GPU Engine" and "GPU Process Memory"
/// counters. Only collected while a GPU column is visible.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcGpu {
    /// Its busiest engine's utilization, 0..=100 (Task Manager's "GPU").
    pub util: f32,
    /// That engine, e.g. "GPU 0 - 3D"; `None` while idle.
    pub engine: Option<String>,
    /// Bytes of dedicated and shared GPU memory, summed over adapters.
    pub dedicated: u64,
    pub shared: u64,
}

/// A process's network traffic, from the ETW trace (`source::net_trace`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcNet {
    pub sent_per_sec: u64,
    pub received_per_sec: u64,
}

impl ProcNet {
    pub fn total_per_sec(self) -> u64 {
        self.sent_per_sec + self.received_per_sec
    }
}

/// State of the per-process network trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetTrace {
    /// Not wanted (no network column shown, or not elevated).
    #[default]
    Off,
    Running,
    /// Starting the trace session failed with this Win32 error.
    Failed(u32),
}

/// Task Manager's grouping on the Processes page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProcKind {
    /// Has a top-level application window.
    App,
    #[default]
    Background,
    /// Part of Windows (in the Windows folder, or a kernel pseudo-process).
    Windows,
}

impl ProcKind {
    pub fn section_label(self) -> &'static str {
        match self {
            Self::App => "Apps",
            Self::Background => "Background processes",
            Self::Windows => "Windows processes",
        }
    }
}

/// One process, with rates already computed from deltas between samples.
#[derive(Clone, Debug, Default)]
pub struct ProcessInfo {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub name: String,
    pub exe: Option<PathBuf>,
    /// 0..=100, normalized to all logical cores (100% = every core saturated).
    pub cpu_percent: f32,
    /// Total CPU time (kernel + user) since the process started.
    pub cpu_time: Duration,
    pub working_set: u64,
    pub private_bytes: u64,
    pub disk_read_per_sec: u64,
    pub disk_write_per_sec: u64,
    /// Seconds since the Unix epoch; 0 if unknown (e.g. Idle / System).
    pub start_time: u64,
    pub counters: ProcCounters,
    pub extras: Option<Arc<ProcExtras>>,
    pub kind: ProcKind,
    /// "Service Host: Windows Audio" for svchost processes running services.
    pub service_label: Option<String>,
    /// Names of the services this process runs (empty if none / unknown).
    pub services: Vec<String>,
    /// `None` unless a GPU column is visible.
    pub gpu: Option<ProcGpu>,
    /// `None` unless the network trace is running.
    pub net: Option<ProcNet>,
    /// Efficiency mode: Low (Idle) priority with EcoQoS on.
    pub efficiency: bool,
}

impl ProcessInfo {
    /// The name shown on the Processes page.
    pub fn display_name(&self) -> &str {
        self.service_label.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SystemTotals {
    pub cpu_percent: f32,
    pub per_core_percent: Vec<f32>,
    pub total_memory: u64,
    pub used_memory: u64,
    /// Committed memory and its limit (RAM + page files), in bytes.
    pub commit_total: u64,
    pub commit_limit: u64,
    /// File cache ("Cached" in Task Manager), in bytes.
    pub cached: u64,
    pub paged_pool: u64,
    pub nonpaged_pool: u64,
    pub handles: u32,
    pub threads: u32,
    pub processes: u32,
}

/// A complete, immutable view of the system at one point in time.
/// Shared with the UI as `Arc<Snapshot>`; never mutated after publishing.
#[derive(Debug, Default)]
pub struct Snapshot {
    /// Increments with every published snapshot (0 = nothing sampled yet).
    pub seq: u64,
    /// Wall-clock time of the sample, seconds since the Unix epoch.
    pub unix_time: u64,
    /// Shared, so a snapshot taken while no page wants processes can carry
    /// the last list forward instead of an empty one.
    pub processes: Arc<Vec<ProcessInfo>>,
    pub system: SystemTotals,
    /// How long the source took to collect this sample.
    pub sample_cost: Duration,
    /// CPU, memory, disk, network and GPU history for the Performance page.
    pub perf: Arc<crate::perf::PerfData>,
    /// All services, refreshed while a page that shows them is visible.
    pub services: Arc<Vec<crate::services::ServiceEntry>>,
    pub net_trace: NetTrace,
    /// Signed-in sessions, refreshed while the Users page is visible.
    pub sessions: Arc<Vec<crate::users::UserSession>>,
    /// App history totals, only while the App history page is visible.
    pub app_history: Option<Arc<crate::app_history::HistoryView>>,
}
