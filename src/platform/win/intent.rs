//! Bind input to the field and journal revision that completed the gesture.
use std::{
    cell::Cell,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

use crate::{
    app::{HotkeySequenceValues, QueuedCommand, RuntimeCommand, TriggerStamp},
    domain::text::FocusTarget,
    input::ring_buffer,
};

pub(super) const QUEUE_LIMIT: usize = 8;
pub(super) const COMMAND_LIFETIME: Duration = Duration::from_millis(800);
const MODIFIER_TIMEOUT: Duration = Duration::from_millis(150);

static AUTO_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn cancel_autoconvert() {
    AUTO_EPOCH.fetch_add(1, Ordering::AcqRel);
}

#[derive(Clone, Copy)]
struct Active {
    stamp: TriggerStamp,
    auto_epoch: Option<u64>,
}

impl Active {
    fn is_current(self) -> bool {
        self.auto_epoch
            .is_none_or(|epoch| epoch == AUTO_EPOCH.load(Ordering::Acquire))
            && self.stamp.is_current()
    }
}

thread_local! {
    static ACTIVE: Cell<Option<Active>> = const { Cell::new(None) };
    static SUBMITTED: Cell<bool> = const { Cell::new(false) };
    static OUTCOME: Cell<&'static str> = const { Cell::new("No change") };
}

pub(crate) fn is_current() -> bool {
    ACTIVE.get().is_some_and(Active::is_current)
}

/// Only a non-text layout request can continue after clearing a protected field.
pub(super) fn allow_layout_after_clear(generation: u64) {
    if let Some(mut active) = ACTIVE.get() {
        active.stamp.generation = generation;
        ACTIVE.set(Some(active));
    }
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
    queued: QueuedCommand,
    keys: HotkeySequenceValues,
    auto_epoch: Option<u64>,
}

impl Job {
    pub(super) fn new(queued: QueuedCommand, keys: HotkeySequenceValues) -> Self {
        let auto_epoch = (queued.command == RuntimeCommand::AutoconvertLastWord)
            .then(|| AUTO_EPOCH.load(Ordering::Acquire));
        Self {
            queued,
            keys,
            auto_epoch,
        }
    }

    fn run(self) {
        let context = Active {
            stamp: self.queued.stamp,
            auto_epoch: self.auto_epoch,
        };
        let issued = context.stamp.issued.unwrap_or_else(Instant::now);
        SUBMITTED.set(false);
        note("Expired or focus changed");
        let _receipt = Receipt(issued);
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
            if context
                .stamp
                .target
                .is_some_and(FocusTarget::is_own_native_edit)
            {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        ACTIVE.set(Some(context));
        note("No change");
        let published = ring_buffer::with_conversion_snapshot(context.stamp.generation, || {
            if !context.is_current() {
                return false;
            }
            super::runtime::execute(self.queued, &self.keys);
            context.is_current()
        });
        ACTIVE.set(None);
        if !published && OUTCOME.get() == "No change" {
            note("Context changed");
        }
        super::layouts::confirm_layout();
        tracing::trace!(
            elapsed_us = issued.elapsed().as_micros() as u64,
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
        .stamp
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
