//! Directory-walk scan: works on any filesystem and without admin rights,
//! for whole drives or any folder (including network shares).
//!
//! A few worker threads share a queue of folders. Each folder is listed in
//! bulk with `GetFileInformationByHandleEx(FileFullDirectoryInfo)`, which
//! returns names, sizes and allocated sizes for many entries per call. Each
//! worker then takes the tree lock once per folder to add what it found.
//! Junctions and symbolic links are not followed, so nothing is counted twice
//! and link cycles can't trap the scan.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileFullDirectoryInfo, FileFullDirectoryRestartInfo, GetFileInformationByHandleEx,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FULL_DIR_INFO,
    FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use super::tree::{DiskTree, ScanInfo, TreeBuilder};
use super::Progress;

const MAX_THREADS: usize = 8;
/// Listing buffer per call (8-byte aligned, as the API requires).
const LIST_BUF_WORDS: usize = 8 * 1024;

struct Entry {
    name: String,
    is_dir: bool,
    /// Directory that is a junction or symlink: shown, not descended into.
    is_link: bool,
    size: u64,
    alloc: u64,
}

struct Shared {
    builder: TreeBuilder,
    /// Folders still to list: (path, node index).
    queue: Vec<(PathBuf, u32)>,
    /// Workers currently listing a folder.
    active: usize,
    errors: u64,
}

pub fn scan(root: &Path, progress: &Progress) -> Result<DiskTree, String> {
    let started = Instant::now();
    if !root.is_dir() {
        return Err(format!("{} is not a folder", root.display()));
    }
    let shared = Mutex::new(Shared {
        builder: TreeBuilder::new(&root.to_string_lossy()),
        queue: vec![(root.to_path_buf(), 0)],
        active: 0,
        errors: 0,
    });
    let wake = Condvar::new();
    let threads = thread::available_parallelism().map_or(4, |n| n.get()).min(MAX_THREADS);

    thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| worker(&shared, &wake, progress));
        }
    });

    if progress.cancelled() {
        return Err("Cancelled.".into());
    }
    progress.building.store(true, Ordering::Relaxed);
    let shared = shared.into_inner().unwrap_or_else(|e| e.into_inner());
    let info = ScanInfo {
        method: "Directory walk",
        elapsed: started.elapsed(),
        errors: shared.errors,
    };
    Ok(shared.builder.finish(root.to_path_buf(), info))
}

fn worker(shared: &Mutex<Shared>, wake: &Condvar, progress: &Progress) {
    let mut buf = vec![0u64; LIST_BUF_WORDS];
    let mut entries = Vec::new();
    loop {
        let (dir, node) = {
            let mut g = shared.lock().unwrap();
            loop {
                if progress.cancelled() {
                    wake.notify_all();
                    return;
                }
                if let Some(job) = g.queue.pop() {
                    g.active += 1;
                    break job;
                }
                if g.active == 0 {
                    // Nothing queued and nobody can add more: done.
                    wake.notify_all();
                    return;
                }
                g = wake.wait(g).unwrap();
            }
        };

        entries.clear();
        let ok = list_dir(&dir, &mut buf, &mut entries);
        let (files, bytes) = entries
            .iter()
            .filter(|e| !e.is_dir)
            .fold((0u64, 0u64), |(f, b), e| (f + 1, b + e.size));
        progress.files.fetch_add(files, Ordering::Relaxed);
        progress.bytes.fetch_add(bytes, Ordering::Relaxed);

        let mut g = shared.lock().unwrap();
        if !ok {
            g.errors += 1;
        }
        for e in entries.drain(..) {
            let child = g.builder.add(node, &e.name, e.is_dir, e.size, e.alloc);
            if e.is_dir && !e.is_link {
                g.queue.push((dir.join(&e.name), child));
            }
        }
        g.active -= 1;
        drop(g);
        wake.notify_all();
    }
}

/// Lists one folder into `out`. Returns false if it couldn't be opened.
fn list_dir(dir: &Path, buf: &mut [u64], out: &mut Vec<Entry>) -> bool {
    let wide = long_path(dir);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        let ok = unsafe {
            GetFileInformationByHandleEx(handle, class, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32)
        };
        if ok == 0 {
            break; // ERROR_NO_MORE_FILES, or an error mid-listing
        }
        class = FileFullDirectoryInfo;
        parse_entries(buf, out);
    }
    unsafe { CloseHandle(handle) };
    true
}

fn parse_entries(buf: &[u64], out: &mut Vec<Entry>) {
    let base = buf.as_ptr().cast::<u8>();
    let len = buf.len() * 8;
    let mut off = 0usize;
    loop {
        if off + size_of::<FILE_FULL_DIR_INFO>() > len {
            break;
        }
        // SAFETY: the API fills the buffer with 8-byte aligned records that
        // each fit inside it; we checked the fixed part fits.
        let info = unsafe { &*base.add(off).cast::<FILE_FULL_DIR_INFO>() };
        let name_units = info.FileNameLength as usize / 2;
        let name_start = off + std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
        if name_start + name_units * 2 > len {
            break;
        }
        let name = unsafe { std::slice::from_raw_parts(base.add(name_start).cast::<u16>(), name_units) };
        let is_dot = name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16];
        if !is_dot {
            let attrs = info.FileAttributes;
            let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
            out.push(Entry {
                name: String::from_utf16_lossy(name),
                is_dir,
                is_link: is_dir && attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0,
                size: if is_dir { 0 } else { info.EndOfFile.max(0) as u64 },
                alloc: if is_dir { 0 } else { info.AllocationSize.max(0) as u64 },
            });
        }
        if info.NextEntryOffset == 0 {
            break;
        }
        off += info.NextEntryOffset as usize;
    }
}

/// `\\?\`-prefixed wide path, so folders nested past MAX_PATH still open.
fn long_path(p: &Path) -> Vec<u16> {
    let s = p.as_os_str();
    let text = s.to_string_lossy();
    let prefixed: std::ffi::OsString = if text.starts_with(r"\\?\") {
        s.to_owned()
    } else if let Some(unc) = text.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}").into()
    } else {
        let mut o = std::ffi::OsString::from(r"\\?\");
        o.push(s);
        o
    };
    prefixed.encode_wide().chain(Some(0)).collect()
}
