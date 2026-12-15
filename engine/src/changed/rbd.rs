//! Incremental reads from a retained pair of Ceph user snapshots.
//! The operator keeps the mappings, snapshot names and CLI configuration stable.

use crate::exec::{self, Spec};
use crate::util::Res;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Image {
    cluster_fsid: String,
    pool: String,
    pool_id: u64,
    pool_ns: String,
    name: String,
    image_id: String,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Snapshot {
    image: Image,
    snap: String,
    snap_id: u64,
}

fn component(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

impl Snapshot {
    fn validate(&self) -> Res<()> {
        let i = &self.image;
        let fsid = &i.cluster_fsid;
        if fsid.len() != 36
            || !fsid.bytes().enumerate().all(|(n, b)| {
                if matches!(n, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
            || !i.pool_ns.is_empty()
            || i.image_id.is_empty()
            || !i.image_id.bytes().all(|b| b.is_ascii_hexdigit())
            || i.size == 0
            || !i.size.is_multiple_of(512)
            || ![&i.pool, &i.name, &self.snap]
                .into_iter()
                .all(|s| component(s))
            || self.snap_id == 0
            || self.snap_id >= u64::MAX - 2
        {
            return Err("need a named RBD v2 snapshot in the default namespace".into());
        }
        Ok(())
    }
}

fn inspect(file: &File) -> Res<Snapshot> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.file_type().is_block_device() {
        return Err("need a kernel RBD block device".into());
    }
    let dev = meta.rdev();
    let major = libc::major(dev);
    let minor = libc::minor(dev);
    let sys = format!("/sys/dev/block/{major}:{minor}");
    if fs::canonicalize(format!("{sys}/device/subsystem"))
        .as_deref()
        .ok()
        != Some(Path::new("/sys/bus/rbd"))
    {
        return Err("need a whole kernel RBD device".into());
    }
    // Pin the sysfs lookup to this open disk even if a forced unmap reused its device numbers.
    let mut sequence = 0u64;
    // SAFETY: BLKGETDISKSEQ from linux/fs.h writes one u64 to this live pointer.
    if unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            libc::_IOR::<u64>(0x12, 128),
            &mut sequence,
        )
    } != 0
    {
        return Err(format!("BLKGETDISKSEQ: {}", io::Error::last_os_error()));
    }
    let read = |field: &str| -> Res<String> {
        let v = fs::read_to_string(format!("{sys}/{field}"))
            .map_err(|e| format!("RBD {field}: {e}"))?;
        Ok(v.strip_suffix('\n').unwrap_or(&v).to_owned())
    };
    mapping(major, minor, sequence, read)
}

fn mapping(
    major: u32,
    minor: u32,
    sequence: u64,
    read: impl Fn(&str) -> Res<String>,
) -> Res<Snapshot> {
    let number = |field: &str| -> Res<u64> {
        read(field)?
            .parse()
            .map_err(|_| format!("invalid RBD {field}"))
    };
    if read("ro")? != "1"
        || number("device/major")? != u64::from(major)
        || number("device/minor")? != u64::from(minor)
        || number("diskseq")? != sequence
    {
        return Err("need a stable read-only kernel RBD snapshot".into());
    }
    let s = Snapshot {
        image: Image {
            cluster_fsid: read("device/cluster_fsid")?,
            pool: read("device/pool")?,
            pool_id: number("device/pool_id")?,
            pool_ns: read("device/pool_ns")?,
            name: read("device/name")?,
            image_id: read("device/image_id")?,
            size: number("device/size")?,
        },
        snap: read("device/current_snap")?,
        snap_id: number("device/snap_id")?,
    };
    s.validate()?;
    if number("size")?.checked_mul(512) != Some(s.image.size) || number("diskseq")? != sequence {
        return Err("RBD mapping changed".into());
    }
    Ok(s)
}

pub(super) fn identity(file: &File) -> Res<Value> {
    serde_json::to_value(inspect(file)?).map_err(|e| e.to_string())
}

fn command(program: &str, args: &[&str]) -> Res<Value> {
    let timeout = if args.first() == Some(&"diff") {
        600
    } else {
        60
    };
    let spec = Spec::read(program, Duration::from_secs(timeout));
    // Bound JSON expansion. Any partial output or nonzero status forces a full read.
    exec::stream(
        Command::new(program).args(args).args(["--format", "json"]),
        &spec,
        |reader| {
            let mut data = Vec::new();
            const LIMIT: u64 = 64 << 20;
            reader
                .take(LIMIT + 1)
                .read_to_end(&mut data)
                .map_err(|e| e.to_string())?;
            if data.len() as u64 > LIMIT {
                return Err("RBD report too large".into());
            }
            serde_json::from_slice(&data).map_err(|e| e.to_string())
        },
    )
    .map_err(|_| format!("{program} {} failed or returned invalid JSON", args[0]))
}

// Names can be reused. Match exactly one row by both ID and name and reject aliases.
fn named<'a>(rows: &'a Value, key: &str, name: &str, id_key: &str, id: u64) -> Res<&'a Value> {
    let mut found = rows
        .as_array()
        .ok_or("invalid Ceph list")?
        .iter()
        .filter(|row| row[key] == name || row[id_key] == id);
    let row = found.next().ok_or("missing Ceph object")?;
    if found.next().is_some() || row[key] != name || row[id_key] != id {
        return Err("ambiguous or replaced Ceph object".into());
    }
    Ok(row)
}

fn check_pair(
    left: &Snapshot,
    right: &Snapshot,
    image: &str,
    run: &mut impl FnMut(&str, &[&str]) -> Res<Value>,
) -> Res<Option<String>> {
    let i = &right.image;
    if run("ceph", &["fsid"])?["fsid"] != i.cluster_fsid {
        return Err("default Ceph cluster differs from RBD mapping".into());
    }
    named(
        &run("ceph", &["osd", "lspools"])?,
        "poolname",
        &i.pool,
        "poolnum",
        i.pool_id,
    )?;
    let info = run("rbd", &["info", image])?;
    if info["name"] != i.name || info["id"] != i.image_id || info["format"] != 2 {
        return Err("RBD image identity changed".into());
    }
    let mirror = match info.get("mirroring") {
        None => None,
        Some(m) if m["state"] == "disabled" => None,
        Some(m) if m["state"] == "enabled" && m["primary"] == true => Some(
            m["global_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("missing mirror ID")?
                .to_owned(),
        ),
        _ => return Err("RBD mirror is transitioning or secondary".into()),
    };
    // Default snap ls includes only user snapshots.
    let snaps = run("rbd", &["snap", "ls", image])?;
    for s in [left, right] {
        let row = named(&snaps, "name", &s.snap, "id", s.snap_id)?;
        if row["size"] != i.size || row.get("namespace").is_some_and(|ns| ns["type"] != "user") {
            return Err("RBD snapshot geometry or namespace changed".into());
        }
    }
    Ok(mirror)
}

fn extents(diff: &Value, size: u64) -> Res<Vec<(u64, u64)>> {
    let mut ranges = Vec::new();
    let mut end = 0;
    for row in diff.as_array().ok_or("incomplete RBD diff")? {
        let start = row["offset"].as_u64().ok_or("invalid RBD offset")?;
        let n = row["length"].as_u64().ok_or("invalid RBD length")?;
        if start < end
            || start >= size
            || n == 0
            || n > size - start
            || !(row["exists"].is_boolean()
                || matches!(row["exists"].as_str(), Some("true" | "false")))
        {
            return Err("invalid RBD extent".into());
        }
        // exists=false means a discard. Read the snapshot even when the old data was allocated.
        ranges.push((start, n));
        end = start + n;
    }
    Ok(ranges)
}

fn compare(
    left: &Snapshot,
    right: &Snapshot,
    mut run: impl FnMut(&str, &[&str]) -> Res<Value>,
) -> Res<Vec<(u64, u64)>> {
    left.validate()?;
    right.validate()?;
    if left.image != right.image || left.snap_id >= right.snap_id || left.snap == right.snap {
        return Err("RBD snapshots do not share a forward lineage".into());
    }
    let image = format!("{}/{}", right.image.pool, right.image.name);
    let target = format!("{image}@{}", right.snap);
    let before = check_pair(left, right, &image, &mut run)?;
    let diff = run("rbd", &["diff", "--from-snap", &left.snap, &target])?;
    let changes = extents(&diff, right.image.size)?;
    if check_pair(left, right, &image, &mut run)? != before {
        return Err("RBD mirror changed during diff".into());
    }
    Ok(changes)
}

pub(super) fn delta(file: &File, previous: &Value, current: &Value) -> Res<Vec<(u64, u64)>> {
    delta_with(file, previous, current, command)
}

pub(super) fn delta_with(
    file: &File,
    previous: &Value,
    current: &Value,
    run: impl FnMut(&str, &[&str]) -> Res<Value>,
) -> Res<Vec<(u64, u64)>> {
    let left: Snapshot = serde_json::from_value(previous.clone())
        .map_err(|_| "invalid prior RBD snapshot identity")?;
    let right = inspect(file)?;
    if serde_json::to_value(&right).map_err(|e| e.to_string())? != *current {
        return Err("RBD mapping changed before diff".into());
    }
    let changes = compare(&left, &right, run)?;
    if inspect(file)? != right {
        return Err("RBD mapping changed during diff".into());
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pair() -> (Snapshot, Snapshot) {
        let a = Snapshot {
            image: Image {
                cluster_fsid: "a34c6a86-48fb-4e03-a84d-199ab005b95b".into(),
                pool: "vms".into(),
                pool_id: 3,
                pool_ns: String::new(),
                name: "vm-123-disk-0".into(),
                image_id: "acc0123456".into(),
                size: 8192,
            },
            snap: "old".into(),
            snap_id: 123,
        };
        let b = Snapshot {
            snap: "new".into(),
            snap_id: 130,
            ..a.clone()
        };
        (a, b)
    }

    #[test]
    fn kernel_mapping_must_be_a_read_only_snapshot_of_the_open_disk() {
        let (_, right) = pair();
        let probe = |changed: &str, override_value: &str| {
            mapping(252, 16, 400, |field| {
                if field == changed {
                    return Ok(override_value.into());
                }
                Ok(match field {
                    "ro" => "1",
                    "device/major" => "252",
                    "device/minor" => "16",
                    "diskseq" => "400",
                    "device/cluster_fsid" => &right.image.cluster_fsid,
                    "device/pool" => "vms",
                    "device/pool_id" => "3",
                    "device/pool_ns" => "",
                    "device/name" => "vm-123-disk-0",
                    "device/image_id" => "acc0123456",
                    "device/size" => "8192",
                    "device/current_snap" => "new",
                    "device/snap_id" => "130",
                    "size" => "16",
                    _ => panic!("unexpected sysfs attribute {field}"),
                }
                .into())
            })
        };
        assert_eq!(probe("", "").unwrap(), right);
        for (field, wrong) in [
            ("ro", "0"),
            ("device/minor", "17"),
            ("device/major", "253"),
            ("diskseq", "401"),
            ("device/pool_ns", "other"),
            ("device/current_snap", "-"),
            ("device/snap_id", "18446744073709551614"),
            ("device/image_id", ""),
            ("device/cluster_fsid", ""),
            ("size", "8"),
        ] {
            assert!(probe(field, wrong).is_err(), "{field}");
        }
    }

    fn cli(tool: &str, args: &[&str]) -> Res<Value> {
        let (a, _) = pair();
        Ok(match (tool, args) {
            ("ceph", ["fsid"]) => json!({"fsid":a.image.cluster_fsid}),
            ("ceph", ["osd", "lspools"]) => json!([{"poolname":"vms","poolnum":3}]),
            ("rbd", ["info", "vms/vm-123-disk-0"]) => {
                json!({"name":a.image.name,"format":2,"id":a.image.image_id})
            }
            ("rbd", ["snap", "ls", "vms/vm-123-disk-0"]) => {
                json!([{"name":"old","id":123,"size":8192},{"name":"new","id":130,"size":8192}])
            }
            ("rbd", ["diff", "--from-snap", "old", "vms/vm-123-disk-0@new"]) => {
                json!([{"offset":0,"length":512,"exists":"true"},{"offset":4096,"length":4096,"exists":"false"}])
            }
            _ => panic!("unexpected command: {tool} {args:?}"),
        })
    }

    #[test]
    fn diff_rereads_data_and_discards_and_accepts_explicit_empty_diff() {
        let (a, b) = pair();
        assert_eq!(compare(&a, &b, cli).unwrap(), [(0, 512), (4096, 4096)]);
        assert_eq!(extents(&json!([]), 8192).unwrap(), []);
        assert!(
            compare(&a, &b, |tool, args| if args[0] == "diff" {
                Err("command failed".into())
            } else {
                cli(tool, args)
            })
            .is_err()
        );
    }

    #[test]
    fn reject_unsafe_mappings_and_reused_or_reversed_snapshots() {
        let (a, b) = pair();
        for field in ["-", "--other", "one@two", "foo/bar", "..", "", "a\nb"] {
            let mut bad = b.clone();
            bad.snap = field.into();
            assert!(bad.validate().is_err());
        }
        for id in [0, u64::MAX - 1, u64::MAX] {
            let mut bad = b.clone();
            bad.snap_id = id;
            assert!(bad.validate().is_err());
        }
        let mut bad = b.clone();
        bad.image.pool_ns = "tenant".into();
        assert!(bad.validate().is_err());
        let mut bad = b.clone();
        bad.image.image_id.clear();
        assert!(bad.validate().is_err());
        for (old, new) in [(&b, &a), (&b, &b), (&a, &bad)] {
            assert!(compare(old, new, |_, _| panic!("invalid lineage reached the CLI")).is_err());
        }
    }

    #[test]
    fn both_snapshots_and_cli_identity_must_match_on_each_side_of_the_diff() {
        let (a, b) = pair();
        for post in [false, true] {
            for (verb, path, wrong) in [
                ("fsid", "/fsid", json!("other")),
                ("osd", "/0/poolnum", json!(4)),
                ("info", "/id", json!("abcdef")),
                ("snap", "/0/id", json!(122)),
                ("snap", "/1/id", json!(131)),
                ("snap", "/1/size", json!(4096)),
                ("snap", "/1/name", json!("old")),
            ] {
                let mut diff_started = false;
                let result = compare(&a, &b, |tool, args| {
                    let mut output = cli(tool, args)?;
                    if args[0] == "diff" {
                        diff_started = true;
                    }
                    if args[0] == verb && diff_started == post {
                        *output.pointer_mut(path).unwrap() = wrong.clone();
                    }
                    Ok(output)
                });
                assert!(result.is_err(), "{verb} {path}");
                assert_eq!(diff_started, post);
            }
        }
    }

    #[test]
    fn mirror_failover_cannot_reuse_the_former_primarys_checkpoint() {
        let (a, b) = pair();
        let mut peer = b.clone();
        peer.image.cluster_fsid = "acd060ff-3786-4d74-ad1b-71a6c924a82d".into();
        assert!(
            compare(&a, &peer, |_, _| panic!(
                "different cluster reached the CLI"
            ))
            .is_err()
        );
        for (primary, id, ok) in [
            (true, "first", true),
            (false, "first", false),
            (true, "other", false),
        ] {
            let mut post = false;
            let result = compare(&a, &b, |tool, args| {
                let mut output = cli(tool, args)?;
                if args[0] == "diff" {
                    post = true;
                }
                if args[0] == "info" {
                    output["mirroring"] = json!({"state":"enabled","primary":!post || primary,"global_id":if post{id}else{"first"}});
                }
                Ok(output)
            });
            assert_eq!(result.is_ok(), ok);
        }
    }

    #[test]
    fn malformed_discard_or_overlap_invalidates_the_whole_map() {
        let first = json!({"offset":0,"length":512,"exists":true});
        for bad in [
            json!({"offset":256,"length":1,"exists":"false"}),
            json!({"offset":512,"length":0,"exists":true}),
            json!({"offset":512,"length":u64::MAX,"exists":false}),
            json!({"offset":512,"length":512}),
            json!({"offset":512,"length":512,"exists":"unknown"}),
            json!({"offset":1024,"length":1,"exists":false}),
        ] {
            assert!(extents(&json!([first, bad]), 1024).is_err());
        }
        assert!(extents(&Value::Null, 1024).is_err());
        assert!(extents(&json!({"extents":[]}), 1024).is_err());
    }

    #[test]
    fn every_small_discard_pattern_has_the_same_coverage_as_data() {
        for mask in 0..=255 {
            let rows: Vec<_> = (0..8)
                .map(|i| json!({"offset":512*i,"length":512,"exists":(mask & (1<<i))!=0}))
                .collect();
            assert_eq!(
                extents(&Value::Array(rows), 4096).unwrap(),
                (0..8).map(|i| (512 * i, 512)).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn regular_file_is_never_a_kernel_snapshot() {
        let tmp = crate::testdir::TempDir::new("rbd");
        let file = File::create(tmp.join("rbd0")).unwrap();
        assert!(identity(&file).is_err());
    }
}
