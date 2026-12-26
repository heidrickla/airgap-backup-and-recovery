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

pub(crate) fn tool(program: &str, timeout: &str) -> Res<Command> {
    let mut cmd = sys::cmd("timeout")?;
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").ok_or("No tool path")?)
        .env("HOME", "/")
        .args(["--kill-after=3s", timeout, program]);
    Ok(cmd)
}

/// What to do when the program that `tool` was to run is not there. `timeout` answers 127 then,
/// but so does another server's shell through ssh, so the program is looked for.
fn absent(c: &Command) -> Option<String> {
    let program = c.get_args().nth(2)?.to_str()?;
    let (_, path) = c.get_envs().find(|(name, _)| *name == "PATH")?;
    let there = std::env::split_paths(path?).any(|dir| dir.join(program).is_file());
    (!there).then(|| crate::tools::lacking(program))?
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
    if status.code() == Some(127)
        && let Some(why) = absent(c)
    {
        return Err(why);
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
        sys::credential(&format!("{family}_{suffix}"))?
            .ok_or("The inventory account is not provisioned".to_string())
    };
    c.env("GOVC_URL", format!("https://{}/sdk", p.address))
        .env("GOVC_USERNAME", read("USERNAME")?)
        .env("GOVC_PASSWORD", read("PASSWORD")?)
        .env("GOVC_PERSIST_SESSION", "false")
        .env("GOVC_INSECURE", "false");
    if let Some(ca) = &p.ca_bundle {
        c.env("GOVC_TLS_CA_CERTS", ca);
    }
    if let Some(folder) = &p.folder {
        // The accepted certificate is the only authority, so no other one passes. The second
        // file accepts it as well where it was made out to another name.
        c.env("GOVC_TLS_CA_CERTS", format!("{folder}/certificate.pem"))
            .env("GOVC_TLS_KNOWN_HOSTS", format!("{folder}/known_hosts"));
    }
    Ok(c)
}

fn ssh(p: &Profile, command: &str) -> Res<String> {
    let alias = p.ssh.as_deref().ok_or("Missing SSH connection")?;
    output(&mut ssh_command(alias, "25s", command)?)
}

pub(crate) fn ssh_command(alias: &str, timeout: &str, command: &str) -> Res<Command> {
    if !super::key(alias) {
        return Err("Invalid configured SSH alias".into());
    }
    // A system connected in the Console has its own key and settings, for all of its nodes. The
    // rest share the file an administrator keeps.
    let id = alias.split('.').next().unwrap_or_default();
    let config = if crate::credentials::id_ok(id) {
        own_config(&super::connected::folder(id), || super::site_alias(alias))?
    } else {
        SITE_CONFIG.into()
    };
    ssh_with(&config, alias, timeout, command)
}

const SITE_CONFIG: &str = "/etc/airgap/inventory_ssh_config";

/// The settings of a system connected in the Console, by which it is reached or not at all. The
/// administrator's file could name another machine, so it counts only where the site file has
/// this very alias.
fn own_config(
    folder: &std::path::Path,
    of_the_site: impl FnOnce() -> bool,
) -> Res<std::path::PathBuf> {
    let own = folder.join("ssh_config");
    // A server keeps the key it is known by in the first, the nodes of Proxmox in the second.
    let known = ["known_hosts", "ssh_known_hosts"];
    if own.is_file()
        && folder.join("key").is_file()
        && known.iter().any(|name| folder.join(name).is_file())
    {
        Ok(own)
    } else if !folder.exists() && of_the_site() {
        Ok(SITE_CONFIG.into())
    } else {
        Err("The files Airgap needs to reach this system are missing on this backup server. Remove the system and add it again.".into())
    }
}

pub(crate) fn ssh_with(
    config: &std::path::Path,
    alias: &str,
    timeout: &str,
    command: &str,
) -> Res<Command> {
    let mut ssh = tool("ssh", timeout)?;
    ssh.arg("-F").arg(config).args([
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
    if p.folder.is_some() {
        return super::connected::scan(p);
    }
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
        Platform::Server if p.native.is_some() => return super::native::server::scan(p),
        Platform::Server => {
            let (name, os, state) = if let Some(label) = &p.report {
                (label.clone(), None, None)
            } else {
                let response = ssh(p, "uname -n && uname -sr")?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_govc_is_named_and_another_failure_is_not_taken_for_it() {
        let base = crate::testdir::TempDir::new("collect-govc");
        let path = format!("{}:/usr/bin:/bin", base.display());
        let run = |program: &str| output(tool(program, "5s").unwrap().env("PATH", &path));
        let why = run("govc").unwrap_err();
        assert!(why.contains(crate::tools::GOVC_PLACE), "{why}");
        // A remote shell's answer through ssh looks the same to `timeout`.
        crate::testdir::stub(&base.join("govc"), "#!/bin/sh\nexit 127\n");
        let why = run("govc").unwrap_err();
        assert!(why.starts_with("Discovery failed"), "{why}");
    }

    #[test]
    fn a_connected_system_is_reached_by_its_own_files_or_not_at_all() {
        let base = crate::testdir::TempDir::new("own-config");
        let folder = base.join("sys-1a2b3c4d");
        let of = |site: bool| own_config(&folder, || site);
        assert!(of(false).unwrap_err().contains("add it again"));
        // An alias of the site file can look like an id.
        assert_eq!(of(true).unwrap(), std::path::Path::new(SITE_CONFIG));
        std::fs::create_dir(&folder).unwrap();
        for known in ["known_hosts", "ssh_known_hosts"] {
            let files = ["ssh_config", "key", known];
            for file in files {
                std::fs::write(folder.join(file), "x").unwrap();
            }
            assert_eq!(of(false).unwrap(), folder.join("ssh_config"));
            for gone in files {
                std::fs::remove_file(folder.join(gone)).unwrap();
                assert!(of(false).is_err() && of(true).is_err(), "{gone}");
                std::fs::write(folder.join(gone), "x").unwrap();
            }
            std::fs::remove_file(folder.join(known)).unwrap();
        }
    }
}
