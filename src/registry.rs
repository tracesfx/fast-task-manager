//! Small registry helpers: list a key's values, read a DWORD or string,
//! write a binary value. Always the 64-bit view (`KEY_WOW64_64KEY`), so
//! `WOW6432Node` paths are addressed explicitly.

use std::ptr;

use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW, HKEY, KEY_READ, KEY_WOW64_64KEY,
    REG_BINARY, REG_EXPAND_SZ, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
};

pub use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

use crate::shell::wide;

/// One value of a key.
pub struct Value {
    pub name: String,
    pub kind: u32,
    pub data: Vec<u8>,
}

impl Value {
    /// The data as text, for `REG_SZ` / `REG_EXPAND_SZ` (not expanded).
    pub fn text(&self) -> Option<String> {
        if self.kind != REG_SZ && self.kind != REG_EXPAND_SZ {
            return None;
        }
        let units: Vec<u16> = self.data.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        Some(String::from_utf16_lossy(&units[..end]))
    }
}

/// All values of `root\subkey`; empty if the key doesn't exist.
pub fn values(root: HKEY, subkey: &str) -> Vec<Value> {
    let mut key: HKEY = ptr::null_mut();
    let path = wide(subkey);
    if unsafe { RegOpenKeyExW(root, path.as_ptr(), 0, KEY_READ | KEY_WOW64_64KEY, &mut key) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut name = vec![0u16; 16_384];
    let mut data = vec![0u8; 4096];
    let mut index = 0;
    loop {
        let mut name_len = name.len() as u32;
        let mut data_len = data.len() as u32;
        let mut kind = 0u32;
        let rc = unsafe {
            RegEnumValueW(key, index, name.as_mut_ptr(), &mut name_len, ptr::null(), &mut kind, data.as_mut_ptr(), &mut data_len)
        };
        match rc {
            0 => {
                out.push(Value {
                    name: String::from_utf16_lossy(&name[..name_len as usize]),
                    kind,
                    data: data[..data_len as usize].to_vec(),
                });
                index += 1;
            }
            // ERROR_MORE_DATA: grow and retry the same index.
            234 if data.len() < (1 << 20) => data.resize(data.len() * 4, 0),
            _ => break,
        }
    }
    unsafe { RegCloseKey(key) };
    out
}

pub fn dword(root: HKEY, subkey: &str, name: &str) -> Option<u32> {
    let (subkey, name) = (wide(subkey), wide(name));
    let mut v = 0u32;
    let mut size = 4u32;
    let rc = unsafe {
        RegGetValueW(
            root,
            subkey.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            ptr::null_mut(),
            ptr::from_mut(&mut v).cast(),
            &mut size,
        )
    };
    (rc == 0).then_some(v)
}

pub fn string(root: HKEY, subkey: &str, name: &str) -> Option<String> {
    let (subkey, name) = (wide(subkey), wide(name));
    let mut buf = vec![0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            root,
            subkey.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// Writes a `REG_BINARY` value, creating the key if needed. Returns the
/// Win32 error on failure (5 = access denied).
pub fn set_binary(root: HKEY, subkey: &str, name: &str, data: &[u8]) -> Result<(), u32> {
    let (subkey, name) = (wide(subkey), wide(name));
    let rc = unsafe { RegSetKeyValueW(root, subkey.as_ptr(), name.as_ptr(), REG_BINARY, data.as_ptr().cast(), data.len() as u32) };
    if rc == 0 {
        Ok(())
    } else {
        Err(rc)
    }
}

/// The Windows build number (22000+ is Windows 11).
pub fn windows_build() -> u32 {
    string(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuildNumber")
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_registry() {
        assert!(windows_build() >= 10_000);
        let v = values(HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        assert!(v.iter().any(|v| v.name == "CurrentBuildNumber" && v.text().is_some()));
        assert!(values(HKEY_CURRENT_USER, r"Software\No\Such\Key\FTM").is_empty());
    }
}
