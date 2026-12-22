//! `--bench <seconds>`: measures the app's own cost without a window.
//!
//! Runs the real sampler (native backend, Processes-page demand, 1 s
//! interval) and, for every snapshot, the same view and treemap-group builds
//! the Processes page does. After a 5 s warm-up it measures its own CPU time
//! (`GetProcessTimes`) and memory (`GetProcessMemoryInfo`). With
//! `--bench-scan <path>` it then times a disk scan (MFT when elevated and a
//! drive root, else the folder walk).
//!
//! Prints a Markdown table to stdout (attaching to the parent console, since
//! release builds have none) or to `--bench-out <file>`. CI appends it to the
//! job summary, which gives release numbers despite Smart App Control here.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

use crate::disk::{self, Method, ScanJob};
use crate::sampler::{Demand, SamplerHandle};
use crate::source::NtSource;
use crate::view::ViewState;

const WARMUP: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_secs(1);

pub struct Options {
    pub seconds: u64,
    pub scan: Option<PathBuf>,
    pub out: Option<PathBuf>,
}

impl Options {
    /// `None` unless `--bench <seconds>` is on the command line.
    pub fn from_args(args: &[String]) -> Option<Self> {
        let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
        let seconds = value("--bench")?.parse().ok()?;
        Some(Self { seconds, scan: value("--bench-scan").map(PathBuf::from), out: value("--bench-out").map(PathBuf::from) })
    }
}

/// Kernel + user time of this process.
fn cpu_time() -> Duration {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    Duration::from_nanos((t(k) + t(u)) * 100)
}

/// (working set, peak working set, private bytes).
fn memory() -> (u64, u64, u64) {
    let mut m: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    m.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), std::ptr::from_mut(&mut m).cast::<PROCESS_MEMORY_COUNTERS>(), m.cb)
    };
    if ok == 0 {
        return (0, 0, 0);
    }
    (m.WorkingSetSize as u64, m.PeakWorkingSetSize as u64, m.PrivateUsage as u64)
}

fn mb(b: u64) -> String {
    format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
}

pub fn run(opts: &Options) {
    // Make it harmless: don't add the benchmark to the user's app history.
    std::env::set_var("FTM_NO_HISTORY", "1");
    let mut report = String::from("| Measurement | Value |\n|---|---|\n");
    let mut row = |k: &str, v: String| {
        let _ = writeln!(report, "| {k} | {v} |");
    };

    let (tx, rx) = mpsc::channel();
    let demand = Demand { processes: true, services: true, gpu_totals: true, ..Default::default() };
    let sampler = SamplerHandle::spawn(NtSource::new(), INTERVAL, demand, move || {
        let _ = tx.send(());
    });
    let mut state = ViewState::default();
    let started = Instant::now();
    let end = WARMUP + Duration::from_secs(opts.seconds.max(1));
    let (mut cpu0, mut wall0) = (Duration::ZERO, started);
    let (mut samples, mut sample_cost, mut view_cost, mut processes) = (0u32, Duration::ZERO, Duration::ZERO, 0usize);
    let mut measuring = false;
    while started.elapsed() < end {
        let left = end.saturating_sub(started.elapsed());
        if rx.recv_timeout(left).is_err() {
            continue;
        }
        if !measuring && started.elapsed() >= WARMUP {
            measuring = true;
            cpu0 = cpu_time();
            wall0 = Instant::now();
        }
        let snap = sampler.latest();
        let t = Instant::now();
        let view = state.build(&snap);
        let groups = state.app_groups(&snap);
        let built = t.elapsed();
        std::hint::black_box((view, groups));
        if measuring {
            samples += 1;
            sample_cost += snap.sample_cost;
            view_cost += built;
            processes = snap.processes.len();
        }
    }
    let cpu = cpu_time().saturating_sub(cpu0);
    let wall = wall0.elapsed();
    drop(sampler);
    let (ws, peak, private) = memory();
    let n = samples.max(1);
    row("Build", if cfg!(debug_assertions) { "debug".into() } else { "release".into() });
    row("Measured", format!("{:.0} s after {} s warm-up, {} s interval", wall.as_secs_f64(), WARMUP.as_secs(), INTERVAL.as_secs()));
    row("Processes", processes.to_string());
    row("Snapshots", samples.to_string());
    row("CPU (% of one core)", format!("{:.2}%", cpu.as_secs_f64() / wall.as_secs_f64().max(0.001) * 100.0));
    row("Sample cost (avg)", format!("{:.2} ms", sample_cost.as_secs_f64() * 1000.0 / f64::from(n)));
    row("View + treemap groups (avg)", format!("{:.2} ms", view_cost.as_secs_f64() * 1000.0 / f64::from(n)));
    row("Working set", mb(ws));
    row("Peak working set", mb(peak));
    row("Private bytes", mb(private));
    row("Note", "Headless: no window, renderer or GL driver (those add most of the GUI's memory)".into());

    if let Some(path) = &opts.scan {
        let method = if crate::shell::is_elevated() && disk::is_drive_root(path) { Method::Mft } else { Method::Walk };
        let job = ScanJob::start(path.clone(), method, eframe::egui::Context::default());
        let result = loop {
            if let Some(r) = job.poll() {
                break r;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let took = job.started.elapsed();
        let (_, peak_after, _) = memory();
        let used = if job.progress.fell_back.load(std::sync::atomic::Ordering::Relaxed) { "walk (MFT failed)" } else if method == Method::Mft { "MFT" } else { "walk" };
        match result.0 {
            Ok(tree) => {
                row("Disk scan", format!("{} via {used}: {:.2} s, {} entries", path.display(), took.as_secs_f64(), tree.len()));
                row("Peak working set incl. scan", mb(peak_after));
            }
            Err(e) => row("Disk scan", format!("{} via {used}: failed: {e}", path.display())),
        }
    }

    match &opts.out {
        Some(p) => {
            if let Err(e) = std::fs::write(p, &report) {
                eprintln!("could not write {}: {e}", p.display());
            }
        }
        None => {
            unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
            println!("{report}");
        }
    }
}
