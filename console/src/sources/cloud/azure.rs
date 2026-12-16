pub(super) mod files;
mod managed;
mod vm;

use super::*;
use serde_json::json;
use std::collections::BTreeSet;

const POSTGRES: &str = "Microsoft.DBforPostgreSQL/flexibleServers";
const VM: &str = "Microsoft.Compute/virtualMachines";
const PSQL_API: &str = "2025-08-01";
const NETWORK_API: &str = "2024-05-01";
const ARM_ORIGIN: &str = "https://management.azure.com";
const MAX_BACKUP_PAGES: usize = 32;
const VM_API: &str = "2025-04-01";
const RESTORE_TAG: &str = "airgap-restore";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Azure {
    auth_home: String,
    tenant: String,
    subscription: String,
    region: String,
    targets: Vec<Target>,
    postgres_restore: Option<PostgresRestore>,
    vm_restore: Option<VmRestore>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    kind: Kind,
    resource_group: String,
    name: String,
    identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage_account: Option<files::StorageAccount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_server: Option<managed::SqlServer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cosmos_account: Option<managed::CosmosAccount>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Postgres,
    Vm,
    FileShare,
    SqlDatabase,
    CosmosContainer,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PostgresRestore {
    resource_group: String,
    subnet_id: String,
    private_dns_zone_id: String,
    prefix: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmRestore {
    resource_group: String,
    subnet_id: String,
    security_group_id: String,
    prefix: String,
}

impl Kind {
    fn api(self) -> &'static str {
        match self {
            Self::Postgres => PSQL_API,
            Self::Vm => VM_API,
            Self::FileShare => files::API,
            Self::SqlDatabase => managed::SQL_API,
            Self::CosmosContainer => managed::COSMOS_API,
        }
    }

    fn managed(self) -> bool {
        matches!(self, Self::SqlDatabase | Self::CosmosContainer)
    }
}

impl Cloud for Azure {
    fn check(&self) -> Res<()> {
        if !home(&self.auth_home)
            || !uuid(&self.tenant)
            || !uuid(&self.subscription)
            || !label(&self.region, 32)
            || self.targets.is_empty()
            || self.targets.len() > 256
        {
            return Err("Invalid Azure connection scope or profile".into());
        }
        let mut ids = BTreeSet::new();
        for target in &self.targets {
            let valid = match target.kind {
                Kind::Postgres => {
                    target.storage_account.is_none()
                        && label(&target.name, 63)
                        && target.name.len() >= 3
                        && !target.name.contains("--")
                        && timestamp(&target.identity).is_ok()
                }
                Kind::Vm => {
                    target.storage_account.is_none()
                        && token(&target.name, 64, b"_.-")
                        && uuid(&target.identity)
                }
                Kind::FileShare => files::valid_target(target),
                Kind::SqlDatabase | Kind::CosmosContainer => managed::valid_target(target),
            };
            if !valid
                || (!target.kind.managed()
                    && (target.sql_server.is_some() || target.cosmos_account.is_some()))
                || !resource_group(&target.resource_group)
                || !ids.insert(self.target_key(target))
            {
                return Err("Invalid or duplicate Azure target".into());
            }
        }
        if self.postgres_restore.as_ref().is_some_and(|r| {
            !resource_group(&r.resource_group)
                || !label(&r.prefix, 28)
                || !self.subnet(&r.subnet_id)
                || !self.arm(
                    &r.private_dns_zone_id,
                    "Microsoft.Network/privateDnsZones",
                    "",
                )
        }) || self.vm_restore.as_ref().is_some_and(|r| {
            !resource_group(&r.resource_group)
                || !label(&r.prefix, 28)
                || !self.subnet(&r.subnet_id)
                || !self.arm(
                    &r.security_group_id,
                    "Microsoft.Network/networkSecurityGroups",
                    "",
                )
        }) {
            return Err("Invalid Azure private restore network binding".into());
        }
        Ok(())
    }

    fn scope(&self) -> String {
        format!(
            "azure:{}:{}:{}",
            self.tenant.to_ascii_lowercase(),
            self.subscription.to_ascii_lowercase(),
            self.region
        )
    }

    fn restore_label(&self, object: &Object) -> Option<String> {
        let target = self.target(object).ok()?;
        let group = match target.kind {
            Kind::Postgres => &self.postgres_restore.as_ref()?.resource_group,
            Kind::Vm => &self.vm_restore.as_ref()?.resource_group,
            Kind::FileShare | Kind::SqlDatabase | Kind::CosmosContainer => return None,
        };
        Some(format!(
            "Azure {}, {group}, private virtual network",
            self.region
        ))
    }

    fn authenticate(&self, cli: &dyn Runner) -> Res<()> {
        let row = self.run(cli, &["account", "show"])?;
        if !equals(&row["tenantId"], &self.tenant)
            || !equals(&row["id"], &self.subscription)
            || row["state"] != "Enabled"
            || row["environmentName"] != "AzureCloud"
        {
            return Err("Azure CLI tenant or subscription differs from the connection".into());
        }
        Ok(())
    }

    fn objects(&self, cli: &dyn Runner) -> Res<Vec<Object>> {
        super::inventory(
            &self.targets,
            |target| self.object(target),
            |target| {
                let row = self.live(cli, target)?;
                let mut object = self.object(target);
                let properties = &row["properties"];
                object.state = Some(match target.kind {
                    Kind::Postgres => required(properties, "state")?.into(),
                    Kind::Vm => required(properties, "provisioningState")?.into(),
                    Kind::FileShare | Kind::SqlDatabase | Kind::CosmosContainer => {
                        "available".into()
                    }
                });
                Ok(object)
            },
        )
    }

    fn confirm(&self, cli: &dyn Runner, object: &Object) -> Res<()> {
        let target = self.target(object)?;
        let live = self.live(cli, target)?;
        match target.kind {
            Kind::Postgres if live["properties"]["state"] == "Ready" => Ok(()),
            Kind::Postgres => Err("Azure Flexible Server is not ready for backup".into()),
            Kind::Vm => self.vm_disks(cli, target, &live).map(|_| ()),
            Kind::FileShare | Kind::SqlDatabase | Kind::CosmosContainer => Ok(()),
        }
    }

    fn capture(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        match target.kind {
            Kind::Vm => return self.capture_vm(cli, target, name),
            Kind::FileShare => return self.capture_file_share(cli, target, name),
            Kind::SqlDatabase | Kind::CosmosContainer => {
                return self.capture_managed(cli, target, name);
            }
            Kind::Postgres => {}
        }
        let id = self.backup_id(target, name);
        ensure(
            cli,
            || self.pg_backups(cli, target, name),
            || self.arm_call(cli, "put", &id, PSQL_API, None),
            |row| self.pg_ready(row, &id, name),
        )?;
        self.points(cli, object, name)
    }

    fn points(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        match target.kind {
            Kind::Vm => {
                return self.vm_snapshots(cli, target, name).map(|snapshots| {
                    snapshots
                        .into_iter()
                        .map(|snapshot| snapshot.point)
                        .collect()
                });
            }
            Kind::FileShare => return self.file_share_points(cli, target, name),
            Kind::SqlDatabase | Kind::CosmosContainer => {
                let point = self
                    .saved_managed(cli, name)?
                    .ok_or("Azure managed database point is missing")?;
                return self.read_managed(cli, target, &point).map(|p| vec![p]);
            }
            Kind::Postgres => {}
        }
        self.live(cli, target)?;
        let id = self.backup_id(target, name);
        let row = self
            .pg_backups(cli, target, name)?
            .ok_or("Azure Flexible Server backup is missing")?;
        if !self.pg_ready(&row, &id, name)? {
            return Err("Azure Flexible Server backup has not completed".into());
        }
        let at = timestamp(required(&row["properties"], "completedTime")?)?;
        Ok(vec![Point {
            locator: id,
            identity: at.into(),
            captured_at: at.into(),
        }])
    }

    fn readback(&self, cli: &dyn Runner, object: &Object, receipt: &Receipt) -> Res<Vec<Point>> {
        let target = self.target(object)?;
        if !target.kind.managed() {
            return self.points(cli, object, &receipt.name);
        }
        let [point] = receipt.points.as_slice() else {
            return Err("Azure managed database receipt requires one recovery point".into());
        };
        self.read_managed(cli, target, point).map(|p| vec![p])
    }

    fn recover(
        &self,
        cli: &dyn Runner,
        object: &Object,
        receipt: &Receipt,
        destination_name: &str,
        marker: &str,
    ) -> Res<String> {
        let target = self.target(object)?;
        match target.kind {
            Kind::Vm => return self.recover_vm(cli, target, receipt, destination_name, marker),
            Kind::FileShare => {
                return Err("Recover Azure Files snapshots from a private client".into());
            }
            Kind::SqlDatabase | Kind::CosmosContainer => {
                return Err("Restore the verified recovery point in the Azure portal".into());
            }
            Kind::Postgres => {}
        }
        let recovery = self
            .postgres_restore
            .as_ref()
            .ok_or("Azure Flexible Server restore network is not configured")?;
        destination(destination_name, &target.name, &recovery.prefix)?;
        if destination_name.contains("--") {
            return Err("Invalid Azure Flexible Server restore name".into());
        }
        let source = self.live(cli, target)?;
        let network = &source["properties"]["network"];
        let source_subnet = required(network, "delegatedSubnetResourceId")
            .map_err(|_| "Azure Flexible Server restore requires a private source server")?;
        if network["publicNetworkAccess"] != "Disabled"
            || !self.subnet(source_subnet)
            || vnet(source_subnet).eq_ignore_ascii_case(vnet(&recovery.subnet_id))
        {
            return Err(
                "Azure Flexible Server restore requires a distinct private virtual network".into(),
            );
        }
        self.postgres_recovery_subnet(cli, &recovery.subnet_id)?;
        let source_id = self.target_id(target);
        let id = self.id(&recovery.resource_group, POSTGRES, destination_name);
        let at = &receipt.points[0].captured_at;
        let body = json!({
            "location": self.region,
            "tags": { RESTORE_TAG: marker },
            "properties": {
                "createMode": "PointInTimeRestore",
                "pointInTimeUTC": at,
                "sourceServerResourceId": source_id,
                "network": {
                    "publicNetworkAccess": "Disabled",
                    "delegatedSubnetResourceId": recovery.subnet_id,
                    "privateDnsZoneArmResourceId": recovery.private_dns_zone_id
                }
            }
        });
        ensure(
            cli,
            || {
                self.exact(
                    cli,
                    &recovery.resource_group,
                    POSTGRES,
                    destination_name,
                    PSQL_API,
                )
            },
            || self.arm_call(cli, "put", &id, PSQL_API, Some(&body)),
            |row| {
                self.restore_owner(row, &id, marker)?;
                let properties = &row["properties"];
                let done = state(
                    required(properties, "state")?,
                    "Ready",
                    &["Creating", "Updating", "Starting"],
                )?;
                if done
                    && (properties["network"]["publicNetworkAccess"] != "Disabled"
                        || !equals(
                            &properties["network"]["delegatedSubnetResourceId"],
                            &recovery.subnet_id,
                        )
                        || !equals(
                            &properties["network"]["privateDnsZoneArmResourceId"],
                            &recovery.private_dns_zone_id,
                        ))
                {
                    return Err(
                        "Restored Azure database differs from the configured private network"
                            .into(),
                    );
                }
                Ok(done)
            },
        )?;
        Ok(id)
    }
}

impl Azure {
    pub(super) fn records_existing(&self, object: &Object) -> bool {
        self.target(object)
            .is_ok_and(|target| target.kind.managed())
    }

    fn run(&self, cli: &dyn Runner, command: &[&str]) -> Res<Value> {
        let mut args = command.to_vec();
        args.extend([
            "--subscription",
            &self.subscription,
            "--only-show-errors",
            "--output",
            "json",
        ]);
        cli.run("az", &self.auth_home, &args)
    }

    fn target(&self, object: &Object) -> Res<&Target> {
        self.targets
            .iter()
            .find(|t| matches_object(&self.object(t), object))
            .ok_or_else(|| "Azure object is outside the configured target list".into())
    }

    fn object(&self, t: &Target) -> Object {
        let kind = match t.kind {
            Kind::Postgres | Kind::SqlDatabase | Kind::CosmosContainer => "database",
            Kind::Vm => "vm",
            Kind::FileShare => "share",
        };
        let (name, identity) = match (&t.storage_account, &t.sql_server, &t.cosmos_account) {
            (_, Some(server), _) => (format!("{}/{}", server.name, t.name), t.identity.clone()),
            (_, _, Some(account)) => (
                format!("{}/{}/{}", account.name, account.database, t.name),
                format!(
                    "{}/{}/{}",
                    account.instance_id, account.database_rid, t.identity
                ),
            ),
            (Some(account), _, _) => (
                t.name.clone(),
                format!("{}/{}", account.identity, t.identity),
            ),
            _ => (t.name.clone(), t.identity.clone()),
        };
        object(&self.scope(), &self.target_key(t), kind, &name, &identity)
    }

    fn id(&self, rg: &str, resource: &str, name: &str) -> String {
        format!(
            "/subscriptions/{}/resourceGroups/{rg}/providers/{resource}/{name}",
            self.subscription
        )
    }

    fn target_id(&self, t: &Target) -> String {
        match t.kind {
            Kind::Postgres => self.id(&t.resource_group, POSTGRES, &t.name),
            Kind::Vm => self.id(&t.resource_group, VM, &t.name),
            Kind::FileShare => format!("{}/{}", self.file_share_list(t), t.name),
            Kind::SqlDatabase => self.sql_database_id(t),
            Kind::CosmosContainer => {
                format!("{}/containers/{}", self.cosmos_database_id(t), t.name)
            }
        }
    }

    fn target_key(&self, t: &Target) -> String {
        if let Some(account) = &t.cosmos_account {
            // Cosmos data-plane names are case-sensitive inside the ARM account.
            return format!(
                "{}/sqlDatabases/{}/containers/{}",
                self.id(&t.resource_group, managed::COSMOS_ACCOUNT, &account.name)
                    .to_ascii_lowercase(),
                account.database,
                t.name
            );
        }
        self.target_id(t).to_ascii_lowercase()
    }

    fn backup_id(&self, t: &Target, name: &str) -> String {
        format!("{}/backups/{name}", self.target_id(t))
    }

    fn arm(&self, id: &str, resource: &str, child: &str) -> bool {
        let Some(parts) = id
            .strip_prefix('/')
            .map(|s| s.split('/').collect::<Vec<_>>())
        else {
            return false;
        };
        let Some((namespace, kind)) = resource.split_once('/') else {
            return false;
        };
        (parts.len() == if child.is_empty() { 8 } else { 10 })
            && parts[0].eq_ignore_ascii_case("subscriptions")
            && parts[1].eq_ignore_ascii_case(&self.subscription)
            && parts[2].eq_ignore_ascii_case("resourceGroups")
            && resource_group(parts[3])
            && parts[4].eq_ignore_ascii_case("providers")
            && parts[5].eq_ignore_ascii_case(namespace)
            && parts[6].eq_ignore_ascii_case(kind)
            && token(parts[7], 128, b"_.-")
            && (child.is_empty()
                || (parts[8].eq_ignore_ascii_case(child) && token(parts[9], 128, b"_.-")))
    }

    fn subnet(&self, id: &str) -> bool {
        self.arm(id, "Microsoft.Network/virtualNetworks", "subnets")
    }

    fn arm_call(
        &self,
        cli: &dyn Runner,
        method: &str,
        id: &str,
        api: &str,
        body: Option<&Value>,
    ) -> Res<Value> {
        let url = format!("{ARM_ORIGIN}{id}?api-version={api}");
        self.arm_request(cli, method, &url, body)
    }

    fn arm_request(
        &self,
        cli: &dyn Runner,
        method: &str,
        url: &str,
        body: Option<&Value>,
    ) -> Res<Value> {
        let mut command = vec!["rest", "--method", method, "--url", url];
        if method == "put" {
            command.extend(["--headers", "If-None-Match=*"]);
        }
        let data = body.map(Value::to_string);
        if let Some(data) = &data {
            command.extend(["--body", data]);
        }
        self.run(cli, &command)
    }

    fn exact(
        &self,
        cli: &dyn Runner,
        rg: &str,
        kind: &str,
        name: &str,
        api: &str,
    ) -> Res<Option<Value>> {
        let listed = self.run(
            cli,
            &[
                "resource",
                "list",
                "--resource-group",
                rg,
                "--resource-type",
                kind,
                "--name",
                name,
            ],
        )?;
        let Some(row) = one(&listed)? else {
            return Ok(None);
        };
        let id = self.id(rg, kind, name);
        if !equals(&row["id"], &id) {
            return Err("Azure resource lookup escaped the configured scope".into());
        }
        self.arm_call(cli, "get", &id, api, None).map(Some)
    }

    fn live(&self, cli: &dyn Runner, t: &Target) -> Res<Value> {
        if t.kind.managed() {
            return self.live_managed(cli, t);
        }
        if t.kind == Kind::FileShare {
            self.confirm_storage_account(cli, t)?;
        }
        let id = self.target_id(t);
        let row = self.arm_call(cli, "get", &id, t.kind.api(), None)?;
        if t.kind == Kind::FileShare {
            return self.confirm_file_share(t, &id, row);
        }
        let identity = match t.kind {
            Kind::Postgres | Kind::FileShare => &row["systemData"]["createdAt"],
            Kind::Vm => &row["properties"]["vmId"],
            Kind::SqlDatabase | Kind::CosmosContainer => {
                unreachable!("managed identity checked above")
            }
        };
        if !equals(&row["id"], &id)
            || !equals(&row["location"], &self.region)
            || !equals(identity, &t.identity)
        {
            return Err("Azure resource identity or region differs from the connection".into());
        }
        Ok(row)
    }

    fn restore_owner(&self, row: &Value, id: &str, marker: &str) -> Res<()> {
        if !equals(&row["id"], id)
            || !equals(&row["location"], &self.region)
            || row["tags"][RESTORE_TAG] != marker
        {
            return Err("Azure restore name belongs to an unrelated resource".into());
        }
        Ok(())
    }

    fn postgres_recovery_subnet(&self, cli: &dyn Runner, subnet: &str) -> Res<()> {
        let network_id = vnet(subnet);
        let network = self.arm_call(cli, "get", network_id, NETWORK_API, None)?;
        if !equals(&network["id"], network_id) || !equals(&network["location"], &self.region) {
            return Err("Azure recovery virtual network is outside the configured region".into());
        }
        let row = self.arm_call(cli, "get", subnet, NETWORK_API, None)?;
        let props = &row["properties"];
        let delegation = one(&props["delegations"])?;
        if !equals(&row["id"], subnet)
            || props["provisioningState"] != "Succeeded"
            || !delegation.is_some_and(|d| equals(&d["properties"]["serviceName"], POSTGRES))
        {
            return Err("Azure recovery subnet must be delegated to Flexible Server".into());
        }
        Ok(())
    }

    fn pg_backups(&self, cli: &dyn Runner, t: &Target, name: &str) -> Res<Option<Value>> {
        let list = format!("{}/backups", self.target_id(t));
        let mut url = format!("{ARM_ORIGIN}{list}?api-version={PSQL_API}");
        let mut visited = BTreeSet::new();
        let mut found = None;
        for _ in 0..MAX_BACKUP_PAGES {
            if !visited.insert(url.clone()) {
                return Err("Azure backup list repeats a continuation".into());
            }
            let response = self.arm_request(cli, "get", &url, None)?;
            for row in response["value"]
                .as_array()
                .ok_or("Invalid Azure backup list")?
            {
                if row["name"] == name && found.replace(row.clone()).is_some() {
                    return Err("Azure returned duplicate on-demand backups".into());
                }
            }
            if response["nextLink"].is_null() {
                return Ok(found);
            }
            let next = arm_list_page(&response["nextLink"], &list, PSQL_API)?;
            url = next.into();
        }
        Err("Azure backup list exceeds the exact lookup page limit".into())
    }

    fn pg_ready(&self, row: &Value, id: &str, name: &str) -> Res<bool> {
        if !equals(&row["id"], id) || row["name"] != name {
            return Err("Azure Flexible Server backup identity differs".into());
        }
        let p = &row["properties"];
        if p["completedTime"].is_null() {
            return Ok(false);
        }
        if p["backupType"] != "Customer On-Demand" || p["source"] != "Customer Initiated" {
            return Err("Azure backup was not an on-demand full backup".into());
        }
        timestamp(required(p, "completedTime")?)?;
        Ok(true)
    }
}

pub(super) use managed::recovery_hint;

fn arm_list_page<'a>(value: &'a Value, list: &str, api: &str) -> Res<&'a str> {
    let next = value
        .as_str()
        .filter(|s| s.len() <= 8_192 && s.bytes().all(|b| b.is_ascii_graphic() && b != b'#'))
        .ok_or("Invalid Azure resource list continuation")?;
    let (path, query) = next
        .strip_prefix(ARM_ORIGIN)
        .and_then(|suffix| suffix.split_once('?'))
        .ok_or("Azure resource list continuation is outside the configured scope")?;
    let mut versions = query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("api-version="));
    if !path.eq_ignore_ascii_case(list) || versions.next() != Some(api) || versions.next().is_some()
    {
        return Err("Azure resource list continuation is outside the configured scope".into());
    }
    Ok(next)
}

fn equals(value: &Value, expected: &str) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
}

fn resource_group(value: &str) -> bool {
    token(value, 90, b"_.-") && !value.ends_with('.')
}

fn vnet(subnet: &str) -> &str {
    subnet.rsplitn(3, '/').nth(2).unwrap_or("")
}
