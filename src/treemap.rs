//! Live treemap of app groups, or of one group's processes when drilled in.
//!
//! Layout is the squarified algorithm (Bruls, Huizing & van Wijk) run over
//! tiles in a *stable* order: each tile keeps its previous position in the
//! sequence and only overtakes its predecessor when it is clearly bigger, so
//! apps stay roughly where they were. Tiles too small to read are lumped into
//! one "Other" tile.
//!
//! Optionally one more tile shows the part of the resource nothing uses
//! (free memory, idle CPU, ...). It is cut off the map first, at exactly its
//! share of the whole, and the apps are laid out in the rest.
//!
//! Tiles animate from where they were drawn to their new target over `ANIM`.
//! Repaints are requested only while that transition runs; at rest the map
//! costs nothing until the next snapshot or input.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, FontId, Layout, PointerButton, Pos2, Rect, RichText,
    Sense, Stroke, StrokeKind, Vec2,
};
use eframe::epaint::text::{Galley, LayoutJob, TextFormat, TextWrapping};
use eframe::epaint::{mutex::Mutex, TextureAtlas};

use crate::format;
use crate::squarify::squarify;
use crate::model::{ProcessInfo, Snapshot};
use crate::view::{Group, Metrics, ProcKey, RowId};

const ANIM: Duration = Duration::from_millis(300);
/// Tiles that would get less area than this (px²) are lumped into "Other".
const MIN_TILE_AREA: f32 = 900.0;
const MAX_TILES: usize = 120;
/// A tile already on the map stays out of "Other" until it drops below this
/// fraction of `MIN_TILE_AREA`, so tiles near the cut don't flicker.
const KEEP_FACTOR: f64 = 0.5;
/// In the stable order, a tile moves ahead of the one before it only when it
/// is this many times bigger.
const REORDER_RATIO: f64 = 1.5;
/// Corners moving less than this (px) don't need an animation.
const STILL: f32 = 0.5;
/// A layout change animates only if some corner moves at least this far
/// (px), or a tile enters or leaves; smaller changes snap.
const MIN_MOVE: f32 = 3.0;
/// The default color scale, cool to hot.
pub const DEFAULT_GRADIENT: [[u8; 3]; 6] = [
    [49, 84, 140],
    [38, 128, 150],
    [66, 150, 98],
    [196, 176, 58],
    [224, 122, 44],
    [208, 52, 44],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    Memory,
    Cpu,
    Disk,
    /// Busiest GPU engine; collected only while a GPU metric is in use.
    Gpu,
    /// Dedicated GPU memory.
    GpuMemory,
}

impl Metric {
    pub const ALL: [Metric; 5] = [Metric::Memory, Metric::Cpu, Metric::Disk, Metric::Gpu, Metric::GpuMemory];

    pub fn label(self) -> &'static str {
        match self {
            Self::Memory => "Memory",
            Self::Cpu => "CPU",
            Self::Disk => "Disk I/O",
            Self::Gpu => "GPU",
            Self::GpuMemory => "GPU memory",
        }
    }

    /// Stable id for the settings file.
    pub fn id(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Cpu => "cpu",
            Self::Disk => "disk",
            Self::Gpu => "gpu",
            Self::GpuMemory => "gpu_memory",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }

    /// Needs per-process GPU data (`Demand::gpu`).
    pub fn uses_gpu(self) -> bool {
        matches!(self, Self::Gpu | Self::GpuMemory)
    }

    fn value(self, s: &Stats) -> f64 {
        match self {
            Self::Memory => s.working_set as f64,
            Self::Cpu => f64::from(s.cpu_percent),
            Self::Disk => (s.disk_read_per_sec + s.disk_write_per_sec) as f64,
            Self::Gpu => f64::from(s.gpu_percent),
            Self::GpuMemory => s.gpu_dedicated as f64,
        }
    }

    /// The value as shown inside a tile.
    fn format(self, s: &Stats) -> String {
        match self {
            Self::Memory => format::mem(s.working_set),
            Self::Cpu => format!("CPU {}%", format::cpu(s.cpu_percent)),
            Self::Disk => format!("Disk {}", format::rate(s.disk_read_per_sec + s.disk_write_per_sec)),
            Self::Gpu => format!("GPU {}%", format::cpu(s.gpu_percent)),
            Self::GpuMemory => format!("GPU {}", format::mem(s.gpu_dedicated)),
        }
    }

    /// 0 = cool, 1 = hot, on a fixed log scale so colors don't shift when
    /// the busiest app changes. Ends of the scale are `legend()`.
    fn heat(self, s: &Stats) -> f32 {
        let h = match self {
            Self::Cpu => percent_heat(s.cpu_percent),
            Self::Gpu => percent_heat(s.gpu_percent),
            Self::Memory => mem_heat(s.working_set),
            Self::GpuMemory => mem_heat(s.gpu_dedicated),
            Self::Disk => match self.value(s) {
                b if b <= 0.0 => 0.0,
                b => (b.log10() - 3.0) / 5.0,
            },
        };
        h.clamp(0.0, 1.0) as f32
    }

    /// The part of this resource nothing uses; `None` if it has no capacity
    /// to compare with (disk I/O) or that isn't known.
    fn unused(self, c: &Capacity) -> Option<Unused> {
        let percent = |name, busy: f32| {
            let idle = (100.0 - busy).clamp(0.0, 100.0);
            Unused { name, share: idle / 100.0, value: format!("{}%", format::cpu(idle)), detail: None }
        };
        let memory = |name, (used, total): (u64, u64)| {
            let free = total.saturating_sub(used);
            (total > 0).then(|| Unused {
                name,
                share: (free as f64 / total as f64) as f32,
                value: format::bytes(free),
                detail: Some(format!("of {}", format::bytes(total))),
            })
        };
        match self {
            Self::Memory => memory("Unused memory", c.memory),
            Self::Cpu => c.cpu.map(|busy| percent("Idle CPU", busy)),
            Self::Disk => None,
            Self::Gpu => c.gpu.map(|busy| percent("Idle GPU", busy)),
            Self::GpuMemory => memory("Unused GPU memory", c.gpu_memory),
        }
    }

    fn legend(self) -> (&'static str, &'static str) {
        match self {
            Self::Cpu | Self::Gpu => ("0%", "50%"),
            Self::Memory | Self::GpuMemory => ("10 MB", "4 GB"),
            Self::Disk => ("1 KB/s", "100 MB/s"),
        }
    }
}

/// How much of each resource the whole system uses, for the unused tile.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Capacity {
    /// (used, total) bytes; a total of 0 means unknown.
    memory: (u64, u64),
    /// Busy percentages.
    cpu: Option<f32>,
    /// The busiest GPU, like the per-process values.
    gpu: Option<f32>,
    /// Dedicated memory of all GPUs, like `Metric::GpuMemory`.
    gpu_memory: (u64, u64),
}

impl Capacity {
    pub fn of(snap: &Snapshot) -> Self {
        let sys = &snap.system;
        let gpus = &snap.perf.gpus;
        Self {
            memory: (sys.used_memory, sys.total_memory),
            cpu: (snap.seq > 0).then_some(sys.cpu_percent),
            gpu: gpus.iter().map(|g| g.util.last()).reduce(f32::max),
            gpu_memory: (
                gpus.iter().map(|g| g.dedicated_used.last() as u64).sum(),
                gpus.iter().map(|g| g.dedicated_total).sum(),
            ),
        }
    }
}

/// What the unused tile shows.
#[derive(Debug, PartialEq)]
struct Unused {
    name: &'static str,
    /// Of the whole resource, 0..=1.
    share: f32,
    value: String,
    /// The whole it is a part of, for the tooltip.
    detail: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Stats {
    cpu_percent: f32,
    working_set: u64,
    private_bytes: u64,
    disk_read_per_sec: u64,
    disk_write_per_sec: u64,
    gpu_percent: f32,
    gpu_dedicated: u64,
    gpu_shared: u64,
}

impl Stats {
    fn add(&mut self, o: &Stats) {
        self.cpu_percent += o.cpu_percent;
        self.working_set += o.working_set;
        self.private_bytes += o.private_bytes;
        self.disk_read_per_sec += o.disk_read_per_sec;
        self.disk_write_per_sec += o.disk_write_per_sec;
        self.gpu_percent += o.gpu_percent;
        self.gpu_dedicated += o.gpu_dedicated;
        self.gpu_shared += o.gpu_shared;
    }
}

impl From<&Metrics<'_>> for Stats {
    fn from(m: &Metrics) -> Self {
        Self {
            cpu_percent: m.cpu_percent,
            working_set: m.working_set,
            private_bytes: m.private_bytes,
            disk_read_per_sec: m.disk_read_per_sec,
            disk_write_per_sec: m.disk_write_per_sec,
            gpu_percent: m.gpu_percent.unwrap_or(0.0),
            gpu_dedicated: m.gpu_dedicated.unwrap_or(0),
            gpu_shared: m.gpu_shared.unwrap_or(0),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TileKey {
    Group(String),
    Proc(ProcKey),
    Other,
    /// The part of the size metric's resource nothing uses.
    Unused,
}

struct Tile {
    key: TileKey,
    name: String,
    /// Path, PID, or what "Other" contains; shown in the tooltip.
    detail: String,
    /// Processes this tile stands for.
    members: Vec<ProcKey>,
    stats: Stats,
    /// The label: name, size value, color value. Set by `rebuild`.
    lines: Vec<String>,
    labels: Option<Labels>,
}

/// A tile's label lines laid out for one width and color. Reused across
/// frames while those and egui's font atlas stay the same: egui replaces the
/// atlas when the scale changes or it fills up, which moves every glyph.
struct Labels {
    width: f32,
    color: Color32,
    /// Keeps the address from being reused while it is compared.
    atlas: Weak<Mutex<TextureAtlas>>,
    galleys: Vec<Arc<Galley>>,
}

impl Tile {
    fn row_id(&self) -> Option<RowId> {
        match &self.key {
            TileKey::Group(key) => Some(RowId::Group(key.clone())),
            TileKey::Proc(key) => Some(RowId::Proc(*key)),
            TileKey::Other | TileKey::Unused => None,
        }
    }

    /// The selection is this tile, or a process inside it.
    fn is_selected(&self, selected: &RowId) -> bool {
        match (&self.key, selected) {
            (TileKey::Group(a), RowId::Group(b)) => a == b,
            (_, RowId::Proc(p)) => self.members.contains(p),
            _ => false,
        }
    }

    fn other(lumped: &[Tile], drilled: bool) -> Tile {
        let mut stats = Stats::default();
        let mut members = Vec::new();
        for t in lumped {
            stats.add(&t.stats);
            members.extend_from_slice(&t.members);
        }
        let noun = if drilled { "processes" } else { "apps" };
        Tile {
            key: TileKey::Other,
            name: format!("Other ({})", lumped.len()),
            detail: format!("{} smaller {noun}", lumped.len()),
            members,
            stats,
            lines: Vec::new(),
            labels: None,
        }
    }

    fn unused(u: Unused) -> Tile {
        let percent = format!("{:.0}%", u.share * 100.0);
        let detail = match &u.detail {
            Some(whole) => format!("{} {whole} ({percent})", u.value),
            None => u.value.clone(),
        };
        let mut lines = vec![u.name.to_owned(), u.value];
        if u.detail.is_some() {
            lines.push(percent);
        }
        Tile {
            key: TileKey::Unused,
            name: u.name.to_owned(),
            detail,
            members: Vec::new(),
            stats: Stats::default(),
            lines,
            labels: None,
        }
    }
}

/// One drawn rectangle, moving from `from` to `to` during the transition.
/// Coordinates are relative to the map's top-left corner.
struct Sprite {
    key: TileKey,
    /// Index into `Treemap::tiles`; `None` for a tile that is shrinking away.
    tile: Option<usize>,
    from: Rect,
    to: Rect,
    from_heat: f32,
    to_heat: f32,
}

impl Sprite {
    fn at(&self, e: f32) -> (Rect, f32) {
        let rect = Rect::from_min_max(self.from.min.lerp(self.to.min, e), self.from.max.lerp(self.to.max, e));
        (rect, self.from_heat + (self.to_heat - self.from_heat) * e)
    }

    /// Leaving, entering (from a point), or a corner moving ≥ `MIN_MOVE`.
    fn worth_animating(&self) -> bool {
        let moved = (self.from.min - self.to.min).abs().max_elem().max((self.from.max - self.to.max).abs().max_elem());
        self.tile.is_none() || moved >= MIN_MOVE
    }

    fn is_still(&self) -> bool {
        self.tile.is_some()
            && (self.from.min - self.to.min).abs().max_elem() < STILL
            && (self.from.max - self.to.max).abs().max_elem() < STILL
            && (self.from_heat - self.to_heat).abs() < 1e-3
    }
}

/// Animates entering or leaving a group: tiles start scaled into (In) or out
/// of (Out) the group's tile.
enum Zoom {
    /// The group tile's rectangle when it was double-clicked.
    In(Rect),
    /// The group being left; its tile is found in the new layout.
    Out(String),
}

/// Everything the layout depends on; it is recomputed when this changes.
#[derive(PartialEq)]
struct BuildKey {
    data_gen: u64,
    size_metric: Metric,
    color_metric: Metric,
    drill: Option<String>,
    show_unused: bool,
    size: Vec2,
}

/// What `Treemap::ui` drew and what the user did on it.
pub struct TreemapOutput {
    pub response: egui::Response,
    /// The app or process whose tile was clicked with either button; `None`
    /// for a click on "Other" or the unused tile.
    pub picked: Option<RowId>,
}

pub struct Treemap {
    size_metric: Metric,
    color_metric: Metric,
    /// Group key of the app being shown as its processes.
    drill: Option<String>,
    zoom: Option<Zoom>,
    groups: Vec<Group>,
    /// `None` while a filter is active: the map isn't the whole system then.
    capacity: Option<Capacity>,
    /// Show the unused part of the size metric's resource as a tile.
    show_unused: bool,
    data_gen: u64,
    tiles: Vec<Tile>,
    sprites: Vec<Sprite>,
    /// Layout order of the last build, for stability.
    order: Vec<TileKey>,
    /// Start of the running transition; `None` at rest.
    anim_start: Option<Instant>,
    built: Option<BuildKey>,
    /// Color scale stops, cool to hot.
    gradient: Vec<Color32>,
    /// Selected tiles' rectangles, gathered while drawing (reused).
    outlined: Vec<Rect>,
}

impl Default for Treemap {
    fn default() -> Self {
        Self {
            size_metric: Metric::Memory,
            color_metric: Metric::Cpu,
            drill: None,
            zoom: None,
            groups: Vec::new(),
            capacity: None,
            show_unused: false,
            data_gen: 0,
            tiles: Vec::new(),
            sprites: Vec::new(),
            order: Vec::new(),
            anim_start: None,
            built: None,
            gradient: to_colors(&DEFAULT_GRADIENT),
            outlined: Vec::new(),
        }
    }
}

impl Treemap {
    /// New groups for the current snapshot; the `ui` call that follows must
    /// pass that same snapshot's processes. `capacity` is `None` when the
    /// groups are only some of the system's (a filter is active).
    pub fn set_groups(&mut self, groups: Vec<Group>, capacity: Option<Capacity>) {
        self.groups = groups;
        self.capacity = capacity;
        self.data_gen += 1;
    }

    pub fn set_metrics(&mut self, size: Metric, color: Metric) {
        self.size_metric = size;
        self.color_metric = color;
    }

    /// Whether either metric needs per-process GPU data.
    pub fn uses_gpu(&self) -> bool {
        self.size_metric.uses_gpu() || self.color_metric.uses_gpu()
    }

    pub fn set_show_unused(&mut self, on: bool) {
        self.show_unused = on;
    }

    pub fn set_gradient(&mut self, stops: &[[u8; 3]]) {
        self.gradient = to_colors(stops);
    }

    /// The current snapshot's processes in the app group `key`.
    pub fn group_members(&self, key: &str) -> &[usize] {
        self.groups.iter().find(|g| g.key == key).map_or(&[], |g| &g.members)
    }

    /// Whether the selection had a tile on the map when it was last drawn.
    pub fn shows_selection(&self) -> bool {
        !self.outlined.is_empty()
    }

    /// Draws the map.
    pub fn ui(&mut self, ui: &mut egui::Ui, procs: &[ProcessInfo], selected: Option<&RowId>) -> TreemapOutput {
        profile_scope!("treemap");
        self.header(ui, procs);
        let size = ui.available_size().max(vec2(1.0, 1.0));
        let (response, painter) = ui.allocate_painter(size, Sense::click());
        let area = response.rect;
        let painter = painter.with_clip_rect(area);
        self.rebuild(area.size(), procs);

        let t = self.progress();
        if t < 1.0 {
            ui.ctx().request_repaint();
        } else if self.anim_start.take().is_some() {
            self.sprites.retain(|s| s.tile.is_some());
        }
        let e = ease(t);

        painter.rect_filled(area, 0.0, ui.visuals().extreme_bg_color);
        if self.tiles.is_empty() {
            painter.text(
                area.center(),
                Align2::CENTER_CENTER,
                format!("No {} usage to show", self.size_metric.label()),
                FontId::proportional(14.0),
                ui.visuals().weak_text_color(),
            );
        }

        let origin = area.min.to_vec2();
        let pointer = response.hover_pos();
        let mut hovered: Option<(usize, Rect)> = None;
        let atlas = ui.fonts(|f| f.texture_atlas());
        self.outlined.clear();
        for sprite in &self.sprites {
            let (rect, heat) = sprite.at(e);
            let rect = rect.translate(origin);
            if rect.width() < 1.0 || rect.height() < 1.0 {
                continue;
            }
            // Unused capacity isn't on the heat scale.
            let mut fill = match sprite.key {
                TileKey::Unused => ui.visuals().widgets.inactive.bg_fill,
                _ => heat_color(heat, &self.gradient),
            };
            match sprite.tile {
                None => fill = fill.gamma_multiply(1.0 - e),
                Some(i) => {
                    if pointer.is_some_and(|p| rect.contains(p)) {
                        hovered = Some((i, rect));
                    }
                    if selected.is_some_and(|s| self.tiles[i].is_selected(s)) {
                        self.outlined.push(rect);
                    }
                }
            }
            // Shrinking by half a pixel leaves a 1 px gap between tiles.
            painter.rect_filled(rect.shrink(0.5), 2.0, fill);
            if let Some(i) = sprite.tile {
                draw_labels(&painter, &mut self.tiles[i], rect, fill, &atlas);
            }
        }
        for &rect in &self.outlined {
            painter.rect_stroke(rect.shrink(0.5), 2.0, Stroke::new(1.0_f32, Color32::BLACK), StrokeKind::Inside);
            painter.rect_stroke(rect.shrink(1.5), 2.0, Stroke::new(2.0_f32, Color32::WHITE), StrokeKind::Inside);
        }

        let back = response.clicked_by(PointerButton::Extra1)
            || (response.hovered()
                && ui.memory(|m| m.focused().is_none())
                && ui.input(|i| i.key_pressed(egui::Key::Backspace)));
        if back && self.drill.is_some() {
            self.drill_out();
            ui.ctx().request_repaint();
        }

        let Some((i, rect)) = hovered else {
            return TreemapOutput { response, picked: None };
        };
        painter.rect_stroke(
            rect.shrink(0.5),
            2.0,
            Stroke::new(1.5_f32, Color32::from_white_alpha(200)),
            StrokeKind::Inside,
        );
        let picked = (response.clicked() || response.secondary_clicked())
            .then(|| self.tiles[i].row_id())
            .flatten();
        if let (true, TileKey::Group(key)) = (response.double_clicked(), &self.tiles[i].key) {
            self.drill = Some(key.clone());
            self.zoom = Some(Zoom::In(rect.translate(-origin)));
            ui.ctx().request_repaint();
        }
        let tile = &self.tiles[i];
        let response = response.on_hover_ui_at_pointer(|ui| tooltip(ui, tile));
        TreemapOutput { response, picked }
    }

    fn drill_out(&mut self) {
        if let Some(key) = self.drill.take() {
            self.zoom = Some(Zoom::Out(key));
        }
    }

    fn header(&mut self, ui: &mut egui::Ui, procs: &[ProcessInfo]) {
        ui.horizontal(|ui| {
            match self.drill.as_ref().and_then(|key| self.groups.iter().find(|g| g.key == *key)) {
                None => {
                    ui.strong("All apps");
                }
                Some(group) => {
                    let name = &procs[group.members[0]].name;
                    let count = group.members.len();
                    let noun = if count == 1 { "process" } else { "processes" };
                    let back = ui
                        .link("All apps")
                        .on_hover_text("Back (Backspace or mouse back button)");
                    ui.label("›");
                    ui.strong(format!("{name} ({count} {noun})"));
                    if back.clicked() {
                        self.drill_out();
                    }
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                legend(ui, self.color_metric, &self.gradient);
                metric_combo(ui, "treemap_color", &mut self.color_metric);
                ui.label("Color:");
                ui.separator();
                metric_combo(ui, "treemap_size", &mut self.size_metric);
                ui.label("Size:");
            });
        });
    }

    /// Transition progress, 0..=1 (1 at rest).
    fn progress(&self) -> f32 {
        self.anim_start.map_or(1.0, |start| {
            (start.elapsed().as_secs_f32() / ANIM.as_secs_f32()).min(1.0)
        })
    }

    /// Recomputes tiles and layout if the data, metrics, drill level or size
    /// changed, and starts a transition from what is currently drawn.
    fn rebuild(&mut self, size: Vec2, procs: &[ProcessInfo]) {
        // The drilled-into app exited or was filtered out.
        if let Some(drill) = &self.drill {
            if !self.groups.iter().any(|g| g.key == *drill) {
                self.drill = None;
                self.zoom = None;
            }
        }
        let key = BuildKey {
            data_gen: self.data_gen,
            size_metric: self.size_metric,
            color_metric: self.color_metric,
            drill: self.drill.clone(),
            show_unused: self.show_unused,
            size,
        };
        if self.built.as_ref() == Some(&key) {
            return;
        }
        let prev = self.built.replace(key);
        let drill_changed = prev.as_ref().is_some_and(|p| p.drill != self.drill);
        // A fresh view gets a fresh order; a resize or the first build snaps.
        let fresh = drill_changed || prev.as_ref().is_some_and(|p| p.size_metric != self.size_metric);
        let snap = prev.as_ref().is_none_or(|p| p.size != size);

        let e = ease(self.progress());
        let prev_order = if fresh { &[][..] } else { &self.order[..] };
        profile_scope!("treemap rebuild");
        let bounds = Rect::from_min_size(Pos2::ZERO, size);
        let unused = self
            .capacity
            .filter(|_| self.show_unused && self.drill.is_none())
            .and_then(|c| self.size_metric.unused(&c));
        let (apps, free) = split_unused(bounds, unused.as_ref().map_or(0.0, |u| u.share));
        let mut tiles = arrange(
            self.collect_tiles(procs),
            self.size_metric,
            prev_order,
            apps.area(),
            self.drill.is_some(),
        );
        for tile in &mut tiles {
            tile.lines = self.label_lines(tile);
        }
        let values: Vec<f32> = tiles.iter().map(|t| self.size_metric.value(&t.stats) as f32).collect();
        let mut targets = squarify(&values, apps);
        if let (Some(unused), Some(rect)) = (unused, free) {
            tiles.push(Tile::unused(unused));
            targets.push(rect);
        }

        let current: HashMap<&TileKey, (Rect, f32)> = if drill_changed {
            HashMap::new()
        } else {
            self.sprites
                .iter()
                .filter(|s| s.tile.is_some())
                .map(|s| (&s.key, s.at(e)))
                .collect()
        };
        let zoom_frame = match self.zoom.take() {
            Some(Zoom::In(parent)) => Some((bounds, parent)),
            Some(Zoom::Out(group)) => tiles
                .iter()
                .position(|t| t.key == TileKey::Group(group.clone()))
                .map(|j| (targets[j], bounds)),
            None => None,
        };

        let mut sprites = Vec::with_capacity(tiles.len());
        // Tiles that left the map shrink away underneath the others.
        if !snap && !drill_changed {
            let alive: HashSet<&TileKey> = tiles.iter().map(|t| &t.key).collect();
            for s in self.sprites.iter().filter(|s| s.tile.is_some() && !alive.contains(&s.key)) {
                let (rect, heat) = s.at(e);
                sprites.push(Sprite {
                    key: s.key.clone(),
                    tile: None,
                    from: rect,
                    to: Rect::from_center_size(rect.center(), Vec2::ZERO),
                    from_heat: heat,
                    to_heat: heat,
                });
            }
        }
        for (i, (tile, &to)) in tiles.iter().zip(&targets).enumerate() {
            let to_heat = self.color_metric.heat(&tile.stats);
            let (from, from_heat) = if snap {
                (to, to_heat)
            } else if let Some(&now) = current.get(&tile.key) {
                now
            } else if let Some(from) = zoom_frame.and_then(|(src, dst)| map_rect(to, src, dst)) {
                (from, to_heat)
            } else {
                (Rect::from_center_size(to.center(), Vec2::ZERO), to_heat)
            };
            sprites.push(Sprite {
                key: tile.key.clone(),
                tile: Some(i),
                from,
                to,
                from_heat,
                to_heat,
            });
        }
        drop(current);

        // Every transition costs ~18 frames; at a 1 s interval, animating
        // each snapshot's sub-pixel drift kept the UI at ~21 frames/s. Only
        // animate what the eye can follow: a tile entering or leaving, or a
        // corner moving at least `MIN_MOVE`. Anything else (including a
        // color change) snaps.
        if !sprites.iter().any(Sprite::worth_animating) {
            sprites.retain(|s| s.tile.is_some());
            for s in &mut sprites {
                s.from = s.to;
                s.from_heat = s.to_heat;
            }
        }
        self.anim_start = if sprites.iter().all(Sprite::is_still) {
            None
        } else {
            Some(Instant::now())
        };
        self.order = tiles.iter().map(|t| t.key.clone()).collect();
        self.tiles = tiles;
        self.sprites = sprites;
    }

    fn collect_tiles(&self, procs: &[ProcessInfo]) -> Vec<Tile> {
        match &self.drill {
            Some(key) => self
                .groups
                .iter()
                .find(|g| g.key == *key)
                .into_iter()
                .flat_map(|g| &g.members)
                .map(|&i| {
                    let p = &procs[i];
                    Tile {
                        key: TileKey::Proc(ProcKey::of(p)),
                        name: p.name.clone(),
                        detail: format!("PID {}", p.pid),
                        members: vec![ProcKey::of(p)],
                        stats: Stats::from(&Metrics::of(p)),
                        lines: Vec::new(),
                        labels: None,
                    }
                })
                .collect(),
            None => self
                .groups
                .iter()
                .map(|g| {
                    let m = g.metrics(procs);
                    Tile {
                        key: TileKey::Group(g.key.clone()),
                        name: m.name.to_owned(),
                        detail: m.exe.map(|e| e.display().to_string()).unwrap_or_default(),
                        members: g.members.iter().map(|&i| ProcKey::of(&procs[i])).collect(),
                        stats: Stats::from(&m),
                        lines: Vec::new(),
                        labels: None,
                    }
                })
                .collect(),
        }
    }

    /// Name, then the size value, then the color value.
    fn label_lines(&self, tile: &Tile) -> Vec<String> {
        let mut lines = vec![tile.name.clone(), self.size_metric.format(&tile.stats)];
        if self.color_metric != self.size_metric {
            lines.push(self.color_metric.format(&tile.stats));
        }
        lines
    }
}

/// Draws as many of the tile's label lines as fit, laying them out again
/// only when the width, color or font atlas changed.
fn draw_labels(painter: &egui::Painter, tile: &mut Tile, rect: Rect, fill: Color32, atlas: &Arc<Mutex<TextureAtlas>>) {
    let inner = rect.shrink2(vec2(5.0, 3.0));
    if inner.width() < 28.0 || inner.height() < 13.0 {
        return;
    }
    let color = if luminance(fill) > 0.55 {
        Color32::from_black_alpha(230)
    } else {
        Color32::WHITE
    };
    let fresh = tile.labels.as_ref().is_some_and(|l| {
        l.width == inner.width() && l.color == color && Weak::as_ptr(&l.atlas) == Arc::as_ptr(atlas)
    });
    if !fresh {
        let galleys = tile
            .lines
            .iter()
            .enumerate()
            .map(|(k, text)| {
                let font = FontId::proportional(if k == 0 { 13.0 } else { 11.0 });
                let mut job = LayoutJob::single_section(text.clone(), TextFormat::simple(font, color));
                job.wrap = TextWrapping {
                    max_width: inner.width(),
                    max_rows: 1,
                    break_anywhere: true,
                    overflow_character: Some('…'),
                };
                painter.layout_job(job)
            })
            .collect();
        tile.labels = Some(Labels {
            width: inner.width(),
            color,
            atlas: Arc::downgrade(atlas),
            galleys,
        });
    }
    let Some(labels) = &tile.labels else {
        return;
    };
    let mut y = inner.min.y;
    for galley in &labels.galleys {
        if y + galley.size().y > inner.max.y + 1.0 {
            break;
        }
        painter.galley(pos2(inner.min.x, y), Arc::clone(galley), color);
        y += galley.size().y;
    }
}

/// Picks the tiles to show and their layout order, lumping the ones too
/// small to read into a trailing "Other" tile. Tiles with no size are left
/// out, or counted in "Other".
fn arrange(tiles: Vec<Tile>, metric: Metric, prev: &[TileKey], area: f32, drilled: bool) -> Vec<Tile> {
    let total: f64 = tiles.iter().map(|t| metric.value(&t.stats)).sum();
    if total <= 0.0 {
        return Vec::new();
    }
    let min_frac = f64::from(MIN_TILE_AREA / area.max(1.0));
    let rank: HashMap<&TileKey, usize> = prev.iter().enumerate().map(|(i, k)| (k, i)).collect();

    let mut by_size: Vec<Tile> = tiles;
    by_size.sort_by(|a, b| metric.value(&b.stats).total_cmp(&metric.value(&a.stats)));
    let (mut kept, mut lumped) = (Vec::new(), Vec::new());
    for tile in by_size {
        let frac = metric.value(&tile.stats) / total;
        let needed = if rank.contains_key(&tile.key) {
            min_frac * KEEP_FACTOR
        } else {
            min_frac
        };
        if frac > 0.0 && frac >= needed && kept.len() < MAX_TILES {
            kept.push(tile);
        } else {
            lumped.push(tile);
        }
    }
    // "Other" around a single tile would only hide its name.
    if lumped.len() == 1 && metric.value(&lumped[0].stats) > 0.0 {
        kept.append(&mut lumped);
    }

    stable_order(&mut kept, |t| metric.value(&t.stats), |t| rank.get(&t.key).copied());
    if !lumped.is_empty() {
        let other = Tile::other(&lumped, drilled);
        if metric.value(&other.stats) > 0.0 {
            kept.push(other);
        }
    }
    kept
}

/// Orders items for layout: by their previous position so the map doesn't
/// reshuffle on every sample, new items after them biggest first. Then an
/// item moves ahead of its predecessor only if it is `REORDER_RATIO` times
/// bigger, so the order stays roughly biggest-first without jitter.
fn stable_order<T>(items: &mut [T], value: impl Fn(&T) -> f64, prev_rank: impl Fn(&T) -> Option<usize>) {
    items.sort_by(|a, b| {
        let (ra, rb) = (prev_rank(a).unwrap_or(usize::MAX), prev_rank(b).unwrap_or(usize::MAX));
        ra.cmp(&rb).then_with(|| value(b).total_cmp(&value(a)))
    });
    for i in 1..items.len() {
        let mut j = i;
        while j > 0 && value(&items[j]) > value(&items[j - 1]) * REORDER_RATIO {
            items.swap(j, j - 1);
            j -= 1;
        }
    }
}

/// Cuts `share` (0..=1) of `bounds` off its longer side, at the right or
/// bottom edge. Returns what is left for the apps and the piece, if it is
/// wide enough to see.
fn split_unused(bounds: Rect, share: f32) -> (Rect, Option<Rect>) {
    let share = share.clamp(0.0, 1.0);
    let wide = bounds.width() >= bounds.height();
    let cut = if wide { bounds.width() } else { bounds.height() } * share;
    if cut < 2.0 {
        return (bounds, None);
    }
    let (apps, free) = if wide {
        bounds.split_left_right_at_x(bounds.max.x - cut)
    } else {
        bounds.split_top_bottom_at_y(bounds.max.y - cut)
    };
    (apps, Some(free))
}

/// Maps `r` from the frame `src` into the frame `dst`.
fn map_rect(r: Rect, src: Rect, dst: Rect) -> Option<Rect> {
    if src.width() <= 0.0 || src.height() <= 0.0 {
        return None;
    }
    let scale = dst.size() / src.size();
    let map = |p: Pos2| dst.min + (p - src.min) * scale;
    Some(Rect::from_min_max(map(r.min), map(r.max)))
}

fn ease(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

fn to_colors(stops: &[[u8; 3]]) -> Vec<Color32> {
    stops.iter().map(|&[r, g, b]| Color32::from_rgb(r, g, b)).collect()
}

/// `heat` (0..=1) on the gradient through `stops`.
fn heat_color(heat: f32, stops: &[Color32]) -> Color32 {
    match stops {
        [] => Color32::GRAY,
        [only] => *only,
        _ => {
            let x = heat.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
            let i = (x as usize).min(stops.len() - 2);
            stops[i].lerp_to_gamma(stops[i + 1], x - i as f32)
        }
    }
}

/// Log scale from 0% to 50%.
fn percent_heat(percent: f32) -> f64 {
    (1.0 + f64::from(percent)).ln() / 51f64.ln()
}

/// Log scale from 10 MB to 4 GB.
fn mem_heat(bytes: u64) -> f64 {
    let mb = (bytes as f64 / (1024.0 * 1024.0)).max(1.0);
    (mb.log2() - 10f64.log2()) / (4096f64.log2() - 10f64.log2())
}

fn luminance(c: Color32) -> f32 {
    (0.299 * f32::from(c.r()) + 0.587 * f32::from(c.g()) + 0.114 * f32::from(c.b())) / 255.0
}

pub fn metric_combo(ui: &mut egui::Ui, id: &str, value: &mut Metric) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(value.label())
        .show_ui(ui, |ui| {
            for m in Metric::ALL {
                ui.selectable_value(value, m, m.label());
            }
        });
}

/// The color scale, low end on the left (added right to left).
fn legend(ui: &mut egui::Ui, metric: Metric, stops: &[Color32]) {
    let (lo, hi) = metric.legend();
    ui.label(RichText::new(format!("{hi}+")).small());
    gradient_bar(ui, stops, vec2(80.0, 10.0)).on_hover_ui(|ui| {
        ui.label(format!("Color: {} (log scale)", metric.label()));
    });
    ui.label(RichText::new(lo).small());
}

/// Paints the color scale through `stops`, cool end on the left.
pub fn gradient_preview(ui: &mut egui::Ui, stops: &[[u8; 3]], size: Vec2) -> egui::Response {
    gradient_bar(ui, &to_colors(stops), size)
}

fn gradient_bar(ui: &mut egui::Ui, stops: &[Color32], size: Vec2) -> egui::Response {
    const STEPS: usize = 32;
    let (bar, response) = ui.allocate_exact_size(size, Sense::hover());
    let step = bar.width() / STEPS as f32;
    for k in 0..STEPS {
        let x = bar.min.x + k as f32 * step;
        let segment = Rect::from_min_max(pos2(x, bar.min.y), pos2(x + step + 0.5, bar.max.y));
        ui.painter()
            .rect_filled(segment, 0.0, heat_color((k as f32 + 0.5) / STEPS as f32, stops));
    }
    response
}

fn tooltip(ui: &mut egui::Ui, tile: &Tile) {
    ui.strong(&tile.name);
    if !tile.detail.is_empty() {
        ui.label(RichText::new(&tile.detail).weak());
    }
    if tile.key == TileKey::Unused {
        return;
    }
    let s = &tile.stats;
    egui::Grid::new("treemap_tooltip").num_columns(2).show(ui, |ui| {
        let mut row = |label: &str, value: String| {
            ui.label(label);
            ui.label(value);
            ui.end_row();
        };
        if tile.members.len() > 1 {
            row("Processes", tile.members.len().to_string());
        }
        row("CPU", format!("{}%", format::cpu(s.cpu_percent)));
        row("Working set", format::mem(s.working_set));
        row("Private", format::mem(s.private_bytes));
        row("Disk read", format::rate(s.disk_read_per_sec));
        row("Disk write", format::rate(s.disk_write_per_sec));
        if s.gpu_percent > 0.0 || s.gpu_dedicated > 0 || s.gpu_shared > 0 {
            row("GPU", format!("{}%", format::cpu(s.gpu_percent)));
            row("GPU dedicated", format::mem(s.gpu_dedicated));
            row("GPU shared", format::mem(s.gpu_shared));
        }
    });
    if matches!(tile.key, TileKey::Group(_)) {
        ui.label(RichText::new("Double-click to show its processes").weak().small());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(r: Rect) -> f32 {
        r.width() * r.height()
    }

    #[test]
    fn squarify_tiles_bounds_proportionally() {
        let values = [6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0];
        let bounds = Rect::from_min_size(pos2(10.0, 20.0), vec2(600.0, 400.0));
        let rects = squarify(&values, bounds);
        let scale = area(bounds) / values.iter().sum::<f32>();
        for (r, v) in rects.iter().zip(values) {
            assert!(bounds.expand(1e-3).contains_rect(*r), "{r:?} outside");
            assert!((area(*r) - v * scale).abs() < 1.0, "{r:?} should have area {}", v * scale);
            assert!(r.aspect_ratio().max(1.0 / r.aspect_ratio()) < 3.0, "{r:?} too thin");
        }
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                let overlap = a.intersect(*b);
                assert!(overlap.width().max(0.0) * overlap.height().max(0.0) < 1e-2, "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn squarify_skips_zero_values() {
        let rects = squarify(&[0.0, 5.0, 0.0], Rect::from_min_size(Pos2::ZERO, vec2(100.0, 50.0)));
        assert_eq!(area(rects[0]), 0.0);
        assert_eq!(area(rects[2]), 0.0);
        assert!((area(rects[1]) - 5000.0).abs() < 1e-2);
        assert!(squarify(&[0.0], Rect::from_min_size(Pos2::ZERO, vec2(10.0, 10.0)))[0].area() == 0.0);
    }

    #[test]
    fn stable_order_resists_small_changes() {
        // Previously a, b, c. b grew a little: stays put. c grew a lot: moves to the front.
        let mut items = vec![("c", 30.0), ("b", 12.0), ("a", 10.0), ("new", 50.0)];
        let prev = ["a", "b", "c"];
        stable_order(&mut items, |t| t.1, |t| prev.iter().position(|p| *p == t.0));
        let names: Vec<&str> = items.iter().map(|t| t.0).collect();
        assert_eq!(names, ["new", "c", "a", "b"]);
    }

    fn tile(name: &str, mem: u64) -> Tile {
        Tile {
            key: TileKey::Group(name.to_owned()),
            name: name.to_owned(),
            detail: String::new(),
            members: Vec::new(),
            stats: Stats {
                working_set: mem,
                ..Default::default()
            },
            lines: Vec::new(),
            labels: None,
        }
    }

    #[test]
    fn small_tiles_are_lumped_into_other() {
        let mut tiles = vec![tile("big", 1000), tile("mid", 500)];
        tiles.extend((0..50).map(|i| tile(&format!("tiny{i}"), 1)));
        // 10_000 px² for ~1550 units: a tiny tile would get ~6 px².
        let out = arrange(tiles, Metric::Memory, &[], 10_000.0, false);
        let names: Vec<&str> = out.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["big", "mid", "Other (50)"]);
        assert_eq!(out[2].stats.working_set, 50);
    }

    #[test]
    fn unused_share_is_cut_off_the_longer_side() {
        let wide = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 400.0));
        let (apps, free) = split_unused(wide, 0.25);
        assert_eq!(apps, Rect::from_min_max(pos2(0.0, 0.0), pos2(750.0, 400.0)));
        assert_eq!(free, Some(Rect::from_min_max(pos2(750.0, 0.0), pos2(1000.0, 400.0))));
        let (apps, free) = split_unused(Rect::from_min_size(Pos2::ZERO, vec2(100.0, 400.0)), 0.5);
        assert_eq!(apps.height(), 200.0);
        assert_eq!(free.unwrap().min.y, 200.0);
        // Nothing free, or too thin to see; and everything free.
        assert_eq!(split_unused(wide, 0.0), (wide, None));
        assert_eq!(split_unused(wide, 0.001), (wide, None));
        assert_eq!(split_unused(wide, 1.0).1, Some(wide));
    }

    #[test]
    fn unused_part_of_each_metric() {
        const GB: u64 = 1 << 30;
        let c = Capacity { memory: (12 * GB, 16 * GB), cpu: Some(30.0), gpu: Some(0.0), gpu_memory: (0, 0) };
        let share = |m: Metric| m.unused(&c).map(|u| u.share);
        assert_eq!(share(Metric::Memory), Some(0.25));
        assert_eq!(share(Metric::Cpu), Some(0.7));
        assert_eq!(share(Metric::Gpu), Some(1.0));
        assert_eq!(share(Metric::GpuMemory), None, "unknown size");
        assert_eq!(share(Metric::Disk), None, "no capacity");
        assert_eq!(Metric::Cpu.unused(&Capacity::default()), None, "nothing sampled yet");
    }

    #[test]
    fn unused_tile_needs_the_setting_and_the_whole_system() {
        let capacity = Capacity { memory: (3, 4), ..Default::default() };
        let size = vec2(400.0, 100.0);
        let has_unused = |map: &mut Treemap| {
            map.rebuild(size, &[]);
            map.tiles.iter().any(|t| t.key == TileKey::Unused)
        };
        let mut map = Treemap::default();
        map.set_groups(Vec::new(), Some(capacity));
        assert!(!has_unused(&mut map), "off by default");
        map.set_show_unused(true);
        assert!(has_unused(&mut map), "takes effect without new data");
        assert_eq!(map.sprites.last().unwrap().to, Rect::from_min_max(pos2(300.0, 0.0), pos2(400.0, 100.0)));
        map.set_groups(Vec::new(), None);
        assert!(!has_unused(&mut map), "filtered");
    }

    #[test]
    fn either_button_picks_an_app_tile_but_not_the_unused_one() {
        let procs = [ProcessInfo { pid: 7, name: "a.exe".into(), working_set: 100, ..Default::default() }];
        let snap = Snapshot { processes: Arc::new(procs.to_vec()), ..Default::default() };
        let groups = crate::view::ViewState::default().app_groups(&snap);
        let app = RowId::Group(groups[0].key.clone());
        let mut map = Treemap::default();
        map.set_show_unused(true);
        map.set_groups(groups, Some(Capacity { memory: (1, 2), ..Default::default() }));
        assert_eq!(map.group_members("name:a.exe"), [0]);

        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 400.0));
        let mut frame = |events: Vec<egui::Event>, selected: Option<&RowId>| {
            let mut out = None;
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| out = Some(map.ui(ui, &procs, selected)));
            });
            (out.unwrap().picked, map.shows_selection())
        };
        let mut click = |pos: Pos2, button: PointerButton| {
            let press = |pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
            frame(vec![egui::Event::PointerMoved(pos)], None);
            frame(vec![press(true)], None);
            frame(vec![press(false)], None).0
        };
        // The app has the left half, unused memory the right.
        for button in [PointerButton::Primary, PointerButton::Secondary] {
            assert_eq!(click(pos2(100.0, 200.0), button), Some(app.clone()));
            assert_eq!(click(pos2(700.0, 200.0), button), None);
        }
        assert!(!frame(Vec::new(), None).1);
        assert!(frame(Vec::new(), Some(&app)).1);
        assert!(!frame(Vec::new(), Some(&RowId::Group("gone".into()))).1);
    }

    #[test]
    fn heat_is_clamped_and_monotonic() {
        let cpu = |c: f32| Metric::Cpu.heat(&Stats { cpu_percent: c, ..Default::default() });
        assert_eq!(cpu(0.0), 0.0);
        assert!(cpu(1.0) < cpu(10.0));
        assert_eq!(cpu(100.0), 1.0);
        assert_eq!(Metric::Disk.heat(&Stats::default()), 0.0);
    }
}
