use crate::util::Res;

use super::staging::Sealed;

pub(super) struct PackVersion {
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

pub(super) enum SubmittedPack {
    Identified(PackVersion),
    Checked(PackVersion),
}

pub(super) trait PackStore: Sync {
    fn send_pack(&self, rel: &str, sealed: &Sealed, until: &str) -> Res<SubmittedPack>;

    // Return only after the exact version's length, SHA-256 and immutable retention are verified.
    fn verify_pack(&self, rel: &str, upload: SubmittedPack, until: &str) -> Res<PackVersion>;

    fn retry_events(&self) -> u64;
}
