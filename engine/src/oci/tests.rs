use super::*;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};

const BYTES: &[u8] = b"fixture-verified-qcow2";
const IMAGE: &str = "ocid1.image.oc1.iad.aaaaaaaaaaaaaaaaaa";
const INSTANCE: &str = "ocid1.instance.oc1.iad.aaaaaaaaaaaaaaaaaa";
const VNIC: &str = "ocid1.vnic.oc1.iad.aaaaaaaaaaaaaaaaaa";
const ROUTE: &str = "ocid1.routetable.oc1.iad.aaaaaaaaaaaaaaaaaa";
const ETAG: &str = "4c856109-8e74-4714-a748-390ea84fe82e";

fn target_site(remove: bool) -> Site {
    Site::from_value(json!({
        "version":1,
        "targets":{"lab":{
            "label":"Recovery lab","auth_home":"/var/lib/airgap/oci",
            "profile":"AIRGAP","tenancy":"ocid1.tenancy.oc1..aaaaaaaaaaaaaaaaaa",
            "compartment":"ocid1.compartment.oc1..aaaaaaaaaaaaaaaaaa","region":"us-ashburn-1",
            "availability_domain":"Abcd:IAD-AD-1","namespace":"labnamespace","bucket":"airgap-staging",
            "vcn":"ocid1.vcn.oc1.iad.aaaaaaaaaaaaaaaaaa","subnet":"ocid1.subnet.oc1.iad.aaaaaaaaaaaaaaaaaa",
            "shape":"VM.Standard.E5.Flex","ocpus":2,"memory_gib":8,"name_prefix":"recovery",
            "max_image_bytes":40_000_000_000u64,"approved_vms":["demo"],"remove_staging_object":remove
        }}
    })).unwrap()
}

fn param<'a>(args: &[&'a str], flag: &str) -> &'a str {
    args.windows(2).find(|pair| pair[0] == flag).unwrap()[1]
}

#[derive(Default)]
struct Fake {
    calls: RefCell<Vec<String>>,
    object: RefCell<Option<Value>>,
    image: RefCell<Option<Value>>,
    instance: RefCell<Option<Value>>,
    corrupt: Cell<bool>,
    public: Cell<bool>,
    mismatched_vnic: Cell<bool>,
    import_response_lost: Cell<bool>,
}

impl Fake {
    fn writes(&self, verb: &str) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|name| *name == verb)
            .count()
    }
}

impl provider::Runner for Fake {
    fn call(&self, t: &Target, args: &[&str], _: Duration) -> Res<Value> {
        self.calls
            .borrow_mut()
            .push(args.iter().take(3).copied().collect::<Vec<_>>().join(" "));
        Ok(match &args[..3] {
            ["os", "ns", "get"] => json!({"data":t.namespace}),
            ["iam", "compartment", "get"] => {
                assert_eq!(param(args, "--compartment-id"), t.compartment);
                json!({"data":{"id":t.compartment,"compartment-id":t.tenancy,"lifecycle-state":"ACTIVE"}})
            }
            ["os", "bucket", "get"] => json!({"data":{"name":t.bucket,"namespace":t.namespace,
                "compartment-id":t.compartment,"public-access-type":"NoPublicAccess","storage-tier":"Standard","versioning":"Disabled"}}),
            ["os", "preauth-request", "list"] => json!({"data":[]}),
            ["network", "vcn", "get"] => {
                json!({"data":{"id":t.vcn,"compartment-id":t.compartment,"lifecycle-state":"AVAILABLE"}})
            }
            ["network", "subnet", "get"] => {
                json!({"data":{"id":t.subnet,"vcn-id":t.vcn,"compartment-id":t.compartment,
                "lifecycle-state":"AVAILABLE","prohibit-public-ip-on-vnic":!self.public.get(),"route-table-id":ROUTE}})
            }
            ["network", "route-table", "get"] => {
                json!({"data":{"id":ROUTE,"compartment-id":t.compartment,"vcn-id":t.vcn,"route-rules":[]}})
            }
            ["iam", "availability-domain", "list"] => {
                json!({"data":[{"name":t.availability_domain}]})
            }
            ["compute", "image", "list"] => {
                json!({"data":self.image.borrow().iter().cloned().collect::<Vec<_>>()})
            }
            ["compute", "instance", "list"] => {
                json!({"data":self.instance.borrow().iter().cloned().collect::<Vec<_>>()})
            }
            ["os", "object", "list"] => json!({"data":self.object.borrow().iter()
                .map(|v| json!({"name":v["name"],"size":v["size"],"etag":ETAG})).collect::<Vec<_>>()}),
            ["os", "object", "head"] => self.object.borrow().clone().unwrap(),
            ["os", "object", "put"] => {
                assert!(args.contains(&"--no-overwrite"));
                assert!(args.contains(&"--verify-checksum"));
                assert_eq!(fs::read(param(args, "--file")).unwrap(), BYTES);
                let metadata: Value = serde_json::from_str(param(args, "--metadata")).unwrap();
                assert!(self.object.borrow().is_none());
                self.object.replace(Some(json!({"name":param(args,"--name"),"size":BYTES.len(),
                    "etag":ETAG,"opc-meta-airgap-request":metadata["airgap-request"],"opc-meta-airgap-sha256":metadata["airgap-sha256"]})));
                Value::Null
            }
            ["os", "object", "get"] => {
                assert_eq!(param(args, "--if-match"), ETAG);
                let data = if self.corrupt.get() {
                    b"different".as_slice()
                } else {
                    BYTES
                };
                fs::write(param(args, "--file"), data).unwrap();
                Value::Null
            }
            ["compute", "image", "import"] => {
                assert_eq!(args[3], "from-object");
                assert_eq!(param(args, "--source-image-type"), "QCOW2");
                assert_eq!(param(args, "--launch-mode"), "PARAVIRTUALIZED");
                assert_eq!(
                    param(args, "--name"),
                    self.object.borrow().as_ref().unwrap()["name"]
                );
                let tags: Value = serde_json::from_str(param(args, "--freeform-tags")).unwrap();
                let row = json!({"id":IMAGE,"compartment-id":t.compartment,"display-name":param(args,"--display-name"),
                    "freeform-tags":tags,"launch-mode":"PARAVIRTUALIZED","lifecycle-state":"IMPORTING"});
                assert!(self.image.replace(Some(row.clone())).is_none());
                if self.import_response_lost.get() {
                    return Err("OCI service request outcome is unknown".into());
                }
                json!({"data":row})
            }
            ["compute", "image", "get"] => {
                assert_eq!(param(args, "--image-id"), IMAGE);
                let mut saved = self.image.borrow_mut();
                let row = saved.as_mut().unwrap();
                let prior = row.clone();
                row["lifecycle-state"] = json!("AVAILABLE");
                json!({"data":prior})
            }
            ["compute", "shape", "list"] => json!({"data":[{"shape":t.shape}]}),
            ["compute", "instance", "launch"] => {
                assert_eq!(param(args, "--image-id"), IMAGE);
                assert_eq!(param(args, "--subnet-id"), t.subnet);
                assert_eq!(param(args, "--assign-public-ip"), "false");
                assert_eq!(param(args, "--assign-ipv6-ip"), "false");
                let tags: Value = serde_json::from_str(param(args, "--freeform-tags")).unwrap();
                let row = json!({"id":INSTANCE,"image-id":IMAGE,"compartment-id":t.compartment,
                    "display-name":param(args,"--display-name"),"availability-domain":t.availability_domain,
                    "shape":t.shape,"shape-config":{"ocpus":t.ocpus,"memory-in-gbs":t.memory_gib},
                    "freeform-tags":tags,"lifecycle-state":"PROVISIONING"});
                assert!(self.instance.replace(Some(row.clone())).is_none());
                json!({"data":row})
            }
            ["compute", "instance", "get"] => {
                assert_eq!(param(args, "--instance-id"), INSTANCE);
                let mut saved = self.instance.borrow_mut();
                let row = saved.as_mut().unwrap();
                let prior = row.clone();
                row["lifecycle-state"] = json!("RUNNING");
                json!({"data":prior})
            }
            ["compute", "vnic-attachment", "list"] => {
                json!({"data":[{"vnic-id":VNIC,"instance-id":INSTANCE,"subnet-id":t.subnet,
                "compartment-id":t.compartment,"lifecycle-state":"ATTACHED"}]})
            }
            ["network", "vnic", "get"] => {
                json!({"data":{"id":VNIC,"subnet-id":t.subnet,"is-primary":true,
                "public-ip":if self.mismatched_vnic.get(){json!("192.0.2.12")}else{Value::Null},"private-ip":"10.1.0.2"}})
            }
            ["os", "object", "delete"] => {
                assert_eq!(param(args, "--if-match"), ETAG);
                assert_eq!(
                    param(args, "--name"),
                    self.object.borrow().as_ref().unwrap()["name"]
                );
                self.object.replace(None);
                Value::Null
            }
            _ => panic!("unexpected fake OCI call {args:?}"),
        })
    }
    fn pause(&self) {}
}

fn fake_stage(dir: &Path) -> Res<Staged> {
    let image = dir.join("fixture.qcow2");
    fs::write(&image, BYTES).unwrap();
    let proof = source::image_digest(&image)?;
    Ok(Staged { image, proof })
}

#[test]
fn exact_scope_confirmation_and_revision_are_required() {
    let site = target_site(false);
    let revision = site.targets["lab"].revision();
    assert!(
        site.select(
            "lab",
            "demo",
            "recovery-demo",
            &revision,
            "RESTORE recovery-demo TO lab"
        )
        .is_ok()
    );
    assert!(
        site.select(
            "lab",
            "demo",
            "recovery-demo",
            "stale",
            "RESTORE recovery-demo TO lab"
        )
        .is_err()
    );
    assert!(
        site.select(
            "lab",
            "another-vm",
            "recovery-demo",
            &revision,
            "RESTORE recovery-demo TO lab"
        )
        .is_err()
    );
    assert!(
        site.select(
            "lab",
            "demo",
            "recovery-demo",
            &revision,
            "RESTORE recovery-demo TO another"
        )
        .is_err()
    );
    assert!(
        site.select(
            "lab",
            "demo",
            "./invalid",
            &revision,
            "RESTORE ./invalid TO lab"
        )
        .is_err()
    );
}

#[test]
fn verified_stage_imports_once_and_recovers_lost_response() {
    let site = target_site(true);
    let target = &site.targets["lab"];
    let cli = Fake::default();
    cli.import_response_lost.set(true);
    let provider = Provider { target, cli: &cli };
    let root = crate::testdir::TempDir::new("oci-resume");
    let path = root.join("state.json");
    let mut progress = Progress::new(
        "lab",
        target,
        "20261215-000000_demo",
        "manifest-test",
        "recovery-demo",
    );
    let _lock = state_lock(&path).unwrap();
    assert!(restore_provider(&provider, &mut progress, &path, root.as_ref(), fake_stage).is_err());
    assert!(progress.import_submitted && progress.verified_object);
    assert!(progress.image_id.is_none());
    assert_eq!(cli.writes("compute instance launch"), 0);
    let mut progress = Progress::read(&path).unwrap().unwrap();
    let never_stage = |_: &Path| -> Res<Staged> { panic!("Verified object was restaged") };
    restore_provider(&provider, &mut progress, &path, root.as_ref(), never_stage).unwrap();
    restore_provider(&provider, &mut progress, &path, root.as_ref(), never_stage).unwrap();
    assert_eq!(cli.writes("os object put"), 1);
    assert_eq!(cli.writes("os object get"), 1);
    assert_eq!(cli.writes("compute image import"), 1);
    assert_eq!(cli.writes("compute instance launch"), 1);
    assert_eq!(cli.writes("os object delete"), 1);
    assert_eq!(progress.phase, "complete");
    assert!(progress.removed_object);
}

#[test]
fn public_subnet_and_staging_readback_mismatch_block_provider_writes() {
    let site = target_site(true);
    let target = &site.targets["lab"];
    let cli = Fake::default();
    let provider = Provider { target, cli: &cli };
    let root = crate::testdir::TempDir::new("oci-negative");
    let path = root.join("state.json");
    let mut progress = Progress::new(
        "lab",
        target,
        "20261215-000000_demo",
        "manifest-test",
        "recovery-demo",
    );
    let _lock = state_lock(&path).unwrap();
    cli.public.set(true);
    assert!(
        restore_provider(&provider, &mut progress, &path, root.as_ref(), |_| panic!(
            "Staged for a public target"
        ))
        .is_err()
    );
    assert_eq!(cli.writes("os object put"), 0);
    cli.public.set(false);
    cli.corrupt.set(true);
    assert!(restore_provider(&provider, &mut progress, &path, root.as_ref(), fake_stage).is_err());
    assert_eq!(cli.writes("compute image import"), 0);
    assert_eq!(cli.writes("os object delete"), 0);
    cli.corrupt.set(false);
    cli.mismatched_vnic.set(true);
    assert!(
        restore_provider(&provider, &mut progress, &path, root.as_ref(), |_| panic!(
            "Restaged an existing object"
        ))
        .is_err()
    );
    assert!(progress.instance_id.is_some());
    assert_eq!(cli.writes("os object delete"), 0);
    assert_ne!(progress.phase, "complete");
}
