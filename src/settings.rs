//! User settings, stored as `key=value` lines in
//! `%APPDATA%\FastTaskManager\settings.ini`, and the Settings window.
//!
//! Hand-parsed to avoid a serde format for a flat file. Unknown keys and bad
//! values are ignored, so an old or hand-edited file never stops the app from
//! starting. The window layout is saved separately (`layout.rs`).
//!
//! The shell applies changes to egui, the sampler, the window and the treemap
//! only when they differ from what it last applied, so nothing here runs per
//! frame.

use std::fs;
use std::path::PathBuf;

use eframe::egui::{self, vec2, Color32, FontId, Rect};

use crate::treemap::{self, Metric, DEFAULT_GRADIENT};
use crate::view::{Sort, SortColumn, ViewMode};

pub const INTERVALS_MS: [u64; 5] = [250, 500, 1000, 2000, 5000];
const UI_SCALES: [f32; 8] = [0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];
const DEFAULT_ACCENT: [u8; 3] = [0, 92, 128];
const MAX_STOPS: usize = 8;

const GRADIENTS: [(&str, &[[u8; 3]]); 4] = [
    ("Default", &DEFAULT_GRADIENT),
    ("Viridis", &[[68, 1, 84], [59, 82, 139], [33, 145, 140], [94, 201, 98], [253, 231, 37]]),
    ("Fire", &[[40, 40, 56], [128, 32, 40], [208, 72, 32], [240, 160, 48], [250, 225, 120]]),
    ("Gray", &[[56, 60, 68], [200, 204, 212]]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    System,
    Dark,
    Light,
}

impl Theme {
    fn id(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        [Self::System, Self::Dark, Self::Light].into_iter().find(|t| t.id() == id)
    }
}

/// A Processes table column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableColumn {
    Name,
    Pid,
    ParentPid,
    Cpu,
    /// 5-minute CPU sparkline; only shown in Apps mode.
    CpuHistory,
    WorkingSet,
    Private,
    DiskRead,
    DiskWrite,
    /// Collected only while shown.
    Gpu,
    GpuMemory,
    /// Collected only while shown and elevated.
    Network,
    Started,
    Path,
}

impl TableColumn {
    pub const ALL: [TableColumn; 14] = [
        Self::Name,
        Self::Pid,
        Self::ParentPid,
        Self::Cpu,
        Self::CpuHistory,
        Self::WorkingSet,
        Self::Private,
        Self::DiskRead,
        Self::DiskWrite,
        Self::Gpu,
        Self::GpuMemory,
        Self::Network,
        Self::Started,
        Self::Path,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Pid => "PID",
            Self::ParentPid => "PPID",
            Self::Cpu => "CPU %",
            Self::CpuHistory => "CPU history",
            Self::WorkingSet => "Working set",
            Self::Private => "Private",
            Self::DiskRead => "Disk read",
            Self::DiskWrite => "Disk write",
            Self::Gpu => "GPU %",
            Self::GpuMemory => "GPU memory",
            Self::Network => "Network",
            Self::Started => "Running for",
            Self::Path => "Path",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Pid => "pid",
            Self::ParentPid => "ppid",
            Self::Cpu => "cpu",
            Self::CpuHistory => "cpu_history",
            Self::WorkingSet => "working_set",
            Self::Private => "private",
            Self::DiskRead => "disk_read",
            Self::DiskWrite => "disk_write",
            Self::Gpu => "gpu",
            Self::GpuMemory => "gpu_memory",
            Self::Network => "network",
            Self::Started => "started",
            Self::Path => "path",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }

    /// Whether a new install shows it. GPU and network data cost extra
    /// collection, so they start hidden (header right-click adds them).
    fn default_visible(self) -> bool {
        !matches!(self, Self::Gpu | Self::GpuMemory | Self::Network)
    }

    pub fn sort(self) -> Option<SortColumn> {
        Some(match self {
            Self::Name => SortColumn::Name,
            Self::Pid => SortColumn::Pid,
            Self::ParentPid => SortColumn::ParentPid,
            Self::Cpu => SortColumn::Cpu,
            Self::CpuHistory => return None,
            Self::WorkingSet => SortColumn::WorkingSet,
            Self::Private => SortColumn::Private,
            Self::DiskRead => SortColumn::DiskRead,
            Self::DiskWrite => SortColumn::DiskWrite,
            Self::Gpu => SortColumn::Gpu,
            Self::GpuMemory => SortColumn::GpuMemory,
            Self::Network => SortColumn::Network,
            Self::Started => SortColumn::Started,
            Self::Path => SortColumn::Path,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColumnSetting {
    pub column: TableColumn,
    pub visible: bool,
}

pub fn default_columns() -> Vec<ColumnSetting> {
    TableColumn::ALL
        .iter()
        .map(|&column| ColumnSetting { column, visible: column.default_visible() })
        .collect()
}

/// Each column exactly once (columns added in a later version show up right
/// after the nearest earlier column that is present); Name always visible.
pub fn normalize_columns(columns: &mut Vec<ColumnSetting>) {
    let mut seen = Vec::new();
    columns.retain(|c| {
        let new = !seen.contains(&c.column);
        seen.push(c.column);
        new
    });
    for (i, &column) in TableColumn::ALL.iter().enumerate() {
        if !seen.contains(&column) {
            let at = TableColumn::ALL[..i]
                .iter()
                .rev()
                .find_map(|prev| columns.iter().position(|c| c.column == *prev))
                .map_or(0, |p| p + 1);
            columns.insert(at, ColumnSetting { column, visible: column.default_visible() });
        }
    }
    for c in columns.iter_mut() {
        c.visible |= c.column == TableColumn::Name;
    }
}

pub fn is_visible(columns: &[ColumnSetting], column: TableColumn) -> bool {
    columns.iter().any(|c| c.column == column && c.visible)
}

/// Everything that goes into the egui style.
#[derive(Clone, Debug, PartialEq)]
pub struct Appearance {
    pub theme: Theme,
    /// Selection, links and progress bars.
    pub accent: [u8; 3],
    /// Text size relative to egui's defaults.
    pub font_scale: f32,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            accent: DEFAULT_ACCENT,
            font_scale: 1.0,
        }
    }
}

impl Appearance {
    pub fn apply(&self, ctx: &egui::Context) {
        ctx.set_theme(match self.theme {
            Theme::System => egui::ThemePreference::System,
            Theme::Dark => egui::ThemePreference::Dark,
            Theme::Light => egui::ThemePreference::Light,
        });
        let [r, g, b] = self.accent;
        let accent = Color32::from_rgb(r, g, b);
        let on_accent = if luminance(accent) > 0.55 {
            Color32::from_gray(20)
        } else {
            Color32::from_gray(235)
        };
        let text_styles = egui::Style::default().text_styles;
        ctx.all_styles_mut(|style| {
            let mut visuals = if style.visuals.dark_mode {
                egui::Visuals::dark()
            } else {
                egui::Visuals::light()
            };
            visuals.selection.bg_fill = accent;
            visuals.selection.stroke.color = on_accent;
            visuals.hyperlink_color = accent;
            style.visuals = visuals;
            style.text_styles = text_styles
                .iter()
                .map(|(name, font)| (name.clone(), FontId::new(font.size * self.font_scale, font.family.clone())))
                .collect();
        });
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub always_on_top: bool,
    pub interval_ms: u64,
    pub window_width: f32,
    pub window_height: f32,
    /// Comma-separated column ids of the Details page.
    pub details_columns: String,
    /// Processes table columns in display order.
    pub columns: Vec<ColumnSetting>,
    pub appearance: Appearance,
    /// egui zoom factor; also changed with Ctrl +/-.
    pub ui_scale: f32,
    /// Treemap color scale stops, cool to hot.
    pub gradient: Vec<[u8; 3]>,
    /// Treemap metrics at startup.
    pub treemap_size: Metric,
    pub treemap_color: Metric,
    /// Unused capacity (free memory, idle CPU, ...) as a treemap tile.
    pub treemap_unused: bool,
    /// System graphs and totals above the panes.
    pub totals_bar: bool,
    /// GPU use and GPU memory graphs in the totals bar.
    pub gpu_graphs: bool,
    /// Global show/hide hotkey (`hotkey::LABEL`).
    pub hotkey: bool,
    /// Window size to return to when leaving the compact layout; set while
    /// it is active.
    pub compact_restore: Option<[f32; 2]>,
    /// The Processes table's mode and sort, restored at startup.
    pub view_mode: ViewMode,
    pub sort: Sort,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            always_on_top: false,
            interval_ms: 1000,
            window_width: 1200.0,
            window_height: 720.0,
            details_columns: crate::columns::to_ids(crate::columns::DEFAULT),
            columns: default_columns(),
            appearance: Appearance::default(),
            ui_scale: 1.0,
            gradient: DEFAULT_GRADIENT.to_vec(),
            treemap_size: Metric::Memory,
            treemap_color: Metric::Cpu,
            treemap_unused: false,
            totals_bar: true,
            gpu_graphs: true,
            hotkey: true,
            compact_restore: None,
            view_mode: ViewMode::Apps,
            sort: Sort { column: SortColumn::Cpu, descending: true },
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        path()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    /// Best effort: a settings file that can't be written is not worth an error.
    pub fn save(&self) {
        let Some(path) = path() else { return };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(path, self.to_text());
    }

    fn parse(text: &str) -> Self {
        let mut s = Self::default();
        // Older files: optional columns as flags, applied after `process_columns`.
        let mut legacy_gpu = None;
        let mut legacy_net = None;
        let mut columns_set = false;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            let flag = value == "1";
            match key.trim() {
                "always_on_top" => s.always_on_top = flag,
                "process_gpu" => legacy_gpu = Some(flag),
                "process_network" => legacy_net = Some(flag),
                "interval_ms" => {
                    if let Ok(ms) = value.parse::<u64>() {
                        s.interval_ms = ms.clamp(100, 60_000);
                    }
                }
                "window_width" => {
                    if let Ok(w) = value.parse::<f32>() {
                        s.window_width = w.clamp(240.0, 10_000.0);
                    }
                }
                "window_height" => {
                    if let Ok(h) = value.parse::<f32>() {
                        s.window_height = h.clamp(160.0, 10_000.0);
                    }
                }
                "details_columns" if !value.is_empty() => s.details_columns = value.to_owned(),
                "process_columns" if !value.is_empty() => {
                    s.columns = value
                        .split(',')
                        .filter_map(|id| {
                            let id = id.trim();
                            let (visible, id) = match id.strip_prefix('-') {
                                Some(rest) => (false, rest),
                                None => (true, id),
                            };
                            TableColumn::from_id(id).map(|column| ColumnSetting { column, visible })
                        })
                        .collect();
                    columns_set = true;
                }
                "theme" => {
                    if let Some(t) = Theme::from_id(value) {
                        s.appearance.theme = t;
                    }
                }
                "accent" => {
                    if let Some(c) = parse_color(value) {
                        s.appearance.accent = c;
                    }
                }
                "font_scale" => {
                    if let Ok(v) = value.parse::<f32>() {
                        s.appearance.font_scale = v;
                    }
                }
                "ui_scale" => {
                    if let Ok(v) = value.parse::<f32>() {
                        s.ui_scale = v;
                    }
                }
                "gradient" => {
                    let stops: Option<Vec<[u8; 3]>> = value.split(',').map(|c| parse_color(c.trim())).collect();
                    if let Some(stops) = stops {
                        s.gradient = stops;
                    }
                }
                "treemap_size" => {
                    if let Some(m) = Metric::from_id(value) {
                        s.treemap_size = m;
                    }
                }
                "treemap_color" => {
                    if let Some(m) = Metric::from_id(value) {
                        s.treemap_color = m;
                    }
                }
                "view_mode" => {
                    if let Some(m) = ViewMode::from_id(value) {
                        s.view_mode = m;
                    }
                }
                "sort" => {
                    // "cpu" or "-cpu" (descending)
                    let (descending, id) = match value.strip_prefix('-') {
                        Some(id) => (true, id),
                        None => (false, value),
                    };
                    if let Some(column) = SortColumn::from_id(id) {
                        s.sort = Sort { column, descending };
                    }
                }
                "treemap_unused" => s.treemap_unused = flag,
                "totals_bar" => s.totals_bar = flag,
                "gpu_graphs" => s.gpu_graphs = flag,
                "hotkey" => s.hotkey = flag,
                "compact_restore" => {
                    s.compact_restore = value
                        .split_once('x')
                        .and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?]));
                }
                _ => {}
            }
        }
        if !columns_set {
            for (column, flag) in [(TableColumn::Gpu, legacy_gpu), (TableColumn::Network, legacy_net)] {
                if let (Some(c), Some(visible)) = (s.columns.iter_mut().find(|c| c.column == column), flag) {
                    c.visible = visible;
                }
            }
        }
        s.normalize();
        s
    }

    /// Repairs values loaded from an older or hand-edited file.
    pub fn normalize(&mut self) {
        self.ui_scale = self.ui_scale.clamp(0.5, 3.0);
        self.appearance.font_scale = self.appearance.font_scale.clamp(0.7, 2.0);
        if !(2..=MAX_STOPS).contains(&self.gradient.len()) {
            self.gradient = DEFAULT_GRADIENT.to_vec();
        }
        normalize_columns(&mut self.columns);
    }

    fn to_text(&self) -> String {
        let flag = |b: bool| if b { "1" } else { "0" };
        let columns: Vec<String> = self
            .columns
            .iter()
            .map(|c| format!("{}{}", if c.visible { "" } else { "-" }, c.column.id()))
            .collect();
        let gradient: Vec<String> = self.gradient.iter().map(|&c| color_text(c)).collect();
        let mut text = format!(
            "always_on_top={}\ninterval_ms={}\nwindow_width={:.0}\nwindow_height={:.0}\ndetails_columns={}\n\
             process_columns={}\ntheme={}\naccent={}\nfont_scale={}\nui_scale={}\ngradient={}\n\
             treemap_size={}\ntreemap_color={}\ntreemap_unused={}\ntotals_bar={}\ngpu_graphs={}\nhotkey={}\nview_mode={}\nsort={}{}\n",
            flag(self.always_on_top),
            self.interval_ms,
            self.window_width,
            self.window_height,
            self.details_columns,
            columns.join(","),
            self.appearance.theme.id(),
            color_text(self.appearance.accent),
            self.appearance.font_scale,
            self.ui_scale,
            gradient.join(","),
            self.treemap_size.id(),
            self.treemap_color.id(),
            flag(self.treemap_unused),
            flag(self.totals_bar),
            flag(self.gpu_graphs),
            flag(self.hotkey),
            self.view_mode.id(),
            if self.sort.descending { "-" } else { "" },
            self.sort.column.id(),
        );
        if let Some([w, h]) = self.compact_restore {
            text.push_str(&format!("compact_restore={w:.0}x{h:.0}\n"));
        }
        text
    }
}

fn path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join("FastTaskManager").join("settings.ini"))
}

fn color_text([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn parse_color(s: &str) -> Option<[u8; 3]> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

pub fn interval_label(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{} s", ms / 1000)
    }
}

pub fn interval_combo(ui: &mut egui::Ui, id: &str, interval_ms: &mut u64) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(interval_label(*interval_ms))
        .show_ui(ui, |ui| {
            for ms in INTERVALS_MS {
                ui.selectable_value(interval_ms, ms, interval_label(ms));
            }
        });
}

fn luminance(c: Color32) -> f32 {
    (0.299 * f32::from(c.r()) + 0.587 * f32::from(c.g()) + 0.114 * f32::from(c.b())) / 255.0
}

/// The Settings window, kept inside `bounds` (below the menu bar, so the
/// menus stay usable in a small window). Edits `s` in place.
pub fn window(ctx: &egui::Context, bounds: Rect, open: &mut bool, s: &mut Settings, hotkey_label: &str) {
    egui::Window::new("Settings")
        .open(open)
        .collapsible(false)
        .constrain_to(bounds)
        .default_width(380.0_f32.min(bounds.width() - 24.0))
        .default_height(540.0_f32.min(bounds.height() - 24.0))
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                general(ui, s, hotkey_label);
                appearance(ui, s);
                treemap_settings(ui, s);
                columns(ui, &mut s.columns);
                ui.separator();
                if ui.button("Restore defaults").clicked() {
                    let size = (s.window_width, s.window_height, s.details_columns.clone());
                    *s = Settings::default();
                    (s.window_width, s.window_height, s.details_columns) = size;
                }
            });
        });
}

fn general(ui: &mut egui::Ui, s: &mut Settings, hotkey_label: &str) {
    egui::CollapsingHeader::new("General").default_open(true).show(ui, |ui| {
        egui::Grid::new("settings_general").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Refresh interval");
            interval_combo(ui, "settings_interval", &mut s.interval_ms);
            ui.end_row();
        });
        ui.checkbox(&mut s.totals_bar, "Show totals bar");
        ui.add_enabled(s.totals_bar, egui::Checkbox::new(&mut s.gpu_graphs, "GPU and GPU memory graphs in the totals bar"))
            .on_hover_text("Reading the GPU counters costs a little extra CPU on every refresh");
        ui.checkbox(&mut s.always_on_top, "Always on top");
        ui.checkbox(&mut s.hotkey, format!("Show/hide with {hotkey_label} (global hotkey)"));
    });
}

fn appearance(ui: &mut egui::Ui, s: &mut Settings) {
    egui::CollapsingHeader::new("Appearance").default_open(true).show(ui, |ui| {
        let a = &mut s.appearance;
        egui::Grid::new("settings_appearance").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Theme");
            ui.horizontal(|ui| {
                ui.selectable_value(&mut a.theme, Theme::System, "System");
                ui.selectable_value(&mut a.theme, Theme::Dark, "Dark");
                ui.selectable_value(&mut a.theme, Theme::Light, "Light");
            });
            ui.end_row();

            ui.label("Accent color");
            ui.horizontal(|ui| {
                ui.color_edit_button_srgb(&mut a.accent);
                if a.accent != DEFAULT_ACCENT && ui.small_button("Reset").clicked() {
                    a.accent = DEFAULT_ACCENT;
                }
            });
            ui.end_row();

            ui.label("Text size");
            ui.add(
                egui::Slider::new(&mut a.font_scale, 0.8..=1.6)
                    .step_by(0.05)
                    .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
            );
            ui.end_row();

            // A combo, not a slider: zooming while dragging moves the slider.
            ui.label("UI scale");
            egui::ComboBox::from_id_salt("settings_scale")
                .selected_text(format!("{:.0}%", s.ui_scale * 100.0))
                .show_ui(ui, |ui| {
                    for scale in UI_SCALES {
                        ui.selectable_value(&mut s.ui_scale, scale, format!("{:.0}%", scale * 100.0));
                    }
                })
                .response
                .on_hover_text("Also Ctrl + / Ctrl − / Ctrl 0");
            ui.end_row();
        });
    });
}

fn treemap_settings(ui: &mut egui::Ui, s: &mut Settings) {
    egui::CollapsingHeader::new("Treemap").default_open(true).show(ui, |ui| {
        egui::Grid::new("settings_treemap").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Default size");
            treemap::metric_combo(ui, "settings_tm_size", &mut s.treemap_size);
            ui.end_row();
            ui.label("Default color");
            treemap::metric_combo(ui, "settings_tm_color", &mut s.treemap_color);
            ui.end_row();

            ui.label("Gradient");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for stop in &mut s.gradient {
                    ui.color_edit_button_srgb(stop);
                }
                ui.add_space(6.0);
                if s.gradient.len() < MAX_STOPS && ui.small_button("+").on_hover_text("Add a color").clicked() {
                    let last = *s.gradient.last().unwrap_or(&[255, 255, 255]);
                    s.gradient.push(last);
                }
                if s.gradient.len() > 2 && ui.small_button("−").on_hover_text("Remove the last color").clicked() {
                    s.gradient.pop();
                }
            });
            ui.end_row();

            ui.label("");
            treemap::gradient_preview(ui, &s.gradient, vec2(200.0, 12.0));
            ui.end_row();

            ui.label("Presets");
            ui.horizontal_wrapped(|ui| {
                for (name, stops) in GRADIENTS {
                    if ui.selectable_label(s.gradient == stops, name).clicked() {
                        s.gradient = stops.to_vec();
                    }
                }
            });
            ui.end_row();
        });
        ui.checkbox(&mut s.treemap_unused, "Show unused resources as a tile").on_hover_text(
            "Free memory, idle CPU, idle GPU or free GPU memory, depending on the treemap's size metric.\n\
             Not shown for disk I/O, while filtering, or inside an app.",
        );
    });
}

/// Order and visibility of the Processes table columns.
fn columns(ui: &mut egui::Ui, columns: &mut [ColumnSetting]) {
    egui::CollapsingHeader::new("Processes table columns").default_open(true).show(ui, |ui| {
        let n = columns.len();
        let mut swap = None;
        for (i, c) in columns.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                if ui.add_enabled(i > 0, egui::Button::new("⏶").small()).on_hover_text("Move left").clicked() {
                    swap = Some(i - 1);
                }
                if ui.add_enabled(i + 1 < n, egui::Button::new("⏷").small()).on_hover_text("Move right").clicked() {
                    swap = Some(i);
                }
                column_checkbox(ui, c);
            });
        }
        if let Some(i) = swap {
            columns.swap(i, i + 1);
        }
    });
}

/// A column's visibility checkbox, with why it may be special.
pub fn column_checkbox(ui: &mut egui::Ui, c: &mut ColumnSetting) -> egui::Response {
    let name = c.column == TableColumn::Name;
    let checkbox = ui.add_enabled(!name, egui::Checkbox::new(&mut c.visible, c.column.label()));
    match c.column {
        TableColumn::Name => checkbox.on_disabled_hover_text("Always shown"),
        TableColumn::CpuHistory => checkbox.on_hover_text("The last 5 minutes; shown in Apps mode only"),
        TableColumn::Network => checkbox.on_hover_text("Per-process network traffic (needs administrator rights)"),
        TableColumn::Gpu | TableColumn::GpuMemory => checkbox.on_hover_text("Collected only while shown"),
        _ => checkbox,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let mut s = Settings {
            always_on_top: true,
            interval_ms: 2000,
            window_width: 1500.0,
            window_height: 900.0,
            details_columns: "name,pid,cpu".into(),
            appearance: Appearance {
                theme: Theme::Light,
                accent: [1, 2, 255],
                font_scale: 1.25,
            },
            ui_scale: 1.5,
            gradient: vec![[0, 0, 0], [255, 128, 7]],
            treemap_size: Metric::Cpu,
            treemap_color: Metric::GpuMemory,
            treemap_unused: true,
            totals_bar: false,
            gpu_graphs: false,
            hotkey: false,
            compact_restore: Some([800.0, 600.0]),
            view_mode: ViewMode::Tree,
            sort: Sort { column: SortColumn::GpuMemory, descending: false },
            ..Settings::default()
        };
        s.columns.swap(0, 3);
        s.columns[1].visible = false;
        s.columns[9].visible = true;
        assert_eq!(Settings::parse(&s.to_text()), s);
    }

    #[test]
    fn ignores_garbage() {
        let s = Settings::parse("nonsense\ninterval_ms=abc\nfoo=bar\ntheme=pink\naccent=#zz0000\ngradient=#000000\n");
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn old_files_keep_their_optional_columns() {
        let s = Settings::parse("process_gpu=1\nprocess_network=0\nshow_treemap=1\ndefault_page=disk\n");
        assert!(is_visible(&s.columns, TableColumn::Gpu));
        assert!(!is_visible(&s.columns, TableColumn::Network));
        assert!(!is_visible(&s.columns, TableColumn::GpuMemory));
    }

    #[test]
    fn normalize_repairs_columns() {
        use TableColumn::*;
        let mut columns = vec![
            ColumnSetting { column: Cpu, visible: true },
            ColumnSetting { column: Name, visible: false },
            ColumnSetting { column: Cpu, visible: false },
        ];
        normalize_columns(&mut columns);
        let order: Vec<TableColumn> = columns.iter().map(|c| c.column).collect();
        // Missing columns go after their predecessor in `TableColumn::ALL`.
        assert_eq!(
            order,
            [Cpu, CpuHistory, WorkingSet, Private, DiskRead, DiskWrite, Gpu, GpuMemory, Network, Started, Path, Name, Pid, ParentPid]
        );
        assert!(columns[11].visible, "Name is always visible");
        assert!(!columns[6].visible, "GPU starts hidden");
    }

    #[test]
    fn unknown_columns_are_dropped_and_missing_ones_added() {
        let s = Settings::parse("process_columns=path,-pid,bogus,name\n");
        assert_eq!(s.columns[0].column, TableColumn::Path);
        assert_eq!(s.columns.len(), TableColumn::ALL.len());
        assert!(!is_visible(&s.columns, TableColumn::Pid));
        assert!(is_visible(&s.columns, TableColumn::Cpu));
    }
}
