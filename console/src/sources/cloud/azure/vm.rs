use super::*;
use std::collections::BTreeMap;

const SNAPSHOT: &str = "Microsoft.Compute/snapshots";
const DISK: &str = "Microsoft.Compute/disks";
const NIC: &str = "Microsoft.Network/networkInterfaces";
const NETWORK_API: &str = "2024-05-01";
const MAX_DISKS: usize = 65;

pub(super) struct Disks {
    entries: BTreeMap<Slot, String>,
    os: String,
    size: String,
    source_network: String,
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Slot {
    Os,
    Data(u64),
}

impl Slot {
    fn parse(value: &str) -> Option<Self> {
        if value == "os" {
            return Some(Self::Os);
        }
        let lun = value.strip_prefix("lun-")?.parse::<u64>().ok()?;
        (lun < 64).then_some(Self::Data(lun))
    }

    fn name(self) -> String {
        match self {
            Self::Os => "os".into(),
            Self::Data(lun) => format!("lun-{lun}"),
        }
    }
}

pub(super) struct SavedDisk {
    slot: Slot,
    os: String,
    size: String,
    source_network: String,
    pub(super) point: Point,
}

impl Azure {
    pub(super) fn vm_disks(&self, cli: &dyn Runner, target: &Target, row: &Value) -> Res<Disks> {
        let p = &row["properties"];
        if p["provisioningState"] != "Succeeded"
            || !row["plan"].is_null()
            || !p["virtualMachineScaleSet"].is_null()
            || !matches!(
                p["securityProfile"]["securityType"].as_str(),
                None | Some("Standard")
            )
        {
            return Err("Azure VM must be a standalone, standard managed-disk VM".into());
        }
        let view = self.arm_call(
            cli,
            "get",
            &format!("{}/instanceView", self.target_id(target)),
            VM_API,
            None,
        )?;
        if !view["statuses"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["code"] == "PowerState/deallocated")
        }) {
            return Err("Deallocate the Azure VM before taking its disk snapshots".into());
        }
        let storage = &p["storageProfile"];
        let os_disk = required(&storage["osDisk"]["managedDisk"], "id")?;
        let os_type = required(&storage["osDisk"], "osType")?;
        let size = required(&p["hardwareProfile"], "vmSize")?;
        if !matches!(os_type, "Linux" | "Windows") || !token(size, 80, b"_.-") {
            return Err("Azure VM storage or machine type is unsupported".into());
        }
        let mut entries = BTreeMap::from([(Slot::Os, os_disk.to_string())]);
        for disk in storage["dataDisks"]
            .as_array()
            .ok_or("Azure VM disk list is incomplete")?
        {
            let lun = disk["lun"]
                .as_u64()
                .filter(|n| *n < 64)
                .ok_or("Invalid Azure disk LUN")?;
            if entries
                .insert(
                    Slot::Data(lun),
                    required(&disk["managedDisk"], "id")?.into(),
                )
                .is_some()
            {
                return Err("Azure VM contains duplicate disk LUNs".into());
            }
        }
        if entries.len() > MAX_DISKS
            || entries.values().any(|id| !self.arm(id, DISK, ""))
            || entries
                .values()
                .map(|id| id.to_ascii_lowercase())
                .collect::<BTreeSet<_>>()
                .len()
                != entries.len()
        {
            return Err("Azure VM managed disk IDs are invalid or outside the subscription".into());
        }
        let nic = one(&p["networkProfile"]["networkInterfaces"])?
            .ok_or("Azure VM requires one network interface")?;
        let source_nic = required(&nic, "id")?;
        if !self.arm(source_nic, NIC, "") {
            return Err("Azure VM network interface is outside the configured subscription".into());
        }
        let nic = self.arm_call(cli, "get", source_nic, NETWORK_API, None)?;
        let ip = one(&nic["properties"]["ipConfigurations"])?
            .ok_or("Azure VM requires one NIC IP configuration")?;
        let subnet = required(&ip["properties"]["subnet"], "id")?;
        if !self.subnet(subnet) {
            return Err("Azure source network is outside the configured subscription".into());
        }
        Ok(Disks {
            entries,
            os: os_type.into(),
            size: size.into(),
            source_network: hash(&[&vnet(subnet).to_ascii_lowercase()]),
        })
    }

    pub(super) fn capture_vm(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Vec<Point>> {
        let disks = self.vm_disks(cli, target, &self.live(cli, target)?)?;
        for (slot, disk) in &disks.entries {
            let slot = slot.name();
            let snapshot = format!("{name}-{slot}");
            let id = self.id(&target.resource_group, SNAPSHOT, &snapshot);
            let body = json!({
                "location": self.region,
                "tags": {
                    "airgap-point": name,
                    "airgap-source": target.identity,
                    "airgap-slot": slot,
                    "airgap-count": disks.entries.len().to_string(),
                    "airgap-os": disks.os,
                    "airgap-size": disks.size,
                    "airgap-source-network": disks.source_network
                },
                "properties": {
                    "creationData": { "createOption": "Copy", "sourceResourceId": disk },
                    "incremental": true,
                    "networkAccessPolicy": "DenyAll",
                    "publicNetworkAccess": "Disabled"
                }
            });
            ensure(
                cli,
                || self.exact(cli, &target.resource_group, SNAPSHOT, &snapshot, VM_API),
                || self.arm_call(cli, "put", &id, VM_API, Some(&body)),
                |row| {
                    if !equals(&row["id"], &id)
                        || !equals(&row["location"], &self.region)
                        || row["tags"] != body["tags"]
                        || !equals(&row["properties"]["creationData"]["sourceResourceId"], disk)
                    {
                        return Err(
                            "Azure snapshot name belongs to another disk or recovery point".into(),
                        );
                    }
                    provisioning(row)
                },
            )?;
        }
        let after = self.vm_disks(cli, target, &self.live(cli, target)?)?;
        if after.entries != disks.entries || after.source_network != disks.source_network {
            return Err("Azure VM disk or network layout changed during backup".into());
        }
        self.vm_snapshots(cli, target, name)
            .map(|items| items.into_iter().map(|s| s.point).collect())
    }

    pub(super) fn vm_snapshots(
        &self,
        cli: &dyn Runner,
        target: &Target,
        name: &str,
    ) -> Res<Vec<SavedDisk>> {
        let scope = self.id(&target.resource_group, SNAPSHOT, "");
        let list = self.arm_call(cli, "get", scope.trim_end_matches('/'), VM_API, None)?;
        if !list["nextLink"].is_null() {
            return Err("Azure snapshot list is incomplete".into());
        }
        let mut snapshots = BTreeMap::new();
        let mut count = None;
        for row in list["value"]
            .as_array()
            .ok_or("Azure snapshot list is invalid")?
        {
            let tags = &row["tags"];
            if tags["airgap-point"] != name {
                continue;
            }
            let slot = Slot::parse(required(tags, "airgap-slot")?)
                .ok_or("Azure snapshot disk slot is invalid")?;
            let id = self.id(
                &target.resource_group,
                SNAPSHOT,
                &format!("{name}-{}", slot.name()),
            );
            let properties = &row["properties"];
            let source_disk = required(&properties["creationData"], "sourceResourceId")?;
            let uid = required(properties, "uniqueId")?;
            let size = required(tags, "airgap-size")?;
            let os = required(tags, "airgap-os")?;
            let source_network = required(tags, "airgap-source-network")?;
            let expected = required(tags, "airgap-count")?
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=MAX_DISKS).contains(n))
                .ok_or("Invalid Azure snapshot disk count")?;
            if !equals(&row["id"], &id)
                || !equals(&row["location"], &self.region)
                || !equals(&tags["airgap-source"], &target.identity)
                || properties["networkAccessPolicy"] != "DenyAll"
                || properties["publicNetworkAccess"] != "Disabled"
                || !self.arm(source_disk, DISK, "")
                || !uuid(uid)
                || !token(size, 80, b"_.-")
                || !matches!(os, "Linux" | "Windows")
                || !hex(source_network, 64)
                || !provisioning(row)?
                || count.is_some_and(|n| n != expected)
            {
                return Err("Azure snapshot lineage, access policy, or disk set differs".into());
            }
            count = Some(expected);
            let details = hash(&[uid, source_disk, &slot.name(), size, os, source_network]);
            let saved = SavedDisk {
                slot,
                size: size.into(),
                os: os.into(),
                source_network: source_network.into(),
                point: Point {
                    locator: id,
                    identity: format!("{uid}:{details}"),
                    captured_at: timestamp(required(properties, "timeCreated")?)?.into(),
                },
            };
            if snapshots.insert(slot, saved).is_some() {
                return Err("Azure snapshot set contains a duplicate disk".into());
            }
        }
        let boot = snapshots
            .get(&Slot::Os)
            .ok_or("Azure OS disk snapshot is missing")?;
        if count != Some(snapshots.len())
            || snapshots.values().any(|s| {
                s.size != boot.size || s.os != boot.os || s.source_network != boot.source_network
            })
        {
            return Err("Azure VM snapshot set is incomplete or inconsistent".into());
        }
        Ok(snapshots.into_values().collect())
    }

    pub(super) fn recover_vm(
        &self,
        cli: &dyn Runner,
        target: &Target,
        receipt: &Receipt,
        name: &str,
        marker: &str,
    ) -> Res<String> {
        let recovery = self
            .vm_restore
            .as_ref()
            .ok_or("Azure VM restore network is not configured")?;
        destination(name, &target.name.to_ascii_lowercase(), &recovery.prefix)?;
        if name.len() > 50 {
            return Err("Azure VM restore name is too long for its associated disks".into());
        }
        let group = &recovery.resource_group;
        let saved = self.vm_snapshots(cli, target, &receipt.name)?;
        if !saved
            .iter()
            .map(|disk| &disk.point)
            .eq(receipt.points.iter())
        {
            return Err("Azure disk snapshots changed before restore".into());
        }
        let boot = saved.first().ok_or("Azure OS disk snapshot is missing")?;
        if hash(&[&vnet(&recovery.subnet_id).to_ascii_lowercase()]) == boot.source_network {
            return Err("Azure VM restore requires a distinct private virtual network".into());
        }
        let id = self.id(group, VM, name);
        if let Some(row) = self.exact(cli, group, VM, name, VM_API)? {
            self.restore_owner(&row, &id, marker)?;
        }
        let mut storage = json!({
            "osDisk": { "osType": boot.os, "createOption": "Attach", "managedDisk": {} },
            "dataDisks": []
        });
        for snapshot in &saved {
            let disk_name = format!("{name}-{}", snapshot.slot.name());
            let disk_id = self.id(group, DISK, &disk_name);
            let body = json!({
                "location": self.region,
                "tags": { RESTORE_TAG: marker },
                "properties": {
                    "creationData": {
                        "createOption": "Copy",
                        "sourceResourceId": snapshot.point.locator
                    },
                    "networkAccessPolicy": "DenyAll",
                    "publicNetworkAccess": "Disabled"
                }
            });
            ensure(
                cli,
                || self.exact(cli, group, DISK, &disk_name, VM_API),
                || self.arm_call(cli, "put", &disk_id, VM_API, Some(&body)),
                |row| {
                    self.restore_owner(row, &disk_id, marker)?;
                    if !equals(
                        &row["properties"]["creationData"]["sourceResourceId"],
                        &snapshot.point.locator,
                    ) || row["properties"]["networkAccessPolicy"] != "DenyAll"
                        || row["properties"]["publicNetworkAccess"] != "Disabled"
                    {
                        return Err("Azure restore disk differs from the verified snapshot or access policy".into());
                    }
                    provisioning(row)
                },
            )?;
            match snapshot.slot {
                Slot::Os => storage["osDisk"]["managedDisk"]["id"] = json!(disk_id),
                Slot::Data(lun) => storage["dataDisks"].as_array_mut().ok_or("Invalid Azure restore disk list")?
                    .push(json!({ "lun": lun, "createOption": "Attach", "managedDisk": { "id": disk_id } })),
            }
        }
        let nic_name = format!("{name}-nic");
        let nic_id = self.id(group, NIC, &nic_name);
        let body = json!({
            "location": self.region,
            "tags": { RESTORE_TAG: marker },
            "properties": {
                "networkSecurityGroup": { "id": recovery.security_group_id },
                "ipConfigurations": [{
                    "name": "private",
                    "properties": {
                        "privateIPAllocationMethod": "Dynamic",
                        "subnet": { "id": recovery.subnet_id }
                    }
                }]
            }
        });
        ensure(
            cli,
            || self.exact(cli, group, NIC, &nic_name, NETWORK_API),
            || self.arm_call(cli, "put", &nic_id, NETWORK_API, Some(&body)),
            |row| {
                self.restore_owner(row, &nic_id, marker)?;
                let p = &row["properties"];
                if provisioning(row)? {
                    let ip = one(&p["ipConfigurations"])?
                        .ok_or("Restored Azure NIC has no private configuration")?;
                    if !equals(
                        &p["networkSecurityGroup"]["id"],
                        &recovery.security_group_id,
                    ) || !equals(&ip["properties"]["subnet"]["id"], &recovery.subnet_id)
                        || !ip["properties"]["publicIPAddress"].is_null()
                    {
                        return Err(
                            "Restored Azure NIC differs from the configured private network".into(),
                        );
                    }
                    return Ok(true);
                }
                Ok(false)
            },
        )?;
        let body = json!({
            "location": self.region,
            "tags": { RESTORE_TAG: marker },
            "properties": {
                "hardwareProfile": { "vmSize": boot.size },
                "storageProfile": storage,
                "networkProfile": { "networkInterfaces": [{ "id": nic_id }] }
            }
        });
        ensure(
            cli,
            || self.exact(cli, group, VM, name, VM_API),
            || self.arm_call(cli, "put", &id, VM_API, Some(&body)),
            |row| {
                self.restore_owner(row, &id, marker)?;
                if provisioning(row)? {
                    let configured = &body["properties"]["storageProfile"];
                    let actual = &row["properties"]["storageProfile"];
                    let nic = one(&row["properties"]["networkProfile"]["networkInterfaces"])?;
                    let expected_data = disk_map(&configured["dataDisks"])?;
                    if nic.is_none_or(|v| !equals(&v["id"], &nic_id))
                        || !equals(
                            &actual["osDisk"]["managedDisk"]["id"],
                            required(&configured["osDisk"]["managedDisk"], "id")?,
                        )
                        || disk_map(&actual["dataDisks"])? != expected_data
                    {
                        return Err("Restored Azure VM differs from the verified disk and network placement".into());
                    }
                    return Ok(true);
                }
                Ok(false)
            },
        )?;
        Ok(id)
    }
}

fn provisioning(row: &Value) -> Res<bool> {
    state(
        required(&row["properties"], "provisioningState")?,
        "Succeeded",
        &["Creating", "Updating", "Accepted", "InProgress"],
    )
}

fn disk_map(disks: &Value) -> Res<BTreeMap<u64, String>> {
    let mut map = BTreeMap::new();
    for item in disks
        .as_array()
        .ok_or("Azure restore disk list is invalid")?
    {
        let lun = item["lun"]
            .as_u64()
            .ok_or("Azure restore disk LUN is invalid")?;
        let id = required(&item["managedDisk"], "id")?.to_ascii_lowercase();
        if map.insert(lun, id).is_some() {
            return Err("Azure restore disk LUN is duplicated".into());
        }
    }
    Ok(map)
}
