//! The app's pages (tabs). Each page owns its UI state and tells the shell
//! what background data it needs while visible (`Demand`), so hidden pages
//! cost nothing.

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

/// A request from one page to show something on another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    /// Select this PID on the Details page.
    Details(u32),
    /// Show the services running in this PID on the Services page.
    Services(u32),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Processes,
    Performance,
    AppHistory,
    Startup,
    Users,
    Details,
    Services,
    Disk,
}

impl Page {
    pub const ALL: [Page; 8] = [
        Page::Processes,
        Page::Performance,
        Page::AppHistory,
        Page::Startup,
        Page::Users,
        Page::Details,
        Page::Services,
        Page::Disk,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Processes => "Processes",
            Self::Performance => "Performance",
            Self::AppHistory => "App history",
            Self::Startup => "Startup apps",
            Self::Users => "Users",
            Self::Details => "Details",
            Self::Services => "Services",
            Self::Disk => "Disk usage",
        }
    }

    /// Stable id for settings and the command line.
    pub fn id(self) -> &'static str {
        match self {
            Self::Processes => "processes",
            Self::Performance => "performance",
            Self::AppHistory => "app_history",
            Self::Startup => "startup",
            Self::Users => "users",
            Self::Details => "details",
            Self::Services => "services",
            Self::Disk => "disk",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id().eq_ignore_ascii_case(id))
    }

    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|&p| p == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let i = Self::ALL.iter().position(|&p| p == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}
