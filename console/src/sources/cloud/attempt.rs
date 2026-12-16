use crate::sources::Res;
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub(super) struct Attempt {
    intent: PathBuf,
    identity: PathBuf,
}

impl Attempt {
    pub(super) fn new(dir: &Path, operation: &str, resource: &str) -> Self {
        let key = super::hash(&[operation, resource]);
        Self {
            intent: dir.join(format!("cloud-{operation}-{key}.intent")),
            identity: dir.join(format!("cloud-{operation}-{key}.identity")),
        }
    }

    pub(super) fn exists(&self, request: &str) -> Res<bool> {
        matches(&self.intent, request)
    }

    // The request crosses a non-idempotent API boundary. Persist its intent
    // before invoking the CLI so a restart can only reconcile, never resend.
    pub(super) fn reserve(&self, request: &str) -> Res<bool> {
        record(&self.intent, request)
    }

    pub(super) fn bind(&self, identity: &str) -> Res<()> {
        record(&self.identity, identity).map(|_| ())
    }

    // A saved ID is only a lookup key. Callers validate the native ID format
    // and match the provider response to the original source and operation.
    pub(super) fn bound_identity(&self) -> Res<Option<String>> {
        read_marker(&self.identity, 4096)?
            .map(|bytes| {
                String::from_utf8(bytes)
                    .ok()
                    .filter(|s| !s.chars().any(char::is_control))
                    .ok_or_else(|| "Invalid cloud request identity".into())
            })
            .transpose()
    }
}

fn read_marker(path: &Path, limit: usize) -> Res<Option<Vec<u8>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot read cloud request state".into()),
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("Invalid cloud request marker".into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read cloud request state")?;
    if bytes.is_empty() || bytes.len() > limit {
        return Err("Invalid cloud request marker length".into());
    }
    Ok(Some(bytes))
}

fn matches(path: &Path, value: &str) -> Res<bool> {
    let Some(bytes) = read_marker(path, value.len())? else {
        return Ok(false);
    };
    if bytes != value.as_bytes() {
        return Err("cloud request state belongs to another operation or identity".into());
    }
    Ok(true)
}

fn record(path: &Path, value: &str) -> Res<bool> {
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            if matches(path, value)? {
                return Ok(false);
            }
            return Err("cloud request state disappeared during reconciliation".into());
        }
        Err(_) => return Err("Cannot record cloud request state".into()),
    };
    file.write_all(value.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| File::open(path.parent().expect("cloud state has a parent"))?.sync_all())
        .map_err(|_| "Cannot make cloud request state durable")?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::{fs, os::unix::fs::symlink, thread};

    #[test]
    fn repeated_intents_allow_one_sender_and_one_bound_identity() {
        let dir = TempDir::new("cloud-intent");
        let attempt = Attempt::new(&dir, "test", "table");
        assert!(!attempt.exists("first").unwrap());
        thread::scope(|scope| {
            let writers: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| attempt.reserve("first")))
                .collect();
            // A reader racing the durable write can see an incomplete marker.
            // It must fail closed and can reconcile on its next attempt.
            let senders = writers
                .into_iter()
                .filter_map(|w| w.join().unwrap().ok())
                .filter(|v| *v)
                .count();
            assert_eq!(senders, 1);
        });
        let restart = Attempt::new(&dir, "test", "table");
        assert!(!restart.reserve("first").unwrap());
        assert!(restart.reserve("second").is_err());
        assert!(
            Attempt::new(&dir, "other", "table")
                .reserve("first")
                .unwrap()
        );
        restart.bind("original").unwrap();
        attempt.bind("original").unwrap();
        assert!(attempt.bind("replacement").is_err());
    }

    #[test]
    fn identity_is_bounded_and_reusable_after_restart() {
        let dir = TempDir::new("cloud-bound-identity");
        let a = Attempt::new(&dir, "test", "db");
        assert_eq!(a.bound_identity().unwrap(), None);
        a.bind("abc-123").unwrap();
        let restarted = Attempt::new(&dir, "test", "db");
        assert_eq!(
            restarted.bound_identity().unwrap().as_deref(),
            Some("abc-123")
        );
        for bad in [vec![], vec![0xff], vec![0], vec![b'x'; 4097]] {
            fs::write(&a.identity, bad).unwrap();
            assert!(a.bound_identity().is_err());
        }
        fs::remove_file(&a.identity).unwrap();
        fs::write(&a.intent, "abc-123").unwrap();
        symlink(&a.intent, &a.identity).unwrap();
        assert!(a.bound_identity().is_err());
    }

    #[test]
    fn unsafe_and_incomplete_intents_never_authorize_resubmission() {
        let dir = TempDir::new("cloud-state");
        let a = Attempt::new(&dir, "test", "db");
        for bad in ["", "request-extra", "requ"] {
            fs::write(&a.intent, bad).unwrap();
            assert!(a.reserve("request").is_err());
            assert!(a.exists("request").is_err());
        }
        fs::remove_file(&a.intent).unwrap();
        fs::write(&a.identity, "request").unwrap();
        symlink(&a.identity, &a.intent).unwrap();
        assert!(a.reserve("request").is_err());
        fs::remove_file(&a.intent).unwrap();
        fs::create_dir(&a.intent).unwrap();
        assert!(a.reserve("request").is_err());
    }
}
