//! The app's pages (tabs). Each page owns its UI state and tells the shell
//! what background data it needs while visible (`Demand`), so hidden pages
//! cost nothing.

pub mod disk;
pub mod processes;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Processes,
    Disk,
}

impl Page {
    pub const ALL: [Page; 2] = [Page::Processes, Page::Disk];

    pub fn label(self) -> &'static str {
        match self {
            Self::Processes => "Processes",
            Self::Disk => "Disk usage",
        }
    }

    /// Stable id for settings and the command line.
    pub fn id(self) -> &'static str {
        match self {
            Self::Processes => "processes",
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
