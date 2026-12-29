//! Tells when the system goes from light to dark or back. The terminal
//! says what it looks like then: many follow the system, some do not.
//!
//! Elsewhere than on macOS nothing tells; there the terminal is asked when
//! it gets the focus.

use std::sync::{Mutex, PoisonError};

type Told = Box<dyn Fn() + Send>;

static TOLD: Mutex<Option<Told>> = Mutex::new(None);

/// Calls `changed` each time while the program runs in [`beside`].
pub fn watch(changed: impl Fn() + Send + 'static) {
    *TOLD.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(changed));
}

#[cfg(not(target_os = "macos"))]
pub fn beside<T: Send>(run: impl FnOnce() -> T + Send) -> T {
    run()
}

/// Runs `run` in a thread of its own, because macOS tells of the change
/// only to the main thread, which has to wait for it in the way of macOS.
#[cfg(target_os = "macos")]
pub fn beside<T: Send>(run: impl FnOnce() -> T + Send) -> T {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use core_foundation_sys::runloop::{CFRunLoopGetMain, CFRunLoopRun, CFRunLoopStop};

    /// Ends the wait of the main thread, also when `run` panics.
    struct End<'a>(&'a AtomicBool);
    impl Drop for End<'_> {
        fn drop(&mut self) {
            // A loop that has not begun yet cannot be stopped.
            while self.0.load(Ordering::Acquire) {
                // SAFETY: the main loop lives as long as the program.
                unsafe { CFRunLoopStop(CFRunLoopGetMain()) };
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    // SAFETY: only asks which thread this is.
    if unsafe { libc::pthread_main_np() } != 1 {
        return run();
    }
    observe();
    let waits = AtomicBool::new(true);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| {
            let _end = End(&waits);
            run()
        });
        // SAFETY: this is the main thread, whose loop nothing else runs.
        unsafe { CFRunLoopRun() };
        waits.store(false, Ordering::Release);
        match running.join() {
            Ok(done) => done,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

#[cfg(target_os = "macos")]
fn observe() {
    use core_foundation_sys::base::{CFRelease, kCFAllocatorDefault};
    use core_foundation_sys::dictionary::CFDictionaryRef;
    use core_foundation_sys::notification_center::{
        CFNotificationCenterAddObserver, CFNotificationCenterGetDistributedCenter,
        CFNotificationCenterRef, CFNotificationName,
        CFNotificationSuspensionBehaviorDeliverImmediately,
    };
    use core_foundation_sys::string::{CFStringCreateWithCString, kCFStringEncodingUTF8};
    use std::ffi::c_void;

    extern "C" fn tell(
        _center: CFNotificationCenterRef,
        _observer: *mut c_void,
        _name: CFNotificationName,
        _object: *const c_void,
        _info: CFDictionaryRef,
    ) {
        let told = TOLD.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(changed) = told.as_ref() {
            changed();
        }
    }

    // SAFETY: the center copies the name, and `tell` uses no pointer.
    unsafe {
        let name = CFStringCreateWithCString(
            kCFAllocatorDefault,
            c"AppleInterfaceThemeChangedNotification".as_ptr(),
            kCFStringEncodingUTF8,
        );
        CFNotificationCenterAddObserver(
            CFNotificationCenterGetDistributedCenter(),
            (&raw const TOLD).cast(),
            tell,
            name,
            std::ptr::null(),
            CFNotificationSuspensionBehaviorDeliverImmediately,
        );
        CFRelease(name.cast());
    }
}
