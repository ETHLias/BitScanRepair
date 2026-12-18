//! Free vs. Pro edition.
//!
//! The free edition keeps up to two copies of a pool live at the same time
//! (two drives connected). A pool may have more drives, used in turn: unplug
//! one, connect another, and it is brought up to date. Pro keeps three or
//! more copies live at the same time.

use std::sync::atomic::{AtomicBool, Ordering};

/// Copies (drives) of a pool live at the same time in the free edition.
pub const FREE_MAX_COPIES: usize = 2;

static PRO: AtomicBool = AtomicBool::new(false);

/// True when a valid Pro license is active in this process.
pub fn is_pro() -> bool {
    PRO.load(Ordering::Relaxed)
}

/// Set by the Pro license check at startup.
pub fn set_pro(on: bool) {
    PRO.store(on, Ordering::Relaxed);
}

/// Most drives of a pool connected and used at the same time in the running edition.
pub fn max_copies() -> usize {
    if is_pro() {
        usize::MAX
    } else {
        FREE_MAX_COPIES
    }
}

pub fn name() -> &'static str {
    if is_pro() {
        "Pro"
    } else {
        "Free"
    }
}
