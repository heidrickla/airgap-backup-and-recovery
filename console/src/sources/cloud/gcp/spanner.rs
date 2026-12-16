use super::*;

pub(super) const SPANNER_API: &str = "https://spanner.googleapis.com/v1/";
const RETENTION_SKEW_SECONDS: u64 = 300;

pub(super) fn instance_id(value: &str) -> bool {
    value.len() >= 2 && label(value, 64)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Spanner,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Spanner {
    kind: Kind,
    instance: String,
    database: String,
    identity: String,
    retention_days: u8,
}

impl Spanner {
    pub(super) fn valid(&self) -> bool {
        instance_id(&self.instance)
            && self.database.len() >= 2
            && label(&self.database.replace('_', "-"), 30)
            && timestamp(&self.identity).is_ok()
            && (1..=30).contains(&self.retention_days)
    }

    fn instance_path(&self, gcp: &Gcp) -> String {
        format!("projects/{}/instances/{}", gcp.project, self.instance)
    }

    fn database_path(&self, gcp: &Gcp) -> String {
        format!("{}/databases/{}", self.instance_path(gcp), self.database)
    }

    pub(super) fn object(&self, gcp: &Gcp) -> Object {
        object(
            &gcp.scope(),
            &self.database_path(gcp),
            "database",
            &format!("{}/{}", self.instance, self.database),
            &self.identity,
        )
    }

    pub(super) fn inspect(&self, gcp: &Gcp, cli: &dyn Runner) -> Res<String> {
        let path = self.database_path(gcp);
        let row = gcp.run(cli, &["spanner", "databases", "describe", &path])?;
        if row["name"] != path || row["createTime"] != self.identity {
            return Err("Spanner database identity differs from enrollment".into());
        }
        Ok(required(&row, "state")?.into())
    }

    pub(super) fn confirm(&self, gcp: &Gcp, cli: &dyn Runner) -> Res<()> {
        if self.inspect(gcp, cli)? != "READY" {
            return Err("Spanner database must be READY to back it up".into());
        }
        Ok(())
    }

    fn check_backup(&self, row: &Value, backup: &str, database: &str) -> Res<()> {
        if row["name"] != backup || row["database"] != database {
            return Err("Spanner backup name or source database differs from the request".into());
        }
        Ok(())
    }

    fn describe(&self, gcp: &Gcp, cli: &dyn Runner, backup: &str, database: &str) -> Res<Value> {
        let row = gcp.run(cli, &["spanner", "backups", "describe", backup])?;
        self.check_backup(&row, backup, database)?;
        Ok(row)
    }

    pub(super) fn capture(&self, gcp: &Gcp, cli: &dyn Runner, name: &str) -> Res<Vec<Point>> {
        let instance = self.instance_path(gcp);
        let backup = format!("{instance}/backups/{name}");
        let database = self.database_path(gcp);
        let retention = format!("{}d", self.retention_days);
        let attempt = cli.attempt("spanner", name);
        let request = hash(&[&backup, &database, &self.identity, &retention]);
        let row = ensure(
            cli,
            || {
                let list = gcp.run(
                    cli,
                    &[
                        "spanner",
                        "backups",
                        "list",
                        "--instance",
                        &instance,
                        "--filter",
                        &format!("name={backup}"),
                        "--limit",
                        "2",
                    ],
                )?;
                let Some(listed) = one(&list)? else {
                    return Ok(None);
                };
                self.check_backup(&listed, &backup, &database)?;
                if !attempt.exists(&request)? {
                    return Err(
                        "Spanner backup name already exists without a matching Airgap submission"
                            .into(),
                    );
                }
                let row = self.describe(gcp, cli, &backup, &database)?;
                let created = required(&row, "createTime")?;
                if instant(created)? < instant(&self.identity)? {
                    return Err("Spanner backup predates the enrolled database".into());
                }
                attempt.bind(created)?;
                Ok(Some(row))
            },
            || {
                self.confirm(gcp, cli)?;
                if !attempt.reserve(&request)? {
                    return Err("Spanner submission already reserved. Check the backup inventory and retry the same run to verify it.".into());
                }
                gcp.run(
                    cli,
                    &[
                        "spanner",
                        "backups",
                        "create",
                        &backup,
                        "--database",
                        &self.database,
                        "--retention-period",
                        &retention,
                        "--encryption-type",
                        "use-database-encryption",
                        "--async",
                    ],
                )
            },
            |row| state(required(row, "state")?, "READY", &["CREATING"]),
        )?;
        self.inspect(gcp, cli)?;
        let expires = instant(required(&row, "expireTime")?)?.0;
        let created = instant(required(&row, "createTime")?)?.0;
        let requested_seconds = i64::from(self.retention_days) * 86400;
        // gcloud computes a deadline before Spanner timestamps receipt of the request.
        if (expires - created).abs_diff(requested_seconds) > RETENTION_SKEW_SECONDS {
            return Err("Spanner backup expiration differs from the requested retention".into());
        }
        self.point(&row, &backup, &database, cli.now())
    }

    pub(super) fn points(&self, gcp: &Gcp, cli: &dyn Runner, name: &str) -> Res<Vec<Point>> {
        let backup = format!("{}/backups/{name}", self.instance_path(gcp));
        let database = self.database_path(gcp);
        // Google can retain a backup after the source database is removed.
        self.point(
            &self.describe(gcp, cli, &backup, &database)?,
            &backup,
            &database,
            cli.now(),
        )
    }

    fn point(&self, row: &Value, backup: &str, database: &str, now: i64) -> Res<Vec<Point>> {
        if row["state"] != "READY" {
            return Err("Spanner backup is not READY".into());
        }
        let created = required(row, "createTime")?;
        let version = if row.get("versionTime").is_some() {
            required(row, "versionTime")?
        } else {
            created
        };
        let expires = required(row, "expireTime")?;
        let created_at = instant(created)?;
        let version_at = instant(version)?;
        if created_at != version_at
            || version_at < instant(&self.identity)?
            || created_at.0 > now + 300
            || instant(expires)?.0 <= now
        {
            return Err(
                "Spanner backup timestamps differ from the source lifetime or retention".into(),
            );
        }
        let bytes = row["sizeBytes"]
            .as_str()
            .and_then(|size| size.parse::<i64>().ok())
            .or_else(|| row["sizeBytes"].as_i64())
            .filter(|size| *size >= 0)
            .ok_or("Spanner backup size is missing or invalid")?;
        Ok(vec![Point {
            locator: format!("{SPANNER_API}{backup}"),
            identity: hash(&[
                backup,
                database,
                &self.identity,
                created,
                expires,
                &bytes.to_string(),
            ]),
            captured_at: created.into(),
        }])
    }
}

#[cfg(test)]
mod tests;
