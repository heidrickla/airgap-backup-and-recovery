//! An operation ends when its guard drops, even if a concurrent fork still
//! holds a descriptor for the same open file until exec.
use std::fs::{File, TryLockError};

#[must_use = "keep the guard until the operation has finished"]
pub(crate) struct OperationLock(File);

impl OperationLock {
    pub(crate) fn acquire(file: File, busy: &str) -> Result<Self, String> {
        file.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => busy.to_owned(),
            TryLockError::Error(error) => format!("Cannot acquire operation lock ({error})"),
        })?;
        Ok(Self(file))
    }

    #[cfg(test)]
    pub(crate) fn inherited_descriptor(&self) -> File {
        self.0.try_clone().unwrap()
    }
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
