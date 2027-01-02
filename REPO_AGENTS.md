# AGENTS.md

This file provides guidance to WARP (warp.dev) when working with code in this repository.

## Overview

Rust Switcher is a native Win32 application for Windows 11. It converts recent
input and selections across installed keyboard layouts. The portable core also
provides the EN/RU mapping. See the [implementation specification](docs/spec.md).

## Build Commands

This project requires **Rust nightly** (specified in `rust-toolchain.toml`) and **MSVC toolchain**.

```powershell
# Development build with debug tracing
cargo +nightly build --features debug-tracing

# Release build
cargo +nightly build --release --locked

# Run tests
cargo +nightly test --locked

# Format check
cargo +nightly fmt --check

# Clippy (mirrors CI)
cargo +nightly clippy --all-targets --all-features -- -D warnings
```

### Bacon (recommended for development)

The project uses `bacon` for a fast development loop. Run `bacon` and use keybindings:
- `d` — dev-long: fmt check, clippy, debug build, run app
- `r` — release-long: fmt check, clippy, release build, run app
- `t` — test-long: fmt check, clippy, run tests
- `p` — dushnota: maximum strictness clippy (includes `clippy::pedantic`)

### Enable logging

```powershell
$env:RUST_LOG="trace"
cargo +nightly run -F debug-tracing
```

## Communication

- Use English for progress updates, implementation notes, code comments, test names, and technical reasoning summaries.
- Use Russian for final user-facing responses.

## Code Style Requirements

### Strict Clippy Lints

The codebase enforces strict linting. These are **denied** (will fail CI):
- `clippy::unwrap_used` — use `ok()`, `map()`, `?` operator, or explicit error handling
- `clippy::expect_used` — same as above
- `clippy::todo`, `clippy::unimplemented` — no TODO/unimplemented macros in committed code
- `clippy::dbg_macro` — no debug macros

Exception: Tests (in `src/tests/`) allow `unwrap_used` and `expect_used`.

### Formatting

Configured in `rustfmt.toml`:
- `imports_granularity = "Crate"` — group imports by crate
- `group_imports = "StdExternalCrate"` — std first, then external, then local

## Architecture

### Module Structure

- `src/main.rs` and `src/main_debug.rs` include `src/main_body.rs`. The entry
  point owns single-instance startup. `src/lib.rs` exposes the portable core
  and journal API independently of the two Windows binaries.
- `src/platform/win.rs` coordinates the main window. The `win/` modules own
  window lifetime, hooks, gesture recognition, command dispatch, layout access
  and the tray. `src/platform/ui/` owns controls, painting and notifications.
- `src/input/ring_buffer.rs` owns the recent-input journal. `src/input_journal.rs`
  adapts it to commands. `src/input/layout_decode.rs` handles keyboard decoding.
- `src/domain/text/` owns selection probing, journal commands, multilingual
  planning and model ranking. `src/conversion/input.rs` owns input batches.
- `src/config.rs` handles profile I/O and `src/config/config_validator.rs`
  validates active bindings. `src/input/hotkeys.rs` tracks OS registrations.

### Key Patterns

- Use scoped state access in `win/state.rs`. Finish mutable access before
  repaint, popup menus, destruction or waiting for providers. The UI thread
  owns command execution. Carry the original target through deferred work.
- Register only system bindings without hook sequences. Preserve the difference
  between absent selections and blocked probes. A worker must never inject
  input on its own. Verify journal recovery on interrupted or partial delivery.
- Profiles are TOML at `%APPDATA%\RustSwitcher\config.json` or
  `%APPDATA%\RustSwitcherDebug\config.json`. Preserve explicit removals and
  validate a saved profile before patching one field. Apply replaces the form.
- Use the UI error queue and metadata-only tracing. Tray delivery is best effort.
  See [actions and recovery](docs/spec.md#actions-and-behavior) and the
  [Windows test plan](docs/windows-11-manual-test-plan.md).

## Testing

Tests live in `src/tests/` and alongside their modules. Run a single test with

```powershell
cargo +nightly test test_name -- --nocapture
```

Test modules cover: config I/O, config validation, hotkey formatting, keyboard sequences, character mapping invariants, ring buffer.

## Agent Workflow Requirements

When making changes in this repository, always:

- Use isolated task workspaces: parallel execution in a single working directory is forbidden.
- Mandatory model: **1 task = 1 branch = 1 worktree = 1 pull request**.
- Create a dedicated `git worktree` for each task before editing files.
- Run edits, checks, commits, and pushes only from the assigned task worktree.
- Keep the primary checkout for sync and integration only (`fetch`, `pull`, `merge`, worktree create/remove).
- Remove task worktrees after merge and delete task branches when appropriate.
- Run formatting, linting, build, and tests before reporting results:
  - `cargo +nightly fmt --check`
  - `cargo +nightly clippy --all-targets --all-features -- -D warnings`
  - `cargo +nightly build --features debug-tracing`
  - `cargo +nightly test --locked`
- Address and fix any findings from these checks before finalizing work.

## Rust Build Isolation

When multiple task worktrees run concurrently, keep Rust build outputs isolated per worktree:

```powershell
$env:CARGO_TARGET_DIR = ".target"
```

Do not share a common `CARGO_TARGET_DIR` across concurrent task worktrees.

## Git Workflow

- Do not push directly to `main`.
- Always create a feature branch (recommended prefix: `codex/`).
- `git push` must target the current feature branch only (never `main`).
- Open a Pull Request to `main`.
- Before `git push`/`gh pr create`, run local checks:
  - `cargo +nightly fmt --check`
  - `cargo +nightly clippy --all-targets --all-features -- -D warnings`
  - `cargo +nightly build --features debug-tracing`
  - `cargo +nightly test --locked`
  - `actionlint -color`
  - `zizmor --min-severity medium .`
- After creating/updating a PR, monitor checks and follow up:
  - `gh pr checks <PR_NUMBER> --watch`
  - then re-check after delay: `Start-Sleep -Seconds 300; gh pr checks <PR_NUMBER>`
- Merge only through PR after required checks pass.
- Use `gh` CLI for PR creation and branch-protection operations when available.
