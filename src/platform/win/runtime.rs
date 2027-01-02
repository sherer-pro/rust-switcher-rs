//! A single wake-up owns the FIFO. Never hold an AppState borrow over a
//! selection provider, modifier release, or input injection.
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::Result,
};

use super::{
    WM_APP_RUN_RUNTIME_COMMAND, handle_pause_toggle, intent,
    secure_input::{self, SecureInputStatus},
    state::{with_state_mut, with_state_mut_do},
};
use crate::{
    app::{AppState, HotkeySequenceValues, QueuedCommand, RuntimeCommand, TriggerStamp},
    config::same_binding,
    conversion,
    domain::text::{FocusTarget, convert, last_word::autoconvert_last_word},
    input::{hotkeys::HotkeyAction, ring_buffer},
    platform::ui::error_notifier,
};

impl TriggerStamp {
    pub(crate) fn capture() -> Self {
        // A gesture issued after idle expiry must get the new generation,
        // even when the periodic window timer has not run yet.
        ring_buffer::expire_idle_input();
        Self::observe()
    }

    fn observe() -> Self {
        Self {
            target: FocusTarget::capture(),
            generation: ring_buffer::physical_edit_generation(),
            issued: Some(std::time::Instant::now()),
        }
    }

    fn same_live_target(self, now: Self) -> bool {
        self.target.is_some()
            && self.target == now.target
            && self
                .issued
                .zip(now.issued)
                .is_some_and(|(issued, current)| {
                    current.saturating_duration_since(issued) < intent::COMMAND_LIFETIME
                })
    }

    fn matches(self, now: Self) -> bool {
        self.same_live_target(now) && self.generation == now.generation
    }

    pub(super) fn is_current(self) -> bool {
        self.matches(Self::observe())
    }
}

pub(super) fn selection_first(keys: &HotkeySequenceValues, smart: bool) -> bool {
    if smart {
        same_binding(keys.smart_last_word, keys.smart_selection)
    } else {
        same_binding(keys.last_word, keys.selection)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Cancel,
    Toggle,
    LayoutOnly,
    Text,
}

fn route(
    command: RuntimeCommand,
    status: SecureInputStatus,
    stamp: TriggerStamp,
    now: TriggerStamp,
) -> Route {
    if secure_input::blocks_command(status, command) {
        return Route::Cancel;
    }
    match command {
        RuntimeCommand::Hotkey(HotkeyAction::PauseToggle) => Route::Toggle,
        // Clearing secure input advances the generation. The layout-only path
        // still needs the original target and must never inspect its text.
        RuntimeCommand::Hotkey(HotkeyAction::SwitchLayout)
            if status.blocks_text() && stamp.same_live_target(now) =>
        {
            Route::LayoutOnly
        }
        _ if stamp.matches(now) => Route::Text,
        _ => Route::Cancel,
    }
}

fn dispatch_layout(
    route: Route,
    keys: &HotkeySequenceValues,
    selection: impl FnOnce() -> bool,
    word: impl FnOnce() -> bool,
    switch: impl FnOnce(),
) {
    if route == Route::Text {
        if same_binding(keys.switch_layout, keys.selection) && selection() {
            return;
        }
        if same_binding(keys.switch_layout, keys.last_word) && word() {
            return;
        }
    }
    if matches!(route, Route::Text | Route::LayoutOnly) {
        switch();
    }
}

pub(super) fn execute(queued: QueuedCommand, keys: &HotkeySequenceValues) {
    let QueuedCommand { command, stamp } = queued;
    let status = secure_input::protect_current_context();
    let now = TriggerStamp::observe();
    let route = route(command, status, stamp, now);
    match route {
        Route::Cancel => {
            intent::note(if status.blocks_text() {
                "Protected or unknown field"
            } else {
                "Context changed"
            });
            tracing::trace!(
                command = secure_input::command_kind(command),
                secure = status.blocks_text(),
                "cancelled conversion"
            );
            return;
        }
        Route::Toggle => return,
        Route::LayoutOnly => intent::allow_layout_after_clear(now.generation),
        Route::Text => {}
    }
    let current = intent::is_current;
    match command {
        RuntimeCommand::AutoconvertLastWord => {
            if current() && !ring_buffer::last_token_autoconverted() {
                autoconvert_last_word(current);
            }
        }
        RuntimeCommand::Hotkey(action) => match action {
            HotkeyAction::PauseToggle => {}
            HotkeyAction::ConvertLastWord => {
                if !selection_first(keys, false) || !convert::convert_selection_if_any(current) {
                    conversion::convert_last_word(current);
                }
            }
            HotkeyAction::ConvertLastSequence => conversion::convert_last_sequence(current),
            HotkeyAction::ConvertSelection => conversion::convert_selection(current),
            HotkeyAction::SmartConvertLastWord => {
                if !selection_first(keys, true) || !convert::smart_convert_selection_if_any(current)
                {
                    conversion::smart_convert_last_word(current);
                }
            }
            HotkeyAction::SmartConvertLastSequence => {
                conversion::smart_convert_last_sequence(current)
            }
            HotkeyAction::SmartConvertSelection => conversion::smart_convert_selection(current),
            HotkeyAction::SwitchLayout => dispatch_layout(
                route,
                keys,
                || convert::convert_selection_if_any(current),
                || conversion::convert_last_word_if_any(current),
                || {
                    if let Some(target) = stamp.target
                        && current()
                        && let Err(error) = convert::switch_layout_for(target)
                    {
                        tracing::warn!(?error, "layout request failed");
                    }
                },
            ),
        },
    }
}

fn schedule(state: &mut AppState, post: impl FnOnce() -> Result<()>) -> Result<()> {
    if state.runtime_command_running
        || state.runtime_command_posted
        || state.pending_runtime_commands.is_empty()
    {
        return Ok(());
    }
    if let Err(e) = post() {
        // A later keystroke must not replay commands which have no wake-up.
        state.pending_runtime_commands.clear();
        return Err(e);
    }
    state.runtime_command_posted = true;
    Ok(())
}

pub(super) fn wake(hwnd: HWND, state: &mut AppState) {
    let result = schedule(state, || unsafe {
        PostMessageW(Some(hwnd), WM_APP_RUN_RUNTIME_COMMAND, WPARAM(0), LPARAM(0))
    });
    if let Err(error) = result {
        tracing::warn!(?error, "command wake-up failed");
        error_notifier::push(
            hwnd,
            state,
            error_notifier::T_UI,
            "Could not schedule input. Pending commands cancelled.",
            &error,
        );
    }
}

pub(super) fn enqueue(
    hwnd: HWND,
    state: &mut AppState,
    command: RuntimeCommand,
    stamp: TriggerStamp,
) {
    if !try_enqueue(state, QueuedCommand { command, stamp }) {
        crate::platform::ui::notify::push_error(
            hwnd,
            "Rust Switcher",
            "Conversion is busy. The command was cancelled.",
        );
        return;
    }
    wake(hwnd, state);
}

fn try_enqueue(state: &mut AppState, queued: QueuedCommand) -> bool {
    if state.pending_runtime_commands.len() >= intent::QUEUE_LIMIT {
        return false;
    }
    state.pending_runtime_commands.push_back(queued);
    true
}

fn begin(state: &mut AppState) -> Option<(QueuedCommand, HotkeySequenceValues)> {
    state.runtime_command_posted = false;
    if state.runtime_command_running {
        return None;
    }
    let queued = state.pending_runtime_commands.pop_front()?;
    state.runtime_command_running = true;
    Some((queued, state.active_hotkey_sequences.clone()))
}

pub(super) fn process_next(hwnd: HWND) {
    match with_state_mut(hwnd, begin) {
        Some(Some((queued, keys))) => match queued.command {
            RuntimeCommand::Hotkey(HotkeyAction::PauseToggle) => {
                with_state_mut_do(hwnd, |s| handle_pause_toggle(hwnd, s));
            }
            RuntimeCommand::AutoconvertLastWord
                if !super::state::with_state(hwnd, |s| {
                    s.autoconvert_feature_enabled && s.autoconvert_enabled
                })
                .unwrap_or(false) => {}
            _ => intent::dispatch(intent::Job::new(queued, keys)),
        },
        Some(None) => return,
        None => return super::state::defer_wake(hwnd),
    }
    with_state_mut_do(hwnd, |s| {
        s.runtime_command_running = false;
        wake(hwnd, s);
    });
}

#[cfg(test)]
mod tests {
    use SecureInputStatus::{NotSecure, Secure, Unknown};

    use super::*;
    const WORD: RuntimeCommand = RuntimeCommand::Hotkey(HotkeyAction::ConvertLastWord);
    const SEQUENCE: RuntimeCommand = RuntimeCommand::Hotkey(HotkeyAction::ConvertLastSequence);
    const LAYOUT: RuntimeCommand = RuntimeCommand::Hotkey(HotkeyAction::SwitchLayout);

    fn stamp(field: usize, generation: u64) -> TriggerStamp {
        TriggerStamp {
            target: Some(FocusTarget::fixture(field)),
            generation,
            issued: Some(std::time::Instant::now()),
        }
    }

    #[test]
    fn queued_text_stays_with_its_original_field_and_physical_edit() {
        let a = stamp(10, 4);
        for action in [WORD, SEQUENCE, RuntimeCommand::AutoconvertLastWord, LAYOUT] {
            assert_eq!(route(action, NotSecure, a, a), Route::Text);
            for changed in [stamp(11, 4), stamp(10, 5), TriggerStamp::default()] {
                assert_eq!(route(action, NotSecure, a, changed), Route::Cancel);
            }
        }
        assert!(!TriggerStamp::default().matches(TriggerStamp::default()));
    }

    #[test]
    fn shared_layout_matrix_respects_security_and_stops_after_a_blocked_probe() {
        use std::cell::RefCell;

        use crate::config::Config;
        let binding = Config::default().hotkey_switch_layout_sequence;
        let a = stamp(10, 4);
        for status in [Secure, NotSecure, Unknown] {
            for selection in [false, true] {
                for word in [false, true] {
                    let keys = HotkeySequenceValues {
                        switch_layout: binding,
                        selection: binding.filter(|_| selection),
                        last_word: binding.filter(|_| word),
                        ..Default::default()
                    };
                    for blocked in [false, true] {
                        let trace = RefCell::new(Vec::new());
                        dispatch_layout(
                            route(LAYOUT, status, a, a),
                            &keys,
                            || {
                                trace.borrow_mut().push("selection");
                                blocked
                            },
                            || {
                                trace.borrow_mut().push("word");
                                false
                            },
                            || trace.borrow_mut().push("layout"),
                        );
                        let mut expected = Vec::new();
                        if !status.blocks_text() && selection {
                            expected.push("selection");
                        }
                        if status.blocks_text() || !selection || !blocked {
                            if !status.blocks_text() && word {
                                expected.push("word");
                            }
                            expected.push("layout");
                        }
                        assert_eq!(trace.into_inner(), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn secure_layout_never_enters_shared_text_handler_even_after_journal_clear() {
        let a = stamp(10, 4);
        let expired = TriggerStamp {
            issued: a.issued.map(|t| t + intent::COMMAND_LIFETIME),
            ..a
        };
        assert_eq!(route(WORD, NotSecure, a, expired), Route::Cancel);
        for status in [Secure, Unknown] {
            assert_eq!(route(LAYOUT, status, a, stamp(10, 5)), Route::LayoutOnly);
            assert_eq!(route(LAYOUT, status, a, stamp(11, 5)), Route::Cancel);
            assert_eq!(route(LAYOUT, status, a, expired), Route::Cancel);
            assert_eq!(route(WORD, status, a, a), Route::Cancel);
            assert_eq!(
                route(
                    RuntimeCommand::Hotkey(HotkeyAction::PauseToggle),
                    status,
                    a,
                    a
                ),
                Route::Toggle
            );
        }
    }

    #[test]
    fn full_queue_rejects_new_commands_without_evicting_older_ones() {
        let mut state = AppState::default();
        for _ in 0..intent::QUEUE_LIMIT {
            assert!(try_enqueue(
                &mut state,
                QueuedCommand {
                    command: WORD,
                    stamp: stamp(1, 2)
                }
            ));
        }
        assert!(!try_enqueue(
            &mut state,
            QueuedCommand {
                command: LAYOUT,
                stamp: stamp(1, 2)
            }
        ));
        assert_eq!(state.pending_runtime_commands.len(), intent::QUEUE_LIMIT);
        assert!(
            state
                .pending_runtime_commands
                .iter()
                .all(|q| q.command == WORD)
        );
    }

    fn push(s: &mut AppState, command: RuntimeCommand) {
        s.pending_runtime_commands.push_back(QueuedCommand {
            command,
            stamp: stamp(1, 2),
        });
    }
    fn fail() -> Result<()> {
        Err(windows::Win32::Foundation::E_FAIL.into())
    }

    #[test]
    fn initial_and_continuation_wake_failures_cancel_only_pending_items() {
        let mut s = AppState::default();
        push(&mut s, WORD);
        assert!(schedule(&mut s, fail).is_err());
        assert!(!s.runtime_command_posted && s.pending_runtime_commands.is_empty());
        push(&mut s, WORD);
        schedule(&mut s, || Ok(())).unwrap();
        push(&mut s, SEQUENCE);
        schedule(&mut s, || panic!("duplicate wake")).unwrap();
        assert_eq!(begin(&mut s).unwrap().0.command, WORD);
        schedule(&mut s, || panic!("already running")).unwrap();
        s.runtime_command_running = false;
        assert!(schedule(&mut s, fail).is_err());
        assert!(!s.runtime_command_posted && s.pending_runtime_commands.is_empty());
        push(&mut s, LAYOUT);
        schedule(&mut s, || Ok(())).unwrap();
        assert_eq!(begin(&mut s).unwrap().0.command, LAYOUT);
        assert!(s.pending_runtime_commands.is_empty());
    }

    #[test]
    fn fifo_accepts_reentrant_commands_and_preserves_generation() {
        let mut s = AppState::default();
        push(&mut s, WORD);
        schedule(&mut s, || Ok(())).unwrap();
        let first = begin(&mut s).unwrap().0;
        push(&mut s, SEQUENCE);
        schedule(&mut s, || panic!("busy")).unwrap();
        assert!(begin(&mut s).is_none());
        s.runtime_command_running = false;
        schedule(&mut s, || Ok(())).unwrap();
        let second = begin(&mut s).unwrap().0;
        assert_eq!((first.command, second.command), (WORD, SEQUENCE));
        assert!(first.stamp.matches(second.stamp));
    }
}
