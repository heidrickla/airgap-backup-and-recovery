use super::*;

mod cosmos;
mod sql;
#[cfg(test)]
mod tests;

pub(super) const SQL_API: &str = "2025-01-01";
pub(super) const COSMOS_API: &str = "2025-10-15";
const SQL_SERVER: &str = "Microsoft.Sql/servers";
const SQL_DATABASE: &str = "Microsoft.Sql/servers/databases";
const SQL_BACKUP: &str = "Microsoft.Sql/locations/longTermRetentionServers/longTermRetentionDatabases/longTermRetentionBackups";
pub(super) const COSMOS_ACCOUNT: &str = "Microsoft.DocumentDB/databaseAccounts";
const COSMOS_DATABASE: &str = "Microsoft.DocumentDB/databaseAccounts/sqlDatabases";
const COSMOS_CONTAINER: &str = "Microsoft.DocumentDB/databaseAccounts/sqlDatabases/sqlContainers";
const RESTORABLE_COSMOS: &str = "Microsoft.DocumentDB/locations/restorableDatabaseAccounts";
const AZURE_MANAGED: &str = "azure-managed";
type ProviderTime = (i64, u32);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SqlServer {
    pub(super) name: String,
    backup_names: BTreeSet<String>,
    max_point_age_hours: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CosmosAccount {
    pub(super) name: String,
    pub(super) instance_id: String,
    pub(super) database: String,
    pub(super) database_rid: String,
    max_point_age_hours: u32,
}

pub(super) fn valid_target(t: &Target) -> bool {
    t.storage_account.is_none()
        && match (t.kind, &t.sql_server, &t.cosmos_account) {
            (Kind::SqlDatabase, Some(server), None) => {
                sql_names(&server.name, &t.name)
                    && uuid(&t.identity)
                    && (1..=256).contains(&server.backup_names.len())
                    && server
                        .backup_names
                        .iter()
                        .all(|name| sql::backup_name(name))
                    && server.max_point_age_hours > 0
            }
            (Kind::CosmosContainer, None, Some(account)) => {
                (3..=50).contains(&account.name.len())
                    && label(&account.name, 50)
                    && !account.name.contains("--")
                    && uuid(&account.instance_id)
                    && token(&account.database, 128, b"_.-")
                    && rid(&account.database_rid)
                    && token(&t.name, 128, b"_.-")
                    && rid(&t.identity)
                    && account.max_point_age_hours > 0
            }
            _ => false,
        }
}

fn sql_names(server: &str, database: &str) -> bool {
    label(server, 63) && token(database, 128, b"_.-") && !database.eq_ignore_ascii_case("master")
}

fn rid(value: &str) -> bool {
    let body = value.trim_end_matches('=');
    (4..=32).contains(&value.len())
        && value.len().is_multiple_of(4)
        && value.len() - body.len() <= 2
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_+/".contains(&b))
}

fn point_time(value: &str) -> Res<ProviderTime> {
    let seconds = crate::timefmt::provider_time(value).ok_or("Invalid Azure recovery timestamp")?;
    let fraction = value[19..]
        .strip_prefix('.')
        .unwrap_or("")
        .bytes()
        .take_while(u8::is_ascii_digit)
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0, |n, digit| n * 10 + u32::from(digit - b'0'));
    Ok((seconds, fraction))
}

// Encode only query values from an already validated receipt or enrollment.
fn query_value(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(encoded, "%{byte:02X}").expect("encoding to a string cannot fail");
        }
    }
    encoded
}

fn same_region(value: &Value, region: &str) -> bool {
    value.as_str().is_some_and(|s| {
        s.len() <= 64
            && s.bytes()
                .filter(|&byte| byte != b' ')
                .map(|byte| byte.to_ascii_lowercase())
                .eq(region.bytes())
    })
}

impl Azure {
    pub(super) fn sql_database_id(&self, t: &Target) -> String {
        let server = t.sql_server.as_ref().map_or("", |s| &s.name);
        format!(
            "{}/databases/{}",
            self.id(&t.resource_group, SQL_SERVER, server),
            t.name
        )
    }

    pub(super) fn cosmos_database_id(&self, t: &Target) -> String {
        let Some(account) = &t.cosmos_account else {
            return String::new();
        };
        format!(
            "{}/sqlDatabases/{}",
            self.id(&t.resource_group, COSMOS_ACCOUNT, &account.name),
            account.database
        )
    }

    pub(super) fn live_managed(&self, cli: &dyn Runner, t: &Target) -> Res<Value> {
        match t.kind {
            Kind::SqlDatabase => self.live_sql_database(cli, t),
            Kind::CosmosContainer => self.live_cosmos_container(cli, t),
            _ => Err("Invalid Azure managed database target".into()),
        }
    }

    pub(super) fn saved_managed(&self, cli: &dyn Runner, request: &str) -> Res<Option<Point>> {
        cli.attempt(AZURE_MANAGED, request)
            .bound_identity()?
            .map(|s| {
                serde_json::from_str(&s).map_err(|_| "Invalid pinned Azure recovery point".into())
            })
            .transpose()
    }

    pub(super) fn capture_managed(
        &self,
        cli: &dyn Runner,
        t: &Target,
        request: &str,
    ) -> Res<Vec<Point>> {
        let (point, max_age) = match (&t.sql_server, &t.cosmos_account) {
            (Some(server), None) => {
                let point = match self.saved_managed(cli, request)? {
                    Some(point) => self.read_sql_point(cli, t, &point)?,
                    None => self.choose_sql_point(cli, t)?,
                };
                (point, server.max_point_age_hours)
            }
            (None, Some(account)) => {
                let saved = self.saved_managed(cli, request)?;
                (
                    self.cosmos_point(cli, t, saved.as_ref())?,
                    account.max_point_age_hours,
                )
            }
            _ => return Err("Invalid Azure managed database target".into()),
        };
        if point_time(&point.captured_at)? < (cli.now() - i64::from(max_age) * 3_600, 0) {
            return Err("Azure recovery point is older than the configured maximum age".into());
        }
        let encoded =
            serde_json::to_string(&point).map_err(|_| "Cannot encode the pinned Azure point")?;
        cli.attempt(AZURE_MANAGED, request).bind(&encoded)?;
        Ok(vec![point])
    }

    pub(super) fn read_managed(&self, cli: &dyn Runner, t: &Target, point: &Point) -> Res<Point> {
        match t.kind {
            Kind::SqlDatabase => self.read_sql_point(cli, t, point),
            Kind::CosmosContainer => self.cosmos_point(cli, t, Some(point)),
            _ => Err("Invalid Azure managed database target".into()),
        }
    }
}

pub(in crate::sources::cloud) fn recovery_hint(
    scope: &str,
    locator: &str,
    captured_at: &str,
) -> Option<RecoveryHint> {
    let scope = scope.split(':').collect::<Vec<_>>();
    let ["azure", tenant, subscription, region] = scope.as_slice() else {
        return None;
    };
    if !uuid(tenant)
        || !uuid(subscription)
        || !label(region, 32)
        || point_time(captured_at).is_err()
    {
        return None;
    }
    let segments = locator.split('/').collect::<Vec<_>>();
    match segments.as_slice() {
        [
            "",
            "subscriptions",
            sub,
            "resourceGroups",
            rg,
            "providers",
            "Microsoft.Sql",
            "locations",
            location,
            "longTermRetentionServers",
            server,
            "longTermRetentionDatabases",
            database,
            "longTermRetentionBackups",
            backup_name,
        ] if sub.eq_ignore_ascii_case(subscription)
            && location == region
            && resource_group(rg)
            && sql_names(server, database)
            && sql::backup_name(backup_name) =>
        {
            Some(RecoveryHint::AzureSql {
                region: (*region).into(),
                server: (*server).into(),
                database: (*database).into(),
                backup_name: (*backup_name).into(),
            })
        }
        [
            "",
            "subscriptions",
            sub,
            "providers",
            "Microsoft.DocumentDB",
            "locations",
            location,
            "restorableDatabaseAccounts",
            instance_id,
        ] if sub.eq_ignore_ascii_case(subscription) && location == region && uuid(instance_id) => {
            Some(RecoveryHint::Cosmos {
                region: (*region).into(),
                instance_id: (*instance_id).into(),
                restore_time: captured_at.into(),
            })
        }
        _ => None,
    }
}
