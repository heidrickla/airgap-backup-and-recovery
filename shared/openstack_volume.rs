use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const SITE_KEY: &str = "openstack_volumes";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Driver {
    RhosoRbd,
    Virtuozzo,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    pub label: Option<String>,
    pub driver: Driver,
    pub project: String,
    pub volume: String,
    pub keystone: String,
    pub cinder: String,
    pub glance: Option<String>,
    pub credential: String,
    pub restore_type: String,
    pub rbd: Option<RbdBinding>,
    #[serde(default)]
    pub incremental: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RbdBinding {
    pub pool: String,
    pub cluster: String,
    pub pool_id: u64,
    pub image_id: String,
}

type Res<T> = Result<T, String>;

pub(crate) fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
            }
        })
}

pub(crate) fn slot_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn origin(s: &str) -> bool {
    let Some(authority) = s.strip_prefix("https://") else {
        return false;
    };
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok_and(|port| port > 0) => host,
        Some(_) => return false,
        None => authority,
    };
    (1..=253).contains(&host.len())
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn project_id(s: &str) -> bool {
    uuid(s)
        || (s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

impl Source {
    pub(crate) fn validate(&self, id: &str) -> Res<()> {
        let binding = match self.driver {
            Driver::RhosoRbd => {
                self.rbd.as_ref().is_some_and(|rbd| {
                    slot_name(&rbd.pool)
                        && uuid(&rbd.cluster)
                        && rbd.pool_id > 0
                        && (1..=64).contains(&rbd.image_id.len())
                        && rbd.image_id.bytes().all(|b| b.is_ascii_hexdigit())
                }) && self.glance.as_deref().is_some_and(origin)
                    && !self.incremental
            }
            Driver::Virtuozzo => self.rbd.is_none() && self.glance.is_none(),
        };
        if !binding
            || !slot_name(id)
            || !project_id(&self.project)
            || !uuid(&self.volume)
            || !origin(&self.keystone)
            || !origin(&self.cinder)
            || !self.credential.starts_with("OS_")
            || self.credential.len() > 48
            || !self
                .credential
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            || !slot_name(&self.restore_type)
            || self.label.as_ref().is_some_and(|s| {
                s.trim().is_empty() || s.len() > 160 || s.chars().any(char::is_control)
            })
        {
            return Err(format!("Invalid OpenStack volume registration {id}."));
        }
        Ok(())
    }

    pub(crate) fn lineage(&self, id: &str) -> Value {
        json!({"registration":id,"keystone":self.keystone,"cinder":self.cinder,
            "project":self.project,"volume":self.volume,
            "rbd":self.rbd.as_ref().map(|rbd| json!({"pool":rbd.pool,"pool_id":rbd.pool_id,
                "cluster":rbd.cluster,"image_id":rbd.image_id}))})
    }

    pub(crate) fn slot(&self, id: &str) -> String {
        format!(
            "openstack-{}",
            &crate::repository::checksum(self.lineage(id).to_string().as_bytes())[..40]
        )
    }

    pub(crate) fn credential_keys(&self) -> [String; 2] {
        ["APPLICATION_CREDENTIAL_ID", "APPLICATION_CREDENTIAL_SECRET"]
            .map(|suffix| format!("{}_{suffix}", self.credential))
    }
}

pub(crate) fn registrations(value: Value) -> Res<BTreeMap<String, Source>> {
    let all: BTreeMap<String, Source> =
        serde_json::from_value(value).map_err(|_| "Invalid OpenStack volume registrations.")?;
    if all.len() > 128 {
        return Err("Register at most 128 OpenStack volumes.".into());
    }
    let mut volumes = BTreeSet::new();
    for (id, source) in &all {
        source.validate(id)?;
        if !volumes.insert((
            source.cinder.to_ascii_lowercase(),
            &source.project,
            &source.volume,
        )) {
            return Err(format!("Duplicate OpenStack volume in registration {id}."));
        }
    }
    Ok(all)
}
