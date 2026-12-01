//! Disk usage scanning (WizTree-style): build a `DiskTree` of a drive or
//! folder on a background thread, then lay it out as a cushion treemap.
//!
//! Whole NTFS drives are read straight from the Master File Table when the
//! app runs as administrator; everything else uses a multi-threaded
//! directory walk. If the MFT read fails for any reason, the walk is used.

pub mod mft;
pub mod ntfs;
pub mod render;
pub mod tree;
pub mod volumes;
pub mod walk;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui;

pub use tree::DiskTree;

/// Shared between a running scan and the UI.
#[derive(Default)]
pub struct Progress {
    /// Directory walk: files and bytes found so far.
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    /// MFT read: records processed out of `total`.
    pub done: AtomicU64,
    pub total: AtomicU64,
    /// Reading is over; the tree is being assembled.
    pub building: AtomicBool,
    /// The MFT read failed and the scan fell back to walking folders.
    pub fell_back: AtomicBool,
    cancel: AtomicBool,
}

impl Progress {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Mft,
    Walk,
}

pub struct ScanJob {
    pub target: PathBuf,
    pub method: Method,
    pub started: Instant,
    pub progress: Arc<Progress>,
    /// Why the MFT read was abandoned, if it was.
    rx: Receiver<(Result<DiskTree, String>, Option<String>)>,
}

impl ScanJob {
    /// Starts scanning `target` on a background thread; `ctx` is repainted
    /// when it finishes.
    pub fn start(target: PathBuf, method: Method, ctx: egui::Context) -> Self {
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let p = Arc::clone(&progress);
        let path = target.clone();
        thread::Builder::new()
            .name("disk-scan".into())
            .spawn(move || {
                let result = run(&path, method, &p);
                let _ = tx.send(result);
                ctx.request_repaint();
            })
            .expect("failed to spawn scan thread");
        Self {
            target,
            method,
            started: Instant::now(),
            progress,
            rx,
        }
    }

    pub fn cancel(&self) {
        self.progress.cancel.store(true, Ordering::Relaxed);
    }

    /// The result once the scan is over, plus a note if the MFT read failed.
    pub fn poll(&self) -> Option<(Result<DiskTree, String>, Option<String>)> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some((Err("The scan stopped unexpectedly.".into()), None)),
        }
    }
}

fn run(path: &Path, method: Method, progress: &Progress) -> (Result<DiskTree, String>, Option<String>) {
    if method == Method::Mft {
        match mft::scan(path, progress) {
            Ok(tree) => return (Ok(tree), None),
            Err(_) if progress.cancelled() => return (Err("Cancelled.".into()), None),
            Err(e) => {
                progress.fell_back.store(true, Ordering::Relaxed);
                progress.building.store(false, Ordering::Relaxed);
                progress.total.store(0, Ordering::Relaxed);
                return (walk::scan(path, progress), Some(e));
            }
        }
    }
    (walk::scan(path, progress), None)
}

/// Whether `path` is a drive root like `C:\`.
pub fn is_drive_root(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let s = s.trim_end_matches('\\');
    s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.ends_with(':')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    /// A folder with known contents:
    /// a.bin (1000 B), sub/b.txt (5000 B), sub/deep/c.txt (0 B).
    fn fixture(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("ftm-disk-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub").join("deep")).unwrap();
        for (path, size) in [("a.bin", 1000), ("sub/b.txt", 5000), ("sub/deep/c.txt", 0)] {
            let mut f = fs::File::create(base.join(path)).unwrap();
            f.write_all(&vec![7u8; size]).unwrap();
            // Flush data and metadata so a raw read of the MFT sees them.
            f.sync_all().unwrap();
        }
        // Long names, not 8.3 ones (RUNNER~1), to match what the MFT holds.
        let canonical = fs::canonicalize(&base).unwrap();
        let s = canonical.to_string_lossy();
        PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned())
    }

    fn check(tree: &DiskTree, dir: &Path) {
        let node = tree.find(dir).expect("fixture folder not found in scan");
        let n = tree.node(node);
        assert!(n.is_dir());
        assert_eq!(n.size, 6000);
        assert_eq!(n.files, 3);
        assert_eq!(n.dirs, 2);
        let b = tree.find(&dir.join("sub").join("b.txt")).expect("b.txt missing");
        assert_eq!(tree.node(b).size, 5000);
        assert_eq!(tree.exts[usize::from(tree.node(b).ext)].name, "txt");
    }

    #[test]
    fn walk_scans_a_folder() {
        let dir = fixture("walk");
        let tree = walk::scan(&dir, &Progress::default()).unwrap();
        check(&tree, &dir);
        assert_eq!(tree.node(DiskTree::ROOT).size, 6000);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Reads the whole system drive's MFT. Needs admin (CI runners are).
    #[test]
    fn mft_scan_finds_fresh_files() {
        if !crate::shell::is_elevated() {
            eprintln!("skipped: not running as administrator");
            return;
        }
        let dir = fixture("mft");
        let drive = PathBuf::from(format!("{}\\", &dir.to_string_lossy()[..2]));
        let progress = Progress::default();
        let started = Instant::now();
        let tree = match mft::scan(&drive, &progress) {
            Ok(t) => t,
            Err(e) if e.contains("not an NTFS volume") => {
                eprintln!("skipped: {e}");
                return;
            }
            Err(e) => panic!("MFT scan failed: {e}"),
        };
        let root = tree.node(DiskTree::ROOT);
        eprintln!(
            "MFT scan of {}: {:.2} s, {} files, {} folders, {} total, {} nodes",
            drive.display(),
            started.elapsed().as_secs_f64(),
            root.files,
            root.dirs,
            crate::format::bytes(root.size),
            tree.len(),
        );
        check(&tree, &dir);
        let _ = fs::remove_dir_all(&dir);
    }
}
