//! Every lock on a file that keeps two operations apart, here and between programs.
//!
//! The lock belongs to the open file, not to the program. A child that another thread is just
//! starting has a copy of that file until it runs its own program, so closing ours would leave
//! the lock taken for a moment. This guard gives it back itself. `clippy.toml` refuses the plain
//! methods of `File`.
use std::{
    fs::{File, TryLockError},
    io,
    ops::Deref,
};

/// An open file that may be locked. The lock goes with the value.
#[derive(Debug)]
#[must_use = "keep the guard until the operation has finished"]
pub(crate) struct OperationLock(File);

// Neither program needs each of them.
#[allow(dead_code, clippy::disallowed_methods)]
impl OperationLock {
    /// Not locked yet.
    pub(crate) fn of(file: File) -> Self {
        Self(file)
    }

    pub(crate) fn acquire(file: File, busy: &str) -> Result<Self, String> {
        let lock = Self::of(file);
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => busy.to_owned(),
            TryLockError::Error(error) => format!("Cannot acquire operation lock ({error})"),
        })?;
        Ok(lock)
    }

    pub(crate) fn lock(&self) -> io::Result<()> {
        self.0.lock()
    }

    pub(crate) fn lock_shared(&self) -> io::Result<()> {
        self.0.lock_shared()
    }

    pub(crate) fn try_lock(&self) -> Result<(), TryLockError> {
        self.0.try_lock()
    }

    pub(crate) fn try_lock_shared(&self) -> Result<(), TryLockError> {
        self.0.try_lock_shared()
    }

    /// What a child has of it until it runs its own program.
    #[cfg(test)]
    pub(crate) fn inherited_descriptor(&self) -> File {
        self.0.try_clone().unwrap()
    }
}

impl Deref for OperationLock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    #[test]
    fn a_lock_ends_with_its_guard_while_a_child_still_has_the_file() {
        let dir = TempDir::new("operation-lock");
        let open = || OperationLock::of(File::create(dir.join("lock")).unwrap());
        for shared in [false, true] {
            let first = open();
            if shared {
                first.lock_shared().unwrap();
            } else {
                first.lock().unwrap();
            }
            let child = first.inherited_descriptor();
            assert!(open().try_lock().is_err());
            drop(first);
            open().try_lock().unwrap();
            drop(child);
        }
    }
}
