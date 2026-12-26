//! Backup destinations the Console prepares itself: disks in this server and network shares.

pub(crate) mod disk;
#[cfg(test)]
mod fake;
pub(crate) mod flow;
pub(crate) mod host;
pub(crate) mod mount;
pub(crate) mod share;
pub(crate) mod spare;
pub(crate) mod store;

type Res<T> = Result<T, String>;
