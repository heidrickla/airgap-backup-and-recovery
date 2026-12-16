use super::*;

#[cfg(test)]
mod tests;

pub(super) const API: &str = "2025-06-01";
const ACCOUNTS: &str = "Microsoft.Storage/storageAccounts";
const SHARES: &str = "Microsoft.Storage/storageAccounts/fileServices/shares";
const SNAPSHOT_MARKER: &str = "airgap_request";
const MAX_SNAPSHOT_PAGES: usize = 8;
const SNAPSHOT_READS: usize = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StorageAccount {
    pub(super) name: String,
    pub(super) identity: String,
}

pub(in crate::sources::cloud) fn valid_account_name(name: &str) -> bool {
    (3..=24).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub(super) fn valid_target(target: &Target) -> bool {
    (3..=63).contains(&target.name.len())
        && token(&target.name, 63, b"-")
        && !target.name.contains("--")
        && target
            .name
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && target.name.bytes().all(|b| !b.is_ascii_uppercase())
        && timestamp(&target.identity).is_ok()
        && target.storage_account.as_ref().is_some_and(|account| {
            valid_account_name(&account.name) && timestamp(&account.identity).is_ok()
        })
}

impl Azure {
    pub(super) fn file_share_list(&self, target: &Target) -> String {
        format!(
            "{}/fileServices/default/shares",
            self.storage_account_id(target)
        )
    }

    fn storage_account_id(&self, target: &Target) -> String {
        let name = target
            .storage_account
            .as_ref()
            .map_or("", |account| account.name.as_str());
        self.id(&target.resource_group, ACCOUNTS, name)
    }

    pub(super) fn confirm_storage_account(&self, cli: &dyn Runner, target: &Target) -> Res<()> {
        let account = target
            .storage_account
            .as_ref()
            .ok_or("Azure storage account is missing")?;
        let id = self.storage_account_id(target);
        let row = self.arm_call(cli, "get", &id, API, None)?;
        if !equals(&row["id"], &id)
            || !equals(&row["location"], &self.region)
            || row["properties"]["creationTime"] != account.identity
        {
            return Err(
                "Azure storage account identity or region differs from the connection".into(),
            );
        }
        Ok(())
    }

    pub(super) fn confirm_file_share(&self, target: &Target, id: &str, row: Value) -> Res<Value> {
        if !share_binding(&row, target, id)
            || row["systemData"]["createdAt"] != target.identity
            || !row["properties"]["snapshotTime"].is_null()
        {
            return Err("Azure file share identity differs from the connection".into());
        }
        Ok(row)
    }

    pub(super) fn capture_file_share(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Vec<Point>> {
        if let Some(point) = self.file_snapshot(cli, target, name)? {
            return Ok(vec![point]);
        }
        self.live(cli, target)?;
        let id = self.target_id(target);
        if !cli.attempt("azure-files", name).reserve(name)? {
            return Err("Azure Files request already reserved. Check the provider and retry this run to verify the existing snapshot.".into());
        }
        let url = format!("{ARM_ORIGIN}{id}?api-version={API}&$expand=snapshots");
        let body = json!({"properties": {"metadata": {SNAPSHOT_MARKER: name}}}).to_string();
        // This is the management-plane snapshot operation used by az storage share-rm snapshot.
        let result = self.run(
            cli,
            &["rest", "--method", "put", "--url", &url, "--body", &body],
        );
        for attempt in 0..SNAPSHOT_READS {
            if attempt > 0 {
                cli.pause();
            }
            if let Some(point) = self.file_snapshot(cli, target, name)? {
                return Ok(vec![point]);
            }
        }
        result?;
        Err("Azure file share snapshot is missing. Retry with the same request.".into())
    }

    pub(super) fn file_share_points(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Vec<Point>> {
        self.live(cli, target)?;
        let point = self
            .file_snapshot(cli, target, name)?
            .ok_or("Azure file share snapshot is missing")?;
        let id = self.target_id(target);
        let url = format!("{ARM_ORIGIN}{id}?api-version={API}");
        let header = format!("x-ms-snapshot={}", point.captured_at);
        let row = self.run(
            cli,
            &[
                "rest",
                "--method",
                "get",
                "--url",
                &url,
                "--headers",
                &header,
            ],
        )?;
        let properties = &row["properties"];
        if !share_binding(&row, target, &id)
            || row["etag"] != point.identity
            || properties["metadata"][SNAPSHOT_MARKER] != name
            || (!properties["snapshotTime"].is_null()
                && properties["snapshotTime"] != point.captured_at)
        {
            return Err("Azure file share snapshot differs from the provider listing".into());
        }
        self.live(cli, target)?;
        Ok(vec![point])
    }

    fn file_snapshot(&self, cli: &dyn Runner, target: &Target, name: &str) -> Res<Option<Point>> {
        let list = self.file_share_list(target);
        let id = self.target_id(target);
        let mut url = format!(
            "{ARM_ORIGIN}{list}?api-version={API}&$expand=snapshots&$filter={}",
            target.name
        );
        let mut visited = BTreeSet::new();
        let mut found = None;
        for _ in 0..MAX_SNAPSHOT_PAGES {
            if !visited.insert(url.clone()) {
                return Err("Azure file share snapshot list repeats a continuation".into());
            }
            let response = self.arm_request(cli, "get", &url, None)?;
            for row in response["value"]
                .as_array()
                .ok_or("Invalid Azure file share snapshot list")?
            {
                let properties = &row["properties"];
                if properties["metadata"][SNAPSHOT_MARKER] != name {
                    continue;
                }
                if found.is_some() || !share_binding(row, target, &id) {
                    return Err("Azure file share snapshot marker is ambiguous".into());
                }
                let at = timestamp(required(properties, "snapshotTime")?)?;
                found = Some(Point {
                    locator: format!("{id}?sharesnapshot={at}"),
                    identity: required(row, "etag")?.into(),
                    captured_at: at.into(),
                });
            }
            if response["nextLink"].is_null() {
                return Ok(found);
            }
            url = arm_list_page(&response["nextLink"], &list, API)?.into();
        }
        Err("Azure file share snapshot list exceeds the exact lookup page limit".into())
    }
}

fn share_binding(row: &Value, target: &Target, id: &str) -> bool {
    equals(&row["id"], id)
        && equals(&row["type"], SHARES)
        && row["name"] == target.name
        && (row["properties"]["deleted"].is_null() || row["properties"]["deleted"] == false)
}
