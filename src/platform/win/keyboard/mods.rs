use std::sync::atomic::{AtomicU32, Ordering};

use crate::{
    config::{self, MODVK_LCTRL, MODVK_RALT},
    platform::win::keyboard::vk::{mod_vk_bit_for_vk, modifier_flags_for_sides},
};

static MODVKS_DOWN: AtomicU32 = AtomicU32::new(0);

pub(crate) fn update_mods_down_press(vk: u32) {
    if let Some(bit) = mod_vk_bit_for_vk(vk) {
        MODVKS_DOWN.fetch_or(bit, Ordering::Relaxed);
    }
}

pub(crate) fn update_mods_down_release(vk: u32) {
    if let Some(bit) = mod_vk_bit_for_vk(vk) {
        MODVKS_DOWN.fetch_and(!bit, Ordering::Relaxed);
    }
}

pub(crate) fn chord_from_vk(vk: u32) -> config::HotkeyChord {
    let mut mods_vks = MODVKS_DOWN.load(Ordering::Relaxed);
    let mods = modifier_flags_for_sides(mods_vks);

    // AltGr arrives as RAlt + LCtrl. Keep Ctrl+Alt in the aggregate mask
    // but omit the synthetic left Ctrl from side-specific matching.
    if (mods_vks & MODVK_RALT) != 0 {
        mods_vks &= !MODVK_LCTRL;
    }

    config::HotkeyChord {
        mods,
        mods_vks,
        vk: Some(vk),
    }
}

pub(crate) fn mods_now() -> u32 {
    modifier_flags_for_sides(MODVKS_DOWN.load(Ordering::Relaxed))
}

pub(crate) fn reset_mods_state() {
    MODVKS_DOWN.store(0, Ordering::Relaxed);
}
