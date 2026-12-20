//! Mutex locking without `unwrap`.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks `mutex`, even when a thread panicked while holding it. minikv code
/// does not panic with a lock held, and each of its locks guards values that
/// every holder leaves consistent before it can fail.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
