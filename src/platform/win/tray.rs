use std::cell::RefCell;

use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, POINT},
        UI::{
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_ERROR, NIIF_INFO,
                NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFY_ICON_INFOTIP_FLAGS,
                NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, DestroyMenu, GWLP_HINSTANCE, GetCursorPos,
                GetWindowLongPtrW, HICON, HMENU, IMAGE_ICON, LR_SHARED, LoadImageW, MF_SEPARATOR,
                SW_HIDE, SW_RESTORE, SetForegroundWindow, ShowWindow, TPM_BOTTOMALIGN,
                TPM_NOANIMATION, TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu,
                WM_APP,
            },
        },
    },
    core::{PCWSTR, Result},
};

use super::winutil::make_int_resource;

pub enum TrayMenuAction {
    None,
    ToggleAutoConvert,
}

pub const WM_APP_TRAY: u32 = WM_APP + 3;
const TRAY_UID: u32 = 1;
const ID_EXIT: u32 = 1001;
const ID_SHOW_HIDE: u32 = 1002;
const ID_AUTOCONVERT_TOGGLE: u32 = 1003;
const ID_CHANGE_THEME: u32 = 1004;
pub(super) const WM_APP_RESTORE_TRAY: u32 = WM_APP + 4;

unsafe fn show_popup_menu_at_cursor(hwnd: HWND, hmenu: HMENU) -> u32 {
    let mut pt = POINT { x: 0, y: 0 };
    let _ = unsafe { GetCursorPos(&raw mut pt) };

    let _ = unsafe { SetForegroundWindow(hwnd) };

    let result = unsafe {
        TrackPopupMenu(
            hmenu,
            TPM_RETURNCMD | TPM_BOTTOMALIGN | TPM_RIGHTALIGN | TPM_NOANIMATION | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        )
    };
    result.0 as u32
}

unsafe fn toggle_window_visibility(hwnd: HWND, window_visible: bool) {
    if window_visible {
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    } else {
        // Restore is important if the window was minimized internally
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }
}

unsafe fn request_process_exit(hwnd: HWND) -> Result<()> {
    // WM_NCDESTROY is the sole owner of icon and hook cleanup.
    unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd) }
}

fn fill_wide(dst: &mut [u16], s: &str) {
    if let Some((last, body)) = dst.split_last_mut() {
        for (d, ch) in body
            .iter_mut()
            .zip(s.encode_utf16().chain(std::iter::repeat(0)))
        {
            *d = ch;
        }
        *last = 0;
    }
}

#[derive(Clone)]
struct Presentation {
    hwnd: HWND,
    resource: u16,
    tooltip: String,
}

thread_local! {
    static PRESENTATION: RefCell<Option<Presentation>> = const { RefCell::new(None) };
}

fn snapshot(hwnd: HWND) -> Option<Presentation> {
    PRESENTATION.with_borrow(|slot| slot.as_ref().filter(|p| p.hwnd == hwnd).cloned())
}

fn remember(hwnd: HWND, active: bool, tooltip: String) -> Presentation {
    let desired = Presentation {
        hwnd,
        resource: if active { 2 } else { 1 },
        tooltip,
    };
    PRESENTATION.with_borrow_mut(|slot| *slot = Some(desired.clone()));
    desired
}

fn forget(hwnd: HWND) -> bool {
    PRESENTATION.with_borrow_mut(|slot| slot.take_if(|p| p.hwnd == hwnd).is_some())
}

fn shell_notify(
    action: NOTIFY_ICON_MESSAGE,
    nid: &NOTIFYICONDATAW,
    what: &str,
) -> windows::core::Result<()> {
    unsafe {
        if Shell_NotifyIconW(action, nid).as_bool() {
            Ok(())
        } else {
            Err(windows::core::Error::new(
                windows::core::HRESULT(0x8000_4005_u32.cast_signed()),
                format!("Shell_NotifyIconW returned FALSE: {what}"),
            ))
        }
    }
}

fn render(
    desired: &Presentation,
    load: impl FnOnce(HWND, u16) -> Result<HICON>,
    mut notify: impl FnMut(NOTIFY_ICON_MESSAGE, &NOTIFYICONDATAW, &str) -> Result<()>,
) -> Result<()> {
    let mut nid = NOTIFYICONDATAW {
        cbSize: u32::try_from(core::mem::size_of::<NOTIFYICONDATAW>())?,
        hWnd: desired.hwnd,
        uID: TRAY_UID,
        uCallbackMessage: WM_APP_TRAY,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        hIcon: load(desired.hwnd, desired.resource)?,
        ..Default::default()
    };
    fill_wide(&mut nid.szTip, &desired.tooltip);
    if notify(NIM_MODIFY, &nid, "tray update").is_err() {
        notify(NIM_ADD, &nid, "tray registration")?;
    }
    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    notify(NIM_SETVERSION, &nid, "tray version")
}

pub(super) fn set_presentation(hwnd: HWND, active: bool, tooltip: String) -> Result<()> {
    render(&remember(hwnd, active, tooltip), load_icon, shell_notify)
}

pub(super) fn restore(hwnd: HWND) -> Result<()> {
    let desired = snapshot(hwnd)
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    render(&desired, load_icon, shell_notify)
}

// Only the owner thread may register the icon. A queued worker cannot
// resurrect it after shutdown or restore an out-of-date resource.
fn request_restore(hwnd: HWND) -> Result<()> {
    use windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW},
    };
    let mut restored = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_APP_RESTORE_TRAY,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            500,
            Some(&raw mut restored),
        )
    };
    if sent.0 == 0 || restored == 0 {
        return Err(windows::Win32::Foundation::E_FAIL.into());
    }
    Ok(())
}

fn send_balloon(
    nid: &NOTIFYICONDATAW,
    what: &str,
    mut notify: impl FnMut(NOTIFY_ICON_MESSAGE, &NOTIFYICONDATAW, &str) -> Result<()>,
    recover: impl FnOnce(HWND) -> Result<()>,
) -> Result<()> {
    if notify(NIM_MODIFY, nid, what).is_err() {
        recover(nid.hWnd)?;
        notify(NIM_MODIFY, nid, what)?;
    }
    Ok(())
}

fn balloon_common(
    hwnd: HWND,
    title: &str,
    text: &str,
    flags: u32,
    what: &str,
) -> windows::core::Result<()> {
    use std::{
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
        sync::{Mutex, OnceLock},
        time::{Duration, Instant},
    };

    #[derive(Default)]
    struct Guard {
        last_fp: u64,
        last_at: Option<Instant>,
        suppressed: u64,
    }

    static GUARD: OnceLock<Mutex<Guard>> = OnceLock::new();

    fn fingerprint(title: &str, text: &str, flags: u32) -> u64 {
        let mut h = DefaultHasher::new();
        title.hash(&mut h);
        text.hash(&mut h);
        flags.hash(&mut h);
        h.finish()
    }

    let fp = fingerprint(title, text, flags);

    tracing::debug!(
        msg = "tray_balloon_attempt",
        title_len = title.chars().count(),
        text_len = text.chars().count(),
        flags = flags,
    );

    let now = Instant::now();

    // No unwrap: clippy::unwrap-used is denied.
    let guard_lock = GUARD.get_or_init(|| Mutex::new(Guard::default())).lock();
    let mut guard = match guard_lock {
        Ok(g) => Some(g),
        Err(_) => {
            tracing::warn!(msg = "tray_balloon_guard_lock_poisoned");
            None
        }
    };

    if let Some(g) = guard.as_mut() {
        let too_soon = g
            .last_at
            .map(|t| now.duration_since(t) < Duration::from_millis(1500))
            .unwrap_or(false);

        if too_soon && g.last_fp == fp {
            g.suppressed += 1;
            tracing::debug!(
                msg = "tray_balloon_suppressed",
                suppressed_total = g.suppressed,
                title_len = title.chars().count()
            );
            return Ok(());
        }

        g.last_fp = fp;
        g.last_at = Some(now);
    }

    drop(guard);

    let mut nid = NOTIFYICONDATAW {
        cbSize: u32::try_from(core::mem::size_of::<NOTIFYICONDATAW>())?,
        hWnd: hwnd,
        uID: TRAY_UID,
        ..Default::default()
    };

    nid.uCallbackMessage = WM_APP_TRAY;
    nid.uFlags = NIF_INFO | NIF_MESSAGE;
    nid.dwInfoFlags = NOTIFY_ICON_INFOTIP_FLAGS(flags);
    nid.Anonymous.uTimeout = 10_000;

    fill_wide(&mut nid.szInfoTitle, title);
    fill_wide(&mut nid.szInfo, text);

    send_balloon(&nid, what, shell_notify, request_restore)
}

pub fn balloon_error(hwnd: HWND, title: &str, text: &str) -> windows::core::Result<()> {
    balloon_common(hwnd, title, text, NIIF_ERROR.0, "balloon_error: NIM_MODIFY")
}

pub fn balloon_info(hwnd: HWND, title: &str, text: &str) -> windows::core::Result<()> {
    balloon_common(hwnd, title, text, NIIF_INFO.0, "balloon_info: NIM_MODIFY")
}

fn load_icon(hwnd: HWND, resource: u16) -> Result<HICON> {
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_HINSTANCE) };
    let hinst = HINSTANCE(raw as *mut core::ffi::c_void);
    let handle = unsafe {
        LoadImageW(
            Some(hinst),
            make_int_resource(resource),
            IMAGE_ICON,
            0,
            0,
            LR_SHARED,
        )
    }?;
    Ok(HICON(handle.0))
}

pub fn remove_icon(hwnd: HWND) {
    if !forget(hwnd) {
        return;
    }
    unsafe {
        let nid = NOTIFYICONDATAW {
            cbSize: core::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            ..Default::default()
        };

        let _ = Shell_NotifyIconW(NIM_DELETE, &raw const nid);
    }
}

pub fn show_tray_context_menu(
    hwnd: HWND,
    window_visible: bool,
    autoconvert_enabled: bool,
    autoconvert_feature_enabled: bool,
    current_theme_dark: bool,
) -> Result<TrayMenuAction> {
    unsafe {
        crate::platform::win::menu_theme::set_tray_menu_preferred_theme(current_theme_dark);

        let hmenu = build_tray_menu(
            window_visible,
            autoconvert_enabled,
            autoconvert_feature_enabled,
            current_theme_dark,
        )?;

        crate::platform::win::menu_theme::flush_tray_menu_theme();

        let cmd = show_popup_menu_at_cursor(hwnd, hmenu);
        let _ = DestroyMenu(hmenu);
        handle_tray_menu_cmd(
            hwnd,
            window_visible,
            autoconvert_enabled,
            autoconvert_feature_enabled,
            current_theme_dark,
            cmd,
        )
    }
}

fn build_tray_menu(
    window_visible: bool,
    autoconvert_enabled: bool,
    autoconvert_feature_enabled: bool,
    current_theme_dark: bool,
) -> Result<HMENU> {
    let hmenu = unsafe { CreatePopupMenu() }?;

    unsafe {
        append_autoconvert_toggle_item(hmenu, autoconvert_enabled, autoconvert_feature_enabled)
    }?;
    unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) }?;

    unsafe { append_show_hide_item(hmenu, window_visible) }?;
    unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) }?;

    unsafe { append_change_theme_item(hmenu, current_theme_dark) }?;
    unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) }?;

    unsafe { append_exit_item(hmenu) }?;

    Ok(hmenu)
}

unsafe fn append_autoconvert_toggle_item(
    hmenu: HMENU,
    autoconvert_enabled: bool,
    autoconvert_feature_enabled: bool,
) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, MF_CHECKED, MF_GRAYED, MF_STRING, MF_UNCHECKED,
    };

    let text = "AutoConvert\0";
    let wide: Vec<u16> = text.encode_utf16().collect();

    let check = if autoconvert_enabled {
        MF_CHECKED
    } else {
        MF_UNCHECKED
    };

    (unsafe {
        AppendMenuW(
            hmenu,
            MF_STRING
                | check
                | if autoconvert_feature_enabled {
                    windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS(0)
                } else {
                    MF_GRAYED
                },
            ID_AUTOCONVERT_TOGGLE as usize,
            PCWSTR(wide.as_ptr()),
        )
    })?;

    Ok(())
}

unsafe fn append_change_theme_item(hmenu: HMENU, current_theme_dark: bool) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_STRING};

    let text = if current_theme_dark {
        "Light\0"
    } else {
        "Dark\0"
    };
    let wide: Vec<u16> = text.encode_utf16().collect();

    (unsafe {
        AppendMenuW(
            hmenu,
            MF_STRING,
            ID_CHANGE_THEME as usize,
            PCWSTR(wide.as_ptr()),
        )
    })?;

    Ok(())
}

unsafe fn append_show_hide_item(hmenu: HMENU, window_visible: bool) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_STRING};

    let text = if window_visible { "Hide\0" } else { "Show\0" };
    let wide: Vec<u16> = text.encode_utf16().collect();

    (unsafe {
        AppendMenuW(
            hmenu,
            MF_STRING,
            ID_SHOW_HIDE as usize,
            PCWSTR(wide.as_ptr()),
        )
    })?;

    Ok(())
}

unsafe fn append_exit_item(hmenu: HMENU) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{AppendMenuW, MF_STRING};

    let text = "Exit\0";
    let wide: Vec<u16> = text.encode_utf16().collect();

    (unsafe { AppendMenuW(hmenu, MF_STRING, ID_EXIT as usize, PCWSTR(wide.as_ptr())) })?;

    Ok(())
}

unsafe fn handle_tray_menu_cmd(
    hwnd: HWND,
    window_visible: bool,
    _autoconvert_enabled: bool,
    autoconvert_feature_enabled: bool,
    current_theme_dark: bool,
    cmd: u32,
) -> Result<TrayMenuAction> {
    match cmd {
        ID_AUTOCONVERT_TOGGLE if autoconvert_feature_enabled => {
            Ok(TrayMenuAction::ToggleAutoConvert)
        }

        ID_SHOW_HIDE => {
            unsafe { toggle_window_visibility(hwnd, window_visible) };
            Ok(TrayMenuAction::None)
        }

        ID_CHANGE_THEME => {
            super::apply_theme_from_tray(hwnd, !current_theme_dark);
            Ok(TrayMenuAction::None)
        }

        ID_EXIT => {
            (unsafe { request_process_exit(hwnd) })?;
            Ok(TrayMenuAction::None)
        }

        _ => Ok(TrayMenuAction::None),
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::E_FAIL;

    use super::*;

    #[test]
    fn balloon_recovery_uses_the_current_icon_and_stops_after_exit() -> Result<()> {
        let hwnd = HWND(std::ptr::dangling_mut());
        for (active, tip, resource) in [(true, "ON", 2), (false, "OFF", 1)] {
            remember(hwnd, active, tip.into());
            let mut trace = Vec::new();
            let mut calls = 0;
            let info = NOTIFYICONDATAW {
                hWnd: hwnd,
                uFlags: NIF_INFO | NIF_MESSAGE,
                ..Default::default()
            };
            send_balloon(
                &info,
                "test",
                |action, nid, _| {
                    assert_eq!(action, NIM_MODIFY);
                    assert!(!nid.uFlags.contains(NIF_ICON));
                    calls += 1;
                    if calls == 1 {
                        Err(E_FAIL.into())
                    } else {
                        Ok(())
                    }
                },
                |window| {
                    let p = snapshot(window).ok_or(E_FAIL)?;
                    render(
                        &p,
                        |_, id| {
                            assert_eq!(id, resource);
                            Ok(HICON::default())
                        },
                        |action, nid, _| {
                            assert!(nid.uFlags.contains(NIF_ICON | NIF_TIP));
                            assert_eq!(
                                &nid.szTip[..tip.len()],
                                tip.encode_utf16().collect::<Vec<_>>()
                            );
                            trace.push(action);
                            if action == NIM_MODIFY {
                                Err(E_FAIL.into())
                            } else {
                                Ok(())
                            }
                        },
                    )
                },
            )?;
            assert_eq!(trace, [NIM_MODIFY, NIM_ADD, NIM_SETVERSION]);
            assert_eq!(calls, 2);
            send_balloon(
                &info,
                "test",
                |_, _, _| Ok(()),
                |_| panic!("unexpected restore"),
            )?;
        }
        assert!(forget(hwnd));
        assert!(!forget(hwnd));
        assert!(restore(hwnd).is_err());
        Ok(())
    }
}
