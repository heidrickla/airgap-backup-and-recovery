use super::*;
use serde_json::json;
use std::cell::RefCell;

const IMAGE: &str = "vm-rbd/vm-100-disk-0";
const ATTEMPT: &str = "airgap-native-aabb";
const TOKEN: &str = "rbd:02000000-0000-0000-0000-000000000003:4:1abc";

#[derive(Default)]
struct Cluster {
    calls: Vec<String>,
    temporary: bool,
    mapped: bool,
    map_failed_after_effect: bool,
    map_outcome_unknown: bool,
    unmap_fails: bool,
    create_fails: bool,
}

impl Cluster {
    fn run(&mut self, tool: &str, args: &[&str]) -> Res<Vec<u8>> {
        let operation = format!("{tool} {}", args.join(" "));
        self.calls.push(operation.clone());
        let args = args.strip_suffix(&["--format", "json"]).unwrap_or(args);
        let rows = match (tool, args) {
            ("ceph", ["fsid"]) => json!({"fsid":"02000000-0000-0000-0000-000000000003"}),
            ("ceph", ["osd", "lspools"]) => json!([{"poolname":"vm-rbd","poolnum":4}]),
            ("rbd", ["info", IMAGE]) => json!({"name":"vm-100-disk-0","id":"1abc","format":2}),
            ("rbd", ["snap", "ls", IMAGE]) => {
                let mut snapshots = vec![json!({"name":"operator-checkpoint","id":6})];
                if self.temporary {
                    snapshots.push(json!({"name":ATTEMPT,"id":9}));
                }
                json!(snapshots)
            }
            ("rbd", ["snap", "create", target]) if *target == format!("{IMAGE}@{ATTEMPT}") => {
                if self.create_fails {
                    return Err("ambiguous creation".into());
                }
                self.temporary = true;
                return Ok(Vec::new());
            }
            (
                "rbd",
                [
                    "device",
                    "map",
                    "--device-type",
                    "krbd",
                    "--read-only",
                    "--options",
                    "mount_timeout=30",
                    target,
                ],
            ) if *target == format!("{IMAGE}@{ATTEMPT}") => {
                if self.map_outcome_unknown {
                    return Err("mapping timed out before readback".into());
                }
                self.mapped = true;
                if self.map_failed_after_effect {
                    return Err("mapping reply lost".into());
                }
                return Ok(b"/dev/rbd7\n".to_vec());
            }
            ("rbd", ["device", "list", "--device-type", "krbd"]) => {
                let mut devices = vec![
                    json!({"pool":"vm-rbd","name":"vm-100-disk-0","namespace":"","snap":"operator-checkpoint","device":"/dev/rbd19"}),
                ];
                if self.mapped {
                    devices.push(json!({"pool":"vm-rbd","name":"vm-100-disk-0","namespace":"","snap":ATTEMPT,"device":"/dev/rbd7"}));
                }
                json!(devices)
            }
            ("rbd", ["device", "unmap", "--device-type", "krbd", "/dev/rbd7"]) => {
                if self.unmap_fails {
                    return Err("busy".into());
                }
                self.mapped = false;
                return Ok(Vec::new());
            }
            ("rbd", ["snap", "rm", target]) if *target == format!("{IMAGE}@{ATTEMPT}") => {
                assert!(!self.mapped);
                self.temporary = false;
                return Ok(Vec::new());
            }
            _ => panic!("unexpected Ceph request: {operation}"),
        };
        serde_json::to_vec(&rows).map_err(|e| e.to_string())
    }
}

fn verify_mapping(path: &Path, id: &RbdIdentity, snap_id: u64) -> Res<()> {
    assert_eq!(path, Path::new("/dev/rbd7"));
    assert_eq!(id.token(), TOKEN);
    assert_eq!(snap_id, 9);
    Ok(())
}

#[test]
fn successful_capture_checks_read_only_mapping_and_removes_only_its_snapshot() {
    let cluster = RefCell::new(Cluster::default());
    let mut run = |tool: &str, args: &[&str]| cluster.borrow_mut().run(tool, args);
    let image = Rbd::parse(IMAGE).unwrap();
    assert_eq!(image.identity(&mut run).unwrap().token(), TOKEN);
    image
        .capture(
            ATTEMPT,
            TOKEN,
            &mut run,
            verify_mapping,
            |path, id, snap_id| {
                assert_eq!(path, Path::new("/dev/rbd7"));
                assert_eq!(id.token(), TOKEN);
                assert_eq!(snap_id, 9);
                assert!(cluster.borrow().mapped);
                Ok(())
            },
        )
        .unwrap();
    let cluster = cluster.into_inner();
    assert!(!cluster.temporary && !cluster.mapped);
    assert!(
        cluster
            .calls
            .iter()
            .all(|call| !call.contains("operator-checkpoint"))
    );
}

#[test]
fn borrowed_cinder_snapshot_retains_provider_snapshot_and_unmaps_only_its_own_device() {
    let image = Rbd::parse(IMAGE).unwrap();
    for (existing, lost) in [(false, false), (true, false), (false, true)] {
        let mut cluster = Cluster {
            temporary: true,
            mapped: existing,
            map_failed_after_effect: lost,
            ..Cluster::default()
        };
        let mut run = |tool: &str, args: &[&str]| cluster.run(tool, args);
        let id = image.identity(&mut run).unwrap();
        let result = image.with_mapping(
            &MappedSnapshot {
                name: ATTEMPT,
                id: &id,
                snap_id: 9,
                owned: false,
            },
            &mut run,
            verify_mapping,
            |path, id, snap_id| {
                assert!(!lost && !existing);
                verify_mapping(path, id, snap_id)
            },
        );
        assert_eq!(result.is_ok(), !existing && !lost);
        assert!(cluster.temporary);
        assert_eq!(cluster.mapped, existing || lost);
        assert!(
            cluster
                .calls
                .iter()
                .all(|call| !call.starts_with("rbd snap rm"))
        );
        assert_eq!(
            cluster
                .calls
                .iter()
                .filter(|call| call.starts_with("rbd device unmap"))
                .count(),
            usize::from(!existing && !lost)
        );
    }
}

#[test]
fn failed_backup_and_lost_map_reply_both_remove_owned_temporary_resources() {
    for lost in [false, true] {
        let mut cluster = Cluster {
            map_failed_after_effect: lost,
            ..Cluster::default()
        };
        let result = Rbd::parse(IMAGE).unwrap().capture(
            ATTEMPT,
            TOKEN,
            &mut |tool, args| cluster.run(tool, args),
            verify_mapping,
            |_, _, _| {
                assert!(!lost);
                Err("store verification failed".into())
            },
        );
        let error = result.unwrap_err();
        assert!(error.contains(if lost {
            "reply lost"
        } else {
            "verification failed"
        }));
        assert!(!cluster.temporary && !cluster.mapped);
    }
}

#[test]
fn busy_unmap_keeps_snapshot_and_exact_recovery_hint() {
    let mut cluster = Cluster {
        unmap_fails: true,
        ..Cluster::default()
    };
    let err = Rbd::parse(IMAGE)
        .unwrap()
        .capture(
            ATTEMPT,
            TOKEN,
            &mut |tool, args| cluster.run(tool, args),
            verify_mapping,
            |_, _, _| Ok(()),
        )
        .unwrap_err();
    assert!(err.contains("Backup committed and verified"));
    assert!(err.contains(&format!("{IMAGE}@{ATTEMPT}")));
    assert!(cluster.temporary && cluster.mapped);
    assert!(
        !cluster
            .calls
            .iter()
            .any(|call| call.starts_with("rbd snap rm"))
    );
}

#[test]
fn uncertain_mapping_and_reused_device_leave_the_snapshot_for_recovery() {
    for unknown in [false, true] {
        let mut cluster = Cluster {
            map_outcome_unknown: unknown,
            ..Cluster::default()
        };
        let error = Rbd::parse(IMAGE)
            .unwrap()
            .capture(
                ATTEMPT,
                TOKEN,
                &mut |tool, args| cluster.run(tool, args),
                |_, _, _| Err("device now belongs to a different cluster".into()),
                |_, _, _| Ok(()),
            )
            .unwrap_err();
        assert!(error.contains(if unknown {
            "cannot rule out a mapping"
        } else {
            "different cluster"
        }));
        assert!(cluster.temporary);
        assert!(
            !cluster
                .calls
                .iter()
                .any(|call| call.starts_with("rbd snap rm"))
        );
        assert!(
            !cluster
                .calls
                .iter()
                .any(|call| call.starts_with("rbd device unmap"))
        );
    }
}

#[test]
fn identity_mismatch_collision_and_ambiguous_creation_do_not_destroy_anything() {
    for (token, temporary, create_fails) in [
        (TOKEN, true, false),
        ("rbd:wrong", false, false),
        (TOKEN, false, true),
    ] {
        let mut cluster = Cluster {
            temporary,
            create_fails,
            ..Cluster::default()
        };
        assert!(
            Rbd::parse(IMAGE)
                .unwrap()
                .capture(
                    ATTEMPT,
                    token,
                    &mut |tool, args| cluster.run(tool, args),
                    verify_mapping,
                    |_, _, _| panic!("must not back up"),
                )
                .is_err()
        );
        assert!(
            !cluster
                .calls
                .iter()
                .any(|call| call.starts_with("rbd snap rm"))
        );
        assert_eq!(cluster.temporary, temporary);
    }
    for malformed in [
        "/vm",
        "--pool/vm",
        "pool/ns/vm",
        "pool/image@older",
        "pool/../image",
    ] {
        assert!(Rbd::parse(malformed).is_err(), "{malformed}");
    }
}
