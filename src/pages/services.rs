//! The Services page: every Windows service with its PID, description,
//! status and group; start, stop and restart; jump to the process.
//!
//! The list itself comes with each snapshot (the sampler re-lists services
//! every sample while this page is visible). Descriptions and groups need a
//! query per service, so they are loaded once, on a background thread, the
//! first time the page opens.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use crate::actions::{self, Request};
use crate::model::Snapshot;
use crate::pages::Nav;
use crate::sampler::Refresher;
use crate::services::{self, ServiceDetails, ServiceEntry, State};
use crate::shell;
use crate::toasts::Notifier;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Name,
    Pid,
    Description,
    Status,
    Group,
}

#[derive(Clone, Copy)]
enum Control {
    Start,
    Stop,
    Restart,
}

pub struct ServicesPage {
    notifier: Notifier,
    refresher: Refresher,
    details: HashMap<String, ServiceDetails>,
    details_rx: Option<Receiver<HashMap<String, ServiceDetails>>>,
    filter: String,
    /// Show only the services of this PID (from "Go to service(s)").
    pid_filter: Option<u32>,
    sort: SortBy,
    descending: bool,
    selected: Option<String>,
    scroll_to_selected: bool,
    pub nav: Option<Nav>,
}

impl ServicesPage {
    pub fn new(notifier: Notifier, refresher: Refresher) -> Self {
        Self {
            notifier,
            refresher,
            details: HashMap::new(),
            details_rx: None,
            filter: String::new(),
            pid_filter: None,
            sort: SortBy::Name,
            descending: false,
            selected: None,
            scroll_to_selected: false,
            nav: None,
        }
    }

    pub fn on_show(&mut self) {
        if !self.details.is_empty() || self.details_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = self.notifier.ctx().clone();
        thread::Builder::new()
            .name("service-details".into())
            .spawn(move || {
                let map: HashMap<String, ServiceDetails> =
                    services::list().into_iter().map(|s| (s.name.clone(), services::details(&s.name))).collect();
                let _ = tx.send(map);
                ctx.request_repaint();
            })
            .expect("failed to spawn thread");
        self.details_rx = Some(rx);
    }

    /// Shows only the services hosted by `pid`.
    pub fn show_pid(&mut self, pid: u32) {
        self.pid_filter = Some(pid);
        self.filter.clear();
        self.selected = None;
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, snapshot: &Arc<Snapshot>) {
        if let Some(rx) = &self.details_rx {
            if let Ok(map) = rx.try_recv() {
                self.details = map;
                self.details_rx = None;
            }
        }
        egui::TopBottomPanel::top("services_controls").show_inside(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter by name or description").desired_width(300.0));
                if !self.filter.is_empty() && ui.small_button("✖").clicked() {
                    self.filter.clear();
                }
                if let Some(pid) = self.pid_filter {
                    ui.separator();
                    ui.label(format!("Services in PID {pid}"));
                    if ui.small_button("Show all").clicked() {
                        self.pid_filter = None;
                    }
                }
                ui.separator();
                if ui.button("Open Services").on_hover_text("The full Services console (services.msc)").clicked() {
                    let n = self.notifier.clone();
                    thread::spawn(move || {
                        if let Err(e) = shell::run_task("services.msc", false) {
                            n.error(e);
                        }
                    });
                }
                if self.details_rx.is_some() {
                    ui.spinner();
                    ui.weak("Loading descriptions…");
                }
            });
            ui.add_space(4.0);
        });

        let rows = self.rows(&snapshot.services);
        let mut action = None;
        egui::CentralPanel::default().show_inside(ui, |ui| action = self.table(ui, &snapshot.services, &rows));
        if let Some((name, display, control)) = action {
            self.control(name, display, control);
        }
    }

    fn rows(&self, all: &[ServiceEntry]) -> Vec<usize> {
        let f = self.filter.trim().to_lowercase();
        let desc = |s: &ServiceEntry| self.details.get(&s.name).map_or("", |d| d.description.as_str());
        let group = |s: &ServiceEntry| self.details.get(&s.name).map_or("", |d| d.group.as_str());
        let mut rows: Vec<usize> = (0..all.len())
            .filter(|&i| {
                let s = &all[i];
                self.pid_filter.is_none_or(|pid| s.pid == pid)
                    && (f.is_empty()
                        || s.name.to_lowercase().contains(&f)
                        || s.display_name.to_lowercase().contains(&f)
                        || desc(s).to_lowercase().contains(&f))
            })
            .collect();
        rows.sort_by(|&a, &b| {
            let (x, y) = (&all[a], &all[b]);
            let ord = match self.sort {
                SortBy::Name => x.name.to_lowercase().cmp(&y.name.to_lowercase()),
                SortBy::Pid => x.pid.cmp(&y.pid),
                SortBy::Description => desc(x).to_lowercase().cmp(&desc(y).to_lowercase()),
                SortBy::Status => x.state.label().cmp(y.state.label()),
                SortBy::Group => group(x).to_lowercase().cmp(&group(y).to_lowercase()),
            };
            let ord = if self.descending { ord.reverse() } else { ord };
            ord.then_with(|| x.name.to_lowercase().cmp(&y.name.to_lowercase()))
        });
        rows
    }

    fn table(&mut self, ui: &mut egui::Ui, all: &[ServiceEntry], rows: &[usize]) -> Option<(String, String, Control)> {
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let scroll_to = std::mem::take(&mut self.scroll_to_selected)
            .then(|| rows.iter().position(|&i| Some(&all[i].name) == self.selected.as_ref()))
            .flatten();
        let mut action = None;
        let mut sort_click = None;
        let mut select = None;
        let mut builder = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(180.0).at_least(80.0).clip(true))
            .column(Column::initial(60.0).at_least(40.0))
            .column(Column::initial(380.0).at_least(80.0).clip(true))
            .column(Column::initial(80.0).at_least(60.0))
            .column(Column::remainder().at_least(80.0).clip(true));
        if let Some(r) = scroll_to {
            builder = builder.scroll_to_row(r, Some(egui::Align::Center));
        }
        builder
            .header(row_height + 2.0, |mut h| {
                for (label, by) in [
                    ("Name", SortBy::Name),
                    ("PID", SortBy::Pid),
                    ("Description", SortBy::Description),
                    ("Status", SortBy::Status),
                    ("Group", SortBy::Group),
                ] {
                    h.col(|ui| {
                        let arrow = match (self.sort == by, self.descending) {
                            (true, true) => " ⏷",
                            (true, false) => " ⏶",
                            _ => "",
                        };
                        if ui.add(egui::Button::new(egui::RichText::new(format!("{label}{arrow}")).strong()).frame(false)).clicked() {
                            sort_click = Some(by);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, rows.len(), |mut row| {
                    let s = &all[rows[row.index()]];
                    let d = self.details.get(&s.name);
                    row.set_selected(self.selected.as_ref() == Some(&s.name));
                    row.col(|ui| {
                        ui.label(&s.name);
                    });
                    row.col(|ui| {
                        if s.pid != 0 {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(s.pid.to_string());
                            });
                        }
                    });
                    row.col(|ui| {
                        let text = d.map_or(s.display_name.as_str(), |d| if d.description.is_empty() { s.display_name.as_str() } else { d.description.as_str() });
                        ui.label(text).on_hover_text(&s.display_name);
                    });
                    row.col(|ui| {
                        let text = egui::RichText::new(s.state.label());
                        ui.label(if s.state == State::Running { text } else { text.weak() });
                    });
                    row.col(|ui| {
                        if let Some(d) = d {
                            ui.label(&d.group);
                        }
                    });
                    let resp = row.response();
                    if resp.clicked() || resp.secondary_clicked() {
                        select = Some(s.name.clone());
                    }
                    resp.context_menu(|ui| {
                        let mut pick = |ui: &mut egui::Ui, c: Control| {
                            action = Some((s.name.clone(), s.display_name.clone(), c));
                            ui.close_menu();
                        };
                        ui.label(egui::RichText::new(&s.display_name).strong());
                        ui.separator();
                        let stopped = s.state == State::Stopped;
                        if ui.add_enabled(stopped, egui::Button::new("Start")).clicked() {
                            pick(ui, Control::Start);
                        }
                        if ui.add_enabled(!stopped, egui::Button::new("Stop")).clicked() {
                            pick(ui, Control::Stop);
                        }
                        if ui.add_enabled(s.state == State::Running, egui::Button::new("Restart")).clicked() {
                            pick(ui, Control::Restart);
                        }
                        ui.separator();
                        if ui.button("Search online").clicked() {
                            let n = self.notifier.clone();
                            actions::spawn(Request::SearchOnline(format!("{} service", s.display_name)), move |o| {
                                if let Some(o) = o {
                                    n.notify(o);
                                }
                            });
                            ui.close_menu();
                        }
                        if s.pid != 0 && ui.button("Go to details").clicked() {
                            self.nav = Some(Nav::Details(s.pid));
                            ui.close_menu();
                        }
                    });
                });
            });
        if let Some(by) = sort_click {
            if self.sort == by {
                self.descending = !self.descending;
            } else {
                self.sort = by;
                self.descending = by == SortBy::Pid;
            }
        }
        if select.is_some() {
            self.selected = select;
        }
        action
    }

    fn control(&self, name: String, display: String, control: Control) {
        let notifier = self.notifier.clone();
        let refresher = self.refresher.clone();
        thread::Builder::new()
            .name("service-control".into())
            .spawn(move || {
                let (result, verb, done) = match control {
                    Control::Start => (services::start(&name), "start", "Started"),
                    Control::Stop => (services::stop(&name), "stop", "Stopped"),
                    Control::Restart => (services::restart(&name), "restart", "Restarted"),
                };
                match result {
                    Ok(()) => notifier.info(format!("{done} {display}")),
                    Err(e) => notifier.error(format!("Could not {verb} {display}: {e}")),
                }
                refresher.refresh_now();
            })
            .expect("failed to spawn thread");
    }
}
