use super::*;
use std::collections::BTreeSet;

const API: &str = "https://www.googleapis.com/compute/v1/";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Gcp {
    auth_home: String,
    configuration: String,
    account: String,
    project: String,
    project_number: String,
    targets: Vec<Target>,
    restore: Option<Restore>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    zone: String,
    name: String,
    identity: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Restore {
    zone: String,
    subnet: String,
    prefix: String,
}

fn numeric_id(value: &str) -> bool {
    value
        .parse::<u64>()
        .is_ok_and(|n| n > 0 && n.to_string() == value)
}

fn zone(value: &str) -> bool {
    label(value, 32)
        && value.matches('-').count() >= 2
        && value
            .rsplit_once('-')
            .is_some_and(|(_, suffix)| suffix.len() == 1)
}

fn account(value: &str) -> bool {
    value.split_once('@').is_some_and(|(local, domain)| {
        token(local, 128, b"_.+-") && token(domain, 128, b"-.") && domain.contains('.')
    })
}

fn ref_path(value: &str) -> &str {
    value
        .strip_prefix(API)
        .or_else(|| value.strip_prefix("https://compute.googleapis.com/compute/v1/"))
        .unwrap_or(value)
}

fn path_is(value: &Value, expected: &str) -> bool {
    value
        .as_str()
        .is_some_and(|path| ref_path(path) == expected)
}

impl Cloud for Gcp {
    fn check(&self) -> Res<()> {
        if !home(&self.auth_home)
            || !label(&self.configuration, 63)
            || !account(&self.account)
            || !label(&self.project, 30)
            || self.project.len() < 6
            || !numeric_id(&self.project_number)
            || self.targets.is_empty()
            || self.targets.len() > 256
        {
            return Err("Invalid Google Cloud connection scope or profile".into());
        }
        let mut targets = BTreeSet::new();
        if self.targets.iter().any(|t| {
            !zone(&t.zone)
                || !label(&t.name, 63)
                || !numeric_id(&t.identity)
                || !targets.insert((&t.zone, &t.name))
        }) {
            return Err("Invalid or duplicate Google Cloud VM target".into());
        }
        if let Some(restore) = &self.restore {
            let Some((region, _)) = restore.zone.rsplit_once('-') else {
                return Err("Invalid Google Cloud restore zone".into());
            };
            let prefix = format!("projects/{}/regions/{region}/subnetworks/", self.project);
            if !zone(&restore.zone)
                || !label(&restore.prefix, 32)
                || !restore
                    .subnet
                    .strip_prefix(&prefix)
                    .is_some_and(|s| label(s, 63))
            {
                return Err("Google Cloud restore subnet must be in the configured project and zone's region".into());
            }
        }
        Ok(())
    }

    fn scope(&self) -> String {
        format!("gcp:{}:{}", self.project, self.project_number)
    }

    fn restore_label(&self, object: &Object) -> Option<String> {
        self.target(object).ok()?;
        self.restore
            .as_ref()
            .map(|r| format!("Google Cloud {}, {}, private VPC", self.project, r.zone))
    }

    fn authenticate(&self, cli: &dyn Runner) -> Res<()> {
        let row = self.run(cli, &["projects", "describe", &self.project])?;
        if row["projectId"] != self.project
            || row["projectNumber"] != self.project_number
            || row["lifecycleState"] != "ACTIVE"
        {
            return Err("Google Cloud project identity differs from the connection".into());
        }
        Ok(())
    }

    fn objects(&self, cli: &dyn Runner) -> Res<Vec<Object>> {
        super::inventory(
            &self.targets,
            |t| self.object(t),
            |t| {
                let row = self.live(cli, t)?;
                let mut object = self.object(t);
                object.state = Some(required(&row, "status")?.into());
                Ok(object)
            },
        )
    }

    fn confirm(&self, cli: &dyn Runner, object: &Object) -> Res<()> {
        self.image_binding(&self.live(cli, self.target(object)?)?)
            .map(|_| ())
    }

    fn capture(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        let (network, disks) = self.image_binding(&self.live(cli, target)?)?;
        let note = format!("airgap:{name}:{}:{network}:{disks}", target.identity);
        ensure(
            cli,
            || self.image(cli, name),
            || {
                self.run(
                    cli,
                    &[
                        "compute",
                        "machine-images",
                        "create",
                        name,
                        "--source-instance",
                        &target.name,
                        "--source-instance-zone",
                        &target.zone,
                        "--description",
                        &note,
                    ],
                )
            },
            |row| {
                self.image_scope(target, row, name)?;
                if row["description"] != note {
                    return Err(
                        "Google Cloud image name belongs to another resource or source layout"
                            .into(),
                    );
                }
                state(
                    required(row, "status")?,
                    "READY",
                    &["CREATING", "UPLOADING"],
                )
            },
        )?;
        if self.image_binding(&self.live(cli, target)?)? != (network, disks) {
            return Err("Google Cloud VM disk or network layout changed during backup".into());
        }
        self.points(cli, object, name)
    }

    fn points(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        let row = self
            .image(cli, name)?
            .ok_or("Google Cloud recovery image is missing")?;
        let (_, proof) = self.image_proof(target, &row, name)?;
        let id = required(&row, "id")?;
        Ok(vec![Point {
            locator: format!("{API}{}", self.image_path(name)),
            identity: format!("{id}:{proof}"),
            captured_at: timestamp(required(&row, "creationTimestamp")?)?.into(),
        }])
    }

    fn recover(
        &self,
        cli: &dyn Runner,
        object: &Object,
        receipt: &Receipt,
        name: &str,
        marker: &str,
    ) -> Res<String> {
        let source = self.target(object)?;
        let placement = self
            .restore
            .as_ref()
            .ok_or("Google Cloud restore network is not configured")?;
        destination(name, &source.name, &placement.prefix)?;
        let image = self
            .image(cli, &receipt.name)?
            .ok_or("Google Cloud recovery image is missing")?;
        let (source_network, proof) = self.image_proof(source, &image, &receipt.name)?;
        let identity = format!("{}:{proof}", required(&image, "id")?);
        if receipt.points[0].identity != identity
            || receipt.points[0].captured_at != timestamp(required(&image, "creationTimestamp")?)?
        {
            return Err("Google Cloud image changed before restore".into());
        }
        let region = placement
            .zone
            .rsplit_once('-')
            .ok_or("Invalid Google Cloud restore zone")?
            .0;
        let subnet_name = placement
            .subnet
            .rsplit('/')
            .next()
            .ok_or("Invalid Google Cloud restore subnet")?;
        let subnet = self.run(
            cli,
            &[
                "compute",
                "networks",
                "subnets",
                "describe",
                subnet_name,
                "--region",
                region,
            ],
        )?;
        let network = self.network(required(&subnet, "network")?)?;
        if !path_is(&subnet["selfLink"], &placement.subnet) || network == source_network {
            return Err("Google Cloud restore requires a distinct private VPC network".into());
        }

        let filter = format!("name={name}");
        let labels = format!("airgap_restore={marker}");
        let note = format!("airgap-restore:{marker}");
        let id = self.instance_path(&placement.zone, name);
        let image_path = self.image_path(&receipt.name);
        let image_url = format!("{API}{image_path}");
        ensure(
            cli,
            || {
                let rows = self.run(
                    cli,
                    &[
                        "compute",
                        "instances",
                        "list",
                        "--zones",
                        &placement.zone,
                        "--filter",
                        &filter,
                    ],
                )?;
                if one(&rows)?.is_none() {
                    return Ok(None);
                }
                self.run(
                    cli,
                    &[
                        "compute",
                        "instances",
                        "describe",
                        name,
                        "--zone",
                        &placement.zone,
                    ],
                )
                .map(Some)
            },
            || {
                self.run(
                    cli,
                    &[
                        "compute",
                        "instances",
                        "create",
                        name,
                        "--zone",
                        &placement.zone,
                        "--source-machine-image",
                        &image_url,
                        "--subnet",
                        &placement.subnet,
                        "--no-address",
                        "--stack-type",
                        "IPV4_ONLY",
                        "--no-service-account",
                        "--no-scopes",
                        "--labels",
                        &labels,
                        "--description",
                        &note,
                    ],
                )
            },
            |out| {
                if !path_is(&out["selfLink"], &id)
                    || out["labels"]["airgap_restore"] != marker
                    || out["description"] != note
                    || !path_is(&out["sourceMachineImage"], &image_path)
                {
                    return Err(
                        "Google Cloud restore name belongs to another resource or source image"
                            .into(),
                    );
                }
                let ready = state(
                    required(out, "status")?,
                    "RUNNING",
                    &["PROVISIONING", "STAGING", "REPAIRING"],
                )?;
                if ready {
                    let nic = one(&out["networkInterfaces"])?
                        .ok_or("Restored Google Cloud VM has no private NIC")?;
                    if !path_is(&nic["subnetwork"], &placement.subnet)
                        || !empty_list(&nic["accessConfigs"])
                        || !empty_list(&nic["ipv6AccessConfigs"])
                        || !empty_list(&out["serviceAccounts"])
                    {
                        return Err("Restored Google Cloud VM differs from the configured private network or identity".into());
                    }
                }
                Ok(ready)
            },
        )?;
        Ok(format!("{API}{id}"))
    }
}

impl Gcp {
    fn run(&self, cli: &dyn Runner, command: &[&str]) -> Res<Value> {
        let mut args = vec![
            "--configuration",
            &self.configuration,
            "--account",
            &self.account,
            "--project",
            &self.project,
            "--quiet",
            "--format=json",
        ];
        args.extend_from_slice(command);
        cli.run("gcloud", &self.auth_home, &args)
    }

    fn image_path(&self, name: &str) -> String {
        format!("projects/{}/global/machineImages/{name}", self.project)
    }

    fn instance_path(&self, zone: &str, name: &str) -> String {
        format!("projects/{}/zones/{zone}/instances/{name}", self.project)
    }

    fn object(&self, t: &Target) -> Object {
        object(
            &self.scope(),
            &self.instance_path(&t.zone, &t.name),
            "vm",
            &t.name,
            &t.identity,
        )
    }

    fn target(&self, object: &Object) -> Res<&Target> {
        self.targets
            .iter()
            .find(|t| matches_object(&self.object(t), object))
            .ok_or_else(|| "Google Cloud object is outside the configured target list".into())
    }

    fn live(&self, cli: &dyn Runner, target: &Target) -> Res<Value> {
        let row = self.run(
            cli,
            &[
                "compute",
                "instances",
                "describe",
                &target.name,
                "--zone",
                &target.zone,
            ],
        )?;
        if row["name"] != target.name
            || row["id"] != target.identity
            || !path_is(
                &row["selfLink"],
                &self.instance_path(&target.zone, &target.name),
            )
        {
            return Err("Google Cloud VM identity or zone differs from the connection".into());
        }
        Ok(row)
    }

    fn network(&self, value: &str) -> Res<String> {
        let prefix = format!("projects/{}/global/networks/", self.project);
        let path = ref_path(value);
        if !path.strip_prefix(&prefix).is_some_and(|s| label(s, 63)) {
            return Err("Google Cloud VPC is outside the configured project".into());
        }
        Ok(hash(&[path]))
    }

    fn image_binding(&self, row: &Value) -> Res<(String, String)> {
        if !matches!(row["status"].as_str(), Some("RUNNING" | "TERMINATED")) {
            return Err("Google Cloud VM is outside the supported backup states".into());
        }
        let nic =
            one(&row["networkInterfaces"])?.ok_or("Google Cloud backup requires one VM NIC")?;
        let id = self.network(required(&nic, "network")?)?;
        let disks = row["disks"]
            .as_array()
            .ok_or("Google Cloud VM disk inventory is missing")?;
        if disks.iter().any(|disk| disk["type"] != "PERSISTENT")
            || disks.iter().filter(|disk| disk["boot"] == true).count() != 1
        {
            return Err(
                "Google Cloud backup requires a persistent boot disk and persistent data disks"
                    .into(),
            );
        }
        Ok((id, self.disk_digest(disks, "source")?))
    }

    fn disk_digest(&self, disks: &[Value], key: &str) -> Res<String> {
        let prefix = format!("projects/{}/", self.project);
        let mut ids = BTreeSet::new();
        for disk in disks {
            let path = ref_path(required(disk, key)?);
            let rest = path
                .strip_prefix(&prefix)
                .ok_or("Google Cloud disk is outside the configured project")?;
            let parts: Vec<_> = rest.split('/').collect();
            if parts.len() != 4
                || !matches!(parts[0], "zones" | "regions")
                || !label(parts[1], 32)
                || parts[2] != "disks"
                || !label(parts[3], 63)
                || !ids.insert(path)
            {
                return Err("Google Cloud disk identity is invalid or repeated".into());
            }
        }
        if ids.is_empty() || ids.len() > 128 {
            return Err("Google Cloud image disk inventory is incomplete".into());
        }
        Ok(hash(&ids.into_iter().collect::<Vec<_>>()))
    }

    fn image(&self, cli: &dyn Runner, name: &str) -> Res<Option<Value>> {
        let rows = self.run(
            cli,
            &[
                "compute",
                "machine-images",
                "list",
                "--filter",
                &format!("name={name}"),
            ],
        )?;
        let Some(row) = one(&rows)? else {
            return Ok(None);
        };
        if row["name"] != name {
            return Err("Google Cloud image lookup returned an unexpected name".into());
        }
        self.run(cli, &["compute", "machine-images", "describe", name])
            .map(Some)
    }

    fn image_scope(&self, target: &Target, row: &Value, name: &str) -> Res<()> {
        if row["name"] != name
            || !path_is(&row["selfLink"], &self.image_path(name))
            || !path_is(
                &row["sourceInstance"],
                &self.instance_path(&target.zone, &target.name),
            )
            || !numeric_id(required(row, "id")?)
        {
            return Err("Google Cloud machine image differs from the configured source".into());
        }
        Ok(())
    }

    fn image_proof(&self, target: &Target, row: &Value, name: &str) -> Res<(String, String)> {
        self.image_scope(target, row, name)?;
        if row["status"] != "READY" {
            return Err("Google Cloud recovery image has not completed".into());
        }
        let prefix = format!("airgap:{name}:{}:", target.identity);
        let (network, disks) = required(row, "description")?
            .strip_prefix(&prefix)
            .and_then(|s| s.split_once(':'))
            .ok_or("Google Cloud image recovery marker is missing")?;
        let saved = row["savedDisks"]
            .as_array()
            .ok_or("Google Cloud image saved disks are missing")?;
        if !hex(network, 64) || self.disk_digest(saved, "sourceDisk")? != disks {
            return Err("Google Cloud image saved disks differ from the source layout".into());
        }
        Ok((network.into(), hash(&[network, disks])))
    }
}

fn empty_list(value: &Value) -> bool {
    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
}
