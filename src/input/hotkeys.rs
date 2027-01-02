use windows::{
    Win32::{
        Foundation::{ERROR_HOTKEY_NOT_REGISTERED, HWND},
        UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey},
    },
    core::HRESULT,
};

use crate::config;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    ConvertLastWord,
    ConvertLastSequence,
    PauseToggle,
    ConvertSelection,
    SwitchLayout,
    SmartConvertLastWord,
    SmartConvertLastSequence,
    SmartConvertSelection,
}

// Диапазон 20000+ чтобы не пересекаться с control ids в WM_COMMAND
const HK_ID_BASE: i32 = 20000;

pub const HK_CONVERT_LAST_WORD_ID: i32 = HK_ID_BASE + 1;
pub const HK_CONVERT_LAST_SEQUENCE_ID: i32 = HK_ID_BASE + 2;
pub const HK_PAUSE_TOGGLE_ID: i32 = HK_ID_BASE + 3;
pub const HK_CONVERT_SELECTION_ID: i32 = HK_ID_BASE + 4;
pub const HK_SWITCH_LAYOUT_ID: i32 = HK_ID_BASE + 5;
pub const HK_SMART_CONVERT_LAST_WORD_ID: i32 = HK_ID_BASE + 6;
pub const HK_SMART_CONVERT_LAST_SEQUENCE_ID: i32 = HK_ID_BASE + 7;
pub const HK_SMART_CONVERT_SELECTION_ID: i32 = HK_ID_BASE + 8;

pub fn action_from_id(id: i32) -> Option<HotkeyAction> {
    match id {
        HK_CONVERT_LAST_WORD_ID => Some(HotkeyAction::ConvertLastWord),
        HK_CONVERT_LAST_SEQUENCE_ID => Some(HotkeyAction::ConvertLastSequence),
        HK_PAUSE_TOGGLE_ID => Some(HotkeyAction::PauseToggle),
        HK_CONVERT_SELECTION_ID => Some(HotkeyAction::ConvertSelection),
        HK_SWITCH_LAYOUT_ID => Some(HotkeyAction::SwitchLayout),
        HK_SMART_CONVERT_LAST_WORD_ID => Some(HotkeyAction::SmartConvertLastWord),
        HK_SMART_CONVERT_LAST_SEQUENCE_ID => Some(HotkeyAction::SmartConvertLastSequence),
        HK_SMART_CONVERT_SELECTION_ID => Some(HotkeyAction::SmartConvertSelection),
        _ => None,
    }
}

fn unregister_one_quiet(hwnd: HWND, id: i32) -> windows::core::Result<()> {
    if let Err(e) = unsafe { UnregisterHotKey(Some(hwnd), id) }
        && e.code() != HRESULT::from_win32(ERROR_HOTKEY_NOT_REGISTERED.0)
    {
        return Err(e);
    }
    Ok(())
}

fn register_one(hwnd: HWND, id: i32, hk: config::Hotkey) -> windows::core::Result<()> {
    #[cfg(debug_assertions)]
    crate::utils::helpers::debug_log(&format!(
        "RegisterHotKey id={} mods=0x{:X} vk=0x{:X}",
        id, hk.mods, hk.vk
    ));

    unsafe {
        RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(hk.mods), hk.vk)?;
    }

    #[cfg(debug_assertions)]
    crate::utils::helpers::debug_log(&format!("RegisterHotKey OK id={id}"));

    Ok(())
}

const SYSTEM_SLOTS: [(i32, &str); 5] = [
    (HK_CONVERT_LAST_WORD_ID, "Last Word"),
    (HK_CONVERT_LAST_SEQUENCE_ID, "Last Sequence"),
    (HK_PAUSE_TOGGLE_ID, "AutoConvert toggle"),
    (HK_CONVERT_SELECTION_ID, "Selection"),
    (HK_SWITCH_LAYOUT_ID, "Switch Layout"),
];

/// A system notification can run only after this window successfully registered
/// the current binding. Hook sequences have a separate dispatch path.
#[derive(Debug, Default)]
pub(crate) struct Registrations {
    active: [Option<config::Hotkey>; SYSTEM_SLOTS.len()],
}

impl Registrations {
    fn active_binding(&self, id: i32) -> Option<config::Hotkey> {
        SYSTEM_SLOTS
            .iter()
            .position(|(slot, _)| *slot == id)
            .and_then(|i| self.active[i])
    }

    pub(crate) fn pause(&self) -> Option<config::Hotkey> {
        self.active_binding(HK_PAUSE_TOGGLE_ID)
    }

    pub(crate) fn accepts(&self, id: i32, packed: isize) -> bool {
        // WM_HOTKEY carries the original modifiers and VK even if this slot
        // has since been re-registered. MOD_NOREPEAT is a registration option.
        self.active_binding(id).is_some_and(|hk| {
            (packed & 0x0f) as u32 == (hk.mods & 0x0f) && ((packed >> 16) & 0xffff) as u32 == hk.vk
        })
    }

    fn system_bindings(cfg: &config::Config) -> [Option<config::Hotkey>; SYSTEM_SLOTS.len()] {
        // A sequence already belongs to the hook. RegisterHotKey cannot
        // express a specific modifier side, multi-tap or shared action.
        [
            cfg.hotkey_convert_last_word
                .filter(|_| cfg.hotkey_convert_last_word_sequence.is_none()),
            cfg.hotkey_convert_last_sequence
                .filter(|_| cfg.hotkey_convert_last_sequence_sequence.is_none()),
            cfg.hotkey_pause
                .filter(|_| cfg.autoconvert_feature_enabled && cfg.hotkey_pause_sequence.is_none()),
            cfg.hotkey_convert_selection
                .filter(|_| cfg.hotkey_convert_selection_sequence.is_none()),
            cfg.hotkey_switch_layout
                .filter(|_| cfg.hotkey_switch_layout_sequence.is_none()),
        ]
    }

    pub(crate) fn apply(
        &mut self,
        hwnd: HWND,
        cfg: &config::Config,
    ) -> Vec<(&'static str, windows::core::Error)> {
        let bindings = Self::system_bindings(cfg);
        self.update(
            bindings,
            |id| unregister_one_quiet(hwnd, id),
            |id, hk| register_one(hwnd, id, hk),
        )
    }

    fn update<E>(
        &mut self,
        bindings: [Option<config::Hotkey>; SYSTEM_SLOTS.len()],
        mut unregister: impl FnMut(i32) -> Result<(), E>,
        mut register: impl FnMut(i32, config::Hotkey) -> Result<(), E>,
    ) -> Vec<(&'static str, E)> {
        // Release all old slots first so bindings can be swapped. If a release
        // fails, suppress the stale slot and continue with independent slots.
        let mut errors = Vec::new();
        let mut allowed = [true; SYSTEM_SLOTS.len()];
        self.active.fill(None);
        for (index, (id, name)) in SYSTEM_SLOTS.iter().copied().enumerate() {
            if let Err(error) = unregister(id) {
                allowed[index] = false;
                errors.push((name, error));
            }
        }
        for (index, (id, name)) in SYSTEM_SLOTS.iter().copied().enumerate() {
            if allowed[index]
                && let Some(hk) = bindings[index].filter(|hk| hk.vk != 0)
            {
                match register(id, hk) {
                    Ok(()) => self.active[index] = Some(hk),
                    Err(error) => errors.push((name, error)),
                }
            }
        }
        errors
    }

    pub(crate) fn set_pause(
        &mut self,
        hwnd: HWND,
        hotkey: Option<config::Hotkey>,
    ) -> windows::core::Result<()> {
        let index = 2;
        let (id, _) = SYSTEM_SLOTS[index];
        self.active[index] = None;
        unregister_one_quiet(hwnd, id)?;
        if let Some(hk) = hotkey.filter(|hk| hk.vk != 0) {
            register_one(hwnd, id, hk)?;
            self.active[index] = Some(hk);
        }
        Ok(())
    }

    pub(crate) fn remove_all(hwnd: HWND) {
        for (id, _) in SYSTEM_SLOTS {
            let _ = unregister_one_quiet(hwnd, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_sequences_take_precedence_over_their_legacy_system_mirror() {
        let legacy = Some(config::Hotkey { vk: 75, mods: 2 });
        let mut cfg = config::Config {
            hotkey_convert_last_word: legacy,
            hotkey_pause: legacy,
            autoconvert_feature_enabled: true,
            ..Default::default()
        };
        let mut specific = cfg.hotkey_switch_layout_sequence;
        if let Some(seq) = &mut specific {
            seq.first = config::HotkeyChord {
                vk: Some(75),
                mods: 2,
                mods_vks: config::MODVK_LCTRL,
            };
        }
        cfg.hotkey_convert_last_word_sequence = specific;
        assert!(
            Registrations::system_bindings(&cfg)
                .iter()
                .all(Option::is_none)
        );
        cfg.hotkey_convert_last_word_sequence = None;
        cfg.hotkey_pause_sequence = None;
        let bindings = Registrations::system_bindings(&cfg);
        assert!(bindings[0].is_some() && bindings[2].is_some());
        cfg.autoconvert_feature_enabled = false;
        assert!(Registrations::system_bindings(&cfg)[2].is_none());
    }

    #[test]
    fn failed_slot_does_not_prevent_later_registrations_and_retry() {
        let bindings = [Some(config::Hotkey { vk: 65, mods: 2 }); 5];
        for failed in [HK_CONVERT_LAST_WORD_ID, HK_PAUSE_TOGGLE_ID] {
            for fail_removal in [true, false] {
                let mut slots = Registrations::default();
                let errors = slots.update(
                    bindings,
                    |id| {
                        if fail_removal && id == failed {
                            Err(id)
                        } else {
                            Ok(())
                        }
                    },
                    |id, _| {
                        if id == failed {
                            assert!(!fail_removal);
                            Err(id)
                        } else {
                            Ok(())
                        }
                    },
                );
                assert_eq!(errors.len(), 1);
                for (id, _) in SYSTEM_SLOTS {
                    assert_eq!(slots.accepts(id, (65 << 16) | 2), id != failed);
                }
                let mut count = 0;
                let errors = slots.update(
                    bindings,
                    |_| Ok::<_, i32>(()),
                    |_, _| {
                        count += 1;
                        Ok(())
                    },
                );
                assert!(errors.is_empty());
                assert_eq!(count, 5);
                assert!(!slots.accepts(failed, (66 << 16) | 2));
                assert!(!slots.accepts(failed, (65 << 16) | 4));
                assert!(slots.accepts(failed, (65 << 16) | 2));
                assert!(!slots.accepts(HK_SMART_CONVERT_SELECTION_ID, (65 << 16) | 2));
            }
        }
    }
}
