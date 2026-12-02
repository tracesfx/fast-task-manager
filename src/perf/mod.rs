//! System performance data for the Performance page: CPU, memory, physical
//! disks, network adapters and GPUs, each with 60 samples of history.
//!
//! The sampler owns a `PerfCollector` and publishes an `Arc<PerfData>` with
//! every snapshot. CPU, memory, disk and network history is collected on
//! every sample, even while the page is hidden, so the graphs are already
//! full when it opens (a handful of cheap syscalls per sample). GPU counters
//! go through PDH, which is far heavier, so they run only while the page is
//! visible (or a per-process GPU column is).

pub mod disks;
pub mod gpu;
pub mod info;
pub mod network;

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use windows_sys::Win32::System::Power::{CallNtPowerInformation, ProcessorInformation};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;

use crate::model::{ProcGpu, ProcessInfo, SystemTotals};

/// Samples kept per series (60 s at the default 1 s interval).
pub const HISTORY: usize = 60;
/// Re-list disks and network adapters every this many samples.
const REDISCOVER_EVERY: u64 = 30;

/// The last `HISTORY` values of something, oldest first.
#[derive(Clone, Debug, Default)]
pub struct Series(VecDeque<f32>);

impl Series {
    pub fn push(&mut self, v: f32) {
        if self.0.len() == HISTORY {
            self.0.pop_front();
        }
        self.0.push_back(v);
    }

    pub fn last(&self) -> f32 {
        self.0.back().copied().unwrap_or(0.0)
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = f32> + '_ {
        self.0.iter().copied()
    }

    pub fn max(&self) -> f32 {
        self.0.iter().copied().fold(0.0, f32::max)
    }
}

#[derive(Clone, Debug, Default)]
pub struct CpuPerf {
    /// Utilization, 0..=100.
    pub total: Series,
    pub per_core: Vec<Series>,
    /// Average current clock of all cores, if known (only sampled while the
    /// page is visible).
    pub speed_mhz: Option<u32>,
    pub processes: u32,
    pub threads: u32,
    pub handles: u32,
    pub uptime: Duration,
}

#[derive(Clone, Debug, Default)]
pub struct MemPerf {
    /// In use, as a percentage of total.
    pub used_pct: Series,
    pub total: u64,
    pub used: u64,
    pub committed: u64,
    pub commit_limit: u64,
    pub cached: u64,
    pub paged_pool: u64,
    pub nonpaged_pool: u64,
    /// Working set of the "Memory Compression" process, when known.
    pub compressed: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct PerfData {
    pub cpu: CpuPerf,
    pub mem: MemPerf,
    pub disks: Vec<disks::DiskPerf>,
    pub nets: Vec<network::NetPerf>,
    pub gpus: Vec<gpu::GpuPerf>,
}

pub struct PerfCollector {
    data: PerfData,
    disks: disks::DiskCollector,
    nets: network::NetCollector,
    gpu: Option<gpu::GpuCollector>,
    samples: u64,
}

impl PerfCollector {
    pub fn new() -> Self {
        Self {
            data: PerfData::default(),
            disks: disks::DiskCollector::new(),
            nets: network::NetCollector::new(),
            gpu: None,
            samples: 0,
        }
    }

    /// Records one sample. `processes` may be empty when process data wasn't
    /// sampled; `visible` is whether the Performance page is shown. With
    /// `proc_gpu`, each process's GPU use is written into it.
    pub fn update(
        &mut self,
        sys: &SystemTotals,
        processes: &[ProcessInfo],
        visible: bool,
        proc_gpu: Option<&mut HashMap<u32, ProcGpu>>,
    ) -> PerfData {
        self.samples += 1;
        let rediscover = self.samples % REDISCOVER_EVERY == 1;

        let cpu = &mut self.data.cpu;
        cpu.total.push(sys.cpu_percent);
        cpu.per_core.resize_with(sys.per_core_percent.len(), Series::default);
        for (series, &v) in cpu.per_core.iter_mut().zip(&sys.per_core_percent) {
            series.push(v);
        }
        cpu.processes = sys.processes;
        cpu.threads = sys.threads;
        cpu.handles = sys.handles;
        cpu.uptime = Duration::from_millis(unsafe { GetTickCount64() });
        cpu.speed_mhz = if visible { current_mhz(sys.per_core_percent.len()) } else { None };

        let mem = &mut self.data.mem;
        let pct = if sys.total_memory > 0 { sys.used_memory as f64 * 100.0 / sys.total_memory as f64 } else { 0.0 };
        mem.used_pct.push(pct as f32);
        mem.total = sys.total_memory;
        mem.used = sys.used_memory;
        mem.committed = sys.commit_total;
        mem.commit_limit = sys.commit_limit;
        mem.cached = sys.cached;
        mem.paged_pool = sys.paged_pool;
        mem.nonpaged_pool = sys.nonpaged_pool;
        if !processes.is_empty() {
            mem.compressed = processes
                .iter()
                .find(|p| p.name == "Memory Compression" && p.exe.is_none())
                .map(|p| p.working_set);
        }

        self.disks.sample(&mut self.data.disks, rediscover);
        self.nets.sample(&mut self.data.nets, rediscover);

        if visible || proc_gpu.is_some() {
            self.gpu
                .get_or_insert_with(gpu::GpuCollector::new)
                .sample(&mut self.data.gpus, proc_gpu);
            if !visible {
                // Only the per-process numbers were wanted.
                self.data.gpus.clear();
            }
        } else if self.gpu.take().is_some() {
            // Its history stops; drop it so the page doesn't show stale data.
            self.data.gpus.clear();
        }
        self.data.clone()
    }
}

/// Average current clock across cores from the power manager.
fn current_mhz(cores: usize) -> Option<u32> {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcessorPowerInformation {
        number: u32,
        max_mhz: u32,
        current_mhz: u32,
        mhz_limit: u32,
        max_idle_state: u32,
        current_idle_state: u32,
    }
    let n = cores.clamp(1, 256);
    let mut buf = vec![ProcessorPowerInformation::default(); n];
    let status = unsafe {
        CallNtPowerInformation(
            ProcessorInformation,
            std::ptr::null(),
            0,
            buf.as_mut_ptr().cast(),
            (n * size_of::<ProcessorPowerInformation>()) as u32,
        )
    };
    if status < 0 {
        return None;
    }
    let sum: u64 = buf.iter().map(|p| u64::from(p.current_mhz)).sum();
    (sum > 0).then(|| (sum / n as u64) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn series_keeps_the_last_values() {
        let mut s = Series::default();
        for i in 0..(HISTORY + 5) {
            s.push(i as f32);
        }
        assert_eq!(s.values().len(), HISTORY);
        assert_eq!(s.values().next(), Some(5.0));
        assert_eq!(s.last(), (HISTORY + 4) as f32);
        assert_eq!(s.max(), (HISTORY + 4) as f32);
        assert_eq!(Series::default().last(), 0.0);
    }
}
