//! Crash diagnostics: a fatal exception or a panic appends one line to
//! `%TEMP%\\fast-task-manager-crash.txt` (code, address, offset in the exe).

use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, RtlLookupFunctionEntry, RtlVirtualUnwind, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};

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

/// "module.dll+0xRVA" for an address.
unsafe fn describe(addr: usize) -> String {
    let mut h = std::ptr::null_mut();
    if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, addr as *const u16, &mut h) == 0 {
        return format!("{addr:#x}");
    }
    let mut buf = [0u16; 260];
    let n = GetModuleFileNameW(h, buf.as_mut_ptr(), 260) as usize;
    let path = String::from_utf16_lossy(&buf[..n]);
    let name = path.rsplit('\\').next().unwrap_or("?");
    format!("{name}+{:#x}", addr - h as usize)
}

unsafe extern "system" fn handler(p: *mut EXCEPTION_POINTERS) -> i32 {
    let rec = &*(*p).ExceptionRecord;
    if FATAL.contains(&(rec.ExceptionCode as u32)) {
        log(&format!(
            "exception {:#x} at {} info {:?}",
            rec.ExceptionCode as u32,
            describe(rec.ExceptionAddress as usize),
            &rec.ExceptionInformation[..2]
        ));
        // Walk the stack from the faulting context.
        let mut ctx = *(*p).ContextRecord;
        for i in 0..14 {
            log(&format!("  #{i} {}", describe(ctx.Rip as usize)));
            let mut base = 0u64;
            let fe = RtlLookupFunctionEntry(ctx.Rip, &mut base, std::ptr::null_mut());
            if fe.is_null() {
                break;
            }
            let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
            RtlVirtualUnwind(0, base, ctx.Rip, fe, &mut ctx, &mut data, &mut frame, std::ptr::null_mut());
        }
    }
    0 // EXCEPTION_CONTINUE_SEARCH
}

pub fn install() {
    log(&format!("started v{} pid {}", env!("CARGO_PKG_VERSION"), std::process::id()));
    std::panic::set_hook(Box::new(|info| log(&format!("panic: {info}"))));
    unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
}
