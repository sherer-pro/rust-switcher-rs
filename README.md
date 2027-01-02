# Rust Switcher

![Screenshot](assets/screenshots/overview.png)

Rust Switcher is a Windows 11 utility that converts text between your installed keyboard layouts.

It was created as an open-source alternative to Punto Switcher and Caramba
Switcher with a clear privacy requirement: keyboard input stays on your device.
**No telemetry, no usage analytics, and no input uploads.** Text conversion and
language scoring happen on your computer. English and Russian models are bundled;
other languages can use existing verified local models. This fork has no runtime
network access or self-updater.

## Features

- Convert selected text using keyboard layouts configured in Windows
- Convert the last typed sequence via a hotkey ("smart" conversion also handles selection)
- Auto-convert the last word while typing (can be disabled in Settings; runtime toggle starts paused)
- Automatically discover added and removed Windows layouts, including variants of the same language
- Read verified local language models on demand, without downloads
- Tray icon and quick actions menu
- Light and dark UI themes
- Settings are saved to a config file
- Autostart

## Requirements

- Windows 11
- Rust nightly (see `rust-toolchain.toml`)
- MSVC toolchain (Visual Studio 2022 Build Tools)

## Install

### Build this fork locally

```powershell
cargo +nightly build --release --locked
```

Use the resulting `target\release\rust-switcher.exe`. An upstream release or
`cargo install rust-switcher` installs upstream behavior rather than this fork's
security changes.

### Updating

Updates are manual: review source changes, build this fork, exit Rust Switcher,
and replace its executable. The application does not check for or install updates.

## Configuration

Settings use TOML at `%APPDATA%\RustSwitcher\config.json`. Debug builds
use `%APPDATA%\RustSwitcherDebug\config.json`. Apply saves the whole form.
Cancel reloads the saved profile if it passes validation. A tray theme change
updates the saved theme without saving other pending edits.

Default hotkey sequences:

* Convert last word: double tap Left Shift
* Convert last sequence: double tap Left Alt
* Convert selection: double tap Left Shift
* Autoconvert toggle: double tap Right Ctrl
* Switch layout: CapsLock

To remove a binding, focus its hotkey field, press Backspace or Delete and
choose Apply. The [profile format](docs/spec.md#configuration) records explicit
removals separately where older profiles supplied defaults. Older binaries
can re-enable those shortcuts. If a legacy Windows hotkey is busy, free it
and press Apply to retry.

For immediate double taps, leave **Smarter hotkeys** off or assign Smart
actions to different keys. A double tap that also starts a triple tap waits
up to 325 ms for the third tap. Disabling Smart actions keeps their assignments.
There is no fixed delay before conversion. Typing more text or clicking before
a pending replacement cancels it.

Hover over the tray icon for the last command status and elapsed time. The
counter tracks text batches accepted by Windows. Check the editor for the
actual text and the input language, especially after a partial replacement.

## Keyboard languages

Add or remove keyboard layouts in Windows. Rust Switcher uses that list directly;
there is no separate language list to maintain in the application. Changes are
picked up when the next conversion is requested, without restarting Rust Switcher.

Conversions use the physical key positions and the corresponding Windows layout
drivers. This preserves distinctions such as QWERTY, QWERTZ, AZERTY, and variants
sharing a language. Shift, Caps Lock, AltGr, and ordinary dead-key combinations
use the character and accent tables supplied by the installed keyboard driver.
Composition is tracked inside Rust Switcher. Legacy IME registrations and
unsupported keyboard-table formats are rejected; a transformation that cannot
be completed is left unchanged. Modern TSF composition and custom text services
are unsupported: a foreground keyboard-layout handle alone does not reliably
identify their composition state.
Custom keyboard drivers need a locally verifiable embedded or Windows catalog
signature to be loaded.

With several layouts installed, local character n-gram models rank possible
results. The model catalog covers 75 languages; only models relevant to installed
layouts are requested. English and Russian work immediately offline. Additional
models are read in the background from existing local files under
`%LOCALAPPDATA%\RustSwitcher\models\<model-hash>\<language>.fst`.
Their expected size and SHA-256 are verified before use. Missing or invalid models
are unavailable; no files are downloaded or written to the model cache.

With a known source layout, an explicit conversion can fall back to the next
usable Windows layout when language evidence is ambiguous or unavailable.
A selection with an unknown source may remain unchanged.
Smart conversion and AutoConvert leave text unchanged when evidence is insufficient.
Unavailable models do not block keyboard input; existing valid models remain usable.

The recent-input journal holds up to 4,096 characters. A conversion that would
include a prefix already dropped from the journal is rejected as a whole. Selecting
text uses a separate path with a 512-character, single-line limit. Smart and
automatic commands skip a conversion if a layout group or candidate exceeds
the 512-character scoring limit. Manual journal commands can use longer groups.

## Privacy

**Your input stays on your device.** Rust Switcher processes keyboard input
and selected text locally and does not collect telemetry or usage analytics.
It does not upload typed text, selections, input history, or preferences to
the developer or third parties.

Recent input is held temporarily in memory to support conversion; preferences
are saved locally. Password fields and fields with unknown protection status clear the journal and its cache,
and block journaling and text conversion. The [privacy policy](PRIVACY.md) explains
detection limits, retention, clipboard behavior, and metadata-only development logging.

Pausing or disabling AutoConvert leaves keyboard tracking and manual hotkeys
running. To stop all processing, right-click the tray icon and choose **Exit**;
closing the settings window only hides it.

## Development

Security and privacy properties are documented in [`docs/security.md`](docs/security.md). Windows
acceptance checks are listed in
[`docs/windows-11-manual-test-plan.md`](docs/windows-11-manual-test-plan.md).

To build a local release from the reviewed source tree and print its SHA-256, run from the
repository root:

```powershell
.\scripts\build-release.ps1
```

Do not treat an upstream release executable as the production binary for a reviewed fork.

This project includes a ready-to-use `bacon.toml` for a fast development loop.

### Bacon hotkeys (from `bacon.toml`)

* `d` dev-long
* `r` release-long
* `t` test-long
* `p` dushnota

What these jobs do:

* dev-long: fmt check, clippy, build (with debug tracing), run the app
* release-long: fmt check, clippy, release build, run the app
* test-long: fmt check, clippy, run tests
* dushnota: strict clippy

## Logging (development only)

```powershell
$env:RUST_LOG="trace"
cargo +nightly run -F debug-tracing
```

## License

MIT

## Локальные результаты и графы

Отчёты, captures и результаты прогонов
хранятся локально в игнорируемых каталогах. Не добавляйте их в Git, включая
`git add -f`. Исходники, необходимые тестовые данные и эталоны остаются в Git.
После нового клонирования создайте граф штатной командой проекта перед его
использованием; наличие сохранённого графа в истории Git не требуется.
