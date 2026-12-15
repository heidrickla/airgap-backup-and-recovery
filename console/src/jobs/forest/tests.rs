use super::*;

const T: i64 = 1_800_000_000;
const FOREST: &str = "aaaaaaaa-0000-4000-8000-aaaaaaaaaaaa";
const DC: &str = "bbbbbbbb-0000-4000-8000-bbbbbbbbbbbb";
const BIOS: &str = "cccccccc-0000-4000-8000-cccccccccccc";
const VC: &str = "dddddddd-0000-4000-8000-dddddddddddd";
const SOURCE: &str = "20261215T020000-aaaaaa";

fn fixture() -> (Policy, Report) {
    let policy = Policy {
        id: "sample".into(),
        dns_name: "corp.example.test".into(),
        directory_guid: FOREST.into(),
        sources: vec![SOURCE.into()],
        max_age_hours: 12,
        retention_days: 14,
        discovery_age_minutes: 90,
        automatic: true,
        job: Some(ENGINE.into()),
        recovery_plan: None,
    };
    let report = Report {
        schema: 1,
        dns_name: policy.dns_name.clone(),
        directory_guid: FOREST.into(),
        observed_at: T - 60,
        complete: true,
        domains: vec![Domain {
            dns_name: policy.dns_name.clone(),
            directory_guid: Some(FOREST.into()),
            parent_dns_name: None,
            complete: true,
            unresolved: Vec::new(),
            controllers: vec![Controller {
                guid: DC.into(),
                dns_name: "dc1.corp.example.test".into(),
                read_only: true,
                created_at: T - 6300,
                vmware_bios_uuid: Some(BIOS.into()),
            }],
        }],
    };
    (policy, report)
}

fn infra(id: &str, power: &str) -> Value {
    json!({"sources":[{"id":SOURCE,"platform":"vcenter","instance":VC,"current":true,
        "objects":[{"id":id,"kind":"vm","name":"Different vSphere display name","identity":BIOS,
            "state":power,"selection":"selected"}]}]})
}

fn install(policy: Policy, report: Report, infra: &Value) -> Forest {
    let dc = &report.domains[0].controllers[0];
    let pin = observed_mapping(infra, &policy, dc).unwrap().pin;
    Forest {
        policy,
        report: Some(report),
        pins: BTreeMap::from([(DC.into(), pin)]),
        error: None,
    }
}

#[test]
fn collector_reports_keep_read_only_controllers_and_reject_duplicates_future_or_wrong_forests() {
    let (policy, mut report) = fixture();
    let parse =
        |report: &Report| parse_report(serde_json::to_vec(report).unwrap().as_slice(), &policy, T);
    assert!(parse(&report).unwrap().domains[0].controllers[0].read_only);
    let second = report.domains[0].controllers[0].clone();
    report.domains[0].controllers.push(second);
    assert!(parse(&report).is_err());
    report.domains[0].controllers.pop();
    report.domains[0].complete = false;
    assert!(parse(&report).is_err());
    report.complete = false;
    assert!(!parse(&report).unwrap().complete);
    report.directory_guid = DC.into();
    assert!(parse(&report).is_err());
    report.directory_guid = FOREST.into();
    report.observed_at = T + 1;
    assert!(parse(&report).is_err());
}

#[test]
fn mapped_controller_needs_its_pin_power_fresh_forest_and_allowlisted_job() {
    let (policy, report) = fixture();
    let running = infra("vm-17", "poweredOn");
    let forest = install(policy.clone(), report.clone(), &running);
    let dc = &report.domains[0].controllers[0];
    let mapped = mapping(&running, &forest, dc).unwrap();
    assert_eq!(mapped.pin.vmware.object, "vm-17");
    assert!(mapping(&infra("vm-18", "poweredOn"), &forest, dc).is_none());
    let mut duplicate = running.clone();
    duplicate["sources"][0]["objects"]
        .as_array_mut()
        .unwrap()
        .push(infra("vm-18", "poweredOn")["sources"][0]["objects"][0].clone());
    assert!(mapping(&duplicate, &forest, dc).is_none());
    let scope = Scope::new(vec![forest], &running, T);
    assert!(scope.permits(&mapped.member, ENGINE, T));
    assert!(!scope.permits(&mapped.member, "airgap-job@aaaa", T));
    assert!(!scope.permits(&mapped.member, ENGINE, T + 10_000));
    assert_eq!(scope.objectives(&mapped.member), Some((12, T - 6300)));

    let stopped = infra("vm-17", "poweredOff");
    let scope = Scope::new(
        vec![install(policy.clone(), report.clone(), &running)],
        &stopped,
        T,
    );
    assert!(!scope.permits(&mapped.member, ENGINE, T));
    let mut audit = policy;
    audit.automatic = false;
    let scope = Scope::new(vec![install(audit, report, &running)], &running, T);
    assert!(!scope.permits(&mapped.member, ENGINE, T));
}
