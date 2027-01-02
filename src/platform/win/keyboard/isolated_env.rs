use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};

use crate::{
    app::{AppState, HotkeySequenceValues, HotkeySlot},
    config::{HotkeyChord, HotkeySequence, MODVK_LALT, MODVK_LSHIFT, MODVK_RCTRL},
    platform::win::keyboard::sequence::{
        DEFERRED_SEQUENCE_DISAMBIGUATION_MS, SequenceMatch, take_deferred_sequence,
        take_deferred_sequence_disambiguated_by_chord, try_match_any_sequence_slot,
    },
};

#[derive(Debug, Default)]
pub(crate) struct IsolatedHotkeyEnv {
    state: AppState,
    fired: Vec<HotkeySlot>,
}

impl IsolatedHotkeyEnv {
    pub(crate) fn with_default_overlap_sequences() -> Self {
        Self {
            state: AppState {
                active_hotkey_sequences: HotkeySequenceValues {
                    last_word: Some(modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT, 2)),
                    last_sequence: Some(modifier_sequence(MOD_ALT.0, MODVK_LALT, 2)),
                    pause: Some(modifier_sequence(MOD_CONTROL.0, MODVK_RCTRL, 2)),
                    selection: Some(modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT, 2)),
                    smart_last_word: Some(modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT, 3)),
                    smart_last_sequence: Some(modifier_sequence(MOD_ALT.0, MODVK_LALT, 3)),
                    smart_selection: Some(modifier_sequence(MOD_SHIFT.0, MODVK_LSHIFT, 3)),
                    ..Default::default()
                },
                ..Default::default()
            },
            fired: Vec::new(),
        }
    }

    pub(crate) fn tap_left_shift(&mut self, now_ms: u64) -> SequenceMatch {
        self.tap(modifier_chord(MOD_SHIFT.0, MODVK_LSHIFT), now_ms)
    }

    pub(crate) fn tap_left_alt(&mut self, now_ms: u64) -> SequenceMatch {
        self.tap(modifier_chord(MOD_ALT.0, MODVK_LALT), now_ms)
    }

    pub(crate) fn tap_right_ctrl(&mut self, now_ms: u64) -> SequenceMatch {
        self.tap(modifier_chord(MOD_CONTROL.0, MODVK_RCTRL), now_ms)
    }

    pub(crate) fn fire_deferred_timeout(&mut self) -> Option<HotkeySlot> {
        let slot = take_deferred_sequence(&mut self.state)?.slot;
        self.fired.push(slot);
        Some(slot)
    }

    pub(crate) fn fired(&self) -> &[HotkeySlot] {
        &self.fired
    }

    fn tap(&mut self, chord: HotkeyChord, now_ms: u64) -> SequenceMatch {
        if let Some(slot) =
            take_deferred_sequence_disambiguated_by_chord(&mut self.state, chord, now_ms)
        {
            self.fired.push(slot);
        }

        let result = try_match_any_sequence_slot(&mut self.state, chord, now_ms);
        if let SequenceMatch::Triggered(slot) = result {
            self.fired.push(slot);
        }
        result
    }
}

fn modifier_chord(mods: u32, mods_vks: u32) -> HotkeyChord {
    HotkeyChord {
        mods,
        mods_vks,
        vk: None,
    }
}

fn modifier_sequence(mods: u32, mods_vks: u32, len: usize) -> HotkeySequence {
    let chord = modifier_chord(mods, mods_vks);
    HotkeySequence {
        first: chord,
        second: (len >= 2).then_some(chord),
        third: (len >= 3).then_some(chord),
        max_gap_ms: 1000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn third_shift_requires_an_unexpired_wait_even_if_timer_delivery_is_late() {
        for (elapsed, timer_first) in [
            (324, false),
            (325, false),
            (325, true),
            (326, false),
            (326, true),
        ] {
            let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();
            env.tap_left_shift(100);
            env.tap_left_shift(200);
            if timer_first {
                assert_eq!(env.fire_deferred_timeout(), Some(HotkeySlot::LastWord));
            }
            let result = env.tap_left_shift(200 + elapsed);
            if elapsed < 325 {
                assert_eq!(result, SequenceMatch::Triggered(HotkeySlot::SmartLastWord));
                assert_eq!(env.fired(), &[HotkeySlot::SmartLastWord]);
                assert_eq!(
                    env.state
                        .hotkey_sequence_progress
                        .smart_last_word
                        .matched_chords,
                    0
                );
            } else {
                assert_eq!(result, SequenceMatch::Consumed);
                assert_eq!(env.fired(), &[HotkeySlot::LastWord]);
                assert_eq!(
                    env.state
                        .hotkey_sequence_progress
                        .smart_last_word
                        .matched_chords,
                    1
                );
            }
            assert_eq!(env.fire_deferred_timeout(), None);
        }
    }

    #[test]
    fn ordinary_key_cancels_prefix_progress_and_the_pending_double() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();
        env.tap_left_shift(100);
        env.tap_left_shift(200);
        let key = HotkeyChord {
            mods: 0,
            mods_vks: 0,
            vk: Some(u32::from(b'A')),
        };
        assert_eq!(env.tap(key, 300), SequenceMatch::NoMatch);
        assert!(env.fired().is_empty());
        assert_eq!(
            env.state
                .hotkey_sequence_progress
                .smart_last_word
                .matched_chords,
            0
        );
        assert_eq!(env.fire_deferred_timeout(), None);
        assert_eq!(env.tap_left_shift(600), SequenceMatch::Consumed);
        assert!(env.fired().is_empty());
    }

    #[test]
    fn typing_cancels_even_a_deferred_pause_toggle() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();
        env.state.active_hotkey_sequences.smart_last_sequence =
            Some(modifier_sequence(MOD_CONTROL.0, MODVK_RCTRL, 3));
        assert_eq!(env.tap_right_ctrl(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_right_ctrl(200),
            SequenceMatch::Pending(HotkeySlot::Pause, 325)
        );
        let key = HotkeyChord {
            mods: 0,
            mods_vks: 0,
            vk: Some(u32::from(b'X')),
        };
        assert_eq!(env.tap(key, 250), SequenceMatch::NoMatch);
        assert_eq!(env.fire_deferred_timeout(), None);
        assert_eq!(env.tap_right_ctrl(600), SequenceMatch::Consumed);
        assert!(env.fired().is_empty());
    }

    #[test]
    fn default_assignments_survive_every_smart_and_autoconvert_combination() {
        for (smart, auto) in [(false, false), (true, false), (false, true), (true, true)] {
            let cfg = crate::config::Config {
                smarter_hotkeys_enabled: smart,
                autoconvert_feature_enabled: auto,
                ..Default::default()
            };
            assert!(cfg.validate_hotkey_sequences().is_ok());
            let saved = HotkeySequenceValues::from_config_all(&cfg);
            assert!(saved.smart_last_word.is_some() && saved.smart_last_sequence.is_some());
            assert!(saved.smart_selection.is_some() && saved.pause.is_some());
            let mut env = IsolatedHotkeyEnv::default();
            env.state.active_hotkey_sequences = HotkeySequenceValues::from_config(&cfg);
            for (start, chord, slot) in [
                (
                    100,
                    modifier_chord(MOD_SHIFT.0, MODVK_LSHIFT),
                    HotkeySlot::LastWord,
                ),
                (
                    650,
                    modifier_chord(MOD_ALT.0, MODVK_LALT),
                    HotkeySlot::LastSequence,
                ),
            ] {
                assert_eq!(env.tap(chord, start), SequenceMatch::Consumed);
                if smart {
                    assert_eq!(
                        env.tap(chord, start + 100),
                        SequenceMatch::Pending(slot, 325)
                    );
                    assert_eq!(env.fire_deferred_timeout(), Some(slot));
                } else {
                    assert_eq!(env.tap(chord, start + 100), SequenceMatch::Triggered(slot));
                    assert_eq!(env.fire_deferred_timeout(), None);
                }
            }
            if auto {
                assert_eq!(env.tap_right_ctrl(1_200), SequenceMatch::Consumed);
                assert_eq!(
                    env.tap_right_ctrl(1_300),
                    SequenceMatch::Triggered(HotkeySlot::Pause)
                );
            } else {
                assert_eq!(env.tap_right_ctrl(1_200), SequenceMatch::NoMatch);
                assert_eq!(env.tap_right_ctrl(1_300), SequenceMatch::NoMatch);
            }
            assert_eq!(env.fired().len(), 2 + usize::from(auto));
        }
    }

    #[test]
    fn isolated_env_triple_shift_cancels_deferred_double_shift() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_shift(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_shift(200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(env.fired(), &[]);
        assert_eq!(
            env.tap_left_shift(300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );

        assert_eq!(env.fired(), &[HotkeySlot::SmartLastWord]);
        assert_eq!(env.fire_deferred_timeout(), None);
    }

    #[test]
    fn isolated_env_double_shift_fires_after_timeout_without_third_shift() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_shift(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_shift(200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );

        assert_eq!(env.fire_deferred_timeout(), Some(HotkeySlot::LastWord));
        assert_eq!(env.fired(), &[HotkeySlot::LastWord]);
    }

    #[test]
    fn isolated_env_triple_alt_cancels_deferred_double_alt() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_alt(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_alt(200),
            SequenceMatch::Pending(
                HotkeySlot::LastSequence,
                DEFERRED_SEQUENCE_DISAMBIGUATION_MS
            )
        );
        assert_eq!(
            env.tap_left_alt(300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastSequence)
        );

        assert_eq!(env.fired(), &[HotkeySlot::SmartLastSequence]);
        assert_eq!(env.fire_deferred_timeout(), None);
    }

    #[test]
    fn isolated_env_ctrl_pause_has_no_smart_prefix_delay() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_right_ctrl(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_right_ctrl(200),
            SequenceMatch::Triggered(HotkeySlot::Pause)
        );

        assert_eq!(env.fired(), &[HotkeySlot::Pause]);
        assert_eq!(env.fire_deferred_timeout(), None);
    }

    #[test]
    fn isolated_env_shift_alt_ctrl_slots_do_not_cross_trigger() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_shift(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_shift(200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            env.tap_left_shift(300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );

        assert_eq!(env.tap_left_alt(1_500), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_alt(1_600),
            SequenceMatch::Pending(
                HotkeySlot::LastSequence,
                DEFERRED_SEQUENCE_DISAMBIGUATION_MS
            )
        );
        assert_eq!(
            env.tap_left_alt(1_700),
            SequenceMatch::Triggered(HotkeySlot::SmartLastSequence)
        );

        assert_eq!(env.tap_right_ctrl(3_000), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_right_ctrl(3_100),
            SequenceMatch::Triggered(HotkeySlot::Pause)
        );

        assert_eq!(
            env.fired(),
            &[
                HotkeySlot::SmartLastWord,
                HotkeySlot::SmartLastSequence,
                HotkeySlot::Pause
            ]
        );
    }

    #[test]
    fn isolated_env_shift_shift_alt_alt_flushes_word_before_sequence() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_shift(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_shift(200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(env.fired(), &[]);

        assert_eq!(env.tap_left_alt(300), SequenceMatch::Consumed);
        assert_eq!(env.fired(), &[HotkeySlot::LastWord]);
        assert_eq!(
            env.tap_left_alt(400),
            SequenceMatch::Pending(
                HotkeySlot::LastSequence,
                DEFERRED_SEQUENCE_DISAMBIGUATION_MS
            )
        );
        assert_eq!(env.fire_deferred_timeout(), Some(HotkeySlot::LastSequence));

        assert_eq!(
            env.fired(),
            &[HotkeySlot::LastWord, HotkeySlot::LastSequence]
        );
    }

    #[test]
    fn isolated_env_shift_shift_shift_does_not_flush_double_shift() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_shift(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_shift(200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(
            env.tap_left_shift(300),
            SequenceMatch::Triggered(HotkeySlot::SmartLastWord)
        );

        assert_eq!(env.fired(), &[HotkeySlot::SmartLastWord]);
        assert_eq!(env.fire_deferred_timeout(), None);
    }

    #[test]
    fn isolated_env_alt_alt_shift_shift_flushes_sequence_before_word() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_alt(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_alt(200),
            SequenceMatch::Pending(
                HotkeySlot::LastSequence,
                DEFERRED_SEQUENCE_DISAMBIGUATION_MS
            )
        );
        assert_eq!(env.tap_left_shift(300), SequenceMatch::Consumed);
        assert_eq!(env.fired(), &[HotkeySlot::LastSequence]);
        assert_eq!(
            env.tap_left_shift(400),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(env.fire_deferred_timeout(), Some(HotkeySlot::LastWord));

        assert_eq!(
            env.fired(),
            &[HotkeySlot::LastSequence, HotkeySlot::LastWord]
        );
    }

    #[test]
    fn isolated_env_shift_shift_ctrl_ctrl_flushes_word_before_pause() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_shift(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_shift(200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(env.tap_right_ctrl(300), SequenceMatch::Consumed);
        assert_eq!(env.fired(), &[HotkeySlot::LastWord]);
        assert_eq!(
            env.tap_right_ctrl(400),
            SequenceMatch::Triggered(HotkeySlot::Pause)
        );

        assert_eq!(env.fired(), &[HotkeySlot::LastWord, HotkeySlot::Pause]);
    }

    #[test]
    fn isolated_env_shared_shift_slots_do_not_leave_stale_selection_progress() {
        let mut env = IsolatedHotkeyEnv::with_default_overlap_sequences();

        assert_eq!(env.tap_left_shift(100), SequenceMatch::Consumed);
        assert_eq!(
            env.tap_left_shift(200),
            SequenceMatch::Pending(HotkeySlot::LastWord, DEFERRED_SEQUENCE_DISAMBIGUATION_MS)
        );
        assert_eq!(env.fire_deferred_timeout(), Some(HotkeySlot::LastWord));
        assert_eq!(env.tap_left_shift(1_500), SequenceMatch::Consumed);

        assert_eq!(env.fired(), &[HotkeySlot::LastWord]);
    }
}
