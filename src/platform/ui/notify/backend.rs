use std::sync::{OnceLock, mpsc};

use windows::Win32::Foundation::HWND;

use super::{Notification, NotifyKind};

#[derive(Clone)]
struct Job {
    hwnd_value: isize,
    n: Notification,
}

fn sender() -> Option<&'static mpsc::SyncSender<Job>> {
    static TX: OnceLock<Option<mpsc::SyncSender<Job>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Job>(32);
        std::thread::Builder::new()
            .name("rust-switcher-notify-worker".to_owned())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let hwnd = hwnd_from_value(job.hwnd_value);
                    present_one(hwnd, &job.n);
                }
            })
            .ok()?;
        Some(tx)
    })
    .as_ref()
}

fn hwnd_to_value(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

fn hwnd_from_value(v: isize) -> HWND {
    HWND(v as *mut std::ffi::c_void)
}

fn present_one(hwnd: HWND, n: &Notification) {
    match n.kind {
        NotifyKind::Info => {
            let _ = crate::platform::win::tray::balloon_info(hwnd, &n.title, &n.text);
        }
        NotifyKind::Error => {
            let _ = crate::platform::win::tray::balloon_error(hwnd, &n.title, &n.text);
        }
        NotifyKind::Roar => {
            let _ = crate::platform::win::tray::balloon_info(hwnd, &n.title, &n.text);
        }
    }
}

pub(super) fn on_wm_app_notify(hwnd: HWND) {
    let tx = sender();
    let hwnd_value = hwnd_to_value(hwnd);
    for n in super::drain_for_worker() {
        let job = Job { hwnd_value, n };
        if let Some(tx) = tx {
            if let Err(error) = tx.try_send(job) {
                tracing::warn!("notification queue unavailable");
                if let mpsc::TrySendError::Disconnected(job) = error {
                    present_one(hwnd, &job.n);
                }
            }
        } else {
            present_one(hwnd, &job.n);
        }
    }

    super::repost_if_needed(hwnd);
}
