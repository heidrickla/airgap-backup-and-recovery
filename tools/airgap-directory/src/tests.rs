use crate::model::*;
use crate::operations::*;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

const NOW: u64 = 1_800_000_000;
const ROOT: &str = "forest.test";
const ROOT_GUID: &str = "11111111-1111-1111-1111-111111111111";
const OLD: &str = "old.forest.test";
const OLD_GUID: &str = "22222222-2222-2222-2222-222222222222";
const NEW: &str = "newdc.forest.test";
const NEW_GUID: &str = "33333333-3333-3333-3333-333333333333";
const MACHINE: &str = "44444444-4444-4444-4444-444444444444";
const MAC: &str = "001122334455";
const OLD_IP: Ipv4Addr = Ipv4Addr::new(10, 99, 1, 2);
const NEW_IP: Ipv4Addr = Ipv4Addr::new(10, 99, 1, 3);

fn plan() -> Plan {
    let controller = Controller {
        guid: OLD_GUID.into(),
        read_only: false,
        created_at: NOW - 86400,
    };
    Plan {
        schema: 1,
        id: "directory-lab".into(),
        issued_at: NOW - 60,
        expires_at: NOW + 60,
        forest: Forest {
            dns_name: ROOT.into(),
            directory_guid: ROOT_GUID.into(),
            observed_at: NOW - 100,
            complete: true,
            tombstone_days: 180,
            domains: BTreeMap::from([(
                ROOT.into(),
                Domain {
                    directory_guid: ROOT_GUID.into(),
                    parent: None,
                    controllers: BTreeMap::from([(OLD.into(), controller)]),
                },
            )]),
        },
        scope: Scope::Controller {
            domain: ROOT.into(),
        },
        isolation: Isolation {
            id: "switch-port-review".into(),
            reviewed_at: NOW - 50,
            network: Ipv4Addr::new(10, 99, 1, 0),
            prefix: 24,
            peers: BTreeMap::from([(OLD.into(), OLD_IP)]),
        },
        targets: vec![Target {
            id: "target-one".into(),
            domain: ROOT.into(),
            computer_name: "NEWDC".into(),
            machine_uuid: MACHINE.into(),
            mac: MAC.into(),
            ipv4: NEW_IP,
            hardware: Hardware::Virtual,
            empty_disks: BTreeSet::new(),
            dependencies: BTreeSet::new(),
            method: Method::Replica {
                source: OLD.into(),
                source_guid: Some(OLD_GUID.into()),
            },
        }],
    }
}

fn proof() -> Replication {
    Replication {
        controller: NEW.into(),
        controller_guid: NEW_GUID.into(),
        domain_guid: ROOT_GUID.into(),
        forest_guid: ROOT_GUID.into(),
        dns_ok: true,
        sysvol: true,
        netlogon: true,
        dcdiag_ok: true,
        writable: true,
        failures: 0,
        dns_partitions: BTreeSet::new(),
        partners: vec![Partner {
            controller: OLD.into(),
            guid: OLD_GUID.into(),
            naming_context: "DC=forest,DC=test".into(),
            last_success: NOW - 10,
            failures: 0,
        }],
    }
}

fn pair(review: &mut Review) {
    for receipt in &mut review.receipts {
        let local = receipt.proof.as_mut().unwrap();
        let origin = local.partners.first().unwrap().clone();
        for partition in [
            "CN=Configuration,DC=forest,DC=test",
            "CN=Schema,CN=Configuration,DC=forest,DC=test",
        ] {
            local.partners.push(Partner {
                naming_context: partition.into(),
                ..origin.clone()
            });
        }
        let mut peer = local.clone();
        peer.controller = origin.controller;
        peer.controller_guid = origin.guid;
        for row in &mut peer.partners {
            row.controller = local.controller.clone();
            row.guid = local.controller_guid.clone();
        }
        review.source_checks.push(crate::replication::SourceCheck {
            plan_sha256: receipt.plan_sha256.clone(),
            target: receipt.target.clone(),
            observed_at: NOW,
            proof: peer,
        });
    }
}

fn observation() -> Observation {
    Observation {
        observed_at: NOW,
        machine_uuid: MACHINE.into(),
        hardware: Hardware::Virtual,
        computer_name: "NEWDC".into(),
        windows_server: true,
        winre: false,
        domain_member: false,
        dc: false,
        empty_disks: BTreeSet::new(),
        other_internal_disks: false,
        backup_read_only: false,
        network: vec![Interface {
            mac: MAC.into(),
            addresses: BTreeSet::from([NEW_IP]),
            dns: BTreeSet::from([OLD_IP]),
            routable_ipv6: false,
        }],
        default_route: false,
        unexpected_route: false,
        source_answers: BTreeSet::from([OLD_IP]),
        proof: None,
    }
}

struct Dummy {
    observation: Observation,
    fail: bool,
    calls: Vec<&'static str>,
}

impl Adapter for Dummy {
    fn now(&self) -> u64 {
        NOW
    }
    fn inspect(&mut self, _: &Plan, _: &Target, _: Step) -> Result<Observation> {
        self.calls.push("inspect");
        Ok(self.observation.clone())
    }
    fn apply(&mut self, _: &Plan, _: &Target, _: Step) -> Result<()> {
        self.calls.push("apply");
        if self.fail {
            Err("synthetic native failure".into())
        } else {
            Ok(())
        }
    }
    fn contain(&mut self, _: &Plan, _: &Target) -> Result<()> {
        self.calls.push("contain");
        Ok(())
    }
}

fn paired(plan: &Plan, step: Step) -> Request<'_> {
    Request {
        plan,
        target: &plan.targets[0],
        plan_sha256: "fixture",
        step,
        review: None,
        now: NOW,
    }
}

#[test]
fn signature_is_required_and_stale_or_unknown_inventory_is_refused() {
    let mut plan = plan();
    let pair = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).unwrap();
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let key = hex(pair.public_key().as_ref());
    let body = serde_json::to_vec(&plan).unwrap();
    let signature = hex(pair.sign(&body).as_ref());
    assert!(
        authenticate::<Plan>(&body, &signature, &key)
            .unwrap()
            .validate(NOW)
            .is_ok()
    );
    plan.forest.domains.get_mut(ROOT).unwrap().directory_guid = OLD_GUID.into();
    assert!(authenticate::<Plan>(&serde_json::to_vec(&plan).unwrap(), &signature, &key).is_err());
    assert!(plan.validate(NOW).is_err());
    let mut plan = authenticate::<Plan>(&body, &signature, &key).unwrap();
    plan.forest.observed_at = NOW - 86_400;
    assert!(plan.validate(NOW).is_err());
}

#[test]
fn every_inventory_controller_must_have_a_unique_identity() {
    let mut p = plan();
    let domain = p.forest.domains.get_mut(ROOT).unwrap();
    domain
        .controllers
        .insert("alias.forest.test".into(), domain.controllers[OLD].clone());
    assert!(p.validate(NOW).is_err());
}

#[test]
fn partial_forest_requires_exactly_the_selected_domains() {
    let mut plan = plan();
    for (name, address, controller_guid) in [
        ("east", 4, "55555555-5555-5555-5555-555555555555"),
        ("west", 5, "66666666-6666-6666-6666-666666666666"),
    ] {
        let domain = format!("{name}.{ROOT}");
        let source = format!("old.{domain}");
        plan.forest.domains.insert(
            domain.clone(),
            Domain {
                directory_guid: controller_guid.into(),
                parent: Some(ROOT.into()),
                controllers: BTreeMap::from([(
                    source.clone(),
                    Controller {
                        guid: controller_guid.into(),
                        read_only: false,
                        created_at: NOW - 86400,
                    },
                )]),
            },
        );
        plan.isolation
            .peers
            .insert(source.clone(), Ipv4Addr::new(10, 99, 1, address));
    }
    let mut east = plan.targets[0].clone();
    east.id = "target-east".into();
    east.machine_uuid = "77777777-7777-7777-7777-777777777777".into();
    east.mac = "001122334466".into();
    east.domain = "east.forest.test".into();
    east.ipv4 = Ipv4Addr::new(10, 99, 1, 6);
    east.method = Method::Replica {
        source: "old.east.forest.test".into(),
        source_guid: Some("55555555-5555-5555-5555-555555555555".into()),
    };
    plan.targets.push(east);
    plan.scope = Scope::PartialForest {
        domains: BTreeSet::from([ROOT.into(), "east.forest.test".into()]),
    };
    assert!(plan.validate(NOW).is_ok());
    let east_name = "newdc.east.forest.test";
    let east_guid = "88888888-8888-8888-8888-888888888888";
    plan.isolation
        .peers
        .insert(east_name.into(), plan.targets[1].ipv4);
    let mut east_proof = proof();
    east_proof.controller = east_name.into();
    east_proof.controller_guid = east_guid.into();
    east_proof.domain_guid = "55555555-5555-5555-5555-555555555555".into();
    east_proof.partners[0].controller = "old.east.forest.test".into();
    east_proof.partners[0].guid = east_proof.domain_guid.clone();
    east_proof.partners[0].naming_context = "DC=east,DC=forest,DC=test".into();
    let receipt = |target: &Target, proof| Receipt {
        schema: 1,
        plan_sha256: "fixture".into(),
        target: target.id.clone(),
        machine_uuid: target.machine_uuid.clone(),
        isolation: plan.isolation.id.clone(),
        observed_at: NOW,
        outcome: Outcome::Replicated,
        proof: Some(proof),
    };
    let mut review = Review {
        schema: 1,
        plan_sha256: "fixture".into(),
        reviewed_at: NOW,
        seed_checks: Vec::new(),
        source_checks: Vec::new(),
        receipts: vec![
            receipt(&plan.targets[0], proof()),
            receipt(&plan.targets[1], east_proof),
        ],
    };
    pair(&mut review);
    assert!(review_scope(&plan, "fixture", &review, NOW).is_err());
    let config = "CN=Configuration,DC=forest,DC=test";
    let schema = "CN=Schema,CN=Configuration,DC=forest,DC=test";
    let link = |controller: &str, guid: &str, partition: &str| Partner {
        controller: controller.into(),
        guid: guid.into(),
        naming_context: partition.into(),
        last_success: NOW - 10,
        failures: 0,
    };
    let add = |r: &mut Review, i: usize, p: Partner| {
        r.receipts[i].proof.as_mut().unwrap().partners.push(p);
    };
    add(&mut review, 0, link(east_name, east_guid, config));
    assert!(review_scope(&plan, "fixture", &review, NOW).is_err());
    add(&mut review, 0, link(east_name, east_guid, schema));
    assert!(review_scope(&plan, "fixture", &review, NOW).is_err());
    add(&mut review, 1, link(NEW, NEW_GUID, config));
    assert!(review_scope(&plan, "fixture", &review, NOW).is_err());
    let mut wrong = review.clone();
    add(&mut wrong, 1, link(NEW, east_guid, schema));
    assert!(review_scope(&plan, "fixture", &wrong, NOW).is_err());
    add(&mut review, 1, link(NEW, NEW_GUID, schema));
    assert_eq!(
        review_scope(&plan, "fixture", &review, NOW).unwrap().len(),
        2
    );
    // A working configuration path cannot cover a broken forest DNS path.
    let dns = "DC=ForestDnsZones,DC=forest,DC=test";
    let mut with_dns = review.clone();
    for item in &mut with_dns.receipts {
        item.proof
            .as_mut()
            .unwrap()
            .dns_partitions
            .insert(dns.into());
    }
    add(&mut with_dns, 0, link(east_name, east_guid, dns));
    assert!(review_scope(&plan, "fixture", &with_dns, NOW).is_err());
    add(&mut with_dns, 1, link(NEW, NEW_GUID, dns));
    assert!(review_scope(&plan, "fixture", &with_dns, NOW).is_ok());
    // The original writable DCs can also be the bridge between domains.
    let mut via_sources = review.clone();
    for receipt in &mut via_sources.receipts {
        receipt.proof.as_mut().unwrap().partners.truncate(3);
    }
    for (i, j) in [(0, 1), (1, 0)] {
        let other = via_sources.source_checks[j].proof.clone();
        for partition in [config, schema] {
            via_sources.source_checks[i].proof.partners.push(link(
                &other.controller,
                &other.controller_guid,
                partition,
            ));
        }
    }
    assert_eq!(
        review_scope(&plan, "fixture", &via_sources, NOW)
            .unwrap()
            .len(),
        2
    );
    via_sources.source_checks[1].proof.partners.pop();
    assert!(review_scope(&plan, "fixture", &via_sources, NOW).is_err());
    // The direct route still works, but the extra neighbor has the wrong GUID.
    let mut mixed = review.clone();
    add(&mut mixed, 1, link(OLD, NEW_GUID, config));
    assert!(review_scope(&plan, "fixture", &mixed, NOW).is_err());
    plan.targets.pop();
    assert!(plan.validate(NOW).is_err());
}

#[test]
fn wrong_target_and_unexpected_network_never_apply_or_contain() {
    let plan = plan();
    let req = paired(&plan, Step::Promote);
    let mut adapter = Dummy {
        observation: observation(),
        fail: false,
        calls: Vec::new(),
    };
    adapter.observation.machine_uuid = NEW_GUID.into();
    assert!(execute(&req, &mut adapter, || panic!("incorrect activation")).is_err());
    assert_eq!(adapter.calls, ["inspect"]);
    adapter.calls.clear();
    adapter.observation = observation();
    adapter.observation.default_route = true;
    assert!(execute(&req, &mut adapter, || panic!("incorrect activation")).is_err());
    assert_eq!(adapter.calls, ["inspect"]);
}

#[test]
fn failed_native_mutation_contains_only_the_signed_target() {
    let plan = plan();
    let req = paired(&plan, Step::Promote);
    let mut adapter = Dummy {
        observation: observation(),
        fail: true,
        calls: Vec::new(),
    };
    assert_eq!(
        execute(&req, &mut adapter, || Ok(())).unwrap().outcome,
        Outcome::Contained
    );
    assert_eq!(adapter.calls, ["inspect", "apply", "contain"]);
    adapter.calls.clear();
    adapter.fail = false;
    assert_eq!(
        execute(&req, &mut adapter, || Ok(())).unwrap().outcome,
        Outcome::RebootRequired
    );
    assert_eq!(adapter.calls, ["inspect", "apply"]);
}

#[test]
fn dns_loopback_is_local_to_a_promoted_controller_only() {
    let plan = plan();
    let mut adapter = Dummy {
        observation: observation(),
        fail: false,
        calls: Vec::new(),
    };
    adapter.observation.network[0]
        .dns
        .insert(Ipv4Addr::LOCALHOST);
    let promotion = paired(&plan, Step::Promote);
    assert!(execute(&promotion, &mut adapter, || panic!("unexpected write")).is_err());
    assert_eq!(adapter.calls, ["inspect"]);
    adapter.observation.dc = true;
    adapter.observation.proof = Some(proof());
    let verify = paired(&plan, Step::Verify);
    let receipt = execute(&verify, &mut adapter, || panic!("unexpected write")).unwrap();
    assert_eq!(receipt.outcome, Outcome::Replicated);
    adapter.observation.network[0]
        .dns
        .insert(Ipv4Addr::new(127, 0, 0, 2));
    let receipt = execute(&verify, &mut adapter, || panic!("unexpected write")).unwrap();
    assert_eq!(receipt.outcome, Outcome::Contained);
}

#[test]
fn readiness_never_changes_the_destination_or_creates_a_receipt() {
    let plan = plan();
    let req = paired(&plan, Step::Verify);
    let mut adapter = Dummy {
        observation: observation(),
        fail: false,
        calls: Vec::new(),
    };
    adapter.observation.dc = true;
    assert!(readiness(&req, &mut adapter).is_err());
    adapter.observation.proof = Some(proof());
    adapter.observation.default_route = true;
    assert!(readiness(&req, &mut adapter).is_err());
    adapter.observation.default_route = false;
    adapter.observation.proof.as_mut().unwrap().failures = 1;
    assert!(readiness(&req, &mut adapter).is_err());
    adapter.observation.proof = Some(proof());
    assert_eq!(readiness(&req, &mut adapter), Ok(()));
    adapter.observation.machine_uuid = OLD_GUID.into();
    assert!(readiness(&req, &mut adapter).is_err());
    assert_eq!(adapter.calls, ["inspect"; 5]);
    assert!(readiness(&paired(&plan, Step::Promote), &mut adapter).is_err());
    assert_eq!(adapter.calls, ["inspect"; 5]);
}

#[test]
fn fresh_replication_from_the_selected_source_is_required_for_any_scope_receipt() {
    let plan = plan();
    let req = paired(&plan, Step::Verify);
    let mut adapter = Dummy {
        observation: observation(),
        fail: false,
        calls: Vec::new(),
    };
    adapter.observation.dc = true;
    adapter.observation.proof = Some(proof());
    let receipt = execute(&req, &mut adapter, || panic!("verification wrote data")).unwrap();
    assert_eq!(receipt.outcome, Outcome::Replicated);
    let mut review = Review {
        schema: 1,
        plan_sha256: "fixture".into(),
        reviewed_at: NOW,
        receipts: vec![receipt],
        seed_checks: Vec::new(),
        source_checks: Vec::new(),
    };
    assert!(review_scope(&plan, "fixture", &review, NOW).is_err());
    pair(&mut review);
    let summary = crate::replication::summary(&plan, "fixture", &review, NOW).unwrap();
    assert_eq!(
        summary["verified_replicas"][0],
        serde_json::json!({
            "target":"target-one","domain":ROOT,"controller":NEW,
            "controller_guid":NEW_GUID,"observed_at":NOW
        })
    );
    let mut stale = review.clone();
    stale.source_checks[0].proof.partners[0].failures = 1;
    assert!(review_scope(&plan, "fixture", &stale, NOW).is_err());
    let mut impossible = review.clone();
    impossible.receipts[0].observed_at = NOW - 20;
    assert!(review_scope(&plan, "fixture", &impossible, NOW).is_err());
    let mut stale = review.clone();
    stale.source_checks[0].proof.partners[0].guid = OLD_GUID.to_string();
    assert!(review_scope(&plan, "fixture", &stale, NOW).is_err());
    let mut stale = review.clone();
    stale.source_checks[0].proof.partners.pop();
    assert!(review_scope(&plan, "fixture", &stale, NOW).is_err());
    let mut stale = review.clone();
    stale.source_checks[0].observed_at = NOW - 3600;
    assert!(review_scope(&plan, "fixture", &stale, NOW).is_err());
    let mut stale = review.clone();
    stale.source_checks.push(stale.source_checks[0].clone());
    assert!(review_scope(&plan, "fixture", &stale, NOW).is_err());
    let dns = "DC=ForestDnsZones,DC=forest,DC=test";
    let mut missing = review.clone();
    missing.source_checks[0]
        .proof
        .dns_partitions
        .insert(dns.into());
    missing.receipts[0]
        .proof
        .as_mut()
        .unwrap()
        .dns_partitions
        .insert(dns.into());
    assert!(review_scope(&plan, "fixture", &missing, NOW).is_err());
    assert_eq!(
        review_scope(&plan, "fixture", &review, NOW).unwrap(),
        BTreeSet::from([ROOT.to_string()])
    );
    review.receipts[0].observed_at = NOW - 3_600;
    assert!(review_scope(&plan, "fixture", &review, NOW).is_err());
    adapter.calls.clear();
    adapter.observation.proof.as_mut().unwrap().partners.clear();
    assert_eq!(
        execute(&req, &mut adapter, || Ok(())).unwrap().outcome,
        Outcome::Contained
    );
    assert_eq!(adapter.calls, ["inspect", "contain"]);
}

fn seeded_plan() -> Plan {
    let mut plan = plan();
    plan.scope = Scope::Domain {
        domain: ROOT.into(),
    };
    let mut seed = plan.targets[0].clone();
    seed.id = "first-seed".into();
    seed.machine_uuid = "99999999-9999-9999-9999-999999999999".into();
    seed.mac = "001122334477".into();
    seed.ipv4 = OLD_IP;
    seed.empty_disks = BTreeSet::from(["reviewed-disk".into()]);
    seed.method = Method::Seed {
        point: Point {
            controller: OLD.into(),
            controller_guid: OLD_GUID.into(),
            captured_at: NOW - 120,
            verified_at: NOW - 30,
            format: PointFormat::BareMetal {
                version: "04/30/2026-09:00".into(),
                machine: "OLD".into(),
                volume: "E:".into(),
                files: BTreeMap::from([(
                    "WindowsImageBackup/OLD/Backup 2026-04-30/disk.vhdx".into(),
                    Blob {
                        bytes: 1,
                        sha256: sha256(b"x"),
                    },
                )]),
            },
        },
    };
    plan.targets[0].dependencies.insert(seed.id.clone());
    plan.targets[0].method = Method::Replica {
        source: OLD.into(),
        source_guid: None,
    };
    plan.targets.insert(0, seed);
    plan
}

#[test]
fn retirement_is_confined_to_unused_originals_of_the_reviewed_seed() {
    let mut plan = seeded_plan();
    let former = "retired.forest.test";
    let guid = "ffbbbbbb-8888-8888-8888-888888888888";
    plan.forest
        .domains
        .get_mut(ROOT)
        .unwrap()
        .controllers
        .insert(
            former.into(),
            Controller {
                guid: guid.into(),
                read_only: false,
                created_at: NOW - 900,
            },
        );
    let receipt = |t: &Target, outcome, p| Receipt {
        schema: 1,
        plan_sha256: "fixture".into(),
        target: t.id.clone(),
        machine_uuid: t.machine_uuid.clone(),
        isolation: plan.isolation.id.clone(),
        observed_at: NOW,
        outcome,
        proof: Some(p),
    };
    let mut review = Review {
        schema: 1,
        plan_sha256: "fixture".into(),
        reviewed_at: NOW,
        source_checks: Vec::new(),
        receipts: vec![receipt(&plan.targets[1], Outcome::Replicated, proof())],
        seed_checks: vec![SeedReview {
            target: plan.targets[0].id.clone(),
            reviewed_at: NOW - 30,
            selected_point_restored: true,
            clean_scan_passed: true,
            sysvol_recovery_checked: true,
            metadata_cleanup_checked: true,
            cross_domain_review: false,
            retired_controllers: vec![RetiredController {
                controller: former.into(),
                controller_guid: guid.into(),
            }],
        }],
    };
    pair(&mut review);
    let seed = receipt(
        &plan.targets[0],
        Outcome::SeedReady,
        review.source_checks[0].proof.clone(),
    );
    review.receipts.insert(0, seed);
    let summary = crate::replication::summary(&plan, "fixture", &review, NOW).unwrap();
    assert_eq!(summary["retired_controllers"][0]["controller_guid"], guid);
    for (name, g) in [
        (former, OLD_GUID),
        (OLD, OLD_GUID),
        ("other.forest.test", guid),
    ] {
        let mut bad = review.clone();
        bad.seed_checks[0].retired_controllers[0] = RetiredController {
            controller: name.into(),
            controller_guid: g.into(),
        };
        assert!(review_scope(&plan, "fixture", &bad, NOW).is_err());
    }
    let mut duplicate = review.clone();
    duplicate.seed_checks.push(review.seed_checks[0].clone());
    assert!(review_scope(&plan, "fixture", &duplicate, NOW).is_err());
    let mut missing = review.clone();
    missing.seed_checks.clear();
    assert!(review_scope(&plan, "fixture", &missing, NOW).is_err());
    review.seed_checks[0].metadata_cleanup_checked = false;
    assert!(review_scope(&plan, "fixture", &review, NOW).is_err());
}

#[test]
fn winre_refuses_unreviewed_disks_and_accepts_the_exact_offline_shape() {
    let plan = seeded_plan();
    let req = paired(&plan, Step::BareMetal);
    let mut adapter = Dummy {
        observation: observation(),
        fail: false,
        calls: Vec::new(),
    };
    adapter
        .observation
        .machine_uuid
        .clone_from(&plan.targets[0].machine_uuid);
    adapter.observation.winre = true;
    adapter.observation.network.clear();
    adapter.observation.backup_read_only = true;
    adapter
        .observation
        .empty_disks
        .insert("unexpected-disk".into());
    assert!(
        execute(&req, &mut adapter, || panic!(
            "unexpected disk passed approval"
        ))
        .is_err()
    );
    adapter
        .observation
        .empty_disks
        .clone_from(&plan.targets[0].empty_disks);
    adapter.observation.backup_read_only = false;
    assert!(execute(&req, &mut adapter, || panic!("writable source")).is_err());
    adapter.observation.backup_read_only = true;
    adapter.observation.other_internal_disks = true;
    assert!(execute(&req, &mut adapter, || panic!("extra disk")).is_err());
    adapter.observation.other_internal_disks = false;
    adapter.observation.observed_at = NOW - 5;
    let applied = execute(&req, &mut adapter, || Ok(())).unwrap();
    assert_eq!(applied.outcome, Outcome::BareMetalApplied);
    assert_eq!(applied.observed_at, NOW);
}

#[test]
fn bare_metal_staging_requires_the_entire_reviewed_tree_and_matching_bytes() {
    use std::fs;
    let root = std::env::temp_dir().join(format!("airgap-wsb-{}-{}", std::process::id(), NOW));
    fs::create_dir(&root).unwrap();
    let name = "WindowsImageBackup/OLD/Backup 2026-04-30/data.vhdx";
    let file = root.join(name);
    let extra = file.with_file_name("unknown.vhdx");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let format = PointFormat::BareMetal {
        version: "04/30/2026-09:00".into(),
        volume: "E:".into(),
        machine: "OLD".into(),
        files: BTreeMap::from([(
            name.into(),
            Blob {
                bytes: 4,
                sha256: sha256(b"data"),
            },
        )]),
    };
    assert!(crate::stage(&format, &root).is_err());
    fs::write(&file, b"data").unwrap();
    crate::stage(&format, &root).unwrap();
    fs::write(&extra, b"data").unwrap();
    assert!(crate::stage(&format, &root).is_err());
    fs::remove_file(&extra).unwrap();
    fs::write(&file, b"edit").unwrap();
    assert!(crate::stage(&format, &root).is_err());
    fs::remove_dir_all(root).unwrap();
}
