//! What an app whose window may be closed while it runs owes Windows: to end
//! when the session does, and to let a second launch bring its window forward.

use std::ffi::c_void;

use anyhow::ensure;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, SetForegroundWindow, WM_ENDSESSION,
};

const SUBCLASS_ID: usize = 1;

/// End the app when Windows says that it has to: the user logs out or shuts
/// down, or an installer needs its files. An installer follows with the message
/// of the close button, which only puts the window away. To be called on the
/// thread of the window, whose handle this is.
pub fn end_with_session(window: *mut c_void) -> anyhow::Result<()> {
    // SAFETY: a window of this thread, and a procedure that lives as long as
    // the program.
    let added = unsafe { SetWindowSubclass(HWND(window), Some(on_message), SUBCLASS_ID, 0) };
    ensure!(added.as_bool(), "cannot follow the window's messages");
    Ok(())
}

unsafe extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    // Zero: another app has stopped the logout.
    if message == WM_ENDSESSION && wparam.0 != 0 {
        log::info!("Windows ends the app");
        let _ = slint::quit_event_loop();
    }
    // SAFETY: the message as it came.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

/// Put the window in front of the others. Showing it does that only when it was
/// hidden.
pub fn to_front(window: *mut c_void) {
    // SAFETY: takes any handle, and refuses what is no window.
    if !unsafe { SetForegroundWindow(HWND(window)) }.as_bool() {
        log::warn!("Windows keeps the window behind the others");
    }
}

/// Let the app that runs take the foreground, which Windows has given to this
/// launch: without it, its window would open behind the others.
pub fn give_foreground_away() {
    // SAFETY: takes a number.
    if let Err(error) = unsafe { AllowSetForegroundWindow(ASFW_ANY) } {
        log::warn!("The app that runs may stay behind other windows: {error}");
    }
}
