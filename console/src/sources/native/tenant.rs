//! Bind each tenant guest to two independent records. No name-based matching,
//! browsing an entire vCenter, or persisting control-plane authorization data.
#[cfg(test)]
mod tests;

use super::{Object, Profile, Res, Target, collect, key, vmware, wire};
use crate::sys;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, fs, os::unix::fs::MetadataExt, process::Stdio};

const LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::sources) struct Config {
    pub(super) vcenter: String,
    access: String,
    #[serde(default)]
    trust: Option<String>,
    control: Control,
    workloads: Vec<Binding>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "provider", rename_all = "kebab-case", deny_unknown_fields)]
enum Control {
    CloudDirector {
        host: String,
        version: String,
        org: String,
        vdc: String,
        vim_server: String,
    },
    MorpheusEnterprise {
        host: String,
        account: u64,
        zone: u64,
    },
    VcfAutomation {
        supervisor: String,
        context: String,
        org: String,
        project: String,
        namespace: String,
        namespace_uid: String,
        org_label: String,
        project_label: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::sources) struct Binding {
    resource: String,
    pub(super) moref: String,
    bios_uuid: String,
    instance_uuid: String,
    #[serde(default)]
    vm_name: Option<String>,
}

fn uuid(s: &str) -> bool {
    vmware::valid_uuid(s)
        && s == s.to_ascii_lowercase()
        && s.bytes().any(|b| !matches!(b, b'0' | b'-'))
}
fn moref(s: &str) -> bool {
    s.strip_prefix("vm-").is_some_and(|n| {
        !n.starts_with('0')
            && n.parse::<u64>().is_ok_and(|id| id > 0)
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}
fn k8s_name(s: &str) -> bool {
    key(s)
        && s.len() <= 63
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn label_key(s: &str) -> bool {
    let mut parts = s.split('/');
    parts.next().is_some_and(key) && parts.next().is_none_or(key) && parts.next().is_none()
}

impl Control {
    fn valid(&self) -> bool {
        match self {
            Self::CloudDirector {
                host,
                version,
                org,
                vdc,
                vim_server,
            } => {
                super::super::endpoint(host)
                    && version.split_once('.').is_some_and(|(m, n)| {
                        [m, n].iter().all(|s| {
                            !s.is_empty() && s.len() <= 2 && s.bytes().all(|b| b.is_ascii_digit())
                        })
                    })
                    && [org, vdc, vim_server].iter().all(|s| uuid(s))
            }
            Self::MorpheusEnterprise {
                host,
                account,
                zone,
            } => super::super::endpoint(host) && *account > 0 && *zone > 0,
            Self::VcfAutomation {
                supervisor,
                context,
                org,
                project,
                namespace,
                namespace_uid,
                org_label,
                project_label,
            } => {
                super::super::endpoint(supervisor)
                    && key(context)
                    && key(org)
                    && key(project)
                    && k8s_name(namespace)
                    && uuid(namespace_uid)
                    && org_label != project_label
                    && label_key(org_label)
                    && label_key(project_label)
            }
        }
    }
}

impl Config {
    pub(in crate::sources) fn scope(&self) -> String {
        let prefix = match &self.control {
            Control::CloudDirector {
                host,
                org,
                vdc,
                vim_server,
                ..
            } => format!("vcloud-director/{host}/{org}/{vdc}/{vim_server}"),
            Control::MorpheusEnterprise {
                host,
                account,
                zone,
            } => format!("morpheus-enterprise/{host}/{account}/{zone}"),
            Control::VcfAutomation {
                supervisor,
                org,
                project,
                namespace,
                namespace_uid,
                ..
            } => format!("vcf-automation/{supervisor}/{org}/{project}/{namespace}/{namespace_uid}"),
        };
        format!("{prefix}/{}", self.vcenter)
    }
    pub(super) fn check(&self) -> Res<()> {
        if !uuid(&self.vcenter)
            || !key(&self.access)
            || !self.control.valid()
            || self
                .trust
                .as_ref()
                .is_some_and(|id| !key(id) || matches!(self.control, Control::VcfAutomation { .. }))
            || self.scope().len() > 512
            || !(1..=1024).contains(&self.workloads.len())
        {
            return Err("Invalid tenant configuration, scope or capacity".into());
        }
        let mut resources = BTreeSet::new();
        let mut refs = BTreeSet::new();
        let mut bios = BTreeSet::new();
        let mut instances = BTreeSet::new();
        for b in &self.workloads {
            if !uuid(&b.resource)
                || !moref(&b.moref)
                || !uuid(&b.bios_uuid)
                || !uuid(&b.instance_uuid)
                || !resources.insert(&b.resource)
                || !refs.insert(&b.moref)
                || !bios.insert(&b.bios_uuid)
                || !instances.insert(&b.instance_uuid)
                || (match &self.control {
                    Control::VcfAutomation { .. } => {
                        b.vm_name.as_deref().is_none_or(|s| !k8s_name(s))
                    }
                    _ => b.vm_name.is_some(),
                })
            {
                return Err("Invalid or duplicate binding in tenant VM list".into());
            }
        }
        Ok(())
    }

    pub(super) fn member(&self, id: &str, bios: &str) -> Res<&Binding> {
        self.workloads
            .iter()
            .find(|b| b.object_id() == id && b.bios_uuid == bios)
            .ok_or_else(|| "The immutable tenant resource or vSphere VM identity changed".into())
    }

    fn connection_file(&self, extension: &str) -> Res<String> {
        let stem = if extension == "pem" {
            self.trust.as_deref().ok_or("Missing tenant trust anchor")?
        } else {
            &self.access
        };
        let path = format!("/etc/airgap/tenant-access/{stem}.{extension}");
        for dir in ["/etc/airgap", "/etc/airgap/tenant-access"] {
            let d = fs::symlink_metadata(dir).map_err(|_| "Missing tenant access directory")?;
            if !d.is_dir() || d.uid() != 0 || d.mode() & 0o022 != 0 {
                return Err("Tenant access must be provisioned by root".into());
            }
        }
        let md = fs::symlink_metadata(&path).map_err(|_| "Missing tenant connection material")?;
        if !md.is_file()
            || md.uid() != 0
            || md.mode() & 0o077 != 0
            || md.nlink() != 1
            || md.len() == 0
            || md.len() > LIMIT
        {
            return Err("Use private root-owned files for tenant connections".into());
        }
        Ok(path)
    }

    fn get(&self, url: &str, accept: &str) -> Res<Vec<u8>> {
        // The operator supplies a short-lived Authorization header through the
        // approved provider integration. curl reads it directly from the file.
        let header = self.connection_file("header")?;
        let mut cmd = sys::isolated_cmd("/usr/bin/curl");
        cmd.args([
            "-q",
            "--fail",
            "--silent",
            "--proto",
            "=https",
            "--max-time",
            "25",
            "--connect-timeout",
            "8",
            "--header",
            &format!("@{header}"),
            "--header",
            accept,
            "--max-filesize",
            &LIMIT.to_string(),
        ]);
        if self.trust.is_some() {
            cmd.args(["--cacert", &self.connection_file("pem")?]);
        }
        let mut bytes = wire::text(
            cmd.args(["--write-out", "%{http_code}", "--", url])
                .stdin(Stdio::null())
                .stderr(Stdio::null()),
            LIMIT + 3,
        )?;
        if !bytes.ends_with(b"200") {
            return Err("Tenant API did not confirm the selected resource".into());
        }
        bytes.truncate(bytes.len() - 3);
        Ok(bytes)
    }

    fn kube(&self, context: &str, supervisor: &str, args: &[&str]) -> Res<Value> {
        let config = self.connection_file("kubeconfig")?;
        let mut cmd = sys::isolated_cmd("/usr/bin/timeout");
        let bytes = wire::text(
            cmd.args([
                "--kill-after=3s",
                "28s",
                "kubectl",
                "--kubeconfig",
                &config,
                "--context",
                context,
                "--server",
                &format!("https://{supervisor}"),
                "--insecure-skip-tls-verify=false",
                "--request-timeout=20s",
                "--cache-dir=/dev/null",
                "get",
                "-o",
                "json",
            ])
            .args(args)
            .env("PATH", "/usr/local/bin:/usr/bin")
            .env("HOME", "/")
            .stdin(Stdio::null())
            .stderr(Stdio::null()),
            LIMIT,
        )?;
        serde_json::from_slice(&bytes).map_err(|_| "Invalid supervisor response".into())
    }

    fn prove(&self, b: &Binding) -> Res<()> {
        let confirmed = match &self.control {
            Control::CloudDirector { host, version, .. } => {
                let url = format!(
                    "https://{host}/api/query?type=adminVM&format=idrecords&page=1&pageSize=2&filter=id%3D%3Durn%3Avcloud%3Avm%3A{}",
                    b.resource
                );
                let data = self.get(
                    &url,
                    &format!("Accept: application/*+xml;version={version}"),
                )?;
                self.director(
                    b,
                    std::str::from_utf8(&data).map_err(|_| "Invalid Cloud Director record")?,
                )
            }
            Control::MorpheusEnterprise { host, .. } => {
                let data = self.get(
                    &format!("https://{host}/api/servers/{}", b.resource),
                    "Accept: application/json",
                )?;
                self.morpheus(
                    b,
                    &serde_json::from_slice(&data).map_err(|_| "Invalid Morpheus record")?,
                )
            }
            Control::VcfAutomation {
                supervisor,
                context,
                namespace,
                ..
            } => {
                let ns = self.kube(context, supervisor, &["namespace", namespace])?;
                let vm = self.kube(
                    context,
                    supervisor,
                    &[
                        "virtualmachines.vmoperator.vmware.com",
                        b.vm_name.as_deref().ok_or("Missing VM name")?,
                        "--namespace",
                        namespace,
                    ],
                )?;
                self.automation(b, &ns, &vm)
            }
        };
        if !confirmed {
            return Err("Ownership or resource binding changed at the tenant provider".into());
        }
        Ok(())
    }

    fn director(&self, b: &Binding, xml: &str) -> bool {
        let Control::CloudDirector {
            org,
            vdc,
            vim_server,
            ..
        } = &self.control
        else {
            return false;
        };
        const NS: &str = "http://www.vmware.com/vcloud/v1.5";
        let Ok(doc) = roxmltree::Document::parse(xml) else {
            return false;
        };
        let root = doc.root_element();
        if !root.has_tag_name((NS, "QueryResultRecords")) || root.attribute("total") != Some("1") {
            return false;
        }
        let mut rows = root
            .children()
            .filter(|n| n.has_tag_name((NS, "AdminVMRecord")));
        let Some(row) = rows.next() else {
            return false;
        };
        let urn = |name: &str, kind: &str, expected: &str| {
            row.attribute(name)
                .is_some_and(|s| s == format!("urn:vcloud:{kind}:{expected}"))
        };
        rows.next().is_none()
            && urn("id", "vm", &b.resource)
            && urn("org", "org", org)
            && urn("vdc", "vdc", vdc)
            && urn("vc", "vimserver", vim_server)
            && row.attribute("moref") == Some(b.moref.as_str())
            && row.attribute("isDeleted") == Some("false")
            && row.attribute("isVAppTemplate") == Some("false")
    }

    fn morpheus(&self, b: &Binding, doc: &Value) -> bool {
        let Control::MorpheusEnterprise { account, zone, .. } = self.control else {
            return false;
        };
        let server = &doc["server"];
        server["uuid"] == b.resource
            && server["externalId"] == b.moref
            && server["account"]["id"] == account
            && server["accountId"] == account
            && server["zone"]["id"] == zone
    }

    fn automation(&self, b: &Binding, ns: &Value, vm: &Value) -> bool {
        let Control::VcfAutomation {
            namespace,
            namespace_uid,
            org,
            org_label,
            project,
            project_label,
            ..
        } = &self.control
        else {
            return false;
        };
        let m = &ns["metadata"];
        let v = &vm["metadata"];
        ns["kind"] == "Namespace"
            && m["name"] == *namespace
            && m["uid"] == *namespace_uid
            && ns["status"]["phase"] == "Active"
            && m["deletionTimestamp"].is_null()
            && m["labels"][org_label] == *org
            && m["labels"][project_label] == *project
            && vm["kind"] == "VirtualMachine"
            && vm["apiVersion"]
                .as_str()
                .is_some_and(|s| s.starts_with("vmoperator.vmware.com/"))
            && v["namespace"] == *namespace
            && v["uid"] == b.resource
            && v["deletionTimestamp"].is_null()
            && v["name"].as_str() == b.vm_name.as_deref()
            && vm["spec"]["instanceUUID"] == b.instance_uuid
    }
}

impl Binding {
    // Provider UID and VMware instance id both survive guest renames.
    fn object_id(&self) -> String {
        format!("{}:{}", self.resource, self.instance_uuid)
    }
    fn object(&self, props: &Value) -> Res<Object> {
        if props["config.template"] != false
            || props["config.uuid"]
                .as_str()
                .is_none_or(|s| !s.eq_ignore_ascii_case(&self.bios_uuid))
            || props["config.instanceUuid"]
                .as_str()
                .is_none_or(|s| !s.eq_ignore_ascii_case(&self.instance_uuid))
        {
            return Err("Tenant guest identity no longer matches vCenter".into());
        }
        let state = if props["runtime.connectionState"] == "connected" {
            props["runtime.powerState"]
                .as_str()
                .filter(|s| matches!(*s, "poweredOff" | "poweredOn"))
                .unwrap_or("unavailable")
        } else {
            "unavailable"
        };
        Ok(Object {
            id: self.object_id(),
            name: props["name"]
                .as_str()
                .filter(|n| super::super::bounded(n, 512))
                .ok_or("Missing guest name")?
                .into(),
            identity: Some(self.bios_uuid.clone()),
            kind: "vm".into(),
            state: Some(state.into()),
            ..Object::default()
        })
    }

    fn read(&self, p: &Profile, cfg: &Config) -> Res<Object> {
        cfg.prove(self)?;
        let reference = format!("VirtualMachine:{}", self.moref);
        let data = collect::govc(
            p,
            &[
                "object.collect",
                "-json",
                &reference,
                "name",
                "config.uuid",
                "config.instanceUuid",
                "config.template",
                "runtime.powerState",
                "runtime.connectionState",
            ],
        )?;
        self.object(&vmware::parse_properties(
            &serde_json::from_str(&data).map_err(|_| "Invalid vCenter record")?,
        )?)
    }
}

pub(super) fn enrolled(target: &Target) -> Res<&Config> {
    let cfg = target
        .profile
        .native
        .as_ref()
        .and_then(|n| n.tenant.as_ref())
        .ok_or("Missing tenant binding")?;
    cfg.check()?;
    if target.instance.as_deref() != Some(cfg.scope().as_str()) {
        return Err("Tenant or vCenter changed since capture".into());
    }
    cfg.member(&target.object, &target.identity)?;
    Ok(cfg)
}

pub(super) fn confirm(target: &Target) -> Res<()> {
    let cfg = enrolled(target)?;
    verify_endpoint(&target.profile, cfg)?;
    let b = cfg.member(&target.object, &target.identity)?;
    let object = b.read(&target.profile, cfg)?;
    if object.name != target.name || object.state.as_deref() == Some("unavailable") {
        return Err("Refresh the tenant VM before backing it up".into());
    }
    Ok(())
}

fn verify_endpoint(p: &Profile, cfg: &Config) -> Res<()> {
    let data = collect::govc(p, &["about", "-json"])?;
    let response: Value = serde_json::from_str(&data).map_err(|_| "Invalid vCenter response")?;
    let info = &response["about"];
    if info["apiType"] != "VirtualCenter"
        || info["instanceUuid"]
            .as_str()
            .is_none_or(|v| !v.eq_ignore_ascii_case(&cfg.vcenter))
    {
        return Err("Wrong vCenter for tenant connection".into());
    }
    Ok(())
}

pub(in crate::sources) fn scan(profile: &Profile) -> Res<collect::Scan> {
    let cfg = profile
        .native
        .as_ref()
        .and_then(|n| n.tenant.as_ref())
        .ok_or("Missing tenant binding")?;
    cfg.check()?;
    verify_endpoint(profile, cfg)?;
    let mut objects = Vec::new();
    for b in &cfg.workloads {
        let object = b.read(profile, cfg).unwrap_or_else(|_| Object {
            id: b.object_id(),
            name: b.resource.clone(),
            identity: Some(b.bios_uuid.clone()),
            kind: "vm".into(),
            state: Some("unavailable".into()),
            ..Object::default()
        });
        objects.push(object);
    }
    if objects
        .iter()
        .all(|o| o.state.as_deref() == Some("unavailable"))
    {
        return Err("No enrolled tenant guest could be verified. Check the site binding and provider access.".into());
    }
    collect::Scan {
        objects,
        instance: Some(cfg.scope()),
        rule_inventory: None,
    }
    .validated()
}
