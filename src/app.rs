//! The window shell: menu bar and page tabs on top, the current page below,
//! toasts in the bottom-right corner, and the Run new task dialog.
//!
//! Only the visible page does work. Switching pages updates the sampler's
//! `Demand` (so hidden pages cost no polling) and lets pages free their data.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use eframe::egui;

use crate::columns::{self, Source};
use crate::model::Snapshot;
use crate::pages::app_history::AppHistoryPage;
use crate::pages::details::DetailsPage;
use crate::pages::disk::DiskPage;
use crate::pages::performance::PerformancePage;
use crate::pages::processes::ProcessesPage;
use crate::pages::services::ServicesPage;
use crate::pages::startup::StartupPage;
use crate::pages::users::UsersPage;
use crate::pages::{Nav, Page};
use crate::sampler::{Demand, SamplerHandle};
use crate::settings::Settings;
use crate::shell;
use crate::source::{NtSource, ProcessSource, SysinfoSource};
use crate::toasts::{Notifier, Toasts};

struct RunDialog {
    command: String,
    admin: bool,
    focus: bool,
}

pub struct TaskManagerApp {
    sampler: SamplerHandle,
    snapshot: Arc<Snapshot>,
    settings: Settings,
    page: Page,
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
    /// `FTM_FRAMES` repaint audit, if enabled.
    frames: Option<crate::frames::FrameLog>,
}

impl TaskManagerApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings: Settings,
        page: Page,
        elevated: bool,
        use_sysinfo: bool,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        let toasts = Toasts::new(&ctx);
        let details_columns = columns::from_ids(&settings.details_columns);
        let shows = |s: Source| details_columns.iter().any(|&c| columns::def(c).source == s);
        let columns_shown = ColumnsShown {
            details_extras: shows(Source::Extras),
            details_gpu: shows(Source::Gpu),
            details_net: shows(Source::Net),
            process_gpu: settings.process_gpu,
            process_net: settings.process_network,
        };
        let demand = demand_for(page, columns_shown, elevated);
        let repaint_ctx = ctx.clone();
        let source: Box<dyn ProcessSource> = if use_sysinfo {
            Box::new(SysinfoSource::new())
        } else {
            Box::new(NtSource::new())
        };
        let sampler = SamplerHandle::spawn(
            source,
            Duration::from_millis(settings.interval_ms),
            demand,
            move || repaint_ctx.request_repaint(),
        );
        let processes = ProcessesPage::new(
            toasts.notifier(),
            sampler.refresher(),
            settings.show_treemap,
            (settings.process_gpu, settings.process_network),
            elevated,
        );
        let mut disk = DiskPage::new(toasts.notifier(), elevated);
        let mut performance = PerformancePage::new();
        let details = DetailsPage::new(toasts.notifier(), sampler.refresher(), details_columns, elevated);
        let mut services = ServicesPage::new(toasts.notifier(), sampler.refresher());
        let mut startup = StartupPage::new(toasts.notifier(), elevated);
        let users = UsersPage::new(toasts.notifier(), sampler.refresher());
        match page {
            Page::Disk => disk.on_show(),
            Page::Performance => performance.on_show(&ctx),
            Page::Services => services.on_show(),
            Page::Startup => startup.on_show(),
            Page::Processes | Page::Details | Page::AppHistory | Page::Users => {}
        }
        Self {
            snapshot: sampler.latest(),
            sampler,
            settings,
            page,
            demand,
            elevated,
            processes,
            performance,
            details,
            services,
            disk,
            app_history: AppHistoryPage::new(),
            startup,
            users,
            toasts,
            run_dialog: None,
            frames: crate::frames::FrameLog::from_env(),
        }
    }

    fn switch_to(&mut self, page: Page) {
        if page == self.page {
            return;
        }
        match self.page {
            Page::Disk => self.disk.on_hide(),
            Page::Startup => self.startup.on_hide(),
            Page::AppHistory => self.app_history.on_hide(),
            _ => {}
        }
        self.page = page;
        match page {
            Page::Disk => self.disk.on_show(),
            Page::Performance => self.performance.on_show(&self.toasts.notifier().ctx().clone()),
            Page::Services => self.services.on_show(),
            Page::Startup => self.startup.on_show(),
            Page::Processes | Page::Details | Page::AppHistory | Page::Users => {}
        }
        self.update_demand();
    }

    /// Sends the sampler what the visible page needs, if that changed.
    fn update_demand(&mut self) {
        let shown = ColumnsShown {
            details_extras: self.details.wants(Source::Extras),
            details_gpu: self.details.wants(Source::Gpu),
            details_net: self.details.wants(Source::Net),
            process_gpu: self.processes.show_gpu,
            process_net: self.processes.show_network,
        };
        let demand = demand_for(self.page, shown, self.elevated);
        if demand != self.demand {
            self.demand = demand;
            self.sampler.set_demand(demand);
        }
    }

    /// Follows a "Go to details / service(s)" request from a page.
    fn navigate(&mut self, nav: Nav) {
        match nav {
            Nav::Details(pid) => {
                self.switch_to(Page::Details);
                self.snapshot = self.sampler.latest();
                self.details.reveal(pid, &self.snapshot);
            }
            Nav::Services(pid) => {
                self.switch_to(Page::Services);
                self.services.show_pid(pid);
            }
        }
    }

    fn nav_bar(&mut self, ui: &mut egui::Ui) {
        let mut switch = None;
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
                    relaunch_elevated(&self.toasts.notifier(), self.page);
                    ui.close_menu();
                }
                ui.separator();
                if ui.button("Exit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Options", |ui| {
                if ui.checkbox(&mut self.settings.always_on_top, "Always on top").changed() {
                    apply_always_on_top(ui.ctx(), self.settings.always_on_top);
                    self.settings.save();
                }
                ui.menu_button("Default page", |ui| {
                    for page in Page::ALL {
                        if ui
                            .radio_value(&mut self.settings.default_page, page, page.label())
                            .clicked()
                        {
                            self.settings.save();
                            ui.close_menu();
                        }
                    }
                });
            });
            ui.separator();
            for page in Page::ALL {
                if ui.selectable_label(self.page == page, page.label()).clicked() {
                    switch = Some(page);
                }
            }
            if self.elevated {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.weak("Administrator");
                });
            }
        });
        if let Some(page) = switch {
            self.switch_to(page);
        }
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

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let (next, prev) = ctx.input_mut(|i| {
            let prev = i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                egui::Key::Tab,
            ));
            let next = i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::Tab));
            (next, prev)
        });
        if next {
            self.switch_to(self.page.next());
        } else if prev {
            self.switch_to(self.page.prev());
        }
    }
}

impl eframe::App for TaskManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(log) = &mut self.frames {
            log.frame(ctx, self.page.id());
        }
        self.shortcuts(ctx);
        egui::TopBottomPanel::top("nav").show(ctx, |ui| self.nav_bar(ui));

        match self.page {
            Page::Processes => {
                self.snapshot = self.sampler.latest();
                let before = self.settings.interval_ms;
                self.processes
                    .ui(ctx, &self.snapshot, &mut self.settings.interval_ms);
                if self.settings.interval_ms != before {
                    self.sampler
                        .set_interval(Duration::from_millis(self.settings.interval_ms));
                    self.settings.save();
                }
                if (self.processes.show_gpu, self.processes.show_network)
                    != (self.settings.process_gpu, self.settings.process_network)
                {
                    self.settings.process_gpu = self.processes.show_gpu;
                    self.settings.process_network = self.processes.show_network;
                    self.settings.save();
                    self.update_demand();
                }
                if self.processes.show_treemap != self.settings.show_treemap {
                    self.settings.show_treemap = self.processes.show_treemap;
                    self.settings.save();
                }
            }
            Page::Performance => {
                self.snapshot = self.sampler.latest();
                self.performance.ui(ctx, &self.snapshot);
            }
            Page::Details => {
                self.snapshot = self.sampler.latest();
                self.details.ui(ctx, &self.snapshot);
                if std::mem::take(&mut self.details.columns_changed) {
                    self.settings.details_columns = columns::to_ids(&self.details.columns);
                    self.settings.save();
                    self.update_demand();
                }
            }
            Page::Services => {
                self.snapshot = self.sampler.latest();
                self.services.ui(ctx, &self.snapshot);
            }
            Page::Disk => self.disk.ui(ctx),
            Page::Startup => self.startup.ui(ctx),
            Page::Users => {
                self.snapshot = self.sampler.latest();
                self.users.ui(ctx, &self.snapshot);
            }
            Page::AppHistory => {
                self.snapshot = self.sampler.latest();
                self.app_history.ui(ctx, &self.snapshot);
                if std::mem::take(&mut self.app_history.clear_requested) {
                    self.sampler.clear_app_history();
                    self.sampler.refresher().refresh_now();
                }
            }
        }
        let nav = self
            .processes
            .nav
            .take()
            .or(self.details.nav.take())
            .or(self.services.nav.take())
            .or(self.users.nav.take());
        if let Some(nav) = nav {
            self.navigate(nav);
            ctx.request_repaint();
        }

        self.run_dialog(ctx);
        self.toasts.show(ctx);

        // Remembered for the next start; saved on exit.
        if let Some(r) = ctx.input(|i| i.viewport().inner_rect) {
            self.settings.window_width = r.width();
            self.settings.window_height = r.height();
        }
    }
}

impl Drop for TaskManagerApp {
    fn drop(&mut self) {
        self.settings.save();
    }
}

/// Which on-demand columns are switched on, per page.
#[derive(Clone, Copy)]
struct ColumnsShown {
    details_extras: bool,
    details_gpu: bool,
    details_net: bool,
    process_gpu: bool,
    process_net: bool,
}

fn demand_for(page: Page, shown: ColumnsShown, elevated: bool) -> Demand {
    let (gpu, net) = match page {
        Page::Processes => (shown.process_gpu, shown.process_net),
        Page::Details => (shown.details_gpu, shown.details_net),
        _ => (false, false),
    };
    Demand {
        // The Performance page uses the process list for compressed memory.
        // Users sums per-session usage from the process list.
        processes: matches!(page, Page::Processes | Page::Performance | Page::Details | Page::Users),
        extras: page == Page::Details && shown.details_extras,
        gpu,
        // Starting a trace session needs admin; without it the column
        // header offers a restart instead.
        net: net && elevated,
        performance: page == Page::Performance,
        // Service Host names, "Go to service(s)", and the Services page.
        services: matches!(page, Page::Processes | Page::Details | Page::Services),
        services_live: page == Page::Services,
        users: page == Page::Users,
        app_history: page == Page::AppHistory,
    }
}

pub fn apply_always_on_top(ctx: &egui::Context, on: bool) {
    let level = if on {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    };
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
}

/// Starts an elevated copy of the app on `page` (after the UAC prompt) and
/// closes this one. Does nothing if the user declines.
pub fn relaunch_elevated(notifier: &Notifier, page: Page) {
    let notifier = notifier.clone();
    thread::Builder::new()
        .name("relaunch".into())
        .spawn(move || match shell::relaunch_elevated(&format!("--page {}", page.id())) {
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
