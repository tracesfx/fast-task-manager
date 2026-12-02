// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod app;
mod app_history;
mod app_windows;
mod bench;
mod columns;
mod disk;
mod format;
mod frames;
mod model;
mod pages;
mod perf;
mod registry;
mod sampler;
mod services;
mod settings;
mod shell;
mod source;
mod squarify;
mod startup;
mod toasts;
mod treemap;
mod users;
mod view;

use eframe::egui;

use pages::Page;
use settings::Settings;

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if let Some(opts) = bench::Options::from_args(&args) {
        bench::run(&opts);
        return Ok(());
    }
    let settings = Settings::load();
    let page = page_arg().unwrap_or(settings.default_page);
    // A/B switch: sample with the sysinfo crate instead of the native backend.
    let use_sysinfo = std::env::args().any(|a| a == "--sysinfo");
    let elevated = shell::is_elevated();
    if elevated {
        // A network trace session left running by a crashed instance.
        source::net_trace::stop_stale();
    }
    let title = if elevated {
        "Fast Task Manager (Administrator)"
    } else {
        "Fast Task Manager"
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size([settings.window_width, settings.window_height])
        .with_min_inner_size([600.0, 300.0]);
    if settings.always_on_top {
        viewport = viewport.with_always_on_top();
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Fast Task Manager",
        options,
        Box::new(move |cc| Ok(Box::new(app::TaskManagerApp::new(cc, settings, page, elevated, use_sysinfo)))),
    )
}

/// `--page <id>`: the page to open on, used when relaunching elevated.
fn page_arg() -> Option<Page> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--page" {
            return args.next().and_then(|id| Page::from_id(&id));
        }
    }
    None
}
