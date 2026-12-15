use super::Res;
use crate::{cloud::Connection, destinations, sources, validate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Site {
    #[serde(skip_serializing_if = "Option::is_none")]
    vcenter_fqdn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backups_vm_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    forge_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    forge_owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vms: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirm_fix_vms: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine: Option<Engine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    console: Option<SiteConsole>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Engine {
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guest_logins: Option<BTreeMap<String, GuestLogin>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GuestLogin {
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_env: Option<String>,
    password_env: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct SiteConsole {
    #[serde(skip_serializing_if = "Option::is_none")]
    alert_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reports: Option<crate::reports::ReportSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ha_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callbacks: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ca_bundle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_vms: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inventory_connections: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cloud_connections: Option<BTreeMap<String, Connection>>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Console {
    #[serde(skip_serializing_if = "Option::is_none")]
    out_of_scope_groups: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup_progress_hosts: Option<BTreeMap<String, String>>,
}

fn text(value: &str, len: usize) -> bool {
    !value.trim().is_empty() && value.len() <= len && !value.chars().any(char::is_control)
}

fn env(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn url(value: &str) -> bool {
    value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .and_then(|url| url.split('/').next())
        .is_some_and(|host| {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".:-[]_".contains(&b))
        })
        && text(value, 1024)
        && !value
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b"?#\\@".contains(&b))
}

fn names(values: &Option<Vec<String>>) -> bool {
    values.iter().flatten().all(|v| text(v, 512))
}

impl Site {
    pub(super) fn validate(&self) -> Res<()> {
        if [
            &self.vcenter_fqdn,
            &self.backups_vm_address,
            &self.forge_owner,
        ]
        .into_iter()
        .flatten()
        .any(|v| !text(v, 255) || v.contains(['@', '/', '\\']))
            || self.forge_url.as_deref().is_some_and(|v| !url(v))
            || !names(&self.vms)
            || !names(&self.confirm_fix_vms)
        {
            return Err("Invalid site address or VM settings.".into());
        }
        if let Some(engine) = &self.engine {
            if engine
                .proxy_template
                .as_deref()
                .is_some_and(|t| !text(t, 512))
            {
                return Err("Invalid VMware proxy template name.".into());
            }
            for (vm, login) in engine.guest_logins.iter().flatten() {
                let identity_ok = match (&login.user, &login.user_env) {
                    (Some(user), None) => text(user, 128),
                    (None, Some(name)) => env(name),
                    _ => false,
                };
                if !validate::name_ok(vm, 64) || !identity_ok || !env(&login.password_env) {
                    return Err("Invalid guest login reference in site configuration.".into());
                }
            }
        }
        if let Some(console) = &self.console {
            console.validate()?;
        }
        Ok(())
    }
}

impl SiteConsole {
    fn validate(&self) -> Res<()> {
        if self.url.as_deref().is_some_and(|v| !url(v))
            || self.alert_to.as_deref().is_some_and(|v| !text(v, 320))
            || self.ha_host.as_deref().is_some_and(|v| {
                !v.split_once('@').is_some_and(|(user, host)| {
                    validate::name_ok(user, 64)
                        && text(host, 255)
                        && host
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".:-[]_".contains(&b))
                })
            })
            || self
                .ca_bundle
                .as_deref()
                .is_some_and(|path| !text(path, 512) || !path.starts_with('/'))
            || self.callbacks.iter().flatten().any(|(host, callback)| {
                !text(host, 255) || !url(callback) || !callback.starts_with("https://")
            })
            || !names(&self.image_vms)
        {
            return Err("Invalid console site settings.".into());
        }
        if let Some(connections) = &self.inventory_connections {
            sources::portable::validate_connections(connections)?;
        }
        if self
            .cloud_connections
            .iter()
            .flatten()
            .any(|(id, connection)| {
                !destinations::connection_id(id) || !destinations::valid_connection(connection)
            })
        {
            return Err("Invalid named cloud connection.".into());
        }
        Ok(())
    }
}

impl Console {
    pub(super) fn validate(&self) -> Res<()> {
        if !names(&self.out_of_scope_groups)
            || self
                .backup_progress_hosts
                .iter()
                .flatten()
                .any(|(id, label)| {
                    id.is_empty()
                        || id.len() > 56
                        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        || !text(label, 128)
                })
        {
            return Err("Invalid console settings.".into());
        }
        Ok(())
    }
}
