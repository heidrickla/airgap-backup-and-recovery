//! Incremental reads from two retained, active, read-only LVM thin snapshots.
//! Keep both snapshots unchanged through the read. Only the pool metadata
//! snapshot belongs to the delta adapter. Online capture owns one transient thin LV.

use crate::exec::{self, Spec};
use crate::util::Res;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const SECTOR: u64 = 512;
const BAD: &str = "invalid thin provisioning metadata";

fn number(s: &str) -> Res<u64> {
    s.parse().map_err(|_| BAD.into())
}

fn read(path: &str) -> Res<String> {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("{path}: {e}"))
}

fn command(program: &str, args: &[&str]) -> Res<String> {
    let spec = if args[0] == "message" || matches!(program, "lvcreate" | "lvremove") {
        Spec::change(program, Duration::from_secs(30))
    } else {
        Spec::read(program, Duration::from_secs(30))
    };
    let output = exec::run_once(
        Command::new(program).args(args).env("LC_ALL", "C"),
        None,
        &spec,
    )?;
    if output.code != Some(0) || output.killed.is_some() {
        if args[0] == "message" {
            return Err(format!("check {} after failed {}", args[1], args[3]));
        }
        return Err(format!("{program} {} failed", args[0]));
    }
    String::from_utf8(output.stdout).map_err(|_| BAD.into())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Snapshot {
    boot: String,
    sequence: u64,
    minor: u32,
    vg: String,
    origin: String,
    pool: String,
    lv: String,
    pool_device: String,
    thin: u64,
    bytes: u64,
    mapped_sectors: u64,
}

fn compatible(left: &Snapshot, right: &Snapshot) -> bool {
    left.boot == right.boot
        && left.sequence != right.sequence
        && left.vg == right.vg
        && left.origin == right.origin
        && left.pool == right.pool
        && left.pool_device == right.pool_device
        && left.lv != right.lv
        && left.thin != right.thin
        && left.bytes == right.bytes
}

// A name or thin ID may be reused. Match the open device to one active LV
// and the kernel table to LVM's own UUIDs.
fn lv(report: &str, major: u32, minor: u32) -> Res<Value> {
    let json: Value = serde_json::from_str(report).map_err(|_| BAD)?;
    let rows = json["report"][0]["lv"].as_array().ok_or(BAD)?;
    let (major, minor) = (major.to_string(), minor.to_string());
    let mut found = rows
        .iter()
        .filter(|v| v["lv_kernel_major"] == major && v["lv_kernel_minor"] == minor);
    let row = found
        .next()
        .ok_or("no active LVM snapshot for this device")?;
    if found.next().is_some()
        || !row["lv_attr"]
            .as_str()
            .unwrap_or_default()
            .starts_with("Vr")
    {
        return Err("expected one read-only thin volume".into());
    }
    Ok(row.clone())
}

fn uuid(row: &Value, key: &str) -> Res<String> {
    let id = row[key].as_str().ok_or(BAD)?.replace('-', "");
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!("no valid {key} for this thin snapshot"));
    }
    Ok(id)
}

fn report_rows(filter: &[&str]) -> Res<Vec<Value>> {
    let mut args = vec![
        "--reportformat",
        "json",
        "--units",
        "b",
        "--nosuffix",
        "-o",
        "lv_name,lv_uuid,lv_attr,lv_tags,lv_size,origin_uuid,pool_lv,data_percent,metadata_percent",
    ];
    args.extend_from_slice(filter);
    let data = command("lvs", &args)?;
    let json: Value = serde_json::from_str(&data).map_err(|e| e.to_string())?;
    json["report"][0]["lv"]
        .as_array()
        .cloned()
        .ok_or(BAD.into())
}

fn report(target: &str) -> Res<Value> {
    match report_rows(&[target])?.as_slice() {
        [row] => Ok(row.clone()),
        _ => Err(format!("expected exactly one logical volume for {target}")),
    }
}

fn check_space(origin: &Value, pool: &Value) -> Res<()> {
    let field = |v: &Value, k: &str| v[k].as_str().and_then(|s| s.parse::<f64>().ok()).ok_or(BAD);
    let size = field(origin, "lv_size")?;
    let capacity = field(pool, "lv_size")?;
    let used = field(pool, "data_percent")?;
    let metadata = field(pool, "metadata_percent")?;
    if !(size > 0.0
        && capacity.is_finite()
        && (0.0..80.0).contains(&metadata)
        && (0.0..90.0).contains(&used)
        && capacity * (90.0 - used) / 100.0 >= size)
    {
        return Err("thin pool needs room for a full volume of changes plus reserve".into());
    }
    Ok(())
}

fn owned(row: &Value, origin: &str, tag: &str) -> bool {
    row["origin_uuid"] == origin
        && row["lv_attr"].as_str().is_some_and(|a| a.starts_with("Vr"))
        && row["lv_tags"]
            .as_str()
            .is_some_and(|s| s.split(',').any(|v| v == tag))
}

// A transient snapshot supplies one crash-consistent volume. Retained
// snapshots for incremental pairs still belong to image-backup's caller.
pub(crate) fn online(name: &str, target: &str) -> Res<()> {
    online_checked(name, target, None)
}

pub(super) fn probe_online(target: &str) -> Res<String> {
    uuid(&online_origin(target)?.1, "lv_uuid")
}

fn online_origin(target: &str) -> Res<(&str, Value)> {
    let valid = crate::paths::valid_vm_name;
    let (vg, lv) = target.split_once('/').ok_or("expected VG/LV")?;
    if !valid(vg) || !valid(lv) {
        return Err("invalid LVM source name".into());
    }
    let origin = report(target)?;
    let attr = origin["lv_attr"].as_str().unwrap_or_default();
    let pool = origin["pool_lv"]
        .as_str()
        .filter(|s| valid(s))
        .ok_or("expected thin volume")?;
    if !attr.starts_with("Vw") || attr.as_bytes().get(4) != Some(&b'a') || origin["lv_name"] != lv {
        return Err("expected an active writable thin volume".into());
    }
    check_space(&origin, &report(&format!("{vg}/{pool}"))?)?;
    Ok((vg, origin))
}

pub(super) fn online_checked(name: &str, target: &str, selected: Option<&str>) -> Res<()> {
    let valid = crate::paths::valid_vm_name;
    if !valid(name) || !valid(&format!("lvm-{name}")) {
        return Err("invalid LVM backup name".into());
    }
    let _engine = crate::util::engine_lock()?;
    let (vg, origin) = online_origin(target)?;
    let identity = uuid(&origin, "lv_uuid")?;
    if selected.is_some_and(|expected| expected != identity) {
        return Err("LVM origin identity differs from the selected source".into());
    }
    let id = origin["lv_uuid"].as_str().ok_or(BAD)?;
    let tag = format!(
        "airgap_{}",
        crate::store::crypto::to_hex(&crate::store::crypto::random::<12>())
    );
    let snapshot = format!("{vg}/{tag}");
    let filter = format!("vg_name={vg} && lv_name={tag}");
    let verify = || -> Res<Option<String>> {
        let rows = report_rows(&["--select", &filter])?;
        match rows.as_slice() {
            [] => Ok(None),
            [r] if owned(r, id, &tag) => {
                uuid(r, "lv_uuid")?;
                Ok(Some(r["lv_uuid"].as_str().ok_or(BAD)?.to_owned()))
            }
            _ => Err(format!("refusing unrecognized snapshot {snapshot}")),
        }
    };
    if verify()?.is_some() {
        return Err("temporary LVM snapshot name already exists".into());
    }
    if uuid(&report(target)?, "lv_uuid")? != identity {
        return Err("LVM origin changed before snapshot creation".into());
    }
    eprintln!("creating temporary read-only snapshot {snapshot}");
    let created = command(
        "lvcreate",
        &[
            "--snapshot",
            "-pr",
            "-kn",
            "-ay",
            "--addtag",
            &tag,
            "-n",
            &tag,
            target,
        ],
    );
    let mut expected = None;
    let result = (|| {
        created?;
        expected = verify()?;
        let raw = expected
            .as_deref()
            .ok_or("temporary LVM snapshot was not found")?;
        let path = format!("/dev/{snapshot}");
        super::backup_locked(
            "lvm",
            name,
            Path::new(&path),
            None,
            Some(&raw.replace('-', "")),
        )
    })();
    let cleanup: Res<()> = (|| {
        let Some(actual) = verify()? else {
            return Ok(());
        };
        if expected.as_ref().is_some_and(|id| *id != actual) {
            return Err("snapshot identity changed".into());
        }
        // Match the UUID under LVM's lock in case the name was reassigned.
        let selector = format!("{filter} && lv_uuid={actual}");
        command("lvremove", &["-y", "--select", &selector])?;
        let remaining = command("lvs", &["--noheadings", "-o", "lv_uuid", vg])?;
        if remaining.lines().any(|id| id.trim() == actual) {
            return Err("temporary snapshot still exists".into());
        }
        Ok(())
    })();
    if let Err(e) = cleanup {
        return Err(format!(
            "backup result {result:?}; check temporary snapshot {snapshot}: {e}"
        ));
    }
    result
}

#[test]
fn transient_snapshot_guards() {
    let origin = serde_json::json!({"lv_size":"100"});
    let mut pool =
        serde_json::json!({"lv_size":"1000","data_percent":"79","metadata_percent":"10"});
    assert!(check_space(&origin, &pool).is_ok());
    for value in ["81", "NaN", "-1", ""] {
        pool["data_percent"] = serde_json::json!(value);
        assert!(check_space(&origin, &pool).is_err());
    }
    let r = serde_json::json!({"origin_uuid":"src","lv_attr":"Vri-a-tz--","lv_tags":"other,mine"});
    assert!(owned(&r, "src", "mine"));
    assert!(!owned(&r, "src", "min"));
    assert!(!owned(&r, "else", "mine"));
}

fn dm_path(device: &str) -> Res<String> {
    let (major, minor) = device.split_once(':').ok_or(BAD)?;
    let path = format!("/dev/dm-{}", number(minor)?);
    let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_block_device()
        || u64::from(libc::major(meta.rdev())) != number(major)?
        || u64::from(libc::minor(meta.rdev())) != number(minor)?
    {
        return Err(BAD.into());
    }
    Ok(path)
}

fn status(path: &str) -> Res<String> {
    command("dmsetup", &["status", "--noflush", path])
}

fn inspect(mut file: &File) -> Res<Snapshot> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.file_type().is_block_device() {
        return Err("expected an LVM block device".into());
    }
    let (major, minor) = (libc::major(meta.rdev()), libc::minor(meta.rdev()));
    let dev = format!("{major}:{minor}");
    let sys = format!("/sys/dev/block/{dev}");
    let path = dm_path(&dev)?;
    let report = command(
        "lvs",
        &[
            "--reportformat",
            "json",
            "--options",
            "vg_uuid,origin_uuid,pool_lv_uuid,lv_uuid,lv_attr,lv_kernel_major,lv_kernel_minor",
        ],
    )?;
    let row = lv(&report, major, minor)?;
    let (vg, origin, pool, lv) = (
        uuid(&row, "vg_uuid")?,
        uuid(&row, "origin_uuid")?,
        uuid(&row, "pool_lv_uuid")?,
        uuid(&row, "lv_uuid")?,
    );
    if read(&format!("{sys}/dm/uuid"))? != format!("LVM-{vg}{lv}")
        || read(&format!("{sys}/ro"))? != "1"
    {
        return Err("LVM snapshot does not match the read-only device".into());
    }
    let table = command("dmsetup", &["table", &path])?;
    // An external origin makes even unmapped sectors significant.
    let ["0", sectors, "thin", pool_device, thin] =
        table.split_whitespace().collect::<Vec<_>>()[..]
    else {
        return Err("expected one thin target without an external origin".into());
    };
    if read(&format!("/sys/dev/block/{pool_device}/dm/uuid"))? != format!("LVM-{vg}{pool}-tpool") {
        return Err("thin pool identity changed".into());
    }
    let state = status(&path)?;
    let ["0", size, "thin", mapped, _] = state.split_whitespace().collect::<Vec<_>>()[..] else {
        return Err(BAD.into());
    };
    let position = file.stream_position().map_err(|e| e.to_string())?;
    let bytes = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(position))
        .map_err(|e| e.to_string())?;
    if size != sectors || bytes == 0 || number(size)?.checked_mul(SECTOR) != Some(bytes) {
        return Err("inconsistent thin device size".into());
    }

    // Require a continuous activation and reject evidence of any writes or
    // discards, including a snapshot made writable and later set read-only.
    let stats = read(&format!("{sys}/stat"))?;
    let fields = stats.split_whitespace().collect::<Vec<_>>();
    if fields.len() < 15 || [4, 6, 11, 13].into_iter().any(|i| fields[i] != "0") {
        return Err("thin snapshot write history is not clean".into());
    }
    Ok(Snapshot {
        boot: read("/proc/sys/kernel/random/boot_id")?,
        sequence: number(&read(&format!("{sys}/diskseq"))?)?,
        minor,
        vg,
        origin,
        pool,
        lv,
        pool_device: pool_device.into(),
        thin: number(thin)?,
        bytes,
        mapped_sectors: number(mapped)?,
    })
}

pub(super) fn identity(file: &File) -> Res<Value> {
    serde_json::to_value(inspect(file)?).map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq)]
struct PoolStatus {
    transaction: u64,
    held: Option<u64>,
}

fn pool_status(line: &str) -> Res<PoolStatus> {
    let [
        "0",
        _,
        "thin-pool",
        transaction,
        _,
        _,
        root,
        "rw",
        _,
        _,
        "-",
        ..,
    ] = line.split_whitespace().collect::<Vec<_>>()[..]
    else {
        return Err("thin pool not healthy".into());
    };
    Ok(PoolStatus {
        transaction: number(transaction)?,
        held: if root == "-" {
            None
        } else {
            Some(number(root)?)
        },
    })
}

struct Reservation<'a> {
    pool: &'a str,
    active: bool,
}

impl Reservation<'_> {
    fn release(&mut self) -> Res<()> {
        // Never retry a release with an uncertain outcome. Another process
        // may already have reserved a new root.
        self.active = false;
        command(
            "dmsetup",
            &["message", self.pool, "0", "release_metadata_snap"],
        )
        .map(|_| ())
        .map_err(|e| format!("check metadata reservation on {}: {e}", self.pool))
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.release();
        }
    }
}

fn with_metadata<T>(pool: &str, consume: impl FnOnce(u64) -> Res<T>) -> Res<T> {
    let before = pool_status(&status(pool)?)?;
    if before.held.is_some() {
        return Err("thin pool metadata already reserved".into());
    }
    command("dmsetup", &["message", pool, "0", "reserve_metadata_snap"])?;
    let mut guard = Reservation { pool, active: true };
    let result = (|| {
        let held = pool_status(&status(pool)?)?;
        if held.held.is_none() || held.transaction != before.transaction {
            return Err("thin metadata changed while reserving".into());
        }
        let result = consume(held.transaction);
        let after = pool_status(&status(pool)?)?;
        if after.held != held.held {
            guard.active = false;
            return Err("thin metadata reservation changed".into());
        }
        if held.transaction != after.transaction {
            return Err("thin pool transaction changed".into());
        }
        result
    })();
    if guard.active {
        guard.release()?;
    }
    result
}

pub(super) fn delta(file: &File, previous: &Value, current: &Value) -> Res<Vec<(u64, u64)>> {
    let left: Snapshot = serde_json::from_value(previous.clone())
        .map_err(|_| "missing prior thin snapshot identity")?;
    let right = inspect(file)?;
    if serde_json::to_value(&right).map_err(|e| e.to_string())? != *current
        || !compatible(&left, &right)
    {
        return Err("thin snapshots do not share a stable origin and geometry".into());
    }
    let prior = File::open(format!("/dev/dm-{}", left.minor))
        .map_err(|e| format!("retained thin snapshot: {e}"))?;
    if inspect(&prior)? != left {
        return Err("retained thin snapshot changed".into());
    }
    let pool = dm_path(&right.pool_device)?;
    let table = command("dmsetup", &["table", &pool])?;
    let ["0", _, "thin-pool", meta, _, sectors, _, ..] =
        table.split_whitespace().collect::<Vec<_>>()[..]
    else {
        return Err(BAD.into());
    };
    let metadata = dm_path(meta)?;
    let block = number(sectors)?;
    if !(128..=2_097_152).contains(&block) || !block.is_multiple_of(128) {
        return Err(BAD.into());
    }
    let changes = with_metadata(&pool, |transaction| {
        let spec = Spec::read("thin_delta", Duration::from_secs(600));
        exec::stream(
            Command::new("thin_delta").args([
                "--metadata-snap",
                "--snap1",
                &left.thin.to_string(),
                "--snap2",
                &right.thin.to_string(),
                &metadata,
            ]),
            &spec,
            |reader| parse(reader, &left, &right, transaction, block),
        )
    })?;
    if inspect(&prior)? != left || inspect(file)? != right {
        return Err("thin snapshot identity changed during comparison".into());
    }
    Ok(changes)
}

// thin_delta's simple XML is one element per line. Accept its exact numeric
// schema and complete envelope, rejecting verbose or unfamiliar formats.
fn attribute(field: &str, name: &str) -> Res<u64> {
    let (key, value) = field.split_once('=').ok_or(BAD)?;
    if key != name {
        return Err(BAD.into());
    }
    number(
        value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .ok_or(BAD)?,
    )
}

fn parse(
    reader: &mut dyn Read,
    left: &Snapshot,
    right: &Snapshot,
    transaction: u64,
    sectors: u64,
) -> Res<Vec<(u64, u64)>> {
    let mut lines = BufReader::new(reader).lines();
    let mut next = || lines.next().ok_or(BAD)?.map_err(|e| e.to_string());
    let header = next()?;
    let ["<superblock", "uuid=\"\"", time, tx, block, count] = header
        .trim()
        .strip_suffix('>')
        .ok_or(BAD)?
        .split_whitespace()
        .collect::<Vec<_>>()[..]
    else {
        return Err(BAD.into());
    };
    attribute(time, "time")?;
    attribute(count, "nr_data_blocks")?;
    if attribute(tx, "transaction")? != transaction
        || attribute(block, "data_block_size")? != sectors
        || next()?.trim() != format!("<diff left=\"{}\" right=\"{}\">", left.thin, right.thin)
    {
        return Err("thin_delta returned another transaction, geometry or pair".into());
    }
    let bytes = sectors.checked_mul(SECTOR).filter(|n| *n != 0).ok_or(BAD)?;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let (mut end, mut old, mut new) = (0, 0, 0);
    loop {
        let line = next()?;
        let line = line.trim();
        if line == "</diff>" {
            break;
        }
        let [kind, start, len] = line
            .strip_suffix("/>")
            .ok_or(BAD)?
            .split_whitespace()
            .collect::<Vec<_>>()[..]
        else {
            return Err(BAD.into());
        };
        let begin = attribute(start, "begin")?;
        let length = attribute(len, "length")?;
        if length == 0 || begin < end {
            return Err(BAD.into());
        }
        end = begin.checked_add(length).ok_or(BAD)?;
        if end > right.bytes.div_ceil(bytes) {
            return Err(BAD.into());
        }
        match kind {
            "<same" | "<different" => {
                old += length;
                new += length;
            }
            "<left_only" => old += length,
            "<right_only" => new += length,
            _ => return Err(BAD.into()),
        }
        if kind != "<same" {
            let start = begin * bytes;
            let stop = end.saturating_mul(bytes).min(right.bytes);
            if let Some((offset, length)) = ranges.last_mut()
                && *offset + *length == start
            {
                *length = stop - *offset;
            } else {
                ranges.push((start, stop - start));
            }
        }
    }
    // Holes shared by the two devices are omitted. Compare the totals to
    // both kernel targets to catch a missing extent even in well-formed XML.
    if next()?.trim() != "</superblock>"
        || lines.next().is_some()
        || old * sectors != left.mapped_sectors
        || new * sectors != right.mapped_sectors
    {
        return Err("incomplete thin_delta report".into());
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = 128 * SECTOR;
    const REPORT: &str = r#"<superblock uuid="" time="9" transaction="44" data_block_size="128" nr_data_blocks="0">
  <diff left="7" right="8">
    <same begin="0" length="2"/>
    <left_only begin="2" length="1"/>
    <different begin="3" length="1"/>
    <right_only begin="5" length="1"/>
  </diff>
</superblock>"#;

    fn pair() -> (Snapshot, Snapshot) {
        let left = Snapshot {
            boot: "boot".into(),
            sequence: 1,
            minor: 7,
            vg: "vg".into(),
            origin: "origin".into(),
            pool: "pool".into(),
            lv: "a".into(),
            pool_device: "253:1".into(),
            thin: 7,
            bytes: 5 * BLOCK + SECTOR,
            mapped_sectors: 4 * 128,
        };
        let right = Snapshot {
            sequence: 2,
            minor: 8,
            lv: "b".into(),
            thin: 8,
            ..left.clone()
        };
        (left, right)
    }

    fn fixture(xml: &str) -> Res<Vec<(u64, u64)>> {
        let (left, right) = pair();
        parse(&mut xml.as_bytes(), &left, &right, 44, 128)
    }

    #[test]
    fn thin_delta_rereads_discards_and_clips_the_last_block() {
        assert_eq!(
            fixture(REPORT).unwrap(),
            vec![(2 * BLOCK, 2 * BLOCK), (5 * BLOCK, SECTOR)]
        );
    }

    #[test]
    fn uncertainty_rejects_the_entire_delta() {
        for (from, to) in [
            ("</superblock>", ""),
            ("</diff>", ""),
            ("left=\"7\"", "left=\"8\""),
            ("transaction=\"44\"", "transaction=\"43\""),
            ("size=\"128\"", "size=\"256\""),
            ("<same", "<unknown"),
            ("begin=\"2\"", "begin=\"1\""),
            ("length=\"2\"", "length=\"0\""),
            ("begin=\"5\"", "begin=\"6\""),
            ("begin=\"5\"", "begin=\"18446744073709551615\""),
            ("<different begin=\"3\" length=\"1\"/>", ""),
            ("left_only", "right_only"),
            ("</superblock>", "</superblock>\n<extra/>"),
        ] {
            assert!(
                fixture(&REPORT.replace(from, to)).is_err(),
                "{from} to {to}"
            );
        }
    }

    #[test]
    fn every_sparse_three_block_pair_matches_the_sector_reference() {
        for mut cases in 0..125 {
            let (mut left, mut right) = pair();
            left.mapped_sectors = 0;
            right.mapped_sectors = 0;
            let mut xml = REPORT.split("<same").next().unwrap().to_string();
            let mut expected = [false; 3];
            for (index, changed) in expected.iter_mut().enumerate() {
                let kind = ["", "same", "different", "left_only", "right_only"][cases % 5];
                cases /= 5;
                if kind.is_empty() {
                    continue;
                }
                if kind != "right_only" {
                    left.mapped_sectors += 128;
                }
                if kind != "left_only" {
                    right.mapped_sectors += 128;
                }
                *changed = kind != "same";
                xml.push_str(&format!("<{kind} begin=\"{index}\" length=\"1\"/>\n"));
            }
            xml.push_str("</diff>\n</superblock>");
            let ranges = parse(&mut xml.as_bytes(), &left, &right, 44, 128).unwrap();
            let mut seen = [false; 3];
            for (offset, length) in ranges {
                seen[(offset / BLOCK) as usize..((offset + length) / BLOCK) as usize].fill(true)
            }
            assert_eq!(seen, expected);
        }
    }

    #[test]
    fn regenerated_devices_and_unrelated_origins_cannot_supply_a_base() {
        let (left, right) = pair();
        assert!(compatible(&left, &right));
        for other in [
            Snapshot {
                origin: "other".into(),
                ..right.clone()
            },
            Snapshot {
                pool: "other".into(),
                ..right.clone()
            },
            Snapshot {
                boot: "other".into(),
                ..right.clone()
            },
            Snapshot {
                sequence: 1,
                ..right.clone()
            },
            Snapshot {
                lv: "a".into(),
                ..right.clone()
            },
            Snapshot {
                thin: 7,
                ..right.clone()
            },
            Snapshot {
                bytes: BLOCK,
                ..right.clone()
            },
        ] {
            assert!(!compatible(&left, &other))
        }
        let report = r#"{"report":[{"lv":[{"lv_kernel_major":"253","lv_kernel_minor":"7","lv_attr":"Vri-a-tz--"}]}]}"#;
        assert!(lv(report, 253, 7).is_ok());
        assert!(lv(report, 253, 8).is_err());
        assert!(lv(&report.replace("Vr", "Vw"), 253, 7).is_err());
    }

    #[test]
    fn pool_status_identifies_a_reserved_or_unhealthy_pool() {
        let status =
            "0 65536 thin-pool 44 4/1024 100/512 - rw discard_passdown queue_if_no_space - 5";
        assert_eq!(pool_status(status).unwrap().held, None);
        assert_eq!(
            pool_status(&status.replace("- rw", "17 rw")).unwrap().held,
            Some(17)
        );
        assert!(pool_status(&status.replace("- 5", "needs_check 5")).is_err());
    }
}
