use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{KillTimer, SetTimer},
};

use crate::{
    app::{DeferredSequenceHotkey, HotkeySlot, TriggerStamp},
    config,
    input::hotkeys::{
        HK_CONVERT_LAST_SEQUENCE_ID, HK_CONVERT_LAST_WORD_ID, HK_CONVERT_SELECTION_ID,
        HK_PAUSE_TOGGLE_ID, HK_SMART_CONVERT_LAST_SEQUENCE_ID, HK_SMART_CONVERT_LAST_WORD_ID,
        HK_SMART_CONVERT_SELECTION_ID, HK_SWITCH_LAYOUT_ID,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SequenceMatch {
    NoMatch,
    Consumed,
    Pending(HotkeySlot, u32),
    Triggered(HotkeySlot),
}

pub(crate) const DEFERRED_SEQUENCE_TIMER_ID: usize = 0x5301;
pub(crate) const DEFERRED_SEQUENCE_DISAMBIGUATION_MS: u32 = 325;

const SLOT_ORDER: [HotkeySlot; 8] = [
    HotkeySlot::SwitchLayout,
    HotkeySlot::SmartLastWord,
    HotkeySlot::SmartLastSequence,
    HotkeySlot::SmartSelection,
    HotkeySlot::LastWord,
    HotkeySlot::LastSequence,
    HotkeySlot::Selection,
    HotkeySlot::Pause,
];

pub(crate) use crate::config::chord_matches;

pub(crate) fn progress_for_slot_mut(
    state: &mut crate::app::AppState,
    slot: crate::app::HotkeySlot,
) -> &mut crate::app::SequenceProgress {
    match slot {
        HotkeySlot::LastWord => &mut state.hotkey_sequence_progress.last_word,
        HotkeySlot::LastSequence => &mut state.hotkey_sequence_progress.last_sequence,
        HotkeySlot::Pause => &mut state.hotkey_sequence_progress.pause,
        HotkeySlot::Selection => &mut state.hotkey_sequence_progress.selection,
        HotkeySlot::SwitchLayout => &mut state.hotkey_sequence_progress.switch_layout,
        HotkeySlot::SmartLastWord => &mut state.hotkey_sequence_progress.smart_last_word,
        HotkeySlot::SmartLastSequence => &mut state.hotkey_sequence_progress.smart_last_sequence,
        HotkeySlot::SmartSelection => &mut state.hotkey_sequence_progress.smart_selection,
    }
}

fn progress_for_slot(
    state: &crate::app::AppState,
    slot: crate::app::HotkeySlot,
) -> &crate::app::SequenceProgress {
    match slot {
        HotkeySlot::LastWord => &state.hotkey_sequence_progress.last_word,
        HotkeySlot::LastSequence => &state.hotkey_sequence_progress.last_sequence,
        HotkeySlot::Pause => &state.hotkey_sequence_progress.pause,
        HotkeySlot::Selection => &state.hotkey_sequence_progress.selection,
        HotkeySlot::SwitchLayout => &state.hotkey_sequence_progress.switch_layout,
        HotkeySlot::SmartLastWord => &state.hotkey_sequence_progress.smart_last_word,
        HotkeySlot::SmartLastSequence => &state.hotkey_sequence_progress.smart_last_sequence,
        HotkeySlot::SmartSelection => &state.hotkey_sequence_progress.smart_selection,
    }
}

pub(crate) fn hotkey_id_for_slot(slot: crate::app::HotkeySlot) -> i32 {
    match slot {
        HotkeySlot::LastWord => HK_CONVERT_LAST_WORD_ID,
        HotkeySlot::LastSequence => HK_CONVERT_LAST_SEQUENCE_ID,
        HotkeySlot::Pause => HK_PAUSE_TOGGLE_ID,
        HotkeySlot::Selection => HK_CONVERT_SELECTION_ID,
        HotkeySlot::SwitchLayout => HK_SWITCH_LAYOUT_ID,
        HotkeySlot::SmartLastWord => HK_SMART_CONVERT_LAST_WORD_ID,
        HotkeySlot::SmartLastSequence => HK_SMART_CONVERT_LAST_SEQUENCE_ID,
        HotkeySlot::SmartSelection => HK_SMART_CONVERT_SELECTION_ID,
    }
}

pub(crate) fn effective_gap_ms(_slot: crate::app::HotkeySlot, seq: config::HotkeySequence) -> u64 {
    u64::from(seq.max_gap_ms)
}

fn deferred_sequence_delay_ms(seq: config::HotkeySequence) -> u32 {
    if sequence_chord_count(seq) == 1 {
        DEFERRED_SEQUENCE_DISAMBIGUATION_MS
    } else {
        seq.max_gap_ms.min(DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
    }
}

fn sequence_chord_count(seq: config::HotkeySequence) -> usize {
    sequence_chords(seq).iter().flatten().count()
}

fn sequence_chords(seq: config::HotkeySequence) -> [Option<config::HotkeyChord>; 3] {
    [Some(seq.first), seq.second, seq.third]
}

fn sequence_has_prefix(longer: config::HotkeySequence, prefix: config::HotkeySequence) -> bool {
    let longer_chords = sequence_chords(longer);
    let prefix_chords = sequence_chords(prefix);
    let prefix_len = sequence_chord_count(prefix);

    if sequence_chord_count(longer) <= prefix_len {
        return false;
    }

    longer_chords
        .iter()
        .zip(prefix_chords.iter())
        .take(prefix_len)
        .all(|(longer, prefix)| match (longer, prefix) {
            (Some(longer), Some(prefix)) => config::chords_overlap(*longer, *prefix),
            _ => false,
        })
}

// Compare completed gestures only. Equal ranks retain SLOT_ORDER, including
// the shared actions that need selection/layout fallback.
fn match_rank(seq: config::HotkeySequence) -> (usize, usize, std::cmp::Reverse<u32>) {
    let len = sequence_chord_count(seq);
    let specific = sequence_chords(seq)
        .into_iter()
        .flatten()
        .filter(|chord| chord.mods_vks != 0)
        .count();
    let gap = if len > 1 { seq.max_gap_ms } else { 0 };
    (len, specific, std::cmp::Reverse(gap))
}

fn clear_all_sequence_progress(state: &mut crate::app::AppState) {
    state.hotkey_sequence_progress = crate::app::HotkeySequenceProgress::default();
}

pub(super) fn take_deferred_sequence(
    state: &mut crate::app::AppState,
) -> Option<DeferredSequenceHotkey> {
    let deferred = state.deferred_sequence_hotkey.take()?;
    clear_all_sequence_progress(state);
    Some(deferred)
}

pub(in crate::platform::win) fn clear_deferred_sequence(
    hwnd: HWND,
    state: &mut crate::app::AppState,
) {
    state.deferred_sequence_hotkey = None;
    clear_all_sequence_progress(state);
    unsafe {
        let _ = KillTimer(Some(hwnd), DEFERRED_SEQUENCE_TIMER_ID);
    }
}

fn chord_can_continue_deferred_sequence(
    state: &crate::app::AppState,
    deferred_slot: HotkeySlot,
    chord: config::HotkeyChord,
    now_ms: u64,
) -> bool {
    let Some(deferred_seq) = state.active_hotkey_sequences.get(deferred_slot) else {
        return false;
    };
    let deferred_len = sequence_chord_count(deferred_seq);

    SLOT_ORDER.iter().copied().any(|slot| {
        let Some(seq) = state.active_hotkey_sequences.get(slot) else {
            return false;
        };
        if !sequence_has_prefix(seq, deferred_seq) {
            return false;
        }

        let progress = progress_for_slot(state, slot);
        if usize::from(progress.matched_chords) < deferred_len {
            return false;
        }
        let elapsed = now_ms.saturating_sub(progress.first_tick_ms);
        if elapsed >= effective_gap_ms(slot, seq)
            || elapsed >= u64::from(deferred_sequence_delay_ms(deferred_seq))
        {
            return false;
        }

        sequence_chords(seq)
            .get(usize::from(progress.matched_chords))
            .copied()
            .flatten()
            .is_some_and(|next| chord_matches(next, chord))
    })
}

fn continues_gesture(
    state: &crate::app::AppState,
    chord: config::HotkeyChord,
    now_ms: u64,
) -> bool {
    SLOT_ORDER.into_iter().any(|slot| {
        let Some(seq) = state.active_hotkey_sequences.get(slot) else {
            return false;
        };
        let progress = progress_for_slot(state, slot);
        progress.matched_chords > 0
            && now_ms.saturating_sub(progress.first_tick_ms) < effective_gap_ms(slot, seq)
            && sequence_chords(seq)
                .get(usize::from(progress.matched_chords))
                .copied()
                .flatten()
                .is_some_and(|next| chord_matches(next, chord))
    })
}

pub(crate) fn take_deferred_sequence_disambiguated_by_chord(
    state: &mut crate::app::AppState,
    chord: config::HotkeyChord,
    now_ms: u64,
) -> Option<HotkeySlot> {
    let deferred = state.deferred_sequence_hotkey?;
    let starts_gesture = SLOT_ORDER.into_iter().any(|slot| {
        state
            .active_hotkey_sequences
            .get(slot)
            .is_some_and(|seq| chord_matches(seq.first, chord))
    });
    if !starts_gesture && !continues_gesture(state, chord, now_ms) {
        return None;
    }
    if now_ms < deferred.deadline_ms
        && chord_can_continue_deferred_sequence(state, deferred.slot, chord, now_ms)
    {
        return None;
    }

    take_deferred_sequence(state).map(|pending| pending.slot)
}

fn dispatch(hwnd: HWND, state: &mut crate::app::AppState, slot: HotkeySlot, stamp: TriggerStamp) {
    if let Some(action) = crate::input::hotkeys::action_from_id(hotkey_id_for_slot(slot)) {
        crate::platform::win::runtime::enqueue(
            hwnd,
            state,
            crate::app::RuntimeCommand::Hotkey(action),
            stamp,
        );
    }
}

fn arm_timer(
    state: &mut crate::app::AppState,
    stamp: TriggerStamp,
    start: impl FnOnce() -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    if let Some(pending) = &mut state.deferred_sequence_hotkey {
        pending.stamp = stamp;
    }
    if let Err(error) = start() {
        take_deferred_sequence(state);
        return Err(error);
    }
    Ok(())
}

pub(crate) fn try_match_sequence(
    state: &mut crate::app::AppState,
    slot: crate::app::HotkeySlot,
    chord: config::HotkeyChord,
    now_ms: u64,
) -> SequenceMatch {
    let Some(seq) = state.active_hotkey_sequences.get(slot) else {
        return SequenceMatch::NoMatch;
    };

    let chords = sequence_chords(seq);
    let chord_count = chords.iter().flatten().count();

    if chord_count == 1 {
        if chord_matches(seq.first, chord) {
            return SequenceMatch::Triggered(slot);
        }
        return SequenceMatch::NoMatch;
    }

    let gap_ms = effective_gap_ms(slot, seq);
    let prog = progress_for_slot_mut(state, slot);

    if prog.matched_chords > 0 {
        let elapsed_ms = now_ms.saturating_sub(prog.first_tick_ms);
        if elapsed_ms >= gap_ms {
            *prog = crate::app::SequenceProgress::default();
        }
    }

    if prog.matched_chords > 0 {
        let next_idx = usize::from(prog.matched_chords);
        let Some(next) = chords.get(next_idx).copied().flatten() else {
            *prog = crate::app::SequenceProgress::default();
            return SequenceMatch::NoMatch;
        };

        if chord_matches(next, chord) {
            prog.matched_chords += 1;
            prog.waiting_second = prog.matched_chords < chord_count as u8;

            if usize::from(prog.matched_chords) == chord_count {
                *prog = crate::app::SequenceProgress::default();
                return SequenceMatch::Triggered(slot);
            }

            prog.first_tick_ms = now_ms;
            return SequenceMatch::Consumed;
        }

        if chord_matches(seq.first, chord) {
            prog.matched_chords = 1;
            prog.waiting_second = true;
            prog.first_tick_ms = now_ms;
            return SequenceMatch::Consumed;
        }

        *prog = crate::app::SequenceProgress::default();
        return SequenceMatch::NoMatch;
    }

    if chord_matches(seq.first, chord) {
        prog.matched_chords = 1;
        prog.waiting_second = true;
        prog.first_tick_ms = now_ms;
        return SequenceMatch::Consumed;
    }

    SequenceMatch::NoMatch
}

pub(crate) fn try_match_any_sequence_slot(
    state: &mut crate::app::AppState,
    chord: config::HotkeyChord,
    now_ms: u64,
) -> SequenceMatch {
    let mut consumed = false;
    let mut winner = None;

    for slot in SLOT_ORDER {
        let result = try_match_sequence(state, slot, chord, now_ms);
        match result {
            SequenceMatch::NoMatch => {}
            SequenceMatch::Consumed => consumed = true,
            SequenceMatch::Triggered(slot) => {
                if let Some(seq) = state.active_hotkey_sequences.get(slot)
                    && winner.is_none_or(|(_, best)| match_rank(seq) > match_rank(best))
                {
                    winner = Some((slot, seq));
                }
            }
            SequenceMatch::Pending(_, _) => unreachable!("per-slot matching cannot defer"),
        }
    }

    if let Some((triggered, triggered_seq)) = winner {
        let triggered_len = sequence_chord_count(triggered_seq);
        // A single repeated key can also be the middle of a pending triple.
        // Keep the original deadline instead of firing or restarting the single.
        if triggered_len == 1
            && let Some(pending) = state.deferred_sequence_hotkey
            && let Some(prefix) = state.active_hotkey_sequences.get(pending.slot)
            && SLOT_ORDER.into_iter().any(|slot| {
                progress_for_slot(state, slot).matched_chords == 2
                    && state
                        .active_hotkey_sequences
                        .get(slot)
                        .is_some_and(|seq| sequence_has_prefix(seq, prefix))
            })
        {
            return SequenceMatch::Consumed;
        }
        let has_longer_waiting_prefix = consumed
            && SLOT_ORDER.into_iter().any(|slot| {
                usize::from(progress_for_slot(state, slot).matched_chords) == triggered_len
                    && state
                        .active_hotkey_sequences
                        .get(slot)
                        .is_some_and(|seq| sequence_has_prefix(seq, triggered_seq))
            });

        if has_longer_waiting_prefix {
            let delay_ms = deferred_sequence_delay_ms(triggered_seq);
            state.deferred_sequence_hotkey = Some(DeferredSequenceHotkey {
                slot: triggered,
                stamp: TriggerStamp::default(),
                deadline_ms: now_ms.saturating_add(u64::from(delay_ms)),
            });
            return SequenceMatch::Pending(triggered, delay_ms);
        }

        state.deferred_sequence_hotkey = None;
        clear_all_sequence_progress(state);
        return SequenceMatch::Triggered(triggered);
    }

    if consumed {
        SequenceMatch::Consumed
    } else {
        // An unbound key belongs to the editor. It cancels even a pending
        // non-text action, which would otherwise run when the timer fires.
        take_deferred_sequence(state);
        SequenceMatch::NoMatch
    }
}

// Do not splice a partial gesture in A onto a new gesture in B. Keep the
// original generation across a secure clear in the same field. Only a
// layout-only route can then proceed, never a text action.
fn reset_if_target_changed(state: &mut crate::app::AppState, now: TriggerStamp) -> bool {
    if state
        .hotkey_sequence_progress
        .origin
        .is_some_and(|prior| prior.target != now.target)
    {
        clear_all_sequence_progress(state);
        return state.deferred_sequence_hotkey.take().is_some();
    }
    false
}

fn advance(
    state: &mut crate::app::AppState,
    chord: config::HotkeyChord,
    now_ms: u64,
    capture: impl FnOnce() -> TriggerStamp,
) -> (SequenceMatch, TriggerStamp) {
    let origin = state
        .hotkey_sequence_progress
        .origin
        .filter(|_| continues_gesture(state, chord, now_ms));
    let matched = try_match_any_sequence_slot(state, chord, now_ms);
    if matched == SequenceMatch::NoMatch {
        state.hotkey_sequence_progress.origin = None;
        return (matched, TriggerStamp::default());
    }
    let mut stamp = origin.unwrap_or_else(capture);
    if matches!(
        matched,
        SequenceMatch::Triggered(_) | SequenceMatch::Pending(..)
    ) {
        // The first chord owns the target and generation, but a long gesture
        // must not spend the command lifetime before it is recognized.
        stamp.issued = Some(std::time::Instant::now());
    }
    if matches!(
        matched,
        SequenceMatch::Consumed | SequenceMatch::Pending(..)
    ) {
        state.hotkey_sequence_progress.origin = Some(stamp);
    }
    (matched, stamp)
}

pub(crate) fn try_match_any_sequence(
    hwnd: HWND,
    state: &mut crate::app::AppState,
    chord: config::HotkeyChord,
    now_ms: u64,
) -> windows::core::Result<bool> {
    if state.hotkey_sequence_progress.origin.is_some()
        && reset_if_target_changed(state, TriggerStamp::capture())
    {
        unsafe {
            let _ = KillTimer(Some(hwnd), DEFERRED_SEQUENCE_TIMER_ID);
        }
    }
    let prior = state.deferred_sequence_hotkey;
    if let Some(deferred) = prior
        && let Some(slot) = take_deferred_sequence_disambiguated_by_chord(state, chord, now_ms)
    {
        unsafe {
            let _ = KillTimer(Some(hwnd), DEFERRED_SEQUENCE_TIMER_ID);
        }
        dispatch(hwnd, state, slot, deferred.stamp);
    }

    let timer_pending = state.deferred_sequence_hotkey.is_some();
    let (matched, stamp) = advance(state, chord, now_ms, TriggerStamp::capture);
    match matched {
        SequenceMatch::NoMatch => {
            if timer_pending {
                unsafe {
                    let _ = KillTimer(Some(hwnd), DEFERRED_SEQUENCE_TIMER_ID);
                }
            }
            Ok(false)
        }
        SequenceMatch::Consumed => Ok(true),
        SequenceMatch::Pending(_, delay_ms) => {
            arm_timer(state, stamp, || unsafe {
                let _ = KillTimer(Some(hwnd), DEFERRED_SEQUENCE_TIMER_ID);
                if SetTimer(Some(hwnd), DEFERRED_SEQUENCE_TIMER_ID, delay_ms, None) == 0 {
                    Err(crate::utils::helpers::last_error())
                } else {
                    Ok(())
                }
            })?;
            Ok(true)
        }
        SequenceMatch::Triggered(slot) => {
            clear_deferred_sequence(hwnd, state);
            dispatch(hwnd, state, slot, stamp);
            Ok(true)
        }
    }
}

pub(crate) fn handle_deferred_sequence_timer(hwnd: HWND, state: &mut crate::app::AppState) {
    // A queued WM_TIMER may belong to a prior gesture with the same ID.
    if state
        .deferred_sequence_hotkey
        .is_some_and(|p| super::now_tick_ms() < p.deadline_ms)
    {
        return;
    }
    unsafe {
        let _ = KillTimer(Some(hwnd), DEFERRED_SEQUENCE_TIMER_ID);
    }
    if let Some(deferred) = take_deferred_sequence(state) {
        dispatch(hwnd, state, deferred.slot, deferred.stamp);
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};

    use super::*;
    use crate::{
        app::{AppState, HotkeySequenceValues},
        config::{HotkeyChord, HotkeySequence, MODVK_LALT, MODVK_LSHIFT, MODVK_RCTRL},
    };

    fn modifier_only_chord(mods: u32, mods_vks: u32) -> HotkeyChord {
        HotkeyChord {
            mods,
            mods_vks,
            vk: None,
        }
    }

    fn letter_chord(ch: u8) -> HotkeyChord {
        HotkeyChord {
            mods: 0,
            mods_vks: 0,
            vk: Some(u32::from(ch)),
        }
    }

    fn double_modifier_sequence(mods: u32, mods_vks: u32) -> HotkeySequence {
        HotkeySequence {
            first: modifier_only_chord(mods, mods_vks),
            second: Some(modifier_only_chord(mods, mods_vks)),
            third: None,
            max_gap_ms: 1000,
        }
    }

    fn triple_modifier_sequence(mods: u32, mods_vks: u32) -> HotkeySequence {
        HotkeySequence {
            first: modifier_only_chord(mods, mods_vks),
            second: Some(modifier_only_chord(mods, mods_vks)),
            third: Some(modifier_only_chord(mods, mods_vks)),
            max_gap_ms: 1000,
        }
    }

    fn state_with_sequences(sequences: HotkeySequenceValues) -> AppState {
        AppState {
            active_hotkey_sequences: sequences,
            ..Default::default()
        }
    }

    #[test]
    fn a_partial_gesture_cannot_cross_fields_or_refresh_its_edit_generation() {
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            switch_layout: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let a = TriggerStamp {
            target: Some(crate::domain::text::FocusTarget::fixture(8)),
            generation: 4,
            ..Default::default()
        };
        let b = TriggerStamp {
            target: Some(crate::domain::text::FocusTarget::fixture(9)),
            generation: 5,
            ..Default::default()
        };
        assert_eq!(
            advance(&mut state, chord, 100, || a).0,
            SequenceMatch::Consumed
        );
        assert!(!reset_if_target_changed(&mut state, b));
        assert_eq!(
            advance(&mut state, chord, 200, || b).0,
            SequenceMatch::Consumed
        );
        assert!(matches!(
            advance(&mut state, chord, 300, || b).0,
            SequenceMatch::Pending(..)
        ));
        assert!(reset_if_target_changed(&mut state, a));
        assert_eq!(
            advance(&mut state, chord, 400, || a).0,
            SequenceMatch::Consumed
        );
        assert!(matches!(
            advance(&mut state, chord, 500, || a).0,
            SequenceMatch::Pending(..)
        ));
        let cleared = TriggerStamp { generation: 6, ..a };
        assert!(!reset_if_target_changed(&mut state, cleared));
        let (action, stamp) = advance(&mut state, chord, 600, || cleared);
        assert_eq!(action, SequenceMatch::Triggered(HotkeySlot::SwitchLayout));
        assert_eq!(stamp.generation, a.generation);
    }

    #[test]
    fn command_lifetime_begins_at_recognition_but_keeps_the_first_chord_context() {
        use std::time::{Duration, Instant};

        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let first = TriggerStamp {
            target: Some(crate::domain::text::FocusTarget::fixture(8)),
            generation: 4,
            issued: Instant::now().checked_sub(Duration::from_secs(2)),
        };
        assert_eq!(
            advance(&mut state, chord, 100, || first).0,
            SequenceMatch::Consumed
        );
        let now = TriggerStamp {
            generation: 6,
            ..first
        };
        let before = Instant::now();
        let (action, pending) = advance(&mut state, chord, 1_000, || now);
        assert_eq!(action, SequenceMatch::Pending(HotkeySlot::LastWord, 325));
        assert_eq!(pending.target, first.target);
        assert_eq!(pending.generation, first.generation);
        assert!(pending.issued.is_some_and(|time| time >= before));
        arm_timer(&mut state, pending, || Ok(())).unwrap();
        assert_eq!(
            state.deferred_sequence_hotkey.unwrap().stamp.issued,
            pending.issued
        );
        let before = Instant::now();
        let (action, stamp) = advance(&mut state, chord, 1_324, || now);
        assert_eq!(action, SequenceMatch::Triggered(HotkeySlot::SmartLastWord));
        assert_eq!(stamp.target, first.target);
        assert_eq!(stamp.generation, first.generation);
        assert!(stamp.issued.is_some_and(|time| time >= before));
    }

    #[test]
    fn failed_timer_discards_the_prefix_and_allows_an_immediate_retry() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            pause: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);
        for start in [0, 200] {
            assert_eq!(
                try_match_any_sequence_slot(&mut state, chord, start),
                SequenceMatch::Consumed
            );
            assert_eq!(
                try_match_any_sequence_slot(&mut state, chord, start + 100),
                SequenceMatch::Pending(HotkeySlot::LastWord, 325)
            );
            let original = TriggerStamp {
                target: Some(crate::domain::text::FocusTarget::fixture(8)),
                generation: 4,
                ..Default::default()
            };
            if start == 0 {
                assert!(
                    arm_timer(&mut state, original, || Err(
                        windows::Win32::Foundation::E_FAIL.into()
                    ))
                    .is_err()
                );
                assert!(state.deferred_sequence_hotkey.is_none());
            } else {
                arm_timer(&mut state, original, || Ok(())).unwrap();
                let pending = take_deferred_sequence(&mut state).unwrap();
                assert_eq!(pending.stamp.target, original.target);
                assert_eq!(pending.stamp.generation, original.generation);
                assert_eq!(pending.deadline_ms, 625);
            }
        }
    }

    #[test]
    fn double_left_alt_triggers_last_sequence() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_sequence: Some(double_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_ALT.0, MODVK_LALT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 250),
            SequenceMatch::Triggered(HotkeySlot::LastSequence)
        );
    }

    #[test]
    fn double_left_alt_respects_gap_timeout() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_sequence: Some(double_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_ALT.0, MODVK_LALT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 1201),
            SequenceMatch::Consumed
        );
    }

    #[test]
    fn double_left_alt_resets_at_one_second_gap() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_sequence: Some(double_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_ALT.0, MODVK_LALT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 1100),
            SequenceMatch::Consumed
        );
    }

    #[test]
    fn shared_double_left_shift_prioritizes_last_word_before_selection() {
        let shared = double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(shared),
            selection: Some(shared),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 250),
            SequenceMatch::Triggered(HotkeySlot::LastWord)
        );
    }

    #[test]
    fn specific_side_and_wildcard_are_both_reachable_in_either_slot_order() {
        let generic = HotkeySequence {
            first: HotkeyChord {
                mods: MOD_CONTROL.0,
                mods_vks: 0,
                vk: Some(u32::from(b'K')),
            },
            second: None,
            third: None,
            max_gap_ms: 1000,
        };
        let left = HotkeyChord {
            mods_vks: config::MODVK_LCTRL,
            ..generic.first
        };
        let right = HotkeyChord {
            mods_vks: MODVK_RCTRL,
            ..generic.first
        };
        let specific = HotkeySequence {
            first: left,
            ..generic
        };
        for (layout, pause, left_slot, right_slot) in [
            (
                generic,
                specific,
                HotkeySlot::Pause,
                HotkeySlot::SwitchLayout,
            ),
            (
                specific,
                generic,
                HotkeySlot::SwitchLayout,
                HotkeySlot::Pause,
            ),
        ] {
            let cfg = config::Config {
                hotkey_switch_layout_sequence: Some(layout),
                hotkey_pause_sequence: Some(pause),
                ..Default::default()
            };
            assert!(cfg.validate_hotkey_sequences().is_ok());
            assert!(!config::same_binding(Some(generic), Some(specific)));
            let mut state = state_with_sequences(HotkeySequenceValues::from_config(&cfg));
            for (chord, slot) in [(left, left_slot), (right, right_slot)] {
                assert_eq!(
                    try_match_any_sequence_slot(&mut state, chord, 100),
                    SequenceMatch::Triggered(slot)
                );
            }
        }
    }

    #[test]
    fn more_specific_timing_wins_only_while_both_multi_chords_can_complete() {
        let broad = double_modifier_sequence(MOD_CONTROL.0, MODVK_RCTRL);
        let narrow = HotkeySequence {
            max_gap_ms: 250,
            ..broad
        };
        let cfg = config::Config {
            hotkey_switch_layout_sequence: Some(broad),
            hotkey_pause_sequence: Some(narrow),
            ..Default::default()
        };
        assert!(cfg.validate_hotkey_sequences().is_ok());
        for (gap, winner) in [(249, HotkeySlot::Pause), (250, HotkeySlot::SwitchLayout)] {
            let mut state = state_with_sequences(HotkeySequenceValues::from_config(&cfg));
            assert_eq!(
                try_match_any_sequence_slot(&mut state, broad.first, 100),
                SequenceMatch::Consumed
            );
            assert_eq!(
                try_match_any_sequence_slot(&mut state, broad.first, 100 + gap),
                SequenceMatch::Triggered(winner)
            );
        }
    }

    #[test]
    fn single_chord_waits_for_matching_prefix_only_and_keeps_shared_priority() {
        let left = modifier_only_chord(MOD_CONTROL.0, config::MODVK_LCTRL);
        let right = modifier_only_chord(MOD_CONTROL.0, MODVK_RCTRL);
        let generic = HotkeySequence {
            first: modifier_only_chord(MOD_CONTROL.0, 0),
            second: None,
            third: None,
            max_gap_ms: 1,
        };
        let shared = HotkeySequence {
            max_gap_ms: 500,
            ..generic
        };
        let cfg = config::Config {
            hotkey_switch_layout_sequence: Some(generic),
            hotkey_convert_last_word_sequence: Some(shared),
            hotkey_pause_sequence: Some(double_modifier_sequence(
                MOD_CONTROL.0,
                config::MODVK_LCTRL,
            )),
            ..Default::default()
        };
        assert!(cfg.validate_hotkey_sequences().is_ok());
        assert!(config::same_binding(Some(generic), Some(shared)));
        let mut state = state_with_sequences(HotkeySequenceValues::from_config(&cfg));
        assert_eq!(
            try_match_any_sequence_slot(&mut state, right, 100),
            SequenceMatch::Triggered(HotkeySlot::SwitchLayout)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left, 200),
            SequenceMatch::Pending(HotkeySlot::SwitchLayout, 325)
        );
        assert_eq!(state.hotkey_sequence_progress.pause.matched_chords, 1);
        assert_eq!(
            take_deferred_sequence_disambiguated_by_chord(&mut state, left, 300),
            None
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left, 300),
            SequenceMatch::Triggered(HotkeySlot::Pause)
        );
        assert!(state.deferred_sequence_hotkey.is_none());
    }

    #[test]
    fn repeated_single_does_not_preempt_middle_of_a_triple() {
        let triple = triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues {
            switch_layout: Some(HotkeySequence {
                second: None,
                third: None,
                ..triple
            }),
            smart_last_word: Some(triple),
            ..Default::default()
        });
        assert_eq!(
            try_match_any_sequence_slot(&mut state, triple.first, 100),
            SequenceMatch::Pending(HotkeySlot::SwitchLayout, 325)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, triple.first, 200),
            SequenceMatch::Consumed
        );
        assert_eq!(
            state
                .hotkey_sequence_progress
                .smart_last_word
                .matched_chords,
            2
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, triple.first, 300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );
        assert!(state.deferred_sequence_hotkey.is_none());
    }

    #[test]
    fn unrelated_suffix_does_not_delay_a_completed_double() {
        let first = letter_chord(b'X');
        let second = letter_chord(b'Y');
        let double = HotkeySequence {
            first,
            second: Some(second),
            third: None,
            max_gap_ms: 1000,
        };
        let triple = HotkeySequence {
            first: second,
            second: Some(first),
            third: Some(second),
            max_gap_ms: 1000,
        };
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double),
            smart_last_word: Some(triple),
            ..Default::default()
        });
        assert_eq!(
            try_match_any_sequence_slot(&mut state, first, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, second, 200),
            SequenceMatch::Triggered(HotkeySlot::LastWord)
        );
        assert_eq!(
            state
                .hotkey_sequence_progress
                .smart_last_word
                .matched_chords,
            0
        );
    }

    #[test]
    fn shared_switch_waits_for_smart_triple_before_resolving_double() {
        let mut cfg = config::Config {
            smarter_hotkeys_enabled: true,
            ..Default::default()
        };
        cfg.hotkey_switch_layout_sequence = cfg.hotkey_convert_last_word_sequence;
        assert!(cfg.validate_hotkey_sequences().is_ok());
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues::from_config(&cfg));
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 200),
            SequenceMatch::Pending(HotkeySlot::SwitchLayout, 325)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );
        assert!(state.deferred_sequence_hotkey.is_none());
    }

    #[test]
    fn shared_double_left_shift_prioritizes_layout_fallback_route() {
        let shared = double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(shared),
            selection: Some(shared),
            switch_layout: Some(shared),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 250),
            SequenceMatch::Triggered(HotkeySlot::SwitchLayout)
        );
    }

    #[test]
    fn shared_double_left_shift_clears_lower_priority_selection_progress_after_trigger() {
        let shared = double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(shared),
            selection: Some(shared),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 250),
            SequenceMatch::Triggered(HotkeySlot::LastWord)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 400),
            SequenceMatch::Consumed
        );
    }

    #[test]
    fn shift_shift_then_alt_alt_triggers_word_then_sequence() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            last_sequence: Some(double_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            ..Default::default()
        });
        let left_shift = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);
        let left_alt = modifier_only_chord(MOD_ALT.0, MODVK_LALT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_shift, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_shift, 200),
            SequenceMatch::Triggered(HotkeySlot::LastWord)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_alt, 300),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_alt, 400),
            SequenceMatch::Triggered(HotkeySlot::LastSequence)
        );
        assert!(!state.hotkey_sequence_progress.last_word.waiting_second);
        assert!(!state.hotkey_sequence_progress.last_sequence.waiting_second);
    }

    #[test]
    fn triple_left_shift_triggers_smart_last_word_on_third_tap() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 400),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 700),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );
    }

    #[test]
    fn smart_triple_shift_preempts_shorter_double_shift_prefix() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 300),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 500),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );
    }

    #[test]
    fn triple_left_alt_resets_when_gap_exceeds_one_second() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            smart_last_sequence: Some(triple_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_ALT.0, MODVK_LALT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 400),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 1501),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 1700),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 1900),
            SequenceMatch::Triggered(HotkeySlot::SmartLastSequence)
        );
    }

    #[test]
    fn double_shift_is_deferred_when_triple_shift_can_still_complete() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            state.deferred_sequence_hotkey.map(|deferred| deferred.slot),
            Some(HotkeySlot::LastWord)
        );
    }

    #[test]
    fn deferred_double_shift_respects_shorter_custom_gap() {
        let mut last_word = double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT);
        last_word.max_gap_ms = 250;
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(last_word),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 200),
            SequenceMatch::Pending(HotkeySlot::LastWord, 250)
        );
    }

    #[test]
    fn third_shift_cancels_deferred_double_shift_and_triggers_smart() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );
        assert!(state.deferred_sequence_hotkey.is_none());
    }

    #[test]
    fn shared_triple_left_shift_clears_lower_priority_smart_selection_after_trigger() {
        let triple = triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT);
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            selection: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            smart_last_word: Some(triple),
            smart_selection: Some(triple),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 400),
            SequenceMatch::Consumed
        );
    }

    #[test]
    fn deferred_double_shift_flushes_when_left_alt_starts_another_sequence() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            last_sequence: Some(double_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            smart_last_sequence: Some(triple_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            ..Default::default()
        });
        let left_shift = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);
        let left_alt = modifier_only_chord(MOD_ALT.0, MODVK_LALT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_shift, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_shift, 200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            take_deferred_sequence_disambiguated_by_chord(&mut state, left_alt, 300),
            Some(HotkeySlot::LastWord)
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_alt, 300),
            SequenceMatch::Consumed
        );
    }

    #[test]
    fn deferred_double_shift_waits_when_third_shift_can_complete_smart_sequence() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let chord = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            take_deferred_sequence_disambiguated_by_chord(&mut state, chord, 300),
            None
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );
    }

    #[test]
    fn key_that_is_only_a_future_step_cancels_the_pending_double() {
        let ctrl_then_a = HotkeySequence {
            first: modifier_only_chord(MOD_CONTROL.0, MODVK_RCTRL),
            second: Some(letter_chord(b'A')),
            third: None,
            max_gap_ms: 1000,
        };
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_word: Some(double_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            last_sequence: Some(ctrl_then_a),
            smart_last_word: Some(triple_modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT)),
            ..Default::default()
        });
        let left_shift = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);
        let letter_a = letter_chord(b'A');

        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_shift, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_shift, 200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            take_deferred_sequence_disambiguated_by_chord(&mut state, letter_a, 300),
            None
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, letter_a, 300),
            SequenceMatch::NoMatch
        );
        assert!(state.deferred_sequence_hotkey.is_none());
    }

    #[test]
    fn single_chord_switch_layout_triggers_immediately() {
        let chord = HotkeyChord {
            mods: 0,
            mods_vks: 0,
            vk: Some(20),
        };
        let mut state = state_with_sequences(HotkeySequenceValues {
            switch_layout: Some(HotkeySequence {
                first: chord,
                second: None,
                third: None,
                max_gap_ms: 1000,
            }),
            ..Default::default()
        });

        assert_eq!(
            try_match_any_sequence_slot(&mut state, chord, 100),
            SequenceMatch::Triggered(HotkeySlot::SwitchLayout)
        );
    }

    #[test]
    fn mismatched_second_chord_resets_sequence_and_allows_retry() {
        let mut state = state_with_sequences(HotkeySequenceValues {
            last_sequence: Some(double_modifier_sequence(MOD_ALT.0, MODVK_LALT)),
            ..Default::default()
        });
        let left_alt = modifier_only_chord(MOD_ALT.0, MODVK_LALT);
        let wrong = modifier_only_chord(MOD_SHIFT.0, MODVK_LSHIFT);

        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_alt, 100),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, wrong, 200),
            SequenceMatch::NoMatch
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_alt, 300),
            SequenceMatch::Consumed
        );
        assert_eq!(
            try_match_any_sequence_slot(&mut state, left_alt, 400),
            SequenceMatch::Triggered(HotkeySlot::LastSequence)
        );
    }
}
