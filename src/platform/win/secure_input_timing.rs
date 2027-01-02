//! Opt-in direct provider timings for comparison with the synchronous baseline.
//! Each sample creates a fresh MTA client. The application reuses the client on
//! its bounded worker, so these numbers do not measure hook latency or timeouts.
//! Never install a hook, query focus, send keys, or inspect a control's text.
//! The total excludes hook dispatch, the journal and the decoder's worker queue.

use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{LPARAM, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PostThreadMessageW,
            WINDOW_EX_STYLE, WINDOW_STYLE, WM_QUIT,
        },
    },
    core::{PCWSTR, w},
};

use super::*;
use crate::layout_tables::{Composition, KeyboardTables, Translation};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Case {
    Edit,
    Password,
    Delayed,
    Failed,
}

const CASES: [Case; 4] = [Case::Edit, Case::Password, Case::Delayed, Case::Failed];
const ROUNDS: usize = 20;
const WARM_PASSES: usize = 4;
const DELAY: Duration = Duration::from_millis(10);

// Keep the window owner pumping messages while UIA runs on the test thread.
// Only numeric handles cross the thread boundary. No COM objects are shared.
fn own_controls(sender: mpsc::SyncSender<(u32, Vec<usize>)>) -> windows::core::Result<()> {
    let mut handles = Vec::new();
    for _ in 0..ROUNDS {
        for case in CASES {
            let style = if case == Case::Password {
                ES_PASSWORD.cast_unsigned()
            } else {
                0
            };
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("Edit"),
                    PCWSTR::null(),
                    WINDOW_STYLE(style),
                    0,
                    0,
                    100,
                    24,
                    None,
                    None,
                    None,
                    None,
                )
            }?;
            handles.push(hwnd.0 as usize);
        }
    }
    if sender
        .send((unsafe { GetCurrentThreadId() }, handles.clone()))
        .is_ok()
    {
        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            unsafe { DispatchMessageW(&msg) };
        }
    }
    for handle in handles {
        unsafe { DestroyWindow(HWND(handle as *mut _)) }?;
    }
    Ok(())
}

#[derive(Default)]
struct Stage {
    samples: Vec<Duration>,
    errors: usize,
}

impl Stage {
    fn measure<T>(&mut self, probe: impl FnOnce() -> Option<T>) -> Option<T> {
        let start = Instant::now();
        let result = probe();
        self.samples.push(start.elapsed());
        self.errors += usize::from(result.is_none());
        result
    }

    fn summary(&mut self, count: usize) -> String {
        self.samples.sort_unstable();
        let n = self.samples.len();
        if n == 0 {
            return format!("-/-/-:0:{count}");
        }
        let us = |percent: usize| {
            self.samples[(n * percent).div_ceil(100) - 1].as_secs_f64() * 1_000_000.0
        };
        format!(
            "{:.1}/{:.1}/{:.1}:{}:{}",
            us(50),
            us(95),
            us(100),
            self.errors,
            count - n
        )
    }
}

#[derive(Default)]
struct Series {
    total: Stage,
    win32: Stage,
    com: Stage,
    element: Stage,
    property: Stage,
    decode: Stage,
}

impl Series {
    fn sample(&mut self, case: Case, hwnd: HWND, table: &KeyboardTables) {
        let start = Instant::now();
        let native = self.win32.measure(|| win32_password_state(hwnd));
        let status = detect_with(native, || {
            let context = self.com.measure(automation_context)?;
            let element = self
                .element
                .measure(|| unsafe { context.client.ElementFromHandle(hwnd) }.ok())?;
            self.property.measure(|| {
                match case {
                    Case::Delayed => thread::sleep(DELAY),
                    Case::Failed => return None,
                    _ => {}
                }
                unsafe { element.CurrentIsPassword() }
                    .ok()
                    .map(|value| value.as_bool())
            })
        });
        let allowed = should_record_input(status);
        if allowed && case != Case::Password {
            self.decode.measure(|| {
                let result = table.translate(0x41, 0x1e, &[0; 256], &mut Composition::default());
                matches!(result, Some(Translation::Text(text)) if !text.is_empty()).then_some(())
            });
        }
        self.total.samples.push(start.elapsed());
        self.total.errors += usize::from(allowed == (case == Case::Password));
    }

    fn report(&mut self, phase: &str, case: Case) {
        let count = self.total.samples.len();
        eprintln!(
            "{phase} {case:?} n={count} total={} win32={} com={} element={} property={} decode={}",
            self.total.summary(count),
            self.win32.summary(count),
            self.com.summary(count),
            self.element.summary(count),
            self.property.summary(count),
            self.decode.summary(count),
        );
    }
}

#[test]
#[ignore = "opt-in isolated hidden-control timings, requires an installed US keyboard"]
fn measure_hidden_edit_security_stages() -> windows::core::Result<()> {
    let table = KeyboardTables::load(0x0409_0409).expect("US keyboard tables unavailable");
    let (sender, receiver) = mpsc::sync_channel(1);
    let owner = thread::spawn(move || own_controls(sender));
    let (thread_id, controls) = receiver.recv().expect("could not create hidden controls");
    let mut results: [[Series; CASES.len()]; 2] = Default::default();
    // Cold means the first probe of a fresh handle, warm means later probes of
    // that handle in this process. Each sample follows a change of control.
    for group in controls.as_chunks::<{ CASES.len() }>().0 {
        for pass in 0..=WARM_PASSES {
            for (index, case) in CASES.into_iter().enumerate() {
                let hwnd = HWND(group[index] as *mut _);
                results[usize::from(pass > 0)][index].sample(case, hwnd, &table);
            }
        }
    }
    unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }?;
    owner.join().expect("hidden control owner terminated")?;

    eprintln!("Microseconds p50/p95/max:errors:skipped, total errors are unexpected decisions");
    for (phase, row) in ["cold", "warm"].into_iter().zip(&mut results) {
        for (case, series) in CASES.into_iter().zip(row) {
            series.report(phase, case);
        }
    }
    for row in results {
        for (case, series) in CASES.into_iter().zip(row) {
            let count = series.total.samples.len();
            assert_eq!(series.total.errors, 0);
            assert_eq!(series.win32.errors, 0);
            if case == Case::Password {
                assert!(series.com.samples.is_empty() && series.decode.samples.is_empty());
            } else {
                assert_eq!(series.property.samples.len(), count, "UIA setup failed");
                assert_eq!(
                    series.property.errors,
                    if case == Case::Failed { count } else { 0 }
                );
                assert_eq!(series.decode.samples.len(), count);
                assert_eq!(series.decode.errors, 0);
            }
        }
    }
    Ok(())
}
