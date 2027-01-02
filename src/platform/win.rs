//! Window creation and message dispatching.
//!
//! The `win` module encapsulates the main window procedure and the
//! event loop for the application.  It wires together the helper
//! routines, the application state, and the UI construction code to
//! present a settings window and respond to user actions.

mod autostart;
mod commands;
pub(crate) mod hotkey_format;
pub(crate) mod intent;
pub(crate) mod keyboard;
pub(crate) mod layouts;
pub(crate) mod menu_theme;
pub(crate) mod mouse;
mod runtime;
pub(crate) mod secure_input;
pub mod state;
pub(crate) mod tray;
mod tray_dispatch;
mod visuals;
mod window;
mod winutil;
use std::sync::OnceLock;

pub(crate) use hotkey_format::{format_hotkey, format_hotkey_sequence};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{HFONT, UpdateWindow},
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
        },
        UI::{
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::{
                DefWindowProcW, FindWindowW, IsWindow, IsWindowVisible, KillTimer, PostMessageW,
                PostQuitMessage, RegisterWindowMessageW, SC_CLOSE, SC_MINIMIZE, SIZE_MINIMIZED,
                SW_HIDE, SW_RESTORE, SW_SHOWNORMAL, SetForegroundWindow, SetTimer, ShowWindow,
                WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLORDLG,
                WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM, WM_HOTKEY, WM_LBUTTONDOWN,
                WM_MBUTTONDOWN, WM_PAINT, WM_PARENTNOTIFY, WM_RBUTTONDOWN, WM_SIZE, WM_SYSCOMMAND,
                WM_TIMER, WM_WTSSESSION_CHANGE, WS_MAXIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_THICKFRAME,
                WTS_SESSION_LOCK,
            },
        },
    },
    core::{PCWSTR, Result},
};

use self::{
    state::{with_state_mut, with_state_mut_do},
    window::{
        compute_window_size, create_main_window, message_loop, register_main_class,
        set_window_icons,
    },
};
pub(crate) const AUTOSTART_ARG: &str = "--autostart";
use windows::Win32::UI::WindowsAndMessaging::{WM_CTLCOLOREDIT, WM_ERASEBKGND};

use crate::{
    app::{AppState, RuntimeCommand},
    app_identity, config,
    input::hotkeys::{HotkeyAction, action_from_id},
    platform::{
        ui::{
            self,
            error_notifier::{T_CONFIG, T_UI, drain_one_and_present},
            notify::on_wm_app_notify,
            themes::*,
        },
        win::{
            tray::{WM_APP_TRAY, remove_icon},
            tray_dispatch::handle_tray_timer,
        },
    },
    utils::helpers,
};

const WM_APP_APPLY_THEME: u32 = WM_APP + 1;
const WM_APP_RUN_RUNTIME_COMMAND: u32 = WM_APP + 2;
const WM_APP_COMMAND_RESULT: u32 = WM_APP + 5;
const JOURNAL_EXPIRY_TIMER: usize = 0x5302;
const PLAYGROUND_HIDE_TIMER_ID: usize = 0x5300;
const PLAYGROUND_VISIBLE_MS: u32 = 5 * 60 * 1000;

#[rustfmt::skip]
#[cfg(debug_assertions)]
use crate::platform::win::keyboard::debug_timers::handle_timer;

fn set_hwnd_text(hwnd: HWND, s: &str) -> windows::core::Result<()> {
    helpers::set_edit_text(hwnd, s)
}

pub(crate) fn touch_hotkey_settings_control(hwnd: HWND, state: &crate::app::AppState) {
    crate::platform::ui::set_playground_visible(state, true);
    unsafe {
        let _ = KillTimer(Some(hwnd), PLAYGROUND_HIDE_TIMER_ID);
        let _ = SetTimer(
            Some(hwnd),
            PLAYGROUND_HIDE_TIMER_ID,
            PLAYGROUND_VISIBLE_MS,
            None,
        );
    }
}

fn hide_playground(hwnd: HWND, state: &crate::app::AppState) {
    unsafe {
        let _ = KillTimer(Some(hwnd), PLAYGROUND_HIDE_TIMER_ID);
    }
    crate::platform::ui::set_playground_visible(state, false);
}

#[cfg(debug_assertions)]
fn init_e2e_playground(hwnd: HWND, state: &crate::app::AppState) {
    if std::env::var_os("RUST_SWITCHER_E2E_PLAYGROUND").is_none() {
        return;
    }

    crate::platform::ui::set_playground_visible(state, true);
    unsafe {
        let _ = SetFocus(Some(state.edits.playground));
        let _ = SetTimer(
            Some(hwnd),
            PLAYGROUND_HIDE_TIMER_ID,
            PLAYGROUND_VISIBLE_MS,
            None,
        );
    }
}

#[cfg(not(debug_assertions))]
fn init_e2e_playground(_hwnd: HWND, _state: &crate::app::AppState) {}

pub(crate) fn apply_theme_from_tray(hwnd: HWND, dark: bool) {
    if let Err(e) = config::save_theme(dark) {
        with_state_mut_do(hwnd, |state| {
            ui::error_notifier::push(
                hwnd,
                state,
                T_CONFIG,
                "Could not save theme. Settings unchanged.",
                &io_to_win(e),
            );
        });
        return;
    }
    if let Some(checkbox) = state::with_state(hwnd, |state| state.checkboxes.theme_dark) {
        helpers::set_checkbox(checkbox, dark);
        set_window_theme(hwnd, dark);
    }
}

fn tray_toggle_hotkey_text(state: &AppState) -> String {
    let hotkey = if state.active_hotkey_sequences.pause.is_some() {
        format_hotkey_sequence(state.active_hotkey_sequences.pause)
    } else {
        format_hotkey(state.registrations.pause())
    };

    if hotkey == "None" {
        "not set".to_string()
    } else {
        hotkey
    }
}

fn refresh_tray_tooltip(hwnd: HWND, state: &AppState) {
    let status = if !state.autoconvert_feature_enabled {
        "DISABLED"
    } else if state.autoconvert_enabled {
        "ON"
    } else {
        "OFF"
    };
    let hotkey = if state.autoconvert_feature_enabled {
        tray_toggle_hotkey_text(state)
    } else {
        "disabled".to_string()
    };
    let last = intent::tooltip().unwrap_or_else(|| "Click to show or hide".into());
    let tooltip = format!("AutoConvert {status} ({hotkey})\r\n{last}");

    if let Err(e) = tray::set_presentation(
        hwnd,
        state.autoconvert_feature_enabled && state.autoconvert_enabled,
        tooltip,
    ) {
        tracing::warn!(error = ?e, "tray update failed");
    }
}

fn hotkey_capture_focus_fallback(hwnd: HWND, state: &AppState) -> HWND {
    if !state.buttons.apply.0.is_null() {
        state.buttons.apply
    } else {
        hwnd
    }
}

pub(crate) fn stop_hotkey_capture_ui(hwnd: HWND, state: &mut AppState) {
    let was_active = state.hotkey_capture.active;
    state.hotkey_capture.stop();

    if was_active && !hwnd.0.is_null() {
        let target = hotkey_capture_focus_fallback(hwnd, state);
        unsafe {
            if IsWindow(Some(target)).as_bool() {
                let _ = SetFocus(Some(target));
            } else if IsWindow(Some(hwnd)).as_bool() {
                let _ = SetFocus(Some(hwnd));
            }
        }
    }
}

pub fn refresh_autostart_checkbox(state: &mut AppState) -> windows::core::Result<()> {
    let enabled = crate::platform::win::autostart::is_enabled()?;
    crate::utils::helpers::set_checkbox(state.checkboxes.autostart, enabled);
    Ok(())
}

fn apply_config_to_ui(
    hwnd: HWND,
    state: &mut AppState,
    cfg: &config::Config,
) -> windows::core::Result<()> {
    helpers::set_checkbox(state.checkboxes.start_minimized, cfg.start_minimized);
    helpers::set_checkbox(state.checkboxes.theme_dark, cfg.theme_dark);
    helpers::set_checkbox(
        state.checkboxes.smarter_hotkeys,
        cfg.smarter_hotkeys_enabled,
    );
    helpers::set_checkbox(
        state.checkboxes.autoconvert_feature,
        cfg.autoconvert_feature_enabled,
    );

    state.hotkey_values = crate::app::HotkeyValues::from_config(cfg);
    state.hotkey_sequence_values = crate::app::HotkeySequenceValues::from_config_all(cfg);

    let last_word_text = if cfg.hotkey_convert_last_word_sequence.is_some() {
        format_hotkey_sequence(cfg.hotkey_convert_last_word_sequence)
    } else {
        format_hotkey(cfg.hotkey_convert_last_word)
    };
    set_hwnd_text(state.hotkeys.last_word, &last_word_text)?;

    let last_sequence_text = if cfg.hotkey_convert_last_sequence_sequence.is_some() {
        format_hotkey_sequence(cfg.hotkey_convert_last_sequence_sequence)
    } else {
        format_hotkey(cfg.hotkey_convert_last_sequence)
    };
    set_hwnd_text(state.hotkeys.last_sequence, &last_sequence_text)?;

    let pause_text = if cfg.hotkey_pause_sequence.is_some() {
        format_hotkey_sequence(cfg.hotkey_pause_sequence)
    } else {
        format_hotkey(cfg.hotkey_pause)
    };
    set_hwnd_text(state.hotkeys.pause, &pause_text)?;

    let selection_text = if cfg.hotkey_convert_selection_sequence.is_some() {
        format_hotkey_sequence(cfg.hotkey_convert_selection_sequence)
    } else {
        format_hotkey(cfg.hotkey_convert_selection)
    };
    set_hwnd_text(state.hotkeys.selection, &selection_text)?;

    let switch_layout_text = if cfg.hotkey_switch_layout_sequence.is_some() {
        format_hotkey_sequence(cfg.hotkey_switch_layout_sequence)
    } else {
        format_hotkey(cfg.hotkey_switch_layout)
    };
    set_hwnd_text(state.hotkeys.switch_layout, &switch_layout_text)?;

    set_hwnd_text(
        state.hotkeys.smart_last_word,
        &format_hotkey_sequence(cfg.smart_hotkey_convert_last_word_sequence),
    )?;
    set_hwnd_text(
        state.hotkeys.smart_last_sequence,
        &format_hotkey_sequence(cfg.smart_hotkey_convert_last_sequence_sequence),
    )?;
    set_hwnd_text(
        state.hotkeys.smart_selection,
        &format_hotkey_sequence(cfg.smart_hotkey_convert_selection_sequence),
    )?;
    crate::platform::ui::sync_smarter_hotkey_controls(hwnd, state, cfg.smarter_hotkeys_enabled)?;
    crate::platform::ui::sync_autoconvert_controls(state, cfg.autoconvert_feature_enabled);

    Ok(())
}

fn read_ui_to_config(state: &AppState, mut cfg: config::Config) -> config::Config {
    cfg.delay_ms = config::CONVERSION_DELAY_MS;

    cfg.start_minimized = helpers::get_checkbox(state.checkboxes.start_minimized);
    cfg.theme_dark = helpers::get_checkbox(state.checkboxes.theme_dark);
    cfg.smarter_hotkeys_enabled = helpers::get_checkbox(state.checkboxes.smarter_hotkeys);
    cfg.autoconvert_feature_enabled = helpers::get_checkbox(state.checkboxes.autoconvert_feature);

    cfg.hotkey_convert_last_word_sequence = state.hotkey_sequence_values.last_word;
    cfg.hotkey_convert_last_sequence_sequence = state.hotkey_sequence_values.last_sequence;
    cfg.hotkey_pause_sequence = state.hotkey_sequence_values.pause;
    cfg.hotkey_convert_selection_sequence = state.hotkey_sequence_values.selection;
    cfg.hotkey_switch_layout_sequence = state.hotkey_sequence_values.switch_layout;
    cfg.smart_hotkey_convert_last_word_sequence = state.hotkey_sequence_values.smart_last_word;
    cfg.smart_hotkey_convert_last_sequence_sequence =
        state.hotkey_sequence_values.smart_last_sequence;
    cfg.smart_hotkey_convert_selection_sequence = state.hotkey_sequence_values.smart_selection;

    fn hk_or_none_if_double(
        seq: Option<config::HotkeySequence>,
        hk: Option<config::Hotkey>,
    ) -> Option<config::Hotkey> {
        match seq {
            Some(s) if s.second.is_some() => None,
            _ => hk,
        }
    }

    cfg.hotkey_convert_last_word = hk_or_none_if_double(
        cfg.hotkey_convert_last_word_sequence,
        state.hotkey_values.last_word,
    );
    cfg.hotkey_convert_last_sequence = hk_or_none_if_double(
        cfg.hotkey_convert_last_sequence_sequence,
        state.hotkey_values.last_sequence,
    );
    cfg.hotkey_pause = hk_or_none_if_double(cfg.hotkey_pause_sequence, state.hotkey_values.pause);
    cfg.hotkey_convert_selection = hk_or_none_if_double(
        cfg.hotkey_convert_selection_sequence,
        state.hotkey_values.selection,
    );
    cfg.hotkey_switch_layout = match cfg.hotkey_switch_layout_sequence {
        Some(_) => None,
        None => state.hotkey_values.switch_layout,
    };

    cfg
}

fn apply_config_runtime(hwnd: HWND, state: &mut AppState, cfg: &config::Config) {
    state.active_hotkey_sequences = crate::app::HotkeySequenceValues::from_config(cfg);
    state.active_pause_hotkey = cfg
        .hotkey_pause
        .filter(|_| cfg.hotkey_pause_sequence.is_none());
    state.active_pause_hotkey_sequence = cfg.hotkey_pause_sequence;
    if state.deferred_sequence_hotkey.take().is_some() {
        unsafe {
            let _ = KillTimer(Some(hwnd), keyboard::sequence::DEFERRED_SEQUENCE_TIMER_ID);
        }
    }
    state.set_autoconvert_feature_enabled(cfg.autoconvert_feature_enabled);
    state.runtime_chord_capture = Default::default();
    state.hotkey_sequence_progress = Default::default();
    state.pending_runtime_commands.clear();
    crate::input::ring_buffer::advance_revision();
    for (name, error) in state.registrations.apply(hwnd, cfg) {
        ui::error_notifier::push(
            hwnd,
            state,
            T_CONFIG,
            &format!(
                "{name}: system hotkey unavailable. Free the shortcut and press Apply to retry."
            ),
            &error,
        );
    }
    state.current_theme_dark = cfg.theme_dark;
    refresh_tray_tooltip(hwnd, state);
}

pub(crate) fn set_autoconvert_feature_enabled_from_ui(
    hwnd: HWND,
    state: &mut AppState,
    enabled: bool,
) {
    intent::cancel_autoconvert();
    let cancelled_deferred_pause = state.set_autoconvert_feature_enabled(enabled);
    if cancelled_deferred_pause {
        unsafe {
            let _ = KillTimer(
                Some(hwnd),
                crate::platform::win::keyboard::sequence::DEFERRED_SEQUENCE_TIMER_ID,
            );
        }
    }

    if enabled && state.active_hotkey_sequences.pause_conflicts() {
        state.active_hotkey_sequences.pause = None;
        ui::error_notifier::push(
            hwnd,
            state,
            T_CONFIG,
            "AutoConvert toggle conflicts with another shortcut. Choose another combination and press Apply.",
            &windows::Win32::Foundation::E_INVALIDARG.into(),
        );
    }
    let hotkey = enabled.then_some(state.active_pause_hotkey).flatten();
    let registration = state.registrations.set_pause(hwnd, hotkey);
    ui::error_notifier::report_unit(
        hwnd,
        state,
        T_CONFIG,
        "Failed to update AutoConvert toggle. Free the shortcut and press Apply to retry.",
        registration,
    );

    refresh_tray_tooltip(hwnd, state);
}

fn init_font_and_visuals(hwnd: HWND, state: &mut AppState) {
    unsafe {
        match visuals::create_message_font() {
            Ok(font) => state.font = font,
            Err(_) => state.font = HFONT::default(),
        }
        if !state.font.0.is_null() {
            visuals::apply_modern_look(hwnd, state.font);
        }
    }
}

pub fn handle_autostart_toggle(hwnd: HWND, state: &mut AppState) {
    let desired = crate::utils::helpers::get_checkbox(state.checkboxes.autostart);

    if let Err(e) = crate::platform::win::autostart::set_enabled(desired) {
        crate::platform::ui::error_notifier::push(
            hwnd,
            state,
            T_UI,
            "Failed to update autostart setting",
            &e,
        );

        let _ = refresh_autostart_checkbox(state);
    }
}

/// Read once. Even a conflicting legacy profile keeps its non-hotkey settings
/// and editable values. No fallback is written to disk.
fn startup_config(hwnd: HWND, state: &mut AppState) -> config::Config {
    config::load().unwrap_or_else(|e| {
        ui::error_notifier::push(
            hwnd,
            state,
            T_CONFIG,
            "Cannot read settings. Using temporary defaults.",
            &io_to_win(e),
        );
        config::Config::default()
    })
}

fn unhook(handle: &std::sync::atomic::AtomicIsize) {
    use windows::Win32::UI::WindowsAndMessaging::{HHOOK, UnhookWindowsHookEx};
    let raw = handle.swap(0, std::sync::atomic::Ordering::Relaxed);
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut _));
        }
    }
}

fn configure_autostart(hwnd: HWND, state: &mut AppState, result: Result<bool>) {
    match result {
        Ok(enabled) => helpers::set_checkbox(state.checkboxes.autostart, enabled),
        Err(error) => {
            unsafe {
                let _ = EnableWindow(state.checkboxes.autostart, false);
            }
            ui::error_notifier::push(
                hwnd,
                state,
                T_CONFIG,
                "Autostart unavailable. Check your Windows settings.",
                &error,
            );
        }
    }
}

fn read_autostart(
    migrate: impl FnOnce() -> Result<()>,
    read: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    migrate().and_then(|_| read())
}

fn prepare_window(hwnd: HWND, state: &mut AppState) -> Result<config::Config> {
    ui::create_controls(hwnd, state)?;
    let cfg = startup_config(hwnd, state);
    state.start_minimized = cfg.start_minimized;
    apply_config_to_ui(hwnd, state, &cfg)?;
    let autostart = read_autostart(autostart::migrate_legacy_shortcut, autostart::is_enabled);
    configure_autostart(hwnd, state, autostart);
    let active = match cfg.validate_hotkey_sequences() {
        Ok(()) => cfg,
        Err(message) => {
            let error = io_to_win(std::io::Error::other(message.clone()));
            ui::error_notifier::push(
                hwnd,
                state,
                T_CONFIG,
                &format!("Hotkeys disabled until corrected. {message}"),
                &error,
            );
            cfg.without_hotkeys()
        }
    };
    Ok(active)
}

fn activate_window(hwnd: HWND, state: &mut AppState, active: &config::Config) {
    apply_config_runtime(hwnd, state, active);
    init_font_and_visuals(hwnd, state);
    init_e2e_playground(hwnd, state);
    #[cfg(debug_assertions)]
    helpers::debug_startup_notification(hwnd, state);
}

// Keep the original error. CreateWindowExW does not reliably preserve it
// across WM_CREATE failure and the ensuing destruction callbacks.
thread_local! {
    static STARTUP_FAILURE: std::cell::Cell<Option<windows::core::Error>> = const {std::cell::Cell::new(None)};
}

fn start_window(
    hwnd: HWND,
    prepare: impl FnOnce(&mut AppState) -> Result<config::Config>,
    install_mouse: impl FnOnce() -> Result<()>,
    install_keyboard: impl FnOnce() -> Result<()>,
    activate: impl FnOnce(&mut AppState, &config::Config),
    cleanup: impl FnOnce(HWND),
) -> Result<()> {
    use windows::Win32::Foundation::E_FAIL;
    if !state::attach(hwnd) {
        return Err(E_FAIL.into());
    }
    let start = || -> Result<()> {
        let cfg = with_state_mut(hwnd, prepare).ok_or(E_FAIL)??;
        // A stale journal is unsafe without mouse invalidation. Do not
        // enable registrations before both hooks have succeeded.
        install_mouse()?;
        install_keyboard()?;
        with_state_mut(hwnd, |s| activate(s, &cfg)).ok_or(E_FAIL)?;
        Ok(())
    };
    let result = start();
    if result.is_err() && state::detach(hwnd) {
        cleanup(hwnd);
    }
    result
}

fn on_create(hwnd: HWND) -> LRESULT {
    if let Err(error) = start_window(
        hwnd,
        |s| prepare_window(hwnd, s),
        mouse::install,
        || keyboard::install(hwnd),
        |s, cfg| activate_window(hwnd, s, cfg),
        cleanup_window,
    ) {
        tracing::error!(?error, "window initialization failed");
        STARTUP_FAILURE.set(Some(error));
        return LRESULT(-1);
    }
    if unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.is_err() {
        tracing::warn!("session lock notifications unavailable");
    }
    if unsafe { SetTimer(Some(hwnd), JOURNAL_EXPIRY_TIMER, 15_000, None) } == 0 {
        tracing::warn!("journal expiration timer unavailable");
    }
    if let Some(dark) = state::with_state(hwnd, |s| s.current_theme_dark) {
        unsafe {
            if PostMessageW(Some(hwnd), WM_APP_APPLY_THEME, WPARAM(0), LPARAM(0)).is_err() {
                set_window_theme(hwnd, dark);
            }
        }
        LRESULT(0)
    } else {
        LRESULT(-1)
    }
}

/// Run the Windows message loop only after the window has an initialized owner.
pub fn run(start_hidden: bool) -> Result<()> {
    unsafe {
        visuals::init_visuals();
        let class_name_w: Vec<u16> = app_identity::MAIN_WINDOW_CLASS
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let class_name = PCWSTR(class_name_w.as_ptr());
        let hinstance = GetModuleHandleW(PCWSTR::null())?.into();

        register_main_class(class_name, hinstance)?;

        let style = WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX;
        let (window_w, window_h) = compute_window_size(style)?;

        let (x, y) = helpers::default_window_pos(window_w, window_h);

        STARTUP_FAILURE.set(None);
        let hwnd = create_main_window(class_name, hinstance, style, x, y, window_w, window_h)
            .map_err(|error| STARTUP_FAILURE.take().unwrap_or(error))?;
        set_window_icons(hwnd, hinstance);

        if start_hidden || state::with_state(hwnd, |s| s.start_minimized).unwrap_or(false) {
            let _ = ShowWindow(hwnd, SW_HIDE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = UpdateWindow(hwnd);
        }

        message_loop()?;
    }
    Ok(())
}

/// The window procedure.  Handles creation, command and destroy
/// messages.  Any unhandled messages are forwarded to the default
/// procedure.
pub extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    const WM_NCDESTROY: u32 = 0x0082;

    if msg == show_window_message_id() {
        show_main_window(hwnd);
        return LRESULT(0);
    }

    match msg {
        WM_CREATE => on_create(hwnd),
        WM_COMMAND => commands::on_command(hwnd, wparam),
        WM_HOTKEY => on_hotkey(hwnd, wparam, lparam),
        WM_TIMER => on_timer(hwnd, wparam, lparam),
        WM_PAINT => crate::platform::ui::themes::on_paint(hwnd, wparam, lparam),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            with_state_mut_do(hwnd, |state| stop_hotkey_capture_ui(hwnd, state));
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_PARENTNOTIFY => {
            with_state_mut_do(hwnd, |state| stop_hotkey_capture_ui(hwnd, state));
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        //Purpose: Customize the background color of a dialog box itself.
        //When sent: When the dialog box background is about to be painted.
        WM_CTLCOLORDLG => on_color_dialog(hwnd, wparam, lparam),

        //Purpose: Customize colors of static controls (labels, group boxes, icons, text fields).
        //When sent: Before a static control is drawn.
        WM_CTLCOLORSTATIC => on_color_static(hwnd, wparam, lparam),

        //Purpose: Customize colors of edit controls (text boxes).
        //When sent: Before an edit control is drawn.
        WM_CTLCOLOREDIT => on_color_edit(hwnd, wparam, lparam),

        //Allows the application to customize the window background instead of using the default system color
        //Sent by Windows when a window's background needs to be cleared/repainted
        WM_ERASEBKGND => on_erase_background(hwnd, wparam, lparam),

        //For buttons
        WM_DRAWITEM => on_draw_item(hwnd, wparam, lparam),
        WM_APP_APPLY_THEME => {
            if let Some(dark) = state::with_state(hwnd, |s| s.current_theme_dark) {
                set_window_theme(hwnd, dark);
            }
            LRESULT(0)
        }

        WM_CTLCOLORBTN => on_ctlcolor(hwnd, wparam, lparam),
        WM_SIZE => {
            if wparam.0 == SIZE_MINIMIZED as usize {
                with_state_mut_do(hwnd, |state| hide_playground(hwnd, state));
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_SYSCOMMAND => {
            let cmd = wparam.0 & 0xFFF0usize;

            if cmd == SC_CLOSE as usize || cmd == SC_MINIMIZE as usize {
                with_state_mut_do(hwnd, |state| hide_playground(hwnd, state));
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
                return LRESULT(0);
            }

            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            with_state_mut_do(hwnd, |state| hide_playground(hwnd, state));
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE if wparam.0 == WTS_SESSION_LOCK as usize => {
            crate::input::ring_buffer::clear_secure_input_data();
            keyboard::mods::reset_mods_state();
            with_state_mut_do(hwnd, |state| {
                keyboard::sequence::clear_deferred_sequence(hwnd, state);
                state.runtime_chord_capture = Default::default();
                state.hotkey_capture.pending_mods_valid = false;
                state.hotkey_sequence_progress = Default::default();
                state.pending_runtime_commands.clear();
            });
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { KillTimer(Some(hwnd), JOURNAL_EXPIRY_TIMER) };
            let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
            crate::input::ring_buffer::clear_secure_input_data();
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_NCDESTROY => on_ncdestroy(hwnd),

        crate::platform::ui::notify::WM_APP_NOTIFY => {
            on_wm_app_notify(hwnd);
            LRESULT(0)
        }

        crate::platform::ui::error_notifier::WM_APP_ERROR => {
            with_state_mut_do(hwnd, |state| {
                drain_one_and_present(hwnd, state);
            });
            LRESULT(0)
        }

        WM_APP_COMMAND_RESULT => {
            let _ = state::with_state(hwnd, |state| refresh_tray_tooltip(hwnd, state));
            LRESULT(0)
        }
        WM_APP_RUN_RUNTIME_COMMAND => {
            runtime::process_next(hwnd);
            LRESULT(0)
        }

        tray::WM_APP_RESTORE_TRAY => LRESULT(isize::from(tray::restore(hwnd).is_ok())),
        WM_APP_TRAY => tray_dispatch::handle_tray_message(hwnd, wparam, lparam),

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn io_to_win(e: std::io::Error) -> windows::core::Error {
    use windows::core::{Error, HRESULT};
    Error::new(HRESULT(0x8000_4005_u32 as i32), e.to_string())
}

/// Error returned by `build_and_save_config_from_ui`.
///
/// This type carries two payloads:
/// - `user_text`: a short message intended to be shown to the user
/// - `source`: the underlying Win32 error used for debug details
struct ApplyConfigError {
    user_text: String,
    source: windows::core::Error,
}

impl ApplyConfigError {
    /// Enqueues the error into the UI notifier queue and schedules UI processing.
    ///
    /// This method is intentionally side effecting and should be called only from
    /// the UI boundary code (for example a window command handler).
    fn notify(self, hwnd: HWND, state: &mut AppState) {
        crate::platform::ui::error_notifier::push(
            hwnd,
            state,
            T_CONFIG,
            &self.user_text,
            &self.source,
        );
    }
}

fn build_and_save_config_from_ui(
    state: &mut AppState,
) -> std::result::Result<config::Config, ApplyConfigError> {
    // Apply must not depend on reading existing config file.
    // Build a fresh config from UI and overwrite on disk.
    let cfg = read_ui_to_config(state, config::Config::default());

    config::save(&cfg).map_err(|e| {
        let user_text = match e.kind() {
            std::io::ErrorKind::InvalidInput => e.to_string(),
            _ => "Failed to save config".to_string(),
        };

        ApplyConfigError {
            user_text,
            source: io_to_win(e),
        }
    })?;

    Ok(cfg)
}

fn apply_profile(hwnd: HWND, cfg: &config::Config) {
    let applied = with_state_mut(hwnd, |state| {
        apply_config_runtime(hwnd, state, cfg);
        let result = apply_config_to_ui(hwnd, state, cfg);
        ui::error_notifier::report_unit(
            hwnd,
            state,
            T_UI,
            "Failed to update UI from config",
            result,
        );
    });
    if applied.is_some() {
        // Theme changes synchronously repaint controls and can reenter wndproc.
        set_window_theme(hwnd, cfg.theme_dark);
    }
}

fn handle_apply(hwnd: HWND) {
    match with_state_mut(hwnd, build_and_save_config_from_ui) {
        Some(Ok(cfg)) => apply_profile(hwnd, &cfg),
        Some(Err(error)) => with_state_mut_do(hwnd, |state| error.notify(hwnd, state)),
        None => {}
    }
}

fn handle_cancel(hwnd: HWND) {
    match config::load_validated() {
        Ok(cfg) => apply_profile(hwnd, &cfg),
        Err(error) => with_state_mut_do(hwnd, |state| {
            ui::error_notifier::push(
                hwnd,
                state,
                T_CONFIG,
                "Cannot reload settings. Current settings unchanged.",
                &io_to_win(error),
            );
        }),
    }
}

fn show_window_message_id() -> u32 {
    static ID: OnceLock<u32> = OnceLock::new();
    *ID.get_or_init(|| {
        let name: Vec<u16> = app_identity::SHOW_MAIN_WINDOW_MESSAGE
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
    })
}

pub fn activate_running_instance() -> windows::core::Result<bool> {
    unsafe {
        let class_name: Vec<u16> = app_identity::MAIN_WINDOW_CLASS
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let hwnd = FindWindowW(PCWSTR(class_name.as_ptr()), PCWSTR::null()).unwrap_or_default();
        if hwnd.0.is_null() {
            return Ok(false);
        }

        let msg = show_window_message_id();
        let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
        Ok(true)
    }
}

fn show_main_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn cleanup_window(hwnd: HWND) {
    keyboard::uninstall();
    mouse::uninstall();
    crate::input::hotkeys::Registrations::remove_all(hwnd);
    remove_icon(hwnd);
}

fn on_ncdestroy(hwnd: HWND) -> LRESULT {
    if state::detach(hwnd) {
        cleanup_window(hwnd);
    }
    LRESULT(0)
}

pub fn hotkey_id_from_wparam(wparam: WPARAM) -> i32 {
    wparam.0 as i32
}

fn handle_pause_toggle(hwnd: HWND, state: &mut AppState) {
    if !state.autoconvert_feature_enabled {
        return;
    }
    let enabled = !state.autoconvert_enabled;
    set_autoconvert_enabled_from_tray(hwnd, state, enabled, true);
}

pub(crate) fn hotkey_action_from_wparam(wparam: WPARAM) -> Option<HotkeyAction> {
    action_from_id(hotkey_id_from_wparam(wparam))
}

fn on_hotkey(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let id = hotkey_id_from_wparam(wparam);

    #[cfg(debug_assertions)]
    crate::utils::helpers::debug_log(&format!("WM_HOTKEY id={id}"));

    let Some(action) = hotkey_action_from_wparam(wparam) else {
        return LRESULT(0);
    };

    with_state_mut(hwnd, |state| {
        if !state.registrations.accepts(id, lparam.0)
            || (action == HotkeyAction::PauseToggle && !state.autoconvert_feature_enabled)
        {
            return;
        }
        runtime::enqueue(
            hwnd,
            state,
            RuntimeCommand::Hotkey(action),
            crate::app::TriggerStamp::capture(),
        );
    });

    LRESULT(0)
}

fn on_timer(hwnd: HWND, wparam: WPARAM, _lparam: LPARAM) -> LRESULT {
    if wparam.0 == JOURNAL_EXPIRY_TIMER {
        crate::input::ring_buffer::expire_idle_input();
        return LRESULT(0);
    }
    if wparam.0 == PLAYGROUND_HIDE_TIMER_ID {
        with_state_mut_do(hwnd, |state| hide_playground(hwnd, state));
        return LRESULT(0);
    }

    if wparam.0 == crate::platform::win::keyboard::sequence::DEFERRED_SEQUENCE_TIMER_ID {
        with_state_mut_do(hwnd, |state| {
            keyboard::sequence::handle_deferred_sequence_timer(hwnd, state);
        });
        return LRESULT(0);
    }

    let _ = handle_tray_timer(hwnd, wparam);
    #[cfg(debug_assertions)]
    let _ = handle_timer(hwnd, wparam.0);
    LRESULT(0)
}

fn toggle_window_visibility_from_tray(hwnd: HWND) {
    unsafe {
        let visible = IsWindowVisible(hwnd).as_bool();
        if visible {
            with_state_mut_do(hwnd, |state| hide_playground(hwnd, state));
            let _ = ShowWindow(hwnd, SW_HIDE);
        } else {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn set_autoconvert_enabled_from_tray(
    hwnd: HWND,
    state: &mut crate::app::AppState,
    enabled: bool,
    show_balloon: bool,
) {
    if !state.autoconvert_feature_enabled {
        return;
    }
    if state.autoconvert_enabled == enabled {
        return;
    }

    if !enabled {
        intent::cancel_autoconvert();
        state
            .pending_runtime_commands
            .retain(|q| q.command != RuntimeCommand::AutoconvertLastWord);
    }
    state.autoconvert_enabled = enabled;

    refresh_tray_tooltip(hwnd, state);

    if !show_balloon {
        return;
    }

    let hotkey_text = tray_toggle_hotkey_text(state);

    let body = if enabled {
        format!("Status: active.\nAuto convert: ON.\nToggle: {hotkey_text}")
    } else {
        format!("Status: paused.\nAuto convert: OFF.\nToggle: {hotkey_text}")
    };

    if let Err(e) = crate::platform::win::tray::balloon_info(hwnd, "Rust Switcher", &body) {
        tracing::warn!(error = ?e, "tray balloon failed");
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;
    use crate::{app::HotkeySequenceValues, config};

    fn seq(vk: u32) -> config::HotkeySequence {
        config::HotkeySequence {
            first: config::HotkeyChord {
                mods: 0,
                mods_vks: 0,
                vk: Some(vk),
            },
            second: None,
            third: None,
            max_gap_ms: 250,
        }
    }

    #[test]
    fn failed_start_releases_the_owner_once_and_allows_restart() {
        use std::cell::Cell;

        use windows::Win32::Foundation::E_FAIL;
        let hwnd = HWND(ptr::dangling_mut());
        for fail_at in 0..=3 {
            let count = Cell::new(0);
            let step = || {
                let stage = count.get();
                count.set(stage + 1);
                if stage == fail_at {
                    Err(E_FAIL.into())
                } else {
                    Ok(())
                }
            };
            let cleanup = Cell::new(0);
            let ready = Cell::new(false);
            let result = start_window(
                hwnd,
                |_| step().map(|()| config::Config::default()),
                step,
                step,
                |_, _| ready.set(true),
                |window| {
                    assert!(state::paint_state(window).is_none());
                    cleanup.set(cleanup.get() + 1);
                },
            );
            assert_eq!(count.get(), (fail_at + 1).min(3));
            assert_eq!(result.is_ok(), fail_at == 3);
            assert_eq!(ready.get(), result.is_ok());
            assert_eq!(cleanup.get(), i32::from(result.is_err()));
            assert_eq!(state::detach(hwnd), result.is_ok());
            assert!(!state::detach(hwnd));
        }
    }

    #[test]
    fn unavailable_run_settings_are_independent_of_hook_startup() {
        use windows::Win32::Foundation::E_FAIL;
        let hwnd = HWND(ptr::dangling_mut());
        for migrate_failed in [true, false] {
            let mut can_edit = true;
            let result = start_window(
                hwnd,
                |_| {
                    can_edit = read_autostart(
                        || {
                            if migrate_failed {
                                Err(E_FAIL.into())
                            } else {
                                Ok(())
                            }
                        },
                        || {
                            assert!(!migrate_failed);
                            Err(E_FAIL.into())
                        },
                    )
                    .is_ok();
                    Ok(config::Config::default())
                },
                || Ok(()),
                || Ok(()),
                |_, _| {},
                |_| panic!("nonfatal"),
            );
            assert!(result.is_ok() && !can_edit);
            assert!(state::detach(hwnd));
        }
    }

    #[test]
    fn tray_only_advertises_the_available_pause_gesture() {
        let binding = Some(seq(65));
        let mut state = AppState {
            active_pause_hotkey_sequence: binding,
            ..Default::default()
        };
        assert_eq!(tray_toggle_hotkey_text(&state), "not set");
        state.active_hotkey_sequences.pause = binding;
        assert_eq!(
            tray_toggle_hotkey_text(&state),
            format_hotkey_sequence(binding)
        );
    }

    #[test]
    fn reactivating_pause_checks_the_already_running_sequences() {
        let mut keys = HotkeySequenceValues {
            pause: Some(seq(65)),
            last_word: Some(seq(65)),
            ..Default::default()
        };
        assert!(keys.pause_conflicts());
        keys.pause = Some(seq(66));
        assert!(!keys.pause_conflicts());
    }

    #[test]
    fn last_word_hotkey_tries_selection_first_when_sequences_match() {
        let state = AppState {
            active_hotkey_sequences: HotkeySequenceValues {
                last_word: Some(seq(u32::from(b'A'))),
                selection: Some(seq(u32::from(b'A'))),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(runtime::selection_first(
            &state.active_hotkey_sequences,
            false
        ));
    }

    #[test]
    fn last_word_hotkey_does_not_try_selection_when_sequences_differ() {
        let state = AppState {
            active_hotkey_sequences: HotkeySequenceValues {
                last_word: Some(seq(u32::from(b'A'))),
                selection: Some(seq(u32::from(b'B'))),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(!runtime::selection_first(
            &state.active_hotkey_sequences,
            false
        ));
    }

    #[test]
    fn stop_hotkey_capture_clears_active_capture_state() {
        let mut state = AppState::default();
        state
            .hotkey_capture
            .start(crate::app::HotkeySlot::LastSequence);
        assert!(state.hotkey_capture.active);

        stop_hotkey_capture_ui(HWND::default(), &mut state);

        assert!(!state.hotkey_capture.active);
        assert_eq!(state.hotkey_capture.slot, None);
        assert_eq!(state.hotkey_capture.pending_mods, 0);
        assert_eq!(state.hotkey_capture.pending_mods_vks, 0);
    }

    #[test]
    fn hotkey_capture_focus_fallback_prefers_apply_button() {
        let mut state = AppState::default();
        state.buttons.apply = HWND(ptr::dangling_mut());

        let target = hotkey_capture_focus_fallback(HWND(ptr::dangling_mut()), &state);
        assert_eq!(target, state.buttons.apply);
    }

    #[test]
    fn hotkey_capture_focus_fallback_uses_window_when_apply_missing() {
        let state = AppState::default();
        let hwnd = HWND(ptr::dangling_mut());

        let target = hotkey_capture_focus_fallback(hwnd, &state);
        assert_eq!(target, hwnd);
    }
}
