use super::*;
use std::cell::{Cell, RefCell};

const SUBSCRIPTION: &str = "00000000-0000-0000-0000-000000000012";
const TENANT: &str = "00000000-0000-0000-0000-000000000013";
const ACCOUNT_ID: &str = "/subscriptions/00000000-0000-0000-0000-000000000012/resourceGroups/test/providers/Microsoft.Storage/storageAccounts/testfiles";
const ACCOUNT_AT: &str = "2026-01-03T01:20:34.111Z";
const SHARE_AT: &str = "2026-01-03T01:20:34.222Z";
const SNAPSHOT_AT: &str = "2026-01-03T01:20:34.3333333Z";
const ETAG: &str = "\"0x8D589847DAB5AF9\"";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ProviderState {
    #[default]
    Ready,
    WrongTenant,
    WrongAccount,
    MissingShareGeneration,
    WrongShareGeneration,
    ShareReplacedAfterCreate,
    MissingPoint,
    DuplicateMarker,
    ForeignPage,
    ChangedSnapshot,
    WrongSnapshotRead,
}

#[derive(Default)]
struct AzureCli {
    dir: std::cell::OnceCell<crate::testdir::TempDir>,
    state: Cell<ProviderState>,
    marker: RefCell<String>,
    writes: Cell<usize>,
    pauses: Cell<usize>,
    exact_reads: Cell<usize>,
    lose_create_response: bool,
}

impl AzureCli {
    fn share_list() -> String {
        format!("{ACCOUNT_ID}/fileServices/default/shares")
    }

    fn share_id() -> String {
        format!("{}/saved-share", Self::share_list())
    }

    fn point(&self) -> Value {
        let marker = self.marker.borrow();
        let etag = if self.state.get() == ProviderState::ChangedSnapshot {
            "\"0x8D589847DAB5AFA\""
        } else {
            ETAG
        };
        json!({
            "id": Self::share_id(),
            "type": SHARES,
            "name": "saved-share",
            "etag": etag,
            "properties": {"snapshotTime": SNAPSHOT_AT, "metadata": {SNAPSHOT_MARKER: marker.as_str()}}
        })
    }
}

impl Runner for AzureCli {
    fn state_dir(&self) -> &Path {
        self.dir
            .get_or_init(|| crate::testdir::TempDir::new("azure-files"))
    }
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        assert_eq!(program, "az");
        assert_eq!(home, "/home/cloud-test");
        let (args, scope) = args.split_at(args.len() - 5);
        assert_eq!(
            scope,
            [
                "--subscription",
                SUBSCRIPTION,
                "--only-show-errors",
                "--output",
                "json"
            ]
        );
        let state = self.state.get();
        let share_url = format!("{ARM_ORIGIN}{}?api-version={API}", Self::share_id());
        let list_url = format!(
            "{ARM_ORIGIN}{}?api-version={API}&$expand=snapshots&$filter=saved-share",
            Self::share_list()
        );
        let next = format!("{list_url}&$skipToken=%2Fsaved-share");
        match args {
            ["account", "show"] => Ok(json!({
                "id": SUBSCRIPTION, "tenantId": if state == ProviderState::WrongTenant {"different"} else {TENANT},
                "state": "Enabled", "environmentName": "AzureCloud"
            })),
            ["rest", "--method", "get", "--url", url]
                if *url == format!("{ARM_ORIGIN}{ACCOUNT_ID}?api-version={API}") =>
            {
                let creation = if state == ProviderState::WrongAccount {
                    SHARE_AT
                } else {
                    ACCOUNT_AT
                };
                Ok(
                    json!({"id": ACCOUNT_ID, "location": "eastus", "properties": {"creationTime": creation}}),
                )
            }
            ["rest", "--method", "get", "--url", url] if *url == share_url => {
                let creation = match state {
                    ProviderState::MissingShareGeneration => Value::Null,
                    ProviderState::WrongShareGeneration => json!(ACCOUNT_AT),
                    ProviderState::ShareReplacedAfterCreate if self.writes.get() > 0 => {
                        json!(ACCOUNT_AT)
                    }
                    _ => json!(SHARE_AT),
                };
                Ok(json!({
                    "id": Self::share_id(), "name": "saved-share", "type": SHARES,
                    "systemData": {"createdAt": creation},
                    "properties": {"enabledProtocols": "SMB"}
                }))
            }
            ["rest", "--method", "get", "--url", url] if *url == list_url => {
                let continuation = if state == ProviderState::ForeignPage {
                    next.replace(ARM_ORIGIN, "https://example.test")
                } else {
                    next
                };
                Ok(json!({"value": [], "nextLink": continuation}))
            }
            ["rest", "--method", "get", "--url", url] if *url == next => {
                let rows = if self.marker.borrow().is_empty()
                    || state == ProviderState::MissingPoint
                    || self.pauses.get() == 0
                {
                    vec![]
                } else if state == ProviderState::DuplicateMarker {
                    vec![self.point(), self.point()]
                } else {
                    vec![self.point()]
                };
                Ok(json!({"value": rows}))
            }
            ["rest", "--method", "put", "--url", url, "--body", body] => {
                assert_eq!(*url, format!("{share_url}&$expand=snapshots"));
                let body: Value = serde_json::from_str(body).unwrap();
                let request = body["properties"]["metadata"][SNAPSHOT_MARKER]
                    .as_str()
                    .unwrap();
                assert_eq!(
                    body,
                    json!({"properties": {"metadata": {SNAPSHOT_MARKER: request}}})
                );
                assert!(request.starts_with("airgap-"));
                self.marker.replace(request.into());
                self.writes.set(self.writes.get() + 1);
                if self.lose_create_response {
                    Err("Mock Azure CLI timed out after the request reached Azure".into())
                } else {
                    Ok(Value::Null)
                }
            }
            ["rest", "--method", "get", "--url", url, "--headers", header] => {
                assert_eq!(*url, share_url);
                assert_eq!(*header, format!("x-ms-snapshot={SNAPSHOT_AT}"));
                self.exact_reads.set(self.exact_reads.get() + 1);
                let mut row = self.point();
                row["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("snapshotTime");
                if state == ProviderState::WrongSnapshotRead {
                    row["id"] = json!(format!("{}/different-share", Self::share_list()));
                }
                Ok(row)
            }
            _ => panic!("Unexpected Azure CLI operation {args:?}"),
        }
    }

    fn pause(&self) {
        self.pauses.set(self.pauses.get() + 1);
    }
}

fn config_value() -> Value {
    json!({
        "provider": "azure", "auth_home": "/home/cloud-test", "tenant": TENANT,
        "subscription": SUBSCRIPTION, "region": "eastus",
        "targets": [{
            "kind": "file_share", "resource_group": "test", "name": "saved-share",
            "identity": SHARE_AT, "storage_account": {"name": "testfiles", "identity": ACCOUNT_AT}
        }]
    })
}

#[test]
fn captures_verifies_and_reuses_the_same_azure_files_snapshot() -> Res<()> {
    let config: Config = serde_json::from_value(config_value()).unwrap();
    for lost_response in [false, true] {
        let cli = AzureCli {
            lose_create_response: lost_response,
            ..Default::default()
        };
        let scan = config.scan_with(&cli)?;
        let source = &scan.objects[0];
        assert_eq!(source.kind, "share");
        assert_eq!(source.state.as_deref(), Some("available"));
        let receipt = config.backup_with(&cli, source, "request-001")?;
        assert_eq!(receipt["storage"], "provider_hosted");
        assert_eq!(
            receipt["source_identity"],
            format!("{ACCOUNT_AT}/{SHARE_AT}")
        );
        assert_eq!(
            receipt["points"][0]["locator"],
            format!("{}?sharesnapshot={SNAPSHOT_AT}", AzureCli::share_id())
        );
        assert_eq!(receipt["points"][0]["captured_at"], SNAPSHOT_AT);
        assert_eq!(
            crate::sources::cloud::recovery_hint(&receipt),
            Some(RecoveryHint::AzureFiles {
                account: "testfiles".into(),
                snapshot: SNAPSHOT_AT.into()
            })
        );
        let mut altered = receipt.clone();
        altered["points"][0]["captured_at"] = json!(SHARE_AT);
        assert!(crate::sources::cloud::recovery_hint(&altered).is_none());
        assert_eq!(receipt["points"][0]["identity"], ETAG);
        let workload = crate::native_point::Workload {
            lineage: crate::native_point::Lineage {
                platform: "cloud".into(),
                source: "test-azure".into(),
                instance: scan.instance,
                object: source.id.clone(),
                identity: source.identity.clone().unwrap(),
            },
            name: source.name.clone(),
            label: "Test Azure".into(),
            consistency: Some(crate::native_point::Consistency::ProviderSnapshot),
            coordinated_storage: None,
            origin: Some(crate::native_point::Origin {
                kind: source.kind.clone(),
                captured: crate::timefmt::provider_time(SNAPSHOT_AT).unwrap(),
                format: "Provider snapshot receipt".into(),
            }),
            server: None,
        };
        assert!(workload.valid_capture());
        assert_eq!(cli.exact_reads.get(), 1);
        assert_eq!(config.backup_with(&cli, source, "request-001")?, receipt);
        config.verify_with(&cli, source, &receipt)?;

        assert_eq!(config.restore_label(source), None);
        assert!(
            config
                .restore_with(&cli, source, &receipt, "recovery-test")
                .is_err()
        );
        assert_eq!(cli.writes.get(), 1);
        assert_eq!(cli.pauses.get(), 1);
    }
    Ok(())
}

#[test]
fn refuses_unpinned_azure_files_config_and_live_scope_before_mutation() -> Res<()> {
    for (key, value) in [
        ("storage_account", Value::Null),
        (
            "storage_account",
            json!({"name": "bad/account", "identity": ACCOUNT_AT}),
        ),
        ("identity", json!("not-a-generation")),
        ("name", json!("path?api-version=bad")),
    ] {
        let mut input = config_value();
        input["targets"][0][key] = value;
        let config: Config = serde_json::from_value(input).unwrap();
        assert!(config.check().is_err());
    }
    let config: Config = serde_json::from_value(config_value()).unwrap();
    let cli = AzureCli::default();
    let scan = config.scan_with(&cli)?;
    for state in [
        ProviderState::WrongTenant,
        ProviderState::WrongAccount,
        ProviderState::MissingShareGeneration,
        ProviderState::WrongShareGeneration,
        ProviderState::ForeignPage,
    ] {
        cli.state.set(state);
        assert!(
            config
                .backup_with(&cli, &scan.objects[0], "request-001")
                .is_err()
        );
    }
    assert_eq!(cli.writes.get(), 0);
    Ok(())
}

#[test]
fn refuses_an_azure_files_receipt_when_snapshot_evidence_changes() -> Res<()> {
    let config: Config = serde_json::from_value(config_value()).unwrap();
    let cli = AzureCli::default();
    let scan = config.scan_with(&cli)?;
    let source = &scan.objects[0];
    let receipt = config.backup_with(&cli, source, "request-001")?;
    for state in [
        ProviderState::MissingPoint,
        ProviderState::DuplicateMarker,
        ProviderState::ChangedSnapshot,
        ProviderState::WrongSnapshotRead,
        ProviderState::WrongShareGeneration,
    ] {
        cli.state.set(state);
        assert!(config.verify_with(&cli, source, &receipt).is_err());
    }
    cli.state.set(ProviderState::Ready);
    let mut altered = receipt.clone();
    altered["points"][0]["captured_at"] = json!(ACCOUNT_AT);
    assert!(config.verify_with(&cli, source, &altered).is_err());
    assert_eq!(cli.writes.get(), 1);
    Ok(())
}

#[test]
fn bounds_missing_azure_files_snapshot_reconciliation_and_rechecks_generation() -> Res<()> {
    let config: Config = serde_json::from_value(config_value()).unwrap();
    for (state, pauses) in [
        (ProviderState::MissingPoint, SNAPSHOT_READS - 1),
        (ProviderState::ShareReplacedAfterCreate, 1),
    ] {
        let cli = AzureCli::default();
        let scan = config.scan_with(&cli)?;
        cli.state.set(state);
        assert!(
            config
                .backup_with(&cli, &scan.objects[0], "request-001")
                .is_err()
        );
        assert_eq!(cli.writes.get(), 1);
        assert_eq!(cli.pauses.get(), pauses);
        assert_eq!(cli.exact_reads.get(), 0);
        if state == ProviderState::MissingPoint {
            let reopened: Config = serde_json::from_value(config_value()).unwrap();
            let source = &scan.objects[0];
            assert!(
                reopened
                    .backup_with(&cli, source, "request-001")
                    .unwrap_err()
                    .contains("already reserved")
            );
            cli.state.set(ProviderState::Ready);
            let receipt = reopened.backup_with(&cli, source, "request-001")?;
            reopened.verify_with(&cli, source, &receipt)?;
            assert_eq!(cli.writes.get(), 1);
        }
    }
    Ok(())
}
