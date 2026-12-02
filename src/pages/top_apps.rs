//! The Top apps pane: system totals as bars and the busiest apps right now.
//! Made for the Compact layout (a small always-on-top window), but it can be
//! docked anywhere. Clicking an app shows it in App details.

use eframe::egui;

use crate::format;
use crate::history::History;
use crate::model::Snapshot;
use crate::pages::Nav;

/// Draws the pane; returns an app the user clicked.
pub fn ui(ui: &mut egui::Ui, snapshot: &Snapshot, history: &History) -> Option<Nav> {
    let sys = &snapshot.system;
    let mut nav = None;
    ui.add(egui::ProgressBar::new(sys.cpu_percent / 100.0).text(format!("CPU {:.1}%", sys.cpu_percent)));
    ui.add(
        egui::ProgressBar::new(sys.used_memory as f32 / sys.total_memory.max(1) as f32).text(format!(
            "RAM {} / {}",
            format::bytes(sys.used_memory),
            format::bytes(sys.total_memory)
        )),
    );
    let last = history.system().back()?;
    if let Some(gpu) = last.gpu_percent {
        ui.add(egui::ProgressBar::new(gpu / 100.0).text(format!("GPU {gpu:.1}%")));
    }
    ui.label(format!(
        "Disk R {} · W {}",
        format::rate(last.disk_read_per_sec),
        format::rate(last.disk_write_per_sec)
    ));
    ui.separator();
    if last.top.is_empty() {
        ui.weak(if snapshot.processes.is_empty() { "Waiting for the process list…" } else { "No app is using CPU" });
    } else {
        ui.strong("Top apps by CPU");
        // Bars are relative to the busiest app; the text has the values.
        let busiest = last.top.iter().map(|a| a.cpu_percent).fold(0.0, f32::max);
        for app in &last.top {
            let bar = egui::ProgressBar::new(app.cpu_percent / busiest.max(0.1))
                .text(format!("{}  {}%", app.name, format::cpu(app.cpu_percent)));
            let response = ui.add(bar).interact(egui::Sense::click());
            if response.on_hover_text("Click to show in App details").clicked() {
                nav = Some(Nav::AppDetails(app.key.to_string()));
            }
        }
    }

    ui.add_space(6.0);
    egui::CollapsingHeader::new("Logical processors").default_open(false).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (i, pct) in sys.per_core_percent.iter().enumerate() {
                ui.add(egui::ProgressBar::new(pct / 100.0).desired_width(70.0).text(format!("{i}: {pct:.0}%")));
            }
        });
    });
    nav
}
