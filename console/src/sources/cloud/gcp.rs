mod compute;
mod spanner;
mod sql;
#[cfg(test)]
mod tests;

use super::*;
use std::collections::BTreeSet;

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
#[serde(untagged)]
enum Target {
    Vm(Vm),
    Spanner(spanner::Spanner),
    Sql(sql::Sql),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Vm {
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

pub(super) fn numeric_id(value: &str) -> bool {
    value
        .parse::<u64>()
        .is_ok_and(|n| n > 0 && n.to_string() == value)
}

pub(super) fn spanner_hint(scope: &str, locator: &str, name: &str) -> Option<super::RecoveryHint> {
    let (project, number) = scope.strip_prefix("gcp:")?.split_once(':')?;
    let path = locator.strip_prefix(spanner::SPANNER_API)?;
    let mut parts = path.split('/');
    let ("projects", actual_project, "instances", instance, "backups", backup) = (
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
        parts.next()?,
    ) else {
        return None;
    };
    (parts.next().is_none()
        && project == actual_project
        && project.len() >= 6
        && label(project, 30)
        && numeric_id(number)
        && spanner::instance_id(instance)
        && backup == name
        && hex(backup.strip_prefix("airgap-")?, 32))
    .then(|| super::RecoveryHint::Spanner {
        project: project.into(),
        instance: instance.into(),
        backup: backup.into(),
    })
}

// Keep fractional seconds when comparing resource lifetimes.
fn instant(value: &str) -> Res<(i64, &str)> {
    let seconds = crate::timefmt::provider_time(value).ok_or("Invalid Google Cloud timestamp")?;
    let fraction = value[19..]
        .strip_prefix('.')
        .unwrap_or("")
        .split(['Z', '+', '-'])
        .next()
        .unwrap_or("");
    Ok((seconds, fraction.trim_end_matches('0')))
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
        for target in &self.targets {
            let valid = match target {
                Target::Vm(t) => zone(&t.zone) && label(&t.name, 63) && numeric_id(&t.identity),
                Target::Spanner(t) => t.valid(),
                Target::Sql(t) => t.valid(),
            };
            if !valid || !targets.insert(self.object(target).id) {
                return Err("Invalid or duplicate Google Cloud target".into());
            }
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
        let Target::Vm(_) = self.target(object).ok()? else {
            return None;
        };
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
                let mut object = self.object(t);
                object.state = Some(match t {
                    Target::Vm(vm) => required(&self.live(cli, vm)?, "status")?.into(),
                    Target::Spanner(db) => db.inspect(self, cli)?,
                    Target::Sql(sql) => sql.inspect(self, cli)?,
                });
                Ok(object)
            },
        )
    }

    fn confirm(&self, cli: &dyn Runner, object: &Object) -> Res<()> {
        match self.target(object)? {
            Target::Vm(t) => self.image_binding(&self.live(cli, t)?).map(|_| ()),
            Target::Spanner(t) => t.confirm(self, cli),
            Target::Sql(t) => t.confirm(self, cli),
        }
    }

    fn capture(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        match self.target(object)? {
            Target::Vm(t) => self.vm_capture(cli, t, name),
            Target::Spanner(t) => t.capture(self, cli, name),
            Target::Sql(t) => t.capture(self, cli, name),
        }
    }

    fn points(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        match self.target(object)? {
            Target::Vm(t) => self.vm_points(cli, t, name),
            Target::Spanner(t) => t.points(self, cli, name),
            Target::Sql(t) => t.points(self, cli, name),
        }
    }

    fn recover(
        &self,
        cli: &dyn Runner,
        object: &Object,
        receipt: &Receipt,
        name: &str,
        marker: &str,
    ) -> Res<String> {
        match self.target(object)? {
            Target::Vm(t) => self.vm_recover(cli, t, receipt, name, marker),
            Target::Spanner(_) => Err("Use Spanner manual recovery to a new database".into()),
            Target::Sql(_) => Err("Use Cloud SQL manual recovery to a new private instance".into()),
        }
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

    fn object(&self, t: &Target) -> Object {
        match t {
            Target::Vm(target) => self.vm_object(target),
            Target::Spanner(target) => target.object(self),
            Target::Sql(target) => target.object(self),
        }
    }

    fn target(&self, object: &Object) -> Res<&Target> {
        self.targets
            .iter()
            .find(|t| matches_object(&self.object(t), object))
            .ok_or_else(|| "Google Cloud object is outside the configured target list".into())
    }
}
