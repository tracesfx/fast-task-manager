//! The window shell: the menu bar and the totals bar (history graphs) on
//! top, then a dock of panes (`layout::Pane`) the user can rearrange,
//! resize, tab together, float and close; toasts in the bottom-right corner,
//! the Settings window and the Run new task dialog.
//!
//! Only visible panes do work. After drawing the dock the shell works out
//! which panes are visible (the active tab of each leaf), tells pages when
//! they are shown and hidden (so they can load or free their data), and
//! sends the sampler a new `Demand` when what they need changed.
//!
//! The UI never polls. It repaints only when egui receives input, when the
//! sampler publishes a new snapshot, when an action finishes, when a toast
//! is due to expire, or while a treemap transition is running.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui;
use egui_dock::{DockArea, DockState, Node, TabViewer};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::columns::{self, Source};
use crate::graphs;
use crate::history::History;
use crate::hotkey::{self, Hotkey};
use crate::layout::{self, Pane, Preset};
use crate::model::Snapshot;
use crate::pages::app_history::AppHistoryPage;
use crate::pages::details::DetailsPage;
use crate::pages::disk::DiskPage;
use crate::pages::performance::PerformancePage;
use crate::pages::processes::ProcessesPage;
use crate::pages::services::ServicesPage;
use crate::pages::startup::StartupPage;
use crate::pages::users::UsersPage;
use crate::pages::{top_apps, Nav};
use crate::sampler::{Demand, SamplerHandle};
use crate::settings::{self, Appearance, Settings, TableColumn};
use crate::shell;
use crate::format;
use crate::source::{NtSource, ProcessSource};
use crate::toasts::{Notifier, Toasts};
use crate::treemap::Metric;

const DEFAULT_SIZE: egui::Vec2 = egui::vec2(1200.0, 720.0);
const COMPACT_SIZE: egui::Vec2 = egui::vec2(320.0, 300.0);
/// Kept free of graphs in the totals bar, for the counts and the refresh
/// interval.
const TOTALS_TEXT_WIDTH: f32 = 470.0;

struct RunDialog {
    command: String,
    admin: bool,
    focus: bool,
}

/// Settings as last pushed to egui, the sampler, the window and the
/// treemap; `None` until the first frame applies them.
#[derive(Default)]
struct Applied {
    interval_ms: Option<u64>,
    appearance: Option<Appearance>,
    zoom: Option<f32>,
    on_top: Option<bool>,
    treemap: Option<(Metric, Metric)>,
    gradient: Option<Vec<[u8; 3]>>,
    unused: Option<bool>,
}

pub struct TaskManagerApp {
    sampler: SamplerHandle,
    snapshot: Arc<Snapshot>,
    history: Arc<Mutex<History>>,
    settings: Settings,
    /// What was last written to disk (window size aside), to save on change.
    saved: Settings,
    applied: Applied,
    show_settings: bool,
    dock: DockState<Pane>,
    /// Panes drawn last frame, for show/hide transitions.
    visible: Vec<Pane>,
    demand: Demand,
    elevated: bool,
    processes: ProcessesPage,
    performance: PerformancePage,
    details: DetailsPage,
    services: ServicesPage,
    disk: DiskPage,
    app_history: AppHistoryPage,
    startup: StartupPage,
    users: UsersPage,
    toasts: Toasts,
    run_dialog: Option<RunDialog>,
    /// The main window, for the hotkey.
    hwnd: Option<isize>,
    hotkey: Option<Hotkey>,
    /// Registering failed (another program or instance has it); not retried
    /// until the setting is switched off and on.
    hotkey_failed: bool,
    /// `FTM_FRAMES` repaint audit, if enabled.
    frames: Option<crate::frames::FrameLog>,
}

impl TaskManagerApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings: Settings,
        focus: Option<Pane>,
        elevated: bool,
        use_sysinfo: bool,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        let toasts = Toasts::new(&ctx);
        let mut dock = layout::load().unwrap_or_else(|| Preset::Default.dock());
        if let Some(pane) = focus {
            layout::open(&mut dock, pane);
        }

        let repaint_ctx = ctx.clone();
        let source = make_source(use_sysinfo, &toasts.notifier());
        // Nothing is visible yet: the first frame works out the demand.
        let demand = Demand::default();
        let sampler = SamplerHandle::spawn(
            source,
            Duration::from_millis(settings.interval_ms),
            demand,
            move || repaint_ctx.request_repaint(),
        );
        let details_columns = columns::from_ids(&settings.details_columns);
        let mut processes = ProcessesPage::new(toasts.notifier(), sampler.refresher(), elevated);
        processes.set_view_settings(settings.view_mode, settings.sort);
        let disk = DiskPage::new(toasts.notifier(), elevated);
        let details = DetailsPage::new(toasts.notifier(), sampler.refresher(), details_columns, elevated);
        let services = ServicesPage::new(toasts.notifier(), sampler.refresher());
        let startup = StartupPage::new(toasts.notifier(), elevated);
        let users = UsersPage::new(toasts.notifier(), sampler.refresher());
        let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => Some(h.hwnd.get()),
            _ => None,
        };
        Self {
            snapshot: sampler.latest(),
            history: sampler.history(),
            sampler,
            saved: settings.clone(),
            applied: Applied {
                interval_ms: Some(settings.interval_ms),
                ..Applied::default()
            },
            settings,
            show_settings: false,
            dock,
            visible: Vec::new(),
            demand,
            elevated,
            processes,
            performance: PerformancePage::new(),
            details,
            services,
            disk,
            app_history: AppHistoryPage::new(),
            startup,
            users,
            toasts,
            run_dialog: None,
            hwnd,
            hotkey: None,
            hotkey_failed: false,
            frames: crate::frames::FrameLog::from_env(),
        }
    }

    /// Tells pages they were shown or hidden since the last frame.
    fn update_visibility(&mut self, ctx: &egui::Context) {
        let now = layout::visible(&self.dock);
        if now == self.visible {
            return;
        }
        for &pane in self.visible.iter().filter(|p| !now.contains(p)) {
            match pane {
                Pane::Disk => self.disk.on_hide(),
                Pane::Startup => self.startup.on_hide(),
                Pane::AppHistory => self.app_history.on_hide(),
                _ => {}
            }
        }
        for &pane in now.iter().filter(|p| !self.visible.contains(p)) {
            match pane {
                Pane::Disk => self.disk.on_show(),
                Pane::Performance => self.performance.on_show(ctx),
                Pane::Services => self.services.on_show(),
                Pane::Startup => self.startup.on_show(),
                _ => {}
            }
        }
        self.visible = now;
        // The newly shown pane draws its data on the next frame.
        ctx.request_repaint();
    }

    /// Sends the sampler what the visible panes need, if that changed.
    fn update_demand(&mut self) {
        let v = |p: Pane| self.visible.contains(&p);
        let columns = &self.settings.columns;
        let table_net = v(Pane::Processes) && settings::is_visible(columns, TableColumn::Network);
        let demand = Demand {
            // The totals bar shows the process count and top apps; the
            // Performance page uses the list for compressed memory, Users
            // sums per-session usage.
            processes: self.settings.totals_bar
                || [Pane::Processes, Pane::Treemap, Pane::Performance, Pane::Details, Pane::Users, Pane::AppDetails, Pane::TopApps]
                    .into_iter()
                    .any(v),
            extras: v(Pane::Details) && self.details.wants(Source::Extras),
            gpu: (v(Pane::Details) && self.details.wants(Source::Gpu))
                || self.processes.wants_gpu(columns, v(Pane::Processes), v(Pane::Treemap)),
            gpu_totals: self.settings.totals_bar && self.settings.gpu_graphs,
            // Starting a trace session needs admin; without it the column
            // header offers a restart instead.
            net: self.elevated && (table_net || (v(Pane::Details) && self.details.wants(Source::Net))),
            performance: v(Pane::Performance),
            // Service Host names, "Go to service(s)", and the Services page.
            services: [Pane::Processes, Pane::Treemap, Pane::Details, Pane::Services, Pane::AppDetails]
                .into_iter()
                .any(v),
            services_live: v(Pane::Services),
            users: v(Pane::Users),
            app_history: v(Pane::AppHistory),
        };
        if demand != self.demand {
            self.demand = demand;
            self.sampler.set_demand(demand);
        }
    }

    /// Which pane gets the keyboard (Delete, Backspace, Ctrl+F): the one in
    /// the focused leaf, else the first visible of the table panes.
    fn keyboard_pane(&self) -> Option<Pane> {
        let focused = self.dock.focused_leaf().and_then(|(surface, node)| {
            match &self.dock.get_surface(surface)?.node_tree()?[node] {
                Node::Leaf { tabs, active, .. } => tabs.get(active.0).copied(),
                _ => None,
            }
        });
        focused.or_else(|| {
            [Pane::Processes, Pane::Details, Pane::Disk]
                .into_iter()
                .find(|p| self.visible.contains(p))
        })
    }

    /// Follows a request from a pane.
    fn navigate(&mut self, nav: Nav) {
        match nav {
            Nav::Details(pid) => {
                layout::open(&mut self.dock, Pane::Details);
                self.snapshot = self.sampler.latest();
                self.details.reveal(pid, &self.snapshot);
            }
            Nav::Services(pid) => {
                layout::open(&mut self.dock, Pane::Services);
                self.services.show_pid(pid);
            }
            Nav::AppDetails(key) => {
                self.processes.detail = Some(key);
                layout::open(&mut self.dock, Pane::AppDetails);
            }
            Nav::TogglePane(pane) => {
                if self.dock.find_tab(&pane).is_some() {
                    layout::close(&mut self.dock, pane);
                } else {
                    layout::open(&mut self.dock, pane);
                }
            }
        }
    }

    /// Switches to `preset`'s layout. The compact one also shrinks the window
    /// and keeps it on top; leaving it restores the window size.
    fn apply_preset(&mut self, preset: Preset, ctx: &egui::Context) {
        self.dock = preset.dock();
        let compact = preset == Preset::Compact;
        if compact && self.settings.compact_restore.is_none() {
            let size = ctx
                .input(|i| i.viewport().inner_rect)
                .map_or(DEFAULT_SIZE, |r| r.size());
            self.settings.compact_restore = Some(size.into());
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(COMPACT_SIZE));
        } else if !compact {
            if let Some(size) = self.settings.compact_restore.take() {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size.into()));
            }
        }
        self.settings.totals_bar = !compact;
        self.settings.always_on_top = compact;
        layout::save(&self.dock);
    }

    /// Pushes settings that changed since the last call to egui, the
    /// sampler, the window, the treemap and the hotkey. Returns whether
    /// anything was applied that needs another frame to show.
    fn apply_settings(&mut self, ctx: &egui::Context) -> bool {
        let s = &mut self.settings;
        let a = &mut self.applied;
        let mut changed = false;

        if a.interval_ms != Some(s.interval_ms) {
            self.sampler.set_interval(Duration::from_millis(s.interval_ms));
            a.interval_ms = Some(s.interval_ms);
        }
        if a.appearance.as_ref() != Some(&s.appearance) {
            s.appearance.apply(ctx);
            a.appearance = Some(s.appearance.clone());
            changed = true;
        }
        // A changed setting wins; otherwise pick up Ctrl +/- zooming, which
        // takes effect at the start of the next frame.
        let zoom = ctx.zoom_factor();
        if a.zoom != Some(s.ui_scale) {
            ctx.set_zoom_factor(s.ui_scale);
            a.zoom = Some(s.ui_scale);
            changed = true;
        } else if zoom != s.ui_scale {
            s.ui_scale = zoom;
            a.zoom = Some(zoom);
        }
        if a.on_top != Some(s.always_on_top) {
            apply_always_on_top(ctx, s.always_on_top);
            a.on_top = Some(s.always_on_top);
        }
        // Defaults: applied at startup and when edited in Settings; the
        // treemap's own controls change only the current view.
        let metrics = (s.treemap_size, s.treemap_color);
        if a.treemap != Some(metrics) {
            self.processes.treemap.set_metrics(metrics.0, metrics.1);
            a.treemap = Some(metrics);
            changed = true;
        }
        if a.gradient.as_ref() != Some(&s.gradient) {
            self.processes.treemap.set_gradient(&s.gradient);
            a.gradient = Some(s.gradient.clone());
            changed = true;
        }
        if a.unused != Some(s.treemap_unused) {
            self.processes.treemap.set_show_unused(s.treemap_unused);
            a.unused = Some(s.treemap_unused);
            changed = true;
        }

        if !s.hotkey {
            self.hotkey = None;
            self.hotkey_failed = false;
        } else if self.hotkey.is_none() && !self.hotkey_failed {
            let result = self
                .hwnd
                .ok_or_else(|| "No window handle for the global hotkey".to_owned())
                .and_then(Hotkey::register);
            match result {
                Ok(hotkey) => self.hotkey = Some(hotkey),
                Err(message) => {
                    // Kept on in the settings: another instance may own it.
                    self.hotkey_failed = true;
                    self.toasts.notifier().error(message);
                    changed = true;
                }
            }
        }
        changed
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) -> Option<Preset> {
        let mut preset = None;
        egui::menu::bar(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Run new task…").clicked() {
                    self.run_dialog = Some(RunDialog {
                        command: String::new(),
                        admin: self.elevated,
                        focus: true,
                    });
                    ui.close_menu();
                }
                if !self.elevated && ui.button("Restart as administrator").clicked() {
                    let pane = self.keyboard_pane().unwrap_or(Pane::Processes);
                    relaunch_elevated(&self.toasts.notifier(), pane);
                    ui.close_menu();
                }
                ui.separator();
                if ui.button("Exit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("View", |ui| {
                ui.weak("Panes (drag tabs to rearrange)");
                for pane in Pane::ALL {
                    let mut open = self.dock.find_tab(&pane).is_some();
                    if ui.checkbox(&mut open, pane.title()).changed() {
                        if open {
                            layout::open(&mut self.dock, pane);
                        } else {
                            layout::close(&mut self.dock, pane);
                        }
                    }
                }
                ui.separator();
                ui.checkbox(&mut self.settings.totals_bar, "Totals bar");
                ui.checkbox(&mut self.settings.always_on_top, "Always on top");
                if let (Some(_), Some(hwnd)) = (&self.hotkey, self.hwnd) {
                    ui.separator();
                    if ui.button(format!("Hide window ({})", hotkey::LABEL)).clicked() {
                        ui.close_menu();
                        hotkey::hide(hwnd);
                    }
                }
            });
            ui.menu_button("Layout", |ui| {
                for p in Preset::ALL {
                    if ui.button(p.label()).on_hover_text(p.description()).clicked() {
                        preset = Some(p);
                        ui.close_menu();
                    }
                }
                ui.separator();
                if ui.button("Reset layout").clicked() {
                    preset = Some(Preset::Default);
                    ui.close_menu();
                }
                ui.separator();
                ui.weak("Drag a tab onto another pane's edge to split,\nor out of the window to float it.");
            });
            if ui.button("Settings…").clicked() {
                self.show_settings = !self.show_settings;
            }
            if self.elevated {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.weak("Administrator");
                });
            }
        });
        preset
    }

    fn totals_bar(&mut self, ui: &mut egui::Ui, history: &History) {
        let snap = &self.snapshot;
        let sys = &snap.system;
        ui.horizontal(|ui| {
            let width = ui.available_width() - TOTALS_TEXT_WIDTH;
            graphs::totals(ui, history, sys.total_memory, self.settings.gpu_graphs, width);
            ui.separator();
            ui.vertical(|ui| {
                if sys.threads > 0 {
                    ui.label(format!(
                        "{} processes  ·  {} threads  ·  {} handles",
                        format::count(snap.processes.len() as u64),
                        format::count(u64::from(sys.threads)),
                        format::count(u64::from(sys.handles))
                    ));
                } else {
                    ui.label(format!("{} processes", snap.processes.len()));
                }
                if sys.commit_limit > 0 {
                    ui.label(format!(
                        "Committed {} / {}",
                        format::bytes(sys.commit_total),
                        format::bytes(sys.commit_limit)
                    ))
                    .on_hover_text(format!(
                        "Cached {}  ·  Paged pool {}  ·  Non-paged pool {}",
                        format::bytes(sys.cached),
                        format::bytes(sys.paged_pool),
                        format::bytes(sys.nonpaged_pool)
                    ));
                }
                ui.weak(format!("sample took {:.1} ms", snap.sample_cost.as_secs_f64() * 1000.0));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                settings::interval_combo(ui, "interval", &mut self.settings.interval_ms);
                ui.label("Refresh:");
            });
        });
    }

    fn run_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.run_dialog else { return };
        let mut run = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("run_task")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Run new task");
            ui.label("Type the name of a program, folder, document or website, and Windows will open it.");
            ui.add_space(6.0);
            let edit = ui.add(
                egui::TextEdit::singleline(&mut dialog.command)
                    .hint_text("e.g. notepad, %TEMP%, https://example.com")
                    .desired_width(f32::INFINITY),
            );
            if std::mem::take(&mut dialog.focus) {
                edit.request_focus();
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                run = true;
            }
            ui.add_enabled_ui(!self.elevated, |ui| {
                ui.checkbox(&mut dialog.admin, "Create this task with administrative privileges");
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() {
                    run = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if run && !dialog.command.trim().is_empty() {
            let command = expand_env(dialog.command.trim());
            let admin = dialog.admin && !self.elevated;
            let notifier = self.toasts.notifier();
            thread::Builder::new()
                .name("run-task".into())
                .spawn(move || {
                    if let Err(e) = shell::run_task(&command, admin) {
                        if e != "Cancelled." {
                            notifier.error(e);
                        }
                    }
                })
                .expect("failed to spawn thread");
            self.run_dialog = None;
        } else if cancel || modal.should_close() {
            self.run_dialog = None;
        }
    }

    /// Ctrl+Tab / Ctrl+Shift+Tab: the next / previous tab of the focused
    /// pane group (or of the group holding the Processes pane).
    fn shortcuts(&mut self, ctx: &egui::Context) {
        let (next, prev) = ctx.input_mut(|i| {
            let prev = i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                egui::Key::Tab,
            ));
            let next = i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::Tab));
            (next, prev)
        });
        if !next && !prev {
            return;
        }
        let leaf = self
            .dock
            .focused_leaf()
            .or_else(|| self.dock.find_tab(&Pane::Processes).map(|(s, n, _)| (s, n)));
        let Some((surface, node)) = leaf else { return };
        let Some(tree) = self.dock.get_surface_mut(surface).and_then(|s| s.node_tree_mut()) else {
            return;
        };
        if let Node::Leaf { tabs, active, .. } = &mut tree[node] {
            let n = tabs.len().max(1);
            active.0 = if next { (active.0 + 1) % n } else { (active.0 + n - 1) % n };
        }
    }

    /// Saves settings that changed (the window size alone is saved on exit).
    fn save_if_changed(&mut self) {
        let mut current = self.settings.clone();
        current.window_width = self.saved.window_width;
        current.window_height = self.saved.window_height;
        if current != self.saved {
            self.settings.save();
            self.saved = self.settings.clone();
        }
    }
}

/// Draws the panes of the dock.
struct Panes<'a> {
    app: &'a mut TaskManagerApp,
    history: &'a History,
    treemap_open: bool,
    keys: Option<Pane>,
    navs: Vec<Nav>,
}

impl TabViewer for Panes<'_> {
    type Tab = Pane;

    fn title(&mut self, pane: &mut Pane) -> egui::WidgetText {
        pane.title().into()
    }

    fn id(&mut self, pane: &mut Pane) -> egui::Id {
        egui::Id::new(("pane", *pane))
    }

    /// Tables, treemaps and pages fill their pane and scroll themselves.
    fn scroll_bars(&self, pane: &Pane) -> [bool; 2] {
        match pane {
            Pane::AppDetails | Pane::TopApps => [false, true],
            _ => [false, false],
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, pane: &mut Pane) {
        profile_scope!("pane");
        let app = &mut *self.app;
        let snapshot = Arc::clone(&app.snapshot);
        match *pane {
            Pane::Processes => {
                app.processes.keys = self.keys == Some(Pane::Processes);
                app.processes
                    .table_ui(ui, &mut app.settings.columns, self.history, self.treemap_open);
            }
            Pane::Treemap => {
                app.processes.treemap_keys = self.keys == Some(Pane::Treemap);
                app.processes.treemap_ui(ui);
            }
            Pane::AppDetails => app.processes.details_ui(ui, self.history),
            Pane::TopApps => self.navs.extend(top_apps::ui(ui, &snapshot, self.history)),
            Pane::Performance => app.performance.ui(ui, &snapshot),
            Pane::Details => {
                app.details.keys = self.keys == Some(Pane::Details);
                app.details.ui(ui, &snapshot);
                if std::mem::take(&mut app.details.columns_changed) {
                    app.settings.details_columns = columns::to_ids(&app.details.columns);
                }
            }
            Pane::Services => app.services.ui(ui, &snapshot),
            Pane::Disk => {
                app.disk.keys = self.keys == Some(Pane::Disk);
                app.disk.ui(ui);
            }
            Pane::Startup => app.startup.ui(ui),
            Pane::Users => app.users.ui(ui, &snapshot),
            Pane::AppHistory => {
                app.app_history.ui(ui, &snapshot);
                if std::mem::take(&mut app.app_history.clear_requested) {
                    app.sampler.clear_app_history();
                    app.sampler.refresher().refresh_now();
                }
            }
        }
    }
}

impl eframe::App for TaskManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        profile_scope!("update");
        if let Some(log) = &mut self.frames {
            let ids: Vec<&str> = self.visible.iter().map(|p| p.id()).collect();
            log.frame(ctx, &ids.join("+"));
        }
        self.shortcuts(ctx);
        self.snapshot = self.sampler.latest();

        // Held for this frame only; the sampler waits on it just to append.
        let history = Arc::clone(&self.history);
        let history = history.lock().unwrap();

        let menu = egui::TopBottomPanel::top("menu").show(ctx, |ui| self.menu_bar(ui));
        let preset = menu.inner;
        let below_menu = ctx.screen_rect().with_min_y(menu.response.rect.max.y);
        if self.settings.totals_bar {
            egui::TopBottomPanel::top("totals").show(ctx, |ui| {
                profile_scope!("totals bar");
                ui.add_space(4.0);
                self.totals_bar(ui, &history);
                ui.add_space(4.0);
            });
        }

        // Pages shown by last frame's clicks or a "Go to" load before drawing.
        self.update_visibility(ctx);

        // Before any pane draws: the table, treemap and App details share it.
        let snapshot = Arc::clone(&self.snapshot);
        self.processes.refresh(&snapshot);

        let keys = self.keyboard_pane();
        let treemap_open = self.dock.find_tab(&Pane::Treemap).is_some();
        let mut dock = std::mem::replace(&mut self.dock, DockState::new(Vec::new()));
        let mut panes = Panes {
            app: self,
            history: &history,
            treemap_open,
            keys,
            navs: Vec::new(),
        };
        {
            profile_scope!("dock");
            DockArea::new(&mut dock)
                .show_add_buttons(false)
                .show_leaf_collapse_buttons(false)
                .show(ctx, &mut panes);
        }
        let mut navs = panes.navs;
        self.dock = dock;
        drop(history);

        navs.extend(
            [
                self.processes.nav.take(),
                self.details.nav.take(),
                self.services.nav.take(),
                self.users.nav.take(),
            ]
            .into_iter()
            .flatten(),
        );
        for nav in navs {
            self.navigate(nav);
            ctx.request_repaint();
        }

        settings::window(ctx, below_menu, &mut self.show_settings, &mut self.settings, hotkey::LABEL);
        if let Some(preset) = preset {
            self.apply_preset(preset, ctx);
        }

        self.update_visibility(ctx);
        self.update_demand();
        if self.apply_settings(ctx) {
            ctx.request_repaint();
        }
        self.run_dialog(ctx);
        self.toasts.show(ctx);

        (self.settings.view_mode, self.settings.sort) = self.processes.view_settings();
        // Remembered for the next start; saved on exit.
        if let Some(r) = ctx.input(|i| i.viewport().inner_rect) {
            self.settings.window_width = r.width();
            self.settings.window_height = r.height();
        }
        self.save_if_changed();
    }
}

impl Drop for TaskManagerApp {
    fn drop(&mut self) {
        self.settings.save();
        layout::save(&self.dock);
    }
}

/// The native backend, or sysinfo with `--sysinfo` when built with feature
/// `sysinfo` (for comparisons).
fn make_source(use_sysinfo: bool, notifier: &Notifier) -> Box<dyn ProcessSource> {
    #[cfg(feature = "sysinfo")]
    if use_sysinfo {
        return Box::new(crate::source::SysinfoSource::new());
    }
    if use_sysinfo {
        notifier.error("--sysinfo needs a build with feature \"sysinfo\"; using the native backend.");
    }
    Box::new(NtSource::new())
}

pub fn apply_always_on_top(ctx: &egui::Context, on: bool) {
    let level = if on {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    };
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
}

/// Starts an elevated copy of the app (after the UAC prompt) and closes this
/// one, which saves the layout first; the new one brings `pane` forward.
/// Does nothing if the user declines.
pub fn relaunch_elevated(notifier: &Notifier, pane: Pane) {
    let notifier = notifier.clone();
    thread::Builder::new()
        .name("relaunch".into())
        .spawn(move || match shell::relaunch_elevated(&format!("--page {}", pane.id())) {
            Ok(()) => notifier.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
            Err(e) if e == "Cancelled." => {}
            Err(e) => notifier.error(format!("Could not restart as administrator: {e}")),
        })
        .expect("failed to spawn thread");
}

/// Expands `%VAR%` references, as the Run dialog does.
pub fn expand_env(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::expand_env;

    #[test]
    fn expands_known_variables_only() {
        std::env::set_var("FTM_TEST_VAR", "X");
        assert_eq!(expand_env("a%FTM_TEST_VAR%b"), "aXb");
        assert_eq!(expand_env("%FTM_NOT_SET_123%"), "%FTM_NOT_SET_123%");
        assert_eq!(expand_env("100% sure"), "100% sure");
        assert_eq!(expand_env("%%"), "%%");
    }
}
