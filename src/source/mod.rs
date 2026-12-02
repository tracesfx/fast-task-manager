//! Process data backends.
//!
//! A `ProcessSource` reports *raw cumulative counters* (total CPU time, total
//! bytes read/written). Rates are computed by the sampler from deltas between
//! samples, so a backend only has to read counters. This maps directly onto
//! `NtQuerySystemInformation(SystemProcessInformation)`, which returns
//! KernelTime/UserTime and I/O transfer counts per process.
//!
//! `NtSource` is the default backend. `SysinfoSource` stays available for
//! comparison when built with feature `sysinfo` (`--sysinfo` selects it).

pub mod extras;
mod handle;
pub mod net_trace;
mod nt_source;
#[cfg(feature = "sysinfo")]
mod sysinfo_source;

pub use handle::eco_qos;
pub use nt_source::NtSource;
#[cfg(feature = "sysinfo")]
pub use sysinfo_source::SysinfoSource;

use std::path::PathBuf;
use std::time::Duration;

use crate::model::{ProcCounters, SystemTotals};

#[derive(Clone, Debug)]
pub struct RawProcess {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub name: String,
    pub exe: Option<PathBuf>,
    /// Total CPU time (kernel + user) consumed since the process started.
    pub cpu_time: Duration,
    pub working_set: u64,
    pub private_bytes: u64,
    /// Total bytes read since the process started.
    pub read_bytes_total: u64,
    /// Total bytes written since the process started.
    pub write_bytes_total: u64,
    /// Seconds since the Unix epoch; 0 if unknown.
    pub start_time: u64,
    /// Values used as-is (counts, pools, cumulative I/O operations).
    pub counters: ProcCounters,
}

#[derive(Debug, Default)]
pub struct RawSample {
    pub processes: Vec<RawProcess>,
    /// System totals are already percentages; a backend that reads raw
    /// per-core idle/busy times computes them internally.
    pub system: SystemTotals,
}

pub trait ProcessSource: Send {
    /// Refresh data and write it into `out`, reusing its allocations. System
    /// totals are always refreshed; the process list only with `processes`
    /// (otherwise it is left empty).
    fn sample(&mut self, out: &mut RawSample, processes: bool);
}

impl ProcessSource for Box<dyn ProcessSource> {
    fn sample(&mut self, out: &mut RawSample, processes: bool) {
        (**self).sample(out, processes);
    }
}
