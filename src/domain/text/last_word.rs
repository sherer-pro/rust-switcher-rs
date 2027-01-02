use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use super::{
    convert::expected_direction_for_foreground_window,
    mapping::{ConversionDirection, conversion_direction_for_text, convert_ru_en_with_direction},
    multilang::{self, Policy},
    selection_probe::FocusTarget,
    smart, switch_keyboard_layout, wait_shift_released,
};
use crate::{
    conversion::input::{Delivery, replace_before_caret},
    input::ring_buffer::{finish_extraction, physical_edit_generation},
    input_journal::{InputRun, LayoutTag, RunKind, RunOrigin},
    platform::win::layouts,
};
const MIN_WORD_LEN: usize = 4;
const MIN_CONVERTED_CONFIDENCE: f64 = 0.70;
const MIN_CONFIDENCE_GAIN: f64 = 0.25;
static AUTOCONVERT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

#[derive(Copy, Clone, Debug)]
enum DirectionMode {
    LayoutFirst,
    TextFirst,
}

fn direction_for_layout(layout: &LayoutTag) -> Option<ConversionDirection> {
    match layout {
        LayoutTag::Ru => Some(ConversionDirection::RuToEn),
        LayoutTag::En => Some(ConversionDirection::EnToRu),
        LayoutTag::Native(_) | LayoutTag::Unknown => None,
    }
}

fn convert_with_mode(text: &str, layout: &LayoutTag, mode: DirectionMode) -> String {
    let direction = match mode {
        DirectionMode::LayoutFirst => direction_for_layout(layout)
            .or_else(|| conversion_direction_for_text(text))
            .or_else(expected_direction_for_foreground_window),
        DirectionMode::TextFirst => conversion_direction_for_text(text)
            .or_else(|| direction_for_layout(layout))
            .or_else(expected_direction_for_foreground_window),
    }
    .unwrap_or(ConversionDirection::RuToEn);
    convert_ru_en_with_direction(text, direction)
}

fn convert_with_layout_fallback(text: &str, layout: &LayoutTag) -> String {
    convert_with_mode(text, layout, DirectionMode::LayoutFirst)
}

fn convert_sequence_runs(runs: &[InputRun], mode: DirectionMode) -> String {
    let mut out = String::new();

    for run in runs {
        match run.kind {
            RunKind::Text => out.push_str(&convert_with_mode(&run.text, &run.layout, mode)),
            RunKind::Whitespace => out.push_str(&run.text),
        }
    }

    out
}

pub fn convert_last_word(is_current: impl Fn() -> bool) {
    let _ = convert_last_word_if_any(is_current);
}

/// Only a missing current-line word may fall back to the shared layout switch.
/// A stale or blocked command consumes the hotkey without changing the new field.
pub fn convert_last_word_if_any(is_current: impl Fn() -> bool) -> bool {
    convert_last_word_impl(is_current, Policy::Manual)
}

pub fn convert_last_sequence(is_current: impl Fn() -> bool) {
    convert_last_sequence_impl(is_current, Policy::Manual);
}

pub fn smart_convert_last_word(is_current: impl Fn() -> bool) {
    let _ = convert_last_word_impl(is_current, Policy::Smart);
}

pub fn smart_convert_last_sequence(is_current: impl Fn() -> bool) {
    convert_last_sequence_impl(is_current, Policy::Smart);
}

pub fn autoconvert_last_word(is_current: impl Fn() -> bool) {
    let _guard = match AutoconvertGuard::try_acquire() {
        Ok(g) => g,
        Err(reason) => {
            tracing::trace!(reason = %reason.as_str(), "autoconvert skip: reentry");
            return;
        }
    };
    let _ = convert_last_word_impl(is_current, Policy::Automatic);
}

#[must_use = "guard must be kept alive to prevent reentry"]
struct AutoconvertGuard;
impl AutoconvertGuard {
    fn try_acquire() -> Result<Self, SkipReason> {
        if AUTOCONVERT_IN_PROGRESS.swap(true, Ordering::AcqRel) {
            return Err(SkipReason::Reentry);
        }
        Ok(Self)
    }
}
impl Drop for AutoconvertGuard {
    fn drop(&mut self) {
        AUTOCONVERT_IN_PROGRESS.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
enum Payload<'a> {
    Word(&'a LastRunPayload),
    Sequence(&'a LastSequencePayload),
}

impl<'a> Payload<'a> {
    fn runs(self) -> &'a [InputRun] {
        match self {
            Self::Word(p) => std::slice::from_ref(&p.run),
            Self::Sequence(p) => &p.runs,
        }
    }

    fn text(self) -> &'a str {
        match self {
            Self::Word(p) => &p.run.text,
            Self::Sequence(p) => &p.seq_text,
        }
    }

    fn write(self, runs: impl IntoIterator<Item = InputRun>) {
        let (prefix, suffix): (&[InputRun], &[InputRun]) = match self {
            Self::Word(p) => (&[], &p.suffix_runs),
            Self::Sequence(p) => (&p.prefix_runs, &p.suffix_runs),
        };
        crate::input_journal::push_runs(
            prefix
                .iter()
                .cloned()
                .chain(runs)
                .chain(suffix.iter().cloned()),
        );
    }

    fn replace(self, converted: &str, current: impl FnOnce() -> bool) -> Delivery {
        let (len, suffix_len, spaces, suffix) = match self {
            Self::Word(p) => (
                p.run_len,
                p.suffix_len,
                p.suffix_spaces_only,
                &p.suffix_text,
            ),
            Self::Sequence(p) => (
                p.seq_len,
                p.suffix_len,
                p.suffix_spaces_only,
                &p.suffix_text,
            ),
        };
        replace_before_caret(len, suffix_len, spaces, suffix, converted, current)
    }
}

fn is_secure() -> bool {
    crate::platform::win::secure_input::protect_current_context().is_secure()
}

/// Own the extracted runs until one terminal decision. Only a batch that
/// never started may put the original data back at the same caret.
#[must_use]
struct JournalRestore<'a> {
    payload: Payload<'a>,
    current: &'a dyn Fn() -> bool,
    secure: fn() -> bool,
    generation: u64,
    pending: bool,
}

impl<'a> JournalRestore<'a> {
    fn new(payload: Payload<'a>, current: &'a dyn Fn() -> bool, secure: fn() -> bool) -> Self {
        Self {
            payload,
            current,
            secure,
            generation: physical_edit_generation(),
            pending: true,
        }
    }

    fn finish(
        mut self,
        delivery: Delivery,
        policy: Policy,
        commit: impl FnOnce(),
        activate: impl FnOnce(),
    ) {
        match delivery {
            Delivery::Cancelled | Delivery::Rejected => {}
            Delivery::Partial => {
                self.pending = false;
                finish_extraction(Some(self.generation), false);
                tracing::warn!("partial keyboard input, journal discarded");
            }
            Delivery::Complete => {
                self.pending = false;
                if !finish_extraction(Some(self.generation), (self.current)()) {
                    return;
                }
                commit();
                if policy == Policy::Automatic {
                    crate::input_journal::mark_last_token_autoconverted();
                }
                if (self.current)() {
                    activate();
                }
            }
        }
    }

    fn apply(self, target: FocusTarget, policy: Policy) {
        let payload = self.payload;
        let runs = payload.runs();
        if !runs
            .iter()
            .any(|run| matches!(run.layout, LayoutTag::Native(_)))
        {
            self.apply_legacy(policy);
            return;
        }
        let automatic = policy == Policy::Automatic;
        if automatic
            && payload
                .text()
                .chars()
                .filter(|ch| ch.is_alphabetic())
                .count()
                < MIN_WORD_LEN
        {
            return;
        }
        let Some(plan) = multilang::plan_runs(runs, policy) else {
            return;
        };
        let current = || plan.layouts_are_current() && (self.current)();
        let delivery = if plan.text == payload.text() {
            // A manual cycle may change only the layout for unchanged text.
            if automatic || !current() {
                return;
            }
            Delivery::Complete
        } else {
            payload.replace(&plan.text, current)
        };
        self.finish(
            delivery,
            policy,
            || payload.write(plan.runs),
            || {
                if let Err(error) =
                    layouts::activate_layout_for_window(plan.target, target.foreground_hwnd())
                {
                    tracing::warn!(%error, "layout activation failed after journal commit");
                }
            },
        );
    }

    // Compatibility for explicitly supplied En/Ru/Unknown runs. Windows
    // capture and native plans retain the exact HKL instead.
    fn apply_legacy(self, policy: Policy) {
        let payload = self.payload;
        if policy == Policy::Smart && smart::text_looks_correct(payload.text()) {
            return;
        }
        let mode = match policy {
            Policy::Manual | Policy::Automatic => DirectionMode::LayoutFirst,
            Policy::Smart => DirectionMode::TextFirst,
        };
        let converted = match payload {
            Payload::Word(p) if policy == Policy::Automatic => {
                let Ok(candidate) = autoconvert_candidate(p) else {
                    return;
                };
                if let Err(reason) =
                    should_autoconvert_word(language_detector(), &p.run.text, &candidate)
                {
                    tracing::trace!(reason = reason.as_str(), "autoconvert skip: decision");
                    return;
                }
                candidate
            }
            Payload::Word(p) => convert_with_mode(&p.run.text, &p.run.layout, mode),
            Payload::Sequence(p) => convert_sequence_runs(&p.runs, mode),
        };
        let delivery = payload.replace(&converted, self.current);
        self.finish(
            delivery,
            policy,
            || match payload {
                Payload::Word(p) => update_journal(p, &converted),
                Payload::Sequence(p) => update_journal_sequence(p, &converted, mode),
            },
            || {
                if let Err(error) = switch_keyboard_layout() {
                    tracing::warn!(?error, "layout switch failed after journal commit");
                }
            },
        );
    }
}

impl Drop for JournalRestore<'_> {
    fn drop(&mut self) {
        if !self.pending {
            return;
        }
        let restore = (self.current)() && !(self.secure)() && (self.current)();
        if !finish_extraction(Some(self.generation), restore) {
            return;
        }
        self.payload.write(self.payload.runs().iter().cloned());
        tracing::trace!("journal restored (original metadata)");
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum SkipReason {
    Reentry,
    SuffixHasNewline,
    NotAWord,
    NoChangeAfterConvert,
    TooShort,
    ScriptCheckFailed,
    AlreadyCorrect,
    ConvertedConfidenceLow,
    NotBetterEnough,
}
impl SkipReason {
    fn as_str(self) -> &'static str {
        match self {
            SkipReason::Reentry => "reentry",
            SkipReason::SuffixHasNewline => "suffix_has_newline",
            SkipReason::NotAWord => "not_a_word",
            SkipReason::NoChangeAfterConvert => "no_change_after_convert",
            SkipReason::TooShort => "too_short",
            SkipReason::ScriptCheckFailed => "script_check_failed",
            SkipReason::AlreadyCorrect => "already_correct",
            SkipReason::ConvertedConfidenceLow => "converted_confidence_low",
            SkipReason::NotBetterEnough => "not_better_enough",
        }
    }
}
fn has_ascii_vowel(s: &str) -> bool {
    s.chars().any(|ch| {
        let c = ch.to_ascii_lowercase();
        matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')
    })
}
fn has_cyrillic_vowel(s: &str) -> bool {
    s.chars().any(|ch| {
        let c = ch.to_lowercase().next().unwrap_or(ch);
        matches!(c, 'а' | 'е' | 'ё' | 'и' | 'о' | 'у' | 'ы' | 'э' | 'ю' | 'я')
    })
}
fn is_plausible_english_like_token(s: &str) -> bool {
    if !looks_like_ascii_word(s) {
        return false;
    }
    let has_vowel = has_ascii_vowel(s);
    // 'y' intentionally treated as consonant here to reduce false positives.
    let mut consonant_run = 0usize;
    let mut max_consonant_run = 0usize;
    let mut rare = 0usize;
    for ch in s.chars() {
        if ch == '\'' {
            continue;
        }
        let c = ch.to_ascii_lowercase();
        let is_vowel = matches!(c, 'a' | 'e' | 'i' | 'o' | 'u');
        if is_vowel {
            consonant_run = 0;
        } else {
            consonant_run += 1;
            max_consonant_run = max_consonant_run.max(consonant_run);
            if matches!(c, 'j' | 'q' | 'x' | 'z') {
                rare += 1;
            }
        }
    }
    has_vowel && max_consonant_run <= 4 && rare <= 1
}
fn is_plausible_russian_like_token(s: &str) -> bool {
    if !looks_like_cyrillic_word(s) {
        return false;
    }
    if !has_cyrillic_vowel(s) {
        return false;
    }
    let mut consonant_run = 0usize;
    let mut max_consonant_run = 0usize;
    for ch in s.chars() {
        if ch == '\'' || ch == '-' {
            continue;
        }
        if !ch.is_alphabetic() {
            continue;
        }
        let c = ch.to_lowercase().next().unwrap_or(ch);
        let is_vowel = matches!(c, 'а' | 'е' | 'ё' | 'и' | 'о' | 'у' | 'ы' | 'э' | 'ю' | 'я');
        if is_vowel {
            consonant_run = 0;
        } else {
            consonant_run += 1;
            max_consonant_run = max_consonant_run.max(consonant_run);
        }
    }
    max_consonant_run <= 4
}
fn autoconvert_candidate(p: &LastRunPayload) -> Result<String, SkipReason> {
    ensure_no_newline(p)?;
    ensure_has_letters(&p.run.text)?;
    let converted = convert_with_layout_fallback(&p.run.text, &p.run.layout);
    ensure_changed(&p.run.text, &converted)?;
    Ok(converted)
}
fn language_detector() -> &'static lingua::LanguageDetector {
    use lingua::{Language, LanguageDetector, LanguageDetectorBuilder};
    static DETECTOR: OnceLock<LanguageDetector> = OnceLock::new();
    DETECTOR.get_or_init(|| {
        LanguageDetectorBuilder::from_languages(&[Language::English, Language::Russian])
            .with_minimum_relative_distance(0.20)
            .build()
    })
}
fn looks_like_ascii_word(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }

    let is_ascii_letter = |b: u8| b.is_ascii_alphabetic();
    let has_letter = bytes.iter().copied().any(is_ascii_letter);
    if !has_letter {
        return false;
    }

    bytes.iter().copied().enumerate().all(|(i, b)| {
        if is_ascii_letter(b) || b == b'\'' {
            return true;
        }

        // Allow dot or comma only when it is between ASCII letters.
        (b == b'.' || b == b',')
            && i > 0
            && i + 1 < bytes.len()
            && is_ascii_letter(bytes[i - 1])
            && is_ascii_letter(bytes[i + 1])
    })
}
fn trailing_convertible_punct_count(s: &str) -> usize {
    s.chars()
        .rev()
        .take_while(|ch| matches!(ch, '?' | '/' | ',' | '.'))
        .count()
}
fn trim_tail_chars(s: &str, n: usize) -> &str {
    if n == 0 {
        return s;
    }

    // `n` is usually tiny (trailing punctuation), so scan from the end for the cut boundary.
    let Some((cut, _)) = s.char_indices().rev().nth(n.saturating_sub(1)) else {
        return "";
    };
    &s[..cut]
}
fn should_autoconvert_word(
    detector: &lingua::LanguageDetector,
    word: &str,
    converted: &str,
) -> Result<(), SkipReason> {
    use lingua::Language;
    const MIN_CONVERTED_EN_CONF_FOR_OVERRIDE: f64 = 0.80;
    let trailing_punct = trailing_convertible_punct_count(word);
    let word_analysis = trim_tail_chars(word, trailing_punct);
    let conv_analysis = trim_tail_chars(converted, trailing_punct);
    if word_analysis.is_empty() || conv_analysis.is_empty() {
        return Err(SkipReason::ScriptCheckFailed);
    }
    if word_analysis.chars().count() < MIN_WORD_LEN {
        return Err(SkipReason::TooShort);
    }
    let w_is_ascii = looks_like_ascii_word(word_analysis);
    let w_is_cyr = looks_like_cyrillic_word(word_analysis);
    let c_is_ascii = looks_like_ascii_word(conv_analysis);
    let c_is_cyr = looks_like_cyrillic_word(conv_analysis);
    if !(w_is_ascii || w_is_cyr) || !(c_is_ascii || c_is_cyr) {
        return Err(SkipReason::ScriptCheckFailed);
    }
    let w_ru = confidence(detector, word_analysis, Language::Russian);
    let w_en = confidence(detector, word_analysis, Language::English);
    let c_ru = confidence(detector, conv_analysis, Language::Russian);
    let c_en = confidence(detector, conv_analysis, Language::English);
    // Keep the English guard: do not convert real English words to Russian.
    if w_is_ascii && is_plausible_english_like_token(word_analysis) {
        return Err(SkipReason::AlreadyCorrect);
    }
    // Russian guard is conditional: if conversion yields a strong English candidate, do not short circuit.
    if w_is_cyr && is_plausible_russian_like_token(word_analysis) {
        let converted_looks_english = is_plausible_english_like_token(conv_analysis)
            && c_en >= MIN_CONVERTED_EN_CONF_FOR_OVERRIDE;
        if !converted_looks_english {
            return Err(SkipReason::AlreadyCorrect);
        }
    }
    let w_best = w_ru.max(w_en);
    let c_best = c_ru.max(c_en);
    let target = if w_is_ascii {
        Language::Russian
    } else {
        Language::English
    };
    let (w_in_target, c_in_target) = if matches!(target, Language::Russian) {
        (w_ru, c_ru)
    } else {
        (w_en, c_en)
    };
    if c_best < MIN_CONVERTED_CONFIDENCE {
        return Err(SkipReason::ConvertedConfidenceLow);
    }
    let min_abs = if w_best < 0.30 {
        0.55
    } else {
        MIN_CONVERTED_CONFIDENCE
    };
    if c_in_target < min_abs {
        return Err(SkipReason::ConvertedConfidenceLow);
    }
    if c_in_target - w_in_target < MIN_CONFIDENCE_GAIN {
        return Err(SkipReason::NotBetterEnough);
    }
    Ok(())
}
fn confidence(detector: &lingua::LanguageDetector, text: &str, lang: lingua::Language) -> f64 {
    detector
        .compute_language_confidence_values(text)
        .iter()
        .find(|(l, _)| *l == lang)
        .map_or(0.0, |(_, v)| *v)
}
fn ensure_no_newline(p: &LastRunPayload) -> Result<(), SkipReason> {
    if p.suffix_has_newline {
        return Err(SkipReason::SuffixHasNewline);
    }
    Ok(())
}
fn ensure_has_letters(word: &str) -> Result<(), SkipReason> {
    if word.chars().any(char::is_alphabetic) {
        return Ok(());
    }
    Err(SkipReason::NotAWord)
}
fn ensure_changed(word: &str, converted: &str) -> Result<(), SkipReason> {
    if word != converted {
        return Ok(());
    }
    Err(SkipReason::NoChangeAfterConvert)
}
fn looks_like_cyrillic_word(s: &str) -> bool {
    let mut has_alpha = false;
    for ch in s.chars() {
        if ch.is_alphabetic() {
            if !is_cyrillic(ch) {
                return false;
            }
            has_alpha = true;
            continue;
        }
        if ch == '\'' || ch == '-' {
            continue;
        }
        return false;
    }
    has_alpha
}
fn is_cyrillic(ch: char) -> bool {
    ('\u{0400}'..='\u{04FF}').contains(&ch) || ('\u{0500}'..='\u{052F}').contains(&ch)
}

fn prepare_target(is_current: &impl Fn() -> bool, policy: Policy) -> Option<FocusTarget> {
    let target = FocusTarget::capture()?;
    if !is_current() || (policy != Policy::Automatic && !wait_shift_released(150)) {
        return None;
    }
    let delay_ms = crate::config::CONVERSION_DELAY_MS;
    tracing::trace!(delay_ms, "sleep before convert");
    thread::sleep(Duration::from_millis(u64::from(delay_ms)));
    (!is_secure() && target.is_current() && is_current()).then_some(target)
}

#[tracing::instrument(level = "trace", skip(is_current))]
fn convert_last_word_impl(is_current: impl Fn() -> bool, policy: Policy) -> bool {
    let Some(target) = prepare_target(&is_current, policy) else {
        return true;
    };
    let current = || target.is_current() && is_current();
    let Some(payload) = take_last_word_payload() else {
        tracing::trace!("journal: no last word");
        return !current();
    };
    let restore = JournalRestore::new(Payload::Word(&payload), &current, is_secure);
    if payload.suffix_has_newline {
        return !current();
    }
    restore.apply(target, policy);
    true
}

#[tracing::instrument(level = "trace", skip(is_current))]
fn convert_last_sequence_impl(is_current: impl Fn() -> bool, policy: Policy) {
    let Some(target) = prepare_target(&is_current, policy) else {
        return;
    };
    let Some(payload) = take_last_sequence_payload() else {
        tracing::trace!("journal: no last sequence");
        return;
    };
    let current = || target.is_current() && is_current();
    let restore = JournalRestore::new(Payload::Sequence(&payload), &current, is_secure);
    if payload.suffix_has_newline || payload.seq_has_newline {
        return;
    }
    restore.apply(target, policy);
}

struct LastRunPayload {
    run: InputRun,
    suffix_runs: Vec<InputRun>,
    suffix_text: String,
    run_len: usize,
    suffix_len: usize,
    suffix_spaces_only: bool,
    suffix_has_newline: bool,
}

struct LastSequencePayload {
    prefix_runs: Vec<InputRun>,
    runs: Vec<InputRun>,
    #[cfg_attr(not(test), allow(dead_code))]
    layout: LayoutTag,
    suffix_runs: Vec<InputRun>,
    suffix_text: String,
    seq_text: String,
    seq_len: usize,
    suffix_len: usize,
    suffix_spaces_only: bool,
    suffix_has_newline: bool,
    seq_has_newline: bool,
}
fn suffix_text_and_meta(suffix_runs: &[InputRun]) -> (String, usize, bool, bool) {
    let text: String = suffix_runs.iter().map(|run| run.text.as_str()).collect();
    let len = text.chars().count();
    let spaces_only = !text.is_empty() && text.chars().all(|c| c == ' ' || c == '\t');
    let has_newline = text.contains('\n') || text.contains('\r');
    (text, len, spaces_only, has_newline)
}
fn take_last_word_payload() -> Option<LastRunPayload> {
    let (run, suffix_runs) = crate::input_journal::take_last_layout_run_with_suffix()?;
    if run.kind != RunKind::Text || run.text.is_empty() {
        return None;
    }
    let (suffix_text, suffix_len, suffix_spaces_only, suffix_has_newline) =
        suffix_text_and_meta(&suffix_runs);
    let run_len = run.text.chars().count();
    tracing::trace!(
        run_layout = ?run.layout,
        run_origin = ?run.origin,
        run_len,
        suffix_len,
        suffix_spaces_only,
        suffix_has_newline,
        "journal extracted run"
    );
    Some(LastRunPayload {
        run,
        suffix_runs,
        suffix_text,
        run_len,
        suffix_len,
        suffix_spaces_only,
        suffix_has_newline,
    })
}
fn join_runs_text(runs: &[InputRun]) -> String {
    runs.iter().map(|run| run.text.as_str()).collect()
}

fn take_last_sequence_payload() -> Option<LastSequencePayload> {
    let (runs, suffix_runs) = crate::input_journal::take_last_sequence_with_suffix()?;
    let last = runs.last()?;
    if last.kind != RunKind::Text {
        return None;
    }
    let layout = last.layout;
    let seq_text = join_runs_text(&runs);
    if seq_text.is_empty() {
        return None;
    }
    let (suffix_text, suffix_len, suffix_spaces_only, suffix_has_newline) =
        suffix_text_and_meta(&suffix_runs);
    let seq_len = seq_text.chars().count();
    let seq_has_newline = seq_text.contains('\n') || seq_text.contains('\r');
    tracing::trace!(
        seq_layout = ?layout,
        seq_len,
        suffix_len,
        suffix_spaces_only,
        suffix_has_newline,
        seq_has_newline,
        "journal extracted sequence"
    );

    Some(LastSequencePayload {
        prefix_runs: Vec::new(),
        runs,
        layout,
        suffix_runs,
        suffix_text,
        seq_text,
        seq_len,
        suffix_len,
        suffix_spaces_only,
        suffix_has_newline,
        seq_has_newline,
    })
}

fn flipped_layout(layout: LayoutTag) -> LayoutTag {
    match layout {
        LayoutTag::Ru => LayoutTag::En,
        LayoutTag::En => LayoutTag::Ru,
        other => other,
    }
}
fn update_journal_sequence(p: &LastSequencePayload, converted: &str, mode: DirectionMode) {
    Payload::Sequence(p).write(p.runs.iter().map(|run| {
        let text = match run.kind {
            RunKind::Whitespace => run.text.clone(),
            RunKind::Text => convert_with_mode(&run.text, &run.layout, mode),
        };

        let layout = if run.kind == RunKind::Text && text != run.text {
            flipped_layout(run.layout)
        } else {
            run.layout
        };

        InputRun {
            text,
            layout,
            origin: RunOrigin::Programmatic,
            kind: run.kind,
        }
    }));
    tracing::trace!(
        converted_len = converted.chars().count(),
        "journal updated (sequence)"
    );
}
fn update_journal(p: &LastRunPayload, converted: &str) {
    crate::input_journal::push_run(InputRun {
        text: converted.to_string(),
        layout: flipped_layout(p.run.layout),
        origin: RunOrigin::Programmatic,
        kind: RunKind::Text,
    });
    crate::input_journal::push_runs(p.suffix_runs.iter().cloned());
    tracing::trace!("journal updated");
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use std::sync::MutexGuard;

    use lingua::{Language, LanguageDetectorBuilder};

    use super::*;
    use crate::input::ring_buffer;

    fn test_lock() -> MutexGuard<'static, ()> {
        ring_buffer::test_guard()
    }
    fn detector_ru_en() -> lingua::LanguageDetector {
        LanguageDetectorBuilder::from_languages(&[Language::Russian, Language::English])
            .with_minimum_relative_distance(0.20)
            .build()
    }

    #[test]
    #[tracing_test::traced_test]
    fn journal_traces_contain_metadata_but_not_input_or_conversion_text() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_text("TracePrivacy-48291 ");
        let word = take_last_word_payload().expect("word payload");
        drop(JournalRestore::new(Payload::Word(&word), &|| true, || {
            false
        }));
        let sequence = take_last_sequence_payload().expect("sequence payload");
        update_journal_sequence(
            &sequence,
            "ConvertedPrivacy-48291",
            DirectionMode::LayoutFirst,
        );

        assert!(logs_contain("journal extracted run"));
        assert!(logs_contain("journal extracted sequence"));
        assert!(logs_contain("journal updated (sequence)"));
        assert!(!logs_contain("TracePrivacy-48291"));
        assert!(!logs_contain("ConvertedPrivacy-48291"));
        ring_buffer::invalidate();
    }
    #[test]
    fn ru_layout_punctuation_run_converts_ru_to_en() {
        let _guard = test_lock();
        assert_eq!(convert_with_layout_fallback(",.", &LayoutTag::Ru), "?/");
    }
    #[test]
    fn en_layout_punctuation_run_converts_en_to_ru() {
        let _guard = test_lock();
        assert_eq!(convert_with_layout_fallback(",.", &LayoutTag::En), "бю");
    }
    #[test]
    fn known_layout_overrides_text_heuristic() {
        let _guard = test_lock();
        // Mixed punctuation has no letter heuristic signal, but known layout enforces direction.
        assert_eq!(convert_with_layout_fallback(".", &LayoutTag::Ru), "/");
        assert_eq!(convert_with_layout_fallback(".", &LayoutTag::En), "ю");
    }

    #[test]
    fn smart_direction_prefers_text_over_stale_layout_metadata() {
        let _guard = test_lock();
        assert_eq!(
            convert_with_mode("ghbdtn", &LayoutTag::Ru, DirectionMode::TextFirst),
            "привет"
        );
        assert_eq!(
            convert_with_mode("привет", &LayoutTag::En, DirectionMode::TextFirst),
            "ghbdtn"
        );
    }

    #[test]
    fn smart_sequence_converts_programmatic_tail_by_text_analysis() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "hfp".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "ldf".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "три".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Programmatic,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(payload.seq_text, "hfp ldf три");
        assert_eq!(
            convert_sequence_runs(&payload.runs, DirectionMode::TextFirst),
            "раз два nhb"
        );
    }

    #[test]
    fn update_and_restore_preserve_run_metadata() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "abc,".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: "  ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
        ]);
        let payload = take_last_word_payload().expect("payload expected");
        update_journal(&payload, "фисб");
        let (run, suffix) = ring_buffer::take_last_layout_run_with_suffix().expect("run expected");
        assert_eq!(run.layout, LayoutTag::Ru);
        assert_eq!(run.origin, RunOrigin::Programmatic);
        assert_eq!(run.kind, RunKind::Text);
        assert_eq!(run.text, "фисб");
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].layout, LayoutTag::En);
        assert_eq!(suffix[0].origin, RunOrigin::Physical);
        assert_eq!(suffix[0].kind, RunKind::Whitespace);
        ring_buffer::push_run(payload.run.clone());
        ring_buffer::push_runs(payload.suffix_runs.clone());
        let (restored, restored_suffix) =
            ring_buffer::take_last_layout_run_with_suffix().expect("restored payload expected");
        assert_eq!(restored, payload.run);
        assert_eq!(restored_suffix, payload.suffix_runs);
    }
    #[test]
    fn convert_candidate_converts_entire_run_without_punct_peel() {
        let _guard = test_lock();
        let payload = LastRunPayload {
            run: InputRun {
                text: "ghbdtn,".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            suffix_runs: Vec::new(),
            suffix_text: String::new(),
            run_len: 7,
            suffix_len: 0,
            suffix_spaces_only: false,
            suffix_has_newline: false,
        };
        let converted = autoconvert_candidate(&payload).expect("candidate should convert");
        assert_eq!(converted, "приветб");
    }
    #[test]
    fn autoconvert_does_not_touch_correct_russian_word() {
        let _guard = test_lock();
        let detector = detector_ru_en();
        let word = "привет";
        let converted = convert_with_layout_fallback(word, &LayoutTag::Ru);
        assert_eq!(converted, "ghbdtn");
        let decision = should_autoconvert_word(&detector, word, &converted);
        assert!(
            decision.is_err(),
            "should not autoconvert correct Russian word"
        );
    }

    fn native_run(text: &str, hkl: usize, origin: RunOrigin) -> InputRun {
        InputRun {
            text: text.into(),
            layout: LayoutTag::Native(hkl),
            origin,
            kind: if text.trim().is_empty() {
                RunKind::Whitespace
            } else {
                RunKind::Text
            },
        }
    }

    #[test]
    fn unsent_batch_restores_original_only_for_the_same_unprotected_target() {
        let _guard = test_lock();
        for delivery in [Delivery::Cancelled, Delivery::Rejected, Delivery::Partial] {
            for (current, protected) in [(true, false), (false, false), (true, true)] {
                ring_buffer::invalidate();
                ring_buffer::push_runs([
                    native_run("first", 0x10409, RunOrigin::Physical),
                    native_run(" ", 0x10409, RunOrigin::Physical),
                    native_run("second", 0x10409, RunOrigin::Physical),
                    native_run("  ", 0x10409, RunOrigin::Physical),
                    native_run("tail", 0x10409, RunOrigin::Physical),
                ]);
                ring_buffer::test_move_caret_left(4);
                let before = ring_buffer::runs_snapshot();
                let payload = take_last_sequence_payload().unwrap();
                let secure: fn() -> bool = if protected { || true } else { || false };
                JournalRestore::new(Payload::Sequence(&payload), &|| current, secure).finish(
                    delivery,
                    Policy::Manual,
                    || panic!("unexpected commit"),
                    || panic!("unexpected activation"),
                );
                if current && !protected && delivery != Delivery::Partial {
                    assert_eq!(ring_buffer::runs_snapshot(), before);
                    let word = take_last_word_payload().unwrap();
                    assert_eq!(word.run.text, "second");
                    assert_eq!(word.suffix_text, "  ");
                } else {
                    assert!(ring_buffer::runs_snapshot().is_empty());
                }
            }
        }
    }

    #[test]
    fn native_word_then_sequence_then_word_preserves_metadata_and_order() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        let initial = 0x10409;
        let alternate = 0x20409;
        let physical = |text| native_run(text, initial, RunOrigin::Physical);
        let converted = |text, hkl| native_run(text, hkl, RunOrigin::Programmatic);
        ring_buffer::push_runs([
            physical("one"),
            physical(" "),
            physical("two"),
            physical("  "),
            physical("tail"),
        ]);
        ring_buffer::test_move_caret_left(4);
        let generation = ring_buffer::physical_edit_generation();
        let current = || generation == ring_buffer::physical_edit_generation();
        let word = take_last_word_payload().unwrap();
        let payload = Payload::Word(&word);
        let activated = std::cell::Cell::new(false);
        JournalRestore::new(payload, &current, || false).finish(
            Delivery::Complete,
            Policy::Automatic,
            || payload.write([converted("TWO", alternate)]),
            || {
                activated.set(true);
                assert!(ring_buffer::last_token_autoconverted());
                assert_eq!(
                    ring_buffer::runs_snapshot(),
                    [
                        physical("one"),
                        physical(" "),
                        converted("TWO", alternate),
                        physical("  "),
                        physical("tail")
                    ]
                );
            },
        );
        assert!(activated.get());
        assert!(current());
        let seq = take_last_sequence_payload().unwrap();
        assert_eq!(seq.seq_text, "one TWO");
        assert_eq!(seq.suffix_text, "  ");
        let payload = Payload::Sequence(&seq);
        JournalRestore::new(payload, &current, || false).finish(
            Delivery::Complete,
            Policy::Manual,
            || {
                payload.write([
                    converted("ONE", alternate),
                    converted(" ", alternate),
                    converted("two", initial),
                ])
            },
            || assert!(current()),
        );
        assert_eq!(ring_buffer::runs_snapshot().last(), Some(&physical("tail")));
        let last = take_last_word_payload().unwrap();
        assert_eq!(last.run, converted("two", initial));
        assert_eq!(last.suffix_runs, [physical("  ")]);
    }

    #[test]
    fn stale_or_partial_word_never_commits_restores_or_activates() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        for delivery in [Delivery::Complete, Delivery::Partial, Delivery::Rejected] {
            ring_buffer::push_text("before word ");
            let payload = take_last_word_payload().unwrap();
            let current = || delivery == Delivery::Partial;
            JournalRestore::new(Payload::Word(&payload), &current, || false).finish(
                delivery,
                Policy::Automatic,
                || panic!("unexpected commit"),
                || panic!("unexpected activation"),
            );
            assert!(!ring_buffer::last_token_autoconverted());
            assert!(ring_buffer::runs_snapshot().is_empty());
        }
    }

    #[test]
    fn interrupted_extraction_preserves_the_new_field_and_its_generation() {
        let _guard = test_lock();
        for delivery in [
            Delivery::Cancelled,
            Delivery::Rejected,
            Delivery::Partial,
            Delivery::Complete,
        ] {
            ring_buffer::invalidate();
            ring_buffer::push_text("old prefix A");
            let payload = take_last_word_payload().unwrap();
            let generation = physical_edit_generation();
            let current = || physical_edit_generation() == generation;
            let restore = JournalRestore::new(Payload::Word(&payload), &current, || false);
            ring_buffer::invalidate();
            ring_buffer::push_text("B");
            let new_generation = physical_edit_generation();
            restore.finish(
                delivery,
                Policy::Manual,
                || panic!("stale commit"),
                || panic!("stale activation"),
            );
            assert_eq!(physical_edit_generation(), new_generation);
            assert_eq!(join_runs_text(&ring_buffer::runs_snapshot()), "B");
        }
    }

    #[test]
    fn journal_restore_drop_restores_original_metadata() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "abc,".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: "  ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
        ]);
        let payload = take_last_word_payload().expect("payload expected");
        {
            let _restore = JournalRestore::new(Payload::Word(&payload), &|| true, || false);
        }
        let (restored, restored_suffix) =
            ring_buffer::take_last_layout_run_with_suffix().expect("restored payload expected");
        assert_eq!(restored, payload.run);
        assert_eq!(restored_suffix, payload.suffix_runs);
    }
    #[test]
    fn autoconvert_decision_accepts_trailing_convertible_punctuation() {
        let _guard = test_lock();
        let detector = detector_ru_en();
        let word = "ghbdtn,";
        let converted = convert_with_layout_fallback(word, &LayoutTag::En);
        assert_eq!(converted, "приветб");
        assert!(should_autoconvert_word(&detector, word, &converted).is_ok());
    }

    #[test]
    fn last_word_payload_extracts_only_final_text_run() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: "  ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
        ]);

        let payload = take_last_word_payload().expect("payload expected");
        assert_eq!(payload.run.text, "rjynhjkm");
        assert_eq!(payload.suffix_text, "  ");
        assert_eq!(payload.run.layout, LayoutTag::En);
    }

    #[test]
    fn update_journal_for_last_word_keeps_prefix_runs() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_word_payload().expect("payload expected");
        update_journal(&payload, "школа");

        let runs = ring_buffer::runs_snapshot();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].text, "ghbdtn");
        assert_eq!(runs[0].layout, LayoutTag::En);
        assert_eq!(runs[1].text, " ");
        assert_eq!(runs[1].kind, RunKind::Whitespace);
        assert_eq!(runs[2].text, "школа");
        assert_eq!(runs[2].layout, LayoutTag::Ru);
        assert_eq!(runs[2].origin, RunOrigin::Programmatic);
    }

    #[test]
    fn last_sequence_payload_spans_whitespace_and_uses_single_layout() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: "  ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(payload.layout, LayoutTag::En);
        assert_eq!(payload.seq_text, "ghbdtn rjynhjkm");
        assert_eq!(payload.suffix_text, "  ");
        assert!(payload.prefix_runs.is_empty());
    }

    #[test]
    fn manual_sequence_can_toggle_back_via_programmatic_origin() {
        let _guard = test_lock();
        // Repro of the bug:
        // - First manual convert pushes Programmatic runs.
        // - Extractor must allow Programmatic-origin sequences, otherwise second convert cannot happen.
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        // First extraction (physical EN)
        let p1 = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(p1.layout, LayoutTag::En);
        assert_eq!(p1.seq_text, "ghbdtn rjynhjkm");

        // Simulate manual conversion journal update (programmatic RU)
        let c1 = convert_sequence_runs(&p1.runs, DirectionMode::LayoutFirst);
        update_journal_sequence(&p1, &c1, DirectionMode::LayoutFirst);

        // Second extraction must succeed (programmatic RU), enabling toggle-back.
        let p2 = take_last_sequence_payload()
            .expect("sequence payload after programmatic update expected");
        assert_eq!(p2.layout, LayoutTag::Ru);
        assert_eq!(p2.seq_text, "привет контроль");
        assert!(p2.suffix_text.is_empty());
        assert!(p2.prefix_runs.is_empty());
    }

    #[test]
    fn manual_sequence_toggles_roundtrip_twice() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let p1 = take_last_sequence_payload().expect("first sequence payload expected");
        let c1 = convert_sequence_runs(&p1.runs, DirectionMode::LayoutFirst);
        assert_ne!(c1, p1.seq_text);
        update_journal_sequence(&p1, &c1, DirectionMode::LayoutFirst);

        let p2 = take_last_sequence_payload().expect("second sequence payload expected");
        let c2 = convert_sequence_runs(&p2.runs, DirectionMode::LayoutFirst);
        update_journal_sequence(&p2, &c2, DirectionMode::LayoutFirst);

        let p3 = take_last_sequence_payload().expect("third sequence payload expected");
        assert_eq!(p3.layout, LayoutTag::En);
        assert_eq!(p3.seq_text, p1.seq_text);
    }

    #[test]
    fn last_sequence_payload_stops_on_layout_change_without_whitespace() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: "руддщ".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert!(payload.prefix_runs.is_empty());
        assert_eq!(payload.seq_text, "руддщ");
        assert_eq!(payload.layout, LayoutTag::Ru);
    }

    #[test]
    fn manual_sequence_toggles_roundtrip_for_capslock_style_uppercase_text() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_run(InputRun {
            text: "GHBDTN".to_string(),
            layout: LayoutTag::En,
            origin: RunOrigin::Physical,
            kind: RunKind::Text,
        });

        let p1 = take_last_sequence_payload().expect("first sequence payload expected");
        assert_eq!(p1.seq_text, "GHBDTN");
        let c1 = convert_with_layout_fallback(&p1.seq_text, &p1.layout);
        assert_eq!(c1, "ПРИВЕТ");
        update_journal_sequence(&p1, &c1, DirectionMode::LayoutFirst);

        let p2 = take_last_sequence_payload().expect("second sequence payload expected");
        assert_eq!(p2.layout, LayoutTag::Ru);
        assert_eq!(p2.seq_text, "ПРИВЕТ");
        let c2 = convert_with_layout_fallback(&p2.seq_text, &p2.layout);
        assert_eq!(c2, "GHBDTN");
        update_journal_sequence(&p2, &c2, DirectionMode::LayoutFirst);

        let p3 = take_last_sequence_payload().expect("third sequence payload expected");
        assert_eq!(p3.layout, LayoutTag::En);
        assert_eq!(p3.seq_text, "GHBDTN");
    }

    #[test]
    fn manual_sequence_toggles_roundtrip_for_shifted_capslock_style_lowercase_text() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_run(InputRun {
            text: "ghbdtn".to_string(),
            layout: LayoutTag::En,
            origin: RunOrigin::Physical,
            kind: RunKind::Text,
        });

        let p1 = take_last_sequence_payload().expect("first sequence payload expected");
        assert_eq!(p1.seq_text, "ghbdtn");
        let c1 = convert_with_layout_fallback(&p1.seq_text, &p1.layout);
        assert_eq!(c1, "привет");
        update_journal_sequence(&p1, &c1, DirectionMode::LayoutFirst);

        let p2 = take_last_sequence_payload().expect("second sequence payload expected");
        assert_eq!(p2.layout, LayoutTag::Ru);
        assert_eq!(p2.seq_text, "привет");
        let c2 = convert_with_layout_fallback(&p2.seq_text, &p2.layout);
        assert_eq!(c2, "ghbdtn");
        update_journal_sequence(&p2, &c2, DirectionMode::LayoutFirst);

        let p3 = take_last_sequence_payload().expect("third sequence payload expected");
        assert_eq!(p3.layout, LayoutTag::En);
        assert_eq!(p3.seq_text, "ghbdtn");
    }

    #[test]
    fn manual_sequence_preserves_suffix_after_programmatic_roundtrip() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: "  ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(payload.suffix_text, "  ");
        let converted = convert_sequence_runs(&payload.runs, DirectionMode::LayoutFirst);
        update_journal_sequence(&payload, &converted, DirectionMode::LayoutFirst);

        let next = take_last_sequence_payload().expect("sequence payload after update expected");
        assert_eq!(next.layout, LayoutTag::Ru);
        assert_eq!(next.seq_text, "привет контроль");
        assert_eq!(next.suffix_text, "  ");
    }

    #[test]
    fn exact_ghbdtn_smart_then_normal_double_shift_roundtrips_last_word() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_run(InputRun {
            text: "ghbdtn".to_string(),
            layout: LayoutTag::En,
            origin: RunOrigin::Physical,
            kind: RunKind::Text,
        });

        let smart_payload = take_last_word_payload().expect("smart word payload expected");
        assert!(!smart::text_looks_correct(&smart_payload.run.text));
        let smart_converted = convert_with_mode(
            &smart_payload.run.text,
            &smart_payload.run.layout,
            DirectionMode::TextFirst,
        );
        assert_eq!(smart_converted, "привет");
        update_journal(&smart_payload, &smart_converted);

        let normal_payload = take_last_word_payload().expect("normal word payload expected");
        assert_eq!(normal_payload.run.text, "привет");
        assert!(smart::text_looks_correct(&normal_payload.run.text));
        let normal_converted = convert_with_mode(
            &normal_payload.run.text,
            &normal_payload.run.layout,
            DirectionMode::LayoutFirst,
        );
        assert_eq!(normal_converted, "ghbdtn");
    }

    #[test]
    fn update_journal_sequence_preserves_whitespace_tokenization() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        let converted = convert_sequence_runs(&payload.runs, DirectionMode::LayoutFirst);
        update_journal_sequence(&payload, &converted, DirectionMode::LayoutFirst);

        let (runs, suffix) =
            ring_buffer::take_last_programmatic_sequence_with_suffix().expect("seq expected");
        assert!(suffix.is_empty());
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].text, "привет");
        assert_eq!(runs[0].kind, RunKind::Text);
        assert_eq!(runs[0].origin, RunOrigin::Programmatic);
        assert_eq!(runs[0].layout, LayoutTag::Ru);
        assert_eq!(runs[1].text, " ");
        assert_eq!(runs[1].kind, RunKind::Whitespace);
        assert_eq!(runs[2].text, "контроль");
        assert_eq!(runs[2].kind, RunKind::Text);
    }

    #[test]
    fn last_sequence_payload_includes_previous_english_word_in_same_sequence() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "hello".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert!(payload.prefix_runs.is_empty());
        assert_eq!(payload.seq_text, "hello ghbdtn");
        assert_eq!(payload.layout, LayoutTag::En);
    }

    #[test]
    fn last_sequence_payload_includes_previous_russian_word_in_same_sequence() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "привет".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "руддщ".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert!(payload.prefix_runs.is_empty());
        assert_eq!(payload.seq_text, "привет руддщ");
        assert_eq!(payload.layout, LayoutTag::Ru);
    }

    #[test]
    fn update_journal_sequence_converts_full_same_layout_sequence() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "hello".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        update_journal_sequence(&payload, "руддщ привет", DirectionMode::LayoutFirst);

        let runs = ring_buffer::runs_snapshot();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].text, "руддщ");
        assert_eq!(runs[0].layout, LayoutTag::Ru);
        assert_eq!(runs[0].origin, RunOrigin::Programmatic);
        assert_eq!(runs[1].text, " ");
        assert_eq!(runs[1].kind, RunKind::Whitespace);
        assert_eq!(runs[2].text, "привет");
        assert_eq!(runs[2].layout, LayoutTag::Ru);
        assert_eq!(runs[2].origin, RunOrigin::Programmatic);
    }

    #[test]
    fn last_sequence_payload_keeps_multiple_words_in_single_layout_sequence() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "руддщ".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "вапр".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "dfgdfgh".to_string(),
                layout: LayoutTag::Ru,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(payload.layout, LayoutTag::Ru);
        assert_eq!(payload.seq_text, "руддщ вапр dfgdfgh");
        assert!(payload.prefix_runs.is_empty());
    }

    #[test]
    fn mixed_script_sequence_roundtrip_current_behavior_is_explicit() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_run(InputRun {
            text: "fdghdrfghdfgh dfgh dfgh dfgh вапвапр".to_string(),
            layout: LayoutTag::En,
            origin: RunOrigin::Physical,
            kind: RunKind::Text,
        });

        let p1 = take_last_sequence_payload().expect("first sequence payload expected");
        assert_eq!(p1.seq_text, "fdghdrfghdfgh dfgh dfgh dfgh вапвапр");
        assert_eq!(p1.layout, LayoutTag::En);
        let c1 = convert_with_layout_fallback(&p1.seq_text, &p1.layout);
        assert_eq!(c1, "авпрвкапрвапр вапр вапр вапр вапвапр");
        update_journal_sequence(&p1, &c1, DirectionMode::LayoutFirst);

        let p2 = take_last_sequence_payload().expect("second sequence payload expected");
        assert_eq!(p2.seq_text, "авпрвкапрвапр вапр вапр вапр вапвапр");
        assert_eq!(p2.layout, LayoutTag::Ru);
        let c2 = convert_with_layout_fallback(&p2.seq_text, &p2.layout);
        assert_eq!(c2, "fdghdrfghdfgh dfgh dfgh dfgh dfgdfgh");
    }

    #[test]
    fn last_word_after_sequence_update_targets_only_final_programmatic_word() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let seq = take_last_sequence_payload().expect("sequence payload expected");
        let converted = convert_sequence_runs(&seq.runs, DirectionMode::LayoutFirst);
        update_journal_sequence(&seq, &converted, DirectionMode::LayoutFirst);

        let word = take_last_word_payload().expect("word payload expected");
        assert_eq!(word.run.text, "контроль");
        assert_eq!(word.run.layout, LayoutTag::Ru);
        assert_eq!(word.run.origin, RunOrigin::Programmatic);
    }

    #[test]
    fn last_sequence_after_last_word_update_preserves_full_phrase_buffer() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let word = take_last_word_payload().expect("word payload expected");
        let converted = convert_with_layout_fallback(&word.run.text, &word.run.layout);
        update_journal(&word, &converted);

        let seq = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(seq.seq_text, "ghbdtn контроль");
        assert_eq!(seq.layout, LayoutTag::Ru);
        assert_eq!(
            convert_sequence_runs(&seq.runs, DirectionMode::LayoutFirst),
            "привет rjynhjkm"
        );
        assert!(seq.prefix_runs.is_empty());
    }

    #[test]
    fn new_physical_tail_after_sequence_update_does_not_read_back_into_previous_sequence() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "rjynhjkm".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let seq = take_last_sequence_payload().expect("sequence payload expected");
        let converted = convert_sequence_runs(&seq.runs, DirectionMode::LayoutFirst);
        update_journal_sequence(&seq, &converted, DirectionMode::LayoutFirst);

        ring_buffer::push_run(InputRun {
            text: "asdf".to_string(),
            layout: LayoutTag::En,
            origin: RunOrigin::Physical,
            kind: RunKind::Text,
        });

        let tail = take_last_sequence_payload().expect("tail payload expected");
        assert_eq!(tail.seq_text, "asdf");
        assert_eq!(tail.layout, LayoutTag::En);
        assert!(tail.prefix_runs.is_empty());
    }

    #[test]
    fn exact_phrase_hfp_ldf_nhb_converts_as_full_last_sequence() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "hfp".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "ldf".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "nhb".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(payload.seq_text, "hfp ldf nhb");
        assert_eq!(
            convert_sequence_runs(&payload.runs, DirectionMode::LayoutFirst),
            "раз два три"
        );
    }

    #[test]
    fn exact_phrase_hfp_ldf_nhb_stays_full_sequence_after_last_word_update() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "hfp".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "ldf".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "nhb".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let word = take_last_word_payload().expect("word payload expected");
        let converted_word = convert_with_layout_fallback(&word.run.text, &word.run.layout);
        assert_eq!(converted_word, "три");
        update_journal(&word, &converted_word);

        let payload = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(payload.seq_text, "hfp ldf три");
        assert_eq!(
            convert_sequence_runs(&payload.runs, DirectionMode::LayoutFirst),
            "раз два nhb"
        );
    }

    #[test]
    fn shift_shift_then_alt_alt_updates_full_phrase_after_last_word_update() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "hfp".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "ldf".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: " ".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
            InputRun {
                text: "nhb".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
        ]);

        let word = take_last_word_payload().expect("word payload expected");
        let converted_word = convert_with_layout_fallback(&word.run.text, &word.run.layout);
        assert_eq!(converted_word, "три");
        update_journal(&word, &converted_word);

        let sequence = take_last_sequence_payload().expect("sequence payload expected");
        assert_eq!(sequence.seq_text, "hfp ldf три");
        let converted_sequence = convert_sequence_runs(&sequence.runs, DirectionMode::LayoutFirst);
        assert_eq!(converted_sequence, "раз два nhb");
        update_journal_sequence(&sequence, &converted_sequence, DirectionMode::LayoutFirst);

        let runs = ring_buffer::runs_snapshot();
        assert_eq!(
            runs.iter().map(|run| run.text.as_str()).collect::<String>(),
            "раз два nhb"
        );
        assert!(runs.iter().all(|run| run.origin == RunOrigin::Programmatic));
        assert_eq!(runs.last().map(|run| run.layout), Some(LayoutTag::En));
    }

    #[test]
    fn suffix_spaces_only_is_false_for_newline_suffix() {
        let _guard = test_lock();
        ring_buffer::invalidate();
        ring_buffer::push_runs([
            InputRun {
                text: "ghbdtn".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Text,
            },
            InputRun {
                text: "\n".to_string(),
                layout: LayoutTag::En,
                origin: RunOrigin::Physical,
                kind: RunKind::Whitespace,
            },
        ]);
        let payload = take_last_word_payload().expect("payload expected");
        assert!(payload.suffix_has_newline);
        assert!(!payload.suffix_spaces_only);
    }
    #[test]
    fn autoconvert_converts_mistyped_russian_layout_word() {
        let _guard = test_lock();
        let detector = detector_ru_en();
        let word = "ghbdtn";
        let converted = convert_with_layout_fallback(word, &LayoutTag::En);
        assert_eq!(converted, "привет");
        match should_autoconvert_word(&detector, word, &converted) {
            Ok(()) => {}
            Err(reason) => {
                panic!("should autoconvert mistyped Russian layout word, got Err({reason:?})");
            }
        }
    }
}
