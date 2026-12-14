//! Lock helpers shared across the engine.

use std::sync::{Mutex, MutexGuard};

/// Locks a [`Mutex`] under the engine's poisoning policy.
///
/// A poisoned mutex means a thread panicked while it held the guard, so the
/// protected data may be half-updated. The engine treats that as fatal for the
/// run: it panics here and does not grade or report from state it cannot trust.
/// Keeping the policy in one method means changing it is a one-line edit.
pub(crate) trait LockExt<T> {
    fn locked(&self) -> MutexGuard<'_, T>;
}

impl<T> LockExt<T> for Mutex<T> {
    fn locked(&self) -> MutexGuard<'_, T> {
        self.lock().expect("mutex poisoned: a thread panicked while holding this lock")
    }
}
