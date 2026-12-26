//! Removing a destination while others may be about to use it: it is marked first, so that
//! nothing new starts to use it, and looked at again after that.

use super::{Context, Outcome, Remove, program, registry, unused};
use crate::{
    destinations,
    enrolled::{self, Enrolled},
    jobs,
    operation_lock::OperationLock,
};
use std::{
    fs::{self, OpenOptions},
    path::Path,
};

type Res<T> = Result<T, String>;

fn open(path: &Path) -> Res<OperationLock> {
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path)
        })
        .map(OperationLock::of)
        .map_err(|e| format!("Cannot open the lock of this destination: {e}"))
}

/// Keeps a destination from being removed until the file is dropped.
pub(crate) fn hold(id: &str) -> Res<OperationLock> {
    hold_at(&enrolled::hold_path(id), id, Enrolled::load)
}

fn hold_at(path: &Path, id: &str, now: impl Fn() -> Res<Enrolled>) -> Res<OperationLock> {
    let file = open(path)?;
    if file.try_lock_shared().is_err() {
        now()?.in_use(id)?;
        return Err(
            "This destination is in use by another step. Try again in a few minutes.".into(),
        );
    }
    // Its removal marks it before it takes the lock.
    now()?.in_use(id)?;
    Ok(file)
}

fn alone(path: &Path) -> Res<OperationLock> {
    let file = open(path)?;
    file.try_lock().map_err(|_| {
        "A copy or a restore is using this destination. Wait until it finishes, then try again."
    })?;
    Ok(file)
}

/// Marks a destination, checks that nobody uses it, and only then lets `down` take it away.
/// `down` gets the task with the revision that the mark made.
pub(super) fn retire(
    ctx: &mut Context,
    task: &Remove,
    down: impl FnOnce(&mut Context, &Remove) -> Res<Outcome>,
) -> Res<Outcome> {
    registry::find(&registry::read()?, &task.id).ok_or("It is no longer in the list.")?;
    let marked = Remove {
        revision: registry::mark(&task.revision, &task.id, &task.confirm)?,
        ..task.clone()
    };
    let removed = (|| {
        let _alone = alone(&enrolled::hold_path(&task.id))?;
        program::destination_unused(&registry::read()?, &task.id)?;
        for name in destinations::names(&task.id)? {
            jobs::without_destination(&name, || Ok(()))?;
        }
        let again = marked.clone();
        ctx.unused = Some(Box::new(move || unused(&again)));
        down(ctx, &marked)
    })();
    removed.map_err(
        |error| match registry::unmark(&marked.revision, &task.revision, &task.id) {
            Ok(()) => error,
            Err(left) => format!("{error} {left}"),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;

    #[test]
    fn a_destination_is_either_in_use_or_being_removed() {
        let temp = TempDir::new("retire-hold");
        let path = temp.join("run/dst-0a1b2c3d.lock");
        let id = "dst-0a1b2c3d";
        let free = || Ok(Enrolled::default());
        let marked = || {
            Ok(Enrolled {
                removing: [id.to_string()].into(),
                ..Enrolled::default()
            })
        };
        // The user came first.
        let copy = hold_at(&path, id, free).unwrap();
        let restore = hold_at(&path, id, free).unwrap();
        assert!(
            alone(&path)
                .unwrap_err()
                .contains("is using this destination")
        );
        drop((copy, restore));
        // The removal came first, before and after it has the lock.
        let error = hold_at(&path, id, marked).unwrap_err();
        assert!(error.contains("is being removed"), "{error}");
        let removal = alone(&path).unwrap();
        assert!(
            hold_at(&path, id, marked)
                .unwrap_err()
                .contains("is being removed")
        );
        assert!(
            hold_at(&path, id, free)
                .unwrap_err()
                .contains("another step")
        );
        drop(removal);
        drop(hold_at(&path, id, free).unwrap());
    }
}
