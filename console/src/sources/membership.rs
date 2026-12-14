//! The provider membership graph is separate from the inventory's host tree.
use super::{Object, Platform, Res, Source, bounded, current};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Cluster,
    Folder,
    Tag,
    Vm,
}

impl Kind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Cluster => "cluster",
            Self::Folder => "folder",
            Self::Tag => "tag",
            Self::Vm => "VM",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(super) struct Inventory {
    pub clusters: Option<Groups>,
    pub folders: Option<Groups>,
    pub tags: Option<Groups>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Group {
    pub label: String,
    pub vms: BTreeSet<String>,
}

pub(super) type Groups = BTreeMap<String, Group>;

impl Inventory {
    fn groups(&self, kind: Kind) -> Option<&Groups> {
        match kind {
            Kind::Cluster => self.clusters.as_ref(),
            Kind::Folder => self.folders.as_ref(),
            Kind::Tag => self.tags.as_ref(),
            Kind::Vm => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub kind: Kind,
    pub id: String,
    pub label: String,
}

fn id(s: &Source, kind: Kind, native: &str, identity: Option<&str>) -> String {
    let data = serde_json::json!([s.id, s.instance, kind, native, identity]);
    crate::repository::checksum(data.to_string().as_bytes())
}

pub(super) fn vm_target(s: &Source, vm: &Object) -> Option<Target> {
    let identity = vm.identity.as_deref().filter(|_| vm.kind == "vm")?;
    Some(Target {
        kind: Kind::Vm,
        id: id(s, Kind::Vm, &vm.id, Some(identity)),
        label: vm.name.clone(),
    })
}

pub(super) fn targets(s: &Source) -> Vec<Target> {
    if s.platform != Platform::Vcenter || s.instance.is_none() {
        return Vec::new();
    }
    let mut out = vec![];
    for kind in [Kind::Cluster, Kind::Folder, Kind::Tag] {
        if let Some(groups) = s.rule_inventory.as_ref().and_then(|v| v.groups(kind)) {
            out.extend(groups.iter().map(|(native, group)| Target {
                kind,
                id: id(s, kind, native, None),
                label: group.label.clone(),
            }));
        }
    }
    out.extend(s.objects.iter().filter_map(|vm| vm_target(s, vm)));
    out.sort_by(|a, b| (a.kind, &a.label, &a.id).cmp(&(b.kind, &b.label, &b.id)));
    out
}

pub(super) fn resolve(s: &Source, target: &Target, exclude: bool, t: i64) -> Res<BTreeSet<String>> {
    if s.platform != Platform::Vcenter || s.instance.is_none() || !current(s, t) {
        return Err(format!(
            "Refresh {} before using membership rules.",
            s.label
        ));
    }
    if target.kind == Kind::Vm && exclude {
        // A deleted VM's exclusion cannot match a replacement, even when its name is reused.
        return Ok(s
            .objects
            .iter()
            .filter(|vm| vm_target(s, vm).is_some_and(|vm| vm.id == target.id))
            .map(|vm| vm.id.clone())
            .collect());
    }
    let groups = s
        .rule_inventory
        .as_ref()
        .and_then(|v| v.groups(target.kind))
        .ok_or_else(|| {
            format!(
                "{} {} membership is unavailable. Check inventory access and refresh.",
                s.label,
                target.kind.label()
            )
        })?;
    groups
        .iter()
        .find_map(|(native, group)| {
            (id(s, target.kind, native, None) == target.id).then(|| group.vms.clone())
        })
        .ok_or_else(|| {
            format!(
                "{} no longer lists the {} {}. Review the job rule.",
                s.label,
                target.kind.label(),
                target.label
            )
        })
}

pub(crate) fn valid_target(target: &Target) -> bool {
    bounded(&target.label, 2048)
        && target.id.len() == 64
        && target
            .id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
