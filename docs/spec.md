# Rust Switcher - Specification (implementation aligned)

This document describes the current behavior and architecture of the repository implementation.
It is intended as onboarding documentation and as a reference for expected runtime behavior.

## Scope

Rust Switcher is a native Windows desktop utility. It converts recent input or
a selection using the keyboard layouts installed on the current system.
The [manual test plan](windows-11-manual-test-plan.md) and the
[desktop harness](../scripts/e2e/README.md) describe how to check the behavior
of a particular editor. They do not certify every Windows control.

## Core user goals

- Correct a word, a sequence or a single-line selection without using the clipboard.
- Cycle keyboard layouts, combine actions on one gesture and pause automatic correction.
- Keep text local and avoid acting on a different field after a delay.

## Terminology

A **layout** is a Windows keyboard layout handle (HKL). Several handles can
represent the same language with different physical key positions. A **run**
holds journal text with its origin, kind and layout. The journal tracks a
caret within recent input. A **group** combines adjacent runs with the same
source HKL for planning. A **chord** records modifiers and an optional key.
A hotkey sequence contains one to three chords. Last Sequence refers to
journal text, independently of how many chords triggered it.

## High level architecture

| Owner | Responsibility |
| --- | --- |
| [`src/main.rs`](../src/main.rs) and [`src/main_debug.rs`](../src/main_debug.rs) | Both include [`main_body.rs`](../src/main_body.rs). The `rust-switcher-debug` target requires `debug-binary`. Debug assertions select the instance identifiers, profile directory and hook scope. |
| [`src/lib.rs`](../src/lib.rs) and [`rust-switcher-core`](../crates/rust-switcher-core/src/lib.rs) | The library exposes `core`, the compatibility mapping path, `ring_buffer` and its `input` alias. The core owns the portable mapping. Each binary compiles its own Windows module tree. |
| [`win.rs`](../src/platform/win.rs), [`state.rs`](../src/platform/win/state.rs), [`app.rs`](../src/app.rs) | The UI thread owns one main window. An HWND selects its thread-local owner. Short, checked borrows grant access to `AppState`. Reentrant painting reads copied brush handles and theme when available. |
| [`keyboard.rs`](../src/platform/win/keyboard.rs), [`mouse.rs`](../src/platform/win/mouse.rs), [`secure_input.rs`](../src/platform/win/secure_input.rs) | Low-level hooks classify events, block text in password fields and fields of unknown status and invalidate stale input. Decoding uses [`layout_decode.rs`](../src/input/layout_decode.rs) and keyboard tables. |
| [`ring_buffer.rs`](../src/input/ring_buffer.rs) and [`input_journal.rs`](../src/input_journal.rs) | The process-local journal owns runs, caret, suffix, capture validity, foreground snapshots and the physical edit counter. The binary adapter exposes operations to conversion code. |
| [`runtime.rs`](../src/platform/win/runtime.rs) and [`intent.rs`](../src/platform/win/intent.rs) | The window dispatches queued commands. A single worker handles external conversions. Providers and input delivery run outside the window-state borrow. |
| [`multilang.rs`](../src/domain/text/multilang.rs), [`ranking.rs`](../src/domain/text/ranking.rs), [`model_cache.rs`](../src/domain/text/model_cache.rs) | Workers return candidate plans and load local language evidence. The caller decides whether the result still belongs to the field. |
| [`convert.rs`](../src/domain/text/convert.rs), [`last_word.rs`](../src/domain/text/last_word.rs), [`conversion/input.rs`](../src/conversion/input.rs) | Selection and journal commands prepare separate payloads. The input adapter builds the batch and checks delivery. The journal owner decides whether to commit or restore. |

### Startup and window lifetime

The single-instance guard spans the message loop. A second launch requests
activation of the existing window. During `WM_CREATE`, controls and startup
settings are prepared before the mouse and keyboard hooks are installed.
Failure to initialize controls or either hook aborts window creation. The
window detaches its state before cleanup. An outer callback can finish using
its existing owner, and later callbacks cannot acquire it. Exit destroys the
window. Minimize and Close hide it. Theme repaint, popup menus and destruction
run outside mutable access to the settings form.

Autostart is the per-user `RustSwitcher` value under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. Startup attempts to
migrate the old Startup-folder shortcut. If migration or reading fails, the
checkbox is disabled and the other features can start. Changes to this
checkbox take effect immediately. `--autostart` forces a hidden launch.
Otherwise `start_minimized` in the startup snapshot determines visibility.

## Configuration

[`config.rs`](../src/config.rs) reads TOML from a file with the historical
name `config.json`. [`app_identity.rs`](../src/app_identity.rs) selects
`%APPDATA%\RustSwitcher\config.json` for release and
`%APPDATA%\RustSwitcherDebug\config.json` with debug assertions.
Autostart and the current paused/running state are independent of this file.

A minimal legacy profile is valid TOML.

```toml
delay_ms = 100
```

An explicit removal of the default Last Sequence binding looks like this.

```toml
delay_ms = 100
disabled_sequences = ["hotkey_convert_last_sequence_sequence"]
```

- A missing file gets a complete default profile. Creation never replaces a
  concurrent winner. The reader loads the winning file. A missing key in an
  existing legacy profile follows its own Serde default.
- `delay_ms` is retained for compatibility. Apply writes the legacy value
  of 100. Conversion ignores this setting and has no fixed sleep. New profiles use
  `start_minimized = false`, `theme_dark = false`, `smarter_hotkeys_enabled = false`
  and `autoconvert_feature_enabled = true`. AutoConvert starts paused.
- The five manual and toggle slots have legacy `hotkey_*` values with `mods` and
  `vk`, plus corresponding `*_sequence` values. Smart slots use sequences.
  `first`, `second` and `third` carry `mods`, `mods_vks` and optional `vk`.
  `max_gap_ms` limits the interval between consecutive chords.
- Four omitted fields inherit a nonempty legacy default. `disabled_sequences`
  records explicit removal of `hotkey_convert_last_sequence_sequence`,
  `smart_hotkey_convert_last_word_sequence`,
  `smart_hotkey_convert_last_sequence_sequence` or
  `smart_hotkey_convert_selection_sequence`. Unknown names and a named sequence
  also present in the file are invalid. Older binaries may restore these defaults.
- Startup uses one snapshot. On read or decode failure it reports temporary
  defaults and leaves the existing file intact. A decoded profile with
  conflicting gestures remains editable with bindings suppressed.
- **Apply** validates the form, writes a complete profile using a same-directory
  temporary file and atomic replacement, then updates runtime and controls.
  It can replace an unreadable profile. **Cancel** reloads a validated profile.
  A failed reload leaves the draft and active settings unchanged. A successful
  Apply or Cancel clears queued actions and resets AutoConvert to paused.
- **Change theme** in the tray validates the saved profile and updates only its
  `theme_dark` value before changing the checkbox and visible theme. Pending
  edits to other fields survive. TOML formatting and comments can change.
  Failed writes leave the previous theme in place. See [storage limits](release.md).

## Actions and behavior

### Gesture recognition and execution

A new profile shares double Left Shift between Last Word and Selection.
Double Left Alt runs Last Sequence, double Right Ctrl toggles AutoConvert
and Caps Lock switches layouts. Smart Word and Smart Selection share triple
Left Shift. Smart Sequence uses triple Left Alt. Smart gestures are optional.
Backspace or Delete clears a focused binding. Apply saves it.

[`keyboard/sequence.rs`](../src/platform/win/keyboard/sequence.rs) advances all
active slots before choosing a completed match. Longer matches win, then
side-specific modifiers and shorter applicable gaps. The slot order resolves
ties. `mods_vks = 0` accepts either side. Releasing one side keeps an aggregate
modifier set while the other side is down. Single chords ignore the gap for
equality. Only a viable longer prefix delays dispatch, for at most 325 ms.
An unbound key or a timer failure cancels the pending gesture. An old timer cannot prematurely
finish a newer gesture.

[`hotkeys.rs`](../src/input/hotkeys.rs) uses `RegisterHotKey` for legacy slots
without a sequence. It releases old slots before registering new ones.
A failed slot is reported and stays inactive. Later slots are still attempted.
Apply retries. A `WM_HOTKEY` must match the registered ID, modifiers and key.
Saving the file and acquiring an OS shortcut are separate operations.

A gesture keeps the foreground window, focused control, thread, process and
physical edit generation. The first available event for a system shortcut
is `WM_HOTKEY`. Hook gestures and delimiter events enqueue directly. One
`WM_APP_RUN_RUNTIME_COMMAND` dispatches one item in FIFO order. Failure to
post cancels the unsignalled queue. A new gesture can schedule a fresh wake.
The UI queue and external conversion queue each accept eight pending items.
A full queue rejects the new command. Pause and the built-in Edit stay on the
UI thread. The external worker waits up to 150 ms for modifiers to be released.
The built-in Edit cancels immediately if a modifier is still held.

The 800 ms lifetime for a conversion starts at recognition, including any
prefix wait. The first chord still determines its target and edit generation.
A new edit, missing or different field, Apply or session lock cancels pending
text work. Pausing also cancels outstanding automatic conversions. Each
conversion edits a private journal copy. Publication requires the same field
and generation. A Word command followed by Sequence can use the updated
journal without a physical edit. A late worker result cannot send input on its own.

### Selection and shared gestures

[`selection_probe.rs`](../src/domain/text/selection_probe.rs) checks native
Edit controls via Win32 messages and other external controls via UI Automation.
The application's own standard Edit can be queried on its UI thread.
External capture and validation use a bounded worker with a 200 ms request
timeout. A native message has a 50 ms timeout. A blocked provider can keep
the worker busy. There is no clipboard or synthetic Copy step.

A single-line selection may contain up to 512 characters. Before replacement
the caller verifies the target, range and text again. `Absent` covers no
selection and explicitly unsupported UIA text patterns. It permits the next
shared action. `Blocked` covers unreadable, stale, oversized or ambiguous
results and stops fallback. A selection that was found but cannot be converted
also stops fallback.

A shared shortcut tries Selection, then Last Word, then Switch Layout, skipping
unbound actions. Smart Selection can share with Smart Last Word.
The password check uses the native password style and a separate UI Automation
worker with a 25 ms request budget. A positive native style bypasses the worker.
A confirmed password field or an `Unknown` result clears the active journal,
cached text and decoder composition. Both block text commands. Even a shared
Switch Layout goes directly to the layout request. Pause remains available.
See [privacy limits](../PRIVACY.md).

### Journal and planning

The journal holds up to 4,096 characters. A dropped prefix, pending dead key
or missed input can prevent a replacement. A continuous focus identity
tolerates caret movement. Returning after a gap requires the cached field and
caret signature within the two-minute cache lifetime. An edit with unknown
focus invalidates potentially affected snapshots. The cache holds up to eight
inactive journals. A timer checks expiry every 15 seconds. Two minutes of idle
time, mouse clicks, scrolling and a session lock notification clear the active
and cached journals. Windows may delay or fail to deliver a notification.
After a missed key, capture resumes at a known physical word boundary.

[`layout_list.rs`](../src/platform/win/layout_list.rs) reads HKLs in Windows
order. [`layouts.rs`](../src/platform/win/layouts.rs) filters null handles,
legacy IMEs and duplicates for conversion. The decoder applies its own
preparation policy. Switch Layout cycles the raw order and posts
`WM_INPUTLANGCHANGEREQUEST` to the captured focus control. For external
controls the worker checks the input thread's layout for up to 50 ms.
An unconfirmed change never causes another text replacement.

| Policy | Decision |
| --- | --- |
| Manual | Translate physical key positions. With a known source and ambiguous evidence, take the next usable layout. A letter selection can predate the current layout, so the planner considers multiple sources. |
| Smart | Compare translations with the original in installed languages. Preserve a plausible original. |
| Automatic | Apply stricter ranking and minimum word length after whitespace or punctuation immediately following a non-space character. The feature must be available, running and the token eligible. |

An input group with an unavailable source cancels the entire native plan.
For Smart and Automatic, a source group or candidate beyond the 512-character
scoring budget also cancels it. Manual journal commands can convert longer
groups. The final group, including a preserved group, determines the target
layout. The ordered supported HKLs are checked again before sending.
The portable EN/RU mapping remains a compatibility path for explicit
non-native runs. Windows capture retains the full HKL.

Ranking uses local n-gram models. English and Russian are embedded. Additional
files are checked against the local catalog by size and SHA-256. A failed
lookup can be retried after five minutes. The application does not fetch models.
See [keyboard language support](../README.md#keyboard-languages).

### Delivery and recovery

The command checks its target before using journal data. Immediately before
`SendInput` it reserves the affected history so that a racing keystroke cannot
extend the old suffix. A rejected batch releases this reservation. Replacement and
selection restoration use one batch. Own injected events bypass the hook.
A rejected or cancelled journal edit can restore the original payload only
while it still belongs to the same target. A short write invalidates the
affected history and never retries the replacement. If Shift-down was
accepted without its release, a separate key-up is attempted. A complete
journal batch updates the private copy once before requesting layout activation.
A lost publication discards only the history still owned by that delivery.
Acceptance of events cannot confirm the final text, caret or HKL in the
receiving application. Focus can still change after the last check.

## Tray icon

Single click toggles visibility after a short timer. Double click toggles
AutoConvert when enabled. The context menu also offers theme and Exit.
The window owns one snapshot of icon and tooltip. Resource 2 indicates
active conversion. Resource 1 indicates pause or a disabled feature. The
tooltip includes the last command outcome, elapsed time and session counters
without field names or typed text.
A balloon updates notification fields without assigning an icon. If the
Shell rejects that update, the owner can restore the current snapshot before
one retry. Destruction removes the snapshot and the icon.

## Notifications and errors

[`error_notifier.rs`](../src/platform/ui/error_notifier.rs) queues UI errors
for `WM_APP_ERROR`. If posting fails it forwards the new error directly to
[`notify.rs`](../src/platform/ui/notify.rs). That queue suppresses rapid
duplicates, retains at most 256 items and drains up to 32 at a time through
`WM_APP_NOTIFY`. [`backend.rs`](../src/platform/ui/notify/backend.rs) hands
them to the notification worker. Tray toggles can call the balloon path
directly. A final Shell failure is logged where tracing is active. There is
no modal fallback or guarantee that Windows displays the notification.

## Logging

Current behavior:
- Tracing initialization exists for development only.
- When enabled, logs go to stderr.
- By default, release builds do not install any tracing subscriber.

How it is gated:
- Tracing initialization is guarded by debug assertions.
- The intended way to enable logs during development is to build and run with feature debug-tracing and use RUST_LOG.

## Known issues (current behavior)

- Autostart depends on the Registry value pointing to the current executable path,
  so relocating the executable breaks autostart until it is re-enabled in the UI.
