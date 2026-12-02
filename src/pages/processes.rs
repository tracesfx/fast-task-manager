//! The Processes page: system totals and view controls on top, then the
//! live treemap, then the process table.
//!
//! It never polls. It repaints only when egui receives input, when the
//! sampler publishes a new snapshot, when an action finishes, or while a
//! treemap transition is running.

use std::sync::Arc;

use eframe::egui;
use egui_extras::{Column, TableBuilder, TableRow};

use crate::actions::{self, Priority, ProcTarget, Request};
use crate::format;
use crate::model::{NetTrace, Snapshot};
use crate::pages::Nav;
use crate::sampler::Refresher;
use crate::toasts::Notifier;
use crate::treemap::Treemap;
use crate::view::{self, Metrics, ProcKey, Row, RowId, RowKind, Sort, SortColumn, View, ViewMode, ViewState};

const INTERVALS_MS: [u64; 5] = [250, 500, 1000, 2000, 5000];
const INDENT: f32 = 16.0;

const COLUMNS: [(SortColumn, &str); 12] = [
    (SortColumn::Name, "Name"),
    (SortColumn::Pid, "PID"),
    (SortColumn::ParentPid, "PPID"),
    (SortColumn::Cpu, "CPU %"),
    (SortColumn::WorkingSet, "Working set"),
    (SortColumn::Private, "Private"),
    (SortColumn::DiskRead, "Disk read"),
    (SortColumn::DiskWrite, "Disk write"),
    (SortColumn::Gpu, "GPU %"),
    (SortColumn::Network, "Network"),
    (SortColumn::Started, "Running for"),
    (SortColumn::Path, "Path"),
];

/// Something the user did this frame, applied after the table is drawn.
enum UiAction {
    Sort(SortColumn),
    Toggle(RowId),
    Select(RowId),
    /// Selected in the treemap: also scroll the table to it.
    Reveal(RowId),
    Run(Request),
    Nav(Nav),
    /// Restart as administrator (for the Network column).
    Elevate,
}

pub struct ProcessesPage {
    snapshot: Arc<Snapshot>,
    state: ViewState,
    view: View,
    /// Snapshot seq the view was built from.
    view_seq: u64,
    view_dirty: bool,
    selected: Option<RowId>,
    /// Scroll the table to the selection on the next frame.
    scroll_to_selected: bool,
    treemap: Treemap,
    pub show_treemap: bool,
    /// Optional columns; their data is only collected while shown.
    pub show_gpu: bool,
    pub show_network: bool,
    elevated: bool,
    /// "Go to details / service(s)", for the shell to follow.
    pub nav: Option<Nav>,
    notifier: Notifier,
    refresher: Refresher,
    ctx: egui::Context,
}

impl ProcessesPage {
    pub fn new(
        notifier: Notifier,
        refresher: Refresher,
        show_treemap: bool,
        (show_gpu, show_network): (bool, bool),
        elevated: bool,
    ) -> Self {
        Self {
            ctx: notifier.ctx().clone(),
            snapshot: Arc::default(),
            state: ViewState::default(),
            view: View::default(),
            view_seq: u64::MAX,
            view_dirty: true,
            selected: None,
            scroll_to_selected: false,
            treemap: Treemap::default(),
            show_treemap,
            show_gpu,
            show_network,
            elevated,
            nav: None,
            notifier,
            refresher,
        }
    }

    fn run(&self, request: Request) {
        let notifier = self.notifier.clone();
        let refresher = self.refresher.clone();
        actions::spawn(request, move |outcome| {
            if let Some(outcome) = outcome {
                notifier.notify(outcome);
            }
            refresher.refresh_now();
            notifier.ctx().request_repaint();
        });
    }

    fn apply(&mut self, action: UiAction) {
        match action {
            UiAction::Sort(column) => {
                let sort = &mut self.state.sort;
                if sort.column == column {
                    sort.descending = !sort.descending;
                } else {
                    *sort = Sort {
                        column,
                        descending: column.default_descending(),
                    };
                }
                self.view_dirty = true;
            }
            UiAction::Toggle(id) => {
                self.state.toggle(&id);
                self.selected = Some(id);
                self.view_dirty = true;
            }
            UiAction::Select(id) => self.selected = Some(id),
            UiAction::Reveal(id) => {
                self.selected = Some(id);
                self.scroll_to_selected = true;
            }
            UiAction::Run(request) => self.run(request),
            UiAction::Nav(nav) => self.nav = Some(nav),
            UiAction::Elevate => crate::app::relaunch_elevated(&self.notifier, crate::pages::Page::Processes),
        }
        // Show the result now rather than on the next snapshot.
        self.ctx.request_repaint();
    }

    /// Processes the selected row stands for, for the Delete key.
    fn selected_targets(&self) -> Vec<ProcTarget> {
        let procs = &self.snapshot.processes;
        match &self.selected {
            Some(RowId::Group(key)) => match self.view.find_group(key) {
                Some(g) => g.members.iter().map(|&i| ProcTarget::of(&procs[i])).collect(),
                // Picked in the treemap while the table isn't in Apps mode.
                None => procs
                    .iter()
                    .filter(|p| view::group_key(p) == *key)
                    .map(ProcTarget::of)
                    .collect(),
            },
            Some(RowId::Proc(key)) => procs
                .iter()
                .filter(|p| ProcKey::of(p) == *key)
                .map(ProcTarget::of)
                .collect(),
            None => Vec::new(),
        }
    }

    /// Whether `row` (with identity `id`) shows as selected. Besides an exact
    /// match, a group picked in the treemap highlights its processes in Tree
    /// and Processes modes, and a process highlights its collapsed group.
    fn row_selected(&self, row: &Row, id: &RowId) -> bool {
        let Some(selected) = &self.selected else {
            return false;
        };
        if selected == id {
            return true;
        }
        let procs = &self.snapshot.processes;
        match (selected, row.kind) {
            (RowId::Group(key), RowKind::Process(i)) => {
                self.state.mode != ViewMode::Apps && view::group_key(&procs[i]) == *key
            }
            (RowId::Proc(key), RowKind::Group(g)) => {
                row.expander != Some(true)
                    && self.view.groups[g].members.iter().any(|&i| ProcKey::of(&procs[i]) == *key)
            }
            _ => false,
        }
    }

    fn selected_row_index(&self) -> Option<usize> {
        let procs = &self.snapshot.processes;
        self.view
            .rows
            .iter()
            .position(|row| self.row_selected(row, &self.view.row_id(row, procs)))
    }

    fn totals_panel(&mut self, ui: &mut egui::Ui, interval_ms: &mut u64) {
        let snap = &self.snapshot;
        let sys = &snap.system;

        ui.horizontal(|ui| {
            ui.strong(format!("CPU {:.1}%", sys.cpu_percent));
            ui.separator();
            let mem_frac = if sys.total_memory > 0 {
                sys.used_memory as f32 / sys.total_memory as f32
            } else {
                0.0
            };
            ui.strong(format!(
                "RAM {} / {} ({:.0}%)",
                format::bytes(sys.used_memory),
                format::bytes(sys.total_memory),
                mem_frac * 100.0
            ));
            if sys.commit_limit > 0 {
                ui.separator();
                ui.label(format!(
                    "Committed {} / {}",
                    format::bytes(sys.commit_total),
                    format::bytes(sys.commit_limit)
                ))
                .on_hover_text(format!(
                    "Cached {}  ·  Paged pool {}  ·  Non-paged pool {}",
                    format::bytes(sys.cached),
                    format::bytes(sys.paged_pool),
                    format::bytes(sys.nonpaged_pool)
                ));
            }
            ui.separator();
            if sys.threads > 0 {
                ui.label(format!(
                    "{} processes  ·  {} threads  ·  {} handles",
                    format::count(snap.processes.len() as u64),
                    format::count(u64::from(sys.threads)),
                    format::count(u64::from(sys.handles))
                ));
            } else {
                ui.label(format!("{} processes", snap.processes.len()));
            }
            ui.separator();
            ui.label(format!(
                "sample took {:.1} ms",
                snap.sample_cost.as_secs_f64() * 1000.0
            ));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("interval")
                    .selected_text(interval_label(*interval_ms))
                    .show_ui(ui, |ui| {
                        for ms in INTERVALS_MS {
                            ui.selectable_value(interval_ms, ms, interval_label(ms));
                        }
                    });
                ui.label("Refresh:");
            });
        });

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (i, pct) in sys.per_core_percent.iter().enumerate() {
                ui.add(
                    egui::ProgressBar::new(pct / 100.0)
                        .desired_width(70.0)
                        .text(format!("{i}: {pct:.0}%")),
                );
            }
        });
    }

    fn view_controls(&mut self, ui: &mut egui::Ui) {
        let focus_filter = ui.input_mut(|i| {
            i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND,
                egui::Key::F,
            ))
        });

        ui.horizontal(|ui| {
            for (mode, label) in [
                (ViewMode::Apps, "Apps"),
                (ViewMode::Tree, "Tree"),
                (ViewMode::Processes, "Processes"),
            ] {
                if ui
                    .selectable_label(self.state.mode == mode, label)
                    .clicked()
                    && self.state.mode != mode
                {
                    self.state.mode = mode;
                    self.view_dirty = true;
                }
            }
            ui.separator();

            let filter = ui.add(
                egui::TextEdit::singleline(&mut self.state.filter)
                    .hint_text("Filter by name, path or PID  (Ctrl+F)")
                    .desired_width(300.0),
            );
            if focus_filter {
                filter.request_focus();
            }
            if filter.changed() {
                self.view_dirty = true;
            }
            let escape = filter.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
            if !self.state.filter.is_empty() && (escape || ui.small_button("✖").clicked()) {
                self.state.filter.clear();
                self.view_dirty = true;
            }
            ui.separator();
            ui.toggle_value(&mut self.show_treemap, "Treemap");
        });
    }

    /// The columns shown, in order.
    fn columns(&self) -> Vec<(SortColumn, &'static str)> {
        COLUMNS
            .into_iter()
            .filter(|(c, _)| match c {
                SortColumn::Gpu => self.show_gpu,
                SortColumn::Network => self.show_network,
                _ => true,
            })
            .collect()
    }

    /// Right-click menu of the table header: the optional columns.
    fn column_menu(&mut self, ui: &mut egui::Ui) {
        let mut changed = ui.checkbox(&mut self.show_gpu, "GPU").changed();
        changed |= ui
            .checkbox(&mut self.show_network, "Network")
            .on_hover_text("Per-process network traffic (needs administrator rights)")
            .changed();
        if changed {
            let sort = self.state.sort.column;
            if (sort == SortColumn::Gpu && !self.show_gpu) || (sort == SortColumn::Network && !self.show_network) {
                self.state.sort = Sort { column: SortColumn::Cpu, descending: true };
            }
            self.view_dirty = true;
        }
    }

    /// Header of the Network column, with why it's empty if it is.
    fn network_header(&self, ui: &mut egui::Ui, label: String, action: &mut Option<UiAction>) -> egui::Response {
        let button = ui.add(egui::Button::new(egui::RichText::new(label).strong()).frame(false));
        if !self.elevated {
            if ui
                .small_button("Admin required")
                .on_hover_text("Per-process network traffic needs administrator rights. Click to restart as administrator.")
                .clicked()
            {
                *action = Some(UiAction::Elevate);
            }
        } else if let NetTrace::Failed(code) = self.snapshot.net_trace {
            ui.label("⚠").on_hover_text(format!("The network trace could not start (error {code})."));
        }
        button
    }

    fn process_table(&mut self, ui: &mut egui::Ui, scroll_to: Option<usize>) -> Option<UiAction> {
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mut action = None;
        let sort = self.state.sort;
        let columns = self.columns();

        let mut builder = TableBuilder::new(ui);
        if let Some(row) = scroll_to {
            builder = builder.scroll_to_row(row, Some(egui::Align::Center));
        }
        builder = builder
            .id_salt(("process_table", self.show_gpu, self.show_network))
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
        for &(column, _) in &columns {
            builder = builder.column(match column {
                SortColumn::Name => Column::initial(260.0).at_least(80.0).clip(true),
                SortColumn::Pid | SortColumn::ParentPid | SortColumn::Cpu | SortColumn::Gpu => {
                    Column::initial(60.0).at_least(40.0)
                }
                SortColumn::Network => Column::initial(110.0).at_least(50.0).clip(true),
                SortColumn::Path => Column::remainder().at_least(80.0).clip(true),
                _ => Column::initial(90.0).at_least(50.0),
            });
        }
        builder
            .header(row_height + 2.0, |mut header| {
                for &(column, label) in &columns {
                    header.col(|ui| {
                        let arrow = match (sort.column == column, sort.descending) {
                            (true, true) => " ⏷",
                            (true, false) => " ⏶",
                            _ => "",
                        };
                        let label = format!("{label}{arrow}");
                        let button = if column == SortColumn::Network {
                            self.network_header(ui, label, &mut action)
                        } else {
                            ui.add(egui::Button::new(egui::RichText::new(label).strong()).frame(false))
                        };
                        if button.clicked() {
                            action = Some(UiAction::Sort(column));
                        }
                        button
                            .on_hover_text("Right-click to add or remove the GPU and Network columns")
                            .context_menu(|ui| self.column_menu(ui));
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.view.rows.len(), |mut table_row| {
                    let row = self.view.rows[table_row.index()];
                    self.table_row(&mut table_row, &row, &mut action);
                });
            });

        action
    }

    fn table_row(&self, table_row: &mut TableRow, row: &Row, action: &mut Option<UiAction>) {
        if let RowKind::Section(kind, count) = row.kind {
            table_row.col(|ui| {
                ui.label(egui::RichText::new(format!("{} ({count})", kind.section_label())).strong());
            });
            return;
        }
        let procs = &self.snapshot.processes;
        let id = self.view.row_id(row, procs);
        table_row.set_selected(self.row_selected(row, &id));

        // A multi-process group shows sums and no single PID.
        let (m, count) = match row.kind {
            RowKind::Group(g) => {
                let group = &self.view.groups[g];
                if group.members.len() == 1 {
                    (Metrics::of(&procs[group.members[0]]), 1)
                } else {
                    (group.metrics(procs), group.members.len())
                }
            }
            RowKind::Process(i) => (Metrics::of(&procs[i]), 1),
            RowKind::Section(..) => return,
        };
        let is_aggregate = count > 1;
        // The process behind a single-process row, for its details.
        let single = match row.kind {
            RowKind::Process(i) => Some(&procs[i]),
            RowKind::Section(..) => None,
            RowKind::Group(g) => match self.view.groups[g].members.as_slice() {
                [i] => Some(&procs[*i]),
                _ => None,
            },
        };

        table_row.col(|ui| {
            ui.add_space(f32::from(row.depth) * INDENT);
            match row.expander {
                Some(expanded) => {
                    let icon = if expanded { "⏷" } else { "⏵" };
                    if ui.add(egui::Button::new(icon).frame(false)).clicked() {
                        *action = Some(UiAction::Toggle(id.clone()));
                    }
                }
                None => ui.add_space(INDENT),
            }
            let label = if is_aggregate {
                format!("{} ({count})", m.name)
            } else {
                m.name.to_owned()
            };
            let mut text = egui::RichText::new(label);
            if row.context_only {
                text = text.weak();
            }
            ui.label(text);
            if single.is_some_and(|p| p.counters.suspended) {
                ui.weak("Suspended");
            } else if single.is_some_and(|p| p.efficiency) {
                ui.weak("🍃").on_hover_text("Efficiency mode");
            }
        });
        table_row.col(|ui| {
            if !is_aggregate {
                right(ui, m.pid.to_string());
            }
        });
        table_row.col(|ui| {
            if let (false, Some(ppid)) = (is_aggregate, m.parent_pid) {
                right(ui, ppid.to_string());
            }
        });
        table_row.col(|ui| right(ui, format::cpu(m.cpu_percent)));
        table_row.col(|ui| right(ui, format::mem(m.working_set)));
        table_row.col(|ui| right(ui, format::mem(m.private_bytes)));
        table_row.col(|ui| right(ui, format::rate(m.disk_read_per_sec)));
        table_row.col(|ui| right(ui, format::rate(m.disk_write_per_sec)));
        if self.show_gpu {
            table_row.col(|ui| {
                if let Some(g) = m.gpu_percent {
                    right(ui, format::cpu(g));
                }
            });
        }
        if self.show_network {
            table_row.col(|ui| {
                if let Some(n) = m.net_per_sec {
                    right(ui, format::bits(n as f64 * 8.0));
                }
            });
        }
        table_row.col(|ui| {
            if m.start_time != 0 {
                right(
                    ui,
                    format::elapsed(self.snapshot.unix_time.saturating_sub(m.start_time)),
                );
            }
        });
        table_row.col(|ui| {
            if let Some(exe) = m.exe {
                ui.label(exe.display().to_string());
            }
        });

        let mut response = table_row.response();
        if let Some(p) = single {
            response = response.on_hover_ui(|ui| process_tooltip(ui, p));
        }
        if action.is_none() {
            if response.double_clicked() && row.expander.is_some() {
                *action = Some(UiAction::Toggle(id.clone()));
            } else if response.clicked() || response.secondary_clicked() {
                *action = Some(UiAction::Select(id.clone()));
            }
        }
        response.context_menu(|ui| self.context_menu(ui, row, m.exe, action));
    }

    fn context_menu(
        &self,
        ui: &mut egui::Ui,
        row: &Row,
        exe: Option<&std::path::Path>,
        action: &mut Option<UiAction>,
    ) {
        let procs = &self.snapshot.processes;
        let targets: Vec<ProcTarget> = match row.kind {
            RowKind::Group(g) => self.view.groups[g]
                .members
                .iter()
                .map(|&i| ProcTarget::of(&procs[i]))
                .collect(),
            RowKind::Process(i) => vec![ProcTarget::of(&procs[i])],
            RowKind::Section(..) => Vec::new(),
        };
        let mut run = |ui: &mut egui::Ui, request: Request| {
            *action = Some(UiAction::Run(request));
            ui.close_menu();
        };

        if targets.len() > 1 {
            if ui
                .button(format!("End group ({} processes)", targets.len()))
                .clicked()
            {
                run(ui, Request::End(targets.clone()));
            }
        } else if ui.button("End process").clicked() {
            run(ui, Request::End(targets.clone()));
        }

        // Tree mode: a process with children can be ended with its subtree.
        if let RowKind::Process(i) = row.kind {
            let subtree = self.view.subtree(i);
            if subtree.len() > 1
                && ui
                    .button(format!("End process tree ({} processes)", subtree.len()))
                    .clicked()
            {
                let tree = subtree.iter().map(|&j| ProcTarget::of(&procs[j])).collect();
                run(ui, Request::End(tree));
            }
        }

        // On if every process of the row is in Efficiency mode.
        let efficient = match row.kind {
            RowKind::Group(g) => self.view.groups[g].members.iter().all(|&i| procs[i].efficiency),
            RowKind::Process(i) => procs[i].efficiency,
            RowKind::Section(..) => false,
        };
        let label = format!("{} {}", if efficient { "✔" } else { "🍃" }, actions::efficiency_label());
        if !targets.is_empty() && ui.button(label).clicked() {
            run(ui, Request::Efficiency(targets.clone(), !efficient));
        }

        ui.menu_button("Set priority", |ui| {
            for priority in Priority::ALL {
                if ui.button(priority.label()).clicked() {
                    run(ui, Request::SetPriority(targets.clone(), priority));
                }
            }
        });

        ui.separator();
        let open = ui.add_enabled(exe.is_some(), egui::Button::new("Open file location"));
        if let (true, Some(exe)) = (open.clicked(), exe) {
            run(ui, Request::OpenLocation(exe.to_path_buf()));
        }

        // Single-process rows can jump to the Details / Services pages.
        let single = match row.kind {
            RowKind::Process(i) => Some(&procs[i]),
            RowKind::Group(g) if self.view.groups[g].members.len() == 1 => Some(&procs[self.view.groups[g].members[0]]),
            _ => None,
        };
        if let Some(p) = single {
            ui.separator();
            if ui.button("Go to details").clicked() {
                *action = Some(UiAction::Nav(Nav::Details(p.pid)));
                ui.close_menu();
            }
            if !p.services.is_empty() && ui.button("Go to service(s)").clicked() {
                *action = Some(UiAction::Nav(Nav::Services(p.pid)));
                ui.close_menu();
            }
        }
    }
}

impl ProcessesPage {
    /// Draws the page. `interval_ms` is the shared refresh setting; the
    /// caller applies a change.
    pub fn ui(&mut self, ctx: &egui::Context, snapshot: &Arc<Snapshot>, interval_ms: &mut u64) {
        self.snapshot = Arc::clone(snapshot);

        egui::TopBottomPanel::top("totals").show(ctx, |ui| {
            ui.add_space(4.0);
            self.totals_panel(ui, interval_ms);
            ui.add_space(2.0);
            self.view_controls(ui);
            ui.add_space(4.0);
        });

        // Rebuild after the controls so filter/mode edits apply this frame.
        if self.view_dirty || self.view_seq != self.snapshot.seq {
            self.view = self.state.build(&self.snapshot);
            // Always, so the treemap's process indices match the snapshot.
            self.treemap.set_groups(self.state.app_groups(&self.snapshot));
            self.view_seq = self.snapshot.seq;
            self.view_dirty = false;
        }

        if self.show_treemap {
            let max_height = (ctx.screen_rect().height() - 250.0).max(150.0);
            let picked = egui::TopBottomPanel::top("treemap")
                .resizable(true)
                .default_height(300.0)
                .height_range(120.0..=max_height)
                .show(ctx, |ui| {
                    self.treemap
                        .ui(ui, &self.snapshot.processes, self.selected.as_ref())
                })
                .inner;
            if let Some(id) = picked {
                self.apply(UiAction::Reveal(id));
            }
        }

        let scroll_to = std::mem::take(&mut self.scroll_to_selected)
            .then(|| self.selected_row_index())
            .flatten();
        let action = egui::CentralPanel::default()
            .show(ctx, |ui| self.process_table(ui, scroll_to))
            .inner;
        if let Some(action) = action {
            self.apply(action);
        }

        // Delete ends the selection, unless a text field has focus.
        if ctx.memory(|m| m.focused().is_none()) && ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
            let targets = self.selected_targets();
            if !targets.is_empty() {
                self.run(Request::End(targets));
            }
        }
    }
}

/// Details of one process from the native backend's counters.
fn process_tooltip(ui: &mut egui::Ui, p: &crate::model::ProcessInfo) {
    let c = &p.counters;
    if c.threads == 0 {
        return; // sysinfo backend: no counters
    }
    egui::Grid::new("proc_tip").num_columns(2).spacing([16.0, 2.0]).show(ui, |ui| {
        let mut row = |k: &str, v: String| {
            ui.weak(k);
            ui.label(v);
            ui.end_row();
        };
        let cpu = p.cpu_time.as_secs();
        row("CPU time", format::elapsed(cpu));
        row("Memory (private working set)", format::mem(c.private_working_set));
        row("Peak working set", format::mem(c.peak_working_set));
        row("Paged / non-paged pool", format!("{} / {}", format::bytes(c.paged_pool), format::bytes(c.nonpaged_pool)));
        row("Page faults", format::count(u64::from(c.page_faults)));
        row("Threads", format::count(u64::from(c.threads)));
        row("Handles", format::count(u64::from(c.handles)));
        row("Base priority", c.base_priority.to_string());
        row("Session", c.session_id.to_string());
        row(
            "I/O reads / writes / other",
            format!("{} / {} / {}", format::count(c.read_ops), format::count(c.write_ops), format::count(c.other_ops)),
        );
        if c.suspended {
            row("Status", "Suspended".into());
        }
    });
}

fn right(ui: &mut egui::Ui, text: String) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.label(text);
    });
}

fn interval_label(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{} s", ms / 1000)
    }
}
