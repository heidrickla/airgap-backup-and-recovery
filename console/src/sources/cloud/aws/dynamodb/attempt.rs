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
            intent: dir.join(format!("dynamodb-{operation}-{key}.intent")),
            identity: dir.join(format!("dynamodb-{operation}-{key}.identity")),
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
}

fn matches(path: &Path, value: &str) -> Res<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("Cannot read DynamoDB request state".into()),
    };
    let mut bytes = Vec::new();
    file.take(value.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read DynamoDB request state")?;
    if bytes != value.as_bytes() {
        return Err("DynamoDB request state belongs to another operation or identity".into());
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
            return Err("DynamoDB request state disappeared during reconciliation".into());
        }
        Err(_) => return Err("Cannot record DynamoDB request state".into()),
    };
    file.write_all(value.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| File::open(path.parent().expect("DynamoDB state has a parent"))?.sync_all())
        .map_err(|_| "Cannot make DynamoDB request state durable")?;
    Ok(true)
}
