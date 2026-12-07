//! Crash diagnostics: a fatal exception or a panic appends one line to
//! `%TEMP%\\fast-task-manager-crash.txt` (code, address, offset in the exe).

use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

const FATAL: [u32; 5] = [EXCEPTION_ACCESS_VIOLATION as u32, 0xC000_00FD, 0xC000_0374, 0xC000_0409, 0xC000_001D];

/// Steps still to be traced; set by a tab switch.
static TRACE: AtomicU32 = AtomicU32::new(0);

pub fn trace_next(steps: u32) {
    TRACE.store(steps, Ordering::Relaxed);
}

/// Appends a breadcrumb while a trace is armed, so the last line left in the
/// file shows where a hard abort or hang happened.
pub fn trace(step: &str) {
    if TRACE.load(Ordering::Relaxed) > 0 {
        TRACE.fetch_sub(1, Ordering::Relaxed);
        log(&format!("trace: {step}"));
    }
}

fn log(line: &str) {
    let path = std::env::temp_dir().join("fast-task-manager-crash.txt");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

unsafe extern "system" fn handler(p: *mut EXCEPTION_POINTERS) -> i32 {
    let rec = &*(*p).ExceptionRecord;
    if FATAL.contains(&(rec.ExceptionCode as u32)) {
        let base = GetModuleHandleW(std::ptr::null()) as usize;
        let addr = rec.ExceptionAddress as usize;
        log(&format!(
            "exception {:#x} at {:#x} (exe offset {:#x}) info {:?}",
            rec.ExceptionCode as u32,
            addr,
            addr.wrapping_sub(base),
            &rec.ExceptionInformation[..2]
        ));
    }
    0 // EXCEPTION_CONTINUE_SEARCH
}

pub fn install() {
    log(&format!("started v{} pid {}", env!("CARGO_PKG_VERSION"), std::process::id()));
    std::panic::set_hook(Box::new(|info| log(&format!("panic: {info}"))));
    unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
}
