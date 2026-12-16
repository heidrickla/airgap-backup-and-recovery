use super::*;

struct Window {
    origin: String,
    region_instance: String,
    earliest: ProviderTime,
}

fn cosmos_rows(value: &Value) -> Res<&[Value]> {
    if !value["nextLink"].is_null() {
        return Err("Azure Cosmos DB returned an incomplete recovery inventory".into());
    }
    value["value"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "Invalid Azure Cosmos DB recovery inventory".into())
}

fn account(t: &Target) -> Res<&CosmosAccount> {
    t.cosmos_account
        .as_ref()
        .ok_or_else(|| "Azure Cosmos DB account is missing".into())
}

impl Azure {
    pub(super) fn live_cosmos_container(&self, cli: &dyn Runner, t: &Target) -> Res<Value> {
        let account = account(t)?;
        let account_id = self.id(&t.resource_group, COSMOS_ACCOUNT, &account.name);
        let row = self.arm_call(cli, "get", &account_id, COSMOS_API, None)?;
        let props = &row["properties"];
        let policy = &props["backupPolicy"];
        if !equals(&row["id"], &account_id)
            || !equals(&row["type"], COSMOS_ACCOUNT)
            || !equals(&row["name"], &account.name)
            || !same_region(&row["location"], &self.region)
            || !equals(&props["instanceId"], &account.instance_id)
            || props["provisioningState"] != "Succeeded"
            || row["kind"] != "GlobalDocumentDB"
            || policy["type"] != "Continuous"
            || !matches!(
                policy["continuousModeProperties"]["tier"].as_str(),
                Some("Continuous7Days" | "Continuous30Days")
            )
        {
            return Err(
                "Azure Cosmos DB source requires a pinned regional account with continuous backup"
                    .into(),
            );
        }
        let database_id = self.cosmos_database_id(t);
        let database = self.arm_call(cli, "get", &database_id, COSMOS_API, None)?;
        if !equals(&database["id"], &database_id)
            || !equals(&database["type"], COSMOS_DATABASE)
            || database["properties"]["resource"]["id"] != account.database
            || database["properties"]["resource"]["_rid"] != account.database_rid
        {
            return Err("Azure Cosmos DB database identity differs".into());
        }
        let id = self.target_id(t);
        let container = self.arm_call(cli, "get", &id, COSMOS_API, None)?;
        let resource = &container["properties"]["resource"];
        if !equals(&container["id"], &id)
            || !equals(&container["type"], COSMOS_CONTAINER)
            || resource["id"] != t.name
            || resource["_rid"] != t.identity
        {
            return Err("Azure Cosmos DB container identity differs".into());
        }
        Ok(container)
    }

    pub(super) fn cosmos_point(
        &self,
        cli: &dyn Runner,
        t: &Target,
        saved: Option<&Point>,
    ) -> Res<Point> {
        self.live_cosmos_container(cli, t)?;
        let account = account(t)?;
        let window = self.cosmos_window(cli, account)?;
        // Azure CLI waits for the asynchronous ARM action and returns the backup watermark.
        let response = self.run(
            cli,
            &[
                "cosmosdb",
                "sql",
                "retrieve-latest-backup-time",
                "--resource-group",
                &t.resource_group,
                "--account-name",
                &account.name,
                "--database-name",
                &account.database,
                "--container-name",
                &t.name,
                "--location",
                &self.region,
            ],
        )?;
        let watermark = cosmos_watermark(required(
            &response["continuousBackupInformation"],
            "latestRestorableTimestamp",
        )?)?;
        let latest = point_time(&watermark)?;
        let captured_at = saved.map_or(watermark.as_str(), |p| p.captured_at.as_str());
        let at = point_time(captured_at)?;
        let identity = hash(&[&window.region_instance, &t.identity, captured_at]);
        if latest.0 > cli.now()
            || at.0 <= 0
            || at < window.earliest
            || at > latest
            || saved.is_some_and(|p| p.locator != window.origin || p.identity != identity)
        {
            return Err("Azure Cosmos DB recovery time is outside the verified regional window or source generation".into());
        }
        self.cosmos_event(cli, t, &window.origin, at)?;
        self.cosmos_restorable_at(cli, t, &window.origin, captured_at)?;
        self.live_cosmos_container(cli, t)?;
        Ok(Point {
            locator: window.origin,
            identity,
            captured_at: captured_at.into(),
        })
    }

    fn cosmos_window(&self, cli: &dyn Runner, account: &CosmosAccount) -> Res<Window> {
        let prefix = format!(
            "/subscriptions/{}/providers/Microsoft.DocumentDB/locations",
            self.subscription
        );
        let list = format!("{prefix}/{}/restorableDatabaseAccounts", self.region);
        let origin = format!("{list}/{}", account.instance_id.to_ascii_lowercase());
        let response = self.arm_call(cli, "get", &list, COSMOS_API, None)?;
        let mut matches = cosmos_rows(&response)?
            .iter()
            .filter(|row| equals(&row["name"], &account.instance_id));
        let row = matches
            .next()
            .ok_or("Azure Cosmos DB restorable account is missing")?;
        let p = &row["properties"];
        let full_id = required(row, "id")?;
        let region_matches = full_id
            .rsplit_once("/restorableDatabaseAccounts/")
            .and_then(|(regional_path, instance)| {
                regional_path
                    .rsplit_once('/')
                    .map(|(head, region)| (head, region, instance))
            })
            .is_some_and(|(head, region, instance)| {
                head.eq_ignore_ascii_case(&prefix)
                    && same_region(&Value::from(region), &self.region)
                    && instance.eq_ignore_ascii_case(&account.instance_id)
            });
        if matches.next().is_some()
            || !region_matches
            || !equals(&row["type"], RESTORABLE_COSMOS)
            || !same_region(&row["location"], &self.region)
            || !equals(&p["accountName"], &account.name)
            || p["apiType"] != "Sql"
            || !p["deletionTime"].is_null()
        {
            return Err(
                "Azure Cosmos DB restorable account differs from the pinned NoSQL account".into(),
            );
        }
        let mut locations = p["restorableLocations"]
            .as_array()
            .ok_or("Azure Cosmos DB did not report restorable regions")?
            .iter()
            .filter(|row| {
                same_region(&row["locationName"], &self.region) && row["deletionTime"].is_null()
            });
        let location = locations
            .next()
            .ok_or("Azure Cosmos DB restorable region is unavailable")?;
        let region_instance = required(location, "regionalDatabaseAccountInstanceId")?;
        if locations.next().is_some() || !uuid(region_instance) {
            return Err("Azure Cosmos DB restorable region is ambiguous".into());
        }
        let earliest = point_time(required(p, "oldestRestorableTime")?)?
            .max(point_time(required(p, "creationTime")?)?)
            .max(point_time(required(location, "creationTime")?)?);
        Ok(Window {
            origin,
            region_instance: region_instance.to_ascii_lowercase(),
            earliest,
        })
    }

    fn cosmos_event(
        &self,
        cli: &dyn Runner,
        t: &Target,
        origin: &str,
        at: ProviderTime,
    ) -> Res<()> {
        let account = account(t)?;
        let path = format!("{origin}/restorableSqlContainers");
        let db = query_value(&account.database_rid);
        let url =
            format!("{ARM_ORIGIN}{path}?api-version={COSMOS_API}&restorableSqlDatabaseRid={db}");
        let response = self.arm_request(cli, "get", &url, None)?;
        let mut latest = None;
        for row in cosmos_rows(&response)? {
            let event = &row["properties"]["resource"];
            if event["ownerId"] != t.name {
                continue;
            }
            let event_id = required(row, "name")?;
            let when = point_time(required(event, "eventTimestamp")?)?;
            if !uuid(event_id)
                || !equals(&row["id"], &format!("{path}/{event_id}"))
                || !equals(
                    &row["type"],
                    &format!("{RESTORABLE_COSMOS}/restorableSqlContainers"),
                )
            {
                return Err("Azure Cosmos DB event escaped the configured recovery account".into());
            }
            if when <= at {
                match latest {
                    Some((previous, _)) if when < previous => {}
                    Some((previous, _)) if when == previous => {
                        return Err(
                            "Azure Cosmos DB container generation is ambiguous at this point"
                                .into(),
                        );
                    }
                    _ => latest = Some((when, event)),
                }
            }
        }
        let (_, event) =
            latest.ok_or("Azure Cosmos DB has no generation evidence for this recovery point")?;
        if event["ownerResourceId"] != t.identity
            || !matches!(
                event["operationType"].as_str(),
                Some("Create" | "Replace" | "Recreate")
            )
        {
            return Err(
                "Azure Cosmos DB has a different container generation at the saved time".into(),
            );
        }
        Ok(())
    }

    fn cosmos_restorable_at(
        &self,
        cli: &dyn Runner,
        t: &Target,
        origin: &str,
        at: &str,
    ) -> Res<()> {
        let database = &account(t)?.database;
        let path = format!("{origin}/restorableSqlResources");
        let at = query_value(at);
        let url = format!(
            "{ARM_ORIGIN}{path}?api-version={COSMOS_API}&restoreLocation={}&restoreTimestampInUtc={at}",
            self.region
        );
        let response = self.arm_request(cli, "get", &url, None)?;
        let mut matches = cosmos_rows(&response)?
            .iter()
            .filter(|row| &row["databaseName"] == database);
        let row = matches
            .next()
            .ok_or("Azure Cosmos DB did not list this database at the saved time")?;
        if matches.next().is_some()
            || !equals(&row["id"], &format!("{path}/{database}"))
            || !equals(
                &row["type"],
                &format!("{RESTORABLE_COSMOS}/restorableSqlResources"),
            )
            || !row["collectionNames"]
                .as_array()
                .is_some_and(|names| names.iter().filter(|n| *n == &t.name).count() == 1)
        {
            return Err(
                "Azure Cosmos DB did not list this exact container at the saved time".into(),
            );
        }
        Ok(())
    }
}

fn cosmos_watermark(stamp: &str) -> Res<String> {
    if point_time(stamp).is_ok() {
        return Ok(stamp.into());
    }
    // The CLI also documents US format with an explicit UTC contract for this action.
    let parts = stamp.split(' ').collect::<Vec<_>>();
    let [date, clock, period] = parts.as_slice() else {
        return Err("Invalid Azure Cosmos DB backup watermark".into());
    };
    let date = date.split('/').collect::<Vec<_>>();
    let clock = clock.split(':').collect::<Vec<_>>();
    let ([month, day, year], [hour, minute, second]) = (date.as_slice(), clock.as_slice()) else {
        return Err("Invalid Azure Cosmos DB backup watermark".into());
    };
    let hour = hour.parse::<u8>().ok().filter(|h| (1..=12).contains(h));
    let hour = match (hour, *period) {
        (Some(h), "AM") => h % 12,
        (Some(h), "PM") => h % 12 + 12,
        _ => return Err("Invalid Azure Cosmos DB backup watermark".into()),
    };
    let normalized = format!("{year}-{month:0>2}-{day:0>2}T{hour:02}:{minute}:{second}Z");
    point_time(&normalized)?;
    Ok(normalized)
}
