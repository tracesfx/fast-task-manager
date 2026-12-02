//! The App history page: CPU time, disk I/O and network traffic per app
//! since tracking began (see `app_history`), with Delete usage history.
//!
//! The totals arrive with each snapshot while this page is visible; rows
//! are re-sorted only when a new snapshot arrives or the sort changes.

use std::sync::Arc;

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

use crate::app_history::HistoryView;
use crate::format;
use crate::model::Snapshot;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Name,
    Cpu,
    Io,
    Net,
}

pub struct AppHistoryPage {
    view: Arc<HistoryView>,
    /// Indices into `view.apps`, in display order.
    rows: Vec<usize>,
    built_seq: u64,
    dirty: bool,
    sort: SortBy,
    descending: bool,
    filter: String,
    confirm_delete: bool,
    /// Set when the user confirmed Delete usage history; the shell tells the sampler.
    pub clear_requested: bool,
}

impl AppHistoryPage {
    pub fn new() -> Self {
        Self {
            view: Arc::default(),
            rows: Vec::new(),
            built_seq: u64::MAX,
            dirty: true,
            sort: SortBy::Cpu,
            descending: true,
            filter: String::new(),
            confirm_delete: false,
            clear_requested: false,
        }
    }

    /// Drops the copy of the totals.
    pub fn on_hide(&mut self) {
        self.view = Arc::default();
        self.rows = Vec::new();
        self.built_seq = u64::MAX;
    }

    fn rebuild(&mut self, seq: u64) {
        let apps = &self.view.apps;
        let f = self.filter.trim().to_lowercase();
        let mut rows: Vec<usize> = (0..apps.len())
            .filter(|&i| f.is_empty() || apps[i].1.name.to_lowercase().contains(&f) || apps[i].0.contains(&f))
            .collect();
        rows.sort_by(|&a, &b| {
            let (x, y) = (&apps[a].1, &apps[b].1);
            let ord = match self.sort {
                SortBy::Name => x.name.to_lowercase().cmp(&y.name.to_lowercase()),
                SortBy::Cpu => (x.cpu_ms / 1000).cmp(&(y.cpu_ms / 1000)),
                SortBy::Io => x.io_bytes.cmp(&y.io_bytes),
                SortBy::Net => x.net_bytes.cmp(&y.net_bytes),
            };
            let ord = if self.descending { ord.reverse() } else { ord };
            ord.then_with(|| apps[a].0.cmp(&apps[b].0))
        });
        self.rows = rows;
        self.built_seq = seq;
        self.dirty = false;
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, snapshot: &Arc<Snapshot>) {
        let ctx = &ui.ctx().clone();
        if let Some(v) = &snapshot.app_history {
            if !Arc::ptr_eq(v, &self.view) {
                self.view = Arc::clone(v);
                self.dirty = true;
            }
        }
        if self.dirty || self.built_seq != snapshot.seq {
            self.rebuild(snapshot.seq);
        }
        egui::TopBottomPanel::top("history_controls").show_inside(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if self.view.since != 0 {
                    ui.label(format!("Resource usage since {}", local_time(self.view.since)));
                } else {
                    ui.label("Resource usage");
                }
                ui.weak("(counted while Fast Task Manager is running; network only while traced)");
            });
            ui.horizontal(|ui| {
                if ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter by name or path").desired_width(260.0)).changed() {
                    self.dirty = true;
                }
                ui.separator();
                if ui.button("Delete usage history").clicked() {
                    self.confirm_delete = true;
                }
            });
            ui.add_space(4.0);
        });
        egui::CentralPanel::default().show_inside(ui, |ui| {
            if self.view.apps.is_empty() {
                ui.weak("Nothing recorded yet. Usage is added up while the app runs.");
                return;
            }
            self.table(ui);
        });
        if self.confirm_delete {
            let modal = egui::Modal::new(egui::Id::new("delete_history")).show(ctx, |ui| {
                ui.set_width(360.0);
                ui.heading("Delete usage history");
                ui.label("Forget all recorded app usage and start counting again from now?");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        self.clear_requested = true;
                        self.confirm_delete = false;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete = false;
                    }
                });
            });
            if modal.should_close() {
                self.confirm_delete = false;
            }
        }
    }

    fn table(&mut self, ui: &mut egui::Ui) {
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mut sort_click = None;
        let view = Arc::clone(&self.view);
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(260.0).at_least(80.0).clip(true))
            .column(Column::initial(100.0).at_least(60.0))
            .column(Column::initial(100.0).at_least(60.0))
            .column(Column::initial(100.0).at_least(60.0))
            .column(Column::remainder().at_least(80.0).clip(true))
            .header(row_height + 2.0, |mut h| {
                for (label, by) in [
                    ("Name", Some(SortBy::Name)),
                    ("CPU time", Some(SortBy::Cpu)),
                    ("Disk I/O", Some(SortBy::Io)),
                    ("Network", Some(SortBy::Net)),
                    ("Path", None),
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
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.rows.len(), |mut row| {
                    let (key, a) = &view.apps[self.rows[row.index()]];
                    row.col(|ui| {
                        ui.label(&a.name);
                    });
                    row.col(|ui| right(ui, format::elapsed(a.cpu_ms / 1000)));
                    row.col(|ui| right(ui, format::bytes(a.io_bytes)));
                    row.col(|ui| right(ui, format::bytes(a.net_bytes)));
                    row.col(|ui| {
                        if !key.starts_with("name:") {
                            ui.weak(key.as_str());
                        }
                    });
                });
            });
        if let Some(by) = sort_click {
            if self.sort == by {
                self.descending = !self.descending;
            } else {
                self.sort = by;
                self.descending = by != SortBy::Name;
            }
            self.dirty = true;
        }
    }
}

/// Unix seconds as local "YYYY-MM-DD HH:MM".
fn local_time(unix: u64) -> String {
    let ticks = (unix + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return String::new();
        }
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute)
}

fn right(ui: &mut egui::Ui, text: String) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.label(text);
    });
}
