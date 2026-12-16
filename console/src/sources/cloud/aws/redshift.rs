//! Redshift snapshot capture. A Serverless restore can overwrite a namespace,
//! so both variants give the operator a verified point for isolated recovery.
use super::*;

#[cfg(test)]
mod tests;

impl Kind {
    pub(super) fn redshift(self) -> bool {
        matches!(self, Self::Redshift | Self::RedshiftServerless)
    }
}

impl Target {
    fn serverless(&self) -> bool {
        self.kind == Kind::RedshiftServerless
    }

    fn namespace_id(&self) -> Res<&str> {
        let separator = if self.serverless() { '/' } else { ':' };
        self.identity
            .rsplit_once(separator)
            .map(|(_, id)| id)
            .filter(|id| uuid(id))
            .ok_or_else(|| "Invalid Redshift namespace ID".into())
    }
}

fn arn_prefix(service: &str, region_name: &str, account: &str) -> String {
    format!("arn:aws:{service}:{region_name}:{account}:")
}

pub(in crate::sources::cloud) fn redshift_hint(
    scope: &str,
    locator: &str,
    name: &str,
) -> Option<RecoveryHint> {
    let (account, region_name) = scope.strip_prefix("aws:")?.split_once(':')?;
    if !digits(account, 12) || !region(region_name) || !hex(name.strip_prefix("airgap-")?, 32) {
        return None;
    }
    let serverless = if let Some(resource) =
        locator.strip_prefix(&arn_prefix("redshift", region_name, account))
    {
        let (cluster, snapshot) = resource.strip_prefix("snapshot:")?.split_once('/')?;
        if !cluster_name(cluster) || snapshot != name {
            return None;
        }
        false
    } else {
        let resource =
            locator.strip_prefix(&arn_prefix("redshift-serverless", region_name, account))?;
        if !uuid(resource.strip_prefix("snapshot/")?) {
            return None;
        }
        true
    };
    Some(RecoveryHint::Redshift {
        region: region_name.into(),
        snapshot: name.into(),
        serverless,
    })
}

fn cluster_name(s: &str) -> bool {
    label(s, 63) && !s.contains("--")
}

fn valid_tags(tags: &Value, serverless: bool, name: &str, id: &str) -> bool {
    let (key, value) = if serverless {
        ("key", "value")
    } else {
        ("Key", "Value")
    };
    let Some(tags) = tags.as_array() else {
        return false;
    };
    [(POINT_TAG, name), ("AirgapNamespace", id)]
        .iter()
        .all(|&(k, v)| {
            let mut matched = tags.iter().filter(|tag| tag[key] == k);
            matched.next().is_some_and(|tag| tag[value] == v) && matched.next().is_none()
        })
}

impl Aws {
    pub(super) fn redshift_valid(&self, t: &Target) -> bool {
        let (prefix, path) = if t.serverless() {
            ("redshift-serverless", "namespace/")
        } else {
            ("redshift", "namespace:")
        };
        cluster_name(&t.name)
            && matches!(t.retention_days, Some(1..=3653))
            && t.identity
                .strip_prefix(&arn_prefix(prefix, &self.region, &self.account))
                .and_then(|s| s.strip_prefix(path))
                .is_some_and(uuid)
    }

    pub(super) fn redshift_source(&self, cli: &dyn Runner, t: &Target) -> Res<Value> {
        if t.serverless() {
            let response = self.run(
                cli,
                &self.region,
                &[
                    "redshift-serverless",
                    "get-namespace",
                    "--namespace-name",
                    &t.name,
                ],
            )?;
            let row = &response["namespace"];
            if row["namespaceArn"] != t.identity
                || row["namespaceId"] != t.namespace_id()?
                || row["namespaceName"] != t.name
                || row["status"] != "AVAILABLE"
            {
                return Err("Redshift Serverless namespace changed or is unavailable".into());
            }
            return Ok(row.clone());
        }
        let response = self.run(
            cli,
            &self.region,
            &[
                "redshift",
                "describe-clusters",
                "--cluster-identifier",
                &t.name,
            ],
        )?;
        let row = one(&response["Clusters"])?.ok_or("Missing Redshift cluster")?;
        if row["ClusterIdentifier"] != t.name
            || row["ClusterNamespaceArn"] != t.identity
            || row["ClusterStatus"] != "available"
            || row["Encrypted"] != true
        {
            return Err("Redshift requires the enrolled, available, encrypted cluster".into());
        }
        timestamp(required(&row, "ClusterCreateTime")?)?;
        Ok(row)
    }

    fn redshift_lookup(&self, cli: &dyn Runner, t: &Target, name: &str) -> Res<Option<Value>> {
        // The exact get APIs report absence as an error. A successful, scoped
        // list can prove absence without treating a failed read as permission.
        if !name.strip_prefix("airgap-").is_some_and(|id| hex(id, 32)) {
            return Err("Invalid Redshift snapshot name".into());
        }
        let result = if t.serverless() {
            self.run(
                cli,
                &self.region,
                &[
                    "redshift-serverless",
                    "list-snapshots",
                    "--query",
                    &format!("snapshots[?snapshotName=='{name}']"),
                ],
            )?
        } else {
            self.run(
                cli,
                &self.region,
                &[
                    "redshift",
                    "describe-cluster-snapshots",
                    "--snapshot-type",
                    "manual",
                    "--query",
                    &format!("Snapshots[?SnapshotIdentifier=='{name}']"),
                ],
            )?
        };
        one(&result)
    }

    fn redshift_create(&self, cli: &dyn Runner, t: &Target, name: &str, days: u16) -> Res<Value> {
        let id = t.namespace_id()?;
        let period = days.to_string();
        if t.serverless() {
            self.run(
                cli,
                &self.region,
                &[
                    "redshift-serverless",
                    "create-snapshot",
                    "--namespace-name",
                    &t.name,
                    "--snapshot-name",
                    name,
                    "--retention-period",
                    &period,
                    "--tags",
                    &format!("key={POINT_TAG},value={name}"),
                    &format!("key=AirgapNamespace,value={id}"),
                ],
            )
        } else {
            self.run(
                cli,
                &self.region,
                &[
                    "redshift",
                    "create-cluster-snapshot",
                    "--cluster-identifier",
                    &t.name,
                    "--snapshot-identifier",
                    name,
                    "--manual-snapshot-retention-period",
                    &period,
                    "--tags",
                    &format!("Key={POINT_TAG},Value={name}"),
                    &format!("Key=AirgapNamespace,Value={id}"),
                ],
            )
        }
    }

    pub(super) fn redshift_capture(
        &self,
        cli: &dyn Runner,
        t: &Target,
        name: &str,
    ) -> Res<Vec<Point>> {
        let days = t.retention_days.ok_or("Set Redshift snapshot retention")?;
        let attempt = cli.attempt("redshift", name);
        let request = hash(&[&t.identity, &t.name, &days.to_string(), name]);
        let source = self.redshift_source(cli, t)?;
        let row = ensure(
            cli,
            || {
                let point = self.redshift_lookup(cli, t, name)?;
                if point.is_some() && !attempt.exists(&request)? {
                    return Err("Redshift snapshot already exists without an Airgap request".into());
                }
                Ok(point)
            },
            || {
                if !attempt.reserve(&request)? {
                    return Err("Redshift submission is unresolved. Check snapshot history and retry the original request.".into());
                }
                self.redshift_create(cli, t, name, days)
            },
            |row| {
                if t.serverless() {
                    state(required(row, "status")?, "AVAILABLE", &["CREATING"])
                } else {
                    state(required(row, "Status")?, "available", &["creating"])
                }
            },
        )?;
        let retention = if t.serverless() {
            &row["snapshotRetentionPeriod"]
        } else {
            &row["ManualSnapshotRetentionPeriod"]
        };
        if retention != days
            || (!t.serverless() && row["ClusterCreateTime"] != source["ClusterCreateTime"])
        {
            return Err(
                "Redshift snapshot source lifetime or retention differs from the request".into(),
            );
        }
        let point = self.redshift_point(cli, t, name, &row)?;
        self.redshift_source(cli, t)?;
        attempt.bind(&point.identity)?;
        Ok(vec![point])
    }

    pub(super) fn redshift_points(
        &self,
        cli: &dyn Runner,
        t: &Target,
        name: &str,
    ) -> Res<Vec<Point>> {
        let row = self
            .redshift_lookup(cli, t, name)?
            .ok_or("Redshift snapshot is missing")?;
        Ok(vec![self.redshift_point(cli, t, name, &row)?])
    }

    fn redshift_point(&self, cli: &dyn Runner, t: &Target, name: &str, row: &Value) -> Res<Point> {
        let id = t.namespace_id()?;
        let (locator, time, created, period) = if t.serverless() {
            let arn = required(row, "snapshotArn")?;
            if row["namespaceArn"] != t.identity
                || row["namespaceName"] != t.name
                || row["snapshotName"] != name
                || row["ownerAccount"] != self.account
                || row["status"] != "AVAILABLE"
                || !matches!(
                    redshift_hint(&self.scope(), arn, name),
                    Some(RecoveryHint::Redshift {
                        serverless: true,
                        ..
                    })
                )
            {
                return Err(
                    "Redshift Serverless recovery point differs from the enrolled source".into(),
                );
            }
            let tags = self.run(
                cli,
                &self.region,
                &[
                    "redshift-serverless",
                    "list-tags-for-resource",
                    "--resource-arn",
                    arn,
                ],
            )?;
            if !valid_tags(&tags["tags"], true, name, id) {
                return Err("Redshift Serverless snapshot tags differ".into());
            }
            (
                arn,
                required(row, "snapshotCreateTime")?,
                "",
                &row["snapshotRetentionPeriod"],
            )
        } else {
            let arn = required(row, "SnapshotArn")?;
            let exact = format!(
                "{}snapshot:{}/{name}",
                arn_prefix("redshift", &self.region, &self.account),
                t.name
            );
            if arn != exact
                || row["SnapshotIdentifier"] != name
                || row["ClusterIdentifier"] != t.name
                || row["OwnerAccount"] != self.account
                || row["Status"] != "available"
                || row["SnapshotType"] != "manual"
                || row["Encrypted"] != true
                || !valid_tags(&row["Tags"], false, name, id)
            {
                return Err("Redshift cluster snapshot does not match the enrolled source".into());
            }
            (
                arn,
                required(row, "SnapshotCreateTime")?,
                timestamp(required(row, "ClusterCreateTime")?)?,
                &row["ManualSnapshotRetentionPeriod"],
            )
        };
        let days = period
            .as_u64()
            .filter(|d| (1..=3653).contains(d))
            .ok_or("Missing Redshift retention period")?;
        let captured = crate::timefmt::provider_time(timestamp(time)?)
            .ok_or("Invalid Redshift snapshot time")?;
        if captured > cli.now() + 300
            || captured + days as i64 * 86400 <= cli.now()
            || (!created.is_empty()
                && crate::timefmt::provider_time(created).is_none_or(|s| s > captured))
        {
            return Err("Redshift snapshot is expired or outside its source lifetime".into());
        }
        Ok(Point {
            locator: locator.into(),
            captured_at: time.into(),
            identity: hash(&[
                &t.identity,
                &t.name,
                locator,
                time,
                created,
                &days.to_string(),
            ]),
        })
    }
}
