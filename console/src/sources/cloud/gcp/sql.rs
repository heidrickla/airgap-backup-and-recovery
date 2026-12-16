use super::*;
use std::fs::File;

const SQL_API: &str = "https://sqladmin.googleapis.com/v1/";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    CloudSql,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sql {
    kind: Kind,
    name: String,
    identity: String,
    region: String,
    backup_location: String,
    database_version: String,
}

impl Sql {
    pub(super) fn valid(&self) -> bool {
        label(&self.name, 98)
            && timestamp(&self.identity).is_ok()
            && label(&self.region, 32)
            && label(&self.backup_location, 32)
            && ["POSTGRES_", "MYSQL_", "SQLSERVER_"].iter().any(|prefix| {
                self.database_version
                    .strip_prefix(prefix)
                    .is_some_and(|v| token(v, 64, b"_") && v.as_bytes()[0].is_ascii_digit())
            })
    }

    fn path(&self, gcp: &Gcp) -> String {
        format!("projects/{}/instances/{}", gcp.project, self.name)
    }

    pub(super) fn object(&self, gcp: &Gcp) -> Object {
        object(
            &gcp.scope(),
            &self.path(gcp),
            "database",
            &self.name,
            &self.identity,
        )
    }

    fn live(&self, gcp: &Gcp, cli: &dyn Runner) -> Res<Value> {
        let row = gcp.run(cli, &["sql", "instances", "describe", &self.name])?;
        if row["kind"] != "sql#instance"
            || row["project"] != gcp.project
            || row["name"] != self.name
            || row["region"] != self.region
            || row["createTime"] != self.identity
            || !sql_link(&row, &self.path(gcp))
        {
            return Err("Cloud SQL instance identity or location differs from enrollment".into());
        }
        Ok(row)
    }

    pub(super) fn inspect(&self, gcp: &Gcp, cli: &dyn Runner) -> Res<String> {
        Ok(required(&self.live(gcp, cli)?, "state")?.into())
    }

    pub(super) fn confirm(&self, gcp: &Gcp, cli: &dyn Runner) -> Res<()> {
        let row = self.live(gcp, cli)?;
        if row["state"] != "RUNNABLE"
            || row["instanceType"] != "CLOUD_SQL_INSTANCE"
            || row["databaseVersion"] != self.database_version
            || row["settings"]["backupConfiguration"]["backupTier"] != "STANDARD"
        {
            return Err("Cloud SQL requires a runnable primary with the enrolled database version and standard backup tier".into());
        }
        Ok(())
    }

    fn backup(&self, gcp: &Gcp, cli: &dyn Runner, marker: &str) -> Res<Option<Value>> {
        let list = gcp.run(
            cli,
            &[
                "sql",
                "backups",
                "list",
                "--instance",
                &self.name,
                "--filter",
                &format!("description={marker}"),
                "--limit",
                "2",
            ],
        )?;
        let Some(listed) = one(&list)? else {
            return Ok(None);
        };
        let id = run_id(&listed)?;
        let path = format!("{}/backupRuns/{id}", self.path(gcp));
        if listed["description"] != marker
            || listed["instance"] != self.name
            || !sql_link(&listed, &path)
        {
            return Err("Cloud SQL backup lookup returned another resource".into());
        }
        let row = gcp.run(
            cli,
            &["sql", "backups", "describe", &id, "--instance", &self.name],
        )?;
        if run_id(&row)? != id
            || !sql_link(&row, &path)
            || row["kind"] != "sql#backupRun"
            || row["instance"] != self.name
            || row["description"] != marker
            || row["type"] != "ON_DEMAND"
        {
            return Err("Cloud SQL backup scope or request marker differs".into());
        }
        Ok(Some(row))
    }

    pub(super) fn capture(&self, gcp: &Gcp, cli: &dyn Runner, marker: &str) -> Res<Vec<Point>> {
        let row = ensure(
            cli,
            || self.backup(gcp, cli, marker),
            || {
                self.confirm(gcp, cli)?;
                reserve_submission(Path::new(&gcp.auth_home), marker)?;
                gcp.run(
                    cli,
                    &[
                        "sql",
                        "backups",
                        "create",
                        "--instance",
                        &self.name,
                        "--location",
                        &self.backup_location,
                        "--description",
                        marker,
                        "--async",
                    ],
                )
            },
            |row| {
                state(
                    required(row, "status")?,
                    "SUCCESSFUL",
                    &["ENQUEUED", "RUNNING"],
                )
            },
        )?;
        self.live(gcp, cli)?;
        if row["location"] != self.backup_location
            || row["databaseVersion"] != self.database_version
        {
            return Err(
                "Cloud SQL backup differs from the enrolled storage location or engine".into(),
            );
        }
        self.point(gcp, &row)
    }

    pub(super) fn points(&self, gcp: &Gcp, cli: &dyn Runner, marker: &str) -> Res<Vec<Point>> {
        // BackupRun identifies the source by name. A live creation time ties it to this enrollment.
        self.live(gcp, cli)?;
        let row = self
            .backup(gcp, cli, marker)?
            .ok_or("Cloud SQL backup run is missing")?;
        self.point(gcp, &row)
    }

    fn point(&self, gcp: &Gcp, row: &Value) -> Res<Vec<Point>> {
        if row["status"] != "SUCCESSFUL" || !row["error"].is_null() {
            return Err("Cloud SQL backup did not complete successfully".into());
        }
        let id = run_id(row)?;
        let start = required(row, "startTime")?;
        let end = required(row, "endTime")?;
        let started = instant(start)?;
        if started < instant(&self.identity)? || instant(end)? < started {
            return Err("Cloud SQL backup interval differs from the instance lifetime".into());
        }
        let proof = hash(&[
            &self.region,
            required(row, "location")?,
            required(row, "databaseVersion")?,
            end,
        ]);
        Ok(vec![Point {
            locator: format!("{SQL_API}{}/backupRuns/{id}", self.path(gcp)),
            identity: format!("{id}:{proof}"),
            captured_at: start.into(),
        }])
    }
}

// The shared time parser handles UTC offsets. Keep the fractional second for ordering.
fn instant(value: &str) -> Res<(i64, &str)> {
    let seconds = crate::timefmt::provider_time(value).ok_or("Invalid Cloud SQL timestamp")?;
    let fraction = value[19..]
        .strip_prefix('.')
        .unwrap_or("")
        .split(['Z', '+', '-'])
        .next()
        .unwrap_or("");
    Ok((seconds, fraction.trim_end_matches('0')))
}

fn sql_link(row: &Value, path: &str) -> bool {
    [
        SQL_API,
        "https://sqladmin.googleapis.com/sql/v1beta4/",
        "https://sqladmin.googleapis.com/v1beta4/",
    ]
    .iter()
    .any(|prefix| {
        row["selfLink"]
            .as_str()
            .and_then(|link| link.strip_prefix(prefix))
            == Some(path)
    })
}

fn run_id(row: &Value) -> Res<String> {
    let id = &row["id"];
    id.as_str()
        .filter(|v| numeric_id(v))
        .map(str::to_owned)
        .or_else(|| id.as_u64().filter(|v| *v > 0).map(|v| v.to_string()))
        .ok_or_else(|| "Cloud SQL backup ID is missing or invalid".into())
}

// Cloud SQL assigns the ID. Reserve this request before sending it so that retries and
// concurrent jobs can only observe a prior submission, even when the provider list lags.
fn reserve_submission(home: &Path, marker: &str) -> Res<()> {
    let path = home.join(format!(".{marker}.cloud-sql-submitted"));
    let file = File::create_new(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::AlreadyExists => "Cloud SQL submission already reserved. Check the backup inventory and retry the same run to verify it.",
        _ => "Cannot record a Cloud SQL submission in the configured operator home",
    })?;
    file.sync_all()
        .and_then(|()| File::open(home)?.sync_all())
        .map_err(|_| "Cannot persist the Cloud SQL submission before capture".into())
}
