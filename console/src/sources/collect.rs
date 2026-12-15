//! Every command, host, credential family and trust path comes from the operator's
//! connection. Nothing passed by the page becomes a network destination.
use super::{Object, Platform, Profile, Res, platforms, vmware};
use crate::sys;
use std::io::Read;
use std::process::{Command, Stdio};

pub(super) struct Scan {
    pub instance: Option<String>,
    pub objects: Vec<Object>,
    pub rule_inventory: Option<super::membership::Inventory>,
}

impl Scan {
    pub(super) fn validated(mut self) -> Res<Self> {
        if self
            .instance
            .as_ref()
            .is_some_and(|s| !super::bounded(s, 512))
        {
            return Err("Invalid source identity".into());
        }
        super::validate_objects(&mut self.objects)?;
        Ok(self)
    }
}

const LIMIT: u64 = 32 * 1024 * 1024;

fn tool(program: &str, timeout: &str) -> Res<Command> {
    let mut cmd = sys::cmd("timeout")?;
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").ok_or("No tool path")?)
        .env("HOME", "/")
        .args(["--kill-after=3s", timeout, program]);
    Ok(cmd)
}

fn output(c: &mut Command) -> Res<String> {
    let mut child = c
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Cannot start the inventory collector")?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .ok_or("No collector output")?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes);
    let status = child
        .wait()
        .map_err(|_| "Cannot wait for the inventory collector")?;
    if read.is_err() || bytes.len() as u64 > LIMIT {
        return Err("Incomplete or oversized inventory response".into());
    }
    if status.code() == Some(124) {
        return Err("Inventory request timed out".into());
    }
    if !status.success() {
        return Err(
            "Discovery failed. Check the connection, trust settings and account permissions."
                .into(),
        );
    }
    String::from_utf8(bytes).map_err(|_| "Invalid inventory encoding".into())
}

pub(super) fn govc(p: &Profile, args: &[&str]) -> Res<String> {
    output(govc_command(p, "25s")?.args(args))
}

pub(super) fn govc_command(p: &Profile, timeout: &str) -> Res<Command> {
    let mut c = tool("govc", timeout)?;
    let family = if p.primary {
        if std::env::var("VCENTER_FQDN")
            .is_ok_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case(&p.address))
        {
            return Err("The active vCenter differs from the site file".into());
        }
        "VCENTER"
    } else {
        p.credential.as_deref().ok_or("Missing VMware connection")?
    };
    let read = |suffix: &str| {
        std::env::var(format!("{family}_{suffix}"))
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or("The inventory account is not provisioned")
    };
    c.env("GOVC_URL", format!("https://{}/sdk", p.address))
        .env("GOVC_USERNAME", read("USERNAME")?)
        .env("GOVC_PASSWORD", read("PASSWORD")?)
        .env("GOVC_PERSIST_SESSION", "false")
        .env("GOVC_INSECURE", "false");
    if let Some(ca) = &p.ca_bundle {
        c.env("GOVC_TLS_CA_CERTS", ca);
    }
    Ok(c)
}

fn ssh(p: &Profile, command: &str) -> Res<String> {
    let alias = p.ssh.as_deref().ok_or("Missing SSH connection")?;
    output(&mut ssh_command(alias, "25s", command)?)
}

pub(super) fn ssh_command(alias: &str, timeout: &str, command: &str) -> Res<Command> {
    if !super::key(alias) {
        return Err("Invalid configured SSH alias".into());
    }
    let mut ssh = tool("ssh", timeout)?;
    ssh.args([
        "-F",
        "/etc/airgap/inventory_ssh_config",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-T",
        alias,
        command,
    ]);
    Ok(ssh)
}

pub(super) fn enroll(p: &Profile) -> Res<Scan> {
    if let Some(export) = p.native.as_ref().and_then(|n| n.export.as_ref()) {
        p.check()?;
        export.enroll()
    } else {
        scan(p)
    }
}

pub(super) fn scan(p: &Profile) -> Res<Scan> {
    p.check()?;
    let objects = match p.platform {
        Platform::Tenant => return super::native::tenant::scan(p),
        Platform::Cloud => {
            return p
                .native
                .as_ref()
                .and_then(|n| n.cloud.as_ref())
                .ok_or("Missing cloud connection")?
                .scan();
        }
        Platform::Export => {
            return p
                .native
                .as_ref()
                .and_then(|n| n.export.as_ref())
                .ok_or("Missing export connection")?
                .scan();
        }
        Platform::Vcenter | Platform::Esxi => {
            return vmware::discover(p.platform, |args| govc(p, args));
        }
        Platform::Storage => {
            return p
                .storage
                .as_ref()
                .ok_or("Storage binding is missing")?
                .scan();
        }
        Platform::Server => {
            let (name, os, state) = if let Some(label) = &p.report {
                (label.clone(), None, None)
            } else {
                let response = ssh(p, "hostname && uname -sr")?;
                let mut lines = response.lines();
                let name = lines.next().ok_or("Missing hostname")?.into();
                let os = Some(lines.next().ok_or("Missing operating system")?.into());
                if lines.next().is_some() {
                    return Err("Unexpected server response".into());
                }
                (name, os, Some("connected".into()))
            };
            vec![Object {
                id: "server".into(),
                kind: "server".into(),
                name,
                os,
                state,
                address: Some(p.address.clone()),
                ..Object::default()
            }]
        }
        Platform::Docker if p.native.is_some() => {
            return platforms::docker_with_identity(|cmd| ssh(p, cmd));
        }
        Platform::Proxmox if p.native.is_some() => {
            return platforms::proxmox_with_identity(|cmd| ssh(p, cmd));
        }
        Platform::Hyperv if p.native.is_some() => {
            return platforms::hyperv_with_identity(|cmd| ssh(p, cmd));
        }
        other => return platforms::collect(other, |cmd| ssh(p, cmd)),
    };
    Ok(Scan {
        instance: None,
        objects,
        rule_inventory: None,
    })
}
