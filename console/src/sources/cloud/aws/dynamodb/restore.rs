use super::*;

const RESTORE_WAIT: Duration = Duration::from_secs(3600);
const TABLE_VISIBILITY_WAIT: Duration = Duration::from_secs(120);

impl Aws {
    pub(in crate::sources::cloud::aws) fn dynamodb_recover(
        &self,
        cli: &dyn Runner,
        target: &Target,
        receipt: &Receipt,
        dest: &str,
        marker: &str,
    ) -> Res<String> {
        let binding = self
            .dynamodb_restore
            .as_ref()
            .ok_or("DynamoDB restore table prefix is not configured")?;
        destination(dest, &target.name, &binding.prefix)?;
        if !table_name(dest)
            || self
                .targets
                .iter()
                .any(|entry| entry.kind == Kind::DynamoDb && entry.name == dest)
        {
            return Err("DynamoDB restore requires a separate recovery table name".into());
        }
        let [point] = receipt.points.as_slice() else {
            return Err("DynamoDB restore requires one verified backup".into());
        };
        if self
            .dynamodb_read_backup(cli, target, &receipt.name, &point.locator)?
            .as_ref()
            != Some(point)
        {
            return Err("DynamoDB backup changed before restore".into());
        }

        let arn = self.dynamodb_table_arn(dest);
        let restore = RestoredTable {
            arn: &arn,
            name: dest,
            source_arn: &self.dynamodb_table_arn(&target.name),
            source_identity: &target.identity,
            backup: point,
            attempt: self.dynamodb_attempt("restore", &arn),
        };
        let marker = hash(&[marker, &point.locator]);
        let attempted = restore.attempt.exists(&marker)?;
        let visible = self.dynamodb_table_exists(cli, dest)?;
        if visible && !attempted {
            return Err("DynamoDB restore destination already exists".into());
        }
        if !visible
            && restore.attempt.reserve(&marker)?
            && let Ok(response) = self.run(
                cli,
                &self.region,
                &[
                    "dynamodb",
                    "restore-table-from-backup",
                    "--target-table-name",
                    dest,
                    "--backup-arn",
                    &point.locator,
                ],
            )
        {
            restore.check(&response["TableDescription"])?;
        }
        if !visible {
            wait_for(cli, TABLE_VISIBILITY_WAIT, || {
                Ok(self.dynamodb_table_exists(cli, dest)?.then_some(()))
            })?;
        }
        wait_for(cli, RESTORE_WAIT, || {
            let table = self.dynamodb_describe_table(cli, &arn, dest)?;
            Ok(restore.check(&table)?.then_some(()))
        })?;
        Ok(arn)
    }

    fn dynamodb_table_exists(&self, cli: &dyn Runner, name: &str) -> Res<bool> {
        let mut found = false;
        self.dynamodb_pages(
            cli,
            "list-tables",
            json!({"Limit": LIST_LIMIT}),
            ("LastEvaluatedTableName", "ExclusiveStartTableName"),
            table_name,
            |page| {
                for item in inventory_items(page, "TableNames")? {
                    if item == name {
                        found = true;
                        return Ok(true);
                    }
                    if !item.as_str().is_some_and(table_name) {
                        return Err("DynamoDB returned an invalid table name".into());
                    }
                }
                Ok(false)
            },
        )?;
        Ok(found)
    }
}

struct RestoredTable<'a> {
    arn: &'a str,
    name: &'a str,
    source_arn: &'a str,
    source_identity: &'a str,
    backup: &'a Point,
    attempt: Attempt,
}

impl RestoredTable<'_> {
    fn check(&self, table: &Value) -> Res<bool> {
        let identity = required(table, "TableId")?;
        let summary = &table["RestoreSummary"];
        if table["TableName"] != self.name
            || table["TableArn"] != self.arn
            || !uuid(identity)
            || identity == self.source_identity
            || summary["SourceBackupArn"] != self.backup.locator
            || (!summary["SourceTableArn"].is_null()
                && summary["SourceTableArn"] != self.source_arn)
        {
            return Err(
                "DynamoDB restored table differs from the requested destination or backup".into(),
            );
        }
        let active = state(required(table, "TableStatus")?, "ACTIVE", &["CREATING"])?;
        let restoring = summary["RestoreInProgress"]
            .as_bool()
            .ok_or("DynamoDB restore completion state is missing")?;
        self.attempt.bind(identity)?;
        if !active || restoring {
            return Ok(false);
        }
        if (!table["Replicas"].is_null()
            && !table["Replicas"].as_array().is_some_and(Vec::is_empty))
            || (!table["StreamSpecification"].is_null()
                && table["StreamSpecification"]["StreamEnabled"] != false)
        {
            return Err("DynamoDB recovery table has replication or streams enabled".into());
        }
        Ok(true)
    }
}
