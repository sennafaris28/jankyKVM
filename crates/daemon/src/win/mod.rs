//! Small Win32 helpers shared by the daemon's Windows modules (FFI only).
#![allow(unsafe_code)]

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Threading::OpenProcessToken;

/// Owned kernel handle, closed on drop.
pub struct Handle(pub HANDLE);

// SAFETY: a kernel handle is a process-wide value, valid on any thread; the
// owner type only closes it (once, on drop). No thread-affine state.
unsafe impl Send for Handle {}

impl Handle {
    pub fn new(h: HANDLE) -> Result<Self, String> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            Err(last_error("opening handle"))
        } else {
            Ok(Self(h))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: we own this handle (constructed from a successful open) and
        // close it exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

pub fn last_error(what: &str) -> String {
    // SAFETY: reads the calling thread's last-error value; no arguments.
    let code = unsafe { GetLastError() };
    format!(
        "{what}: {} (code {code})",
        std::io::Error::from_raw_os_error(code as i32)
    )
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// String SID (`S-1-5-21-…`) of the user owning `process` (needs
/// PROCESS_QUERY_LIMITED_INFORMATION on it).
pub fn process_user_sid(process: HANDLE) -> Result<String, String> {
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is a valid process handle; `tok` receives a new handle.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut tok) } == 0 {
        return Err(last_error("OpenProcessToken"));
    }
    let tok = Handle(tok);
    // TOKEN_USER holds a pointer into the same buffer; a u64 buffer keeps it aligned.
    let mut buf = vec![0u64; 64];
    let mut len = 0u32;
    // SAFETY: `buf` has `buf.len() * 8` writable bytes, which is what we pass.
    let ok = unsafe {
        GetTokenInformation(
            tok.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut len,
        )
    };
    if ok == 0 {
        return Err(last_error("GetTokenInformation(TokenUser)"));
    }
    // SAFETY: on success the buffer starts with a TOKEN_USER; it's 8-aligned.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: `user.User.Sid` points into `buf`, which is alive; `s` receives a
    // LocalAlloc'd NUL-terminated string that we free below.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut s) } == 0 {
        return Err(last_error("ConvertSidToStringSidW"));
    }
    // SAFETY: `s` is a valid NUL-terminated UTF-16 string from the call above.
    let out = unsafe {
        let len = (0..).take_while(|&i| *s.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(s, len))
    };
    // SAFETY: `s` was allocated by ConvertSidToStringSidW with LocalAlloc.
    unsafe { LocalFree(s as HLOCAL) };
    Ok(out)
}

pub fn my_sid() -> Result<String, String> {
    // SAFETY: pseudo-handle for the current process; never needs closing.
    process_user_sid(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() })
}
