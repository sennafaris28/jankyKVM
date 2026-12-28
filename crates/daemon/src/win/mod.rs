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

/// Close this process's console window if no other process uses it.
pub fn close_own_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut pids = [0u32; 2];
    // SAFETY: `pids` is writable for the 2 entries we announce. Returns how
    // many processes share our console (0: we have none).
    let n = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
    if n == 1 {
        // SAFETY: no arguments; detaches us from our console. std treats
        // writes to the then-invalid std handles as if they succeeded.
        unsafe { FreeConsole() };
    }
}

/// Play a complete WAV file from memory; returns when it's finished.
pub fn play_wav(wav: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC};
    // SAFETY: with SND_MEMORY the "name" points to a WAV image. `wav` is one we
    // built ourselves (`Pcm::to_wav`), and SND_SYNC means it's only read
    // during this call.
    let ok = unsafe {
        PlaySoundW(
            wav.as_ptr().cast(),
            std::ptr::null_mut(),
            SND_MEMORY | SND_SYNC | SND_NODEFAULT,
        )
    };
    if ok == 0 {
        return Err("Windows couldn't play the sound (no audio device?)".into());
    }
    Ok(())
}

/// The standard "Open" dialog for a .wav, in front of the current window.
/// `None`: cancelled. Blocks, so call it off the UI thread.
pub fn pick_wav() -> Option<String> {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let filter = wide("Sound files (*.wav)\0*.wav\0");
    let title = wide("Choose a sound");
    let mut file = vec![0u16; 2048];
    // SAFETY: plain query, no arguments. The user just clicked our button.
    let owner = unsafe { GetForegroundWindow() };
    let mut o = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_HIDEREADONLY,
        ..Default::default()
    };
    // SAFETY: COM is set up for this thread around the dialog (its shell
    // extensions need it). Every pointer in `o` is to a buffer above that
    // outlives the call; `filter` ends in two NULs, the others in one.
    let picked = unsafe {
        let com = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let r = GetOpenFileNameW(&mut o);
        if com >= 0 {
            CoUninitialize();
        }
        r != 0
    };
    let end = file.iter().position(|c| *c == 0).unwrap_or(0);
    (picked && end > 0).then(|| String::from_utf16_lossy(&file[..end]))
}
