//! Signed-in user sessions (Remote Desktop Services API) and the Users
//! page's actions: disconnect, sign off, send a message.
//!
//! The list is read by the sampler while the Users page is visible; the
//! actions run on their own threads (they can block).

use std::ptr;

use windows_sys::Win32::System::RemoteDesktop::{
    WTSActive, WTSDisconnectSession, WTSDisconnected, WTSDomainName, WTSEnumerateSessionsW, WTSFreeMemory,
    WTSLogoffSession, WTSQuerySessionInformationW, WTSSendMessageW, WTSUserName, WTS_CONNECTSTATE_CLASS,
    WTS_CURRENT_SERVER_HANDLE, WTS_INFO_CLASS, WTS_SESSION_INFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserSession {
    pub id: u32,
    /// `user` or `DOMAIN\user`.
    pub user: String,
    pub state: SessionState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Active,
    Disconnected,
    Other,
}

impl SessionState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Disconnected => "Disconnected",
            Self::Other => "",
        }
    }

    fn of(s: WTS_CONNECTSTATE_CLASS) -> Self {
        if s == WTSActive {
            Self::Active
        } else if s == WTSDisconnected {
            Self::Disconnected
        } else {
            Self::Other
        }
    }
}

fn query_string(session: u32, class: WTS_INFO_CLASS) -> Option<String> {
    let mut buf: windows_sys::core::PWSTR = ptr::null_mut();
    let mut bytes = 0u32;
    if unsafe { WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, session, class, &mut buf, &mut bytes) } == 0 || buf.is_null() {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(buf, bytes as usize / 2) };
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let s = String::from_utf16_lossy(&units[..end]);
    unsafe { WTSFreeMemory(buf.cast()) };
    Some(s)
}

/// Sessions with a signed-in user (not the services session or listeners).
pub fn sessions() -> Vec<UserSession> {
    let mut info: *mut WTS_SESSION_INFOW = ptr::null_mut();
    let mut count = 0u32;
    if unsafe { WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut info, &mut count) } == 0 || info.is_null() {
        return Vec::new();
    }
    let list = unsafe { std::slice::from_raw_parts(info, count as usize) };
    let mut out: Vec<UserSession> = list
        .iter()
        .filter_map(|s| {
            let user = query_string(s.SessionId, WTSUserName).filter(|u| !u.is_empty())?;
            let domain = query_string(s.SessionId, WTSDomainName).unwrap_or_default();
            let user = if domain.is_empty() { user } else { format!("{domain}\\{user}") };
            Some(UserSession { id: s.SessionId, user, state: SessionState::of(s.State) })
        })
        .collect();
    unsafe { WTSFreeMemory(info.cast()) };
    out.sort_by_key(|s| s.id);
    out
}

fn last_error(what: &str) -> String {
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    if code == 5 {
        format!("Could not {what}: access denied (try running as administrator).")
    } else {
        format!("Could not {what} (error {code}).")
    }
}

pub fn disconnect(session: u32) -> Result<(), String> {
    if unsafe { WTSDisconnectSession(WTS_CURRENT_SERVER_HANDLE, session, 0) } != 0 {
        Ok(())
    } else {
        Err(last_error("disconnect the session"))
    }
}

pub fn sign_off(session: u32) -> Result<(), String> {
    if unsafe { WTSLogoffSession(WTS_CURRENT_SERVER_HANDLE, session, 0) } != 0 {
        Ok(())
    } else {
        Err(last_error("sign off the user"))
    }
}

/// Shows a message box in the session; doesn't wait for it to be closed.
pub fn send_message(session: u32, title: &str, text: &str) -> Result<(), String> {
    let title: Vec<u16> = title.encode_utf16().collect();
    let text: Vec<u16> = text.encode_utf16().collect();
    let mut response = 0;
    let ok = unsafe {
        WTSSendMessageW(
            WTS_CURRENT_SERVER_HANDLE,
            session,
            title.as_ptr(),
            (title.len() * 2) as u32,
            text.as_ptr(),
            (text.len() * 2) as u32,
            MB_OK | MB_ICONINFORMATION,
            0,
            &mut response,
            0,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(last_error("send the message"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lists_sessions() {
        let s = super::sessions();
        eprintln!("sessions: {s:?}");
    }
}
