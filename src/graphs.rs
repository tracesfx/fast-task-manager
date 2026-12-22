//! 5-minute history graphs: small live plots of the system totals in the
//! totals bar, a CPU sparkline per app row, and the larger plots in the App
//! details pane. (The Performance page draws its own 60-sample graphs.)
//!
//! The x axis is seconds relative to the newest sample, not to the wall
//! clock, so a graph only changes when a snapshot arrives and never needs a
//! repaint of its own. Hovering snaps to the nearest sample.

use eframe::egui::{self, pos2, vec2, Color32, FontId, Mesh, Rect, Sense, Shape, Stroke, Vec2};
use eframe::epaint::text::{LayoutJob, TextFormat, TextWrapping};
use egui_plot::{Line, Plot, PlotBounds, PlotPoint, PlotPoints, Points, VLine};

use crate::format;
use crate::history::{GroupHistory, History, SystemPoint, WINDOW};

pub const CPU_COLOR: Color32 = Color32::from_rgb(80, 160, 255);
pub const MEM_COLOR: Color32 = Color32::from_rgb(180, 120, 255);
pub const DISK_COLOR: Color32 = Color32::from_rgb(90, 200, 120);
pub const GPU_COLOR: Color32 = Color32::from_rgb(240, 160, 60);
pub const GPU_MEM_COLOR: Color32 = Color32::from_rgb(235, 110, 150);

/// Size range of the totals bar's graphs, which share the width they get.
const SMALL_WIDTH: std::ops::RangeInclusive<f32> = 96.0..=200.0;
const SMALL_HEIGHT: f32 = 44.0;
/// Below this width the disk caption shows one total instead of R and W.
const WIDE: f32 = 185.0;
/// Below this width memory captions leave out the total (the tooltip has it).
const MEDIUM: f32 = 160.0;
const MIB: f64 = 1024.0 * 1024.0;

fn window() -> f64 {
    WINDOW.as_secs_f64()
}

/// Draws `points` (x ≤ 0, oldest first) on a fixed `[-WINDOW, 0] × [0, y_max]`
/// plot. Returns the plot response and the index of the hovered point.
fn plot(
    ui: &mut egui::Ui,
    id: &str,
    points: &[PlotPoint],
    y_max: f64,
    color: Color32,
    size: Vec2,
    axes: Option<fn(f64) -> String>,
) -> (egui::Response, Option<usize>) {
    let mut plot = Plot::new(id)
        .width(size.x)
        .height(size.y)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .show_x(false)
        .show_y(false)
        .cursor_color(Color32::TRANSPARENT)
        .set_margin_fraction(Vec2::ZERO);
    plot = match axes {
        Some(y_fmt) => plot
            .x_axis_formatter(|mark, _| ago(-mark.value))
            .y_axis_formatter(move |mark, _| y_fmt(mark.value))
            .y_axis_min_width(44.0),
        None => plot.show_axes(false).show_grid(false),
    };

    let response = plot.show(ui, |plot_ui| {
        plot_ui.set_plot_bounds(PlotBounds::from_min_max([-window(), 0.0], [0.0, y_max]));
        plot_ui.line(Line::new("", PlotPoints::Borrowed(points)).color(color).fill(0.0_f32).width(1.5_f32));
        let hovered = plot_ui.pointer_coordinate().and_then(|p| nearest(points, p.x))?;
        let at = points[hovered];
        plot_ui.vline(VLine::new("", at.x).color(ui_weak(plot_ui.ctx())).width(1.0_f32));
        plot_ui.points(Points::new("", [at.x, at.y]).color(color).radius(3.0_f32));
        Some(hovered)
    });
    (response.response, response.inner)
}

fn ui_weak(ctx: &egui::Context) -> Color32 {
    ctx.style().visuals.weak_text_color()
}

/// Index of the point closest to `x`; `points` are sorted by x.
fn nearest(points: &[PlotPoint], x: f64) -> Option<usize> {
    let i = points.partition_point(|p| p.x < x);
    match (i.checked_sub(1), (i < points.len()).then_some(i)) {
        (Some(b), Some(a)) => Some(if x - points[b].x <= points[a].x - x { b } else { a }),
        (b, a) => b.or(a),
    }
}

/// "now", "42 s ago", "3:05 ago".
fn ago(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    match s {
        0 => "now".to_owned(),
        1..=59 => format!("{s} s ago"),
        _ => format!("{}:{:02} ago", s / 60, s % 60),
    }
}

/// Paints `text` in the top-left corner of a small plot, cut off with "…" at
/// the plot's edge.
fn caption(ui: &egui::Ui, rect: Rect, text: String) {
    let color = ui.visuals().strong_text_color();
    let mut job = LayoutJob::single_section(text, TextFormat::simple(FontId::proportional(12.0), color));
    job.wrap = TextWrapping::truncate_at_width(rect.width() - 4.0);
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(rect.left_top() + vec2(4.0, 2.0), galley, color);
}

/// "RAM 13.5 GB / 31.8 GB", or without the total on a narrow graph.
fn used_caption(name: &str, used: u64, total: u64, width: f32) -> String {
    let used = format::bytes(used);
    if width < MEDIUM {
        format!("{name} {used}")
    } else {
        format!("{name} {used} / {}", format::bytes(total))
    }
}

/// Points of one system series, relative to the newest sample.
fn system_series(h: &History, value: impl Fn(&SystemPoint) -> f64) -> Vec<PlotPoint> {
    let now = h.now();
    h.system().iter().map(|p| PlotPoint::new(p.t - now, value(p))).collect()
}

/// The small graphs of the totals bar: total CPU, RAM, disk I/O and, with
/// `gpu`, GPU use and GPU memory once there is data (never without a GPU).
/// They share `width` points.
pub fn totals(ui: &mut egui::Ui, h: &History, total_memory: u64, gpu: bool, width: f32) {
    profile_scope!("totals graphs");
    let Some(last) = h.system().back() else {
        return;
    };
    let now = h.now();
    let gpu_percent = last.gpu_percent.filter(|_| gpu);
    let gpu_memory = last.gpu_memory.filter(|_| gpu);
    let count = 3 + usize::from(gpu_percent.is_some()) + usize::from(gpu_memory.is_some());
    let each = width / count as f32 - ui.spacing().item_spacing.x;
    let small = vec2(each.clamp(*SMALL_WIDTH.start(), *SMALL_WIDTH.end()).floor(), SMALL_HEIGHT);

    // CPU: hovering shows the busiest apps at that moment.
    let points = system_series(h, |p| f64::from(p.cpu_percent));
    let (response, hovered) = plot(ui, "total_cpu", &points, 100.0, CPU_COLOR, small, None);
    caption(ui, response.rect, format!("CPU {:.1}%", last.cpu_percent));
    if let Some(p) = hovered.and_then(|i| h.system().get(i)) {
        response.on_hover_ui_at_pointer(|ui| top_apps_tooltip(ui, p, now));
    }

    let points = system_series(h, |p| p.used_memory as f64);
    let (response, hovered) = plot(ui, "total_ram", &points, total_memory.max(1) as f64, MEM_COLOR, small, None);
    caption(ui, response.rect, used_caption("RAM", last.used_memory, total_memory, small.x));
    if let Some(p) = hovered.and_then(|i| h.system().get(i)) {
        response.on_hover_text_at_pointer(format!(
            "{}\n{} of {}",
            ago(now - p.t),
            format::bytes(p.used_memory),
            format::bytes(total_memory)
        ));
    }

    let io = |p: &SystemPoint| (p.disk_read_per_sec + p.disk_write_per_sec) as f64;
    let points = system_series(h, io);
    // Autoscaled, with a floor so an idle disk doesn't look busy.
    let peak = points.iter().map(|p| p.y).fold(0.0, f64::max);
    let (response, hovered) = plot(ui, "total_disk", &points, (peak * 1.1).max(MIB), DISK_COLOR, small, None);
    let text = if small.x >= WIDE {
        format!("Disk R {} · W {}", format::rate(last.disk_read_per_sec), format::rate(last.disk_write_per_sec))
    } else {
        format!("Disk {}", format::rate(last.disk_read_per_sec + last.disk_write_per_sec))
    };
    caption(ui, response.rect, text);
    if let Some(p) = hovered.and_then(|i| h.system().get(i)) {
        response.on_hover_text_at_pointer(format!(
            "{}\nRead {}\nWrite {}",
            ago(now - p.t),
            format::rate(p.disk_read_per_sec),
            format::rate(p.disk_write_per_sec)
        ));
    }

    if let Some(gpu) = gpu_percent {
        // Points from before the counters started count as 0.
        let points = system_series(h, |p| f64::from(p.gpu_percent.unwrap_or(0.0)));
        let (response, hovered) = plot(ui, "total_gpu", &points, 100.0, GPU_COLOR, small, None);
        caption(ui, response.rect, format!("GPU {gpu:.1}%"));
        if let Some(p) = hovered.and_then(|i| h.system().get(i)) {
            let value = p.gpu_percent.map_or("not measured".to_owned(), |g| format!("{g:.1}%"));
            response.on_hover_text_at_pointer(format!("{}\nGPU {value}", ago(now - p.t)));
        }
    }

    if let Some(mem) = gpu_memory {
        let points = system_series(h, |p| p.gpu_memory.map_or(0.0, |m| m.used as f64));
        let (response, hovered) = plot(ui, "total_gpu_mem", &points, mem.total as f64, GPU_MEM_COLOR, small, None);
        caption(ui, response.rect, used_caption("GPU mem", mem.used, mem.total, small.x));
        if let Some(p) = hovered.and_then(|i| h.system().get(i)) {
            let value = p.gpu_memory.map_or("not measured".to_owned(), |m| {
                let kind = if m.shared { "dedicated + shared" } else { "dedicated" };
                format!("{} of {} ({kind})", format::bytes(m.used), format::bytes(m.total))
            });
            response.on_hover_text_at_pointer(format!("{}\nGPU memory {value}", ago(now - p.t)));
        }
    }
}

fn top_apps_tooltip(ui: &mut egui::Ui, p: &SystemPoint, now: f64) {
    ui.label(format!("{} · CPU {:.1}%", ago(now - p.t), p.cpu_percent));
    if p.top.is_empty() {
        ui.weak("No app was using CPU");
        return;
    }
    ui.separator();
    egui::Grid::new("top_apps").num_columns(2).spacing([16.0, 2.0]).show(ui, |ui| {
        for app in &p.top {
            ui.label(&*app.name);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{}%", format::cpu(app.cpu_percent)));
            });
            ui.end_row();
        }
    });
}

/// A tiny CPU graph of one app, filling `size`. Each pixel column shows the
/// peak of the samples that fall into it, so short spikes stay visible.
pub fn sparkline(ui: &mut egui::Ui, h: &History, g: &GroupHistory, size: Vec2) {
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    profile_scope!("sparkline");
    let now = h.now();
    let columns = rect.width().floor().max(1.0) as usize;
    let column = |t: f64| {
        let age = ((now - t) / window()).clamp(0.0, 1.0);
        ((1.0 - age) * (columns - 1) as f64).round() as usize
    };
    let (mut peak, mut sum, mut count) = (0.0f32, 0.0f32, 0u32);
    for (_, p) in h.group_series(g) {
        peak = peak.max(p.cpu_percent);
        sum += p.cpu_percent;
        count += 1;
    }
    // Scale to the app's own peak, but never so far that noise looks busy.
    let y_max = peak.max(5.0);

    // Points are oldest first, so columns only grow: each column's peak is
    // complete when the next column starts. Buffers are sized up front.
    let points = (count as usize).min(columns);
    let mut mesh = Mesh::default();
    mesh.reserve_vertices(2 * points);
    mesh.reserve_triangles(2 * points);
    let mut line = Vec::with_capacity(points);
    let mut current: Option<(usize, f32)> = None;
    for (t, p) in h.group_series(g) {
        let col = column(t);
        current = match current {
            Some((c, v)) if c == col => Some((c, v.max(p.cpu_percent))),
            Some((c, v)) => {
                sparkline_point(&mut mesh, &mut line, rect, c, v / y_max);
                Some((col, p.cpu_percent))
            }
            None => Some((col, p.cpu_percent)),
        };
    }
    if let Some((c, v)) = current {
        sparkline_point(&mut mesh, &mut line, rect, c, v / y_max);
    }
    let painter = ui.painter_at(rect);
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::line(line, Stroke::new(1.0_f32, CPU_COLOR)));

    response.on_hover_ui(|ui| {
        let avg = if count > 0 { sum / count as f32 } else { 0.0 };
        ui.label(format!(
            "CPU over the last {} min\npeak {}%, average {}%",
            WINDOW.as_secs() / 60,
            format::cpu(peak),
            format::cpu(avg)
        ));
    });
}

/// Adds pixel column `col` at height `frac` (0..=1) of `rect` to the
/// sparkline's filled area and outline.
fn sparkline_point(mesh: &mut Mesh, line: &mut Vec<egui::Pos2>, rect: Rect, col: usize, frac: f32) {
    let fill = CPU_COLOR.gamma_multiply(0.35);
    let x = rect.left() + col as f32 + 0.5;
    let y = rect.bottom() - frac * rect.height();
    let base = mesh.vertices.len() as u32;
    mesh.colored_vertex(pos2(x, rect.bottom()), fill);
    mesh.colored_vertex(pos2(x, y), fill);
    if !line.is_empty() {
        mesh.add_triangle(base - 2, base - 1, base);
        mesh.add_triangle(base - 1, base, base + 1);
    }
    line.push(pos2(x, y));
}

/// Larger CPU and memory graphs of one app, for the detail panel.
pub fn group_plots(ui: &mut egui::Ui, h: &History, g: &GroupHistory) {
    profile_scope!("detail graphs");
    let now = h.now();
    let width = ui.available_width();
    let size = vec2(width, 130.0);

    let points: Vec<PlotPoint> = h
        .group_series(g)
        .map(|(t, p)| PlotPoint::new(t - now, f64::from(p.cpu_percent)))
        .collect();
    let peak = points.iter().map(|p| p.y).fold(0.0, f64::max);
    ui.strong("CPU");
    let (response, hovered) = plot(
        ui,
        "detail_cpu",
        &points,
        (peak * 1.15).max(5.0),
        CPU_COLOR,
        size,
        Some(|v| format!("{v:.0}%")),
    );
    if let Some(p) = hovered.map(|i| points[i]) {
        response.on_hover_text_at_pointer(format!("{}\n{}%", ago(-p.x), format::cpu(p.y as f32)));
    }

    ui.add_space(6.0);
    let points: Vec<PlotPoint> = h
        .group_series(g)
        .map(|(t, p)| PlotPoint::new(t - now, p.working_set() as f64 / MIB))
        .collect();
    let peak = points.iter().map(|p| p.y).fold(0.0, f64::max);
    ui.strong("Memory (working set)");
    let (response, hovered) = plot(
        ui,
        "detail_mem",
        &points,
        (peak * 1.15).max(10.0),
        MEM_COLOR,
        size,
        Some(|v| format!("{v:.0} MB")),
    );
    if let Some(p) = hovered.map(|i| points[i]) {
        response.on_hover_text_at_pointer(format!("{}\n{:.1} MB", ago(-p.x), p.y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_point() {
        let pts: Vec<PlotPoint> = [-4.0, -2.0, 0.0].iter().map(|&x| PlotPoint::new(x, 0.0)).collect();
        assert_eq!(nearest(&pts, -10.0), Some(0));
        assert_eq!(nearest(&pts, -2.9), Some(1));
        assert_eq!(nearest(&pts, -0.9), Some(2));
        assert_eq!(nearest(&pts, 5.0), Some(2));
        assert_eq!(nearest(&[], 0.0), None);
    }

    #[test]
    fn ago_format() {
        assert_eq!(ago(0.2), "now");
        assert_eq!(ago(42.0), "42 s ago");
        assert_eq!(ago(185.0), "3:05 ago");
    }
}
