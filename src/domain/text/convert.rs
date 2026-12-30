use std::ptr::null_mut;

use mapping::ConversionDirection;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{GetKeyboardLayout, GetKeyboardLayoutList, HKL},
    WindowsAndMessaging::GetForegroundWindow,
};

use super::{
    mapping,
    multilang::{self, Policy},
    selection_probe::{CapturedSelection, FocusTarget, SelectionProbe, probe_selection},
};
use crate::{conversion::input::replace_selection_unicode, platform::win::layouts};

const MAX_SELECTION_CHARS: usize = 512;

/// Converts the currently selected text, if there is any selection.
///
/// Returns `false` only when no supported selection is present. A failed probe
/// returns `true` to suppress fallback input against an unreadable target.
#[allow(dead_code)]
#[tracing::instrument(level = "trace")]
pub fn convert_selection_if_any() -> bool {
    convert_selection_if_any_impl(SelectionDirectionMode::TextThenForeground)
}

pub fn smart_convert_selection_if_any() -> bool {
    convert_selection_if_any_impl(SelectionDirectionMode::TextOnly)
}

fn convert_selection_if_any_impl(mode: SelectionDirectionMode) -> bool {
    match convert_selection_outcome(MAX_SELECTION_CHARS, mode) {
        ConvertOutcome::Noop => false,
        ConvertOutcome::Ok | ConvertOutcome::Cancelled => true,
        ConvertOutcome::Err(e) => {
            tracing::warn!(error = ?e, "selection conversion failed");
            true
        }
    }
}

pub fn convert_selection() {
    convert_selection_impl(SelectionDirectionMode::TextThenForeground);
}

pub fn smart_convert_selection() {
    convert_selection_impl(SelectionDirectionMode::TextOnly);
}

fn convert_selection_impl(mode: SelectionDirectionMode) {
    tracing::trace!("convert_selection called");
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        tracing::warn!("foreground window is null");
        return;
    }

    match convert_selection_outcome(MAX_SELECTION_CHARS, mode) {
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

/// Attempts to convert selection and returns a high level outcome.
///
/// Revalidates the captured target, selection range and text before input.
fn convert_selection_outcome(max_chars: usize, mode: SelectionDirectionMode) -> ConvertOutcome {
    let selection = match probe_selection(max_chars) {
        SelectionProbe::Absent => return ConvertOutcome::Noop,
        // A busy or unreadable target must not fall through to last-word deletion.
        SelectionProbe::Blocked => {
            crate::platform::win::intent::note("Selection unavailable");
            return ConvertOutcome::Cancelled;
        }
        SelectionProbe::Selected(selection) => selection,
    };

    match convert_selection_from_text(&selection, mode) {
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
        crate::platform::win::intent::note("No conversion plan");
        return Ok(());
    };
    let converted = plan.text;

    // Revalidate the actual range after building the batch and checking field
    // protection. A shared HWND alone cannot identify a browser selection.
    let mut changed = false;
    if !replace_selection_unicode(&converted, || {
        changed = !selection.is_current();
        !changed
    }) {
        if changed {
            crate::platform::win::intent::note("Selection changed");
            return Err(ConvertSelectionError::TargetChanged);
        }
        return Err(ConvertSelectionError::InputRejected);
    }

    crate::input::ring_buffer::invalidate();
    if selection.target.is_current() {
        let _ = layouts::activate_layout_for_window(plan.target, selection.target);
    }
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

/// Enumerates installed keyboard layouts for the current desktop.
///
/// Returns an empty vector when enumeration fails or yields no results.
fn installed_layouts() -> Vec<HKL> {
    let n = unsafe { GetKeyboardLayoutList(None) };
    let Ok(layout_count) = usize::try_from(n) else {
        return Vec::new();
    };
    if layout_count == 0 {
        return Vec::new();
    }

    let mut layouts = vec![HKL(null_mut()); layout_count];

    let n2 = unsafe { GetKeyboardLayoutList(Some(layouts.as_mut_slice())) };
    let Ok(filled) = usize::try_from(n2) else {
        return Vec::new();
    };
    if filled == 0 {
        return Vec::new();
    }

    layouts.truncate(filled);
    layouts
}

/// Cycle the layouts installed for the focused input thread.
pub fn switch_keyboard_layout() -> windows::core::Result<()> {
    let Some(focus) = FocusTarget::capture() else {
        return Ok(());
    };
    let cur = unsafe { GetKeyboardLayout(focus.thread_id()) };
    let layouts = installed_layouts();
    if layouts.is_empty() {
        return Ok(());
    }
    let next = next_layout(&layouts, cur);
    layouts::activate_layout_for_window(layouts::LayoutId(next.0 as usize), focus)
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
