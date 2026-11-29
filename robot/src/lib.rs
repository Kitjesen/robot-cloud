pub mod control;

use std::sync::{Mutex, MutexGuard};

/// Locks a `std::sync::Mutex`, recovering the guard if a previous holder panicked.
///
/// The teleop pending map is shared with the reader task; propagating poison would make every
/// later control command panic, so the guard is recovered instead.
pub(crate) fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
