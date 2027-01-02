use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        MAPVK_VSC_TO_VK_EX, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, MapVirtualKeyW, VK_CONTROL,
        VK_LCONTROL, VK_LMENU, VK_MENU, VK_RCONTROL, VK_RMENU, VK_SHIFT,
    },
    WindowsAndMessaging::{
        KBDLLHOOKSTRUCT, LLKHF_EXTENDED, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    },
};

use crate::config;

pub fn is_keydown_msg(msg: u32) -> bool {
    msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN
}

pub fn is_keyup_msg(msg: u32) -> bool {
    msg == WM_KEYUP || msg == WM_SYSKEYUP
}

pub fn normalize_vk(kb: &KBDLLHOOKSTRUCT) -> u32 {
    let vk = kb.vkCode;
    let extended = kb.flags.contains(LLKHF_EXTENDED);

    match vk {
        x if x == u32::from(VK_SHIFT.0) => {
            let mapped = unsafe { MapVirtualKeyW(kb.scanCode, MAPVK_VSC_TO_VK_EX) };
            if mapped != 0 { mapped } else { vk }
        }
        x if x == u32::from(VK_CONTROL.0) => {
            if extended {
                u32::from(VK_RCONTROL.0)
            } else {
                u32::from(VK_LCONTROL.0)
            }
        }
        x if x == u32::from(VK_MENU.0) => {
            if extended {
                u32::from(VK_RMENU.0)
            } else {
                u32::from(VK_LMENU.0)
            }
        }
        _ => vk,
    }
}

pub fn mod_bit_for_vk(vk: u32) -> Option<u32> {
    mod_vk_bit_for_vk(vk).map(modifier_flags_for_sides)
}

pub(super) fn modifier_flags_for_sides(sides: u32) -> u32 {
    [
        (config::MODVK_LCTRL | config::MODVK_RCTRL, MOD_CONTROL),
        (config::MODVK_LSHIFT | config::MODVK_RSHIFT, MOD_SHIFT),
        (config::MODVK_LALT | config::MODVK_RALT, MOD_ALT),
        (config::MODVK_LWIN | config::MODVK_RWIN, MOD_WIN),
    ]
    .into_iter()
    .filter(|(mask, _)| sides & mask != 0)
    .fold(0, |flags, (_, modifier)| flags | modifier.0)
}

pub fn mod_vk_bit_for_vk(vk: u32) -> Option<u32> {
    match vk {
        0xA2 => Some(config::MODVK_LCTRL),
        0xA3 => Some(config::MODVK_RCTRL),
        0xA0 => Some(config::MODVK_LSHIFT),
        0xA1 => Some(config::MODVK_RSHIFT),
        0xA4 => Some(config::MODVK_LALT),
        0xA5 => Some(config::MODVK_RALT),
        0x5B => Some(config::MODVK_LWIN),
        0x5C => Some(config::MODVK_RWIN),
        _ => None,
    }
}
