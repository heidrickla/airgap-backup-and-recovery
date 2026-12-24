//! Enable zfs_incremental to retain the latest committed snapshot set.
//! The next run still walks every root and reads fresh metadata. Only large
//! single-link files are eligible for skipping content reads. A missing
//! base, a changed root mapping or an ambiguous diff means a full scan.

use super::Owner;
use crate::exec::{self, Spec};
use crate::util::Res;
use crate::workstation::{manifest::Kind, txn::Root};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::{
    ffi::{OsStrExt, OsStringExt},
    fs::MetadataExt,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const OWNER: &str = "org.airgap:owner";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Sources {
    name: String,
    owner: String,
    roots: Vec<Root>,
    datasets: BTreeMap<String, Binding>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    dataset: u64,
    snapshot: u64,
    created: i64,
    mount: PathBuf,
}

impl Owner {
    fn property(&self, id: &str, key: &str) -> Res<String> {
        let value = self.call(&["get", "-Hp", "-o", "value", key, id])?;
        Ok(value.trim_end_matches('\n').into())
    }

    fn verify_owner(&self, id: &str, owner: &str) -> Res<()> {
        let result = self.call(&["get", "-H", "-o", "value,source", OWNER, id])?;
        if owner.len() != 32 || result.trim_end() != format!("{owner}\tlocal") {
            return Err("snapshot is not owned by this backup".into());
        }
        Ok(())
    }

    fn binding(&self, dataset: &str, name: &str, owner: &str) -> Res<Binding> {
        let id = format!("{dataset}@{name}");
        self.verify_owner(&id, owner)?;
        let holds = self.call(&["holds", "-H", &id])?;
        let tag = format!("{id}\tairgap:{name}\t");
        if !holds.lines().any(|s| s.starts_with(&tag)) {
            return Err("missing Airgap snapshot hold".into());
        }
        let guid = |id: &str| {
            self.property(id, "guid")?
                .parse::<u64>()
                .ok()
                .filter(|x| *x != 0)
                .ok_or_else(|| "invalid ZFS GUID".to_owned())
        };
        Ok(Binding {
            dataset: guid(dataset)?,
            snapshot: guid(&id)?,
            created: self
                .property(&id, "creation")?
                .parse()
                .map_err(|_| "invalid ZFS creation time")?,
            mount: self.mountpoint(dataset)?,
        })
    }

    // The property is part of the atomic snapshot operation. A crash between
    // creation and the first checkpoint cannot turn a name collision into ownership.
    pub(crate) fn prepare(
        &self,
        datasets: &[String],
        name: &str,
        owner: &str,
        roots: &[Root],
        expected: Option<&Sources>,
    ) -> Res<Sources> {
        let mut present = 0;
        for dataset in datasets {
            if self.snapshot_exists(dataset, name)? {
                present += 1;
            }
        }
        if present == 0 && expected.is_none() {
            let ids: Vec<_> = datasets.iter().map(|d| format!("{d}@{name}")).collect();
            let prop = format!("{OWNER}={owner}");
            let mut args = vec!["snapshot", "-o", &prop];
            args.extend(ids.iter().map(String::as_str));
            self.call(&args)?;
        } else if present != datasets.len() {
            return Err("missing coordinated ZFS snapshots".into());
        }
        let mut bindings = BTreeMap::new();
        for dataset in datasets {
            self.verify_owner(&format!("{dataset}@{name}"), owner)?;
            if expected.is_none() {
                self.ensure_hold(dataset, name)?;
            }
            bindings.insert(dataset.clone(), self.binding(dataset, name, owner)?);
        }
        let sources = Sources {
            name: name.into(),
            owner: owner.into(),
            roots: roots.iter().map(Root::mapping).collect(),
            datasets: bindings,
        };
        if expected.is_some_and(|old| old != &sources) {
            return Err("held snapshot identity changed".into());
        }
        Ok(sources)
    }

    fn diff(&self, dataset: &str, old: &str, new: &str, mount: &Path) -> Res<HashSet<PathBuf>> {
        // OpenZFS can warn about a missing object and continue with exit zero.
        let raw = exec::run_once(
            Command::new(&self.binary).args([
                "diff",
                "-FH",
                &format!("{dataset}@{old}"),
                &format!("{dataset}@{new}"),
            ]),
            None,
            &Spec::read("zfs diff", Duration::from_secs(600)),
        )?;
        if raw.killed.is_some() || raw.code != Some(0) || !raw.stderr.is_empty() {
            return Err("ZFS diff failed or reported a warning".into());
        }
        changed_paths(&raw.stdout, mount)
    }
}

impl Sources {
    pub(crate) fn validate(&self, zfs: &Owner) -> Res<()> {
        for (dataset, binding) in &self.datasets {
            if zfs.binding(dataset, &self.name, &self.owner)? != *binding {
                return Err("ZFS snapshot binding changed".into());
            }
        }
        Ok(())
    }

    pub(crate) fn belongs_to(&self, run: &str) -> bool {
        self.name == format!("airgap-{run}")
            && !run.is_empty()
            && run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }

    pub(crate) fn finish(
        zfs: &Owner,
        current: Option<&Self>,
        previous: Option<&Self>,
        committed: bool,
    ) -> Res<()> {
        // A failed or expired attempt can retire only its own snapshot set.
        // A committed replacement keeps its set for the next run.
        let retire = if committed {
            if let Some(next) = current {
                next.validate(zfs)?;
                if previous.is_some_and(|base| base.name == next.name) {
                    return Err("ZFS base and replacement are identical".into());
                }
            }
            previous
        } else {
            current
        };
        if let Some(sources) = retire {
            sources.retire(zfs)?;
        }
        Ok(())
    }

    fn retire(&self, zfs: &Owner) -> Res<()> {
        for (dataset, expected) in &self.datasets {
            let id = format!("{dataset}@{}", self.name);
            if !matches!(zfs.snapshot_exists(dataset, &self.name), Ok(true)) {
                continue;
            }
            if zfs.binding(dataset, &self.name, &self.owner).as_ref() != Ok(expected) {
                eprintln!("leaving unconfirmed ZFS base {id} in place");
                continue;
            }
            // Mark the exact, still-held snapshot first. Releasing our hold
            // then lets ZFS reclaim it only after any other references end.
            match zfs.property(&id, "defer_destroy")?.as_str() {
                "off" | "0" => {
                    zfs.call(&["destroy", "-d", &id])?;
                }
                "on" | "1" => {}
                _ => return Err("unclear ZFS deferred destroy state".into()),
            }
            zfs.call(&["release", &format!("airgap:{}", self.name), &id])?;
        }
        Ok(())
    }
}

// Scripted output escapes whitespace, backslashes and non-ASCII bytes as
// backslash followed by four octal digits. Paths remain raw Unix bytes.
fn decode(input: &[u8], mount: &Path) -> Res<PathBuf> {
    let mut out = Vec::new();
    let mut bytes = input.iter().copied();
    while let Some(b) = bytes.next() {
        if b == b'\\' {
            let mut value = 0u16;
            for _ in 0..4 {
                let d = bytes
                    .next()
                    .filter(|d| matches!(d, b'0'..=b'7'))
                    .ok_or("invalid ZFS path escape")?;
                value = value * 8 + u16::from(d - b'0');
            }
            out.push(u8::try_from(value).map_err(|_| "invalid ZFS path byte")?);
        } else if b.is_ascii_graphic() {
            out.push(b);
        } else {
            return Err("unescaped ZFS path".into());
        }
    }
    if out.contains(&0) || out.split(|b| *b == b'/').any(|s| s == b".." || s == b".") {
        return Err("invalid ZFS path".into());
    }
    let path = PathBuf::from(std::ffi::OsString::from_vec(out));
    if !path.starts_with(mount) {
        return Err("ZFS diff path outside dataset".into());
    }
    Ok(path)
}

fn changed_paths(bytes: &[u8], mount: &Path) -> Res<HashSet<PathBuf>> {
    let mut changed = HashSet::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let fields = line
            .strip_suffix(b"\n")
            .ok_or("incomplete ZFS diff")?
            .split(|b| *b == b'\t')
            .collect::<Vec<_>>();
        let [action, ty, path, extra @ ..] = fields.as_slice() else {
            return Err("short ZFS diff record".into());
        };
        if !matches!(*ty, b"F" | b"/" | b"@" | b"=" | b"|" | b"B" | b"C") {
            return Err("unknown ZFS diff file type".into());
        }
        let path = decode(path, mount)?;
        match (*action, extra) {
            (b"R", [new]) => {
                changed.insert(decode(new, mount)?);
            }
            (b"M", []) if *ty == b"/" => continue,
            (b"M" | b"+" | b"-", []) => {}
            (b"M", [links])
                if links.starts_with(b"(")
                    && links.ends_with(b")")
                    && std::str::from_utf8(&links[1..links.len() - 1])
                        .ok()
                        .and_then(|s| s.parse::<i64>().ok())
                        .is_some() => {}
            _ => return Err("ambiguous ZFS diff record".into()),
        }
        changed.insert(path);
    }
    Ok(changed)
}

#[derive(Default)]
pub(crate) struct Reuse {
    roots: HashMap<String, File>,
    changes: HashMap<String, (i64, HashSet<PathBuf>)>,
    files: HashMap<String, HashMap<Vec<u8>, Kind>>,
    pub(crate) saved: u64,
}

impl Reuse {
    pub(crate) fn between(zfs: &Owner, old: &Sources, new: &Sources) -> Res<Self> {
        if old.roots != new.roots
            || old.name == new.name
            || old.datasets.len() != new.datasets.len()
        {
            return Err("source roots changed".into());
        }
        old.validate(zfs)?;
        let mut reuse = Self::default();
        for (dataset, left) in &old.datasets {
            let right = new.datasets.get(dataset).ok_or("unknown ZFS dataset")?;
            if left.dataset != right.dataset
                || left.mount != right.mount
                || left.snapshot == right.snapshot
                || left.created >= right.created
            {
                return Err("ZFS lineage changed".into());
            }
            let changes = zfs.diff(dataset, &old.name, &new.name, &left.mount)?;
            reuse
                .changes
                .insert(dataset.clone(), (left.created, changes));
        }
        for root in &new.roots {
            if !reuse.changes.contains_key(&root.dataset) {
                return Err("missing root binding".into());
            }
            reuse.roots.insert(
                root.name.clone(),
                zfs.snapshot_root(&root.dataset, &old.name, &root.path)?,
            );
        }
        old.validate(zfs)?;
        new.validate(zfs)?;
        Ok(reuse)
    }

    pub(crate) fn remember(&mut self, root: String, path: Vec<u8>, kind: Kind) {
        if self.roots.contains_key(&root) {
            self.files.entry(root).or_default().insert(path, kind);
        }
    }

    pub(crate) fn unchanged(&mut self, root: &Root, path: &[u8], now: &libc::stat) -> Option<Kind> {
        let prior = self.files.get_mut(&root.name)?.remove(path)?;
        let (created, changes) = self.changes.get(&root.dataset)?;
        let relative = Path::new(OsStr::from_bytes(path));
        if now.st_nlink != 1
            || now.st_ctime >= *created
            || root
                .path
                .join(relative)
                .ancestors()
                .any(|p| changes.contains(p))
        {
            return None;
        }
        let file = Owner::beneath(self.roots.get(&root.name)?, relative, libc::O_PATH).ok()?;
        let old = file.metadata().ok()?;
        if !old.is_file()
            || old.nlink() != 1
            || old.ino() != now.st_ino
            || old.size() != now.st_size as u64
            || (old.ctime(), old.ctime_nsec()) != (now.st_ctime, now.st_ctime_nsec)
            || (old.mtime(), old.mtime_nsec()) != (now.st_mtime, now.st_mtime_nsec)
            || !matches!(&prior,Kind::File{size,..} if *size==old.size())
        {
            return None;
        }
        self.saved += old.size();
        Some(prior)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::{TempDir, stub};
    use crate::workstation::txn::source_stat;
    use std::fs;

    #[test]
    fn scripted_paths_cover_renames_and_escaped_unix_bytes() {
        let mount = Path::new("/files");
        let diff=b"R\t/\t/files/old\t/files/new\nM\tF\t/files/a\\0040b\t(+1)\n+\tF\t/files/added\n-\tF\t/files/gone\n";
        let paths = changed_paths(diff, mount).unwrap();
        for p in ["old", "new", "a b", "added", "gone"] {
            assert!(paths.contains(&mount.join(p)));
        }
        for byte in 1u8..=255 {
            if byte == b'/' || byte == b'.' {
                continue;
            }
            let input = format!("/files/\\{byte:04o}");
            assert_eq!(
                decode(input.as_bytes(), mount).unwrap(),
                mount.join(OsStr::from_bytes(&[byte]))
            );
        }
        for bad in [
            "R\tF\t/files/only\n",
            "X\tF\t/files/x\n",
            "M\tF\t/files/x",
            "M\tF\t/else/x\n",
            "M\tF\t/files/\\0800\n",
            "M\tF\t/files/../other\n",
            "M\tF\t/files/\\0000\n",
        ] {
            assert!(changed_paths(bad.as_bytes(), mount).is_err());
        }
    }

    fn fixture(t: &TempDir) -> (Owner, Root, Sources, Sources) {
        let path = t.join("mount");
        let root = Root {
            name: "files".into(),
            dataset: "pool/files".into(),
            path: path.clone(),
            include: vec!["/etc".into()],
            exclude: vec!["cache".into()],
        };
        let script = t.join("zfs");
        for name in ["airgap-old", "airgap-new"] {
            fs::create_dir_all(path.join(".zfs/snapshot").join(name)).unwrap();
        }
        stub(
            &script,
            r#"#!/bin/sh
set -e
dir=$(dirname "$0")
case "$1" in
 list) printf 'pool/files@airgap-old\npool/files@airgap-new\n' ;;
 holds) printf '%s\tairgap:%s\tdate\n' "$3" "$(echo "$3" | cut -d@ -f2)" ;;
 get)
    case "$5:$6" in
     org.airgap:owner:*) printf 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\tlocal\n' ;;
     mountpoint:*) echo "$dir/mount" ;;
     guid:pool/files) echo 1 ;;
     guid:*old) echo 2 ;;
     guid:*new) echo 3 ;;
     creation:*old) echo 4102444800 ;;
     creation:*new) echo 4102444801 ;;
     defer_destroy:*) echo off ;;
     *) exit 1 ;;
    esac ;;
 diff)
    test "$2" = -FH
    test "$3" = pool/files@airgap-old
    test "$4" = pool/files@airgap-new
    if test -e "$dir/warn"; then echo warning >&2; fi
    printf 'M\tF\t%s/mount/changed\n' "$dir" ;;
 release|destroy) echo "$*" >> "$dir/retired" ;;
 *) exit 1 ;;
esac
"#,
        );
        let zfs = Owner::stub(&script);
        let prepare = |name: &str| {
            zfs.prepare(
                std::slice::from_ref(&root.dataset),
                name,
                &"a".repeat(32),
                std::slice::from_ref(&root),
                None,
            )
            .unwrap()
        };
        let old = prepare("airgap-old");
        let new = prepare("airgap-new");
        (zfs, root, old, new)
    }

    #[test]
    fn reuse_needs_a_clean_diff_and_matching_held_file_identity() {
        let t = TempDir::new("zfs-diff");
        let (zfs, root, old, new) = fixture(&t);
        let dir = root.path.join(".zfs/snapshot/airgap-old");
        let anchor = File::open(&dir).unwrap();
        // The choice of live paths does not change which files a root names.
        assert!(old.roots.iter().all(|r| *r == root.mapping()));
        let mut reuse = Reuse::between(&zfs, &old, &new).unwrap();
        for name in ["clean", "changed", "replaced", "linked", "recent"] {
            fs::write(dir.join(name), b"abc").unwrap();
            let mut now = source_stat(&anchor, Some(OsStr::new(name))).unwrap();
            match name {
                "replaced" => now.st_ino += 1,
                "linked" => now.st_nlink = 2,
                "recent" => now.st_ctime = 4102444801,
                _ => {}
            }
            reuse.remember(
                root.name.clone(),
                name.as_bytes().to_vec(),
                Kind::File {
                    size: 3,
                    hash: [5; 32],
                    chunks: vec![],
                },
            );
            assert_eq!(
                reuse.unchanged(&root, name.as_bytes(), &now).is_some(),
                name == "clean"
            );
        }
        assert_eq!(reuse.saved, 3);
        let mut moved = old.clone();
        moved.roots[0].path.push("another");
        assert!(Reuse::between(&zfs, &moved, &new).is_err());
        fs::write(t.join("warn"), []).unwrap();
        assert!(Reuse::between(&zfs, &old, &new).is_err());
    }

    #[test]
    fn an_uncommitted_replacement_keeps_the_previous_base() {
        let t = TempDir::new("zfs-expired");
        let (zfs, _, old, new) = fixture(&t);
        Sources::finish(&zfs, Some(&new), Some(&old), false).unwrap();
        assert_eq!(
            fs::read_to_string(t.join("retired")).unwrap(),
            "destroy -d pool/files@airgap-new\nrelease airgap:airgap-new pool/files@airgap-new\n"
        );
    }

    #[test]
    fn retirement_needs_the_authenticated_snapshot_guid_and_owner() {
        let t = TempDir::new("zfs-ownership");
        let (zfs, root, old, new) = fixture(&t);
        let mut replaced = old.clone();
        replaced.datasets.get_mut(&root.dataset).unwrap().snapshot += 10;
        assert!(Reuse::between(&zfs, &replaced, &new).is_err());
        replaced.retire(&zfs).unwrap();
        let mut unrelated = old.clone();
        unrelated.owner = "f".repeat(32);
        unrelated.retire(&zfs).unwrap();
        assert!(
            zfs.prepare(
                &[root.dataset],
                &unrelated.name,
                &unrelated.owner,
                &[],
                None
            )
            .is_err()
        );
        assert!(!t.join("retired").exists());
        assert!(Sources::finish(&zfs, Some(&replaced), Some(&old), true).is_err());
        assert!(!t.join("retired").exists());
        Sources::finish(&zfs, Some(&new), Some(&old), true).unwrap();
        assert_eq!(
            fs::read_to_string(t.join("retired")).unwrap(),
            "destroy -d pool/files@airgap-old\nrelease airgap:airgap-old pool/files@airgap-old\n"
        );
    }
}
