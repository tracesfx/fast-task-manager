//! The Startup apps page: what Windows starts at sign-in, with publisher,
//! status and where each entry comes from; enable/disable, open file
//! location, search online, Properties.
//!
//! The list is loaded on a background thread when the page opens and after
//! each change; nothing is polled.

use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use crate::actions::{self, Request};
use crate::startup::{self, Scope, StartupEntry};
use crate::toasts::Notifier;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Name,
    Publisher,
    Status,
    Location,
}

type Loaded = (Vec<StartupEntry>, Option<std::time::Duration>);

pub struct StartupPage {
    notifier: Notifier,
    elevated: bool,
    entries: Vec<StartupEntry>,
    bios_time: Option<std::time::Duration>,
    loading: Option<Receiver<Loaded>>,
    loaded: bool,
    sort: SortBy,
    descending: bool,
    /// Selected entry, by (location, name).
    selected: Option<(&'static str, String)>,
}

impl StartupPage {
    pub fn new(notifier: Notifier, elevated: bool) -> Self {
        Self {
            notifier,
            elevated,
            entries: Vec::new(),
            bios_time: None,
            loading: None,
            loaded: false,
            sort: SortBy::Name,
            descending: false,
            selected: None,
        }
    }

    pub fn on_show(&mut self) {
        if !self.loaded {
            self.reload();
        }
    }

    /// Frees the list; it is cheap to load again.
    pub fn on_hide(&mut self) {
        if self.loading.is_none() {
            self.entries = Vec::new();
            self.loaded = false;
        }
    }

    fn reload(&mut self) {
        let (tx, rx) = mpsc::channel();
        let ctx = self.notifier.ctx().clone();
        thread::Builder::new()
            .name("startup-list".into())
            .spawn(move || {
                let _ = tx.send((startup::list(), startup::last_bios_time()));
                ctx.request_repaint();
            })
            .expect("failed to spawn thread");
        self.loading = Some(rx);
    }

    fn toggle(&mut self, e: StartupEntry) {
        let notifier = self.notifier.clone();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("startup-toggle".into())
            .spawn(move || {
                match startup::set_enabled(&e, !e.enabled) {
                    Ok(()) => notifier.info(format!("{} {}", if e.enabled { "Disabled" } else { "Enabled" }, e.name)),
                    Err(msg) => notifier.error(msg),
                }
                let _ = tx.send((startup::list(), startup::last_bios_time()));
                notifier.ctx().request_repaint();
            })
            .expect("failed to spawn thread");
        self.loading = Some(rx);
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.loading {
            if let Ok((entries, bios)) = rx.try_recv() {
                self.entries = entries;
                self.bios_time = bios;
                self.loading = None;
                self.loaded = true;
            }
        }
        egui::TopBottomPanel::top("startup_controls").show_inside(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                match self.bios_time {
                    Some(t) => ui.label(format!("Last BIOS time: {:.1} seconds", t.as_secs_f32())),
                    None => ui.weak("Last BIOS time: not recorded"),
                };
                ui.separator();
                if ui.button("Refresh").clicked() && self.loading.is_none() {
                    self.reload();
                }
                if self.loading.is_some() {
                    ui.spinner();
                }
                if !self.elevated {
                    ui.separator();
                    ui.weak("Entries for all users can only be changed as administrator.");
                }
            });
            ui.add_space(4.0);
        });
        let mut toggle = None;
        egui::CentralPanel::default().show_inside(ui, |ui| toggle = self.table(ui));
        if let Some(e) = toggle {
            self.toggle(e);
        }
    }

    fn order(&self) -> Vec<usize> {
        let mut rows: Vec<usize> = (0..self.entries.len()).collect();
        rows.sort_by(|&a, &b| {
            let (x, y) = (&self.entries[a], &self.entries[b]);
            let lower = |s: &Option<String>| s.as_deref().unwrap_or("").to_lowercase();
            let ord = match self.sort {
                SortBy::Name => x.name.to_lowercase().cmp(&y.name.to_lowercase()),
                SortBy::Publisher => lower(&x.publisher).cmp(&lower(&y.publisher)),
                SortBy::Status => y.enabled.cmp(&x.enabled),
                SortBy::Location => x.location.cmp(y.location),
            };
            let ord = if self.descending { ord.reverse() } else { ord };
            ord.then_with(|| x.name.to_lowercase().cmp(&y.name.to_lowercase()))
        });
        rows
    }

    fn table(&mut self, ui: &mut egui::Ui) -> Option<StartupEntry> {
        if self.entries.is_empty() {
            ui.weak(if self.loading.is_some() { "Loading…" } else { "No startup apps found." });
            return None;
        }
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let rows = self.order();
        let mut toggle = None;
        let mut sort_click = None;
        let mut select = None;
        let mut request = None;
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(240.0).at_least(80.0).clip(true))
            .column(Column::initial(180.0).at_least(60.0).clip(true))
            .column(Column::initial(80.0).at_least(60.0))
            .column(Column::initial(110.0).at_least(60.0))
            .column(Column::initial(200.0).at_least(80.0).clip(true))
            .column(Column::remainder().at_least(80.0).clip(true))
            .header(row_height + 2.0, |mut h| {
                for (label, by) in [
                    ("Name", Some(SortBy::Name)),
                    ("Publisher", Some(SortBy::Publisher)),
                    ("Status", Some(SortBy::Status)),
                    ("Startup impact", None),
                    ("Location", Some(SortBy::Location)),
                    ("Command", None),
                ] {
                    h.col(|ui| {
                        let arrow = match (by == Some(self.sort), self.descending) {
                            (true, true) => " ⏷",
                            (true, false) => " ⏶",
                            _ => "",
                        };
                        let b = ui.add(egui::Button::new(egui::RichText::new(format!("{label}{arrow}")).strong()).frame(false));
                        if let (true, Some(by)) = (b.clicked(), by) {
                            sort_click = Some(by);
                        }
                        if label == "Startup impact" {
                            b.on_hover_text("Task Manager measures this from boot diagnostics that aren't available to other programs.");
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, rows.len(), |mut row| {
                    let e = &self.entries[rows[row.index()]];
                    let key = (e.location, e.name.clone());
                    row.set_selected(self.selected.as_ref() == Some(&key));
                    row.col(|ui| {
                        ui.label(&e.name);
                    });
                    row.col(|ui| {
                        ui.label(e.publisher.as_deref().unwrap_or(""));
                    });
                    row.col(|ui| {
                        if e.enabled {
                            ui.label("Enabled");
                        } else {
                            ui.weak("Disabled");
                        }
                    });
                    row.col(|ui| {
                        ui.weak("Not measured");
                    });
                    row.col(|ui| {
                        ui.label(e.location);
                    });
                    row.col(|ui| {
                        ui.label(&e.command).on_hover_text(&e.command);
                    });
                    let resp = row.response();
                    if resp.clicked() || resp.secondary_clicked() {
                        select = Some(key);
                    }
                    resp.context_menu(|ui| {
                        let can_change = e.scope == Scope::User || self.elevated;
                        let label = if e.enabled { "Disable" } else { "Enable" };
                        let b = ui.add_enabled(can_change, egui::Button::new(label));
                        let b = if can_change { b } else { b.on_disabled_hover_text("Needs administrator rights (File → Restart as administrator)") };
                        if b.clicked() {
                            toggle = Some(e.clone());
                            ui.close_menu();
                        }
                        ui.separator();
                        if let Some(exe) = e.exe.as_ref().filter(|p| p.is_absolute()) {
                            if ui.button("Open file location").clicked() {
                                request = Some(Request::OpenLocation(exe.clone()));
                                ui.close_menu();
                            }
                        }
                        if ui.button("Search online").clicked() {
                            request = Some(Request::SearchOnline(e.name.clone()));
                            ui.close_menu();
                        }
                        if let Some(exe) = e.exe.as_ref().filter(|p| p.is_absolute()) {
                            if ui.button("Properties").clicked() {
                                request = Some(Request::Properties(exe.clone()));
                                ui.close_menu();
                            }
                        }
                    });
                });
            });
        if let Some(by) = sort_click {
            if self.sort == by {
                self.descending = !self.descending;
            } else {
                self.sort = by;
                self.descending = false;
            }
        }
        if select.is_some() {
            self.selected = select;
        }
        if let Some(r) = request {
            let notifier = self.notifier.clone();
            actions::spawn(r, move |o| {
                if let Some(o) = o {
                    notifier.notify(o);
                }
            });
        }
        toggle
    }
}
