//! The Disk usage page (WizTree-style): pick a drive or folder, scan it in
//! the background, then explore it as a folder tree, a list of the largest
//! files, a breakdown by file type and a cushion treemap, all kept in sync.
//!
//! A finished scan is dropped when the page is left (see `on_hide`), so its
//! memory is only used while the page is open.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, pos2, vec2, Color32, Rect, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions};
use egui_extras::{Column, TableBuilder};

use crate::actions::{self, Request};
use crate::disk::render::{self, Hit, RenderKey, Renderer};
use crate::disk::tree::{DiskTree, EXT_NONE};
use crate::disk::volumes::{self, Volume};
use crate::disk::{is_drive_root, Method, ScanJob};
use crate::format;
use crate::layout::Pane;
use crate::shell;
use crate::toasts::Notifier;

const INDENT: f32 = 16.0;
/// Repaint rate while a scan is running, for the progress line. The only
/// timed repaint on this page, and it stops when the scan does.
const PROGRESS_REPAINT: Duration = Duration::from_millis(100);
/// Names at the top of a drive that are part of Windows and never deleted.
const PROTECTED_AT_ROOT: [&str; 9] = [
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "System Volume Information",
    "$Recycle.Bin",
    "Recovery",
    "Boot",
    "bootmgr",
    "BOOTNXT",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListTab {
    Folders,
    Largest,
}

/// Something the user did; applied after drawing.
enum Event {
    Select(u32),
    /// Select, expand its folders and scroll the tree to it.
    Reveal(u32),
    Toggle(u32),
    Focus(u32),
    ZoomOut,
    Highlight(Option<u16>),
    AskDelete(u32, bool),
    Open(u32),
    OpenLocation(u32),
    CopyPath(u32),
}

struct DeleteRequest {
    path: PathBuf,
    is_dir: bool,
    size: u64,
    files: u32,
    permanent: bool,
}

struct DeleteDone {
    path: PathBuf,
    size: u64,
    permanent: bool,
    result: Result<(), String>,
}

/// A finished scan and everything derived from it.
struct Loaded {
    tree: Arc<RwLock<DiskTree>>,
    colors: Arc<Vec<Color32>>,
    /// Bumped on every change to the tree, to re-render the treemap.
    generation: u64,
    focus: u32,
    selected: Option<u32>,
    expanded: HashSet<u32>,
    /// Visible folder-tree rows: (node, depth).
    rows: Vec<(u32, u16)>,
    rows_dirty: bool,
    scroll_to_selected: bool,
    tab: ListTab,
    highlight: Option<u16>,
    renderer: Renderer,
    texture: Option<TextureHandle>,
    /// Layout of the texture currently shown.
    shown: Option<(RenderKey, Vec<Hit>)>,
    requested: Option<RenderKey>,
    /// Node a context menu was opened on in the treemap.
    menu_node: Option<u32>,
    summary: String,
}

impl Loaded {
    fn new(tree: DiskTree, ctx: &egui::Context) -> Self {
        let summary = summary(&tree);
        let colors = Arc::new(render::ext_colors(&tree));
        Self {
            tree: Arc::new(RwLock::new(tree)),
            colors,
            generation: 0,
            focus: DiskTree::ROOT,
            selected: None,
            expanded: HashSet::from([DiskTree::ROOT]),
            rows: Vec::new(),
            rows_dirty: true,
            scroll_to_selected: false,
            tab: ListTab::Folders,
            highlight: None,
            renderer: Renderer::new(ctx.clone()),
            texture: None,
            shown: None,
            requested: None,
            menu_node: None,
            summary,
        }
    }
}

fn summary(tree: &DiskTree) -> String {
    let root = tree.node(DiskTree::ROOT);
    let mut s = format!(
        "{}  —  {} in {} files and {} folders  ·  {} in {:.1} s",
        tree.root_path.display(),
        format::bytes(root.size),
        format::count(u64::from(root.files)),
        format::count(u64::from(root.dirs)),
        tree.info.method,
        tree.info.elapsed.as_secs_f64(),
    );
    if tree.info.errors > 0 {
        s.push_str(&format!("  ·  {} folders could not be read", format::count(tree.info.errors)));
    }
    s
}

pub struct DiskPage {
    notifier: Notifier,
    elevated: bool,
    volumes: Vec<Volume>,
    volumes_rx: Option<Receiver<Vec<Volume>>>,
    path_input: String,
    browse_rx: Option<Receiver<Option<PathBuf>>>,
    scan: Option<ScanJob>,
    loaded: Option<Loaded>,
    /// Why the last scan failed, or why the MFT read fell back to a walk.
    note: Option<String>,
    pending_delete: Option<DeleteRequest>,
    delete_tx: Sender<DeleteDone>,
    delete_rx: Receiver<DeleteDone>,
    /// Set by the shell: this pane gets the keyboard (Backspace, Delete).
    pub keys: bool,
}

impl DiskPage {
    pub fn new(notifier: Notifier, elevated: bool) -> Self {
        let (delete_tx, delete_rx) = mpsc::channel();
        Self {
            notifier,
            elevated,
            volumes: Vec::new(),
            volumes_rx: None,
            path_input: String::new(),
            browse_rx: None,
            scan: None,
            loaded: None,
            note: None,
            pending_delete: None,
            delete_tx,
            delete_rx,
            keys: true,
        }
    }

    /// The page became visible: refresh the drive list in the background.
    pub fn on_show(&mut self) {
        let (tx, rx) = mpsc::channel();
        let ctx = self.notifier.ctx().clone();
        thread::Builder::new()
            .name("list-volumes".into())
            .spawn(move || {
                let _ = tx.send(volumes::list());
                ctx.request_repaint();
            })
            .expect("failed to spawn thread");
        self.volumes_rx = Some(rx);
    }

    /// The page was left: free the scan. A scan still running keeps going
    /// and its result is kept until it has been seen.
    pub fn on_hide(&mut self) {
        if self.scan.is_none() {
            self.loaded = None;
        }
        self.pending_delete = None;
    }

    fn start_scan(&mut self, path: PathBuf) {
        if let Some(job) = &self.scan {
            job.cancel();
        }
        let drive = is_drive_root(&path);
        let ntfs = self
            .volumes
            .iter()
            .find(|v| v.root.as_os_str().eq_ignore_ascii_case(path.as_os_str()))
            .map_or(drive, |v| v.is_ntfs());
        let method = if self.elevated && drive && ntfs { Method::Mft } else { Method::Walk };
        // Free the previous tree before building the next one.
        self.loaded = None;
        self.note = None;
        self.path_input = path.display().to_string();
        self.scan = Some(ScanJob::start(path, method, self.notifier.ctx().clone()));
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.volumes_rx {
            if let Ok(v) = rx.try_recv() {
                self.volumes = v;
                self.volumes_rx = None;
            }
        }
        if let Some(rx) = &self.browse_rx {
            if let Ok(choice) = rx.try_recv() {
                self.browse_rx = None;
                if let Some(path) = choice {
                    self.start_scan(path);
                }
            }
        }
        if let Some(job) = &self.scan {
            if let Some((result, fallback)) = job.poll() {
                self.scan = None;
                match result {
                    Ok(tree) => {
                        self.note = fallback.map(|e| format!("Fast NTFS scan unavailable ({e}); used a directory walk."));
                        self.loaded = Some(Loaded::new(tree, ctx));
                    }
                    Err(e) => {
                        if e != "Cancelled." {
                            self.notifier.error(format!("Scan failed: {e}"));
                        }
                        self.note = Some(e);
                    }
                }
            } else {
                ctx.request_repaint_after(PROGRESS_REPAINT);
            }
        }
        while let Ok(done) = self.delete_rx.try_recv() {
            self.finish_delete(done);
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = &ui.ctx().clone();
        self.poll(ctx);
        let pane_height = ui.available_height();
        let mut events = Vec::new();

        egui::TopBottomPanel::top("disk_top").show_inside(ui, |ui| {
            ui.add_space(4.0);
            self.controls(ui);
            ui.add_space(4.0);
        });

        if let Some(loaded) = &mut self.loaded {
            let tree_arc = Arc::clone(&loaded.tree);
            let tree = tree_arc.read().unwrap_or_else(|e| e.into_inner());
            if loaded.rows_dirty {
                rebuild_rows(loaded, &tree);
            }

            egui::SidePanel::right("disk_types")
                .resizable(true)
                .default_width(320.0)
                .width_range(200.0..=600.0)
                .show_inside(ui, |ui| types_table(ui, loaded, &tree, &mut events));

            let max_map = (pane_height - 160.0).max(160.0);
            egui::TopBottomPanel::bottom("disk_map")
                .resizable(true)
                .default_height(pane_height * 0.5)
                .height_range(120.0..=max_map)
                .show_inside(ui, |ui| treemap_panel(ui, loaded, &tree, &mut events));

            egui::CentralPanel::default().show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut loaded.tab, ListTab::Folders, "Folders");
                    ui.selectable_value(&mut loaded.tab, ListTab::Largest, "Largest files");
                });
                ui.separator();
                match loaded.tab {
                    ListTab::Folders => folder_table(ui, loaded, &tree, &mut events),
                    ListTab::Largest => largest_table(ui, loaded, &tree, &mut events),
                }
            });
            drop(tree);
        } else {
            egui::CentralPanel::default().show_inside(ui, |ui| {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    if self.scan.is_some() {
                        ui.spinner();
                    } else {
                        ui.label("Choose a drive above, or type or browse to a folder, to see what is using the space.");
                    }
                });
            });
        }

        if self.keys {
            self.keyboard(ctx, &mut events);
        }
        for event in events {
            self.apply(event);
        }
        self.delete_dialog(ctx);
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let mut scan_path = None;
        ui.horizontal_wrapped(|ui| {
            if self.volumes.is_empty() && self.volumes_rx.is_some() {
                ui.spinner();
            }
            for v in &self.volumes {
                let used = v.total.saturating_sub(v.free);
                let frac = if v.total > 0 { used as f32 / v.total as f32 } else { 0.0 };
                let label = if v.label.is_empty() { v.kind.to_owned() } else { v.label.clone() };
                let resp = ui
                    .group(|ui| {
                        ui.set_width(170.0);
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.strong(v.letter());
                                ui.label(&label);
                                ui.weak(&v.fs);
                            });
                            ui.add(egui::ProgressBar::new(frac).desired_height(6.0));
                            ui.small(format!("{} free of {}", format::bytes(v.free), format::bytes(v.total)));
                        });
                    })
                    .response
                    .interact(Sense::click());
                if resp.on_hover_text(format!("Scan {}", v.root.display())).clicked() {
                    scan_path = Some(v.root.clone());
                }
            }
        });

        ui.horizontal(|ui| {
            ui.label("Folder:");
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.path_input)
                    .hint_text(r"C:\Users or \\server\share")
                    .desired_width(360.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let browsing = self.browse_rx.is_some();
            if ui.add_enabled(!browsing, egui::Button::new("Browse…")).clicked() {
                let (tx, rx) = mpsc::channel();
                let ctx = ui.ctx().clone();
                thread::Builder::new()
                    .name("browse-folder".into())
                    .spawn(move || {
                        let _ = tx.send(shell::browse_folder("Choose a folder to scan"));
                        ctx.request_repaint();
                    })
                    .expect("failed to spawn thread");
                self.browse_rx = Some(rx);
            }
            if let Some(job) = &self.scan {
                if ui.button("Cancel").clicked() {
                    job.cancel();
                }
            } else if (ui.button("Scan").clicked() || enter) && !self.path_input.trim().is_empty() {
                let mut p = PathBuf::from(self.path_input.trim());
                // "C:" means the current directory on C:, not the drive.
                if is_drive_root(&p) {
                    p = PathBuf::from(format!("{}\\", p.to_string_lossy().trim_end_matches('\\')));
                }
                scan_path = Some(p);
            }
            ui.separator();
            if self.elevated {
                ui.weak("Whole NTFS drives use the fast MFT scan.");
            } else {
                ui.weak("Directory walk.");
                if ui
                    .small_button("Restart as administrator")
                    .on_hover_text("Administrators can read the NTFS Master File Table directly: whole drives scan in seconds.")
                    .clicked()
                {
                    crate::app::relaunch_elevated(&self.notifier, Pane::Disk);
                }
            }
        });

        if let Some(job) = &self.scan {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(progress_text(job));
            });
        } else if let Some(loaded) = &self.loaded {
            ui.label(&loaded.summary);
        }
        if let Some(note) = &self.note {
            ui.colored_label(ui.visuals().warn_fg_color, note);
        }

        if let Some(p) = scan_path {
            self.start_scan(p);
        }
    }

    fn keyboard(&mut self, ctx: &egui::Context, events: &mut Vec<Event>) {
        let Some(loaded) = &self.loaded else { return };
        if ctx.memory(|m| m.focused().is_some()) || self.pending_delete.is_some() {
            return;
        }
        let (back, del, shift) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Backspace),
                i.key_pressed(egui::Key::Delete),
                i.modifiers.shift,
            )
        });
        if back {
            events.push(Event::ZoomOut);
        }
        if let (true, Some(node)) = (del, loaded.selected) {
            events.push(Event::AskDelete(node, shift));
        }
    }

    fn apply(&mut self, event: Event) {
        let Some(loaded) = &mut self.loaded else { return };
        let tree_arc = Arc::clone(&loaded.tree);
        let tree = tree_arc.read().unwrap_or_else(|e| e.into_inner());
        match event {
            Event::Select(n) => loaded.selected = Some(n),
            Event::Reveal(n) => {
                loaded.selected = Some(n);
                for a in tree.ancestors(n).skip(1) {
                    loaded.expanded.insert(a);
                }
                loaded.rows_dirty = true;
                loaded.scroll_to_selected = true;
                loaded.tab = ListTab::Folders;
            }
            Event::Toggle(n) => {
                if !loaded.expanded.remove(&n) {
                    loaded.expanded.insert(n);
                }
                loaded.selected = Some(n);
                loaded.rows_dirty = true;
            }
            Event::Focus(n) => {
                let dir = if tree.node(n).is_dir() { n } else { tree.node(n).parent };
                loaded.focus = dir;
            }
            Event::ZoomOut => {
                let p = tree.node(loaded.focus).parent;
                if p != crate::disk::tree::NONE {
                    loaded.focus = p;
                }
            }
            Event::Highlight(h) => loaded.highlight = h,
            Event::AskDelete(n, permanent) => {
                if let Some(reason) = protected(&tree, n) {
                    self.notifier.error(format!("Can't delete {}: {reason}.", tree.name(n)));
                } else {
                    let node = tree.node(n);
                    self.pending_delete = Some(DeleteRequest {
                        path: tree.path(n),
                        is_dir: node.is_dir(),
                        size: node.size,
                        files: node.files,
                        permanent,
                    });
                }
            }
            Event::Open(n) => {
                let path = tree.path(n);
                let notifier = self.notifier.clone();
                thread::spawn(move || {
                    if let Err(e) = shell::run_task(&format!("\"{}\"", path.display()), false) {
                        notifier.error(e);
                    }
                });
            }
            Event::OpenLocation(n) => {
                let notifier = self.notifier.clone();
                actions::spawn(Request::OpenLocation(tree.path(n)), move |outcome| {
                    if let Some(o) = outcome {
                        notifier.notify(o);
                    }
                });
            }
            Event::CopyPath(n) => {
                self.notifier.ctx().copy_text(tree.path(n).display().to_string());
            }
        }
    }

    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(req) = &self.pending_delete else { return };
        let mut confirm = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("confirm_delete")).show(ctx, |ui| {
            ui.set_width(460.0);
            let what = if req.is_dir { "folder" } else { "file" };
            if req.permanent {
                ui.heading(format!("Permanently delete this {what}?"));
                ui.colored_label(ui.visuals().warn_fg_color, "This can't be undone.");
            } else {
                ui.heading(format!("Move this {what} to the Recycle Bin?"));
            }
            ui.add_space(6.0);
            ui.label(egui::RichText::new(req.path.display().to_string()).monospace());
            let mut detail = format::bytes(req.size);
            if req.is_dir {
                detail.push_str(&format!(" in {} files", format::count(u64::from(req.files))));
            }
            ui.label(detail);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let label = if req.permanent { "Delete permanently" } else { "Move to Recycle Bin" };
                if ui.button(label).clicked() {
                    confirm = true;
                }
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() || cancel {
            self.pending_delete = None;
        } else if confirm {
            let req = self.pending_delete.take().expect("checked above");
            let tx = self.delete_tx.clone();
            let ctx = ctx.clone();
            thread::Builder::new()
                .name("delete".into())
                .spawn(move || {
                    let result = shell::delete_path(&req.path, !req.permanent);
                    let _ = tx.send(DeleteDone {
                        path: req.path,
                        size: req.size,
                        permanent: req.permanent,
                        result,
                    });
                    ctx.request_repaint();
                })
                .expect("failed to spawn thread");
        }
    }

    fn finish_delete(&mut self, done: DeleteDone) {
        let name = done
            .path
            .file_name()
            .map_or_else(|| done.path.display().to_string(), |n| n.to_string_lossy().into_owned());
        if let Err(e) = done.result {
            self.notifier.error(format!("Could not delete {name}: {e}"));
            return;
        }
        if done.path.symlink_metadata().is_ok() {
            self.notifier
                .error(format!("Some of {name} could not be deleted (files in use?). Rescan to update sizes."));
            return;
        }
        let verb = if done.permanent { "Deleted" } else { "Moved to the Recycle Bin:" };
        self.notifier.info(format!("{verb} {name} ({})", format::bytes(done.size)));

        let Some(loaded) = &mut self.loaded else { return };
        let mut tree = loaded.tree.write().unwrap_or_else(|e| e.into_inner());
        let Some(node) = tree.find(&done.path) else { return };
        tree.remove(node);
        if tree.is_ancestor(node, loaded.focus) {
            loaded.focus = tree.node(node).parent;
        }
        if loaded.selected.is_some_and(|s| tree.is_ancestor(node, s)) {
            loaded.selected = None;
        }
        loaded.summary = summary(&tree);
        loaded.generation += 1;
        loaded.rows_dirty = true;
    }
}

fn progress_text(job: &ScanJob) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let p = &job.progress;
    let secs = job.started.elapsed().as_secs_f64();
    if p.building.load(Relaxed) {
        return format!("Building the tree…  ({secs:.0} s)");
    }
    let total = p.total.load(Relaxed);
    if job.method == Method::Mft && total > 0 && !p.fell_back.load(Relaxed) {
        let done = p.done.load(Relaxed);
        return format!(
            "Reading the Master File Table of {}…  {:.0}%  ({} of {} records, {secs:.0} s)",
            job.target.display(),
            done as f64 * 100.0 / total as f64,
            format::count(done),
            format::count(total),
        );
    }
    format!(
        "Scanning {}…  {} files, {}  ({secs:.0} s)",
        job.target.display(),
        format::count(p.files.load(Relaxed)),
        format::bytes(p.bytes.load(Relaxed)),
    )
}

/// Why `node` must not be deleted from here, if it mustn't.
fn protected(tree: &DiskTree, node: u32) -> Option<&'static str> {
    if node == DiskTree::ROOT {
        return Some("it is the folder that was scanned");
    }
    let path = tree.path(node);
    if is_drive_root(&path) {
        return Some("it is a whole drive");
    }
    if let Some(windir) = std::env::var_os("SystemRoot") {
        if starts_with_ignore_case(&path, Path::new(&windir)) {
            return Some("it is part of Windows");
        }
    }
    // The first folder or file below a drive root.
    let mut comps = path.components();
    if let (Some(Component::Prefix(_)), Some(Component::RootDir), Some(Component::Normal(first))) =
        (comps.next(), comps.next(), comps.next())
    {
        let first = first.to_string_lossy();
        if first.starts_with('$') || PROTECTED_AT_ROOT.iter().any(|p| p.eq_ignore_ascii_case(&first)) {
            return Some("it is a Windows system file");
        }
    }
    None
}

fn starts_with_ignore_case(path: &Path, prefix: &Path) -> bool {
    let (p, q) = (path.to_string_lossy().to_lowercase(), prefix.to_string_lossy().to_lowercase());
    let q = q.trim_end_matches('\\');
    p == q || p.starts_with(&format!("{q}\\"))
}

fn rebuild_rows(loaded: &mut Loaded, tree: &DiskTree) {
    loaded.rows.clear();
    let mut stack = vec![(DiskTree::ROOT, 0u16)];
    while let Some((node, depth)) = stack.pop() {
        loaded.rows.push((node, depth));
        if loaded.expanded.contains(&node) && tree.node(node).is_dir() {
            for &c in tree.children(node).iter().rev() {
                if !tree.node(c).is_deleted() {
                    stack.push((c, depth.saturating_add(1)));
                }
            }
        }
    }
    loaded.rows_dirty = false;
}

fn node_menu(ui: &mut egui::Ui, tree: &DiskTree, node: u32, events: &mut Vec<Event>) {
    let n = tree.node(node);
    let mut push = |ui: &mut egui::Ui, e: Event| {
        events.push(e);
        ui.close_menu();
    };
    ui.label(egui::RichText::new(tree.name(node)).strong());
    ui.separator();
    if !n.is_dir() && ui.button("Open").clicked() {
        push(ui, Event::Open(node));
    }
    if ui.button("Open in Explorer").clicked() {
        push(ui, Event::OpenLocation(node));
    }
    if ui.button("Copy path").clicked() {
        push(ui, Event::CopyPath(node));
    }
    if ui.button("Show in folder tree").clicked() {
        push(ui, Event::Reveal(node));
    }
    let zoom = if n.is_dir() { "Zoom treemap here" } else { "Zoom treemap to its folder" };
    if ui.button(zoom).clicked() {
        push(ui, Event::Focus(node));
    }
    ui.separator();
    let reason = protected(tree, node);
    let recycle = ui.add_enabled(reason.is_none(), egui::Button::new("Delete to Recycle Bin…  (Del)"));
    let permanent = ui.add_enabled(reason.is_none(), egui::Button::new("Delete permanently…  (Shift+Del)"));
    if let Some(r) = reason {
        ui.weak(format!("Can't delete: {r}"));
    }
    if recycle.clicked() {
        push(ui, Event::AskDelete(node, false));
    }
    if permanent.clicked() {
        push(ui, Event::AskDelete(node, true));
    }
}

fn right(ui: &mut egui::Ui, text: String) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.label(text);
    });
}

fn folder_table(ui: &mut egui::Ui, loaded: &mut Loaded, tree: &DiskTree, events: &mut Vec<Event>) {
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
    let scroll_to = std::mem::take(&mut loaded.scroll_to_selected)
        .then(|| loaded.selected.and_then(|s| loaded.rows.iter().position(|&(n, _)| n == s)))
        .flatten();
    ui.push_id("folders", |ui| {
        let mut builder = TableBuilder::new(ui);
        if let Some(row) = scroll_to {
            builder = builder.scroll_to_row(row, Some(egui::Align::Center));
        }
        builder
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(340.0).at_least(120.0).clip(true))
            .column(Column::initial(110.0).at_least(60.0))
            .columns(Column::initial(90.0).at_least(60.0), 2)
            .columns(Column::initial(80.0).at_least(50.0), 2)
            .column(Column::remainder())
            .header(row_height + 2.0, |mut h| {
                for label in ["Name", "% of parent", "Size", "Allocated", "Files", "Folders", ""] {
                    h.col(|ui| {
                        ui.strong(label);
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, loaded.rows.len(), |mut row| {
                    let (node, depth) = loaded.rows[row.index()];
                    let n = *tree.node(node);
                    row.set_selected(loaded.selected == Some(node));
                    row.col(|ui| {
                        ui.add_space(f32::from(depth) * INDENT);
                        if n.is_dir() && n.files + n.dirs > 0 {
                            let open = loaded.expanded.contains(&node);
                            if ui.add(egui::Button::new(if open { "⏷" } else { "⏵" }).frame(false)).clicked() {
                                events.push(Event::Toggle(node));
                            }
                        } else {
                            ui.add_space(INDENT);
                        }
                        let icon = if n.is_dir() { "🗀" } else { "🗋" };
                        ui.label(format!("{icon} {}", tree.name(node)));
                    });
                    row.col(|ui| {
                        let parent = (n.parent != crate::disk::tree::NONE).then(|| tree.node(n.parent).size);
                        let frac = match parent {
                            Some(p) if p > 0 => n.size as f32 / p as f32,
                            Some(_) => 0.0,
                            None => 1.0,
                        };
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_height(row_height - 6.0)
                                .text(format!("{:.1}%", frac * 100.0)),
                        );
                    });
                    row.col(|ui| right(ui, format::bytes(n.size)));
                    row.col(|ui| right(ui, format::bytes(n.alloc)));
                    row.col(|ui| right(ui, format::count(u64::from(n.files))));
                    row.col(|ui| {
                        if n.is_dir() {
                            right(ui, format::count(u64::from(n.dirs)));
                        }
                    });
                    row.col(|_| {});
                    let resp = row.response();
                    if resp.double_clicked() && n.is_dir() {
                        events.push(Event::Toggle(node));
                    } else if resp.clicked() || resp.secondary_clicked() {
                        events.push(Event::Select(node));
                    }
                    resp.context_menu(|ui| node_menu(ui, tree, node, events));
                });
            });
    });
}

fn largest_table(ui: &mut egui::Ui, loaded: &mut Loaded, tree: &DiskTree, events: &mut Vec<Event>) {
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
    let files: Vec<u32> = tree.largest.iter().copied().filter(|&f| !tree.node(f).is_deleted()).collect();
    ui.push_id("largest", |ui| {
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(260.0).at_least(100.0).clip(true))
            .columns(Column::initial(90.0).at_least(60.0), 2)
            .column(Column::remainder().at_least(100.0).clip(true))
            .header(row_height + 2.0, |mut h| {
                for label in ["Name", "Size", "Allocated", "Folder"] {
                    h.col(|ui| {
                        ui.strong(label);
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, files.len(), |mut row| {
                    let node = files[row.index()];
                    let n = tree.node(node);
                    row.set_selected(loaded.selected == Some(node));
                    row.col(|ui| {
                        ui.label(tree.name(node));
                    });
                    row.col(|ui| right(ui, format::bytes(n.size)));
                    row.col(|ui| right(ui, format::bytes(n.alloc)));
                    row.col(|ui| {
                        ui.label(tree.path(n.parent).display().to_string());
                    });
                    let resp = row.response();
                    if resp.double_clicked() {
                        events.push(Event::Reveal(node));
                    } else if resp.clicked() || resp.secondary_clicked() {
                        events.push(Event::Select(node));
                    }
                    resp.context_menu(|ui| node_menu(ui, tree, node, events));
                });
            });
    });
}

fn types_table(ui: &mut egui::Ui, loaded: &mut Loaded, tree: &DiskTree, events: &mut Vec<Event>) {
    ui.horizontal(|ui| {
        ui.strong("File types");
        if loaded.highlight.is_some() && ui.small_button("Show all").clicked() {
            events.push(Event::Highlight(None));
        }
    });
    ui.weak("Click a type to highlight it in the treemap.");
    let total = tree.node(DiskTree::ROOT).size.max(1);
    let mut order: Vec<usize> = (0..tree.exts.len()).filter(|&e| tree.exts[e].count > 0).collect();
    order.sort_by(|&a, &b| tree.exts[b].size.cmp(&tree.exts[a].size));
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
    ui.push_id("types", |ui| {
        TableBuilder::new(ui)
            .striped(true)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::exact(18.0))
            .column(Column::initial(90.0).at_least(50.0).clip(true))
            .column(Column::initial(80.0).at_least(50.0))
            .column(Column::initial(50.0).at_least(40.0))
            .column(Column::remainder().at_least(50.0))
            .header(row_height + 2.0, |mut h| {
                for label in ["", "Type", "Size", "%", "Files"] {
                    h.col(|ui| {
                        ui.strong(label);
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, order.len(), |mut row| {
                    let ext = order[row.index()];
                    let e = &tree.exts[ext];
                    let id = ext as u16;
                    row.set_selected(loaded.highlight == Some(id));
                    row.col(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                        let c = loaded.colors.get(ext).copied().unwrap_or(Color32::GRAY);
                        ui.painter().rect_filled(r, 2.0, c);
                    });
                    row.col(|ui| {
                        if id == EXT_NONE {
                            ui.weak("(none)");
                        } else {
                            ui.label(format!(".{}", e.name));
                        }
                    });
                    row.col(|ui| right(ui, format::bytes(e.size)));
                    row.col(|ui| right(ui, format!("{:.1}", e.size as f64 * 100.0 / total as f64)));
                    row.col(|ui| right(ui, format::count(e.count)));
                    if row.response().clicked() {
                        let next = if loaded.highlight == Some(id) { None } else { Some(id) };
                        events.push(Event::Highlight(next));
                    }
                });
            });
    });
}

fn treemap_panel(ui: &mut egui::Ui, loaded: &mut Loaded, tree: &DiskTree, events: &mut Vec<Event>) {
    // Breadcrumb from the scan root to the zoomed folder.
    ui.horizontal_wrapped(|ui| {
        let up = ui.add_enabled(loaded.focus != DiskTree::ROOT, egui::Button::new("⬆ Up"));
        if up.on_hover_text("Zoom out (Backspace, mouse back button)").clicked() {
            events.push(Event::ZoomOut);
        }
        let path: Vec<u32> = tree.ancestors(loaded.focus).collect();
        for (i, &node) in path.iter().rev().enumerate() {
            if i > 0 {
                ui.weak("›");
            }
            let current = node == loaded.focus;
            if ui.selectable_label(current, tree.name(node)).clicked() && !current {
                events.push(Event::Focus(node));
            }
        }
        ui.weak(format!("  {}", format::bytes(tree.node(loaded.focus).size)));
    });

    let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click());
    if rect.width() < 1.0 || rect.height() < 1.0 {
        return;
    }
    let ppp = ui.ctx().pixels_per_point();
    let key = RenderKey {
        focus: loaded.focus,
        size: [(rect.width() * ppp).round() as usize, (rect.height() * ppp).round() as usize],
        generation: loaded.generation,
        highlight: loaded.highlight,
    };

    if let Some(frame) = loaded.renderer.take() {
        let render::Frame { key: k, image, hits } = frame;
        match &mut loaded.texture {
            Some(t) => t.set(image, TextureOptions::NEAREST),
            None => loaded.texture = Some(ui.ctx().load_texture("disk-treemap", image, TextureOptions::NEAREST)),
        }
        loaded.shown = Some((k, hits));
    }
    if loaded.requested.as_ref() != Some(&key) {
        loaded
            .renderer
            .request(Arc::clone(&loaded.tree), key.clone(), Arc::clone(&loaded.colors));
        loaded.requested = Some(key);
    }

    let painter = ui.painter_at(rect);
    let Some(texture) = &loaded.texture else {
        painter.rect_filled(rect, 0.0, ui.visuals().extreme_bg_color);
        return;
    };
    painter.image(
        texture.id(),
        rect,
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE,
    );
    let Some((shown_key, hits)) = &loaded.shown else { return };
    // The texture may still be from before a resize; map through its size.
    let sx = shown_key.size[0] as f32 / rect.width();
    let sy = shown_key.size[1] as f32 / rect.height();
    let to_screen = |r: Rect| {
        Rect::from_min_max(
            pos2(rect.min.x + r.min.x / sx, rect.min.y + r.min.y / sy),
            pos2(rect.min.x + r.max.x / sx, rect.min.y + r.max.y / sy),
        )
    };

    let hovered = response
        .hover_pos()
        .and_then(|p| render::hit_test(hits, pos2((p.x - rect.min.x) * sx, (p.y - rect.min.y) * sy)));

    if let Some(sel) = loaded.selected {
        if let Some(r) = render::rect_of(hits, tree, sel) {
            painter.rect_stroke(to_screen(r), 0.0, Stroke::new(2.0_f32, Color32::WHITE), StrokeKind::Inside);
        }
    }
    if let Some(h) = hovered {
        if let Some(r) = render::rect_of(hits, tree, h) {
            painter.rect_stroke(to_screen(r), 0.0, Stroke::new(1.0_f32, Color32::YELLOW), StrokeKind::Inside);
        }
        let n = tree.node(h);
        response.clone().on_hover_ui_at_pointer(|ui| {
            ui.strong(tree.name(h));
            ui.label(tree.path(h).display().to_string());
            ui.label(format!("{}  ({} on disk)", format::bytes(n.size), format::bytes(n.alloc)));
            if n.is_dir() {
                ui.label(format!("{} files", format::count(u64::from(n.files))));
            }
        });
    }

    if response.double_clicked() {
        // Zoom one level: into the folder under the current one that holds
        // the tile.
        if let Some(h) = hovered {
            let path: Vec<u32> = tree.ancestors(h).collect();
            if let Some(pos) = path.iter().position(|&a| a == loaded.focus) {
                if pos >= 1 && tree.node(path[pos - 1]).is_dir() {
                    events.push(Event::Focus(path[pos - 1]));
                }
            }
        }
    } else if response.clicked() {
        if let Some(h) = hovered {
            events.push(Event::Reveal(h));
        }
    }
    if response.secondary_clicked() {
        loaded.menu_node = hovered;
        if let Some(h) = hovered {
            events.push(Event::Select(h));
        }
    }
    if let Some(node) = loaded.menu_node {
        response.context_menu(|ui| node_menu(ui, tree, node, events));
    }
    if response.hovered() && ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Extra1)) {
        events.push(Event::ZoomOut);
    }
}
