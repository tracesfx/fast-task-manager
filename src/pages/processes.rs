//! The Processes panes: the process table (mode buttons, filter, table), the
//! live treemap and App details. They share one view state, so a tile picked
//! in the treemap selects and reveals its row, and the selected app shows in
//! App details, whichever of them are open.
//!
//! It never polls. It repaints only when egui receives input, when the
//! sampler publishes a new snapshot, when an action finishes, or while a
//! treemap transition is running.

use std::sync::Arc;

use eframe::egui;
use egui_extras::{Column, TableBuilder, TableRow};

use crate::actions::{self, Priority, ProcTarget, Request};
use crate::format;
use crate::graphs;
use crate::history::History;
use crate::layout::Pane;
use crate::model::{NetTrace, Snapshot};
use crate::pages::Nav;
use crate::sampler::Refresher;
use crate::settings::{self, ColumnSetting, TableColumn};
use crate::toasts::Notifier;
use crate::treemap::{Capacity, Treemap};
use crate::view::{self, Metrics, ProcKey, Row, RowId, RowKind, Sort, SortColumn, View, ViewMode, ViewState};

const INDENT: f32 = 16.0;
const SPARKLINE_WIDTH: f32 = 90.0;

/// Something the user did this frame, applied after the table is drawn.
enum UiAction {
    Sort(SortColumn),
    Toggle(RowId),
    Select(RowId),
    /// Selected in the treemap or App details: also scroll the table to it.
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
    pub treemap: Treemap,
    /// What the treemap's context menu was opened on: tiles move while it is
    /// open.
    treemap_menu: Option<RowId>,
    /// Group key of the app shown in App details.
    pub detail: Option<String>,
    /// App details' processes (indices, busiest first) for (snapshot seq,
    /// key), so group keys aren't recomputed every frame.
    detail_members: Option<(u64, String, Vec<usize>)>,
    elevated: bool,
    /// Cross-pane requests ("Go to details", toggle the treemap, ...), for
    /// the shell to follow.
    pub nav: Option<Nav>,
    /// Set by the shell: the table pane gets the keyboard (Delete, Ctrl+F).
    pub keys: bool,
    /// Set by the shell: the treemap pane gets the keyboard (Delete).
    pub treemap_keys: bool,
    notifier: Notifier,
    refresher: Refresher,
    ctx: egui::Context,
}

impl ProcessesPage {
    pub fn new(notifier: Notifier, refresher: Refresher, elevated: bool) -> Self {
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
            treemap_menu: None,
            detail: None,
            detail_members: None,
            elevated,
            nav: None,
            keys: true,
            treemap_keys: false,
            notifier,
            refresher,
        }
    }

    /// The table's mode and sort, for the settings file.
    pub fn view_settings(&self) -> (ViewMode, Sort) {
        (self.state.mode, self.state.sort)
    }

    pub fn set_view_settings(&mut self, mode: ViewMode, sort: Sort) {
        self.state.mode = mode;
        self.state.sort = sort;
        self.view_dirty = true;
    }

    fn run(&self, request: Request) {
        crate::pages::run_action(request, &self.notifier, &self.refresher);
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
            // Clicking an app (not one of its processes) shows it in App details.
            UiAction::Select(id) => {
                self.follow_detail(&id);
                self.selected = Some(id);
            }
            UiAction::Reveal(id) => {
                self.follow_detail(&id);
                self.selected = Some(id);
                self.scroll_to_selected = true;
            }
            UiAction::Run(request) => self.run(request),
            UiAction::Nav(nav) => self.nav = Some(nav),
            UiAction::Elevate => crate::app::relaunch_elevated(&self.notifier, Pane::Processes),
        }
        // Show the result now rather than on the next snapshot.
        self.ctx.request_repaint();
    }

    fn follow_detail(&mut self, id: &RowId) {
        if let RowId::Group(key) = id {
            self.detail = Some(key.clone());
        }
    }

    /// Takes the latest snapshot and rebuilds the view (and the treemap's
    /// groups) if it or the view settings changed. Call once per frame
    /// before drawing any of the panes.
    pub fn refresh(&mut self, snapshot: &Arc<Snapshot>) {
        self.snapshot = Arc::clone(snapshot);
        self.rebuild_view();
    }

    fn rebuild_view(&mut self) {
        if self.view_dirty || self.view_seq != self.snapshot.seq {
            profile_scope!("view rebuild");
            self.view = self.state.build(&self.snapshot);
            // Always, so the treemap's process indices match the snapshot.
            let capacity = self.state.filter.trim().is_empty().then(|| Capacity::of(&self.snapshot));
            self.treemap.set_groups(self.state.app_groups(&self.snapshot), capacity);
            self.view_seq = self.snapshot.seq;
            self.view_dirty = false;
        }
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

    fn view_controls(&mut self, ui: &mut egui::Ui, treemap_open: bool) {
        let focus_filter = self.keys
            && ui.input_mut(|i| {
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
            if ui
                .selectable_label(treemap_open, "Treemap")
                .on_hover_text("Show or hide the Treemap pane")
                .clicked()
            {
                self.nav = Some(Nav::TogglePane(Pane::Treemap));
            }
        });
    }

    /// Right-click menu of the table header: which columns are shown.
    fn column_menu(&mut self, ui: &mut egui::Ui, columns: &mut [ColumnSetting]) {
        let mut changed = false;
        for c in columns.iter_mut() {
            changed |= settings::column_checkbox(ui, c).changed();
        }
        ui.separator();
        ui.weak("Order: Settings → Processes table columns");
        if changed {
            let shown = |column| settings::is_visible(columns, column);
            let sort = self.state.sort.column;
            if TableColumn::ALL.iter().any(|&c| c.sort() == Some(sort) && !shown(c)) {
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

    fn process_table(
        &mut self,
        ui: &mut egui::Ui,
        scroll_to: Option<usize>,
        settings_columns: &mut [ColumnSetting],
        history: &History,
    ) -> Option<UiAction> {
        profile_scope!("table");
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mut action = None;
        let sort = self.state.sort;
        // Only app rows have a CPU history.
        let columns: Vec<TableColumn> = settings_columns
            .iter()
            .filter(|c| c.visible && (c.column != TableColumn::CpuHistory || self.state.mode == ViewMode::Apps))
            .map(|c| c.column)
            .collect();

        // Column widths are remembered per column set.
        let mut builder = TableBuilder::new(ui).id_salt(("process_table", &columns));
        if let Some(row) = scroll_to {
            builder = builder.scroll_to_row(row, Some(egui::Align::Center));
        }
        builder = builder
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
        for (i, &c) in columns.iter().enumerate() {
            builder = builder.column(column_spec(c, i + 1 == columns.len()));
        }
        builder
            .header(row_height + 2.0, |mut header| {
                for &c in &columns {
                    header.col(|ui| {
                        let button = match c.sort() {
                            None => ui.add(egui::Label::new(egui::RichText::new(c.label()).strong()).sense(egui::Sense::click())),
                            Some(column) => {
                                let arrow = match (sort.column == column, sort.descending) {
                                    (true, true) => " ⏷",
                                    (true, false) => " ⏶",
                                    _ => "",
                                };
                                let label = format!("{}{arrow}", c.label());
                                let button = if c == TableColumn::Network {
                                    self.network_header(ui, label, &mut action)
                                } else {
                                    ui.add(egui::Button::new(egui::RichText::new(label).strong()).frame(false))
                                };
                                if button.clicked() {
                                    action = Some(UiAction::Sort(column));
                                }
                                button
                            }
                        };
                        button
                            .on_hover_text("Right-click to choose columns")
                            .context_menu(|ui| self.column_menu(ui, settings_columns));
                    });
                }
            })
            .body(|body| {
                // Virtualized: only the rows in view are laid out.
                body.rows(row_height, self.view.rows.len(), |mut table_row| {
                    let row = self.view.rows[table_row.index()];
                    self.table_row(&mut table_row, &row, &columns, history, &mut action);
                });
            });

        action
    }

    fn table_row(
        &self,
        table_row: &mut TableRow,
        row: &Row,
        columns: &[TableColumn],
        history: &History,
        action: &mut Option<UiAction>,
    ) {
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

        for &column in columns {
            table_row.col(|ui| match column {
                TableColumn::Name => {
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
                }
                TableColumn::Pid => {
                    if !is_aggregate {
                        right(ui, m.pid.to_string());
                    }
                }
                TableColumn::ParentPid => {
                    if let (false, Some(ppid)) = (is_aggregate, m.parent_pid) {
                        right(ui, ppid.to_string());
                    }
                }
                TableColumn::Cpu => right(ui, format::cpu(m.cpu_percent)),
                TableColumn::CpuHistory => {
                    if let RowKind::Group(g) = row.kind {
                        if let Some(h) = history.group(&self.view.groups[g].key) {
                            let size = egui::vec2(ui.available_width(), ui.available_height() - 4.0);
                            graphs::sparkline(ui, history, h, size);
                        }
                    }
                }
                TableColumn::WorkingSet => right(ui, format::mem(m.working_set)),
                TableColumn::Private => right(ui, format::mem(m.private_bytes)),
                TableColumn::DiskRead => right(ui, format::rate(m.disk_read_per_sec)),
                TableColumn::DiskWrite => right(ui, format::rate(m.disk_write_per_sec)),
                TableColumn::Gpu => {
                    if let Some(g) = m.gpu_percent {
                        right(ui, format::cpu(g));
                    }
                }
                TableColumn::GpuMemory => {
                    // Dedicated; shared GPU memory is in the treemap tooltip.
                    if let Some(g) = m.gpu_dedicated {
                        right(ui, format::mem(g));
                    }
                }
                TableColumn::Network => {
                    if let Some(n) = m.net_per_sec {
                        right(ui, format::bits(n as f64 * 8.0));
                    }
                }
                TableColumn::Started => {
                    if m.start_time != 0 {
                        right(ui, format::elapsed(self.snapshot.unix_time.saturating_sub(m.start_time)));
                    }
                }
                TableColumn::Path => {
                    if let Some(exe) = m.exe {
                        ui.label(exe.display().to_string());
                    }
                }
            });
        }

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
        response.context_menu(|ui| {
            let (members, tree) = match &row.kind {
                RowKind::Group(g) => (self.view.groups[*g].members.as_slice(), None),
                RowKind::Process(i) => (std::slice::from_ref(i), Some(*i)),
                RowKind::Section(..) => return,
            };
            self.context_menu(ui, members, tree, action);
        });
    }

    /// The menu of a table row or treemap tile standing for `members` (all of
    /// one app). `tree`: a table row's process, which can be ended with its
    /// children in Tree mode.
    fn context_menu(&self, ui: &mut egui::Ui, members: &[usize], tree: Option<usize>, action: &mut Option<UiAction>) {
        let procs = &self.snapshot.processes;
        let Some(&first) = members.first() else {
            // Everything it was opened on has exited.
            ui.close_menu();
            return;
        };
        let exe = members.iter().find_map(|&i| procs[i].exe.as_deref());
        let targets: Vec<ProcTarget> = members.iter().map(|&i| ProcTarget::of(&procs[i])).collect();
        if ui.button("App details").on_hover_text("This app's last 5 minutes and its processes").clicked() {
            *action = Some(UiAction::Nav(Nav::AppDetails(view::group_key(&procs[first]))));
            ui.close_menu();
        }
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
        if let Some(i) = tree {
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

        // On if every process is in Efficiency mode.
        let efficient = members.iter().all(|&i| procs[i].efficiency);
        let label = format!("{} {}", if efficient { "✔" } else { "🍃" }, actions::efficiency_label());
        if ui.button(label).clicked() {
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

        // A single process can be shown on the Details / Services pages.
        if let [i] = members {
            let p = &procs[*i];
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
    /// The Processes pane: view controls and the table. `columns` is the
    /// shared column setting (the header menu edits it; the caller saves a
    /// change). `treemap_open` lights the Treemap toggle.
    pub fn table_ui(&mut self, ui: &mut egui::Ui, columns: &mut [ColumnSetting], history: &History, treemap_open: bool) {
        ui.add_space(2.0);
        self.view_controls(ui, treemap_open);
        ui.add_space(2.0);
        // Apply filter/mode edits this frame.
        self.rebuild_view();

        let scroll_to = std::mem::take(&mut self.scroll_to_selected)
            .then(|| self.selected_row_index())
            .flatten();
        if let Some(action) = self.process_table(ui, scroll_to, columns, history) {
            self.apply(action);
        }

        if self.keys {
            self.delete_key(ui.ctx());
        }
    }

    /// Delete ends the selection, unless a text field has focus.
    fn delete_key(&self, ctx: &egui::Context) {
        if ctx.memory(|m| m.focused().is_none()) && ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
            let targets = self.selected_targets();
            if !targets.is_empty() {
                self.run(Request::End(targets));
            }
        }
    }

    /// The Treemap pane.
    pub fn treemap_ui(&mut self, ui: &mut egui::Ui) {
        let snapshot = Arc::clone(&self.snapshot);
        let out = self.treemap.ui(ui, &snapshot.processes, self.selected.as_ref());
        // Not for a selection made elsewhere that has no tile here (filtered
        // out, or another app's processes are shown).
        if self.treemap_keys && self.treemap.shows_selection() {
            self.delete_key(ui.ctx());
        }

        if out.response.secondary_clicked() {
            self.treemap_menu = out.picked.clone();
        }
        let mut action = out.picked.map(UiAction::Reveal);
        if let Some(target) = &self.treemap_menu {
            out.response.context_menu(|ui| {
                let one;
                let members = match target {
                    RowId::Group(key) => self.treemap.group_members(key),
                    RowId::Proc(key) => {
                        one = snapshot.processes.iter().position(|p| ProcKey::of(p) == *key);
                        one.as_slice()
                    }
                };
                self.context_menu(ui, members, None, &mut action);
            });
        }
        if let Some(action) = action {
            self.apply(action);
        }
    }

    /// The App details pane: history graphs and the processes of the app
    /// picked in the table, the treemap or Top apps.
    pub fn details_ui(&mut self, ui: &mut egui::Ui, history: &History) {
        profile_scope!("app details");
        let Some(key) = self.detail.clone() else {
            ui.add_space(8.0);
            ui.weak("Click an app in the Processes table or the treemap to see its last 5 minutes and its processes.");
            return;
        };
        let procs = &self.snapshot.processes;
        let seq = self.snapshot.seq;
        let cached = self.detail_members.as_ref().is_some_and(|(s, k, _)| *s == seq && *k == key);
        if !cached {
            let mut members: Vec<usize> = (0..procs.len())
                .filter(|&i| procs[i].pid != 0 && view::group_key(&procs[i]) == key)
                .collect();
            members.sort_by(|&a, &b| {
                procs[b]
                    .cpu_percent
                    .total_cmp(&procs[a].cpu_percent)
                    .then(procs[a].pid.cmp(&procs[b].pid))
            });
            self.detail_members = Some((seq, key.clone(), members));
        }
        let members = match &self.detail_members {
            Some((_, _, m)) => m.clone(),
            None => Vec::new(),
        };
        let group_history = history.group(&key);
        // Neither running nor remembered any more.
        if members.is_empty() && group_history.is_none() && seq > 0 {
            self.detail = None;
            return;
        }
        let mut action = None;

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let name = members
                .first()
                .map(|&i| procs[i].display_name())
                .or(group_history.map(|g| &*g.name))
                .unwrap_or(&key);
            ui.heading(name);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✖").on_hover_text("Clear").clicked() {
                    self.detail = None;
                }
            });
        });
        match members.first().and_then(|&i| procs[i].exe.as_ref()) {
            Some(exe) => {
                ui.add(egui::Label::new(egui::RichText::new(exe.display().to_string()).weak()).truncate());
            }
            None if members.is_empty() => {
                ui.colored_label(ui.visuals().warn_fg_color, "Not running");
            }
            None => {}
        }
        ui.separator();

        match group_history {
            Some(g) => graphs::group_plots(ui, history, g),
            None => {
                ui.weak("No history yet");
            }
        }

        ui.add_space(6.0);
        let noun = if members.len() == 1 { "process" } else { "processes" };
        ui.strong(format!("{} {noun}", members.len()));
        egui::Grid::new("detail_procs")
            .num_columns(4)
            .striped(true)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                for label in ["Name", "PID", "CPU %", "Memory"] {
                    ui.strong(label);
                }
                ui.end_row();
                for &i in &members {
                    let p = &procs[i];
                    let id = RowId::Proc(ProcKey::of(p));
                    let selected = self.selected.as_ref() == Some(&id);
                    if ui.selectable_label(selected, &p.name).clicked() {
                        action = Some(UiAction::Reveal(id));
                    }
                    ui.label(p.pid.to_string());
                    ui.label(format::cpu(p.cpu_percent));
                    ui.label(format::mem(p.working_set));
                    ui.end_row();
                }
            });
        if let Some(action) = action {
            self.apply(action);
        }
    }

    /// Whether the visible columns or the treemap need per-process GPU data.
    pub fn wants_gpu(&self, columns: &[ColumnSetting], table_visible: bool, treemap_visible: bool) -> bool {
        (table_visible
            && (settings::is_visible(columns, TableColumn::Gpu) || settings::is_visible(columns, TableColumn::GpuMemory)))
            || (treemap_visible && self.treemap.uses_gpu())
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


/// Width rules of a table column; the last one takes the remaining width.
fn column_spec(column: TableColumn, last: bool) -> Column {
    let (initial, min) = match column {
        TableColumn::Name => (260.0, 80.0),
        TableColumn::Pid | TableColumn::ParentPid | TableColumn::Cpu | TableColumn::Gpu => (60.0, 40.0),
        TableColumn::CpuHistory => (SPARKLINE_WIDTH, 40.0),
        TableColumn::Network => (110.0, 50.0),
        TableColumn::Path => (300.0, 80.0),
        _ => (90.0, 50.0),
    };
    let spec = if last { Column::remainder() } else { Column::initial(initial) };
    spec.at_least(min).clip(true)
}

/// Right-aligned text filling the cell. Painted directly: a right-to-left
/// child layout would add a `Ui` (and its allocations) to every cell of every
/// visible row, every frame.
fn right(ui: &mut egui::Ui, text: String) {
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    let rect = egui::Align2::RIGHT_CENTER.align_size_within_rect(galley.size(), ui.max_rect());
    let response = ui.allocate_rect(rect, egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, ui.is_enabled(), galley.text()));
    ui.painter().galley(rect.min, galley, ui.visuals().text_color());
}
