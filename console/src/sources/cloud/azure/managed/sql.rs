use super::*;

pub(super) fn backup_name(name: &str) -> bool {
    let parts = name.split(';').collect::<Vec<_>>();
    match parts.as_slice() {
        [id, ticks] | [id, ticks, "Hot"] => uuid(id) && digits(ticks, 18),
        _ => false,
    }
}

fn server(t: &Target) -> Res<&SqlServer> {
    t.sql_server
        .as_ref()
        .ok_or_else(|| "Azure SQL server is missing".into())
}

impl Azure {
    pub(super) fn live_sql_database(&self, cli: &dyn Runner, t: &Target) -> Res<Value> {
        let id = self.target_id(t);
        let row = self.arm_call(cli, "get", &id, SQL_API, None)?;
        let props = &row["properties"];
        let tier = row["sku"]["tier"]
            .as_str()
            .or_else(|| props["currentSku"]["tier"].as_str());
        if !equals(&row["id"], &id)
            || !equals(&row["type"], SQL_DATABASE)
            || !equals(&row["name"], &t.name)
            || !same_region(&row["location"], &self.region)
            || !equals(&props["databaseId"], &t.identity)
            || props["status"] != "Online"
            || !matches!(
                tier,
                Some(
                    "Basic"
                        | "Standard"
                        | "Premium"
                        | "GeneralPurpose"
                        | "BusinessCritical"
                        | "Hyperscale"
                )
            )
        {
            return Err("Azure SQL database identity, region, tier or state differs".into());
        }
        point_time(required(props, "creationDate")?)?;
        Ok(row)
    }

    fn sql_backup_list(&self, t: &Target) -> Res<String> {
        let server = &server(t)?.name;
        Ok(self.id(
            &t.resource_group,
            "Microsoft.Sql/locations",
            &format!(
                "{}/longTermRetentionServers/{server}/longTermRetentionDatabases/{}/longTermRetentionBackups",
                self.region, t.name
            ),
        ))
    }

    pub(super) fn choose_sql_point(&self, cli: &dyn Runner, t: &Target) -> Res<Point> {
        let source = self.live_sql_database(cli, t)?;
        let names = &server(t)?.backup_names;
        let list = self.sql_backup_list(t)?;
        let mut url = format!("{ARM_ORIGIN}{list}?api-version={SQL_API}&databaseState=Live");
        let mut visited = BTreeSet::new();
        let mut backup_ids = BTreeSet::new();
        let mut chosen: Option<(ProviderTime, Point)> = None;
        for _ in 0..MAX_BACKUP_PAGES {
            if !visited.insert(url.clone()) {
                return Err("Azure SQL backup list repeats a continuation".into());
            }
            let response = self.arm_request(cli, "get", &url, None)?;
            for row in response["value"]
                .as_array()
                .ok_or("Invalid Azure SQL backup list")?
            {
                if !row["name"]
                    .as_str()
                    .is_some_and(|name| names.contains(name))
                {
                    continue;
                }
                if let Some(point) = self.sql_point(t, &source, row, &list, cli.now())? {
                    let at = point_time(&point.captured_at)?;
                    if !backup_ids.insert(point.locator.clone()) {
                        return Err("Azure SQL backup list contains a duplicate point".into());
                    }
                    if chosen.as_ref().is_none_or(|(current, previous)| {
                        (at, &point.locator) > (*current, &previous.locator)
                    }) {
                        chosen = Some((at, point));
                    }
                }
            }
            if response["nextLink"].is_null() {
                let (_, point) = chosen.ok_or(
                    "Azure SQL has no readable approved long-term backup for this database generation",
                )?;
                return self.read_sql_point(cli, t, &point);
            }
            url = arm_list_page(&response["nextLink"], &list, SQL_API)?.into();
        }
        Err("Azure SQL backup list exceeds the page limit".into())
    }

    pub(super) fn read_sql_point(&self, cli: &dyn Runner, t: &Target, point: &Point) -> Res<Point> {
        let list = self.sql_backup_list(t)?;
        let (prefix, name) = point
            .locator
            .rsplit_once('/')
            .ok_or("Invalid Azure SQL backup locator")?;
        if prefix != list || !server(t)?.backup_names.contains(name) {
            return Err(
                "Azure SQL backup locator is outside the approved database backup list".into(),
            );
        }
        let source = self.live_sql_database(cli, t)?;
        let row = self.arm_call(cli, "get", &point.locator, SQL_API, None)?;
        let read = self
            .sql_point(t, &source, &row, &list, cli.now())?
            .ok_or("Azure SQL backup is expired, archived or from another database generation")?;
        if read.locator != point.locator
            || read.identity != point.identity
            || point_time(&read.captured_at)? != point_time(&point.captured_at)?
        {
            return Err("Azure SQL backup differs from the pinned point".into());
        }
        let after = self.live_sql_database(cli, t)?;
        if source["properties"]["creationDate"] != after["properties"]["creationDate"] {
            return Err("Azure SQL database changed during the recovery check".into());
        }
        Ok(read)
    }

    fn sql_point(
        &self,
        t: &Target,
        source: &Value,
        row: &Value,
        list: &str,
        now: i64,
    ) -> Res<Option<Point>> {
        let p = &row["properties"];
        let server = &server(t)?.name;
        let name = required(row, "name")?;
        let id = format!("{list}/{name}");
        if !equals(&row["id"], &id)
            || !equals(&row["type"], SQL_BACKUP)
            || !equals(&p["databaseName"], &t.name)
            || !equals(&p["serverName"], server)
        {
            return Err("Azure SQL backup identity escaped the configured database".into());
        }
        if p["backupStorageAccessTier"] != "Hot" || !p["databaseDeletionTime"].is_null() {
            return Ok(None);
        }
        let captured_at = required(p, "backupTime")?;
        let at = point_time(captured_at)?;
        let created = point_time(required(&source["properties"], "creationDate")?)?;
        let server_created = point_time(required(p, "serverCreateTime")?)?;
        if at.0 <= 0 || at.0 > now {
            return Err("Azure SQL backup timestamp is outside the expected range".into());
        }
        // The LTR API presents server and database names, with a deletion time
        // for retired databases. A backup must postdate the pinned live database.
        if at <= created || created < server_created {
            return Ok(None);
        }
        if !p["backupExpirationTime"].is_null()
            && point_time(required(p, "backupExpirationTime")?)? <= (now, 0)
        {
            return Ok(None);
        }
        Ok(Some(Point {
            locator: id,
            identity: format!("{}/{name}", t.identity),
            captured_at: captured_at.into(),
        }))
    }
}
