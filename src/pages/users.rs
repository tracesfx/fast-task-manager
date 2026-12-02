//! The Users page: each signed-in session with its CPU, memory, disk and
//! network use summed from the snapshot (by session ID); expand a user to
//! see their processes. Disconnect, sign off (confirmed) and send message.
//!
//! The session list comes from the sampler while this page is visible; the
//! rows are rebuilt only when a new snapshot arrives or a user is expanded.

use std::collections::HashSet;
use std::sync::Arc;
use std::thread;

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use crate::actions::{ProcTarget, Request};
use crate::format;
use crate::model::Snapshot;
use crate::pages::{run_action, Nav};
use crate::sampler::Refresher;
use crate::toasts::Notifier;
use crate::users::{self, UserSession};

#[derive(Clone, Copy, Debug, Default)]
struct Totals {
    cpu: f32,
    memory: u64,
    disk: u64,
    /// `None` while the network trace isn't running.
    net: Option<u64>,
    processes: u32,
}

#[derive(Clone, Copy)]
enum Row {
    /// Index into the snapshot's sessions, with its totals.
    Session(usize, Totals),
    /// Index into the snapshot's processes.
    Process(usize),
}

enum Dialog {
    SignOff(UserSession),
    Message { session: UserSession, title: String, text: String },
}

pub struct UsersPage {
    notifier: Notifier,
    refresher: Refresher,
    snapshot: Arc<Snapshot>,
    rows: Vec<Row>,
    built_seq: u64,
    dirty: bool,
    expanded: HashSet<u32>,
    dialog: Option<Dialog>,
    pub nav: Option<Nav>,
}

impl UsersPage {
    pub fn new(notifier: Notifier, refresher: Refresher) -> Self {
        Self {
            notifier,
            refresher,
            snapshot: Arc::default(),
            rows: Vec::new(),
            built_seq: u64::MAX,
            dirty: true,
            expanded: HashSet::new(),
            dialog: None,
            nav: None,
        }
    }

    fn rebuild(&mut self) {
        let snap = &self.snapshot;
        let mut rows = Vec::new();
        for (si, s) in snap.sessions.iter().enumerate() {
            let mut t = Totals::default();
            let mut members: Vec<usize> = Vec::new();
            for (i, p) in snap.processes.iter().enumerate().filter(|(_, p)| p.counters.session_id == s.id && p.pid != 0) {
                t.cpu += p.cpu_percent;
                t.memory += p.counters.private_working_set;
                t.disk += p.disk_read_per_sec + p.disk_write_per_sec;
                if let Some(n) = p.net {
                    *t.net.get_or_insert(0) += n.total_per_sec();
                }
                t.processes += 1;
                members.push(i);
            }
            t.cpu = t.cpu.min(100.0);
            rows.push(Row::Session(si, t));
            if self.expanded.contains(&s.id) {
                let procs = &snap.processes;
                members.sort_by(|&a, &b| {
                    format::cpu_key(procs[b].cpu_percent)
                        .cmp(&format::cpu_key(procs[a].cpu_percent))
                        .then(procs[a].name.to_lowercase().cmp(&procs[b].name.to_lowercase()))
                        .then(procs[a].pid.cmp(&procs[b].pid))
                });
                rows.extend(members.into_iter().map(Row::Process));
            }
        }
        self.rows = rows;
        self.built_seq = snap.seq;
        self.dirty = false;
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, snapshot: &Arc<Snapshot>) {
        let ctx = &ui.ctx().clone();
        self.snapshot = Arc::clone(snapshot);
        if self.dirty || self.built_seq != self.snapshot.seq {
            self.rebuild();
        }
        let mut request = None;
        egui::CentralPanel::default().show_inside(ui, |ui| {
            if self.snapshot.sessions.is_empty() {
                ui.weak("Loading sessions…");
                return;
            }
            request = self.table(ui);
        });
        if let Some(r) = request {
            run_action(r, &self.notifier, &self.refresher);
        }
        self.dialogs(ctx);
    }

    fn table(&mut self, ui: &mut egui::Ui) -> Option<Request> {
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let snapshot = Arc::clone(&self.snapshot);
        let mut toggle = None;
        let mut request = None;
        let mut disconnect = None;
        let mut dialog = None;
        let mut nav = None;
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(300.0).at_least(120.0).clip(true))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::initial(70.0).at_least(40.0))
            .column(Column::initial(100.0).at_least(60.0))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::remainder().at_least(80.0))
            .header(row_height + 2.0, |mut h| {
                for label in ["User", "Status", "CPU %", "Memory", "Disk", "Network"] {
                    h.col(|ui| {
                        ui.strong(label);
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.rows.len(), |mut row| {
                    match self.rows[row.index()] {
                        Row::Session(si, t) => {
                            let s = &snapshot.sessions[si];
                            let open = self.expanded.contains(&s.id);
                            row.col(|ui| {
                                if ui.add(egui::Button::new(if open { "⏷" } else { "⏵" }).frame(false)).clicked() {
                                    toggle = Some(s.id);
                                }
                                ui.strong(format!("{} ({})", s.user, t.processes));
                            });
                            row.col(|ui| {
                                ui.label(s.state.label());
                            });
                            row.col(|ui| right(ui, format::cpu(t.cpu)));
                            row.col(|ui| right(ui, format::mem(t.memory)));
                            row.col(|ui| right(ui, format::rate(t.disk)));
                            row.col(|ui| {
                                if let Some(n) = t.net {
                                    right(ui, format::bits(n as f64 * 8.0));
                                }
                            });
                            let resp = row.response();
                            if resp.double_clicked() {
                                toggle = Some(s.id);
                            }
                            resp.context_menu(|ui| {
                                if ui.button(if open { "Collapse" } else { "Expand" }).clicked() {
                                    toggle = Some(s.id);
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.add_enabled(s.state == users::SessionState::Active, egui::Button::new("Disconnect")).clicked() {
                                    disconnect = Some(s.clone());
                                    ui.close_menu();
                                }
                                if ui.button("Sign off…").clicked() {
                                    dialog = Some(Dialog::SignOff(s.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Send message…").clicked() {
                                    dialog = Some(Dialog::Message { session: s.clone(), title: String::new(), text: String::new() });
                                    ui.close_menu();
                                }
                            });
                        }
                        Row::Process(i) => {
                            let p = &snapshot.processes[i];
                            row.col(|ui| {
                                ui.add_space(36.0);
                                ui.label(p.display_name());
                            });
                            row.col(|ui| {
                                if p.counters.suspended {
                                    ui.weak("Suspended");
                                } else if p.efficiency {
                                    ui.weak("Efficiency mode");
                                }
                            });
                            row.col(|ui| right(ui, format::cpu(p.cpu_percent)));
                            row.col(|ui| right(ui, format::mem(p.counters.private_working_set)));
                            row.col(|ui| right(ui, format::rate(p.disk_read_per_sec + p.disk_write_per_sec)));
                            row.col(|ui| {
                                if let Some(n) = p.net {
                                    right(ui, format::bits(n.total_per_sec() as f64 * 8.0));
                                }
                            });
                            row.response().context_menu(|ui| {
                                if ui.button("End task").clicked() {
                                    request = Some(Request::End(vec![ProcTarget::of(p)]));
                                    ui.close_menu();
                                }
                                if ui.button("Go to details").clicked() {
                                    nav = Some(Nav::Details(p.pid));
                                    ui.close_menu();
                                }
                            });
                        }
                    }
                });
            });
        if let Some(s) = disconnect {
            self.session_action(s, true);
        }
        if dialog.is_some() {
            self.dialog = dialog;
        }
        if nav.is_some() {
            self.nav = nav;
        }
        if let Some(id) = toggle {
            if !self.expanded.remove(&id) {
                self.expanded.insert(id);
            }
            self.dirty = true;
        }
        request
    }

    /// Disconnects (`disconnect`) or signs off a session on a thread.
    fn session_action(&self, s: UserSession, disconnect: bool) {
        let notifier = self.notifier.clone();
        let refresher = self.refresher.clone();
        thread::Builder::new()
            .name("session-action".into())
            .spawn(move || {
                let result = if disconnect { users::disconnect(s.id) } else { users::sign_off(s.id) };
                match result {
                    Ok(()) => notifier.info(format!("{} {}", if disconnect { "Disconnected" } else { "Signed off" }, s.user)),
                    Err(e) => notifier.error(e),
                }
                refresher.refresh_now();
            })
            .expect("failed to spawn thread");
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.dialog else { return };
        let mut close = false;
        let mut confirmed = None;
        let modal = egui::Modal::new(egui::Id::new("users_dialog")).show(ctx, |ui| {
            ui.set_width(420.0);
            match dialog {
                Dialog::SignOff(s) => {
                    ui.heading("Sign off");
                    ui.label(format!("Sign off {}? Unsaved work in their apps may be lost.", s.user));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Sign off user").clicked() {
                            confirmed = Some(s.clone());
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                }
                Dialog::Message { session, title, text } => {
                    ui.heading(format!("Send message to {}", session.user));
                    ui.add(egui::TextEdit::singleline(title).hint_text("Title").desired_width(f32::INFINITY));
                    ui.add(egui::TextEdit::multiline(text).hint_text("Message").desired_rows(4).desired_width(f32::INFINITY));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!text.trim().is_empty(), egui::Button::new("Send")).clicked() {
                            let (id, title, text) = (session.id, title.clone(), text.clone());
                            let notifier = self.notifier.clone();
                            thread::spawn(move || {
                                if let Err(e) = users::send_message(id, &title, &text) {
                                    notifier.error(e);
                                }
                            });
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                }
            }
        });
        if let Some(s) = confirmed {
            self.session_action(s, false);
            self.dialog = None;
        } else if close || modal.should_close() {
            self.dialog = None;
        }
    }
}

fn right(ui: &mut egui::Ui, text: String) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.label(text);
    });
}
