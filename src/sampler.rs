//! Background sampling thread.
//!
//! The thread owns the `ProcessSource`, turns raw counters into rates, and
//! publishes an immutable `Arc<Snapshot>`. Readers only ever lock long enough
//! to clone the `Arc`, so the UI never waits on a poll.
//!
//! Sampling is demand-driven: the process list is read only while a visible
//! page needs it, and the UI is only woken for a new snapshot when some
//! visible page uses it. System counters (CPU, memory, disks, network) are
//! read every interval regardless, to keep the Performance page's history.
//!
//! Per-process GPU (PDH) and network (ETW trace) data are collected only
//! while a column showing them is visible (`Demand::gpu` / `Demand::net`).
//! System-wide GPU use is cheaper but still PDH, so it has its own switch
//! (`Demand::gpu_totals`).

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::model::{NetTrace, ProcGpu, ProcKind, ProcNet, ProcessInfo, Snapshot};
use crate::services::{self, ServiceEntry};
use crate::perf::{PerfCollector, PerfData};
use crate::source::extras::ExtrasCache;
use crate::source::net_trace::{self, NetTracer};
use crate::app_history::{app_key, AppHistory, HistoryView};
use crate::history::{History, Sample};
use crate::users::{self, UserSession};
use crate::source::{ProcessSource, RawSample};

/// How long to wait after a priming sample before the first real one, so the
/// first published rates are measured over a short, recent window.
const PRIME_WAIT: Duration = Duration::from_millis(250);
/// Time per sample spent fetching extras for processes not seen before.
const EXTRAS_BUDGET: Duration = Duration::from_millis(30);
/// Re-list services every this many samples (every sample on the Services page).
const SERVICES_EVERY: u64 = 5;
/// Base priority of the Idle (Low) priority class.
const IDLE_BASE_PRIORITY: i32 = 4;
/// Kernel pseudo-processes and early boot processes without a readable path.
const WINDOWS_NAMES: [&str; 9] = [
    "Registry",
    "Memory Compression",
    "Secure System",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
];

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What the visible UI needs from the sampler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Demand {
    /// Per-process data and system totals (the Processes page).
    pub processes: bool,
    /// Per-process `ProcExtras` (command line, user, ...). Implies `processes`.
    pub extras: bool,
    /// The Performance page is visible (current CPU clock, GPU counters).
    pub performance: bool,
    /// The service list (Service Host names, Details, Services page).
    pub services: bool,
    /// The Services page is visible: refresh services every sample.
    pub services_live: bool,
    /// Per-process GPU use (a GPU column is visible). Implies `processes`.
    pub gpu: bool,
    /// System-wide GPU use and memory (the totals bar's GPU graphs).
    pub gpu_totals: bool,
    /// Per-process network traffic (a network column is visible and the
    /// app is elevated). Implies `processes`.
    pub net: bool,
    /// The Users page: the session list.
    pub users: bool,
    /// The App history page: publish the totals.
    pub app_history: bool,
}

impl Demand {
    /// Whether a visible page uses snapshots at all.
    fn any(self) -> bool {
        self.processes || self.extras || self.performance || self.services || self.users || self.app_history
    }

    fn wants_processes(self) -> bool {
        self.processes || self.extras || self.gpu || self.net
    }
}

enum Control {
    SetInterval(Duration),
    SetDemand(Demand),
    RefreshNow,
    ClearAppHistory,
    Stop,
}

/// Cloneable, `Send` handle that asks the sampler for an immediate sample.
#[derive(Clone)]
pub struct Refresher(Sender<Control>);

impl Refresher {
    pub fn refresh_now(&self) {
        let _ = self.0.send(Control::RefreshNow);
    }
}

pub struct SamplerHandle {
    latest: Arc<Mutex<Arc<Snapshot>>>,
    /// The last 5 minutes, recorded here so nothing is missed between frames
    /// or while the window is minimized.
    history: Arc<Mutex<History>>,
    ctrl: Sender<Control>,
    thread: Option<JoinHandle<()>>,
}

impl SamplerHandle {
    /// Start sampling. `notify` is called after each snapshot is published
    /// (the UI uses it to request a repaint).
    pub fn spawn<S, F>(source: S, interval: Duration, demand: Demand, notify: F) -> Self
    where
        S: ProcessSource + 'static,
        F: Fn() + Send + 'static,
    {
        let latest = Arc::new(Mutex::new(Arc::new(Snapshot::default())));
        let (ctrl, ctrl_rx) = mpsc::channel();
        let shared = Arc::clone(&latest);
        let history = Arc::new(Mutex::new(History::default()));
        let recorded = Arc::clone(&history);

        let thread = thread::Builder::new()
            .name("sampler".into())
            .spawn(move || {
                let mut sampler = Sampler::new(source);
                let mut interval = interval;
                let mut demand = demand;
                let mut prime = false;
                loop {
                    if prime {
                        // Process rates across a pause would be averages over
                        // minutes: take a fresh baseline, then the real sample.
                        prime = false;
                        sampler.reset();
                        sampler.next_snapshot(demand, false);
                        match ctrl_rx.recv_timeout(PRIME_WAIT) {
                            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                            Ok(Control::SetInterval(d)) => interval = d,
                            Ok(Control::SetDemand(d)) => demand = d,
                            Ok(Control::ClearAppHistory) => sampler.clear_history(),
                            Ok(Control::RefreshNow) | Err(RecvTimeoutError::Timeout) => {}
                        }
                    }

                    let started = Instant::now();
                    let snapshot = Arc::new(sampler.next_snapshot(demand, true));
                    // Aggregated outside the lock; the UI holds it per frame.
                    let point = Sample::of(&snapshot, demand.wants_processes());
                    recorded.lock().unwrap().push(Instant::now(), point);
                    // Swap under the lock, drop the old snapshot outside it.
                    let old = std::mem::replace(&mut *shared.lock().unwrap(), snapshot);
                    drop(old);
                    if demand.any() {
                        notify();
                    }

                    let wait = interval.saturating_sub(started.elapsed());
                    match ctrl_rx.recv_timeout(wait) {
                        Ok(Control::SetInterval(d)) => interval = d,
                        Ok(Control::SetDemand(d)) => {
                            prime = d.wants_processes() && !demand.wants_processes();
                            demand = d;
                        }
                        Ok(Control::RefreshNow) => {}
                        Ok(Control::ClearAppHistory) => sampler.clear_history(),
                        Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
                sampler.history.save();
            })
            .expect("failed to spawn sampler thread");

        Self {
            latest,
            history,
            ctrl,
            thread: Some(thread),
        }
    }

    /// The most recently published snapshot. Cheap: one lock + `Arc` clone.
    pub fn latest(&self) -> Arc<Snapshot> {
        Arc::clone(&self.latest.lock().unwrap())
    }

    /// The 5-minute history; lock it once per frame at most.
    pub fn history(&self) -> Arc<Mutex<History>> {
        Arc::clone(&self.history)
    }

    /// Change the polling interval; takes effect immediately.
    pub fn set_interval(&self, interval: Duration) {
        let _ = self.ctrl.send(Control::SetInterval(interval));
    }

    /// Tell the sampler what the visible UI needs; call only on change.
    pub fn set_demand(&self, demand: Demand) {
        let _ = self.ctrl.send(Control::SetDemand(demand));
    }

    /// Deletes the app history totals; the next snapshot shows the change.
    pub fn clear_app_history(&self) {
        let _ = self.ctrl.send(Control::ClearAppHistory);
    }

    pub fn refresher(&self) -> Refresher {
        Refresher(self.ctrl.clone())
    }
}

impl Drop for SamplerHandle {
    fn drop(&mut self) {
        let _ = self.ctrl.send(Control::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Counters remembered from the previous sample, keyed by PID.
struct PrevCounters {
    start_time: u64,
    cpu_time: Duration,
    read_bytes_total: u64,
    write_bytes_total: u64,
}

struct Sampler<S> {
    source: S,
    raw: RawSample,
    prev: HashMap<u32, PrevCounters>,
    next_prev: HashMap<u32, PrevCounters>,
    last_sampled_at: Option<Instant>,
    seq: u64,
    extras: ExtrasCache,
    perf: PerfCollector,
    last_perf: Arc<PerfData>,
    /// The last process list read, reused while nobody wants a new one.
    last_processes: Arc<Vec<ProcessInfo>>,
    last_services: Arc<Vec<ServiceEntry>>,
    /// `%SystemRoot%\`, for telling Windows processes apart.
    system_root: String,
    /// Per-process GPU use from the last sample (reused buffer).
    gpu: HashMap<u32, ProcGpu>,
    /// The network trace, while `Demand::net`.
    net: Option<NetTracer>,
    net_state: NetTrace,
    /// Bytes per PID since `net_taken` (reused buffer).
    net_bytes: HashMap<u32, net_trace::Bytes>,
    net_taken: Instant,
    history: AppHistory,
    /// (cpu ms, total I/O bytes) per process of this sample (reused buffer),
    /// in the same order as the process list.
    history_buf: Vec<(u64, u64)>,
    sessions: Arc<Vec<UserSession>>,
}

impl<S: ProcessSource> Sampler<S> {
    fn new(source: S) -> Self {
        Self {
            source,
            raw: RawSample::default(),
            prev: HashMap::new(),
            next_prev: HashMap::new(),
            last_sampled_at: None,
            seq: 0,
            extras: ExtrasCache::default(),
            perf: PerfCollector::new(),
            last_perf: Arc::default(),
            last_processes: Arc::default(),
            last_services: Arc::default(),
            system_root: std::env::var("SystemRoot").map_or_else(|_| r"C:\Windows\".into(), |r| format!("{}\\", r.trim_end_matches('\\'))),
            gpu: HashMap::new(),
            net: None,
            net_state: NetTrace::Off,
            net_bytes: HashMap::new(),
            net_taken: Instant::now(),
            history: AppHistory::load(),
            history_buf: Vec::new(),
            sessions: Arc::default(),
        }
    }

    fn clear_history(&mut self) {
        self.history.clear(unix_now());
    }

    /// Forget previous counters, so the next sample is a new baseline.
    fn reset(&mut self) {
        self.prev.clear();
        self.last_sampled_at = None;
    }

    /// Takes a sample. `record` adds it to the performance history (off for
    /// priming samples, which only set the process baseline).
    fn next_snapshot(&mut self, demand: Demand, record: bool) -> Snapshot {
        let started = Instant::now();
        self.source.sample(&mut self.raw, demand.wants_processes());
        let sampled_at = Instant::now();
        let sample_cost = sampled_at - started;

        let elapsed_secs = self
            .last_sampled_at
            .map(|t| (sampled_at - t).as_secs_f64())
            .filter(|&s| s > 0.0);
        self.last_sampled_at = Some(sampled_at);

        let cores = self.raw.system.per_core_percent.len().max(1) as f64;

        self.next_prev.clear();
        self.history_buf.clear();
        let mut processes = Vec::with_capacity(self.raw.processes.len());
        for p in self.raw.processes.drain(..) {
            let (cpu_percent, read_rate, write_rate) = match (self.prev.get(&p.pid), elapsed_secs)
            {
                // Same PID *and* same start time: the same process, not a reused PID.
                (Some(old), Some(secs)) if old.start_time == p.start_time => {
                    let cpu = p.cpu_time.saturating_sub(old.cpu_time).as_secs_f64();
                    let read = p.read_bytes_total.saturating_sub(old.read_bytes_total);
                    let write = p.write_bytes_total.saturating_sub(old.write_bytes_total);
                    (
                        (cpu / (secs * cores) * 100.0).clamp(0.0, 100.0) as f32,
                        (read as f64 / secs) as u64,
                        (write as f64 / secs) as u64,
                    )
                }
                _ => (0.0, 0, 0),
            };

            self.history_buf.push((p.cpu_time.as_millis() as u64, p.read_bytes_total + p.write_bytes_total));
            self.next_prev.insert(
                p.pid,
                PrevCounters {
                    start_time: p.start_time,
                    cpu_time: p.cpu_time,
                    read_bytes_total: p.read_bytes_total,
                    write_bytes_total: p.write_bytes_total,
                },
            );

            processes.push(ProcessInfo {
                pid: p.pid,
                parent_pid: p.parent_pid,
                name: p.name,
                exe: p.exe,
                cpu_percent,
                cpu_time: p.cpu_time,
                working_set: p.working_set,
                private_bytes: p.private_bytes,
                disk_read_per_sec: read_rate,
                disk_write_per_sec: write_rate,
                start_time: p.start_time,
                counters: p.counters,
                extras: None,
                kind: ProcKind::Background,
                service_label: None,
                services: Vec::new(),
                gpu: None,
                net: None,
                efficiency: false,
            });
        }
        std::mem::swap(&mut self.prev, &mut self.next_prev);

        if demand.services && (demand.services_live || self.seq.is_multiple_of(SERVICES_EVERY) || self.last_services.is_empty()) {
            self.last_services = Arc::new(services::list());
        }
        if demand.wants_processes() {
            self.classify(&mut processes);
            // Efficiency mode always comes with Idle priority, so only those
            // few processes need a handle.
            for p in processes.iter_mut().filter(|p| p.counters.base_priority == IDLE_BASE_PRIORITY && p.pid > 4) {
                p.efficiency = crate::source::eco_qos(p.pid).unwrap_or(false);
            }
        }

        if demand.extras {
            let deadline = Instant::now() + EXTRAS_BUDGET;
            self.extras.begin();
            for p in &mut processes {
                p.extras = self.extras.get(p.pid, p.start_time, p.exe.as_deref(), deadline);
            }
            self.extras.end();
        } else if !self.extras.is_empty() {
            self.extras.clear();
        }

        let now_unix = unix_now();
        if demand.wants_processes() {
            let items = processes.iter().zip(&self.history_buf).map(|(p, &(cpu, io))| {
                (p.pid, p.start_time, p.exe.as_deref(), p.name.as_str(), cpu, io)
            });
            self.history.observe(now_unix, items);
        }
        self.history.save_if_due();
        if demand.users && (self.seq.is_multiple_of(SERVICES_EVERY) || self.sessions.is_empty()) {
            self.sessions = Arc::new(users::sessions());
        }

        self.update_net(demand.net);
        if let Some(tracer) = &self.net {
            tracer.take(&mut self.net_bytes);
            let now = Instant::now();
            let secs = (now - self.net_taken).as_secs_f64().max(0.001);
            self.net_taken = now;
            for p in &mut processes {
                let b = self.net_bytes.get(&p.pid).copied().unwrap_or_default();
                p.net = Some(ProcNet {
                    sent_per_sec: (b.sent as f64 / secs) as u64,
                    received_per_sec: (b.received as f64 / secs) as u64,
                });
                if b.sent + b.received > 0 {
                    self.history.add_net(app_key(p.exe.as_deref(), &p.name), &p.name, b.sent + b.received);
                }
            }
        }

        if record {
            let gpu = demand.gpu.then_some(&mut self.gpu);
            let gpu_totals = demand.performance || demand.gpu_totals;
            self.last_perf =
                Arc::new(self.perf.update(&self.raw.system, &processes, demand.performance, gpu_totals, gpu));
            if demand.gpu {
                for p in &mut processes {
                    p.gpu = Some(self.gpu.get(&p.pid).cloned().unwrap_or_default());
                }
            }
        }
        if demand.wants_processes() {
            self.last_processes = Arc::new(processes);
        }

        self.seq += 1;
        Snapshot {
            seq: self.seq,
            unix_time: now_unix,
            processes: Arc::clone(&self.last_processes),
            system: self.raw.system.clone(),
            sample_cost,
            perf: Arc::clone(&self.last_perf),
            services: Arc::clone(&self.last_services),
            net_trace: self.net_state,
            sessions: Arc::clone(&self.sessions),
            app_history: demand.app_history.then(|| Arc::<HistoryView>::new(self.history.view())),
        }
    }

    /// Starts or stops the network trace to match demand. A failed start is
    /// not retried until the demand goes away and comes back.
    fn update_net(&mut self, wanted: bool) {
        if !wanted {
            self.net = None;
            self.net_state = NetTrace::Off;
            return;
        }
        if self.net_state != NetTrace::Off {
            return;
        }
        match NetTracer::start() {
            Ok(tracer) => {
                self.net = Some(tracer);
                self.net_taken = Instant::now();
                self.net_state = NetTrace::Running;
            }
            Err(code) => self.net_state = NetTrace::Failed(code),
        }
    }

    /// Sorts processes into Apps / Background / Windows and attaches the
    /// services each one runs.
    fn classify(&self, processes: &mut [ProcessInfo]) {
        let windows = crate::app_windows::app_pids();
        let mut by_pid: HashMap<u32, Vec<&ServiceEntry>> = HashMap::new();
        for s in self.last_services.iter().filter(|s| s.pid != 0) {
            by_pid.entry(s.pid).or_default().push(s);
        }
        for p in processes {
            p.kind = if windows.contains(&p.pid) {
                ProcKind::App
            } else if self.is_windows(p) {
                ProcKind::Windows
            } else {
                ProcKind::Background
            };
            if let Some(list) = by_pid.get(&p.pid) {
                p.services = list.iter().map(|s| s.name.clone()).collect();
                if p.name.eq_ignore_ascii_case("svchost.exe") {
                    let first = &list[0].display_name;
                    p.service_label = Some(match list.len() {
                        1 => format!("Service Host: {first}"),
                        n => format!("Service Host: {first} and {} more", n - 1),
                    });
                }
            }
        }
    }

    fn is_windows(&self, p: &ProcessInfo) -> bool {
        if p.pid <= 4 {
            return true;
        }
        match p.exe.as_deref().and_then(|e| e.to_str()) {
            Some(path) => path
                .get(..self.system_root.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&self.system_root)),
            None => WINDOWS_NAMES.iter().any(|n| n.eq_ignore_ascii_case(&p.name)),
        }
    }
}
