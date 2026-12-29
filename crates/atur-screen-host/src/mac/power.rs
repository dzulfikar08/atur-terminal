//! Turns the display on for a viewer and keeps it on while someone watches.
//!
//! A locked Mac turns its display off within seconds, and a display that is
//! off has no picture to capture.
#![allow(
    unsafe_code,
    reason = "IOKit has no safe bindings in the dependency tree"
)]

use std::thread;
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::string::{CFString, CFStringRef};

/// How often the viewer counts as activity: well below the half minute after
/// which a locked Mac turns its display off.
const RENEW: Duration = Duration::from_secs(10);
/// How long a display may take to turn on.
const WAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WAKE_POLL: Duration = Duration::from_millis(50);
const ACTIVITY: &str = "Atur Terminal screen viewer";

const USER_ACTIVE_LOCAL: u32 = 0;
const NULL_ASSERTION: u32 = 0;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        name: CFStringRef,
        user_type: u32,
        assertion: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion: u32) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayIsAsleep(display: u32) -> u32;
}

fn display_asleep() -> bool {
    // SAFETY: plain value queries.
    unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 }
}

/// Keeps the display on until dropped, as long as [`Self::renew`] is called.
#[derive(Debug)]
pub struct KeepAwake {
    assertion: u32,
    declared: Instant,
}

impl KeepAwake {
    /// Turns the display on when it is off, and waits until it is.
    #[must_use]
    pub fn start() -> Self {
        let mut awake = Self {
            assertion: NULL_ASSERTION,
            declared: Instant::now(),
        };
        awake.declare();
        let deadline = Instant::now() + WAKE_TIMEOUT;
        while display_asleep() {
            if Instant::now() >= deadline {
                log::warn!("the display did not turn on");
                break;
            }
            thread::sleep(WAKE_POLL);
        }
        awake
    }

    /// Call this regularly: it renews the activity when it is due.
    pub fn renew(&mut self) {
        if self.declared.elapsed() >= RENEW {
            self.declare();
        }
    }

    fn declare(&mut self) {
        self.declared = Instant::now();
        let name = CFString::from_static_string(ACTIVITY);
        // SAFETY: `name` outlives the call and `assertion` is valid for writes;
        // the system renews the assertion it names, or stores a new one.
        let result = unsafe {
            IOPMAssertionDeclareUserActivity(
                name.as_concrete_TypeRef(),
                USER_ACTIVE_LOCAL,
                &raw mut self.assertion,
            )
        };
        if result != 0 {
            log::warn!("cannot keep the display on: error {result:#x}");
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        if self.assertion != NULL_ASSERTION {
            // SAFETY: the assertion was made by this process.
            unsafe { IOPMAssertionRelease(self.assertion) };
        }
    }
}
