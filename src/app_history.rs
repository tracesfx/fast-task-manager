//! App history: CPU time, disk I/O and network traffic per app, added up
//! while Fast Task Manager runs and saved between runs.
//!
//! Task Manager reads this from the SRUM database, which is locked by a
//! system service and in a complex format, so we keep our own totals instead
//! (PLAN.md, open question 1). They cover only time this app was running and
//! sampling processes; network only while the per-process trace ran.
//!
//! Owned by the sampler thread: it feeds every process sample in and
//! publishes a copy for the App history page only while that page is shown.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Save at most this often while running (and once on exit).
const SAVE_EVERY: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppUsage {
    pub name: String,
    pub cpu_ms: u64,
    pub io_bytes: u64,
    pub net_bytes: u64,
}

/// What the page shows.
#[derive(Clone, Debug, Default)]
pub struct HistoryView {
    /// Unix seconds when the totals started (0 = nothing recorded yet).
    pub since: u64,
    pub apps: Vec<(String, AppUsage)>,
}

/// Counters of a process at its last observation.
struct Seen {
    start_time: u64,
    cpu_ms: u64,
    io: u64,
}

pub struct AppHistory {
    since: u64,
    apps: HashMap<String, AppUsage>,
    seen: HashMap<u32, Seen>,
    next_seen: HashMap<u32, Seen>,
    /// Unix seconds of the previous observation (0 = none yet).
    last_observed: u64,
    dirty: bool,
    last_save: Instant,
    path: Option<PathBuf>,
}

/// The grouping key the Apps view uses: lowercase exe path, else the name.
pub fn app_key(exe: Option<&std::path::Path>, name: &str) -> String {
    match exe {
        Some(p) => p.to_string_lossy().to_lowercase(),
        None => format!("name:{}", name.to_lowercase()),
    }
}

impl AppHistory {
    pub fn load() -> Self {
        // `FTM_NO_HISTORY` (set by `--bench`): count, but neither load nor save.
        let path = std::env::var_os("APPDATA")
            .filter(|_| std::env::var_os("FTM_NO_HISTORY").is_none())
            .map(|a| PathBuf::from(a).join("FastTaskManager").join("app_history.tsv"));
        let text = path.as_ref().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
        let (since, apps) = parse(&text);
        Self {
            since,
            apps,
            seen: HashMap::new(),
            next_seen: HashMap::new(),
            last_observed: 0,
            dirty: false,
            last_save: Instant::now(),
            path,
        }
    }

    /// Adds what each process used since it was last observed. A process
    /// seen for the first time counts in full only if it started after the
    /// previous observation (otherwise most of its time predates us).
    /// `procs` yields (pid, start time, exe, name, cpu ms, total I/O bytes).
    pub fn observe<'a>(
        &mut self,
        now: u64,
        procs: impl Iterator<Item = (u32, u64, Option<&'a std::path::Path>, &'a str, u64, u64)>,
    ) {
        if self.since == 0 {
            self.since = now;
        }
        self.next_seen.clear();
        for (pid, start_time, exe, name, cpu_ms, io) in procs {
            let (d_cpu, d_io) = match self.seen.get(&pid) {
                Some(s) if s.start_time == start_time => (cpu_ms.saturating_sub(s.cpu_ms), io.saturating_sub(s.io)),
                _ if self.last_observed != 0 && start_time >= self.last_observed => (cpu_ms, io),
                _ => (0, 0),
            };
            if d_cpu > 0 || d_io > 0 {
                let app = self.apps.entry(app_key(exe, name)).or_insert_with(|| AppUsage { name: name.to_owned(), ..Default::default() });
                app.cpu_ms += d_cpu;
                app.io_bytes += d_io;
                self.dirty = true;
            }
            self.next_seen.insert(pid, Seen { start_time, cpu_ms, io });
        }
        std::mem::swap(&mut self.seen, &mut self.next_seen);
        self.last_observed = now;
    }

    pub fn add_net(&mut self, key: String, name: &str, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let app = self.apps.entry(key).or_insert_with(|| AppUsage { name: name.to_owned(), ..Default::default() });
        app.net_bytes += bytes;
        self.dirty = true;
    }

    pub fn view(&self) -> HistoryView {
        HistoryView { since: self.since, apps: self.apps.iter().map(|(k, v)| (k.clone(), v.clone())).collect() }
    }

    /// Forgets everything and starts counting again from `now`.
    pub fn clear(&mut self, now: u64) {
        self.apps.clear();
        self.since = now;
        self.dirty = true;
        self.save();
    }

    pub fn save_if_due(&mut self) {
        if self.dirty && self.last_save.elapsed() >= SAVE_EVERY {
            self.save();
        }
    }

    pub fn save(&mut self) {
        self.last_save = Instant::now();
        if !self.dirty {
            return;
        }
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if fs::write(path, to_text(self.since, &self.apps)).is_ok() {
            self.dirty = false;
        }
    }
}

fn to_text(since: u64, apps: &HashMap<String, AppUsage>) -> String {
    let mut out = format!("since\t{since}\n");
    let mut keys: Vec<&String> = apps.keys().collect();
    keys.sort();
    for k in keys {
        let a = &apps[k];
        // Keys and names never contain tabs or newlines (not allowed in paths).
        out.push_str(&format!("{k}\t{}\t{}\t{}\t{}\n", a.name.replace(['\t', '\n'], " "), a.cpu_ms, a.io_bytes, a.net_bytes));
    }
    out
}

fn parse(text: &str) -> (u64, HashMap<String, AppUsage>) {
    let mut since = 0;
    let mut apps = HashMap::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["since", s] => since = s.parse().unwrap_or(0),
            [key, name, cpu, io, net] => {
                let n = |s: &str| s.parse::<u64>().unwrap_or(0);
                apps.insert((*key).to_owned(), AppUsage { name: (*name).to_owned(), cpu_ms: n(cpu), io_bytes: n(io), net_bytes: n(net) });
            }
            _ => {}
        }
    }
    (since, apps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> AppHistory {
        AppHistory {
            since: 0,
            apps: HashMap::new(),
            seen: HashMap::new(),
            next_seen: HashMap::new(),
            last_observed: 0,
            dirty: false,
            last_save: Instant::now(),
            path: None,
        }
    }

    #[test]
    fn counts_deltas_and_new_processes() {
        let mut h = empty();
        let p = |pid: u32, start, cpu, io| (pid, start, None, if pid == 1 { "k1" } else { "k2" }, cpu, io);
        // First observation: baselines only.
        h.observe(100, [p(1, 50, 1000, 10)].into_iter());
        assert!(h.apps.is_empty());
        assert_eq!(h.since, 100);
        // Same process later: the difference. A new process: in full.
        h.observe(101, [p(1, 50, 1500, 30), p(2, 100, 200, 5)].into_iter());
        assert_eq!(h.apps["name:k1"].cpu_ms, 500);
        assert_eq!(h.apps["name:k1"].io_bytes, 20);
        assert_eq!(h.apps["name:k2"].cpu_ms, 200);
        // A reused PID with an older start time than the last observation: baseline.
        h.observe(102, [p(1, 60, 9000, 0)].into_iter());
        assert_eq!(h.apps["name:k1"].cpu_ms, 500);
        h.add_net("name:k2".into(), "k2", 1234);
        assert_eq!(h.apps["name:k2"].net_bytes, 1234);
    }

    #[test]
    fn round_trips() {
        let mut apps = HashMap::new();
        apps.insert(r"c:\a\b.exe".to_owned(), AppUsage { name: "b.exe".into(), cpu_ms: 5, io_bytes: 6, net_bytes: 7 });
        let (since, back) = parse(&to_text(42, &apps));
        assert_eq!(since, 42);
        assert_eq!(back, apps);
        assert_eq!(parse("garbage\nx\ty").1.len(), 0);
        assert_eq!(app_key(None, "System"), "name:system");
    }
}
