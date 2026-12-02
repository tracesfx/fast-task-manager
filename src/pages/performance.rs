//! The Performance page: a rail of devices (CPU, memory, disks, network
//! adapters, GPUs) with sparklines on the left, and the selected device's
//! graphs and details on the right, like Task Manager's.
//!
//! It draws only from the snapshot's `PerfData`, so it repaints once per
//! sample and never animates.

use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui::{self, pos2, vec2, Color32, Mesh, Rect, Sense, Shape, Stroke, StrokeKind, Vec2};

use crate::format;
use crate::model::Snapshot;
use crate::perf::disks::DiskPerf;
use crate::perf::gpu::GpuPerf;
use crate::perf::info::{self, StaticInfo};
use crate::perf::network::NetPerf;
use crate::perf::{PerfData, Series, HISTORY};

const CPU_COLOR: Color32 = Color32::from_rgb(17, 125, 187);
const MEM_COLOR: Color32 = Color32::from_rgb(139, 18, 174);
const DISK_COLOR: Color32 = Color32::from_rgb(77, 166, 12);
const NET_COLOR: Color32 = Color32::from_rgb(167, 79, 1);
const GPU_COLOR: Color32 = Color32::from_rgb(0, 140, 140);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Device {
    Cpu,
    Memory,
    Disk(u32),
    Net(u64),
    Gpu(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CpuView {
    Overall,
    Logical,
}

pub struct PerformancePage {
    selected: Device,
    cpu_view: CpuView,
    info: Option<StaticInfo>,
    info_rx: Option<Receiver<StaticInfo>>,
}

impl PerformancePage {
    pub fn new() -> Self {
        Self { selected: Device::Cpu, cpu_view: CpuView::Overall, info: None, info_rx: None }
    }

    /// Gathers the static hardware facts once, in the background.
    pub fn on_show(&mut self, ctx: &egui::Context) {
        if self.info.is_some() || self.info_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        thread::Builder::new()
            .name("hardware-info".into())
            .spawn(move || {
                let _ = tx.send(info::gather());
                ctx.request_repaint();
            })
            .expect("failed to spawn thread");
        self.info_rx = Some(rx);
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        if let Some(rx) = &self.info_rx {
            if let Ok(info) = rx.try_recv() {
                self.info = Some(info);
                self.info_rx = None;
            }
        }
        let perf = &*snapshot.perf;
        if !self.exists(perf) {
            self.selected = Device::Cpu;
        }

        egui::SidePanel::left("perf_rail")
            .resizable(true)
            .default_width(240.0)
            .width_range(180.0..=360.0)
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.rail(ui, perf));
            });

        egui::CentralPanel::default().show_inside(ui, |ui| {
            // Measured outside the scroll area, whose content height is unbounded.
            let avail = ui.available_height();
            egui::ScrollArea::vertical().show(ui, |ui| match self.selected.clone() {
                Device::Cpu => self.cpu(ui, perf, avail),
                Device::Memory => self.memory(ui, perf, avail),
                Device::Disk(i) => {
                    if let Some(d) = perf.disks.iter().find(|d| d.index == i) {
                        disk(ui, d, avail);
                    }
                }
                Device::Net(luid) => {
                    if let Some(n) = perf.nets.iter().find(|n| n.luid == luid) {
                        network(ui, n, avail);
                    }
                }
                Device::Gpu(luid) => {
                    if let Some((i, g)) = perf.gpus.iter().enumerate().find(|(_, g)| g.luid == luid) {
                        gpu(ui, i, g, avail);
                    }
                }
            });
        });
    }

    fn exists(&self, perf: &PerfData) -> bool {
        match &self.selected {
            Device::Cpu | Device::Memory => true,
            Device::Disk(i) => perf.disks.iter().any(|d| d.index == *i),
            Device::Net(l) => perf.nets.iter().any(|n| n.luid == *l),
            Device::Gpu(l) => perf.gpus.iter().any(|g| &g.luid == l),
        }
    }

    fn rail(&mut self, ui: &mut egui::Ui, perf: &PerfData) {
        let mut pick = None;
        let cpu = &perf.cpu;
        let speed = cpu.speed_mhz.map(|m| format!("  {:.2} GHz", f64::from(m) / 1000.0)).unwrap_or_default();
        if rail_item(ui, self.selected == Device::Cpu, "CPU", &format!("{:.0}%{speed}", cpu.total.last()), &cpu.total, 100.0, CPU_COLOR) {
            pick = Some(Device::Cpu);
        }
        let m = &perf.mem;
        let mem_text = format!("{} / {} ({:.0}%)", gb(m.used), gb(m.total), m.used_pct.last());
        if rail_item(ui, self.selected == Device::Memory, "Memory", &mem_text, &m.used_pct, 100.0, MEM_COLOR) {
            pick = Some(Device::Memory);
        }
        for d in &perf.disks {
            let title = disk_title(d);
            let text = format!("{}\n{:.0}%", d.kind, d.active.last());
            if rail_item(ui, self.selected == Device::Disk(d.index), &title, &text, &d.active, 100.0, DISK_COLOR) {
                pick = Some(Device::Disk(d.index));
            }
        }
        for n in &perf.nets {
            let text = if n.connected {
                format!("S: {}  R: {}", format::bits(f64::from(n.send.last())), format::bits(f64::from(n.receive.last())))
            } else {
                "Not connected".to_owned()
            };
            let max = nice_max(n.send.max().max(n.receive.max()), 100_000.0);
            if rail_item(ui, self.selected == Device::Net(n.luid), &n.name, &text, &n.receive, max, NET_COLOR) {
                pick = Some(Device::Net(n.luid));
            }
        }
        for (i, g) in perf.gpus.iter().enumerate() {
            let text = format!("{}\n{:.0}%", g.name, g.util.last());
            if rail_item(ui, self.selected == Device::Gpu(g.luid.clone()), &format!("GPU {i}"), &text, &g.util, 100.0, GPU_COLOR) {
                pick = Some(Device::Gpu(g.luid.clone()));
            }
        }
        if perf.gpus.is_empty() {
            ui.add_space(6.0);
            ui.weak("GPUs appear here while this page is open.");
        }
        if let Some(d) = pick {
            self.selected = d;
        }
    }

    fn cpu(&mut self, ui: &mut egui::Ui, perf: &PerfData, avail: f32) {
        let cpu = &perf.cpu;
        let ci = self.info.as_ref().map(|i| &i.cpu);
        header(ui, "CPU", ci.map_or("", |c| c.name.as_str()));
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.cpu_view, CpuView::Overall, "Overall utilization");
            ui.selectable_value(&mut self.cpu_view, CpuView::Logical, "Logical processors");
        });
        let h = graph_height(avail, 1);
        match self.cpu_view {
            CpuView::Overall => {
                axis_labels(ui, "% Utilization over 60 seconds", "100%");
                graph(ui, vec2(ui.available_width(), h), &[Line::fill(&cpu.total, CPU_COLOR)], 100.0, CPU_COLOR, true);
            }
            CpuView::Logical => {
                let n = cpu.per_core.len().max(1);
                let width = ui.available_width();
                // Columns so that tiles come out roughly 2:1.
                let cols = ((n as f32 * width / (h * 2.0)).sqrt().ceil() as usize).clamp(1, n);
                let rows = n.div_ceil(cols);
                let gap = 4.0;
                let tile = vec2((width - gap * (cols - 1) as f32) / cols as f32, ((h - gap * (rows - 1) as f32) / rows as f32).max(24.0));
                egui::Grid::new("cores").spacing([gap, gap]).show(ui, |ui| {
                    for (i, s) in cpu.per_core.iter().enumerate() {
                        graph(ui, tile, &[Line::fill(s, CPU_COLOR)], 100.0, CPU_COLOR, false);
                        if (i + 1) % cols == 0 {
                            ui.end_row();
                        }
                    }
                });
            }
        }
        ui.add_space(8.0);
        let speed = cpu.speed_mhz.map_or("—".into(), ghz);
        let up = format::uptime(cpu.uptime.as_secs());
        let mut left = vec![
            ("Utilization", format!("{:.0}%", cpu.total.last())),
            ("Speed", speed),
            ("Processes", format::count(u64::from(cpu.processes))),
            ("Threads", format::count(u64::from(cpu.threads))),
            ("Handles", format::count(u64::from(cpu.handles))),
            ("Up time", up),
        ];
        let mut right = Vec::new();
        if let Some(c) = ci {
            if c.base_mhz > 0 {
                right.push(("Base speed", ghz(c.base_mhz)));
            }
            right.push(("Sockets", c.sockets.to_string()));
            right.push(("Cores", c.cores.to_string()));
            right.push(("Logical processors", c.logical.to_string()));
            right.push(("Virtualization", if c.virtualization { "Enabled" } else { "Disabled" }.to_owned()));
            right.push(("L1 cache", format::bytes(c.l1)));
            right.push(("L2 cache", format::bytes(c.l2)));
            right.push(("L3 cache", format::bytes(c.l3)));
        } else {
            left.push(("Logical processors", cpu.per_core.len().to_string()));
        }
        details(ui, &left, &right);
    }

    fn memory(&mut self, ui: &mut egui::Ui, perf: &PerfData, avail: f32) {
        let m = &perf.mem;
        let mi = self.info.as_ref().map(|i| &i.mem);
        let installed = mi.map(|i| i.installed).filter(|&b| b > 0).unwrap_or(m.total);
        header(ui, "Memory", &gb(installed));
        axis_labels(ui, "Memory usage", &gb(m.total));
        let h = graph_height(avail, 1);
        graph(ui, vec2(ui.available_width(), h), &[Line::fill(&m.used_pct, MEM_COLOR)], 100.0, MEM_COLOR, true);

        // Composition: in use (compressed part darker) and available.
        ui.add_space(6.0);
        ui.label("Memory composition");
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
        let p = ui.painter();
        p.rect_stroke(bar, 0.0, Stroke::new(1.0_f32, MEM_COLOR), StrokeKind::Inside);
        if m.total > 0 {
            let used_w = bar.width() * (m.used as f32 / m.total as f32);
            p.rect_filled(Rect::from_min_size(bar.min, vec2(used_w, bar.height())), 0.0, MEM_COLOR.gamma_multiply(0.45));
            if let Some(c) = m.compressed {
                let cw = bar.width() * (c as f32 / m.total as f32);
                p.rect_filled(Rect::from_min_size(pos2(bar.min.x + used_w - cw, bar.min.y), vec2(cw, bar.height())), 0.0, MEM_COLOR.gamma_multiply(0.8));
            }
        }

        ui.add_space(8.0);
        let in_use = match m.compressed {
            Some(c) => format!("{} ({})", gb(m.used), format::bytes(c)),
            None => gb(m.used),
        };
        let left = vec![
            (if m.compressed.is_some() { "In use (Compressed)" } else { "In use" }, in_use),
            ("Available", gb(m.total.saturating_sub(m.used))),
            ("Committed", format!("{} / {}", gb(m.committed), gb(m.commit_limit))),
            ("Cached", gb(m.cached)),
            ("Paged pool", format::bytes(m.paged_pool)),
            ("Non-paged pool", format::bytes(m.nonpaged_pool)),
        ];
        let mut right = Vec::new();
        if let Some(i) = mi {
            if let Some(s) = i.modules.speed_mts {
                right.push(("Speed", format!("{s} MT/s")));
            }
            if i.modules.slots_total > 0 {
                right.push(("Slots used", format!("{} of {}", i.modules.slots_used, i.modules.slots_total)));
            }
            if let Some(f) = i.modules.form_factor {
                right.push(("Form factor", f.to_owned()));
            }
            if i.installed > m.total {
                right.push(("Hardware reserved", format::bytes(i.installed - m.total)));
            }
        }
        details(ui, &left, &right);
    }
}

fn disk(ui: &mut egui::Ui, d: &DiskPerf, avail: f32) {
    header(ui, &disk_title(d), &d.model);
    let h = graph_height(avail, 2);
    axis_labels(ui, "Active time", "100%");
    graph(ui, vec2(ui.available_width(), h), &[Line::fill(&d.active, DISK_COLOR)], 100.0, DISK_COLOR, true);
    ui.add_space(6.0);
    let max = nice_max(d.read.max().max(d.write.max()), 1024.0 * 1024.0);
    axis_labels(ui, "Disk transfer rate (read solid, write dashed)", &format::byte_rate(f64::from(max)));
    graph(
        ui,
        vec2(ui.available_width(), h),
        &[Line::fill(&d.read, DISK_COLOR), Line::dashed(&d.write, DISK_COLOR)],
        max,
        DISK_COLOR,
        true,
    );
    ui.add_space(8.0);
    let left = vec![
        ("Active time", format!("{:.0}%", d.active.last())),
        ("Average response time", format!("{:.1} ms", d.response_ms)),
        ("Read speed", format::byte_rate(f64::from(d.read.last()))),
        ("Write speed", format::byte_rate(f64::from(d.write.last()))),
    ];
    let yes_no = |b: bool| if b { "Yes" } else { "No" }.to_owned();
    let right = vec![
        ("Capacity", format::bytes(d.capacity)),
        ("Formatted", format::bytes(d.formatted)),
        ("System disk", yes_no(d.system_disk)),
        ("Page file", yes_no(d.page_file)),
        ("Type", d.kind.clone()),
    ];
    details(ui, &left, &right);
}

fn network(ui: &mut egui::Ui, n: &NetPerf, avail: f32) {
    header(ui, n.kind, &n.description);
    let max = nice_max(n.send.max().max(n.receive.max()), 100_000.0);
    axis_labels(ui, "Throughput (receive solid, send dashed)", &format::bits(f64::from(max)));
    let h = graph_height(avail, 1);
    graph(
        ui,
        vec2(ui.available_width(), h),
        &[Line::fill(&n.receive, NET_COLOR), Line::dashed(&n.send, NET_COLOR)],
        max,
        NET_COLOR,
        true,
    );
    ui.add_space(8.0);
    let left = vec![
        ("Send", format::bits(f64::from(n.send.last()))),
        ("Receive", format::bits(f64::from(n.receive.last()))),
    ];
    let mut right = vec![
        ("Adapter name", n.name.clone()),
        ("Connection type", n.kind.to_owned()),
        ("Status", if n.connected { "Connected" } else { "Not connected" }.to_owned()),
    ];
    if n.link_speed > 0 {
        right.push(("Link speed", format::bits(n.link_speed as f64)));
    }
    if !n.ipv4.is_empty() {
        right.push(("IPv4 address", n.ipv4.join(", ")));
    }
    if !n.ipv6.is_empty() {
        right.push(("IPv6 address", n.ipv6.join(", ")));
    }
    details(ui, &left, &right);
}

fn gpu(ui: &mut egui::Ui, index: usize, g: &GpuPerf, avail: f32) {
    header(ui, &format!("GPU {index}"), &g.name);
    // The four busiest-looking engine types, common ones first.
    let rank = |t: &str| match t {
        "3D" => 0,
        "Copy" => 1,
        "VideoEncode" => 2,
        "VideoDecode" => 3,
        _ => 4,
    };
    let mut engines: Vec<&(String, Series)> = g.engines.iter().collect();
    engines.sort_by_key(|(t, _)| (rank(t), t.clone()));
    engines.truncate(4);
    let h = graph_height(avail, 3);
    if engines.is_empty() {
        axis_labels(ui, "Utilization", "100%");
        graph(ui, vec2(ui.available_width(), h), &[Line::fill(&g.util, GPU_COLOR)], 100.0, GPU_COLOR, true);
    } else {
        let cols = engines.len().min(2);
        let w = (ui.available_width() - 8.0 * (cols - 1) as f32) / cols as f32;
        egui::Grid::new("engines").spacing([8.0, 4.0]).show(ui, |ui| {
            for (i, (t, s)) in engines.iter().enumerate() {
                ui.vertical(|ui| {
                    ui.set_width(w);
                    ui.horizontal(|ui| {
                        ui.label(t.as_str());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.weak(format!("{:.0}%", s.last()));
                        });
                    });
                    graph(ui, vec2(w, h), &[Line::fill(s, GPU_COLOR)], 100.0, GPU_COLOR, true);
                });
                if (i + 1) % cols == 0 {
                    ui.end_row();
                }
            }
        });
    }
    ui.add_space(6.0);
    for (label, used, total) in [
        ("Dedicated GPU memory usage", &g.dedicated_used, g.dedicated_total),
        ("Shared GPU memory usage", &g.shared_used, g.shared_total),
    ] {
        if total == 0 {
            continue;
        }
        axis_labels(ui, label, &gb(total));
        graph(ui, vec2(ui.available_width(), h * 0.6), &[Line::fill(used, GPU_COLOR)], total as f32, GPU_COLOR, true);
    }
    ui.add_space(8.0);
    let left = vec![("Utilization", format!("{:.0}%", g.util.last()))];
    let mut right = Vec::new();
    if g.dedicated_total > 0 {
        right.push(("Dedicated GPU memory", format!("{} / {}", gb(g.dedicated_used.last() as u64), gb(g.dedicated_total))));
    }
    if g.shared_total > 0 {
        right.push(("Shared GPU memory", format!("{} / {}", gb(g.shared_used.last() as u64), gb(g.shared_total))));
    }
    details(ui, &left, &right);
}

fn disk_title(d: &DiskPerf) -> String {
    if d.letters.is_empty() {
        format!("Disk {}", d.index)
    } else {
        format!("Disk {} ({})", d.index, d.letters)
    }
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn ghz(mhz: u32) -> String {
    format!("{:.2} GHz", f64::from(mhz) / 1000.0)
}

/// A rounded-up axis maximum (1, 2 or 5 × 10ⁿ), at least `floor`.
fn nice_max(v: f32, floor: f32) -> f32 {
    let v = v.max(floor);
    let mag = 10f32.powf(v.log10().floor());
    for m in [1.0, 2.0, 5.0, 10.0] {
        if v <= m * mag {
            return m * mag;
        }
    }
    10.0 * mag
}

fn header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        ui.heading(title);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(subtitle).size(16.0));
        });
    });
    ui.add_space(4.0);
}

fn axis_labels(ui: &mut egui::Ui, left: &str, right: &str) {
    ui.horizontal(|ui| {
        ui.weak(left);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.weak(right);
        });
    });
}

/// Height for each of `count` stacked graphs, leaving room for the header
/// and details within the visible height `avail`.
fn graph_height(avail: f32, count: usize) -> f32 {
    let budget = (avail - 260.0).max(240.0);
    (budget / count as f32).clamp(100.0, 420.0)
}

/// Label/value pairs in two columns.
fn details(ui: &mut egui::Ui, left: &[(&str, String)], right: &[(&str, String)]) {
    ui.columns(2, |cols| {
        for (col, items, id) in [(0, left, "details_l"), (1, right, "details_r")] {
            egui::Grid::new(id).num_columns(2).spacing([18.0, 4.0]).show(&mut cols[col], |ui| {
                for (k, v) in items {
                    ui.weak(*k);
                    ui.label(egui::RichText::new(v).strong());
                    ui.end_row();
                }
            });
        }
    });
}

fn rail_item(ui: &mut egui::Ui, selected: bool, title: &str, text: &str, series: &Series, max: f32, color: Color32) -> bool {
    let frame = egui::Frame::new().inner_margin(6.0).corner_radius(4.0).fill(if selected {
        ui.visuals().selection.bg_fill.gamma_multiply(0.5)
    } else {
        Color32::TRANSPARENT
    });
    let resp = frame
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                graph(ui, vec2(70.0, 44.0), &[Line::fill(series, color)], max, color, false);
                ui.vertical(|ui| {
                    ui.strong(title);
                    ui.small(text);
                });
            });
        })
        .response
        .interact(Sense::click());
    resp.clicked()
}

struct Line<'a> {
    series: &'a Series,
    color: Color32,
    fill: bool,
    dashed: bool,
}

impl<'a> Line<'a> {
    fn fill(series: &'a Series, color: Color32) -> Self {
        Self { series, color, fill: true, dashed: false }
    }

    fn dashed(series: &'a Series, color: Color32) -> Self {
        Self { series, color, fill: false, dashed: true }
    }
}

/// A Task Manager-style graph: newest value at the right edge, `HISTORY`
/// slots across, scaled to `max`.
fn graph(ui: &mut egui::Ui, size: Vec2, lines: &[Line<'_>], max: f32, frame: Color32, grid: bool) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0.0, frame.gamma_multiply(0.04));
    if grid {
        let faint = Stroke::new(1.0_f32, frame.gamma_multiply(0.15));
        for i in 1..10 {
            let x = rect.left() + rect.width() * i as f32 / 10.0;
            p.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], faint);
            let y = rect.top() + rect.height() * i as f32 / 10.0;
            p.line_segment([pos2(rect.left(), y), pos2(rect.right(), y)], faint);
        }
    }
    let max = max.max(f32::EPSILON);
    let step = rect.width() / (HISTORY - 1) as f32;
    for line in lines {
        let n = line.series.values().len();
        if n == 0 {
            continue;
        }
        let points: Vec<_> = line
            .series
            .values()
            .enumerate()
            .map(|(i, v)| {
                let x = rect.right() - (n - 1 - i) as f32 * step;
                let y = rect.bottom() - (v / max).clamp(0.0, 1.0) * rect.height();
                pos2(x, y)
            })
            .collect();
        if line.fill && points.len() > 1 {
            let mut mesh = Mesh::default();
            let fill = line.color.gamma_multiply(0.25);
            for pt in &points {
                mesh.colored_vertex(*pt, fill);
                mesh.colored_vertex(pos2(pt.x, rect.bottom()), fill);
            }
            for i in 0..points.len() as u32 - 1 {
                let (a, b, c, d) = (2 * i, 2 * i + 1, 2 * i + 2, 2 * i + 3);
                mesh.add_triangle(a, b, c);
                mesh.add_triangle(b, d, c);
            }
            p.add(Shape::mesh(mesh));
        }
        let stroke = Stroke::new(1.5_f32, line.color);
        if line.dashed {
            p.extend(Shape::dashed_line(&points, stroke, 4.0, 3.0));
        } else {
            p.add(Shape::line(points, stroke));
        }
    }
    p.rect_stroke(rect, 0.0, Stroke::new(1.0_f32, frame), StrokeKind::Inside);
}

#[cfg(test)]
mod tests {
    use super::nice_max;

    #[test]
    fn nice_axis_maximums() {
        assert_eq!(nice_max(0.0, 100.0), 100.0);
        assert_eq!(nice_max(130.0, 100.0), 200.0);
        assert_eq!(nice_max(450.0, 1.0), 500.0);
        assert_eq!(nice_max(501.0, 1.0), 1000.0);
        assert_eq!(nice_max(1000.0, 1.0), 1000.0);
    }
}
