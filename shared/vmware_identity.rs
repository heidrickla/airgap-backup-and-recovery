use serde::{Deserialize, Serialize};

/// The stable provider identity of a VMware VM at capture time.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VmwareIdentity {
    pub(crate) instance: String,
    pub(crate) object: String,
    pub(crate) identity: String,
}

impl VmwareIdentity {
    pub(crate) fn new(instance: &str, object: &str, identity: &str) -> Option<Self> {
        let uuid = |value: &str| {
            value.len() == 36
                && value.bytes().enumerate().all(|(i, byte)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_hexdigit()
                    }
                })
        };
        (uuid(instance) && uuid(identity) && vmware_object(object)).then(|| Self {
            instance: instance.to_ascii_lowercase(),
            object: object.into(),
            identity: identity.to_ascii_lowercase(),
        })
    }
}

pub(crate) fn vmware_object(object: &str) -> bool {
    object.strip_prefix("vm-").is_some_and(|id| {
        !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
    })
}
