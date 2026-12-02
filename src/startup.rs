//! Startup apps: programs Windows starts at sign-in, from the `Run` registry
//! keys and the Startup folders, with their enabled state from
//! `Explorer\StartupApproved` (the same values Task Manager reads and
//! writes, so a toggle here shows there too).
//!
//! Listing reads version resources, so it runs on a background thread.

use std::path::PathBuf;

use windows_sys::Win32::System::Registry::HKEY;
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_CommonStartup, FOLDERID_Startup};

use crate::registry::{self, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use crate::source::extras::version_strings;

const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// This user (HKCU, own Startup folder).
    User,
    /// All users (HKLM, common Startup folder); changing it needs admin.
    Machine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Approved {
    Run,
    Run32,
    StartupFolder,
}

#[derive(Clone, Debug)]
pub struct StartupEntry {
    pub name: String,
    /// The command line, or the shortcut's path for Startup folder items.
    pub command: String,
    pub exe: Option<PathBuf>,
    pub publisher: Option<String>,
    pub enabled: bool,
    pub scope: Scope,
    /// Where it comes from, for display ("HKCU Run", "Startup folder", ...).
    pub location: &'static str,
    approved: Approved,
    /// Value name under `StartupApproved\<approved>`.
    approved_name: String,
}

impl StartupEntry {
    fn approved_root(&self) -> HKEY {
        match self.scope {
            Scope::User => HKEY_CURRENT_USER,
            Scope::Machine => HKEY_LOCAL_MACHINE,
        }
    }

    fn approved_key(&self) -> String {
        let sub = match self.approved {
            Approved::Run => "Run",
            Approved::Run32 => "Run32",
            Approved::StartupFolder => "StartupFolder",
        };
        format!(r"{APPROVED}\{sub}")
    }
}

/// `StartupApproved` data: an odd first byte means disabled; no value means
/// enabled.
pub fn is_enabled(data: Option<&[u8]>) -> bool {
    data.and_then(|d| d.first()).is_none_or(|b| b & 1 == 0)
}

/// The value Task Manager writes: 02 (enabled) or 03 + the time it was
/// disabled (FILETIME).
pub fn approved_value(enabled: bool, filetime: u64) -> [u8; 12] {
    let mut v = [0u8; 12];
    if enabled {
        v[0] = 2;
    } else {
        v[0] = 3;
        v[4..].copy_from_slice(&filetime.to_le_bytes());
    }
    v
}

/// The executable of a command line: a quoted path, else everything up to
/// the first ".exe", else the first word.
pub fn command_exe(command: &str) -> Option<PathBuf> {
    let c = command.trim();
    let path = if let Some(rest) = c.strip_prefix('"') {
        &rest[..rest.find('"')?]
    } else if let Some(i) = c.to_ascii_lowercase().find(".exe") {
        &c[..i + 4]
    } else {
        c.split_whitespace().next()?
    };
    (!path.is_empty()).then(|| PathBuf::from(crate::app::expand_env(path)))
}

/// The local target path of a shell link (.lnk), from its LinkInfo
/// structure (MS-SHLLINK). `None` for links to non-file targets.
pub fn lnk_target(data: &[u8]) -> Option<PathBuf> {
    let u16_at = |o: usize| Some(u16::from_le_bytes(data.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(data.get(o..o + 4)?.try_into().ok()?));
    if u32_at(0)? != 0x4C {
        return None;
    }
    let flags = u32_at(0x14)?;
    let mut pos = 0x4C;
    if flags & 1 != 0 {
        // HasLinkTargetIDList: skip it.
        pos += 2 + usize::from(u16_at(pos)?);
    }
    if flags & 2 == 0 {
        return None; // no LinkInfo
    }
    let info = pos;
    let header_size = u32_at(info + 4)? as usize;
    let info_flags = u32_at(info + 8)?;
    if info_flags & 1 == 0 {
        return None; // no local base path (network link)
    }
    let suffix_ansi = |o: usize| -> Option<String> {
        let s = data.get(info + o..)?;
        let end = s.iter().position(|&b| b == 0)?;
        Some(s[..end].iter().map(|&b| b as char).collect())
    };
    let utf16_at = |o: usize| -> Option<String> {
        let s = data.get(info + o..)?;
        let units: Vec<u16> = s.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).take_while(|&u| u != 0).collect();
        Some(String::from_utf16_lossy(&units))
    };
    let (base, suffix) = if header_size >= 0x24 {
        (utf16_at(u32_at(info + 0x1C)? as usize)?, utf16_at(u32_at(info + 0x20)? as usize).unwrap_or_default())
    } else {
        (suffix_ansi(u32_at(info + 0x10)? as usize)?, suffix_ansi(u32_at(info + 0x18)? as usize).unwrap_or_default())
    };
    (!base.is_empty()).then(|| PathBuf::from(base + &suffix))
}

fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    if unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) } < 0 || p.is_null() {
        return None;
    }
    let mut len = 0;
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
    unsafe { windows_sys::Win32::System::Com::CoTaskMemFree(p.cast()) };
    Some(PathBuf::from(s))
}

fn approved_values(root: HKEY, sub: &str) -> Vec<registry::Value> {
    registry::values(root, &format!(r"{APPROVED}\{sub}"))
}

/// Every startup entry, sorted by name.
pub fn list() -> Vec<StartupEntry> {
    let mut out = Vec::new();
    let run_keys = [
        (HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Run", Scope::User, Approved::Run, "Registry (this user)"),
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run", Scope::Machine, Approved::Run, "Registry (all users)"),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Run",
            Scope::Machine,
            Approved::Run32,
            "Registry (all users, 32-bit)",
        ),
    ];
    for (root, key, scope, approved, location) in run_keys {
        let approved_root = if scope == Scope::User { HKEY_CURRENT_USER } else { HKEY_LOCAL_MACHINE };
        let states = approved_values(approved_root, if approved == Approved::Run { "Run" } else { "Run32" });
        for v in registry::values(root, key) {
            let Some(command) = v.text() else { continue };
            if v.name.is_empty() || command.trim().is_empty() {
                continue;
            }
            let state = states.iter().find(|s| s.name.eq_ignore_ascii_case(&v.name));
            out.push(StartupEntry {
                exe: command_exe(&command),
                name: v.name.clone(),
                command,
                publisher: None,
                enabled: is_enabled(state.map(|s| s.data.as_slice())),
                scope,
                location,
                approved,
                approved_name: v.name,
            });
        }
    }
    let folders = [
        (&FOLDERID_Startup, Scope::User, HKEY_CURRENT_USER, "Startup folder (this user)"),
        (&FOLDERID_CommonStartup, Scope::Machine, HKEY_LOCAL_MACHINE, "Startup folder (all users)"),
    ];
    for (id, scope, approved_root, location) in folders {
        let Some(dir) = known_folder(id) else { continue };
        let states = approved_values(approved_root, "StartupFolder");
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            let file = e.file_name().to_string_lossy().into_owned();
            if file.eq_ignore_ascii_case("desktop.ini") || !path.is_file() {
                continue;
            }
            let is_lnk = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk"));
            let exe = if is_lnk { std::fs::read(&path).ok().and_then(|d| lnk_target(&d)) } else { Some(path.clone()) };
            let state = states.iter().find(|s| s.name.eq_ignore_ascii_case(&file));
            out.push(StartupEntry {
                name: path.file_stem().map_or(file.clone(), |s| s.to_string_lossy().into_owned()),
                command: path.display().to_string(),
                exe,
                publisher: None,
                enabled: is_enabled(state.map(|s| s.data.as_slice())),
                scope,
                location,
                approved: Approved::StartupFolder,
                approved_name: file,
            });
        }
    }
    for e in &mut out {
        if let Some(exe) = &e.exe {
            let (description, company) = version_strings(exe);
            e.publisher = company;
            // A friendlier name than a registry value like "SecurityHealth".
            if let Some(d) = description.filter(|d| e.approved != Approved::StartupFolder && d.len() < 60) {
                e.name = d;
            }
        }
    }
    out.sort_by_key(|e| e.name.to_lowercase());
    out
}

/// Enables or disables an entry. Machine-wide entries need admin; the
/// error is a message for a toast.
pub fn set_enabled(e: &StartupEntry, enabled: bool) -> Result<(), String> {
    let mut ft = unsafe { std::mem::zeroed() };
    unsafe { GetSystemTimeAsFileTime(&mut ft) };
    let now = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    registry::set_binary(e.approved_root(), &e.approved_key(), &e.approved_name, &approved_value(enabled, now)).map_err(|code| {
        if code == 5 {
            format!("Changing {} needs administrator rights.", e.name)
        } else {
            format!("Could not change {} (error {code}).", e.name)
        }
    })
}

/// How long the firmware took before Windows started at the last boot
/// ("Last BIOS time"), if Windows recorded it.
pub fn last_bios_time() -> Option<std::time::Duration> {
    registry::dword(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Session Manager\Power", "FwPOSTTime")
        .filter(|&ms| ms > 0)
        .map(|ms| std::time::Duration::from_millis(u64::from(ms)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_and_state() {
        assert_eq!(command_exe(r#""C:\Program Files\A\a.exe" --min"#), Some(PathBuf::from(r"C:\Program Files\A\a.exe")));
        assert_eq!(command_exe(r"C:\Program Files\B\b.EXE /background"), Some(PathBuf::from(r"C:\Program Files\B\b.EXE")));
        assert_eq!(command_exe("rundll32 x.dll,Start"), Some(PathBuf::from("rundll32")));
        assert_eq!(command_exe("  "), None);
        assert!(is_enabled(None));
        assert!(is_enabled(Some(&[2, 0, 0])));
        assert!(is_enabled(Some(&[6, 0])));
        assert!(!is_enabled(Some(&[3, 0, 0])));
        assert!(is_enabled(Some(&approved_value(true, 5))));
        let off = approved_value(false, 0x0102_0304_0506_0708);
        assert!(!is_enabled(Some(&off)));
        assert_eq!(&off[4..], &0x0102_0304_0506_0708u64.to_le_bytes());
    }

    /// A minimal .lnk with only a LinkInfo (ANSI and Unicode variants).
    fn lnk(unicode: bool, base: &str, suffix: &str) -> Vec<u8> {
        let mut d = vec![0u8; 0x4C];
        d[0] = 0x4C;
        d[0x14] = 2; // HasLinkInfo
        let header = if unicode { 0x24usize } else { 0x1C };
        let mut info = vec![0u8; header];
        let mut strings = Vec::new();
        let put = |s: &str, wide: bool, strings: &mut Vec<u8>| {
            let off = header + strings.len();
            if wide {
                for u in s.encode_utf16().chain([0]) {
                    strings.extend(u.to_le_bytes());
                }
            } else {
                strings.extend(s.bytes().chain([0]));
            }
            off as u32
        };
        let base_off = put(base, unicode, &mut strings);
        let suffix_off = put(suffix, unicode, &mut strings);
        info[4..8].copy_from_slice(&(header as u32).to_le_bytes());
        info[8..12].copy_from_slice(&1u32.to_le_bytes());
        if unicode {
            info[0x1C..0x20].copy_from_slice(&base_off.to_le_bytes());
            info[0x20..0x24].copy_from_slice(&suffix_off.to_le_bytes());
        } else {
            info[0x10..0x14].copy_from_slice(&base_off.to_le_bytes());
            info[0x18..0x1C].copy_from_slice(&suffix_off.to_le_bytes());
        }
        info.extend(strings);
        let size = info.len() as u32;
        info[0..4].copy_from_slice(&size.to_le_bytes());
        d.extend(info);
        d
    }

    #[test]
    fn reads_shortcut_targets() {
        assert_eq!(lnk_target(&lnk(false, r"C:\Apps\x.exe", "")), Some(PathBuf::from(r"C:\Apps\x.exe")));
        assert_eq!(lnk_target(&lnk(true, r"C:\Apps\", "ü.exe")), Some(PathBuf::from(r"C:\Apps\ü.exe")));
        assert_eq!(lnk_target(b"not a link"), None);
    }

    #[test]
    fn lists_without_failing() {
        let entries = list();
        eprintln!("{} startup entries; last BIOS time {:?}", entries.len(), last_bios_time());
    }
}
