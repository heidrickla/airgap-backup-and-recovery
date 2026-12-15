use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Progress, run_tool, source::image_digest};
use crate::oci_restore::{Target, ocid};
use crate::offsite::digest::FileDigest;
use crate::util::Res;

const SHORT: Duration = Duration::from_secs(120);
const TRANSFER: Duration = Duration::from_secs(90 * 60);

pub(super) trait Runner {
    fn call(&self, target: &Target, args: &[&str], limit: Duration) -> Res<Value>;
    fn pause(&self) {
        std::thread::sleep(Duration::from_secs(10));
    }
}

pub(super) struct Cli;
impl Runner for Cli {
    fn call(&self, target: &Target, args: &[&str], limit: Duration) -> Res<Value> {
        let config = format!("{}/.oci/config", target.auth_home);
        let mut command = vec![
            "--config-file",
            &config,
            "--cli-rc-file",
            "/dev/null",
            "--profile",
            &target.profile,
            "--auth",
            "api_key",
            "--region",
            &target.region,
            "--output",
            "json",
            "--connection-timeout",
            "10",
            "--read-timeout",
            "90",
            "--no-retry",
        ];
        command.extend_from_slice(args);
        let output = run_tool("oci", &command, limit, Path::new(&target.auth_home))?;
        if matches!(args, ["os", "object", "get" | "put" | "delete", ..])
            || output.iter().all(u8::is_ascii_whitespace)
        {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&output).map_err(|_| "OCI CLI returned invalid JSON".into())
    }
}

pub(super) struct Provider<'a> {
    pub target: &'a Target,
    pub cli: &'a dyn Runner,
}

impl Provider<'_> {
    fn run(&self, args: &[&str]) -> Res<Value> {
        self.cli.call(self.target, args, SHORT)
    }

    pub fn preflight(&self) -> Res<()> {
        let t = self.target;
        let namespace = self.run(&["os", "ns", "get"])?;
        let root = self.run(&[
            "iam",
            "compartment",
            "get",
            "--compartment-id",
            &t.compartment,
        ])?;
        if namespace["data"] != t.namespace
            || root["data"]["id"] != t.compartment
            || root["data"]["compartment-id"] != t.tenancy
            || root["data"]["lifecycle-state"] != "ACTIVE"
        {
            return Err(
                "OCI profile does not match the configured tenancy, namespace, and compartment"
                    .into(),
            );
        }
        let bucket = self.run(&[
            "os",
            "bucket",
            "get",
            "--namespace",
            &t.namespace,
            "--bucket-name",
            &t.bucket,
        ])?;
        let bucket = &bucket["data"];
        if bucket["name"] != t.bucket
            || bucket["namespace"] != t.namespace
            || bucket["compartment-id"] != t.compartment
            || bucket["public-access-type"] != "NoPublicAccess"
            || bucket["storage-tier"] != "Standard"
            || bucket["versioning"] != "Disabled"
        {
            return Err("OCI staging requires a private Standard bucket with versioning disabled in the recovery compartment".into());
        }
        let access = self.run(&[
            "os",
            "preauth-request",
            "list",
            "--namespace",
            &t.namespace,
            "--bucket-name",
            &t.bucket,
            "--all",
        ])?;
        if !access["data"].as_array().is_some_and(Vec::is_empty) {
            return Err("OCI staging bucket has preauthenticated access".into());
        }
        let vcn = self.run(&["network", "vcn", "get", "--vcn-id", &t.vcn])?;
        let vcn = &vcn["data"];
        let subnet = self.run(&["network", "subnet", "get", "--subnet-id", &t.subnet])?;
        let subnet = &subnet["data"];
        if vcn["id"] != t.vcn
            || vcn["compartment-id"] != t.compartment
            || vcn["lifecycle-state"] != "AVAILABLE"
            || subnet["id"] != t.subnet
            || subnet["vcn-id"] != t.vcn
            || subnet["compartment-id"] != t.compartment
            || subnet["lifecycle-state"] != "AVAILABLE"
            || subnet["prohibit-public-ip-on-vnic"] != true
            || subnet["prohibit-internet-ingress"] == false
            || !subnet["ipv6-cidr-block"].is_null()
            || !empty(&subnet["ipv6-cidr-blocks"])
            || subnet["availability-domain"]
                .as_str()
                .is_some_and(|value| value != t.availability_domain)
        {
            return Err(
                "OCI recovery subnet is not an available private IPv4 subnet in the pinned VCN"
                    .into(),
            );
        }
        let route = resource(subnet, "route-table-id", "routetable")?;
        let routes = self.run(&["network", "route-table", "get", "--rt-id", route])?;
        let routes = &routes["data"];
        if routes["id"] != route
            || routes["vcn-id"] != t.vcn
            || routes["compartment-id"] != t.compartment
            || !routes["route-rules"].as_array().is_some_and(Vec::is_empty)
        {
            return Err(
                "OCI recovery subnet must use a dedicated route table with no routes".into(),
            );
        }
        let domains = self.run(&[
            "iam",
            "availability-domain",
            "list",
            "--compartment-id",
            &t.tenancy,
        ])?;
        if !domains["data"].as_array().is_some_and(|domains| {
            domains
                .iter()
                .any(|domain| domain["name"] == t.availability_domain)
        }) {
            return Err(
                "OCI recovery availability domain is outside the pinned tenancy and region".into(),
            );
        }
        Ok(())
    }

    pub fn object(&self, run: &Progress) -> Res<Option<String>> {
        let t = self.target;
        let list = self.run(&[
            "os",
            "object",
            "list",
            "--namespace",
            &t.namespace,
            "--bucket-name",
            &t.bucket,
            "--prefix",
            &run.object,
            "--fields",
            "name,size,etag",
            "--all",
        ])?;
        let items = list["data"]
            .as_array()
            .ok_or("OCI object list is invalid")?;
        let mut exact = items.iter().filter(|v| v["name"] == run.object);
        let Some(row) = exact.next() else {
            return Ok(None);
        };
        if exact.next().is_some() || row["size"].as_u64() != run.bytes {
            return Err(
                "OCI staging object size or identity differs from the restore receipt".into(),
            );
        }
        let etag = token(row, "etag")?;
        let head = self.run(&[
            "os",
            "object",
            "head",
            "--namespace",
            &t.namespace,
            "--bucket-name",
            &t.bucket,
            "--name",
            &run.object,
        ])?;
        if head["etag"] != etag
            || head["opc-meta-airgap-request"] != run.id
            || head["opc-meta-airgap-sha256"].as_str() != run.sha256.as_deref()
            || run.etag.as_deref().is_some_and(|known| known != etag)
        {
            return Err("OCI staging object does not match this restore's upload proof".into());
        }
        Ok(Some(etag.into()))
    }

    pub fn upload(&self, run: &Progress, file: &Path) -> Res<()> {
        let t = self.target;
        let path = file.to_str().ok_or("Invalid OCI staging path")?;
        let metadata = json!({"airgap-request": run.id, "airgap-sha256": run.sha256}).to_string();
        self.cli.call(
            t,
            &[
                "os",
                "object",
                "put",
                "--namespace",
                &t.namespace,
                "--bucket-name",
                &t.bucket,
                "--name",
                &run.object,
                "--file",
                path,
                "--no-overwrite",
                "--verify-checksum",
                "--disable-parallel-uploads",
                "--metadata",
                &metadata,
            ],
            TRANSFER,
        )?;
        Ok(())
    }

    pub fn readback(&self, run: &Progress, etag: &str, file: &Path) -> Res<()> {
        let t = self.target;
        let path = file.to_str().ok_or("Invalid OCI staging path")?;
        self.cli.call(
            t,
            &[
                "os",
                "object",
                "get",
                "--namespace",
                &t.namespace,
                "--bucket-name",
                &t.bucket,
                "--name",
                &run.object,
                "--file",
                path,
                "--if-match",
                etag,
                "--no-multipart",
            ],
            TRANSFER,
        )?;
        let FileDigest { size, sha256, .. } = image_digest(file)?;
        if Some(size) != run.bytes || Some(sha256.as_str()) != run.sha256.as_deref() {
            return Err("OCI object readback differs from the locally verified QCOW2 image".into());
        }
        Ok(())
    }

    pub fn image(&self, run: &Progress) -> Res<Option<String>> {
        let list = self.run(&[
            "compute",
            "image",
            "list",
            "--compartment-id",
            &self.target.compartment,
            "--display-name",
            &run.image_name,
            "--all",
        ])?;
        self.owned_id(&list["data"], &run.image_name, "image", run)
    }

    pub fn instance(&self, run: &Progress) -> Res<Option<String>> {
        let list = self.run(&[
            "compute",
            "instance",
            "list",
            "--compartment-id",
            &self.target.compartment,
            "--display-name",
            &run.name,
            "--all",
        ])?;
        self.owned_id(&list["data"], &run.name, "instance", run)
    }

    fn owned_id(
        &self,
        values: &Value,
        name: &str,
        kind: &str,
        run: &Progress,
    ) -> Res<Option<String>> {
        let rows = values
            .as_array()
            .ok_or("OCI exact resource lookup returned an invalid list")?;
        match rows.as_slice() {
            [] => Ok(None),
            [row] => {
                // Initial name checks run before the image is staged. An unrelated name
                // must still fail without starting an upload.
                self.owned(row, name, run)?;
                Ok(Some(resource(row, "id", kind)?.into()))
            }
            _ => Err("OCI recovery name matches multiple provider resources".into()),
        }
    }

    fn owned(&self, row: &Value, name: &str, run: &Progress) -> Res<()> {
        if row["compartment-id"] != self.target.compartment
            || row["display-name"] != name
            || row["freeform-tags"]["AirgapRestore"] != run.id
            || row["freeform-tags"]["AirgapManifest"] != run.manifest
            || run.sha256.is_none()
            || row["freeform-tags"]["AirgapArtifact"].as_str() != run.sha256.as_deref()
        {
            return Err("OCI recovery name belongs to an unrelated resource".into());
        }
        Ok(())
    }

    fn tags(run: &Progress) -> String {
        json!({"AirgapRestore": run.id, "AirgapManifest": run.manifest, "AirgapArtifact": run.sha256}).to_string()
    }

    pub fn import(&self, run: &Progress) -> Res<String> {
        let t = self.target;
        let tags = Self::tags(run);
        let row = self.run(&[
            "compute",
            "image",
            "import",
            "from-object",
            "--compartment-id",
            &t.compartment,
            "--namespace",
            &t.namespace,
            "--bucket-name",
            &t.bucket,
            "--name",
            &run.object,
            "--display-name",
            &run.image_name,
            "--operating-system",
            "Linux",
            "--source-image-type",
            "QCOW2",
            "--launch-mode",
            "PARAVIRTUALIZED",
            "--freeform-tags",
            &tags,
        ])?;
        let row = &row["data"];
        self.owned(row, &run.image_name, run)?;
        Ok(resource(row, "id", "image")?.into())
    }

    pub fn image_ready(&self, run: &Progress, id: &str) -> Res<()> {
        self.wait("image import", || {
            let row = self.run(&["compute", "image", "get", "--image-id", id])?;
            let row = &row["data"];
            self.owned(row, &run.image_name, run)?;
            if row["id"] != id || row["launch-mode"] != "PARAVIRTUALIZED" {
                return Err(
                    "OCI custom image identity or launch mode differs from the restore receipt"
                        .into(),
                );
            }
            state(row, "AVAILABLE", &["IMPORTING", "PROVISIONING"])
        })
    }

    pub fn check_shape(&self, image: &str) -> Res<()> {
        let t = self.target;
        let list = self.run(&[
            "compute",
            "shape",
            "list",
            "--compartment-id",
            &t.compartment,
            "--availability-domain",
            &t.availability_domain,
            "--image-id",
            image,
            "--all",
        ])?;
        if !list["data"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["shape"] == t.shape))
        {
            return Err("The imported OCI image is incompatible with the configured shape or availability domain".into());
        }
        Ok(())
    }

    pub fn launch(&self, run: &Progress, image: &str) -> Res<String> {
        let t = self.target;
        let shape = json!({"ocpus":t.ocpus,"memoryInGBs":t.memory_gib}).to_string();
        let tags = Self::tags(run);
        let cmd = self.run(&[
            "compute",
            "instance",
            "launch",
            "--compartment-id",
            &t.compartment,
            "--availability-domain",
            &t.availability_domain,
            "--subnet-id",
            &t.subnet,
            "--image-id",
            image,
            "--shape",
            &t.shape,
            "--shape-config",
            &shape,
            "--display-name",
            &run.name,
            "--assign-public-ip",
            "false",
            "--assign-ipv6-ip",
            "false",
            "--assign-private-dns-record",
            "false",
            "--freeform-tags",
            &tags,
        ])?;
        let row = &cmd["data"];
        self.owned(row, &run.name, run)?;
        Ok(resource(row, "id", "instance")?.into())
    }

    pub fn instance_ready(&self, run: &Progress, id: &str, image: &str) -> Res<()> {
        let t = self.target;
        self.wait("instance launch", || {
            let row = self.run(&["compute", "instance", "get", "--instance-id", id])?;
            let row = &row["data"];
            self.owned(row, &run.name, run)?;
            let source = row["image-id"]
                .as_str()
                .or_else(|| row["source-details"]["image-id"].as_str());
            if row["id"] != id
                || source != Some(image)
                || row["shape"] != t.shape
                || row["availability-domain"] != t.availability_domain
                || row["shape-config"]["ocpus"].as_f64() != Some(f64::from(t.ocpus))
                || row["shape-config"]["memory-in-gbs"].as_f64() != Some(f64::from(t.memory_gib))
            {
                return Err(
                    "The OCI instance fields differ from the pinned image and placement".into(),
                );
            }
            if !state(row, "RUNNING", &["STARTING", "PROVISIONING"])? {
                return Ok(false);
            }
            let links = self.run(&[
                "compute",
                "vnic-attachment",
                "list",
                "--compartment-id",
                &t.compartment,
                "--instance-id",
                id,
                "--all",
            ])?;
            let rows = links["data"]
                .as_array()
                .ok_or("OCI VNIC attachments are unavailable")?;
            let [link] = rows.as_slice() else {
                if rows.is_empty() {
                    return Ok(false);
                }
                return Err("OCI restored instance has more than one VNIC".into());
            };
            if link["instance-id"] != id
                || link["subnet-id"] != t.subnet
                || link["compartment-id"] != t.compartment
            {
                return Err("OCI VNIC attachment is outside the configured isolation scope".into());
            }
            if !state(link, "ATTACHED", &["ATTACHING"])? {
                return Ok(false);
            }
            let vnic = resource(link, "vnic-id", "vnic")?;
            let detail = self.run(&["network", "vnic", "get", "--vnic-id", vnic])?;
            let detail = &detail["data"];
            if detail["id"] != vnic
                || detail["subnet-id"] != t.subnet
                || detail["is-primary"] != true
                || !detail["public-ip"].is_null()
                || !empty(&detail["ipv6-addresses"])
                || !detail["private-ip"]
                    .as_str()
                    .is_some_and(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
            {
                return Err(
                    "OCI restored instance does not have exactly one private recovery VNIC".into(),
                );
            }
            Ok(true)
        })
    }

    pub fn remove_object(&self, run: &Progress) -> Res<()> {
        let Some(owned) = self.object(run)? else {
            return Ok(());
        };
        if run.etag.as_deref() != Some(&owned) {
            return Err("OCI staging cleanup requires the verified object ETag".into());
        }
        let t = self.target;
        self.run(&[
            "os",
            "object",
            "delete",
            "--namespace",
            &t.namespace,
            "--bucket-name",
            &t.bucket,
            "--name",
            &run.object,
            "--if-match",
            &owned,
            "--force",
        ])?;
        if self.object(run)?.is_some() {
            return Err("OCI staging object deletion has not been verified".into());
        }
        Ok(())
    }

    fn wait(&self, operation: &str, mut done: impl FnMut() -> Res<bool>) -> Res<()> {
        let start = Instant::now();
        for _ in 0..180 {
            if done()? {
                return Ok(());
            }
            if start.elapsed() >= Duration::from_secs(30 * 60) {
                break;
            }
            self.cli.pause();
        }
        Err(format!(
            "OCI {operation} is still pending. Select the same restore destination to resume."
        ))
    }
}

fn token<'a>(value: &'a Value, field: &str) -> Res<&'a str> {
    value[field]
        .as_str()
        .filter(|key| {
            !key.is_empty()
                && key.len() <= 256
                && key.as_bytes()[0].is_ascii_alphanumeric()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
        .ok_or_else(|| "OCI resource identity is missing or invalid".into())
}

fn resource<'a>(value: &'a Value, field: &str, kind: &str) -> Res<&'a str> {
    token(value, field).and_then(|id| {
        if ocid(id, kind) {
            Ok(id)
        } else {
            Err("OCI returned an unexpected resource identity".into())
        }
    })
}

fn empty(value: &Value) -> bool {
    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
}

fn state(row: &Value, ready: &str, pending: &[&str]) -> Res<bool> {
    match row["lifecycle-state"].as_str() {
        Some(value) if value == ready => Ok(true),
        Some(value) if pending.contains(&value) => Ok(false),
        _ => Err("OCI resource is in an unsuccessful lifecycle state. Review the saved operation status.".into()),
    }
}
