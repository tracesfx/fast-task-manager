//! The Details page: every process in a flat table with selectable columns
//! (right-click a header, or the Columns menu), sorting on any column, a
//! filter, and the full set of process actions.
//!
//! Rows are rebuilt only when a new snapshot arrives or a setting changes.
//! Selection is by `ProcKey`, never by row index. Ties in the sort keep the
//! previous build's order, so equal-looking rows don't swap places.

use std::collections::HashMap;
use std::sync::Arc;

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use crate::actions::{self, Priority, ProcTarget, Request};
use crate::columns::{self, Col, Source};
use crate::model::{NetTrace, ProcessInfo, Snapshot};
use crate::pages::{run_action, Nav};
use crate::sampler::Refresher;
use crate::toasts::Notifier;
use crate::view::ProcKey;

struct AffinityDialog {
    targets: Vec<ProcTarget>,
    name: String,
    mask: usize,
    system: usize,
}

pub struct DetailsPage {
    notifier: Notifier,
    refresher: Refresher,
    snapshot: Arc<Snapshot>,
    pub columns: Vec<Col>,
    /// Set when the column choice changed, so the shell can save it.
    pub columns_changed: bool,
    sort: Col,
    descending: bool,
    filter: String,
    /// Indices into the snapshot's processes, in display order.
    rows: Vec<usize>,
    built_seq: u64,
    dirty: bool,
    ranks: HashMap<ProcKey, u32>,
    selected: Option<ProcKey>,
    scroll_to_selected: bool,
    affinity: Option<AffinityDialog>,
    pub nav: Option<Nav>,
    /// Set by the shell: this pane gets the keyboard (Delete).
    pub keys: bool,
    elevated: bool,
}

impl DetailsPage {
    pub fn new(notifier: Notifier, refresher: Refresher, columns: Vec<Col>, elevated: bool) -> Self {
        Self {
            notifier,
            refresher,
            snapshot: Arc::default(),
            columns,
            columns_changed: false,
            sort: Col::Name,
            descending: false,
            filter: String::new(),
            rows: Vec::new(),
            built_seq: u64::MAX,
            dirty: true,
            ranks: HashMap::new(),
            selected: None,
            scroll_to_selected: false,
            affinity: None,
            nav: None,
            keys: true,
            elevated,
        }
    }

    /// Whether a visible column needs data from `source`.
    pub fn wants(&self, source: Source) -> bool {
        self.columns.iter().any(|&c| columns::def(c).source == source)
    }

    /// Selects the (newest) process with `pid` and scrolls to it.
    pub fn reveal(&mut self, pid: u32, snapshot: &Snapshot) {
        let p = snapshot.processes.iter().filter(|p| p.pid == pid).max_by_key(|p| p.start_time);
        self.selected = p.map(ProcKey::of).or(Some(ProcKey { pid, start_time: 0 }));
        self.filter.clear();
        self.dirty = true;
        self.scroll_to_selected = true;
    }

    fn rebuild(&mut self) {
        let procs = &self.snapshot.processes;
        let now = self.snapshot.unix_time;
        let filter = self.filter.trim().to_lowercase();
        let pid_filter: Option<u32> = filter.parse().ok();
        let mut rows: Vec<usize> = (0..procs.len())
            .filter(|&i| {
                let p = &procs[i];
                filter.is_empty()
                    || pid_filter == Some(p.pid)
                    || p.name.to_lowercase().contains(&filter)
                    || p.exe.as_ref().is_some_and(|e| e.to_string_lossy().to_lowercase().contains(&filter))
            })
            .collect();
        let keys: Vec<columns::Key> = rows.iter().map(|&i| columns::key(self.sort, &procs[i], now)).collect();
        let rank = |i: usize| self.ranks.get(&ProcKey::of(&procs[i])).copied().unwrap_or(u32::MAX);
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|&a, &b| {
            let ord = keys[a].cmp(&keys[b]);
            let ord = if self.descending { ord.reverse() } else { ord };
            ord.then_with(|| rank(rows[a]).cmp(&rank(rows[b])))
                .then(procs[rows[a]].pid.cmp(&procs[rows[b]].pid))
        });
        rows = order.into_iter().map(|k| rows[k]).collect();
        self.ranks = rows.iter().enumerate().map(|(r, &i)| (ProcKey::of(&procs[i]), r as u32)).collect();
        // A placeholder from `reveal` (start time unknown) resolves to the real key.
        if let Some(sel) = self.selected.filter(|s| s.start_time == 0) {
            self.selected = procs.iter().filter(|p| p.pid == sel.pid).max_by_key(|p| p.start_time).map(ProcKey::of);
        }
        self.rows = rows;
        self.built_seq = self.snapshot.seq;
        self.dirty = false;
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, snapshot: &Arc<Snapshot>) {
        let ctx = &ui.ctx().clone();
        self.snapshot = Arc::clone(snapshot);
        egui::TopBottomPanel::top("details_controls").show_inside(ui, |ui| {
            ui.add_space(4.0);
            self.controls(ui);
            ui.add_space(4.0);
        });
        if self.dirty || self.built_seq != self.snapshot.seq {
            self.rebuild();
        }
        let mut request = None;
        egui::CentralPanel::default().show_inside(ui, |ui| request = self.table(ui));
        if let Some(r) = request {
            self.run(r);
        }

        if self.keys && ctx.memory(|m| m.focused().is_none()) && ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
            if let Some(p) = self.selected_process() {
                let t = ProcTarget::of(p);
                self.run(Request::End(vec![t]));
            }
        }
        self.affinity_dialog(ctx);
    }

    fn run(&self, request: Request) {
        run_action(request, &self.notifier, &self.refresher);
    }

    fn selected_process(&self) -> Option<&ProcessInfo> {
        let sel = self.selected?;
        self.snapshot.processes.iter().find(|p| ProcKey::of(p) == sel)
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .hint_text("Filter by name, path or PID")
                    .desired_width(300.0),
            );
            if edit.changed() {
                self.dirty = true;
            }
            if !self.filter.is_empty() && ui.small_button("✖").clicked() {
                self.filter.clear();
                self.dirty = true;
            }
            ui.separator();
            ui.menu_button("Columns", |ui| self.column_menu(ui));
            ui.separator();
            ui.weak(format!("{} processes", self.snapshot.processes.len()));
        });
    }

    fn column_menu(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
            for d in columns::ALL {
                let mut on = self.columns.contains(&d.col);
                let enabled = d.col != Col::Name;
                if ui.add_enabled(enabled, egui::Checkbox::new(&mut on, d.label)).changed() {
                    if on {
                        // Keep the registry's order for a predictable layout.
                        self.columns.push(d.col);
                        let pos = |c: &Col| columns::ALL.iter().position(|x| x.col == *c);
                        self.columns.sort_by_key(pos);
                    } else {
                        self.columns.retain(|&c| c != d.col);
                        if self.sort == d.col {
                            self.sort = Col::Name;
                            self.descending = false;
                        }
                    }
                    self.columns_changed = true;
                    self.dirty = true;
                }
            }
        });
        ui.separator();
        if ui.button("Reset to default").clicked() {
            self.columns = columns::DEFAULT.to_vec();
            self.columns_changed = true;
            self.dirty = true;
            ui.close_menu();
        }
    }

    fn table(&mut self, ui: &mut egui::Ui) -> Option<Request> {
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let scroll_to = std::mem::take(&mut self.scroll_to_selected)
            .then(|| {
                let sel = self.selected?;
                self.rows.iter().position(|&i| ProcKey::of(&self.snapshot.processes[i]) == sel)
            })
            .flatten();
        let mut request = None;
        let mut sort_click = None;
        let mut select = None;
        let snapshot = Arc::clone(&self.snapshot);
        let procs = &snapshot.processes;
        let now = snapshot.unix_time;
        let cols = self.columns.clone();

        let mut builder = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
        if let Some(r) = scroll_to {
            builder = builder.scroll_to_row(r, Some(egui::Align::Center));
        }
        for (k, &c) in cols.iter().enumerate() {
            let d = columns::def(c);
            builder = if k + 1 == cols.len() {
                builder.column(Column::remainder().at_least(d.width.min(120.0)).clip(true))
            } else {
                builder.column(Column::initial(d.width).at_least(36.0).clip(true))
            };
        }
        builder
            .header(row_height + 2.0, |mut header| {
                for &c in &cols {
                    let d = columns::def(c);
                    header.col(|ui| {
                        let arrow = match (self.sort == c, self.descending) {
                            (true, true) => " ⏷",
                            (true, false) => " ⏶",
                            _ => "",
                        };
                        let b = ui.add(egui::Button::new(egui::RichText::new(format!("{}{arrow}", d.label)).strong()).frame(false));
                        if b.clicked() {
                            sort_click = Some(c);
                        }
                        if d.source == Source::Net {
                            if !self.elevated {
                                if ui
                                    .small_button("Admin required")
                                    .on_hover_text("Per-process network traffic needs administrator rights. Click to restart as administrator.")
                                    .clicked()
                                {
                                    crate::app::relaunch_elevated(&self.notifier, crate::layout::Pane::Details);
                                }
                            } else if let NetTrace::Failed(code) = self.snapshot.net_trace {
                                ui.label("⚠").on_hover_text(format!("The network trace could not start (error {code})."));
                            }
                        }
                        b.context_menu(|ui| self.column_menu(ui));
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.rows.len(), |mut row| {
                    let p = &procs[self.rows[row.index()]];
                    let key = ProcKey::of(p);
                    row.set_selected(self.selected == Some(key));
                    for &c in &cols {
                        let d = columns::def(c);
                        row.col(|ui| {
                            let t = columns::text(c, p, now);
                            if d.numeric {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(t);
                                });
                            } else {
                                ui.label(t);
                            }
                        });
                    }
                    let resp = row.response();
                    if resp.clicked() || resp.secondary_clicked() {
                        select = Some(key);
                    }
                    resp.context_menu(|ui| {
                        if let Some(r) = self.process_menu(ui, p) {
                            request = Some(r);
                        }
                    });
                });
            });
        if let Some(c) = sort_click {
            if self.sort == c {
                self.descending = !self.descending;
            } else {
                self.sort = c;
                self.descending = columns::def(c).numeric;
            }
            self.dirty = true;
        }
        if select.is_some() {
            self.selected = select;
        }
        request
    }

    fn process_menu(&mut self, ui: &mut egui::Ui, p: &ProcessInfo) -> Option<Request> {
        let target = ProcTarget::of(p);
        let mut request = None;
        let mut pick = |ui: &mut egui::Ui, r: Request| {
            request = Some(r);
            ui.close_menu();
        };
        ui.label(egui::RichText::new(format!("{} ({})", p.name, p.pid)).strong());
        ui.separator();
        if ui.button("End task").clicked() {
            pick(ui, Request::End(vec![target.clone()]));
        }
        let tree = self.subtree(p);
        if tree.len() > 1 && ui.button(format!("End process tree ({} processes)", tree.len())).clicked() {
            pick(ui, Request::End(tree));
        }
        ui.separator();
        if p.counters.suspended {
            if ui.button("Resume process").clicked() {
                pick(ui, Request::Resume(vec![target.clone()]));
            }
        } else if ui.button("Suspend process").clicked() {
            pick(ui, Request::Suspend(vec![target.clone()]));
        }
        if ui.button(format!("{} {}", if p.efficiency { "✔" } else { "🍃" }, actions::efficiency_label())).clicked() {
            pick(ui, Request::Efficiency(vec![target.clone()], !p.efficiency));
        }
        ui.menu_button("Set priority", |ui| {
            for priority in Priority::ALL {
                if ui.button(priority.label()).clicked() {
                    pick(ui, Request::SetPriority(vec![target.clone()], priority));
                }
            }
        });
        if ui.button("Set affinity…").clicked() {
            match actions::affinity(&target) {
                Some((mask, system)) => {
                    self.affinity = Some(AffinityDialog { targets: vec![target.clone()], name: p.name.clone(), mask, system });
                }
                None => self.notifier.error(format!("Can't read the affinity of {} (access denied?)", p.name)),
            }
            ui.close_menu();
        }
        if ui.button("Create dump file").clicked() {
            pick(ui, Request::Dump(target.clone()));
        }
        ui.separator();
        if let Some(exe) = &p.exe {
            if ui.button("Open file location").clicked() {
                pick(ui, Request::OpenLocation(exe.clone()));
            }
        }
        if ui.button("Search online").clicked() {
            pick(ui, Request::SearchOnline(p.name.clone()));
        }
        if let Some(exe) = &p.exe {
            if ui.button("Properties").clicked() {
                pick(ui, Request::Properties(exe.clone()));
            }
        }
        if !p.services.is_empty() && ui.button("Go to service(s)").clicked() {
            self.nav = Some(Nav::Services(p.pid));
            ui.close_menu();
        }
        request
    }

    /// `p` and everything started under it (parents must not be newer than
    /// their children, which rules out reused PIDs).
    fn subtree(&self, p: &ProcessInfo) -> Vec<ProcTarget> {
        let procs = &self.snapshot.processes;
        let mut out = vec![ProcTarget::of(p)];
        let mut stack = vec![(p.pid, p.start_time)];
        let mut seen = std::collections::HashSet::from([p.pid]);
        while let Some((pid, start)) = stack.pop() {
            for c in procs.iter().filter(|c| c.parent_pid == Some(pid) && c.start_time >= start) {
                if seen.insert(c.pid) {
                    out.push(ProcTarget::of(c));
                    stack.push((c.pid, c.start_time));
                }
            }
        }
        out
    }

    fn affinity_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.affinity else { return };
        let mut apply = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("affinity")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Processor affinity");
            ui.label(format!("Which processors may {} run on?", d.name));
            ui.add_space(6.0);
            let cpus: Vec<usize> = (0..usize::BITS as usize).filter(|b| d.system & (1 << b) != 0).collect();
            let mut all = d.mask & d.system == d.system;
            if ui.checkbox(&mut all, "<All processors>").changed() {
                d.mask = if all { d.system } else { 0 };
            }
            egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                egui::Grid::new("cpus").num_columns(4).show(ui, |ui| {
                    for (k, &b) in cpus.iter().enumerate() {
                        let mut on = d.mask & (1 << b) != 0;
                        if ui.checkbox(&mut on, format!("CPU {b}")).changed() {
                            d.mask ^= 1 << b;
                        }
                        if (k + 1) % 4 == 0 {
                            ui.end_row();
                        }
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(d.mask != 0, egui::Button::new("OK")).clicked() {
                    apply = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
            if d.mask == 0 {
                ui.weak("Pick at least one processor.");
            }
        });
        if apply {
            let d = self.affinity.take().expect("checked above");
            self.run(Request::SetAffinity(d.targets, d.mask));
        } else if cancel || modal.should_close() {
            self.affinity = None;
        }
    }
}
