//! Desktop icon positions through Explorer's own desktop view
//! (`IShellWindows::FindWindowSW(CSIDL_DESKTOP)` → `IShellBrowser` →
//! `IFolderView`), the documented way to read and move desktop icons. Which
//! arrangement belongs to which monitor layout is `jankykvm_core::icons`.
//!
//! All COM work runs on its own short-lived STA thread, so the caller's
//! thread (the daemon loop) never gets COM initialised on it.

use std::time::Duration;

use jankykvm_core::display::Display;
use jankykvm_core::icons::{self, IconStore, Icons};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IServiceProvider,
};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_I4};
use windows::Win32::UI::Shell::Common::{ITEMIDLIST, STRRET};
use windows::Win32::UI::Shell::{
    CSIDL_DESKTOP, FWF_AUTOARRANGE, IEnumIDList, IFolderView, IFolderView2, ILFree, IShellBrowser,
    IShellFolder, IShellWindows, SHGDN_FORPARSING, SID_STopLevelBrowser, SVGIO_ALLVIEW,
    SVSI_POSITIONITEM, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellWindows, StrRetToStrW,
};
use windows::core::{Interface, PWSTR};

/// Explorer reflows the icons a moment after the display change lands.
const SETTLE: Duration = Duration::from_millis(1500);
/// ...and sometimes once more; check again after this and re-apply.
const RECHECK: Duration = Duration::from_millis(2500);

/// Before a switch: remember the icons for the layout they're arranged for.
pub(crate) fn save(before: &[Display], notes: &mut Vec<String>) {
    let (Some(layout), Some(path)) = (icons::layout_key(before), IconStore::default_path()) else {
        return;
    };
    match on_sta(read) {
        Ok(r) if r.auto_arrange => {}
        Ok(r) => {
            let mut store = IconStore::load(&path);
            store.record(&layout, &r.icons);
            if let Err(e) = store.save(&path) {
                notes.push(format!("desktop icons: couldn't save their positions: {e}"));
            }
        }
        Err(e) => notes.push(format!("desktop icons: couldn't read their positions: {e}")),
    }
}

/// After a switch: put back the icons saved for the new layout, if any.
pub(crate) fn restore(after: &[Display], notes: &mut Vec<String>) {
    let (Some(layout), Some(path)) = (icons::layout_key(after), IconStore::default_path()) else {
        return;
    };
    let Some(saved) = IconStore::load(&path).get(&layout) else {
        notes.push(
            "desktop icons: no saved arrangement for this layout yet (saved the next time you switch away from it)"
                .into(),
        );
        return;
    };
    let mut moved = 0;
    for wait in [SETTLE, RECHECK] {
        std::thread::sleep(wait);
        let saved = saved.clone();
        match on_sta(move || put(&saved)) {
            Ok(Some(n)) => moved += n,
            Ok(None) => {
                notes.push(
                    "desktop icons: Explorer's auto-arrange is on, so it decides the positions; left alone"
                        .into(),
                );
                return;
            }
            Err(e) => {
                notes.push(format!("desktop icons: couldn't put them back: {e}"));
                return;
            }
        }
    }
    if moved > 0 {
        notes.push(format!(
            "desktop icons: put back {moved} icon move(s) saved for this layout"
        ));
    }
}

struct Read {
    icons: Icons,
    auto_arrange: bool,
}

/// Run `f` on a fresh thread with COM initialised as a single-threaded
/// apartment (what the shell objects expect), and wait for it.
fn on_sta<T: Send>(f: impl FnOnce() -> windows::core::Result<T> + Send) -> Result<T, String> {
    std::thread::scope(|s| {
        s.spawn(|| {
            // SAFETY: plain COM initialisation for this new thread; balanced
            // by CoUninitialize below when it succeeded.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if hr.is_err() {
                return Err(format!("CoInitializeEx: {hr:?}"));
            }
            let r = f().map_err(|e| e.message());
            // SAFETY: matches the successful CoInitializeEx on this thread;
            // every COM object `f` created was dropped when it returned.
            unsafe { CoUninitialize() };
            r
        })
        .join()
        .unwrap_or_else(|_| Err("icon thread panicked".into()))
    })
}

/// Explorer's desktop view.
fn desktop_view() -> windows::core::Result<IFolderView> {
    // SAFETY: standard COM activation of the shell's ShellWindows object on
    // an STA thread (see `on_sta`).
    let windows: IShellWindows = unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)? };
    let loc = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_I4,
                Anonymous: VARIANT_0_0_0 {
                    lVal: CSIDL_DESKTOP as i32,
                },
                ..Default::default()
            }),
        },
    };
    let empty = VARIANT::default();
    let mut hwnd = 0i32;
    // SAFETY: both VARIANTs are valid for the call (VT_I4 and VT_EMPTY hold
    // no resources, so not clearing them leaks nothing); `hwnd` is a valid
    // out-pointer.
    let disp =
        unsafe { windows.FindWindowSW(&loc, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)? };
    let sp: IServiceProvider = disp.cast()?;
    // SAFETY: QueryService with a valid service GUID; the result is an owned
    // interface pointer.
    let browser: IShellBrowser = unsafe { sp.QueryService(&SID_STopLevelBrowser)? };
    // SAFETY: plain COM method call on a live interface.
    let view = unsafe { browser.QueryActiveShellView()? };
    view.cast()
}

/// Every item in the view with its parsing name; frees each PIDL after `f`.
fn for_each_item(
    view: &IFolderView,
    mut f: impl FnMut(*const ITEMIDLIST, String),
) -> windows::core::Result<()> {
    // SAFETY: plain COM method calls on a live interface.
    let folder: IShellFolder = unsafe { view.GetFolder()? };
    // SAFETY: as above.
    let items: IEnumIDList = unsafe { view.Items(SVGIO_ALLVIEW)? };
    loop {
        let mut pidl = [std::ptr::null_mut::<ITEMIDLIST>(); 1];
        let mut got = 0u32;
        // SAFETY: one-element out array plus a valid count pointer; we own
        // any PIDL returned and free it below.
        let hr = unsafe { items.Next(&mut pidl, Some(&mut got)) };
        if hr.is_err() || got == 0 || pidl[0].is_null() {
            return hr.ok();
        }
        let p = pidl[0].cast_const();
        let mut name = STRRET::default();
        // SAFETY: `p` is a live child PIDL of `folder`; `name` is a valid
        // out-struct.
        let named =
            unsafe { folder.GetDisplayNameOf(p, SHGDN_FORPARSING, &mut name) }.and_then(|()| {
                let mut s = PWSTR::null();
                // SAFETY: converts the STRRET just filled (with its PIDL); the
                // returned string is CoTaskMemAlloc'd and freed right after.
                unsafe { StrRetToStrW(&mut name, Some(p), &mut s)? };
                // SAFETY: `s` is a valid NUL-terminated string from the call above.
                let out = unsafe { s.to_string() }.unwrap_or_default();
                // SAFETY: frees the string StrRetToStrW allocated.
                unsafe { CoTaskMemFree(Some(s.0.cast_const().cast())) };
                Ok(out)
            });
        if let Ok(n) = named
            && !n.is_empty()
        {
            f(p, n);
        }
        // SAFETY: the PIDL came from IEnumIDList::Next and is ours to free.
        unsafe { ILFree(Some(p)) };
    }
}

fn auto_arrange(view: &IFolderView) -> bool {
    view.cast::<IFolderView2>()
        .ok()
        // SAFETY: plain COM method call on a live interface.
        .and_then(|v| unsafe { v.GetCurrentFolderFlags() }.ok())
        .is_some_and(|f| f & FWF_AUTOARRANGE.0 as u32 != 0)
}

fn read() -> windows::core::Result<Read> {
    let view = desktop_view()?;
    let mut icons = Icons::new();
    for_each_item(&view, |p, name| {
        // SAFETY: `p` is a live PIDL from this view (freed after the closure).
        if let Ok(pt) = unsafe { view.GetItemPosition(p) } {
            icons.insert(name, (pt.x, pt.y));
        }
    })?;
    Ok(Read {
        icons,
        auto_arrange: auto_arrange(&view),
    })
}

/// Move icons back to `saved`. `None` when auto-arrange is on (positions
/// can't be set); otherwise how many icons moved.
fn put(saved: &Icons) -> windows::core::Result<Option<usize>> {
    let view = desktop_view()?;
    if auto_arrange(&view) {
        return Ok(None);
    }
    let mut moved = 0;
    for_each_item(&view, |p, name| {
        let Some(&(x, y)) = saved.get(&name) else {
            return;
        };
        // SAFETY: `p` is a live PIDL from this view.
        let now = unsafe { view.GetItemPosition(p) }
            .ok()
            .map(|pt| (pt.x, pt.y));
        if now == Some((x, y)) {
            return;
        }
        let pt = POINT { x, y };
        // SAFETY: one PIDL and one point, both valid for the call; the view
        // copies what it needs.
        if unsafe { view.SelectAndPositionItems(1, &p, Some(&pt), SVSI_POSITIONITEM.0 as u32) }
            .is_ok()
        {
            moved += 1;
        }
    })?;
    Ok(Some(moved))
}
