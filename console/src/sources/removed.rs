//! Systems a person took off the list, and the names and notes that help them decide.
//! Taking a system off the list changes what is shown and counted, never the system or
//! its backups.
use super::*;

/// Enough to say what was removed, and to notice that something else took its place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Removed {
    pub(super) name: String,
    pub(super) kind: String,
    identity: Option<String>,
    at: i64,
}

impl Source {
    /// Whether this object is the one that was removed. Proxmox reuses numbers, so an
    /// object with another identity is another system and belongs on the list.
    pub(super) fn is_removed(&self, o: &Object) -> bool {
        self.removed.get(&o.id).is_some_and(|r| {
            r.kind == o.kind
                && match (&r.identity, &o.identity) {
                    // A provider that loses sight of a deleted system stops reporting its
                    // identity, and its name changes with it.
                    (Some(_), None) => true,
                    (None, None) => r.name == o.name,
                    (was, is) => was == is,
                }
        })
    }

    /// Forgets the removed systems the provider no longer lists, so the record cannot grow.
    pub(super) fn prune_removed(&mut self) {
        let objects = &self.objects;
        self.removed
            .retain(|id, _| objects.iter().any(|o| &o.id == id));
    }

    pub(super) fn removed_view(&self) -> Vec<Value> {
        self.objects
            .iter()
            .filter(|o| self.is_removed(o))
            .map(|o| {
                json!({"id":o.id,"kind":o.kind,"name":readable_name(o),"original":o.name,
                    "identity":o.identity,
                    "at":self.removed[&o.id].at,"notice":notice(self, o)})
            })
            .collect()
    }
}

/// The VMs that are off the list, for the warnings about their old backups. A name that is
/// still listed is not among them, so a removal never quiets another VM.
pub(crate) fn removed_vms() -> Vec<String> {
    load(Path::new(CATALOG))
        .map(|c| names(&c))
        .unwrap_or_default()
}

fn names(c: &Catalog) -> Vec<String> {
    let vms = |removed: bool| {
        c.sources.iter().flat_map(move |s| {
            s.objects
                .iter()
                .filter(move |o| o.kind == "vm" && s.is_removed(o) == removed)
                .map(readable_name)
        })
    };
    let listed: Vec<_> = vms(false).collect();
    vms(true).filter(|n| !listed.contains(n)).collect()
}

/// The kinds a person thinks of as a system. The rest of the tree is where they live.
pub(crate) fn is_system(kind: &str) -> bool {
    matches!(
        kind,
        "vm" | "template"
            | "container"
            | "server"
            | "volume"
            | "database"
            | "application"
            | "share"
    )
}

pub(super) fn find<'a>(
    c: &'a Catalog,
    source: &str,
    object: &str,
) -> Res<(&'a Source, &'a Object)> {
    let s = c.get(source)?;
    let o = s
        .objects
        .iter()
        .find(|o| o.id == object && is_system(&o.kind))
        .ok_or("That system is no longer in Inventory.")?;
    Ok((s, o))
}

pub(super) fn check(c: &Catalog, source: &str, object: &str, selection: &str) -> Res<()> {
    let (s, o) = find(c, source, object)?;
    if token(s, o, "remove") != selection {
        return Err(
            "That system changed since the page was loaded. Look at it again first.".into(),
        );
    }
    if s.is_removed(o) {
        return Err(format!("{} is already off the list.", readable_name(o)));
    }
    Ok(())
}

pub(super) fn remove(c: &mut Catalog, source: &str, object: &str, t: i64) -> Res<String> {
    let (_, o) = find(c, source, object)?;
    let name = readable_name(o);
    let record = Removed {
        name: o.name.clone(),
        kind: o.kind.clone(),
        identity: o.identity.clone(),
        at: t,
    };
    let s = c
        .sources
        .iter_mut()
        .find(|s| s.id == source)
        .ok_or("Source was removed")?;
    s.removed.insert(object.into(), record);
    Ok(format!(
        "{name} is off the list. The system itself and its backups were not touched. Show removed systems brings it back."
    ))
}

pub(super) fn restore(c: &mut Catalog, source: &str, object: &str) -> Res<String> {
    let name = readable_name(find(c, source, object)?.1);
    let s = c
        .sources
        .iter_mut()
        .find(|s| s.id == source)
        .ok_or("Source was removed")?;
    s.removed
        .remove(object)
        .ok_or_else(|| format!("{name} is already on the list."))?;
    Ok(format!("{name} is on the list again."))
}

fn unreachable(o: &Object) -> bool {
    o.kind == "vm"
        && matches!(
            o.state.as_deref(),
            Some("inaccessible" | "orphaned" | "invalid")
        )
}

/// The name a person gave the system. VMware reports the path of the missing file as the
/// name once a VM's files are gone, sometimes cut off after 80 characters.
pub(crate) fn readable_name(o: &Object) -> String {
    unreachable(o)
        .then(|| name_in_path(&o.name))
        .flatten()
        .unwrap_or_else(|| o.name.clone())
}

fn name_in_path(raw: &str) -> Option<String> {
    let path = decode(raw)?;
    let parts: Vec<_> = path.strip_prefix("/vmfs/volumes/")?.split('/').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || matches!(*p, "." | "..") || p.contains(['\\', '\u{7f}']))
        || path.chars().any(char::is_control)
    {
        return None;
    }
    let (file, folders) = parts.split_last()?;
    let (stem, extension) = file.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    if extension.eq_ignore_ascii_case("vmx") {
        return Some(stem.into());
    }
    // Cut off at 80 characters: only a file named like its folder is certain.
    (raw.len() == 80
        && folders.len() >= 2
        && extension.eq_ignore_ascii_case("vm")
        && folders.last() == Some(&stem)
        && raw.eq_ignore_ascii_case(&encode(&path)))
    .then(|| stem.into())
}

fn decode(raw: &str) -> Option<String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let [byte, tail @ ..] = rest {
        rest = if *byte == b'%' {
            let digits = std::str::from_utf8(tail.get(..2)?).ok()?;
            if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(digits, 16).ok()?);
            &tail[2..]
        } else {
            out.push(*byte);
            tail
        };
    }
    String::from_utf8(out).ok()
}

fn encode(path: &str) -> String {
    path.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// What a person should know about a system that looks wrong, and what they can do.
pub(super) fn notice(s: &Source, o: &Object) -> Option<String> {
    let product = match s.platform {
        Platform::Vcenter => "vCenter",
        Platform::Esxi => "ESXi",
        _ => return None,
    };
    if !unreachable(o) {
        return None;
    }
    let what = if readable_name(o) == o.name {
        format!("{product} still lists this VM but cannot reach its files.")
    } else {
        format!("{product} still lists this VM, but its files are missing.")
    };
    Some(format!(
        "{what} If you deleted it, remove it from this list. If its storage is only switched off, it comes back by itself."
    ))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fixture, guest};
    use super::*;

    const ID: &str = "20261212T192138-ab1234";
    const PATH: &str = "%2fvmfs%2fvolumes%2f5f0c-11%2fbuild-02%2fbuild-02.vmx";

    fn lost(name: &str) -> Object {
        Object {
            name: name.into(),
            state: Some("inaccessible".into()),
            identity: None,
            ..guest()
        }
    }

    #[test]
    fn a_missing_vm_shows_the_name_from_its_path_and_says_what_happened() {
        let (c, _) = fixture();
        let vm = lost(PATH);
        assert_eq!(readable_name(&vm), "build-02");
        let text = notice(&c.sources[0], &vm).unwrap();
        assert!(text.starts_with("vCenter still lists this VM, but its files are missing."));
        // A name alone proves nothing about the files.
        let text = notice(&c.sources[0], &lost("mail")).unwrap();
        assert!(!text.contains("missing"), "{text}");
        assert_eq!(notice(&c.sources[0], &guest()), None);
    }

    #[test]
    fn only_a_complete_path_of_an_unreachable_vm_is_a_name() {
        let running = Object {
            state: Some("poweredOn".into()),
            ..lost(PATH)
        };
        assert_eq!(readable_name(&running), PATH);
        for name in [
            "ordinary name",
            "%2Fvmfs%2Fvolumes%2Fbad%2",
            "%2Fvmfs%2Fvolumes%2Flab%2F%zz.vmx",
            "/vmfs/volumes/demo/../guest.vmx",
            "/vmfs/volumes/guest.vmx",
            "/var/demo/guest.vmx",
            "/vmfs/volumes/demo/guest.vmdk",
            "/vmfs/volumes/demo/a\\b.vmx",
            "/vmfs/volumes/demo/.vmx",
        ] {
            assert_eq!(readable_name(&lost(name)), name);
        }
        assert_eq!(
            readable_name(&lost(&encode(
                "/vmfs/volumes/lab/Lab gateway/Lab gateway.vmx"
            ))),
            "Lab gateway"
        );
    }

    #[test]
    fn a_path_vcenter_cut_off_needs_the_same_folder_and_file_name() {
        let volume = "00000000-00000000-0000-000000000000";
        let cut = encode(&format!("/vmfs/volumes/{volume}/lab-test/lab-test.vm")).to_lowercase();
        assert_eq!(cut.len(), 80);
        assert_eq!(readable_name(&lost(&cut)), "lab-test");
        for wrong in [
            cut.replace("lab-test.vm", "alt-case.vm"),
            cut.replace(volume, &volume[1..]),
            cut.replace(volume, &format!("{volume}0")),
            cut.replace("lab-test.vm", "Lab-test.vm"),
            cut.replace(".vm", ".v1"),
            cut.replace("%2fvolumes%2f", "%2fvolumes/00"),
        ] {
            assert_eq!(readable_name(&lost(&wrong)), wrong);
        }
    }

    fn view(c: &Catalog, p: &Profiles) -> Value {
        document(c, p, now())["sources"][0].clone()
    }

    #[test]
    fn a_removed_system_leaves_the_list_and_the_counts_and_comes_back() {
        let (mut c, p) = fixture();
        let before = view(&c, &p);
        assert!(before.get("removed").is_none());
        let selection = before["objects"][0]["remove_token"].as_str().unwrap();
        assert!(check(&c, ID, "vm-9", "stale").is_err());
        check(&c, ID, "vm-9", selection).unwrap();
        remove(&mut c, ID, "vm-9", 7).unwrap();
        let removed = view(&c, &p);
        assert_eq!(removed["objects"], json!([]));
        assert_eq!(removed["coverage"]["workloads"], 0);
        assert_eq!(removed["removed"][0]["name"], "mail");
        assert_eq!(removed["removed"][0]["at"], 7);
        assert!(check(&c, ID, "vm-9", selection).is_err());
        // It survives being written to disk and read again.
        let mut c: Catalog = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(view(&c, &p)["objects"], json!([]));
        restore(&mut c, ID, "vm-9").unwrap();
        assert_eq!(view(&c, &p)["objects"], before["objects"]);
        assert!(restore(&mut c, ID, "vm-9").is_err());
    }

    #[test]
    fn a_removed_record_does_not_hide_another_system_that_took_its_number() {
        let (mut c, _) = fixture();
        remove(&mut c, ID, "vm-9", 7).unwrap();
        let s = &mut c.sources[0];
        let hidden = |s: &Source| s.is_removed(&s.objects[0]);
        assert!(hidden(s));
        s.objects[0] = lost(PATH);
        assert!(hidden(s), "the provider lost sight of the deleted VM");
        s.objects[0] = Object {
            identity: Some("another".into()),
            ..guest()
        };
        assert!(!hidden(s));
        // Without an identity on either side only the same name is the same system.
        s.removed.get_mut("vm-9").unwrap().identity = None;
        s.objects[0].identity = None;
        assert!(hidden(s));
        s.objects[0].name = "other".into();
        assert!(!hidden(s));
        s.objects.clear();
        s.prune_removed();
        assert!(s.removed.is_empty());
    }

    #[test]
    fn the_list_carries_the_readable_name_and_the_explanation() {
        let (mut c, p) = fixture();
        let row = view(&c, &p)["objects"][0].clone();
        assert!(row.get("display_name").is_none() && row.get("notice").is_none());
        c.sources[0].objects[0] = lost(PATH);
        let row = view(&c, &p)["objects"][0].clone();
        assert_eq!(row["display_name"], "build-02");
        assert_eq!(row["name"], PATH);
        assert!(
            row["notice"]
                .as_str()
                .unwrap()
                .contains("files are missing")
        );
    }

    #[test]
    fn a_removal_does_not_quiet_another_vm_with_the_same_name() {
        let (mut c, _) = fixture();
        assert!(names(&c).is_empty());
        remove(&mut c, ID, "vm-9", 7).unwrap();
        assert_eq!(names(&c), ["mail"]);
        c.sources[0].objects.push(Object {
            id: "vm-10".into(),
            ..guest()
        });
        assert!(names(&c).is_empty());
    }

    #[test]
    fn a_catalog_without_removed_systems_is_written_as_before() {
        let (c, _) = fixture();
        assert!(!serde_json::to_string(&c).unwrap().contains("removed"));
    }
}
