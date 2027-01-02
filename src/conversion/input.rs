use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY,
};

/// Virtual key code for the Left Arrow key.
///
/// Used to move the caret left when selecting previously inserted text.
const VK_LEFT_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0x25);

/// Virtual key code for the Right Arrow key.
///
/// Used to move the caret right when selecting previously inserted text.
const VK_RIGHT_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0x27);

/// Virtual key code for the Shift key.
///
/// Used as a selection modifier.
const VK_SHIFT_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0x10);

/// Builds down/up events for each UTF-16 code unit, including surrogate pairs.
fn unicode_events(text: &str) -> Vec<INPUT> {
    use windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_UNICODE;

    fn unicode_input(unit: u16, key_up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: if key_up {
                        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                    } else {
                        KEYEVENTF_UNICODE
                    },
                    time: 0,
                    dwExtraInfo: crate::platform::win::keyboard::OWN_INPUT_MARKER,
                },
            },
        }
    }

    let units: Vec<u16> = text.encode_utf16().collect();
    units
        .into_iter()
        .flat_map(|u| [unicode_input(u, false), unicode_input(u, true)])
        .collect()
}

fn input_struct_size_i32() -> Option<i32> {
    i32::try_from(std::mem::size_of::<INPUT>()).ok()
}

/// Constructs one virtual key event for a later input batch.
fn key_event(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS::default()
                },
                time: 0,
                dwExtraInfo: crate::platform::win::keyboard::OWN_INPUT_MARKER,
            },
        },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Delivery {
    Cancelled,
    Rejected,
    Partial,
    Complete,
}

const MAX_CHARS: usize = 4096;

struct Batch {
    inputs: Vec<INPUT>,
    shift_index: Option<usize>,
}

impl Batch {
    /// A nonzero short write may already have moved the caret or erased text.
    /// Never retry the batch. Release only a Shift pressed by this batch.
    fn submit(
        &self,
        target_is_current: impl FnOnce() -> bool,
        is_secure: impl FnOnce() -> bool,
        mut send: impl FnMut(&[INPUT], i32) -> usize,
    ) -> Delivery {
        let Some(size) = input_struct_size_i32() else {
            return Delivery::Cancelled;
        };
        if is_secure() || !target_is_current() {
            return Delivery::Cancelled;
        }
        let sent = send(&self.inputs, size);
        if sent == 0 {
            return Delivery::Rejected;
        }
        if sent == self.inputs.len() {
            return Delivery::Complete;
        }
        if self.shift_index.is_some_and(|index| sent > index) {
            send(&[key_event(VK_SHIFT_KEY, true)], size);
        }
        Delivery::Partial
    }

    fn send(&self, target_is_current: impl FnOnce() -> bool) -> Delivery {
        use crate::{
            input::ring_buffer,
            platform::win::{intent, secure_input},
        };
        if !intent::is_current() {
            return Delivery::Cancelled;
        }
        let delivery = self.submit(
            || {
                target_is_current()
                    && intent::modifiers_released()
                    && intent::is_current()
                    && ring_buffer::begin_delivery()
            },
            || secure_input::protect_current_context().blocks_text(),
            |inputs, size| unsafe { SendInput(inputs, size) as usize },
        );
        match delivery {
            Delivery::Complete => intent::submitted(),
            Delivery::Rejected => {
                ring_buffer::reject_delivery();
                intent::note("Input rejected");
            }
            Delivery::Partial => intent::note("Partial input"),
            Delivery::Cancelled => {}
        }
        delivery
    }
}

fn selection_batch(text: &str) -> Option<Batch> {
    let units = text.encode_utf16().count();
    if units == 0 || units > MAX_CHARS {
        return None;
    }
    let delete = VIRTUAL_KEY(0x2E);
    let mut inputs = vec![key_event(delete, false), key_event(delete, true)];
    inputs.extend(unicode_events(text));
    for _ in 0..units {
        inputs.extend([key_event(VK_LEFT_KEY, false), key_event(VK_LEFT_KEY, true)]);
    }
    let shift_index = inputs.len();
    inputs.push(key_event(VK_SHIFT_KEY, false));
    for _ in 0..units {
        inputs.extend([
            key_event(VK_RIGHT_KEY, false),
            key_event(VK_RIGHT_KEY, true),
        ]);
    }
    inputs.push(key_event(VK_SHIFT_KEY, true));
    Some(Batch {
        inputs,
        shift_index: Some(shift_index),
    })
}

/// Keep the selection command's boolean contract. A short write also
/// invalidates any word journal for this field, even if reselection failed.
pub fn replace_selection_unicode(text: &str, target_is_current: impl FnOnce() -> bool) -> bool {
    let Some(batch) = selection_batch(text) else {
        return false;
    };
    match batch.send(target_is_current) {
        Delivery::Complete => true,
        Delivery::Partial => {
            crate::input::ring_buffer::invalidate();
            false
        }
        Delivery::Cancelled | Delivery::Rejected => false,
    }
}

fn caret_batch(
    core_len: usize,
    suffix_len: usize,
    suffix_spaces_only: bool,
    suffix_text: &str,
    converted: &str,
) -> Option<Batch> {
    if core_len == 0
        || core_len.saturating_add(suffix_len) > MAX_CHARS
        || converted
            .encode_utf16()
            .count()
            .saturating_add(suffix_text.encode_utf16().count())
            > MAX_CHARS
    {
        return None;
    }
    let mut inputs = Vec::new();
    let append_taps = |inputs: &mut Vec<INPUT>, vk: VIRTUAL_KEY, count: usize| {
        for _ in 0..count {
            inputs.extend([key_event(vk, false), key_event(vk, true)]);
        }
    };
    if suffix_spaces_only {
        append_taps(&mut inputs, VK_LEFT_KEY, suffix_len);
        append_taps(&mut inputs, VIRTUAL_KEY(0x08), core_len);
        inputs.extend(unicode_events(converted));
        append_taps(&mut inputs, VK_RIGHT_KEY, suffix_len);
    } else {
        append_taps(&mut inputs, VIRTUAL_KEY(0x08), core_len + suffix_len);
        inputs.extend(unicode_events(converted));
        inputs.extend(unicode_events(suffix_text));
    }
    Some(Batch {
        inputs,
        shift_index: None,
    })
}

/// Submit Backspaces, replacement and caret movement as one ordered batch.
pub(crate) fn replace_before_caret(
    core_len: usize,
    suffix_len: usize,
    suffix_spaces_only: bool,
    suffix_text: &str,
    converted: &str,
    target_is_current: impl FnOnce() -> bool,
) -> Delivery {
    let Some(batch) = caret_batch(
        core_len,
        suffix_len,
        suffix_spaces_only,
        suffix_text,
        converted,
    ) else {
        return Delivery::Cancelled;
    };
    batch.send(target_is_current)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_UNICODE;

    use super::*;

    fn keyboard(input: &INPUT) -> KEYBDINPUT {
        assert_eq!(input.r#type, INPUT_KEYBOARD);
        let key = unsafe { input.Anonymous.ki };
        assert_eq!(
            key.dwExtraInfo,
            crate::platform::win::keyboard::OWN_INPUT_MARKER
        );
        key
    }

    #[test]
    fn changed_target_and_secure_context_cancel_before_input() {
        for batch in [
            selection_batch("abc").unwrap(),
            caret_batch(3, 0, false, "", "xyz").unwrap(),
        ] {
            for (secure, current) in [(true, true), (false, false)] {
                assert_eq!(
                    batch.submit(|| current, || secure, |_, _| panic!("must not send")),
                    Delivery::Cancelled
                );
            }
        }
    }

    #[test]
    fn short_write_never_replays_and_only_releases_our_shift() {
        for batch in [
            selection_batch("a😀").unwrap(),
            caret_batch(3, 1, true, " ", "xyz").unwrap(),
        ] {
            let len = batch.inputs.len();
            let mut cases = vec![0, 1, 2, len - 1, len];
            if let Some(shift) = batch.shift_index {
                cases.extend([shift - 1, shift, shift + 1]);
            }
            for sent in cases {
                let mut calls = 0;
                let delivery = batch.submit(
                    || true,
                    || false,
                    |inputs, size| {
                        assert_eq!(Some(size), input_struct_size_i32());
                        calls += 1;
                        if calls == 1 {
                            assert_eq!(inputs.len(), len);
                            for input in inputs {
                                keyboard(input);
                            }
                            sent
                        } else {
                            assert_eq!(inputs.len(), 1);
                            let release = keyboard(&inputs[0]);
                            assert_eq!(release.wVk, VK_SHIFT_KEY);
                            assert_eq!(release.dwFlags, KEYEVENTF_KEYUP);
                            1
                        }
                    },
                );
                let expected = if sent == 0 {
                    Delivery::Rejected
                } else if sent == len {
                    Delivery::Complete
                } else {
                    Delivery::Partial
                };
                assert_eq!(delivery, expected);
                let release = batch
                    .shift_index
                    .is_some_and(|index| sent > index && sent < len);
                assert_eq!(calls, 1 + usize::from(release));
            }
        }
    }

    #[test]
    fn caret_preserves_spaces_and_retypes_other_suffixes() {
        let taps = |batch: Batch| {
            let (pairs, remainder) = batch.inputs.as_chunks::<2>();
            assert!(remainder.is_empty());
            pairs
                .iter()
                .map(|pair| {
                    let down = keyboard(&pair[0]);
                    let up = keyboard(&pair[1]);
                    assert_eq!(down.wVk, up.wVk);
                    assert_eq!(down.wScan, up.wScan);
                    assert_eq!(down.dwFlags | KEYEVENTF_KEYUP, up.dwFlags);
                    if down.dwFlags == KEYEVENTF_UNICODE {
                        (0, down.wScan)
                    } else {
                        (down.wVk.0, 0)
                    }
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            taps(caret_batch(1, 2, true, "  ", "😀").unwrap()),
            [
                (0x25, 0),
                (0x25, 0),
                (8, 0),
                (0, 0xd83d),
                (0, 0xde00),
                (0x27, 0),
                (0x27, 0)
            ]
        );
        assert_eq!(
            taps(caret_batch(1, 1, false, ".", "x").unwrap()),
            [(8, 0), (8, 0), (0, u16::from(b'x')), (0, u16::from(b'.'))]
        );
    }

    #[test]
    fn replacement_limits_count_utf16_units_and_bound_deletion() {
        let max = "😀".repeat(2048);
        assert!(selection_batch(&max).is_some());
        assert!(selection_batch(&format!("{max}a")).is_none());
        assert!(selection_batch("").is_none());
        assert!(caret_batch(4096, 0, false, "", &max).is_some());
        assert!(caret_batch(1, 1, false, ".", &max).is_none());
        assert!(caret_batch(4096, 1, true, " ", "a").is_none());
        assert!(caret_batch(usize::MAX, 1, true, " ", "a").is_none());
        assert!(caret_batch(0, 0, false, "", "a").is_none());
    }
}
