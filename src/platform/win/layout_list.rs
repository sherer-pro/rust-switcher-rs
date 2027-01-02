//! Read the current Windows layout order. Callers decide which handles to use.

use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayoutList, HKL};

pub(crate) const MAX_INSTALLED_LAYOUTS: usize = 1024;

pub(crate) fn read(limit: usize) -> Vec<HKL> {
    read_with(limit, |buffer| unsafe { GetKeyboardLayoutList(buffer) })
}

fn read_with(limit: usize, mut query: impl FnMut(Option<&mut [HKL]>) -> i32) -> Vec<HKL> {
    let Ok(count) = usize::try_from(query(None)) else {
        return Vec::new();
    };
    let mut handles = Vec::new();
    if count == 0 || count > limit || handles.try_reserve_exact(count).is_err() {
        return handles;
    }
    handles.resize(count, HKL::default());
    // The catalog can shrink between calls. Never publish unfilled slots.
    let Ok(copied) = usize::try_from(query(Some(&mut handles))) else {
        return Vec::new();
    };
    if copied > count {
        return Vec::new();
    }
    handles.truncate(copied);
    handles
}

#[cfg(test)]
pub(crate) fn sample_handles() -> [HKL; 5] {
    // US, a second English variant, an IME, a duplicate and a null entry.
    [0x0409_0409usize, 0xf001_0409, 0xe001_0411, 0x0409_0409, 0].map(|raw| HKL(raw as *mut _))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumeration_preserves_raw_order_and_only_returns_copied_handles() {
        let sample = sample_handles();
        let result = read_with(MAX_INSTALLED_LAYOUTS, |buffer| {
            let Some(buffer) = buffer else { return 7 };
            buffer[..sample.len()].copy_from_slice(&sample);
            5
        });
        assert_eq!(result, sample);
    }

    #[test]
    fn enumeration_rejects_failed_or_inconsistent_counts() {
        for count in [-1, 0, 1025] {
            assert!(
                read_with(MAX_INSTALLED_LAYOUTS, |buffer| {
                    assert!(buffer.is_none());
                    count
                })
                .is_empty()
            );
        }
        for copied in [-1, 0, 3] {
            assert!(
                read_with(MAX_INSTALLED_LAYOUTS, |buffer| {
                    if buffer.is_none() { 2 } else { copied }
                })
                .is_empty()
            );
        }
    }
}
