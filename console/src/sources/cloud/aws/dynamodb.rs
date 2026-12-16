use super::*;
use serde_json::json;
use std::path::Path;

mod attempt;
mod restore;
#[cfg(test)]
mod tests;

use attempt::Attempt;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RestoreBinding {
    prefix: String,
}

const LIST_LIMIT: usize = 100;
const LIST_PAGES: usize = 128;
const BACKUP_WAIT: Duration = Duration::from_secs(600);

pub(super) fn table_name(name: &str) -> bool {
    name.len() >= 3 && token(name, 255, b"_.-")
}

impl Aws {
    pub(super) fn dynamodb_check_restore(&self) -> Res<()> {
        if self
            .dynamodb_restore
            .as_ref()
            .is_some_and(|binding| !label(&binding.prefix, 32))
        {
            return Err("Invalid DynamoDB recovery table prefix".into());
        }
        Ok(())
    }

    pub(super) fn dynamodb_restore_label(&self) -> Option<String> {
        self.dynamodb_restore.as_ref().map(|binding| {
            format!(
                "AWS account {}, {}, DynamoDB tables under {}-",
                self.account, self.region, binding.prefix
            )
        })
    }

    fn dynamodb_table_arn(&self, name: &str) -> String {
        format!(
            "arn:aws:dynamodb:{}:{}:table/{name}",
            self.region, self.account
        )
    }

    fn dynamodb_describe_table(&self, cli: &dyn Runner, arn: &str, name: &str) -> Res<Value> {
        let output = self.run(
            cli,
            &self.region,
            &["dynamodb", "describe-table", "--table-name", arn],
        )?;
        let table = &output["Table"];
        if table["TableName"] != name
            || table["TableArn"] != arn
            || !uuid(required(table, "TableId")?)
        {
            return Err("DynamoDB table identity or scope differs from the requested table".into());
        }
        Ok(table.clone())
    }

    pub(super) fn dynamodb_source(&self, cli: &dyn Runner, target: &Target) -> Res<Value> {
        let arn = self.dynamodb_table_arn(&target.name);
        let table = self.dynamodb_describe_table(cli, &arn, &target.name)?;
        if table["TableId"] != target.identity {
            return Err("DynamoDB source table identity changed".into());
        }
        Ok(table)
    }

    pub(super) fn dynamodb_confirm(&self, cli: &dyn Runner, target: &Target) -> Res<()> {
        if self.dynamodb_source(cli, target)?["TableStatus"] != "ACTIVE" {
            return Err("DynamoDB backup requires an active table".into());
        }
        Ok(())
    }

    fn dynamodb_attempt(&self, operation: &str, resource: &str) -> Attempt {
        #[cfg(test)]
        if let Some(path) = &self.dynamodb_state {
            return Attempt::new(path, operation, resource);
        }
        Attempt::new(Path::new(crate::paths::STATE_DIR), operation, resource)
    }

    fn dynamodb_pages(
        &self,
        cli: &dyn Runner,
        operation: &str,
        mut args: Value,
        cursor_keys: (&str, &str),
        valid_cursor: impl Fn(&str) -> bool,
        mut inspect: impl FnMut(&Value) -> Res<bool>,
    ) -> Res<()> {
        let start = Instant::now();
        let mut seen = BTreeSet::new();
        for _ in 0..LIST_PAGES {
            let input = args.to_string();
            let page = self.run(
                cli,
                &self.region,
                &[
                    "dynamodb",
                    operation,
                    "--no-paginate",
                    "--cli-input-json",
                    &input,
                ],
            )?;
            if !page.is_object() {
                return Err("DynamoDB returned an invalid inventory page".into());
            }
            if inspect(&page)? || page[cursor_keys.0].is_null() || page[cursor_keys.0] == "" {
                return Ok(());
            }
            let cursor = required(&page, cursor_keys.0)?;
            if !valid_cursor(cursor) || !seen.insert(cursor.to_owned()) {
                return Err("DynamoDB returned an invalid or repeated inventory cursor".into());
            }
            if start.elapsed() >= Duration::from_secs(60) {
                break;
            }
            args[cursor_keys.1] = Value::String(cursor.to_owned());
        }
        Err("DynamoDB inventory lookup exceeded its bounds".into())
    }

    fn dynamodb_backup_arn(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Option<String>> {
        let source_arn = self.dynamodb_table_arn(&target.name);
        let scope = self.dynamodb_table_arn("");
        let mut found = None;
        self.dynamodb_pages(
            cli,
            "list-backups",
            json!({"TableName": source_arn, "BackupType": "USER", "Limit": LIST_LIMIT}),
            ("LastEvaluatedBackupArn", "ExclusiveStartBackupArn"),
            |cursor| {
                cursor.strip_prefix(&scope).is_some_and(|path| {
                    path.split_once("/backup/")
                        .is_some_and(|(table, id)| table_name(table) && backup_id(id))
                })
            },
            |page| {
                for row in inventory_items(page, "BackupSummaries")? {
                    if required(row, "BackupName")? != name {
                        continue;
                    }
                    if found.is_some() {
                        return Err("Multiple DynamoDB backups have this request name".into());
                    }
                    found = Some(scoped_backup_arn(row, &source_arn)?.to_owned());
                }
                Ok(false)
            },
        )?;
        Ok(found)
    }

    fn dynamodb_read_backup(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
        arn: &str,
    ) -> Res<Option<Point>> {
        let output = self.run(
            cli,
            &self.region,
            &["dynamodb", "describe-backup", "--backup-arn", arn],
        )?;
        let backup = &output["BackupDescription"];
        let details = &backup["BackupDetails"];
        let source = &backup["SourceTableDetails"];
        let source_arn = self.dynamodb_table_arn(&target.name);
        if backup_locator(details, &source_arn, name)? != arn
            || (!source["TableArn"].is_null() && source["TableArn"] != source_arn)
            || source["TableName"] != target.name
            || source["TableId"] != target.identity
        {
            return Err("DynamoDB backup lineage differs from the enrolled table".into());
        }
        if !state(
            required(details, "BackupStatus")?,
            "AVAILABLE",
            &["CREATING"],
        )? {
            return Ok(None);
        }
        let captured_at = timestamp(required(details, "BackupCreationDateTime")?)?;
        Ok(Some(Point {
            locator: arn.into(),
            identity: target.identity.clone(),
            captured_at: captured_at.into(),
        }))
    }

    pub(super) fn dynamodb_point(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Point> {
        let arn = self
            .dynamodb_backup_arn(cli, target, name)?
            .ok_or("DynamoDB backup is missing")?;
        self.dynamodb_read_backup(cli, target, name, &arn)?
            .ok_or_else(|| "DynamoDB backup is not available".into())
    }

    pub(super) fn dynamodb_capture(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Point> {
        let source_arn = self.dynamodb_table_arn(&target.name);
        let mut listed = self.dynamodb_backup_arn(cli, target, name)?;
        let attempt = self.dynamodb_attempt("backup", &format!("{source_arn}/{name}"));
        if listed.is_none() {
            self.dynamodb_confirm(cli, target)?;
            if attempt.reserve(name)?
                && let Ok(response) = self.run(
                    cli,
                    &self.region,
                    &[
                        "dynamodb",
                        "create-backup",
                        "--table-name",
                        &source_arn,
                        "--backup-name",
                        name,
                    ],
                )
            {
                attempt.bind(backup_locator(
                    &response["BackupDetails"],
                    &source_arn,
                    name,
                )?)?;
            }
        }
        wait_for(cli, BACKUP_WAIT, || {
            if listed.is_none() {
                listed = self.dynamodb_backup_arn(cli, target, name)?;
            }
            let Some(arn) = &listed else {
                return Ok(None);
            };
            let point = self.dynamodb_read_backup(cli, target, name, arn)?;
            if point.is_some() {
                attempt.reserve(name)?;
                attempt.bind(arn)?;
            }
            Ok(point)
        })
    }
}

fn inventory_items<'a>(page: &'a Value, key: &str) -> Res<&'a [Value]> {
    match &page[key] {
        Value::Null => Ok(&[]),
        Value::Array(rows) if rows.len() <= LIST_LIMIT => Ok(rows),
        _ => Err("DynamoDB returned an invalid inventory list".into()),
    }
}

fn backup_id(value: &str) -> bool {
    token(value, 128, b"_.-")
}

fn backup_locator<'a>(row: &'a Value, source: &str, name: &str) -> Res<&'a str> {
    if row["BackupName"] != name || row["BackupType"] != "USER" {
        return Err("DynamoDB backup differs from the requested name or type".into());
    }
    scoped_backup_arn(row, source)
}

fn scoped_backup_arn<'a>(row: &'a Value, source: &str) -> Res<&'a str> {
    let arn = required(row, "BackupArn")?;
    if !arn
        .strip_prefix(source)
        .and_then(|suffix| suffix.strip_prefix("/backup/"))
        .is_some_and(backup_id)
    {
        return Err("DynamoDB backup ARN is outside the enrolled table's scope".into());
    }
    Ok(arn)
}

fn wait_for<T>(
    cli: &dyn Runner,
    timeout: Duration,
    mut read: impl FnMut() -> Res<Option<T>>,
) -> Res<T> {
    let start = Instant::now();
    for _ in 0..(timeout.as_secs() / 10) {
        if start.elapsed() >= timeout {
            break;
        }
        if let Some(done) = read()? {
            return Ok(done);
        }
        if start.elapsed() >= timeout {
            break;
        }
        cli.pause();
    }
    Err("DynamoDB did not confirm the requested operation. Retry the same request to check its state.".into())
}
