//! The app's pages. Each is a pane of the dock (`layout::Pane`), owns its UI
//! state and draws into the `Ui` the dock gives it; the shell asks the
//! sampler only for what the visible panes need (`Demand`), so hidden pages
//! cost nothing.

pub mod top_apps;
pub mod app_history;
pub mod details;
pub mod disk;
pub mod performance;
pub mod processes;
pub mod services;
pub mod startup;
pub mod users;

use crate::actions::{self, Request};
use crate::sampler::Refresher;
use crate::toasts::Notifier;

/// A request from one pane to show something in another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Nav {
    /// Select this PID on the Details page.
    Details(u32),
    /// Show the services running in this PID on the Services page.
    Services(u32),
    /// Show this app group (`view::group_key`) in App details.
    AppDetails(String),
    /// Open the pane if it is closed, close it if it is open.
    TogglePane(crate::layout::Pane),
}

/// Runs a process action in the background; its outcome becomes a toast and
/// the sampler refreshes right away so the result shows.
pub fn run_action(request: Request, notifier: &Notifier, refresher: &Refresher) {
    let notifier = notifier.clone();
    let refresher = refresher.clone();
    actions::spawn(request, move |outcome| {
        if let Some(outcome) = outcome {
            notifier.notify(outcome);
        }
        refresher.refresh_now();
        notifier.ctx().request_repaint();
    });
}

