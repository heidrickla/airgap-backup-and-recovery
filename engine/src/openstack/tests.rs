use super::*;
use std::{cell::RefCell, collections::VecDeque};

pub(super) const PROJECT: &str = "0123456789abcdef0123456789abcdef";
pub(super) const ORIGINAL: &str = "aaaaaaaa-1111-2222-3333-aaaaaaaaaaaa";
pub(super) const BACKUP: &str = "bbbbbbbb-1111-2222-3333-bbbbbbbbbbbb";
pub(super) const NEW: &str = "cccccccc-1111-2222-3333-cccccccccccc";
pub(super) const LABEL: &str = "Airgap fixture";

pub(super) fn source(driver: Driver) -> Source {
    let mut value = json!({
        "driver":"virtuozzo","project":PROJECT,"volume":ORIGINAL,
        "keystone":"https://identity.example.test","cinder":"https://cinder.example.test:8776",
        "credential":"OS_SAMPLE","restore_type":"default"
    });
    if driver == Driver::RhosoRbd {
        value["driver"] = json!("rhoso-rbd");
        value["glance"] = json!("https://images.example.test");
        value["rbd"] = json!({"pool":"vms","cluster":NEW,"pool_id":9,"image_id":"abcd0123"});
    }
    if driver == Driver::VirtuozzoNative {
        value["driver"] = json!("virtuozzo-native");
        value["glance"] = json!("https://images.example.test");
        value["native"] = json!({"nova":"https://nova.example.test","server":NEW,
            "ssh_alias":"vhi-backup","backup_hosts":["192.0.2.17"],"exclusive_checkpoints":true});
    }
    let source: Source = serde_json::from_value(value).unwrap();
    source.validate("test").unwrap();
    source
}

pub(super) fn immediate() -> Wait {
    Wait {
        deadline: Instant::now(),
        interval: Duration::ZERO,
    }
}

pub(super) struct Reply {
    method: &'static str,
    path: String,
    request: Option<Value>,
    response: Value,
}

pub(super) fn get(path: impl Into<String>, response: Value) -> Reply {
    Reply {
        method: "GET",
        path: path.into(),
        request: None,
        response,
    }
}

pub(super) fn post(path: impl Into<String>, request: Value, response: Value) -> Reply {
    Reply {
        method: "POST",
        path: path.into(),
        request: Some(request),
        response,
    }
}

pub(super) struct Cinder(RefCell<VecDeque<Reply>>);

impl Cinder {
    pub(super) fn new(steps: impl IntoIterator<Item = Reply>) -> Self {
        Self(RefCell::new(steps.into_iter().collect()))
    }

    pub(super) fn done(&self) {
        assert!(
            self.0.borrow().is_empty(),
            "Provider operations were skipped."
        );
    }
}

impl Api for Cinder {
    fn cinder(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
        let next = self
            .0
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| panic!("Unexpected {method} {path}"));
        assert_eq!(
            (method, path, body),
            (next.method, next.path.as_str(), next.request.as_ref())
        );
        Ok(next.response)
    }
}

fn listed(status: &str, incremental: bool) -> Value {
    json!({"backup":{"id":BACKUP,"volume_id":ORIGINAL,
        "os-backup-project-attr:project_id":PROJECT,"status":status,"size":2,"is_incremental":incremental}})
}

#[test]
fn virtuozzo_uses_full_without_a_matching_proven_base() {
    let mut source = source(Driver::Virtuozzo);
    source.incremental = true;
    for expected in [false, true] {
        let id = if expected { ORIGINAL } else { NEW };
        let cinder = Cinder::new([
            get(
                format!("volumes/{ORIGINAL}"),
                json!({"volume":{"id":ORIGINAL,
                "os-vol-tenant-attr:tenant_id":PROJECT,"status":"in-use","size":2}}),
            ),
            get(
                format!("backups/detail?volume_id={ORIGINAL}&limit=100"),
                json!({"backups":[
                    {"id":BACKUP,"volume_id":id,"status":"available","project_id":PROJECT}
                ]}),
            ),
            post(
                "backups",
                json!({"backup":{"name":LABEL,"volume_id":ORIGINAL,
                "force":true,"incremental":expected}}),
                json!({"backup":{"id":BACKUP}}),
            ),
            get(format!("backups/{BACKUP}"), listed("available", expected)),
        ]);
        let result = managed_backup(&cinder, &source, LABEL, &immediate()).unwrap();
        assert_eq!(result["incremental"], expected);
        assert_eq!(result["backup"], BACKUP);
        cinder.done();
    }
}

#[test]
fn virtuozzo_refuses_other_project_and_volume_before_a_restore_write() {
    let source = source(Driver::Virtuozzo);
    for (field, wrong) in [
        ("os-backup-project-attr:project_id", NEW),
        ("volume_id", NEW),
        ("id", NEW),
        ("status", "error"),
    ] {
        let mut point = listed("available", false);
        point["backup"][field] = json!(wrong);
        let cinder = Cinder::new([get(format!("backups/{BACKUP}"), point)]);
        assert!(
            managed_restore(&cinder, &source, BACKUP, LABEL, &immediate()).is_err(),
            "{field}"
        );
        cinder.done();
    }
}

#[test]
fn virtuozzo_restore_never_submits_a_target_and_requires_a_new_detached_volume() {
    let source = source(Driver::Virtuozzo);
    for new_id in [ORIGINAL, NEW] {
        let mut replies = vec![
            get(format!("backups/{BACKUP}"), listed("available", false)),
            post(
                format!("backups/{BACKUP}/restore"),
                json!({"restore":{"name":LABEL,"volume_type":"default"}}),
                json!({"restore":{"backup_id":BACKUP,"volume_id":new_id}}),
            ),
        ];
        if new_id == NEW {
            replies.extend([
                get(
                    format!("volumes/{NEW}"),
                    json!({"volume":{"id":NEW,"name":LABEL,
                    "project_id":PROJECT,"status":"available","size":2,"attachments":[]}}),
                ),
                get(format!("backups/{BACKUP}"), listed("available", false)),
            ]);
        }
        let cinder = Cinder::new(replies);
        let result = managed_restore(&cinder, &source, BACKUP, LABEL, &immediate());
        assert_eq!(result.is_ok(), new_id == NEW);
        if let Ok(result) = result {
            assert_eq!(result["restored_volume"], NEW);
            assert!(result.get("verified_bytes").is_none());
        }
        cinder.done();
    }
}
