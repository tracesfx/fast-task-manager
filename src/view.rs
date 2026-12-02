//! Turns a snapshot into the rows shown in the table: grouping into apps,
//! parent/child tree layout, filtering and sorting.
//!
//! Rebuilt only when a new snapshot arrives or a view setting changes. All
//! UI state (expanded groups, collapsed tree nodes, selection) is keyed by
//! group key or `ProcKey`, never by row index, so it survives rebuilds.
//!
//! Ordering is stable: rows compare on the sort column at its *displayed*
//! precision, and ties keep the order they had in the previous build.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::format;
use crate::model::{ProcKind, ProcessInfo, Snapshot};

/// Identifies one process across snapshots; the start time guards against
/// PID reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProcKey {
    pub pid: u32,
    pub start_time: u64,
}

impl ProcKey {
    pub fn of(p: &ProcessInfo) -> Self {
        Self {
            pid: p.pid,
            start_time: p.start_time,
        }
    }
}

/// Stable identity of a table row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowId {
    Group(String),
    Proc(ProcKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    /// Processes grouped by executable.
    Apps,
    /// Parent/child process tree.
    Tree,
    /// Flat list of all processes.
    Processes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortColumn {
    Pid,
    ParentPid,
    Name,
    Cpu,
    WorkingSet,
    Private,
    DiskRead,
    DiskWrite,
    Gpu,
    GpuMemory,
    Network,
    Started,
    Path,
}

impl ViewMode {
    pub const ALL: [ViewMode; 3] = [ViewMode::Apps, ViewMode::Tree, ViewMode::Processes];

    /// Stable id for the settings file.
    pub fn id(self) -> &'static str {
        match self {
            Self::Apps => "apps",
            Self::Tree => "tree",
            Self::Processes => "processes",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }
}

impl SortColumn {
    pub const ALL: [SortColumn; 13] = [
        Self::Pid,
        Self::ParentPid,
        Self::Name,
        Self::Cpu,
        Self::WorkingSet,
        Self::Private,
        Self::DiskRead,
        Self::DiskWrite,
        Self::Gpu,
        Self::GpuMemory,
        Self::Network,
        Self::Started,
        Self::Path,
    ];

    /// Stable id for the settings file.
    pub fn id(self) -> &'static str {
        match self {
            Self::Pid => "pid",
            Self::ParentPid => "ppid",
            Self::Name => "name",
            Self::Cpu => "cpu",
            Self::WorkingSet => "working_set",
            Self::Private => "private",
            Self::DiskRead => "disk_read",
            Self::DiskWrite => "disk_write",
            Self::Gpu => "gpu",
            Self::GpuMemory => "gpu_memory",
            Self::Network => "network",
            Self::Started => "started",
            Self::Path => "path",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }

    /// Numeric "how much" columns sort biggest-first on first click.
    pub fn default_descending(self) -> bool {
        matches!(
            self,
            Self::Cpu | Self::WorkingSet | Self::Private | Self::DiskRead | Self::DiskWrite | Self::Gpu | Self::GpuMemory | Self::Network
        )
    }

    fn compare(self, a: &Metrics, b: &Metrics) -> Ordering {
        match self {
            Self::Pid => a.pid.cmp(&b.pid),
            Self::ParentPid => a.parent_pid.cmp(&b.parent_pid),
            Self::Name => cmp_ignore_ascii_case(a.name, b.name),
            Self::Cpu => format::cpu_key(a.cpu_percent).cmp(&format::cpu_key(b.cpu_percent)),
            Self::WorkingSet => format::mem_key(a.working_set).cmp(&format::mem_key(b.working_set)),
            Self::Private => {
                format::mem_key(a.private_bytes).cmp(&format::mem_key(b.private_bytes))
            }
            Self::DiskRead => {
                format::rate_key(a.disk_read_per_sec).cmp(&format::rate_key(b.disk_read_per_sec))
            }
            Self::DiskWrite => format::rate_key(a.disk_write_per_sec)
                .cmp(&format::rate_key(b.disk_write_per_sec)),
            Self::Gpu => a.gpu_percent.map(format::cpu_key).cmp(&b.gpu_percent.map(format::cpu_key)),
            Self::GpuMemory => a.gpu_dedicated.map(format::mem_key).cmp(&b.gpu_dedicated.map(format::mem_key)),
            Self::Network => {
                let k = |m: &Metrics| m.net_per_sec.map(|b| format::bits_key(b as f64 * 8.0));
                k(a).cmp(&k(b))
            }
            // The column shows "running for", so a later start sorts lower.
            Self::Started => b.start_time.cmp(&a.start_time),
            Self::Path => a.exe.cmp(&b.exe),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub column: SortColumn,
    pub descending: bool,
}

impl Sort {
    fn cmp(self, a: &Metrics, b: &Metrics) -> Ordering {
        let ord = self.column.compare(a, b);
        if self.descending {
            ord.reverse()
        } else {
            ord
        }
    }
}

/// The values shown in one row, for either a process or a group.
pub struct Metrics<'a> {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub name: &'a str,
    pub exe: Option<&'a Path>,
    pub cpu_percent: f32,
    pub working_set: u64,
    pub private_bytes: u64,
    pub disk_read_per_sec: u64,
    pub disk_write_per_sec: u64,
    /// `None` while not collected.
    pub gpu_percent: Option<f32>,
    /// Dedicated and shared GPU memory; `None` while not collected.
    pub gpu_dedicated: Option<u64>,
    pub gpu_shared: Option<u64>,
    /// Bytes per second sent + received; `None` while not collected.
    pub net_per_sec: Option<u64>,
    pub start_time: u64,
}

impl<'a> Metrics<'a> {
    pub fn of(p: &'a ProcessInfo) -> Self {
        Self {
            pid: p.pid,
            parent_pid: p.parent_pid,
            name: p.display_name(),
            exe: p.exe.as_deref(),
            cpu_percent: p.cpu_percent,
            working_set: p.working_set,
            private_bytes: p.private_bytes,
            disk_read_per_sec: p.disk_read_per_sec,
            disk_write_per_sec: p.disk_write_per_sec,
            gpu_percent: p.gpu.as_ref().map(|g| g.util),
            gpu_dedicated: p.gpu.as_ref().map(|g| g.dedicated),
            gpu_shared: p.gpu.as_ref().map(|g| g.shared),
            net_per_sec: p.net.map(|n| n.total_per_sec()),
            start_time: p.start_time,
        }
    }
}

/// Processes sharing one executable.
pub struct Group {
    pub key: String,
    /// Indices into `Snapshot::processes`, sorted. Only filter matches.
    pub members: Vec<usize>,
    min_pid: u32,
    cpu_percent: f32,
    working_set: u64,
    private_bytes: u64,
    disk_read_per_sec: u64,
    disk_write_per_sec: u64,
    gpu_percent: Option<f32>,
    gpu_dedicated: Option<u64>,
    gpu_shared: Option<u64>,
    net_per_sec: Option<u64>,
    /// Earliest known start time of any member (0 = unknown).
    start_time: u64,
    /// Apps if any member has a window, else Windows if all members are.
    pub kind: ProcKind,
}

impl Group {
    fn new(key: String) -> Self {
        Self {
            key,
            members: Vec::new(),
            min_pid: u32::MAX,
            cpu_percent: 0.0,
            working_set: 0,
            private_bytes: 0,
            disk_read_per_sec: 0,
            disk_write_per_sec: 0,
            gpu_percent: None,
            gpu_dedicated: None,
            gpu_shared: None,
            net_per_sec: None,
            start_time: 0,
            kind: ProcKind::Windows,
        }
    }

    fn add(&mut self, index: usize, p: &ProcessInfo) {
        self.members.push(index);
        self.kind = self.kind.min(p.kind);
        self.min_pid = self.min_pid.min(p.pid);
        self.cpu_percent += p.cpu_percent;
        self.working_set += p.working_set;
        self.private_bytes += p.private_bytes;
        self.disk_read_per_sec += p.disk_read_per_sec;
        self.disk_write_per_sec += p.disk_write_per_sec;
        if let Some(g) = &p.gpu {
            *self.gpu_percent.get_or_insert(0.0) += g.util;
            *self.gpu_dedicated.get_or_insert(0) += g.dedicated;
            *self.gpu_shared.get_or_insert(0) += g.shared;
        }
        if let Some(n) = p.net {
            *self.net_per_sec.get_or_insert(0) += n.total_per_sec();
        }
        if p.start_time != 0 && (self.start_time == 0 || p.start_time < self.start_time) {
            self.start_time = p.start_time;
        }
    }

    /// Summed metrics; name and path come from the (identical) members.
    pub fn metrics<'a>(&'a self, procs: &'a [ProcessInfo]) -> Metrics<'a> {
        let first = &procs[self.members[0]];
        Metrics {
            pid: self.min_pid,
            parent_pid: None,
            name: first.display_name(),
            exe: first.exe.as_deref(),
            cpu_percent: self.cpu_percent.min(100.0),
            working_set: self.working_set,
            private_bytes: self.private_bytes,
            disk_read_per_sec: self.disk_read_per_sec,
            disk_write_per_sec: self.disk_write_per_sec,
            gpu_percent: self.gpu_percent.map(|g| g.min(100.0)),
            gpu_dedicated: self.gpu_dedicated,
            gpu_shared: self.gpu_shared,
            net_per_sec: self.net_per_sec,
            start_time: self.start_time,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// Index into `View::groups`.
    Group(usize),
    /// Index into `Snapshot::processes`.
    Process(usize),
    /// Apps mode: a "Apps (5)" / "Background processes (80)" heading.
    Section(ProcKind, u32),
}

#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub kind: RowKind,
    pub depth: u16,
    /// `Some(expanded)` if the row has children it can show or hide.
    pub expander: Option<bool>,
    /// Shown only as the ancestor of a filter match (tree mode).
    pub context_only: bool,
}

/// Everything the table needs for one snapshot.
#[derive(Default)]
pub struct View {
    pub groups: Vec<Group>,
    pub rows: Vec<Row>,
    /// Tree mode only: children of each process, by snapshot index.
    pub children: Vec<Vec<usize>>,
}

impl View {
    pub fn row_id(&self, row: &Row, procs: &[ProcessInfo]) -> RowId {
        match row.kind {
            RowKind::Group(g) => RowId::Group(self.groups[g].key.clone()),
            RowKind::Process(i) => RowId::Proc(ProcKey::of(&procs[i])),
            RowKind::Section(kind, _) => RowId::Group(format!("section:{kind:?}")),
        }
    }

    pub fn find_group(&self, key: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.key == key)
    }

    /// `root` followed by all its descendants (tree mode), parents first.
    pub fn subtree(&self, root: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![root];
        while let Some(i) = stack.pop() {
            if !seen.insert(i) {
                continue;
            }
            out.push(i);
            if let Some(children) = self.children.get(i) {
                stack.extend(children.iter().rev());
            }
        }
        out
    }
}

/// Display order from the previous build, used to break ties.
#[derive(Default)]
struct Ranks {
    groups: HashMap<String, u32>,
    procs: HashMap<ProcKey, u32>,
}

struct RankBuilder<'a> {
    old: &'a Ranks,
    new: Ranks,
    next: u32,
}

impl<'a> RankBuilder<'a> {
    fn new(old: &'a Ranks) -> Self {
        Self {
            old,
            new: Ranks {
                groups: HashMap::with_capacity(old.groups.len()),
                procs: HashMap::with_capacity(old.procs.len()),
            },
            next: 0,
        }
    }

    fn old_proc(&self, p: &ProcessInfo) -> u32 {
        self.old.procs.get(&ProcKey::of(p)).copied().unwrap_or(u32::MAX)
    }

    fn old_group(&self, key: &str) -> u32 {
        self.old.groups.get(key).copied().unwrap_or(u32::MAX)
    }

    fn record_proc(&mut self, p: &ProcessInfo) {
        self.new.procs.insert(ProcKey::of(p), self.next);
        self.next += 1;
    }

    fn record_group(&mut self, key: &str) {
        self.new.groups.insert(key.to_owned(), self.next);
        self.next += 1;
    }

    fn sort_procs(&self, indices: &mut [usize], procs: &[ProcessInfo], sort: Sort) {
        indices.sort_by(|&a, &b| {
            let (pa, pb) = (&procs[a], &procs[b]);
            sort.cmp(&Metrics::of(pa), &Metrics::of(pb))
                .then_with(|| self.old_proc(pa).cmp(&self.old_proc(pb)))
                .then(pa.pid.cmp(&pb.pid))
        });
    }
}

/// View settings and per-row UI state that persist across snapshots.
pub struct ViewState {
    pub mode: ViewMode,
    pub sort: Sort,
    pub filter: String,
    /// Apps mode: groups are collapsed unless listed here.
    pub expanded_groups: HashSet<String>,
    /// Tree mode: nodes are expanded unless listed here.
    pub collapsed_procs: HashSet<ProcKey>,
    ranks: Ranks,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            mode: ViewMode::Apps,
            sort: Sort {
                column: SortColumn::Cpu,
                descending: true,
            },
            filter: String::new(),
            expanded_groups: HashSet::new(),
            collapsed_procs: HashSet::new(),
            ranks: Ranks::default(),
        }
    }
}

impl ViewState {
    pub fn toggle(&mut self, id: &RowId) {
        match id {
            RowId::Group(key) => {
                if !self.expanded_groups.remove(key) {
                    self.expanded_groups.insert(key.clone());
                }
            }
            RowId::Proc(key) => {
                if !self.collapsed_procs.remove(key) {
                    self.collapsed_procs.insert(*key);
                }
            }
        }
    }

    /// App groups of the processes matching the filter, whatever the mode
    /// (for the treemap). Members are in snapshot order.
    pub fn app_groups(&self, snap: &Snapshot) -> Vec<Group> {
        group_apps(&snap.processes, &self.matches(snap))
    }

    /// Which processes are shown. The System Idle Process (PID 0) never is:
    /// its "CPU" is idle time, and Task Manager leaves it off this view too.
    fn matches(&self, snap: &Snapshot) -> Vec<bool> {
        let filter = Filter::new(&self.filter);
        snap.processes.iter().map(|p| p.pid != 0 && filter.matches(p)).collect()
    }

    pub fn build(&mut self, snap: &Snapshot) -> View {
        let procs = &snap.processes;
        let filter = Filter::new(&self.filter);
        let matches = self.matches(snap);

        let mut ranks = RankBuilder::new(&self.ranks);
        let view = match self.mode {
            ViewMode::Apps => build_apps(procs, &matches, self.sort, &self.expanded_groups, &mut ranks),
            ViewMode::Tree => build_tree(
                procs,
                &matches,
                filter.is_active(),
                self.sort,
                &self.collapsed_procs,
                &mut ranks,
            ),
            ViewMode::Processes => build_flat(procs, &matches, self.sort, &mut ranks),
        };
        self.ranks = ranks.new;

        // Forget collapsed state of processes that no longer exist.
        if !self.collapsed_procs.is_empty() {
            let alive: HashSet<ProcKey> = procs.iter().map(ProcKey::of).collect();
            self.collapsed_procs.retain(|k| alive.contains(k));
        }
        view
    }
}

/// Groups the matching processes by executable, in first-seen order.
fn group_apps(procs: &[ProcessInfo], matches: &[bool]) -> Vec<Group> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    for (i, p) in procs.iter().enumerate() {
        if !matches[i] {
            continue;
        }
        let g = *index.entry(group_key(p)).or_insert_with_key(|key| {
            groups.push(Group::new(key.clone()));
            groups.len() - 1
        });
        groups[g].add(i, p);
    }
    groups
}

fn build_apps(
    procs: &[ProcessInfo],
    matches: &[bool],
    sort: Sort,
    expanded: &HashSet<String>,
    ranks: &mut RankBuilder,
) -> View {
    let mut groups = group_apps(procs, matches);
    for group in &mut groups {
        ranks.sort_procs(&mut group.members, procs, sort);
    }

    // Sections first (Apps, Background, Windows), then the chosen sort.
    let mut order: Vec<usize> = (0..groups.len()).collect();
    order.sort_by(|&a, &b| {
        let (ga, gb) = (&groups[a], &groups[b]);
        ga.kind
            .cmp(&gb.kind)
            .then_with(|| sort.cmp(&ga.metrics(procs), &gb.metrics(procs)))
            .then_with(|| ranks.old_group(&ga.key).cmp(&ranks.old_group(&gb.key)))
            .then(ga.min_pid.cmp(&gb.min_pid))
    });

    let mut rows = Vec::with_capacity(order.len() + 3);
    let mut section = None;
    for g in order {
        let group = &groups[g];
        if section != Some(group.kind) {
            section = Some(group.kind);
            let count = groups.iter().filter(|x| x.kind == group.kind).count() as u32;
            rows.push(Row {
                kind: RowKind::Section(group.kind, count),
                depth: 0,
                expander: None,
                context_only: false,
            });
        }
        ranks.record_group(&group.key);
        let expandable = group.members.len() > 1;
        let is_expanded = expandable && expanded.contains(&group.key);
        rows.push(Row {
            kind: RowKind::Group(g),
            depth: 0,
            expander: expandable.then_some(is_expanded),
            context_only: false,
        });
        for &i in &group.members {
            ranks.record_proc(&procs[i]);
            if is_expanded {
                rows.push(Row {
                    kind: RowKind::Process(i),
                    depth: 1,
                    expander: None,
                    context_only: false,
                });
            }
        }
    }

    View {
        groups,
        rows,
        children: Vec::new(),
    }
}

fn build_flat(procs: &[ProcessInfo], matches: &[bool], sort: Sort, ranks: &mut RankBuilder) -> View {
    let mut order: Vec<usize> = (0..procs.len()).filter(|&i| matches[i]).collect();
    ranks.sort_procs(&mut order, procs, sort);
    let rows = order
        .into_iter()
        .map(|i| {
            ranks.record_proc(&procs[i]);
            Row {
                kind: RowKind::Process(i),
                depth: 0,
                expander: None,
                context_only: false,
            }
        })
        .collect();
    View {
        groups: Vec::new(),
        rows,
        children: Vec::new(),
    }
}

fn build_tree(
    procs: &[ProcessInfo],
    matches: &[bool],
    filtering: bool,
    sort: Sort,
    collapsed: &HashSet<ProcKey>,
    ranks: &mut RankBuilder,
) -> View {
    let n = procs.len();
    let by_pid: HashMap<u32, usize> = procs.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();

    let mut children = vec![Vec::new(); n];
    let mut roots = Vec::new();
    for (i, p) in procs.iter().enumerate() {
        // A parent must have started no later than its child; otherwise the
        // parent PID has been reused by an unrelated process.
        let parent = p
            .parent_pid
            .and_then(|pp| by_pid.get(&pp).copied())
            .filter(|&j| j != i && procs[j].start_time <= p.start_time);
        match parent {
            Some(j) => children[j].push(i),
            None => roots.push(i),
        }
    }

    // Anything unreachable from a root sits on a parent cycle; promote one
    // node of each such cycle to a root so nothing disappears.
    let mut reachable = vec![false; n];
    let mut stack = roots.clone();
    for start in 0..=n {
        while let Some(i) = stack.pop() {
            if !std::mem::replace(&mut reachable[i], true) {
                stack.extend(&children[i]);
            }
        }
        if start < n && !reachable[start] {
            roots.push(start);
            stack.push(start);
        }
    }

    ranks.sort_procs(&mut roots, procs, sort);
    for list in &mut children {
        if list.len() > 1 {
            ranks.sort_procs(list, procs, sort);
        }
    }

    // With a filter, a node is shown if it or any descendant matches.
    let mut include = matches.to_vec();
    if filtering {
        let mut visited = vec![false; n];
        for &r in &roots {
            mark_included(r, &children, &mut include, &mut visited);
        }
    }

    let mut emitter = TreeEmitter {
        procs,
        children: &children,
        include: &include,
        matches,
        filtering,
        collapsed,
        visited: vec![false; n],
        rows: Vec::with_capacity(n),
    };
    for &r in &roots {
        emitter.emit(r, 0, true, ranks);
    }
    let rows = emitter.rows;

    View {
        groups: Vec::new(),
        rows,
        children,
    }
}

fn mark_included(i: usize, children: &[Vec<usize>], include: &mut [bool], visited: &mut [bool]) -> bool {
    visited[i] = true;
    let mut any = include[i];
    for &c in &children[i] {
        if !visited[c] && mark_included(c, children, include, visited) {
            any = true;
        }
    }
    include[i] = any;
    any
}

struct TreeEmitter<'a> {
    procs: &'a [ProcessInfo],
    children: &'a [Vec<usize>],
    include: &'a [bool],
    matches: &'a [bool],
    filtering: bool,
    collapsed: &'a HashSet<ProcKey>,
    visited: Vec<bool>,
    rows: Vec<Row>,
}

impl TreeEmitter<'_> {
    fn emit(&mut self, i: usize, depth: u16, visible: bool, ranks: &mut RankBuilder) {
        self.visited[i] = true;
        let p = &self.procs[i];
        ranks.record_proc(p);

        let shown = visible && self.include[i];
        // While filtering, paths to matches are always open.
        let expanded = self.filtering || !self.collapsed.contains(&ProcKey::of(p));
        if shown {
            let has_children = self.children[i].iter().any(|&c| self.include[c]);
            self.rows.push(Row {
                kind: RowKind::Process(i),
                depth,
                expander: has_children.then_some(expanded),
                context_only: self.filtering && !self.matches[i],
            });
        }
        let children = self.children;
        for &c in &children[i] {
            if !self.visited[c] {
                self.emit(c, depth + 1, shown && expanded, ranks);
            }
        }
    }
}

/// Executables are grouped by full path; processes whose path can't be read
/// (protected system processes) fall back to grouping by name.
pub fn group_key(p: &ProcessInfo) -> String {
    // Each service host is its own row, named after its services.
    if p.service_label.is_some() {
        return format!("svc:{}:{}", p.pid, p.start_time);
    }
    match &p.exe {
        Some(exe) if !exe.as_os_str().is_empty() => exe.to_string_lossy().to_lowercase(),
        _ => format!("name:{}", p.name.to_lowercase()),
    }
}

struct Filter<'a> {
    text: &'a str,
    pid: Option<u32>,
}

impl<'a> Filter<'a> {
    fn new(text: &'a str) -> Self {
        let text = text.trim();
        Self {
            text,
            pid: text.parse().ok(),
        }
    }

    fn is_active(&self) -> bool {
        !self.text.is_empty()
    }

    fn matches(&self, p: &ProcessInfo) -> bool {
        !self.is_active()
            || self.pid == Some(p.pid)
            || contains_ignore_ascii_case(&p.name, self.text)
            || p.service_label.as_deref().is_some_and(|l| contains_ignore_ascii_case(l, self.text))
            || p.exe
                .as_ref()
                .is_some_and(|e| contains_ignore_ascii_case(&e.to_string_lossy(), self.text))
    }
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn cmp_ignore_ascii_case(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn proc(pid: u32, ppid: Option<u32>, name: &str, cpu: f32, start: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            parent_pid: ppid,
            name: name.to_owned(),
            exe: Some(PathBuf::from(format!(r"C:\Apps\{name}"))),
            cpu_percent: cpu,
            start_time: start,
            ..Default::default()
        }
    }

    fn snap(seq: u64, processes: Vec<ProcessInfo>) -> Snapshot {
        Snapshot {
            seq,
            processes: std::sync::Arc::new(processes),
            ..Default::default()
        }
    }

    fn pids(view: &View, s: &Snapshot) -> Vec<u32> {
        view.rows
            .iter()
            .filter_map(|r| match r.kind {
                RowKind::Process(i) => Some(s.processes[i].pid),
                RowKind::Group(g) => Some(view.groups[g].min_pid),
                RowKind::Section(..) => None,
            })
            .collect()
    }

    #[test]
    fn idle_process_is_never_shown() {
        let s = snap(1, vec![proc(0, None, "System Idle Process", 95.0, 0), proc(4, None, "System", 1.0, 0)]);
        for mode in [ViewMode::Apps, ViewMode::Tree, ViewMode::Processes] {
            let mut st = ViewState { mode, ..Default::default() };
            let v = st.build(&s);
            assert_eq!(pids(&v, &s), [4], "{mode:?}");
        }
        assert_eq!(ViewState::default().app_groups(&s).len(), 1);
    }

    #[test]
    fn groups_by_executable_with_sums() {
        let s = snap(1, vec![
            proc(1, None, "chrome.exe", 1.0, 10),
            proc(2, None, "chrome.exe", 2.0, 11),
            proc(3, None, "code.exe", 0.5, 12),
        ]);
        let mut state = ViewState::default();
        let view = state.build(&s);
        // One "Background processes" heading, then the two groups.
        assert_eq!(view.rows.len(), 3);
        assert_eq!(view.rows[0].kind, RowKind::Section(ProcKind::Background, 2));
        let chrome = view.find_group(r"c:\apps\chrome.exe").unwrap();
        assert_eq!(chrome.members.len(), 2);
        assert!((chrome.metrics(&s.processes).cpu_percent - 3.0).abs() < 1e-6);
        assert_eq!(view.rows[1].expander, Some(false));

        state.toggle(&RowId::Group(chrome.key.clone()));
        assert_eq!(state.build(&s).rows.len(), 5);
    }

    #[test]
    fn apps_come_before_background_and_windows_processes() {
        let mut app = proc(3, None, "editor.exe", 0.0, 1);
        app.kind = ProcKind::App;
        let mut win = proc(1, None, "svchost.exe", 50.0, 1);
        win.kind = ProcKind::Windows;
        win.service_label = Some("Service Host: Audio".into());
        let s = snap(1, vec![win, proc(2, None, "tool.exe", 9.0, 1), app]);
        let view = ViewState::default().build(&s);
        let kinds: Vec<_> = view.rows.iter().map(|r| r.kind).collect();
        assert!(matches!(kinds[0], RowKind::Section(ProcKind::App, 1)));
        assert!(matches!(kinds[2], RowKind::Section(ProcKind::Background, 1)));
        assert!(matches!(kinds[4], RowKind::Section(ProcKind::Windows, 1)));
        assert_eq!(pids(&view, &s), [3, 2, 1]);
        // The service host is its own group, shown by its label.
        let host = &view.groups[match kinds[5] {
            RowKind::Group(g) => g,
            _ => panic!("expected a group"),
        }];
        assert_eq!(host.metrics(&s.processes).name, "Service Host: Audio");
        assert!(host.key.starts_with("svc:"));
    }

    #[test]
    fn ties_keep_previous_order() {
        let mut state = ViewState {
            mode: ViewMode::Processes,
            ..Default::default()
        };
        let first = snap(1, vec![proc(1, None, "a", 1.0, 1), proc(2, None, "b", 1.0, 1)]);
        assert_eq!(pids(&state.build(&first), &first), vec![1, 2]);
        // pid 2 is busier for one sample, then they tie again at display precision.
        let busy = snap(2, vec![proc(1, None, "a", 1.0, 1), proc(2, None, "b", 5.0, 1)]);
        assert_eq!(pids(&state.build(&busy), &busy), vec![2, 1]);
        let tie = snap(3, vec![proc(1, None, "a", 1.01, 1), proc(2, None, "b", 0.99, 1)]);
        assert_eq!(pids(&state.build(&tie), &tie), vec![2, 1]);
    }

    #[test]
    fn tree_ignores_reused_parent_pids_and_cycles() {
        let s = snap(1, vec![
            proc(10, None, "root.exe", 0.0, 100),
            proc(11, Some(10), "child.exe", 0.0, 200),
            // Parent PID 10 belongs to a process started *after* this one.
            proc(12, Some(10), "orphan.exe", 0.0, 50),
            // Two processes claiming each other as parent.
            proc(20, Some(21), "x.exe", 0.0, 300),
            proc(21, Some(20), "y.exe", 0.0, 300),
        ]);
        let mut state = ViewState {
            mode: ViewMode::Tree,
            sort: Sort { column: SortColumn::Pid, descending: false },
            ..Default::default()
        };
        let view = state.build(&s);
        let rows: Vec<(u32, u16)> = view
            .rows
            .iter()
            .map(|r| match r.kind {
                RowKind::Process(i) => (s.processes[i].pid, r.depth),
                RowKind::Group(_) | RowKind::Section(..) => unreachable!(),
            })
            .collect();
        assert_eq!(rows.len(), 5, "every process appears exactly once: {rows:?}");
        assert!(rows.contains(&(11, 1)));
        assert!(rows.contains(&(12, 0)));
        assert_eq!(view.subtree(0).len(), 2);
    }

    #[test]
    fn tree_filter_keeps_ancestors_as_context() {
        let s = snap(1, vec![
            proc(1, None, "explorer.exe", 0.0, 1),
            proc(2, Some(1), "cmd.exe", 0.0, 2),
            proc(3, Some(2), "python.exe", 0.0, 3),
            proc(4, None, "other.exe", 0.0, 4),
        ]);
        let mut state = ViewState {
            mode: ViewMode::Tree,
            filter: "PYTHON".into(),
            ..Default::default()
        };
        // Collapsed state is overridden while filtering.
        state.collapsed_procs.insert(ProcKey { pid: 1, start_time: 1 });
        let view = state.build(&s);
        assert_eq!(pids(&view, &s), vec![1, 2, 3]);
        let context: Vec<bool> = view.rows.iter().map(|r| r.context_only).collect();
        assert_eq!(context, vec![true, true, false]);
    }
}
