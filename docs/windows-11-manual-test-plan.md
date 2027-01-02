# Windows 11 manual test plan

Run this plan against the locally built release executable from the reviewed source tree. Record
the Git commit, `Cargo.lock` SHA-256, executable SHA-256, Windows build, application version, and
result for every tested application. Do not use an upstream release executable.

## Preconditions

1. Build with `scripts/build-release.ps1` from the repository root.
2. Confirm AutoConvert starts paused.
3. If debug-output inspection is required, build a separate debug binary with `debug-tracing`; do
   not substitute its keyboard-hook behavior for release acceptance.
4. Use non-sensitive synthetic text only.

Test at minimum in:

- Notepad;
- Chrome or Edge;
- Telegram Desktop;
- VS Code;
- Microsoft Word, if available.

## Existing conversion behavior

For each application, record the exact before/after text and pass/fail. These checks characterize
the existing behavior; they do not authorize changing Last Word, Last Sequence, Selection,
direction selection, or fallback behavior.

### Last Word

1. Type `ghbdtn` and invoke Last Word (default: double Left Shift).
2. Repeat with `Ghbdtn` and `GHBDTN`.
3. Repeat Russian-layout examples `руддщ`, `Руддщ`, and `РУДДЩ`.
4. Record caret, selection, layout, and resulting text after each action.

### Last Sequence

Type each input and invoke Last Sequence (default: double Left Alt):

```text
ghbdtn rfr ltkf
Ghbdtn rfr ltkf
GHBDTN RFR LTKF
```

Record the complete result and whether whitespace, punctuation, case, and caret position are
preserved.

### Selection

1. Enter `ghbdtn rfr ltkf`.
2. Select the full string.
3. Invoke Selection (default: double Left Shift).
4. Record the complete result, the final selection, caret position, and keyboard layout.

### AutoConvert

1. Enable AutoConvert from the tray or with the default double Right Ctrl sequence.
2. Verify its current normal behavior with synthetic RU/EN mistypes.
3. Disable it and verify no automatic conversion occurs.
4. Re-enable it with the hotkey and confirm the toggle still works.
5. Confirm feature settings and hotkeys persist after restart.

### Hotkey conflicts

1. Verify every configured action still fires once.
2. Verify the existing shared Last Word/Selection default follows the current priority rules.
3. Verify no new conflict warning appears after loading and saving unchanged settings.
4. Do not combine Selection and Last Sequence as part of this test.

## Password and secure fields

Use the unique synthetic value below; never use a real password:

```text
SecureTest-48291
```

Test at least:

- an HTML `<input type="password">` in Chrome or Edge;
- a standard Win32 password Edit control, when available;
- a browser login/password field.

For each field:

1. Enable AutoConvert.
2. Type the synthetic value and delimiters that would normally trigger AutoConvert.
3. Invoke Last Word, Last Sequence, Selection, Smart variants if enabled, and the AutoConvert
   toggle.
4. Leave the secure field and focus a normal text field.
5. Invoke Last Word and Last Sequence again.
6. Confirm the secure value was not converted, restored, inserted, or selected.
7. Search captured debug output for the exact synthetic value; it must be absent.
8. Search `%APPDATA%\RustSwitcher\config.json` and
   `%APPDATA%\RustSwitcherDebug\config.json`, if present; the value must be absent.
9. Confirm Switch Layout and the AutoConvert toggle still work in the secure field without
   converting text.

For a control with unknown protection status, verify ordinary typing still
works, the tray reports the refusal and no text is captured or replaced.
Repeat in two browser fields sharing a window. Check for lost first letters
and ensure a delayed conversion cannot affect the second field.

## Command latency and cancellation

Measure from the final key release to visible text and language changes
separately. Compare double Shift and Alt with Smarter hotkeys off and on.
Check continued typing, a click during conversion, held modifiers, a slow
editor and session lock. A cancelled request must never run later.
Check the next letter as well as the tray status. An accepted input batch
alone does not prove that the editor applied it.

## Clipboard

1. Put a recognizable synthetic value in the clipboard.
2. Run Last Word, Last Sequence, and Selection conversions.
3. Paste afterward and confirm the original clipboard value is unchanged.
4. Confirm normal Ctrl+V clears the prior journal context instead of importing clipboard contents.

## Runtime network observation

Start the reviewed release executable and identify its PID. During ordinary typing, every
conversion action, AutoConvert enable/disable, settings save, and autostart toggle, run:

```powershell
Get-NetTCPConnection -OwningProcess <PID> -ErrorAction SilentlyContinue
```

Expected result: no TCP connection owned by the process. Optionally corroborate with TCPView,
Process Explorer, or Resource Monitor. Record the observation interval and tool; a point-in-time
observation is supporting evidence, not proof of permanent network absence.

## Storage, autostart, and privilege checks

1. Save settings and confirm only the documented config path changes.
2. Enable autostart and confirm only
   `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\RustSwitcher` is created or updated.
3. Disable autostart and confirm that value is removed.
4. Confirm the process runs without elevation and does not display a UAC prompt.
5. Confirm no service, Scheduled Task, driver, HKLM Run value, or executable in a temporary/system
   directory is created.

## Acceptance record

For each test record `Pass`, `Fail`, or `Not tested`. A source audit or automated unit test must not
be recorded as manual Windows acceptance. Any failed password-field case blocks release use in
that application until it is understood.

## Architecture regression checks

Use a disposable Windows desktop and a fresh test profile. Keep the results
separate for debug synthetic input and physical input in the release build.
Only run the hosted All and Pair fixtures in their designated environment.

| Setup and action | Expected observation |
| --- | --- |
| Start visibly and hidden. Deny the test account access to its test Run setting. Repeat after restoring access. | The unavailable checkbox is disabled and the rest of the window works. The next launch can read the setting. |
| In two Edit controls, change focus after the first or second Shift, while a command is queued and while a test provider delays its response. Repeat with a mouse click and a new token after an AutoConvert delimiter. | A gesture started in A cannot edit B. The newer token stays intact. A rapid Word then Sequence in A still works. |
| Assign the same shortcut to Selection, Last Word and Switch Layout. Try a selection, no selection, a blocked probe and a password Edit. Repeat with two installed layouts. | A selection wins, an absent selection permits the word, a blocked probe stops fallback. Password input allows only a layout request. Record actual HKL separately from request success. |
| Disable each default sequence and restart. Try a conflicting saved profile, then malformed TOML. Exercise Cancel and tray theme changes. | Disabled slots stay empty. Conflicting gestures do not run. Failed reads leave the file bytes intact. Apply can replace the profile after correction. |
| Have a helper window hold one legacy system shortcut. Apply, test later slots, release the shortcut and Apply again. | The unavailable action is named. Independent slots work. One press after retry runs the recovered action once. |
| Repaint during Apply and Cancel, open and close the tray menu, toggle AutoConvert, raise an error balloon and exit with a notification pending. | No recursive mutable access or failed close. The active icon stays green until pause. No orphan icon remains. |

### Timing a controlled provider

Run the following opt-in diagnostic with US keyboard tables on Windows.
It creates its own hidden Edit controls and uses `ElementFromHandle`.
No keyboard hook, real typing or access to the user's focused control is needed.

```powershell
cargo +nightly test --locked --bin rust-switcher measure_hidden_edit_security_stages -- --ignored --nocapture --test-threads=1
```

Compare 20 first visits and 80 repeat visits per case. Record median, p95,
maximum, failures and skips for Win32 style inspection, COM setup, element
lookup, password property, direct keyboard-table translation and total time.
Each sample creates a new MTA client. The application reuses its client.
The measurement excludes worker queueing and the 25 ms request limit.
The four cases are ordinary Edit, password Edit, a 10 ms property delay and a
missing property result. A positive native password style must bypass UIA and
decoding. Keep the output in ignored local logs.

To measure the full hook on a disposable desktop, use the same event count
and field changes with the actual focused provider. Time hook entry to return,
focus lookup and decoder queue separately. Record missed first keys, late
delivery and whether subsequent keys reach the hook. Log counts and durations
only. A hidden-control result cannot establish hook latency in an editor.
