//! What a Mac app does whose window may be closed while it runs: put the window
//! away, and answer what the system asks of the app outside it, to quit (Cmd+Q,
//! Quit in the menu or the Dock) and to show itself again (a click on its Dock
//! icon, or opening it while it runs).
//!
//! AppKit asks the application's delegate, which is winit's. winit 0.30 has no
//! way to answer for it and none to replace it, so the two methods are added to
//! its class, as Slint adds one of its own.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use anyhow::{Context, ensure};
use block2::RcBlock;
use objc2::ffi::class_addMethod;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationTerminateReply, NSWindowDidExitFullScreenNotification,
};
use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSNotificationCenter};
use ownplayer_desktop_window::AppWindow;
use slint::platform::WindowEvent;
use slint::{CloseRequestResponse, ComponentHandle};

/// `kAEQuitReason`: what the system says why with, when it is the system that
/// ends the app, to log out, restart or shut down.
const QUIT_REASON: u32 = u32::from_be_bytes(*b"why?");

struct Handlers {
    quit: Box<dyn Fn()>,
    reopen: Box<dyn Fn()>,
}

thread_local! {
    static HANDLERS: RefCell<Option<Handlers>> = const { RefCell::new(None) };
}

/// Closing the window hides it. A window in full screen has a space of its own,
/// which would stay behind, black: it leaves full screen first, and is hidden
/// once that is over.
pub fn put_away_on_close(window: &AppWindow) {
    let closing = Rc::new(Cell::new(false));
    let (weak, closed) = (window.as_weak(), closing.clone());
    window.window().on_close_requested(move || {
        let Some(window) = weak
            .upgrade()
            .filter(|window| window.window().is_fullscreen())
        else {
            return CloseRequestResponse::HideWindow;
        };
        closed.set(true);
        window.window().set_fullscreen(false);
        CloseRequestResponse::KeepWindowShown
    });
    let weak = window.as_weak();
    let left_full_screen = RcBlock::new(move |_| {
        if closing.take() {
            // In the event loop, once winit has heard of it too.
            let _ = weak.upgrade_in_event_loop(|window| {
                let _ = window.hide();
            });
        }
    });
    // SAFETY: AppKit posts it on the main thread, where the block runs, since
    // no queue is named. The center keeps the block for as long as the app runs.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSWindowDidExitFullScreenNotification),
            None,
            None,
            &left_full_screen,
        );
    }
}

/// From now on `quit` hears that the user asks the app to quit, which it does
/// not do by itself any more, and `reopen` that its window is asked for while
/// it has none on screen. To be called on the main thread, once Slint has made
/// its window.
pub fn handle_app_requests(
    quit: impl Fn() + 'static,
    reopen: impl Fn() + 'static,
) -> anyhow::Result<()> {
    HANDLERS.set(Some(Handlers {
        quit: Box::new(quit),
        reopen: Box::new(reopen),
    }));
    let class =
        AnyClass::get(c"WinitApplicationDelegate").context("winit has no application delegate")?;
    // SAFETY: the functions have the signatures of the two methods of
    // NSApplicationDelegate, which the type encodings repeat.
    unsafe {
        add_method(
            class,
            sel!(applicationShouldTerminate:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(
                    *mut AnyObject,
                    Sel,
                    *mut AnyObject,
                ) -> NSApplicationTerminateReply,
                Imp,
            >(should_terminate),
            c"Q@:@",
        )?;
        add_method(
            class,
            sel!(applicationShouldHandleReopen:hasVisibleWindows:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool,
                Imp,
            >(should_handle_reopen),
            c"B@:@B",
        )?;
    }
    Ok(())
}

/// # Safety
///
/// `method` must be what `types` says, and what AppKit calls `selector` with.
unsafe fn add_method(
    class: &AnyClass,
    selector: Sel,
    method: Imp,
    types: &std::ffi::CStr,
) -> anyhow::Result<()> {
    let class = std::ptr::from_ref(class).cast_mut();
    // SAFETY: the caller's promise; the class is registered and never freed.
    let added = unsafe { class_addMethod(class, selector, method, types.as_ptr()) };
    ensure!(added.as_bool(), "winit answers {selector} itself");
    Ok(())
}

/// Finish showing the window: fit what is drawn into it, and bring the app in
/// front of the others.
pub fn after_showing(window: &AppWindow) {
    // The window may have another size than when it was closed, for having left
    // full screen or for a display that is gone. OpenGL does not take in the size
    // of a window that is not on screen, and Slint does not tell it again: the
    // picture would be drawn in the old one, and come out garbled.
    let window = window.window();
    let size = window.size().to_logical(window.scale_factor());
    if let Err(error) = window.dispatch_event_with_result(WindowEvent::Resized { size }) {
        log::warn!("Cannot fit the picture to the window: {error}");
    }
    window.request_redraw();
    if let Some(main_thread) = MainThreadMarker::new() {
        // What replaces it on macOS 14 only asks, and may be refused.
        #[allow(deprecated)]
        NSApplication::sharedApplication(main_thread).activateIgnoringOtherApps(true);
    }
}

/// What Cmd+Q does, for the test driver.
#[cfg(feature = "test-driver")]
pub fn press_quit() {
    if let Some(main_thread) = MainThreadMarker::new() {
        NSApplication::sharedApplication(main_thread).terminate(None);
    }
}

unsafe extern "C-unwind" fn should_terminate(
    _delegate: *mut AnyObject,
    _selector: Sel,
    _app: *mut AnyObject,
) -> NSApplicationTerminateReply {
    // Any other answer would stop the logout.
    if system_is_ending() {
        return NSApplicationTerminateReply::TerminateNow;
    }
    HANDLERS.with_borrow(|handlers| {
        if let Some(handlers) = handlers {
            (handlers.quit)();
        }
    });
    // AppKit would end the process at once. The app leaves its event loop
    // instead, and ends what it has open first.
    NSApplicationTerminateReply::TerminateCancel
}

unsafe extern "C-unwind" fn should_handle_reopen(
    _delegate: *mut AnyObject,
    _selector: Sel,
    _app: *mut AnyObject,
    has_visible_windows: Bool,
) -> Bool {
    if !has_visible_windows.as_bool() {
        HANDLERS.with_borrow(|handlers| {
            if let Some(handlers) = handlers {
                (handlers.reopen)();
            }
        });
    }
    Bool::YES
}

/// Whether the app is asked to quit because the user logs out, restarts the Mac
/// or shuts it down.
fn system_is_ending() -> bool {
    let Some(event) = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent() else {
        // Cmd+Q, or Quit in the menu.
        return false;
    };
    // SAFETY: it takes a four-character code and answers with a descriptor or
    // nil.
    let reason: Option<Retained<NSAppleEventDescriptor>> =
        unsafe { msg_send![&*event, attributeDescriptorForKeyword: QUIT_REASON] };
    reason.is_some()
}
