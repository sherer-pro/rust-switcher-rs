use std::{sync::OnceLock, time::Duration};

use windows::Win32::{
    Foundation::{GetLastError, HWND, SetLastError, WIN32_ERROR},
    System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    },
    UI::{
        Accessibility::{CUIAutomation, IUIAutomation, IUIAutomationElement},
        WindowsAndMessaging::{ES_PASSWORD, GWL_STYLE, GetClassNameW, GetWindowLongPtrW},
    },
};

use crate::{
    app::RuntimeCommand, domain::text::selection_probe::FocusTarget, input::hotkeys::HotkeyAction,
    utils::bounded_worker::BoundedWorker,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SecureInputStatus {
    Secure,
    NotSecure,
    Unknown,
}

impl SecureInputStatus {
    pub(crate) const fn blocks_text(self) -> bool {
        !matches!(self, Self::NotSecure)
    }
}

struct CoUninitGuard(bool);

impl Drop for CoUninitGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn classify_secure_input(
    uia_is_password: Option<bool>,
    win32_is_password: Option<bool>,
) -> SecureInputStatus {
    if uia_is_password == Some(true) || win32_is_password == Some(true) {
        SecureInputStatus::Secure
    } else if uia_is_password == Some(false) || win32_is_password == Some(false) {
        SecureInputStatus::NotSecure
    } else {
        SecureInputStatus::Unknown
    }
}

// All COM interfaces stay on the MTA thread and drop before its apartment.
// Remember identity for same-HWND field changes, never the previous permission.
struct PasswordProbe {
    previous: Option<(FocusTarget, IUIAutomationElement)>,
    client: Option<IUIAutomation>,
    apartment: CoUninitGuard,
}

impl PasswordProbe {
    fn check(&mut self, target: FocusTarget) -> Option<(bool, bool)> {
        if !self.apartment.0 || !target.is_current() {
            return None;
        }
        if self.client.is_none() {
            self.client =
                unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok();
        }
        let client = self.client.as_ref()?;
        let element = unsafe { client.GetFocusedElement() }.ok()?;
        let password = unsafe { element.CurrentIsPassword() }.ok()?.as_bool();
        let changed = self.previous.as_ref().is_some_and(|(old, previous)| {
            *old == target
                && !unsafe { client.CompareElements(previous, &element) }
                    .is_ok_and(|same| same.as_bool())
        });
        self.previous = (!password).then_some((target, element));
        Some((password, changed))
    }
}

type PasswordWorker = BoundedWorker<FocusTarget, Option<(bool, bool)>>;

pub(crate) fn password_worker() -> Option<&'static PasswordWorker> {
    static WORKER: OnceLock<Option<PasswordWorker>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            BoundedWorker::start("password-probe", || {
                let apartment =
                    CoUninitGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
                let client = if apartment.0 {
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()
                } else {
                    None
                };
                let mut probe = PasswordProbe {
                    previous: None,
                    client,
                    apartment,
                };
                move |target| probe.check(target)
            })
            .ok()
        })
        .as_ref()
}

fn is_supported_edit_control(hwnd: HWND) -> bool {
    let mut class_name = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut class_name) };
    if len <= 0 {
        return false;
    }

    let class = String::from_utf16_lossy(&class_name[..len as usize]);
    class == "Edit" || class.starts_with("RichEdit") || class.starts_with("RICHEDIT")
}

pub(crate) fn win32_password_state(hwnd: HWND) -> Option<bool> {
    if !is_supported_edit_control(hwnd) {
        return None;
    }

    unsafe { SetLastError(WIN32_ERROR::default()) };
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    if style == 0 && unsafe { GetLastError() } != WIN32_ERROR::default() {
        return None;
    }
    Some((style & ES_PASSWORD as isize) != 0)
}

pub(crate) fn detect_current() -> SecureInputStatus {
    let Some(target) = FocusTarget::capture() else {
        return SecureInputStatus::Unknown;
    };
    let native = win32_password_state(target.focus_hwnd());
    // The in-process playground cannot service UIA while waiting on its own UI thread.
    let uia = if native == Some(true) || target.is_own_native_edit() {
        None
    } else {
        password_worker()
            .and_then(|worker| worker.request(target, Duration::from_millis(25)))
            .flatten()
    };
    if !target.is_current() {
        return SecureInputStatus::Unknown;
    }
    if uia.is_some_and(|(_, changed)| changed) {
        crate::input::ring_buffer::clear_secure_input_data();
    }
    classify_secure_input(uia.map(|(password, _)| password), native)
}

pub(crate) fn protect_current_context() -> SecureInputStatus {
    let status = detect_current();
    if status.blocks_text() {
        crate::input::ring_buffer::clear_secure_input_data();
    }
    status
}

pub(crate) const fn should_record_input(status: SecureInputStatus) -> bool {
    !status.blocks_text()
}

pub(crate) const fn blocks_command(status: SecureInputStatus, command: RuntimeCommand) -> bool {
    status.blocks_text()
        && matches!(
            command,
            RuntimeCommand::AutoconvertLastWord
                | RuntimeCommand::Hotkey(HotkeyAction::ConvertLastWord)
                | RuntimeCommand::Hotkey(HotkeyAction::ConvertLastSequence)
                | RuntimeCommand::Hotkey(HotkeyAction::ConvertSelection)
                | RuntimeCommand::Hotkey(HotkeyAction::SmartConvertLastWord)
                | RuntimeCommand::Hotkey(HotkeyAction::SmartConvertLastSequence)
                | RuntimeCommand::Hotkey(HotkeyAction::SmartConvertSelection)
        )
}

pub(crate) const fn command_kind(command: RuntimeCommand) -> &'static str {
    match command {
        RuntimeCommand::AutoconvertLastWord => "autoconvert_last_word",
        RuntimeCommand::Hotkey(HotkeyAction::ConvertLastWord) => "convert_last_word",
        RuntimeCommand::Hotkey(HotkeyAction::ConvertLastSequence) => "convert_last_sequence",
        RuntimeCommand::Hotkey(HotkeyAction::PauseToggle) => "autoconvert_toggle",
        RuntimeCommand::Hotkey(HotkeyAction::ConvertSelection) => "convert_selection",
        RuntimeCommand::Hotkey(HotkeyAction::SwitchLayout) => "switch_layout",
        RuntimeCommand::Hotkey(HotkeyAction::SmartConvertLastWord) => "smart_convert_last_word",
        RuntimeCommand::Hotkey(HotkeyAction::SmartConvertLastSequence) => {
            "smart_convert_last_sequence"
        }
        RuntimeCommand::Hotkey(HotkeyAction::SmartConvertSelection) => "smart_convert_selection",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_password_style_is_detected_without_reading_control_text() -> windows::core::Result<()> {
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
            },
            core::{PCWSTR, w},
        };

        for password in [false, true] {
            // Hidden, isolated controls: no foreground changes or synthetic typing.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("Edit"),
                    PCWSTR::null(),
                    WINDOW_STYLE(if password { ES_PASSWORD.cast_unsigned() } else { 0 }),
                    0, 0, 100, 24,
                    None, None, None, None,
                )
            }?;
            let observed = win32_password_state(hwnd);
            unsafe { DestroyWindow(hwnd) }?;
            assert_eq!(observed, Some(password));
        }
        Ok(())
    }

    #[test]
    fn detection_prefers_any_positive_secure_signal() {
        assert_eq!(
            classify_secure_input(Some(false), Some(true)),
            SecureInputStatus::Secure
        );
        assert_eq!(
            classify_secure_input(Some(true), Some(false)),
            SecureInputStatus::Secure
        );
        assert_eq!(
            classify_secure_input(None, None),
            SecureInputStatus::Unknown
        );
    }

    #[test]
    fn journaling_requires_a_known_safe_field() {
        assert!(!should_record_input(SecureInputStatus::Secure));
        assert!(should_record_input(SecureInputStatus::NotSecure));
        assert!(!should_record_input(SecureInputStatus::Unknown));
    }

    #[test]
    fn secure_input_blocks_all_text_conversion_commands() {
        let secure = SecureInputStatus::Secure;
        for command in [
            RuntimeCommand::AutoconvertLastWord,
            RuntimeCommand::Hotkey(HotkeyAction::ConvertLastWord),
            RuntimeCommand::Hotkey(HotkeyAction::ConvertLastSequence),
            RuntimeCommand::Hotkey(HotkeyAction::ConvertSelection),
            RuntimeCommand::Hotkey(HotkeyAction::SmartConvertLastWord),
            RuntimeCommand::Hotkey(HotkeyAction::SmartConvertLastSequence),
            RuntimeCommand::Hotkey(HotkeyAction::SmartConvertSelection),
        ] {
            assert!(blocks_command(secure, command), "{command:?}");
        }

        assert!(!blocks_command(
            secure,
            RuntimeCommand::Hotkey(HotkeyAction::PauseToggle)
        ));
        assert!(!blocks_command(
            secure,
            RuntimeCommand::Hotkey(HotkeyAction::SwitchLayout)
        ));
    }

    #[test]
    fn unknown_fields_only_allow_non_text_commands() {
        assert!(blocks_command(
            SecureInputStatus::Unknown,
            RuntimeCommand::AutoconvertLastWord
        ));
        assert!(!blocks_command(
            SecureInputStatus::Unknown,
            RuntimeCommand::Hotkey(HotkeyAction::SwitchLayout)
        ));
        let status = SecureInputStatus::NotSecure;
        assert!(!blocks_command(status, RuntimeCommand::AutoconvertLastWord));
        assert!(!blocks_command(
            status,
            RuntimeCommand::Hotkey(HotkeyAction::ConvertLastWord)
        ));
    }
}
