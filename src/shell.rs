//! Elevation and shell helpers: "am I admin?", relaunching elevated, Run new
//! task, Recycle Bin / permanent delete, and the folder picker.
//!
//! Everything here that can show Windows UI (UAC, the folder dialog) or take
//! a while is meant to be called from a worker thread, never the UI thread.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, HANDLE};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::{
    SHBrowseForFolderW, SHFileOperationW, SHGetPathFromIDListW, ShellExecuteExW, BIF_NEWDIALOGSTYLE,
    BIF_RETURNONLYFSDIRS, BROWSEINFOW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    FO_DELETE, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, SHFILEOPSTRUCTW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Whether this process runs with an elevated (administrator) token.
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            ptr::from_mut(&mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Starts this executable again, elevated, with `args`. Shows the UAC prompt
/// and blocks until the user answers.
pub fn relaunch_elevated(args: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    shell_execute(exe.as_os_str(), Some(OsStr::new(args)), true)
}

/// "Run new task": starts `command` the way the Run dialog does (documents,
/// URLs and programs on the PATH all work).
pub fn run_task(command: &str, admin: bool) -> Result<(), String> {
    let command = command.trim();
    if command.is_empty() {
        return Err("Nothing to run.".into());
    }
    let (file, params) = split_command(command);
    shell_execute(OsStr::new(&file), params.as_deref().map(OsStr::new), admin)
}

/// Splits a command line into the program and its arguments. A whole line
/// that names an existing file is taken as-is, so unquoted paths with spaces
/// still work.
fn split_command(command: &str) -> (String, Option<String>) {
    if Path::new(command).exists() {
        return (command.to_owned(), None);
    }
    let (file, rest) = if let Some(quoted) = command.strip_prefix('"') {
        match quoted.split_once('"') {
            Some((file, rest)) => (file, rest),
            None => (quoted, ""),
        }
    } else {
        command.split_once(char::is_whitespace).unwrap_or((command, ""))
    };
    let rest = rest.trim();
    (file.to_owned(), (!rest.is_empty()).then(|| rest.to_owned()))
}

fn shell_execute(file: &OsStr, params: Option<&OsStr>, admin: bool) -> Result<(), String> {
    let verb = wide(if admin { "runas" } else { "open" });
    let file_w = wide(file);
    let params_w = params.map(wide);
    unsafe {
        // Some shell handlers (e.g. for documents) expect COM on the thread.
        let com = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file_w.as_ptr();
        info.lpParameters = params_w.as_ref().map_or(ptr::null(), |p| p.as_ptr());
        info.nShow = SW_SHOWNORMAL;
        let ok = ShellExecuteExW(&mut info);
        let err = GetLastError();
        if com >= 0 {
            CoUninitialize();
        }
        if ok != 0 {
            Ok(())
        } else if err == ERROR_CANCELLED {
            Err("Cancelled.".into())
        } else {
            Err(format!(
                "Windows cannot find or start '{}' (error {err}).",
                file.to_string_lossy()
            ))
        }
    }
}

/// Deletes a file or folder (recursively) without any Windows dialogs. With
/// `recycle`, it goes to the Recycle Bin. The caller confirms first.
pub fn delete_path(path: &Path, recycle: bool) -> Result<(), String> {
    // pFrom is a list of paths, each NUL-terminated, ended by an extra NUL.
    let mut from = wide(path.as_os_str());
    from.push(0);
    let mut flags = FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT;
    if recycle {
        flags |= FOF_ALLOWUNDO;
    }
    unsafe {
        let com = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut op: SHFILEOPSTRUCTW = std::mem::zeroed();
        op.wFunc = FO_DELETE;
        op.pFrom = from.as_ptr();
        op.fFlags = flags as u16;
        let code = SHFileOperationW(&mut op);
        let aborted = op.fAnyOperationsAborted != 0;
        if com >= 0 {
            CoUninitialize();
        }
        if code == 0 && !aborted {
            Ok(())
        } else if aborted {
            Err("the operation was cancelled".into())
        } else {
            Err(file_op_error(code))
        }
    }
}

/// SHFileOperation returns its own legacy codes, plus some Win32 ones.
fn file_op_error(code: i32) -> String {
    match code {
        5 => "access denied (try running as administrator)".into(),
        32 => "it is in use by another program".into(),
        0x7C | 0x402 | 2 | 3 => "it no longer exists".into(),
        0x78 => "access denied (try running as administrator)".into(),
        _ => format!("Windows error {code:#x}"),
    }
}

/// Shows the classic "Browse for folder" dialog. Blocks until it closes.
pub fn browse_folder(title: &str) -> Option<PathBuf> {
    let title = wide(title);
    unsafe {
        let com = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut info: BROWSEINFOW = std::mem::zeroed();
        info.lpszTitle = title.as_ptr();
        info.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
        let pidl = SHBrowseForFolderW(&info);
        let mut result = None;
        if !pidl.is_null() {
            let mut buf = [0u16; 32_768];
            if SHGetPathFromIDListW(pidl, buf.as_mut_ptr()) != 0 {
                let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                result = Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
            }
            CoTaskMemFree(pidl as *const _);
        }
        if com >= 0 {
            CoUninitialize();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::split_command;

    #[test]
    fn splits_commands() {
        let none = |f: &str| (f.to_owned(), None);
        assert_eq!(split_command("notepad"), none("notepad"));
        assert_eq!(
            split_command("notepad  a b.txt"),
            ("notepad".into(), Some("a b.txt".into()))
        );
        assert_eq!(
            split_command(r#""C:\Program Files\x.exe" -v"#),
            (r"C:\Program Files\x.exe".into(), Some("-v".into()))
        );
        assert_eq!(split_command(r#""unterminated"#), none("unterminated"));
    }
}
