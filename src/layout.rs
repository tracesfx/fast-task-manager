//! The window layout: every page and tool is a pane in an `egui_dock` tree
//! that the user can drag, split, resize, tab together, float in its own
//! window and close. Closed panes come back from the View menu. Each pane
//! appears at most once.
//!
//! Only panes that are actually drawn (the active tab of each leaf that
//! isn't collapsed) count as visible: the shell asks the sampler only for
//! what those need, and pages are told when they are shown and hidden, so a
//! pane behind another tab costs nothing.
//!
//! The layout is saved to `%APPDATA%\FastTaskManager\layout.ron` on exit and
//! loaded at startup; a file that no longer loads falls back to the default
//! preset without touching the other settings.

use std::fs;
use std::path::PathBuf;

use egui_dock::{DockState, Node, NodeIndex, SurfaceIndex};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Pane {
    /// Mode buttons, filter and the process table.
    Processes,
    /// Live treemap of the process groups (shares the table's view state).
    Treemap,
    Performance,
    AppHistory,
    Startup,
    Users,
    Details,
    Services,
    Disk,
    /// The selected app's 5-minute history and processes.
    AppDetails,
    /// Totals and the busiest apps (the compact layout).
    TopApps,
}

impl Pane {
    pub const ALL: [Pane; 11] = [
        Pane::Processes,
        Pane::Treemap,
        Pane::Performance,
        Pane::AppHistory,
        Pane::Startup,
        Pane::Users,
        Pane::Details,
        Pane::Services,
        Pane::Disk,
        Pane::AppDetails,
        Pane::TopApps,
    ];

    /// The Task Manager pages, in tab order.
    pub const PAGES: [Pane; 8] = [
        Pane::Processes,
        Pane::Performance,
        Pane::AppHistory,
        Pane::Startup,
        Pane::Users,
        Pane::Details,
        Pane::Services,
        Pane::Disk,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Processes => "Processes",
            Self::Treemap => "Treemap",
            Self::Performance => "Performance",
            Self::AppHistory => "App history",
            Self::Startup => "Startup apps",
            Self::Users => "Users",
            Self::Details => "Details",
            Self::Services => "Services",
            Self::Disk => "Disk usage",
            Self::AppDetails => "App details",
            Self::TopApps => "Top apps",
        }
    }

    /// Stable id for the command line (`--page <id>`).
    pub fn id(self) -> &'static str {
        match self {
            Self::Processes => "processes",
            Self::Treemap => "treemap",
            Self::Performance => "performance",
            Self::AppHistory => "app_history",
            Self::Startup => "startup",
            Self::Users => "users",
            Self::Details => "details",
            Self::Services => "services",
            Self::Disk => "disk",
            Self::AppDetails => "app_details",
            Self::TopApps => "top_apps",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id().eq_ignore_ascii_case(id))
    }

    fn is_page(self) -> bool {
        Self::PAGES.contains(&self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Default,
    /// Treemap, processes, performance and startup apps all at once.
    Overview,
    Visual,
    Detailed,
    /// Every pane as a tab of one strip, like Task Manager's pages.
    Tabs,
    /// Small always-on-top window with just the totals and top apps.
    Compact,
}

impl Preset {
    pub const ALL: [Preset; 6] = [
        Preset::Default,
        Preset::Overview,
        Preset::Visual,
        Preset::Detailed,
        Preset::Tabs,
        Preset::Compact,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Overview => "Overview",
            Self::Visual => "Visual",
            Self::Detailed => "Detailed",
            Self::Tabs => "Tabs only",
            Self::Compact => "Compact",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Default => "Treemap above the pages, app details on the right",
            Self::Overview => "Treemap, processes, performance and startup apps side by side",
            Self::Visual => "A big treemap with a small table",
            Self::Detailed => "A big table; the treemap is a tab beside it",
            Self::Tabs => "One pane at a time, switched with tabs (like Task Manager)",
            Self::Compact => "A small always-on-top window with totals and the top 5 apps",
        }
    }

    pub fn dock(self) -> DockState<Pane> {
        // `split_*` fractions are the share the existing node keeps.
        let pages = || Pane::PAGES.to_vec();
        match self {
            Self::Default => {
                let mut dock = DockState::new(vec![Pane::Treemap]);
                let tree = dock.main_surface_mut();
                let [left, _] = tree.split_right(NodeIndex::root(), 0.74, vec![Pane::AppDetails, Pane::TopApps]);
                tree.split_below(left, 0.38, pages());
                dock
            }
            Self::Overview => {
                let mut dock = DockState::new(vec![Pane::Treemap]);
                let tree = dock.main_surface_mut();
                let [left, right] = tree.split_right(NodeIndex::root(), 0.62, vec![Pane::Performance, Pane::AppDetails]);
                let mut rest = pages();
                rest.retain(|p| !matches!(p, Pane::Performance | Pane::Startup));
                tree.split_below(left, 0.45, rest);
                tree.split_below(right, 0.5, vec![Pane::Startup, Pane::TopApps]);
                dock
            }
            Self::Visual => {
                let mut dock = DockState::new(vec![Pane::Treemap]);
                let tree = dock.main_surface_mut();
                let [left, _] = tree.split_right(NodeIndex::root(), 0.75, vec![Pane::AppDetails, Pane::TopApps]);
                tree.split_below(left, 0.72, pages());
                dock
            }
            Self::Detailed => {
                let mut tabs = pages();
                tabs.insert(1, Pane::Treemap);
                let mut dock = DockState::new(tabs);
                dock.main_surface_mut()
                    .split_right(NodeIndex::root(), 0.72, vec![Pane::AppDetails, Pane::TopApps]);
                dock
            }
            Self::Tabs => DockState::new(Pane::ALL.to_vec()),
            Self::Compact => DockState::new(vec![Pane::TopApps]),
        }
    }
}

/// Panes that are drawn: the active tab of every leaf that isn't collapsed.
pub fn visible(dock: &DockState<Pane>) -> Vec<Pane> {
    let mut out = Vec::new();
    for (_, node) in dock.iter_all_nodes() {
        if let Node::Leaf { tabs, active, collapsed: false, .. } = node {
            if let Some(&pane) = tabs.get(active.0) {
                out.push(pane);
            }
        }
    }
    out
}

/// Makes `pane` the visible tab of its leaf, if it is open.
pub fn focus(dock: &mut DockState<Pane>, pane: Pane) {
    if let Some(at) = dock.find_tab(&pane) {
        dock.set_active_tab(at);
        dock.set_focused_node_and_surface((at.0, at.1));
    }
}

pub fn close(dock: &mut DockState<Pane>, pane: Pane) {
    if let Some(at) = dock.find_tab(&pane) {
        dock.remove_tab(at);
    }
}

/// Opens `pane` (or brings it forward) roughly where the default layout has
/// it: a page joins the tab strip of the other pages, details go on the
/// right, the treemap on top.
pub fn open(dock: &mut DockState<Pane>, pane: Pane) {
    if dock.find_tab(&pane).is_some() {
        focus(dock, pane);
        return;
    }
    if dock.main_surface().is_empty() {
        dock.main_surface_mut().push_to_first_leaf(pane);
        return;
    }
    // Beside another page that is open, so pages stay one tab strip.
    let sibling = (pane.is_page() || pane == Pane::TopApps)
        .then(|| {
            Pane::ALL
                .iter()
                .filter(|&&p| p != pane && p.is_page() == pane.is_page())
                .find_map(|p| dock.find_tab(p))
        })
        .flatten();
    match (sibling, pane) {
        (Some((surface, node, _)), _) => push_to_leaf(dock, surface, node, pane),
        (None, Pane::AppDetails | Pane::TopApps) => {
            dock.main_surface_mut().split_right(NodeIndex::root(), 0.72, vec![pane]);
        }
        (None, Pane::Treemap) => {
            dock.main_surface_mut().split_above(NodeIndex::root(), 0.6, vec![pane]);
        }
        (None, _) => dock.main_surface_mut().push_to_focused_leaf(pane),
    }
    focus(dock, pane);
}

fn push_to_leaf(dock: &mut DockState<Pane>, surface: SurfaceIndex, node: NodeIndex, pane: Pane) {
    if let Some(surface) = dock.get_surface_mut(surface).and_then(|s| s.node_tree_mut()) {
        surface[node].append_tab(pane);
    }
}

/// Drops duplicate panes (a hand-edited file), keeping the first.
fn dedup(dock: &mut DockState<Pane>) {
    let mut seen = Vec::new();
    dock.retain_tabs(|pane| {
        let new = !seen.contains(pane);
        seen.push(*pane);
        new
    });
}

fn path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join("FastTaskManager").join("layout.ron"))
}

/// The saved layout, if there is one that loads.
pub fn load() -> Option<DockState<Pane>> {
    let text = fs::read_to_string(path()?).ok()?;
    let mut dock = parse(&text)?;
    dedup(&mut dock);
    Some(dock)
}

fn parse(text: &str) -> Option<DockState<Pane>> {
    ron::from_str(text).ok()
}

fn to_text(dock: &DockState<Pane>) -> Option<String> {
    ron::to_string(dock).ok()
}

/// Best effort, like the settings file.
pub fn save(dock: &DockState<Pane>) {
    let (Some(path), Some(text)) = (path(), to_text(dock)) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, text);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tabs(dock: &DockState<Pane>) -> Vec<Pane> {
        dock.iter_all_tabs().map(|(_, &t)| t).collect()
    }

    #[test]
    fn presets_hold_each_pane_once() {
        for preset in Preset::ALL {
            let tabs = tabs(&preset.dock());
            for pane in Pane::ALL {
                assert!(tabs.iter().filter(|&&t| t == pane).count() <= 1, "{preset:?}");
            }
        }
        // All but Compact offer every pane.
        for preset in Preset::ALL.into_iter().filter(|&p| p != Preset::Compact) {
            assert_eq!(tabs(&preset.dock()).len(), Pane::ALL.len(), "{preset:?}");
        }
    }

    #[test]
    fn overview_shows_treemap_processes_and_startup_together() {
        let visible = visible(&Preset::Overview.dock());
        for pane in [Pane::Treemap, Pane::Processes, Pane::Startup, Pane::Performance] {
            assert!(visible.contains(&pane), "{pane:?} in {visible:?}");
        }
    }

    #[test]
    fn only_active_tabs_are_visible() {
        let visible = visible(&Preset::Tabs.dock());
        assert_eq!(visible, vec![Pane::Processes]);
    }

    #[test]
    fn closed_panes_reopen_once() {
        let mut dock = Preset::Default.dock();
        for pane in Pane::ALL {
            close(&mut dock, pane);
        }
        assert!(dock.main_surface().is_empty());
        for pane in Pane::ALL {
            open(&mut dock, pane);
            open(&mut dock, pane);
        }
        assert_eq!(tabs(&dock).len(), Pane::ALL.len());
    }

    #[test]
    fn reopened_page_joins_the_pages() {
        let mut dock = Preset::Default.dock();
        close(&mut dock, Pane::Startup);
        open(&mut dock, Pane::Startup);
        let (_, node, _) = dock.find_tab(&Pane::Startup).unwrap();
        let (_, users, _) = dock.find_tab(&Pane::Users).unwrap();
        assert_eq!(node, users);
        assert!(visible(&dock).contains(&Pane::Startup), "opening focuses it");
    }

    #[test]
    fn layout_round_trips_and_drops_duplicates() {
        let dock = Preset::Overview.dock();
        let text = to_text(&dock).unwrap();
        let loaded = parse(&text).unwrap();
        assert_eq!(tabs(&loaded), tabs(&dock));

        let mut doubled = DockState::new(vec![Pane::Processes, Pane::Processes, Pane::Users]);
        dedup(&mut doubled);
        assert_eq!(tabs(&doubled), vec![Pane::Processes, Pane::Users]);
        assert!(parse("not a layout").is_none());
    }

    #[test]
    fn ids_round_trip() {
        for pane in Pane::ALL {
            assert_eq!(Pane::from_id(pane.id()), Some(pane));
        }
    }
}
