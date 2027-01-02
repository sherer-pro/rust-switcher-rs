use std::{thread, time::Duration};

use mapping::ConversionDirection;
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyboardLayout, HKL, VK_LSHIFT, VK_RSHIFT},
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, PostMessageW, WM_INPUTLANGCHANGEREQUEST,
        },
    },
};

use super::{
    mapping,
    multilang::{self, Policy},
    selection_probe::{CapturedSelection, SelectionProbe, probe_selection},
};
use crate::{conversion::input::replace_selection_unicode, layout_list, platform::win::layouts};

const MAX_SELECTION_CHARS: usize = 512;

/// Converts the currently selected text, if there is any selection.
///
/// Returns `false` only when no supported selection is present. A failed probe
/// returns `true` to suppress fallback input against an unreadable target.
#[allow(dead_code)]
#[tracing::instrument(level = "trace", skip(is_current))]
pub fn convert_selection_if_any(is_current: impl Fn() -> bool) -> bool {
    convert_selection_if_any_impl(is_current, SelectionDirectionMode::TextThenForeground)
}

pub fn smart_convert_selection_if_any(is_current: impl Fn() -> bool) -> bool {
    convert_selection_if_any_impl(is_current, SelectionDirectionMode::TextOnly)
}

fn convert_selection_if_any_impl(
    is_current: impl Fn() -> bool,
    mode: SelectionDirectionMode,
) -> bool {
    match convert_selection_outcome(is_current, MAX_SELECTION_CHARS, mode) {
        ConvertOutcome::Noop => false,
        ConvertOutcome::Ok | ConvertOutcome::Cancelled => true,
        ConvertOutcome::Err(e) => {
            tracing::warn!(error = ?e, "selection conversion failed");
            true
        }
    }
}

pub fn convert_selection(is_current: impl Fn() -> bool) {
    convert_selection_impl(is_current, SelectionDirectionMode::TextThenForeground);
}

pub fn smart_convert_selection(is_current: impl Fn() -> bool) {
    convert_selection_impl(is_current, SelectionDirectionMode::TextOnly);
}

fn convert_selection_impl(is_current: impl Fn() -> bool, mode: SelectionDirectionMode) {
    tracing::trace!("convert_selection called");
    if !is_current() {
        return;
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        tracing::warn!("foreground window is null");
        return;
    }

    if !wait_shift_released(150) {
        tracing::info!("wait_shift_released returned false");
        return;
    }

    match convert_selection_outcome(is_current, MAX_SELECTION_CHARS, mode) {
        ConvertOutcome::Noop => tracing::trace!("no selection"),
        ConvertOutcome::Ok | ConvertOutcome::Cancelled => {}
        ConvertOutcome::Err(e) => {
            tracing::warn!(error = ?e, "selection conversion failed");
        }
    }
}

#[derive(Copy, Clone, Debug)]
enum SelectionDirectionMode {
    TextThenForeground,
    TextOnly,
}

/// High level outcome of a conversion attempt.
///
/// This is designed for UI boundary code to decide whether to notify the user.
#[derive(Debug)]
enum ConvertOutcome {
    Noop,
    Cancelled,
    Ok,
    Err(ConvertSelectionError),
}

// An absent selection may authorize fallback. Check the command both before
// entering the probe (including after a Shift wait) and when the probe returns.
fn probe_current(
    is_current: &impl Fn() -> bool,
    probe: impl FnOnce() -> SelectionProbe,
) -> SelectionProbe {
    if !is_current() {
        return SelectionProbe::Blocked;
    }
    let result = probe();
    if is_current() {
        result
    } else {
        SelectionProbe::Blocked
    }
}

/// Attempts to convert selection and returns a high level outcome.
///
/// Revalidates the captured target, selection range and text before input.
fn convert_selection_outcome(
    is_current: impl Fn() -> bool,
    max_chars: usize,
    mode: SelectionDirectionMode,
) -> ConvertOutcome {
    let selection = match probe_current(&is_current, || probe_selection(max_chars)) {
        SelectionProbe::Absent => return ConvertOutcome::Noop,
        // A busy or unreadable target must not fall through to last-word deletion.
        SelectionProbe::Blocked => return ConvertOutcome::Cancelled,
        SelectionProbe::Selected(selection) => selection,
    };

    match convert_selection_from_text(is_current, &selection, mode) {
        Ok(()) => ConvertOutcome::Ok,
        Err(e) => ConvertOutcome::Err(e),
    }
}

/// Errors that can occur while replacing the current selection with converted text.
#[derive(Debug)]
enum ConvertSelectionError {
    TargetChanged,
    InputRejected,
}

/// Replaces currently selected text with layout converted text.
///
/// Returns `Ok(())` when the target and selection were revalidated and Windows
/// accepted the complete replacement/reselection batch.
///
/// Keyboard layout switching is best effort and does not affect the result.
fn convert_selection_from_text(
    is_current: impl Fn() -> bool,
    selection: &CapturedSelection,
    mode: SelectionDirectionMode,
) -> Result<(), ConvertSelectionError> {
    let text = &selection.text;
    let policy = match mode {
        SelectionDirectionMode::TextThenForeground => Policy::Manual,
        SelectionDirectionMode::TextOnly => Policy::Smart,
    };
    // Selection can predate the foreground keyboard layout. For letters, inspect
    // all supported source layouts; punctuation uses the actual foreground layout.
    let source = if text.chars().any(char::is_alphabetic) {
        None
    } else {
        layouts::foreground_layout()
    };
    let Some(plan) = multilang::plan_text(text, source, policy) else {
        return Ok(());
    };

    thread::sleep(Duration::from_millis(u64::from(
        crate::config::CONVERSION_DELAY_MS,
    )));

    if !is_current() || !selection.is_current() {
        return Err(ConvertSelectionError::TargetChanged);
    }

    // One SendInput call keeps Delete, insertion and reselection together.
    // Recheck the ordered layout set, window and command at the input boundary.
    if !replace_selection_unicode(&plan.text, || {
        plan.layouts_are_current() && selection.target.is_current() && is_current()
    }) {
        return Err(ConvertSelectionError::InputRejected);
    }

    // Input was already accepted. A late activation failure must not replay it.
    if !is_current()
        || !selection.target.is_current()
        || layouts::activate_layout_for_window(plan.target, selection.target.foreground_hwnd())
            .is_err()
    {
        tracing::warn!("selection input accepted but the layout change could not be requested");
    }
    Ok(())
}

/// Returns the current foreground window, or `None` if it is null.
fn foreground_window() -> Option<HWND> {
    let fg = unsafe { GetForegroundWindow() };
    (!fg.0.is_null()).then_some(fg)
}

/// Returns the current keyboard layout for the thread owning `fg`.
fn current_layout_for_window(fg: HWND) -> HKL {
    unsafe {
        let tid = GetWindowThreadProcessId(fg, None);
        GetKeyboardLayout(tid)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum LayoutLanguage {
    English,
    Russian,
}

const LANG_ID_PRIMARY_MASK: u16 = 0x03ff;
const LANG_ENGLISH: u16 = 0x0009;
const LANG_RUSSIAN: u16 = 0x0019;

fn lang_id_from_hkl(hkl: HKL) -> u16 {
    (hkl.0 as usize & 0xffff) as u16
}

fn primary_lang_id(lang_id: u16) -> u16 {
    lang_id & LANG_ID_PRIMARY_MASK
}

/// Returns the active language of the layout (based on LANGID in HKL).
fn active_layout_language(hkl: HKL) -> Option<LayoutLanguage> {
    match primary_lang_id(lang_id_from_hkl(hkl)) {
        LANG_RUSSIAN => Some(LayoutLanguage::Russian),
        LANG_ENGLISH => Some(LayoutLanguage::English),
        _ => None,
    }
}

/// Returns the expected conversion direction for a given keyboard layout.
fn expected_direction_for_layout(hkl: HKL) -> Option<ConversionDirection> {
    match active_layout_language(hkl) {
        Some(LayoutLanguage::Russian) => Some(ConversionDirection::RuToEn),
        Some(LayoutLanguage::English) => Some(ConversionDirection::EnToRu),
        None => None,
    }
}

pub(crate) fn expected_direction_for_foreground_window() -> Option<ConversionDirection> {
    let fg = foreground_window()?;
    let layout = current_layout_for_window(fg);
    expected_direction_for_layout(layout)
}

/// Switches the keyboard layout for the current foreground window to the next installed layout.
///
/// Algorithm:
/// - obtains the foreground window
/// - reads the current layout for that window thread
/// - enumerates installed layouts
/// - selects the next one cyclically
/// - posts `WM_INPUTLANGCHANGEREQUEST` to the window
///
/// Returns `Ok(())` when the operation is completed or skipped:
/// - no foreground window
/// - no layouts available
///
/// Returns `Err` only if posting the request fails.
pub fn switch_keyboard_layout() -> windows::core::Result<()> {
    let Some(target) = super::FocusTarget::capture() else {
        return Ok(());
    };
    switch_layout_for(target)
}

pub(crate) fn switch_layout_for(target: super::FocusTarget) -> windows::core::Result<()> {
    let fg = target.foreground_hwnd();
    let cur = current_layout_for_window(fg);
    // Cycle over the complete raw order, including IMEs and duplicate handles.
    let layouts = layout_list::read(usize::MAX);
    if layouts.is_empty() {
        return Ok(());
    }

    let next = next_layout(&layouts, cur);
    if !target.is_current() {
        return Ok(());
    }
    post_layout_change(fg, next)
}

/// Returns the next layout in `layouts` after `cur`, cycling back to the first.
///
/// If `cur` is not found, returns `cur`.
fn next_layout(layouts: &[HKL], cur: HKL) -> HKL {
    layouts
        .iter()
        .position(|&h| h == cur)
        .and_then(|i| layouts.get((i + 1) % layouts.len()).copied())
        .unwrap_or(cur)
}

/// Posts a layout change request message to the foreground window.
///
/// Uses `WM_INPUTLANGCHANGEREQUEST`. The `hkl` is passed through `LPARAM`.
fn post_layout_change(fg: HWND, hkl: HKL) -> windows::core::Result<()> {
    unsafe {
        PostMessageW(
            Some(fg),
            WM_INPUTLANGCHANGEREQUEST,
            WPARAM(0),
            LPARAM(hkl.0 as isize),
        )?;
    }
    Ok(())
}

/// Waits until both left and right Shift keys are released or the timeout elapses.
///
/// Returns `true` as soon as neither Shift key is currently pressed.
pub fn wait_shift_released(timeout_ms: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);

    while std::time::Instant::now() < deadline {
        let l = unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) }.cast_unsigned();
        let r = unsafe { GetAsyncKeyState(i32::from(VK_RSHIFT.0)) }.cast_unsigned();

        let released = (l & 0x8000) == 0 && (r & 0x8000) == 0;
        if released {
            return true;
        }

        thread::sleep(Duration::from_millis(1));
    }

    false
}

/// Checks whether text is eligible for selection conversion.
///
/// Optimization:
/// `s.chars().nth(max_chars).is_none()` stops early for long strings, unlike `chars().count()`.
pub(super) fn is_convertible_selection(s: &str, max_chars: usize) -> bool {
    !s.is_empty() && !s.contains('\n') && !s.contains('\r') && s.chars().nth(max_chars).is_none()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn stale_commands_skip_the_probe_and_cannot_authorize_fallback() {
        let current = Cell::new(false);
        let check = || current.get();
        let stale = probe_current(&check, || panic!("stale command probed a field"));
        assert!(matches!(stale, SelectionProbe::Blocked));
        current.set(true);
        let stale = probe_current(&check, || {
            current.set(false);
            SelectionProbe::Absent
        });
        assert!(matches!(stale, SelectionProbe::Blocked));
        current.set(true);
        assert!(matches!(
            probe_current(&check, || SelectionProbe::Absent),
            SelectionProbe::Absent
        ));
    }

    #[test]
    fn cycle_preserves_raw_order_and_keeps_an_absent_current_layout() {
        let handles = layout_list::sample_handles();
        assert_eq!(next_layout(&handles, handles[0]), handles[1]);
        assert_eq!(next_layout(&handles, handles[1]), handles[2]);
        assert_eq!(next_layout(&handles, handles[2]), handles[3]);
        let missing = HKL(0x0419_0419usize as *mut _);
        assert_eq!(next_layout(&handles, missing), missing);
        assert_eq!(next_layout(&[], missing), missing);
        assert_eq!(next_layout(&handles[..3], handles[2]), handles[0]);
    }
}
