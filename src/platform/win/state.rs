//! One main window per UI thread. Keep an owner alive across synchronous Win32
//! callbacks, but never hand out another reference during a mutable borrow.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use windows::Win32::{
    Foundation::HWND,
    Graphics::Gdi::{DeleteObject, HBRUSH, HGDIOBJ},
};

use crate::app::AppState;

struct WindowState(AppState);

impl Drop for WindowState {
    fn drop(&mut self) {
        let state = &self.0;
        for handle in [
            state.font.0,
            state.dark_brush_window_bg.0,
            state.dark_brush_control_bg.0,
            state.dark_brush_edit_bg.0,
        ] {
            if !handle.is_null() {
                // Only the owning window creates these brushes and font.
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(handle));
                }
            }
        }
    }
}

type Owner = Rc<RefCell<WindowState>>;

thread_local! {
    static WAKE: Cell<Option<HWND>> = const { Cell::new(None) };
    static WINDOW: RefCell<Option<(HWND, Owner)>> = const { RefCell::new(None) };
}

fn owner(hwnd: HWND) -> Option<Owner> {
    WINDOW.with_borrow(|slot| {
        let (handle, state) = slot.as_ref()?;
        (*handle == hwnd).then(|| Rc::clone(state))
    })
}

pub(super) fn attach(hwnd: HWND) -> bool {
    WINDOW.with_borrow_mut(|slot| {
        if slot.is_some() {
            return false;
        }
        *slot = Some((
            hwnd,
            Rc::new(RefCell::new(WindowState(AppState::default()))),
        ));
        true
    })
}

/// Detach first. A reentrant close cannot free an outer callback's borrowed state.
pub(super) fn detach(hwnd: HWND) -> bool {
    let removed = WINDOW.with_borrow_mut(|slot| slot.take_if(|(handle, _)| *handle == hwnd));
    if removed.is_some() {
        WAKE.set(None);
    }
    removed.is_some()
}

// A nested message pump may consume our only wake while the outer handler
// owns the state. Re-arm once when the outermost borrow ends.
pub(super) fn defer_wake(hwnd: HWND) {
    if owner(hwnd).is_some() {
        WAKE.set(Some(hwnd));
    }
}

pub(crate) fn with_state_mut<R>(hwnd: HWND, f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    let owner = owner(hwnd)?;
    let mut state = owner.try_borrow_mut().ok()?;
    let output = f(&mut state.0);
    if WAKE.get() == Some(hwnd) {
        WAKE.set(None);
        state.0.runtime_command_posted = false;
        super::runtime::wake(hwnd, &mut state.0);
    }
    Some(output)
}

pub(crate) fn with_state_mut_do(hwnd: HWND, f: impl FnOnce(&mut AppState)) {
    with_state_mut(hwnd, f);
}

pub(crate) fn with_state<R>(hwnd: HWND, f: impl FnOnce(&AppState) -> R) -> Option<R> {
    let owner = owner(hwnd)?;
    let state = owner.try_borrow().ok()?;
    let output = f(&state.0);
    drop(state);
    if WAKE.get() == Some(hwnd) {
        with_state_mut_do(hwnd, |_| {});
    }
    Some(output)
}

#[derive(Clone, Copy)]
pub(crate) struct PaintState {
    pub current_theme_dark: bool,
    pub dark_brush_window_bg: HBRUSH,
    pub dark_brush_control_bg: HBRUSH,
    pub dark_brush_edit_bg: HBRUSH,
}

pub(crate) fn paint_state(hwnd: HWND) -> Option<PaintState> {
    with_state(hwnd, |s| PaintState {
        current_theme_dark: s.current_theme_dark,
        dark_brush_window_bg: s.dark_brush_window_bg,
        dark_brush_control_bg: s.dark_brush_control_bg,
        dark_brush_edit_bg: s.dark_brush_edit_bg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_wake_is_settled_after_the_outer_access() {
        let hwnd = HWND(std::ptr::dangling_mut());
        assert!(attach(hwnd));
        with_state_mut_do(hwnd, |s| {
            s.runtime_command_posted = true;
            super::super::runtime::process_next(hwnd);
            assert!(s.runtime_command_posted);
        });
        assert_eq!(with_state(hwnd, |s| s.runtime_command_posted), Some(false));
        assert!(detach(hwnd));
    }

    #[test]
    fn reentrant_dispatch_cannot_alias_or_free_a_live_borrow() {
        let hwnd = HWND(std::ptr::dangling_mut());
        assert!(attach(hwnd));
        assert!(!attach(hwnd));
        assert!(paint_state(HWND::default()).is_none());
        let reached = with_state_mut(hwnd, |s| {
            assert!(with_state_mut(hwnd, |_| ()).is_none());
            assert!(paint_state(hwnd).is_none());
            s.current_theme_dark = true;
        });
        assert!(reached.is_some());
        assert!(paint_state(hwnd).is_some_and(|s| s.current_theme_dark));
        with_state_mut_do(hwnd, |s| {
            assert!(detach(hwnd));
            assert!(paint_state(hwnd).is_none());
            assert!(s.current_theme_dark);
        });
        assert!(!detach(hwnd));
        assert!(with_state_mut(hwnd, |_| ()).is_none());
    }
}
