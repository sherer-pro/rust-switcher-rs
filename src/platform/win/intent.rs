//! Bind input to the field and journal revision that completed the gesture.
use std::{
    cell::Cell,
    sync::{
        Mutex, OnceLock,
        mpsc::{SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

use crate::{app::RuntimeCommand, domain::text::selection_probe::FocusTarget, input::ring_buffer};

pub(super) const QUEUE_LIMIT: usize = 8;
const COMMAND_LIFETIME: Duration = Duration::from_millis(800);
const MODIFIER_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy)]
pub(crate) struct InputContext {
    target: Option<FocusTarget>,
    revision: u64,
    issued: Instant,
}

impl InputContext {
    pub(crate) fn capture() -> Self {
        Self {
            target: FocusTarget::capture(),
            revision: ring_buffer::revision(),
            issued: Instant::now(),
        }
    }

    pub(crate) fn is_current(self) -> bool {
        self.issued.elapsed() < COMMAND_LIFETIME
            && self.revision == ring_buffer::revision()
            && self.target.is_some_and(FocusTarget::is_current)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct QueuedCommand {
    pub(crate) command: RuntimeCommand,
    pub(crate) context: InputContext,
}

impl QueuedCommand {
    pub(crate) fn new(command: RuntimeCommand) -> Self {
        Self {
            command,
            context: InputContext::capture(),
        }
    }
}

thread_local! {
    static ACTIVE: Cell<Option<InputContext>> = const { Cell::new(None) };
    static SUBMITTED: Cell<bool> = const { Cell::new(false) };
    static OUTCOME: Cell<&'static str> = const { Cell::new("No change") };
}

pub(crate) fn is_current() -> bool {
    ACTIVE.get().is_some_and(InputContext::is_current)
}

pub(crate) fn submitted() {
    note("Input sent");
    SUBMITTED.set(true);
}

pub(crate) fn note(outcome: &'static str) {
    OUTCOME.set(outcome);
}

#[derive(Default)]
struct Summary {
    commands: u64,
    sent: u64,
    last: &'static str,
    elapsed_ms: u128,
}

static SUMMARY: OnceLock<Mutex<Summary>> = OnceLock::new();

pub(super) fn tooltip() -> Option<String> {
    let stats = SUMMARY.get()?.lock().ok()?;
    Some(format!(
        "{} ({} ms) · {} sent / {} commands",
        stats.last, stats.elapsed_ms, stats.sent, stats.commands
    ))
}

struct Receipt(Instant);
impl Drop for Receipt {
    fn drop(&mut self) {
        if let Ok(mut stats) = SUMMARY.get_or_init(Mutex::default).lock() {
            stats.commands += 1;
            stats.sent += u64::from(SUBMITTED.get());
            stats.last = OUTCOME.get();
            stats.elapsed_ms = self.0.elapsed().as_millis();
        }
        if let Some(hwnd) = super::keyboard::main_hwnd() {
            if OUTCOME.get() == "Partial input" {
                crate::platform::ui::notify::push_error(
                    hwnd,
                    "Rust Switcher",
                    "Windows accepted only part of the replacement. Check the text before continuing.",
                );
            }
            let _ = unsafe {
                super::PostMessageW(
                    Some(hwnd),
                    super::WM_APP_COMMAND_RESULT,
                    super::WPARAM(0),
                    super::LPARAM(0),
                )
            };
        }
    }
}

pub(crate) fn modifiers_released() -> bool {
    [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .all(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } >= 0)
}

/// No mutable UI state or Win32 objects are shared with the command thread.
pub(super) struct Job {
    pub queued: QueuedCommand,
    pub try_selection: bool,
    pub try_word: bool,
}

impl Job {
    fn run(self) {
        let context = self.queued.context;
        SUBMITTED.set(false);
        note("Expired or focus changed");
        let _receipt = Receipt(context.issued);
        if !context.is_current() {
            return;
        }
        let started = Instant::now();
        note("Modifier held");
        while !modifiers_released() {
            if started.elapsed() >= MODIFIER_TIMEOUT || !context.is_current() {
                return;
            }
            // Only the background thread waits. The playground uses its UI thread.
            if context.target.is_some_and(FocusTarget::is_own_native_edit) {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        ACTIVE.set(Some(context));
        note("No change");
        let published = ring_buffer::with_conversion_snapshot(context.revision, || {
            if !context.is_current() {
                return false;
            }
            super::execute_conversion(&self);
            context.is_current()
        });
        ACTIVE.set(None);
        if !published && OUTCOME.get() == "No change" {
            note("Context changed");
        }
        if SUBMITTED.get() && !published {
            // Input raced with an already submitted batch. Never reuse a stale suffix.
            ring_buffer::clear_secure_input_data();
        }
        super::layouts::confirm_layout();
        tracing::trace!(
            elapsed_us = context.issued.elapsed().as_micros() as u64,
            processing_us = started.elapsed().as_micros() as u64,
            submitted = SUBMITTED.get(),
            published,
            "command finished"
        );
    }
}

pub(super) fn dispatch(job: Job) {
    if job
        .queued
        .context
        .target
        .is_some_and(FocusTarget::is_own_native_edit)
    {
        job.run();
        return;
    }
    static SENDER: OnceLock<Option<SyncSender<Job>>> = OnceLock::new();
    let sender = SENDER.get_or_init(|| {
        let (sender, receiver) = sync_channel::<Job>(QUEUE_LIMIT);
        thread::Builder::new()
            .name("conversion".into())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    job.run();
                }
            })
            .ok()?;
        Some(sender)
    });
    if sender
        .as_ref()
        .is_none_or(|sender| sender.try_send(job).is_err())
    {
        if let Some(hwnd) = super::keyboard::main_hwnd() {
            crate::platform::ui::notify::push_error(
                hwnd,
                "Rust Switcher",
                "Conversion is busy. The command was cancelled.",
            );
        }
        tracing::warn!("conversion queue unavailable");
    }
}
