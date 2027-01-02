use mapping::ConversionDirection;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{GetKeyboardLayout, HKL},
    WindowsAndMessaging::GetForegroundWindow,
};

use super::{
    mapping,
    multilang::{self, Policy},
    selection_probe::{CapturedSelection, FocusTarget, SelectionProbe, probe_selection},
};
use crate::{
    conversion::input::replace_selection_unicode,
    layout_list,
    platform::win::{intent, layouts},
};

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
// entering the probe and when the probe returns. The command owner waits for modifiers.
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
        SelectionProbe::Blocked => {
            intent::note("Selection unavailable");
            return ConvertOutcome::Cancelled;
        }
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
        intent::note("No conversion plan");
        return Ok(());
    };

    // Validate the actual range after building the batch and checking the field.
    // UIA can block during validation, so finish with cheap command checks.
    let mut changed = false;
    if !replace_selection_unicode(&plan.text, || {
        changed = !is_current()
            || !selection.is_current()
            || !plan.layouts_are_current()
            || !selection.target.is_current()
            || !is_current();
        !changed
    }) {
        if changed {
            intent::note("Selection changed");
            return Err(ConvertSelectionError::TargetChanged);
        }
        return Err(ConvertSelectionError::InputRejected);
    }

    // Input was already accepted. A late activation failure must not replay it.
    if !is_current() || layouts::activate_layout_for_window(plan.target, selection.target).is_err()
    {
        intent::note("Layout request failed");
        tracing::warn!("selection input accepted but the layout change could not be requested");
    }
    // Invalidating this journal advances the generation and revokes the command.
    crate::input::ring_buffer::invalidate();
    Ok(())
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
    let focus = FocusTarget::capture()?;
    let layout = unsafe { GetKeyboardLayout(focus.thread_id()) };
    expected_direction_for_layout(layout)
}

/// Cycle the layouts installed for the focused input thread.
pub fn switch_keyboard_layout() -> windows::core::Result<()> {
    let Some(target) = FocusTarget::capture() else {
        return Ok(());
    };
    switch_layout_for(target)
}

pub(crate) fn switch_layout_for(target: FocusTarget) -> windows::core::Result<()> {
    let cur = unsafe { GetKeyboardLayout(target.thread_id()) };
    // Keep the raw order for explicit cycling, including IMEs and duplicate handles.
    let layouts = layout_list::read(usize::MAX);
    if layouts.is_empty() {
        return Ok(());
    }
    let next = next_layout(&layouts, cur);
    layouts::request_cycle_layout(layouts::LayoutId(next.0 as usize), target)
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
