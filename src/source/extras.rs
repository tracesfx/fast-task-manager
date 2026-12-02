//! Per-process details that need their own queries (command line, user,
//! version info, platform, elevation, UAC virtualization, DEP).
//!
//! Fetched once per process lifetime and only while something visible needs
//! them (`Demand::extras`). Each sample spends at most a small time budget
//! on new processes; the rest are picked up by the next samples. User names
//! are cached per SID and version info per executable path, so they are
//! looked up once no matter how many processes share them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::time::Instant;

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, LookupAccountSidW, TokenElevation, TokenUser, TokenVirtualizationAllowed,
    TokenVirtualizationEnabled, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows_sys::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64, IMAGE_FILE_MACHINE_I386,
    IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows_sys::Win32::System::Threading::{
    GetProcessDEPPolicy, IsWow64Process2, OpenProcessToken, PROCESS_DEP_ENABLE, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::handle::ProcHandle;
use crate::model::{Platform, ProcExtras, Virtualization};
use crate::shell::wide;

const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;

#[derive(Default)]
pub struct ExtrasCache {
    procs: HashMap<(u32, u64), (Arc<ProcExtras>, u64)>,
    users: HashMap<Vec<u8>, Option<String>>,
    versions: HashMap<PathBuf, (Option<String>, Option<String>)>,
    generation: u64,
}

impl ExtrasCache {
    /// Call once per sample before `get`.
    pub fn begin(&mut self) {
        self.generation += 1;
    }

    /// Extras for a process, fetching them if not cached and there is time
    /// left before `deadline`.
    pub fn get(&mut self, pid: u32, start_time: u64, exe: Option<&Path>, deadline: Instant) -> Option<Arc<ProcExtras>> {
        let gen = self.generation;
        if let Some((extras, seen)) = self.procs.get_mut(&(pid, start_time)) {
            *seen = gen;
            return Some(Arc::clone(extras));
        }
        if Instant::now() >= deadline {
            return None;
        }
        let extras = Arc::new(self.fetch(pid, exe));
        self.procs.insert((pid, start_time), (Arc::clone(&extras), gen));
        Some(extras)
    }

    /// Forget processes not seen in this sample. Call after the `get`s.
    pub fn end(&mut self) {
        let gen = self.generation;
        self.procs.retain(|_, (_, seen)| *seen == gen);
    }

    pub fn is_empty(&self) -> bool {
        self.procs.is_empty() && self.users.is_empty() && self.versions.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn fetch(&mut self, pid: u32, exe: Option<&Path>) -> ProcExtras {
        let mut x = ProcExtras::default();
        if let Some(exe) = exe {
            let (description, company) = self
                .versions
                .entry(exe.to_path_buf())
                .or_insert_with(|| version_strings(exe))
                .clone();
            x.description = description;
            x.company = company;
        }
        if pid <= 4 {
            return x;
        }
        let Some(h) = ProcHandle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
            return x;
        };
        x.command_line = command_line(&h);
        x.platform = platform(&h);
        x.dep = match x.platform {
            Some(Platform::X64 | Platform::Arm64) => Some(true), // always on for 64-bit
            Some(_) => dep_enabled(&h),
            None => None,
        };
        if let Some(token) = Token::open(&h) {
            x.elevated = token.u32_info(TokenElevation).map(|v| v != 0);
            x.virtualization = match (
                token.u32_info(TokenVirtualizationAllowed),
                token.u32_info(TokenVirtualizationEnabled),
            ) {
                (Some(0), _) => Some(Virtualization::NotAllowed),
                (Some(_), Some(0)) => Some(Virtualization::Disabled),
                (Some(_), Some(_)) => Some(Virtualization::Enabled),
                _ => None,
            };
            if let Some(sid) = token.user_sid() {
                x.user = self.users.entry(sid).or_insert_with_key(|sid| account_name(sid)).clone();
            }
        }
        x
    }
}

fn command_line(h: &ProcHandle) -> Option<String> {
    // The result is a UNICODE_STRING header followed by the text it points to.
    let mut buf: Vec<u64> = vec![0; 512];
    for _ in 0..4 {
        let mut needed = 0u32;
        let status = unsafe {
            NtQueryInformationProcess(
                h.0,
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut needed,
            )
        };
        if matches!(status, STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_TOO_SMALL | STATUS_BUFFER_OVERFLOW) {
            buf = vec![0; (needed as usize).div_ceil(8) + 1];
            continue;
        }
        if status < 0 {
            return None;
        }
        let base = buf.as_ptr() as usize;
        let end = base + buf.len() * 8;
        // SAFETY: the buffer starts with a UNICODE_STRING (len, max, ptr).
        let len = usize::from(unsafe { *buf.as_ptr().cast::<u16>() });
        let ptr = unsafe { *buf.as_ptr().cast::<u8>().add(8).cast::<usize>() };
        if len == 0 {
            return Some(String::new());
        }
        if ptr < base || ptr + len > end || !ptr.is_multiple_of(2) {
            return None;
        }
        let units = unsafe { std::slice::from_raw_parts(ptr as *const u16, len / 2) };
        return Some(String::from_utf16_lossy(units));
    }
    None
}

fn platform(h: &ProcHandle) -> Option<Platform> {
    let (mut process, mut native): (IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE) = (0, 0);
    if unsafe { IsWow64Process2(h.0, &mut process, &mut native) } == 0 {
        return None;
    }
    let machine = if process == IMAGE_FILE_MACHINE_UNKNOWN { native } else { process };
    Some(match machine {
        IMAGE_FILE_MACHINE_AMD64 => Platform::X64,
        IMAGE_FILE_MACHINE_ARM64 => Platform::Arm64,
        IMAGE_FILE_MACHINE_I386 => Platform::X86,
        _ => Platform::Other,
    })
}

fn dep_enabled(h: &ProcHandle) -> Option<bool> {
    let (mut flags, mut permanent) = (0u32, 0i32);
    (unsafe { GetProcessDEPPolicy(h.0, &mut flags, &mut permanent) } != 0).then_some(flags & PROCESS_DEP_ENABLE != 0)
}

struct Token(HANDLE);

impl Token {
    fn open(h: &ProcHandle) -> Option<Self> {
        let mut token: HANDLE = ptr::null_mut();
        (unsafe { OpenProcessToken(h.0, TOKEN_QUERY, &mut token) } != 0).then_some(Self(token))
    }

    fn info(&self, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u64>> {
        let mut needed = 0u32;
        unsafe { GetTokenInformation(self.0, class, ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        let ok = unsafe { GetTokenInformation(self.0, class, buf.as_mut_ptr().cast(), needed, &mut needed) };
        (ok != 0).then_some(buf)
    }

    fn u32_info(&self, class: TOKEN_INFORMATION_CLASS) -> Option<u32> {
        let mut v = 0u32;
        let mut len = 0u32;
        let ok = unsafe { GetTokenInformation(self.0, class, ptr::from_mut(&mut v).cast(), 4, &mut len) };
        const _: () = assert!(size_of::<TOKEN_ELEVATION>() == 4);
        (ok != 0).then_some(v)
    }

    /// The user's SID, as bytes (also the cache key for its name).
    fn user_sid(&self) -> Option<Vec<u8>> {
        let buf = self.info(TokenUser)?;
        // SAFETY: TokenUser returns a TOKEN_USER whose SID points into `buf`.
        let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
        let sid = user.User.Sid;
        if sid.is_null() {
            return None;
        }
        let len = unsafe { GetLengthSid(sid) } as usize;
        let start = buf.as_ptr() as usize;
        if (sid as usize) < start || sid as usize + len > start + buf.len() * 8 {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), len) }.to_vec())
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// `DOMAIN\user` for a SID. Can be slow (it may ask a domain controller),
/// hence the cache.
fn account_name(sid: &[u8]) -> Option<String> {
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
    let mut kind = 0;
    let ok = unsafe {
        LookupAccountSidW(
            ptr::null(),
            sid.as_ptr().cast_mut().cast(),
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    if ok == 0 {
        return None;
    }
    let name = String::from_utf16_lossy(&name[..name_len as usize]);
    let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
    Some(if domain.is_empty() { name } else { format!("{domain}\\{name}") })
}

/// FileDescription and CompanyName from an executable's version resource.
pub fn version_strings(exe: &Path) -> (Option<String>, Option<String>) {
    let path = wide(exe.as_os_str());
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), ptr::null_mut()) };
    if size == 0 {
        return (None, None);
    }
    let mut data = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
        return (None, None);
    }
    let query = |key: &str| -> Option<(*const u8, u32)> {
        let key = wide(key);
        let mut ptr: *mut core::ffi::c_void = ptr::null_mut();
        let mut len = 0u32;
        let ok = unsafe { VerQueryValueW(data.as_ptr().cast(), key.as_ptr(), &mut ptr, &mut len) };
        (ok != 0 && !ptr.is_null() && len > 0).then_some((ptr as *const u8, len))
    };
    // Language/code page pairs; fall back to US English, Unicode / Western.
    let mut langs = vec![(0x0409u16, 0x04B0u16), (0x0409, 0x04E4)];
    if let Some((ptr, len)) = query(r"\VarFileInfo\Translation") {
        let pairs = unsafe { std::slice::from_raw_parts(ptr.cast::<[u16; 2]>(), len as usize / 4) };
        langs.splice(0..0, pairs.iter().map(|&[l, c]| (l, c)));
    }
    let string = |name: &str| {
        langs.iter().find_map(|(lang, cp)| {
            let (ptr, len) = query(&format!(r"\StringFileInfo\{lang:04x}{cp:04x}\{name}"))?;
            let units = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), len as usize) };
            let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
            let s = String::from_utf16_lossy(&units[..end]).trim().to_owned();
            (!s.is_empty()).then_some(s)
        })
    };
    (string("FileDescription"), string("CompanyName"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reads_own_process() {
        let mut cache = ExtrasCache::default();
        cache.begin();
        let me = std::process::id();
        let exe = std::env::current_exe().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let x = cache.get(me, 1, Some(&exe), deadline).unwrap();
        let cmd = x.command_line.as_deref().expect("command line");
        let stem = exe.file_stem().unwrap().to_string_lossy().to_lowercase();
        assert!(cmd.to_lowercase().contains(&stem), "{cmd}");
        assert!(x.user.as_deref().is_some_and(|u| !u.is_empty()));
        assert_eq!(x.platform, Some(Platform::X64));
        assert_eq!(x.dep, Some(true));
        assert!(x.elevated.is_some());
        assert!(x.virtualization.is_some());

        // Cached: the same Arc comes back, even past the deadline.
        let again = cache.get(me, 1, Some(&exe), Instant::now()).unwrap();
        assert!(Arc::ptr_eq(&x, &again));
        cache.end();
        assert!(!cache.is_empty());
        cache.begin();
        cache.end();
        assert!(cache.procs.is_empty());
    }

    #[test]
    fn over_budget_returns_none() {
        let mut cache = ExtrasCache::default();
        cache.begin();
        assert!(cache.get(std::process::id(), 1, None, Instant::now()).is_none());
    }

    #[test]
    fn reads_version_info_of_system_dll() {
        let windir = std::env::var_os("SystemRoot").unwrap();
        let notepad = PathBuf::from(windir).join("System32").join("kernel32.dll");
        let (desc, company) = version_strings(&notepad);
        assert!(desc.is_some_and(|d| !d.is_empty()));
        assert!(company.is_some_and(|c| c.contains("Microsoft")));
    }
}
