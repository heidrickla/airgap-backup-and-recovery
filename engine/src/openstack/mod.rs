//! Project-scoped Cinder requests. Never follow a response link or send a token
//! to an endpoint that differs from the registered Keystone service catalog.
mod http;
mod rhoso;
#[cfg(test)]
mod tests;
mod virtuozzo;

use crate::{
    openstack_volume::{self, Driver, Source, uuid},
    paths::STATE_DIR,
    site,
    util::{self, Res},
};
use serde_json::{Value, json};
use std::{
    fs,
    time::{Duration, Instant},
};

trait Api {
    fn cinder(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value>;
}

pub(crate) fn run(op: &str, registration: &str, point: Option<&str>) -> Res<()> {
    let source = openstack_volume::registrations(site::get(openstack_volume::SITE_KEY)?)?
        .remove(registration)
        .ok_or("Unknown OpenStack volume registration.")?;
    let slot = source.slot(registration);
    let local_point = point.filter(|point| {
        crate::store::snapshot::split_name(point).is_some_and(|(_, owner)| owner == slot)
    });
    match (op, point, source.driver) {
        ("backup", None, _) => {}
        ("restore" | "status", Some(point), Driver::Virtuozzo) if uuid(point) => {}
        ("restore" | "status", Some(_), Driver::RhosoRbd | Driver::VirtuozzoNative)
            if local_point.is_some() => {}
        _ => {
            return Err(
                "Use backup without a point, or restore/status with an exact recovery point."
                    .into(),
            );
        }
    }
    let _guard = if op == "status" {
        None
    } else {
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(format!("{STATE_DIR}/{slot}.lock"))
            .map_err(|_| "Cannot reserve this OpenStack volume.")?;
        let lock = crate::operation_lock::OperationLock::of(lock);
        lock.try_lock()
            .map_err(|_| "A backup or restore for this registration is already running.")?;
        Some(lock)
    };
    let client = http::Client::authenticate(&source)?;
    let wait = Wait {
        deadline: Instant::now() + Duration::from_secs(3 * 3600),
        interval: Duration::from_secs(3),
    };
    let label = format!(
        "Airgap {} {}-{}",
        registration,
        util::stamp(util::unix_now()),
        crate::store::crypto::to_hex(&crate::store::crypto::random::<4>())
    );
    if op != "status" {
        eprintln!("OpenStack {op} planned as {label}.");
    }
    let result = match source.driver {
        Driver::Virtuozzo => match (op, point) {
            ("backup", None) => managed_backup(&client, &source, &label, &wait)?,
            ("restore", Some(point)) => managed_restore(&client, &source, point, &label, &wait)?,
            ("status", Some(point)) => managed_point(&client, &source, point)?,
            _ => unreachable!(),
        },
        Driver::RhosoRbd => rhoso::run(
            &client,
            registration,
            &source,
            op,
            local_point,
            &label,
            &wait,
        )?,
        Driver::VirtuozzoNative => virtuozzo::run(
            &client,
            registration,
            &source,
            op,
            local_point,
            &label,
            &wait,
        )?,
    };
    println!(
        "{}",
        serde_json::to_string(&result).map_err(|_| "Cannot format OpenStack result.")?
    );
    Ok(())
}

struct Wait {
    deadline: Instant,
    interval: Duration,
}

impl Wait {
    fn until(
        &self,
        id: &str,
        get: impl Fn() -> Res<Value>,
        expect: impl Fn(&Value) -> Res<bool>,
    ) -> Res<Value> {
        loop {
            let result = get()?;
            if expect(&result)? {
                return Ok(result);
            }
            if Instant::now() >= self.deadline {
                return Err(format!(
                    "Provider resource {id} has not finished. Inspect its current state before retrying."
                ));
            }
            std::thread::sleep(self.interval);
        }
    }
}

fn field_uuid(v: &Value, key: &str) -> Res<String> {
    v[key]
        .as_str()
        .filter(|s| uuid(s))
        .map(str::to_owned)
        .ok_or_else(|| format!("Provider response did not confirm a valid {key}."))
}

fn owner(row: &Value, project: &str) -> Res<()> {
    for field in [
        "os-vol-tenant-attr:tenant_id",
        "os-backup-project-attr:project_id",
        "os-extended-snapshot-attributes:project_id",
        "project_id",
    ] {
        if let Some(value) = row.get(field)
            && value != project
        {
            return Err("Provider resource belongs to another project.".into());
        }
    }
    Ok(())
}

fn volume(api: &impl Api, source: &Source, id: &str) -> Res<Value> {
    let value = api.cinder("GET", &format!("volumes/{id}"), None)?;
    let row = &value["volume"];
    owner(row, &source.project)?;
    if row["id"] != id || row["size"].as_u64().is_none_or(|size| size == 0) {
        return Err("Provider volume identity or size could not be confirmed.".into());
    }
    Ok(row.clone())
}

fn managed_point(api: &impl Api, source: &Source, id: &str) -> Res<Value> {
    let response = api.cinder("GET", &format!("backups/{id}"), None)?;
    let backup = &response["backup"];
    owner(backup, &source.project)?;
    if backup["id"] != id || backup["volume_id"] != source.volume {
        return Err("Backup belongs to another registered volume.".into());
    }
    Ok(
        json!({"backup":id,"source_volume":source.volume,"status":backup["status"],
        "incremental":backup["is_incremental"],"size_gib":backup["size"]}),
    )
}

fn managed_backup(api: &impl Api, source: &Source, label: &str, wait: &Wait) -> Res<Value> {
    let original = volume(api, source, &source.volume)?;
    let attached = match original["status"].as_str() {
        Some("available") => false,
        Some("in-use") => true,
        _ => return Err("Source volume is not available for backup.".into()),
    };
    let incremental = if source.incremental {
        let path = format!("backups/detail?volume_id={}&limit=100", source.volume);
        let listing = api.cinder("GET", &path, None)?;
        listing["backups"]
            .as_array()
            .ok_or("Cannot establish the available provider backups.")?
            .iter()
            .any(|backup| {
                backup["volume_id"] == source.volume
                    && backup["status"] == "available"
                    && owner(backup, &source.project).is_ok()
            })
    } else {
        false
    };
    let response = api.cinder(
        "POST",
        "backups",
        Some(&json!({"backup": {
            "name":label,"volume_id":source.volume,"force":attached,"incremental":incremental
        }})),
    )?;
    let id = field_uuid(&response["backup"], "id")?;
    eprintln!("Provider accepted backup {id}.");
    let mut point = wait.until(
        &id,
        || managed_point(api, source, &id),
        |point| match point["status"].as_str() {
            Some("available") => Ok(true),
            Some("creating" | "restoring") => Ok(false),
            _ => Err(format!("Provider backup {id} is unavailable.")),
        },
    )?;
    if point["incremental"]
        .as_bool()
        .is_some_and(|actual| actual != incremental)
    {
        return Err(format!(
            "Provider backup {id} did not confirm the requested mode."
        ));
    }
    point["incremental_requested"] = json!(incremental);
    point["verification"] = json!("Cinder reports an available backup");
    Ok(point)
}

fn wait_volume(
    api: &impl Api,
    source: &Source,
    id: &str,
    label: &str,
    min_size: u64,
    wait: &Wait,
) -> Res<Value> {
    if id == source.volume {
        return Err("Provider did not allocate a new recovery volume.".into());
    }
    let restored = wait.until(
        id,
        || volume(api, source, id),
        |row| match row["status"].as_str() {
            Some("available") => Ok(true),
            Some("creating" | "downloading" | "restoring-backup") => Ok(false),
            _ => Err(format!("New provider volume {id} is not available.")),
        },
    )?;
    if restored["name"] != label
        || restored["size"].as_u64().is_none_or(|size| size < min_size)
        || restored["attachments"]
            .as_array()
            .is_none_or(|attachments| !attachments.is_empty())
    {
        return Err(format!(
            "Restored volume {id} has an unexpected name, size or attachment."
        ));
    }
    Ok(restored)
}

fn managed_restore(
    api: &impl Api,
    source: &Source,
    id: &str,
    label: &str,
    wait: &Wait,
) -> Res<Value> {
    let point = managed_point(api, source, id)?;
    if point["status"] != "available" {
        return Err("The provider backup must be available before restoration.".into());
    }
    let min_size = point["size_gib"]
        .as_u64()
        .filter(|size| *size > 0)
        .ok_or("Provider cannot report the backup size.")?;
    let response = api.cinder(
        "POST",
        &format!("backups/{id}/restore"),
        Some(&json!({"restore":{"name":label,"volume_type":source.restore_type}})),
    )?;
    if response["restore"]["backup_id"] != id {
        return Err("Provider did not confirm the selected backup in the restore request.".into());
    }
    let new_id = field_uuid(&response["restore"], "volume_id")?;
    if new_id == source.volume {
        return Err(
            "Provider returned the original volume instead of a new recovery volume.".into(),
        );
    }
    eprintln!("Provider accepted restore to new volume {new_id}.");
    wait_volume(api, source, &new_id, label, min_size, wait)?;
    let final_point = managed_point(api, source, id)?;
    if final_point["status"] != "available" {
        return Err("Backup provider has not confirmed successful completion.".into());
    }
    Ok(
        json!({"backup":id,"restored_volume":new_id,"verification":"Cinder reports an available detached volume"}),
    )
}
