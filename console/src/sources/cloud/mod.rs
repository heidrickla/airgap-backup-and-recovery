//! Provider-hosted recovery points for explicitly enrolled cloud resources.
mod attempt;
mod aws;
use attempt::Attempt;
mod azure;
mod gcp;
#[cfg(test)]
mod tests;

use super::{Object, Res, collect::Scan};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::Read,
    path::{Component, Path},
    process::Stdio,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Config(Provider);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
enum Provider {
    Aws(aws::Aws),
    Azure(azure::Azure),
    Gcp(gcp::Gcp),
}

impl Config {
    fn backend(&self) -> &dyn Cloud {
        match &self.0 {
            Provider::Aws(provider) => provider,
            Provider::Azure(provider) => provider,
            Provider::Gcp(provider) => provider,
        }
    }

    pub(super) fn check(&self) -> Res<()> {
        self.backend().check()
    }

    pub(super) fn scope(&self) -> String {
        self.backend().scope()
    }

    pub(super) fn records_existing(&self, object: &Object) -> bool {
        matches!(&self.0, Provider::Azure(provider) if provider.records_existing(object))
    }

    pub(super) fn restore_label(&self, object: &Object) -> Option<String> {
        self.check().ok()?;
        self.backend().restore_label(object)
    }

    pub(super) fn scan(&self) -> Res<Scan> {
        self.scan_with(&Process)
    }

    fn scan_with(&self, cli: &dyn Runner) -> Res<Scan> {
        let p = self.connected(cli)?;
        Ok(Scan {
            instance: Some(p.scope()),
            objects: p.objects(cli)?,
            rule_inventory: None,
        })
    }

    pub(super) fn preflight(&self, object: &Object) -> Res<()> {
        self.connected(&Process)?.confirm(&Process, object)
    }

    pub(super) fn backup(&self, object: &Object, request_id: &str) -> Res<Value> {
        self.backup_with(&Process, object, request_id)
    }

    fn backup_with(&self, cli: &dyn Runner, object: &Object, request_id: &str) -> Res<Value> {
        if !super::object_id(request_id) {
            return Err("Invalid cloud backup request identifier".into());
        }
        let p = self.connected(cli)?;
        p.confirm(cli, object)?;
        let mut receipt = Receipt::new(p.scope(), object, hash(&[request_id]))?;
        receipt.points = p.capture(cli, object, &receipt.name)?;
        self.matches_points(p, cli, object, &receipt)?;
        serde_json::to_value(receipt).map_err(|_| "Cannot encode cloud receipt".into())
    }

    pub(super) fn verify(&self, object: &Object, value: &Value) -> Res<()> {
        self.verify_with(&Process, object, value)
    }

    fn verify_with(&self, cli: &dyn Runner, object: &Object, value: &Value) -> Res<()> {
        let p = self.connected(cli)?;
        let receipt = Receipt::read(value, p.scope(), object)?;
        self.matches_points(p, cli, object, &receipt)
    }

    pub(super) fn restore(&self, object: &Object, value: &Value, destination: &str) -> Res<String> {
        self.restore_with(&Process, object, value, destination)
    }

    fn restore_with(
        &self,
        cli: &dyn Runner,
        object: &Object,
        value: &Value,
        destination: &str,
    ) -> Res<String> {
        if !valid_destination(destination) {
            return Err("Invalid cloud restore destination".into());
        }
        let p = self.connected(cli)?;
        let receipt = Receipt::read(value, p.scope(), object)?;
        self.matches_points(p, cli, object, &receipt)?;
        let marker = hash(&[&receipt.scope, &receipt.name, destination]);
        p.recover(cli, object, &receipt, destination, &marker[..32])
    }

    fn matches_points(
        &self,
        p: &dyn Cloud,
        cli: &dyn Runner,
        object: &Object,
        receipt: &Receipt,
    ) -> Res<()> {
        if receipt.points.is_empty() || p.readback(cli, object, receipt)? != receipt.points {
            return Err("Cloud recovery point differs from the saved receipt".into());
        }
        Ok(())
    }

    fn connected(&self, cli: &dyn Runner) -> Res<&dyn Cloud> {
        let p = self.backend();
        p.check()?;
        p.authenticate(cli)?;
        Ok(p)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    storage: String,
    scope: String,
    object: String,
    source_identity: String,
    request_digest: String,
    name: String,
    points: Vec<Point>,
}

impl Receipt {
    fn new(scope: String, object: &Object, request_digest: String) -> Res<Self> {
        let source_identity = object
            .identity
            .clone()
            .ok_or("Cloud object identity is missing")?;
        let name = format!(
            "airgap-{}",
            &hash(&[&scope, &object.id, &source_identity, &request_digest])[..32]
        );
        Ok(Self {
            version: 1,
            storage: "provider_hosted".into(),
            scope,
            object: object.id.clone(),
            source_identity,
            request_digest,
            name,
            points: Vec::new(),
        })
    }

    fn read(value: &Value, scope: String, object: &Object) -> Res<Self> {
        let receipt: Self =
            serde_json::from_value(value.clone()).map_err(|_| "Invalid cloud recovery receipt")?;
        if !hex(&receipt.request_digest, 64) {
            return Err("Invalid cloud recovery receipt".into());
        }
        let expected = Self::new(scope, object, receipt.request_digest.clone())?;
        if receipt.version != expected.version
            || receipt.storage != expected.storage
            || receipt.scope != expected.scope
            || receipt.object != expected.object
            || receipt.source_identity != expected.source_identity
            || receipt.name != expected.name
            || receipt.points.is_empty()
            || receipt.points.len() > 65
        {
            return Err("Cloud receipt belongs to a different recovery point or source".into());
        }
        Ok(receipt)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    locator: String,
    identity: String,
    captured_at: String,
}

// Only expose the fields needed to locate a manually restored snapshot.
// Do not forward a provider URL, arbitrary metadata or credentials to the UI.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum RecoveryHint {
    CloudSql {
        backup_id: String,
        description: String,
    },
    AzureFiles {
        account: String,
        snapshot: String,
    },
    AwsBackup {
        account: String,
        region: String,
        vault: String,
        recovery_point_arn: String,
    },
    AzureSql {
        region: String,
        server: String,
        database: String,
        backup_name: String,
    },
    Cosmos {
        region: String,
        instance_id: String,
        restore_time: String,
    },
    Spanner {
        project: String,
        instance: String,
        backup: String,
    },
    Redshift {
        region: String,
        snapshot: String,
        serverless: bool,
    },
}

pub(super) fn recovery_hint(receipt: &Value) -> Option<RecoveryHint> {
    let [row] = receipt["points"].as_array()?.as_slice() else {
        return None;
    };
    let locator = row["locator"].as_str()?;
    let scope = receipt["scope"].as_str()?;
    if scope.starts_with("gcp:") && locator.starts_with("https://sqladmin.googleapis.com/v1/") {
        let (_, id) = locator.rsplit_once("/backupRuns/")?;
        let description = receipt["name"].as_str()?;
        if gcp::numeric_id(id) && hex(description.strip_prefix("airgap-")?, 32) {
            return Some(RecoveryHint::CloudSql {
                backup_id: id.into(),
                description: description.into(),
            });
        }
    } else if scope.starts_with("gcp:") {
        return gcp::spanner_hint(scope, locator, receipt["name"].as_str()?);
    } else if scope.starts_with("aws:") {
        return aws::recovery_hint(scope, locator, row["identity"].as_str()?)
            .or_else(|| aws::redshift_hint(scope, locator, receipt["name"].as_str()?));
    } else if scope.starts_with("azure:") {
        if let Some(hint) = azure::recovery_hint(scope, locator, row["captured_at"].as_str()?) {
            return Some(hint);
        }
        let (resource, snapshot) = locator.rsplit_once("?sharesnapshot=")?;
        let (prefix, _) = resource.rsplit_once("/fileServices/default/shares/")?;
        let (_, account) = prefix.rsplit_once("/storageAccounts/")?;
        if azure::files::valid_account_name(account)
            && row["captured_at"] == snapshot
            && timestamp(snapshot).is_ok()
        {
            return Some(RecoveryHint::AzureFiles {
                account: account.into(),
                snapshot: snapshot.into(),
            });
        }
    }
    None
}

trait Cloud {
    fn check(&self) -> Res<()>;
    fn scope(&self) -> String;
    fn restore_label(&self, object: &Object) -> Option<String>;
    fn authenticate(&self, cli: &dyn Runner) -> Res<()>;
    fn objects(&self, cli: &dyn Runner) -> Res<Vec<Object>>;
    fn confirm(&self, cli: &dyn Runner, object: &Object) -> Res<()>;
    fn capture(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>>;
    fn points(&self, cli: &dyn Runner, object: &Object, name: &str) -> Res<Vec<Point>>;
    // Some providers assign opaque IDs or expose only a rolling restore window.
    // They must independently read and validate the exact point in the receipt.
    fn readback(&self, cli: &dyn Runner, object: &Object, receipt: &Receipt) -> Res<Vec<Point>> {
        self.points(cli, object, &receipt.name)
    }
    fn recover(
        &self,
        cli: &dyn Runner,
        object: &Object,
        receipt: &Receipt,
        destination: &str,
        marker: &str,
    ) -> Res<String>;
}

trait Runner {
    fn now(&self) -> i64 {
        crate::timefmt::now()
    }
    fn state_dir(&self) -> &Path {
        Path::new(crate::paths::STATE_DIR)
    }
    fn attempt(&self, operation: &str, key: &str) -> Attempt {
        Attempt::new(self.state_dir(), operation, key)
    }
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value>;
    fn pause(&self) {
        std::thread::sleep(Duration::from_secs(10));
    }
}

struct Process;

impl Runner for Process {
    fn run(&self, program: &'static str, home: &str, args: &[&str]) -> Res<Value> {
        Self::invoke(program, home, args)
    }
}

impl Process {
    fn invoke(program: &str, home: &str, args: &[&str]) -> Res<Value> {
        const OUTPUT_MAX: u64 = 8 * 1024 * 1024;
        let mut command = crate::sys::isolated_cmd("timeout");
        if Path::new(program)
            .file_name()
            .is_some_and(|name| name == "aws")
            && args
                .windows(2)
                .any(|pair| pair == ["dynamodb", "create-backup"])
        {
            // DynamoDB backup names are not idempotency tokens.
            command.env("AWS_MAX_ATTEMPTS", "1");
        }
        let mut child = command
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("HOME", home)
            .env("AZURE_CONFIG_DIR", format!("{home}/.azure"))
            .env("CLOUDSDK_CONFIG", format!("{home}/.config/gcloud"))
            .env("AZURE_CORE_COLLECT_TELEMETRY", "no")
            .env("AZURE_EXTENSION_USE_DYNAMIC_INSTALL", "no")
            .env("CLOUDSDK_CORE_DISABLE_PROMPTS", "1")
            .env("CLOUDSDK_CORE_DISABLE_USAGE_REPORTING", "true")
            .env("AWS_CLI_AUTO_PROMPT", "off")
            .env("AWS_IGNORE_CONFIGURED_ENDPOINT_URLS", "true")
            .args(["--kill-after=3s", "120s", program])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|_| "Cannot start the cloud CLI")?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .ok_or("Cloud CLI output is unavailable")?
            .take(OUTPUT_MAX + 1)
            .read_to_end(&mut bytes);
        let status = child.wait().map_err(|_| "Cannot wait for the cloud CLI")?;
        if read.is_err() || bytes.len() as u64 > OUTPUT_MAX {
            return Err("Incomplete or oversized cloud CLI response".into());
        }
        if !status.success() {
            return Err(if status.code() == Some(124) {
                "Cloud CLI request timed out"
            } else {
                "Cloud CLI request failed. Check provider permissions and connection scope."
            }
            .into());
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|_| "Cloud CLI returned invalid JSON".into())
    }
}

// A provider-scope lookup must succeed before a mutation is attempted. An ambiguous
// mutation is reconciled by reading its deterministic name, never by sending it again.
fn ensure<F, C>(
    cli: &dyn Runner,
    mut read: F,
    create: C,
    ready: impl Fn(&Value) -> Res<bool>,
) -> Res<Value>
where
    F: FnMut() -> Res<Option<Value>>,
    C: FnOnce() -> Res<Value>,
{
    let mut row = read()?;
    if row.is_none()
        && let Err(error) = create()
    {
        row = read()?;
        if row.is_none() {
            return Err(error);
        }
    }
    let start = Instant::now();
    for _ in 0..360 {
        if let Some(value) = row
            && ready(&value)?
        {
            return Ok(value);
        }
        if start.elapsed() >= Duration::from_secs(3600) {
            break;
        }
        cli.pause();
        row = read()?;
    }
    Err("The provider has not completed this operation. Retry with the same request.".into())
}

// Account scope must already be verified. A member lookup can fail without
// preventing other, independently verified members from being backed up.
fn inventory<T>(
    enrolled: &[T],
    binding: impl Fn(&T) -> Object,
    inspect: impl Fn(&T) -> Res<Object>,
) -> Res<Vec<Object>> {
    let mut verified = false;
    let mut members = Vec::with_capacity(enrolled.len());
    for target in enrolled {
        match inspect(target) {
            Ok(member) => {
                verified = true;
                members.push(member);
            }
            Err(_) => {
                let mut member = binding(target);
                member.state = Some("unavailable".into());
                members.push(member);
            }
        }
    }
    if !verified {
        return Err("No enrolled cloud workload could be verified. Check identity, provider health and access.".into());
    }
    Ok(members)
}

fn object(scope: &str, key: &str, kind: &str, name: &str, identity: &str) -> Object {
    Object {
        id: format!("cloud:{}", &hash(&[scope, key])[..32]),
        kind: kind.into(),
        name: name.into(),
        identity: Some(identity.into()),
        ..Object::default()
    }
}

fn matches_object(expected: &Object, value: &Object) -> bool {
    value.id == expected.id && value.identity == expected.identity && value.kind == expected.kind
}

fn hash(parts: &[&str]) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    for value in parts {
        context.update(&(value.len() as u64).to_be_bytes());
        context.update(value.as_bytes());
    }
    context
        .finish()
        .as_ref()
        .iter()
        .map(|n| format!("{n:02x}"))
        .collect()
}

fn one(items: &Value) -> Res<Option<Value>> {
    let rows = items
        .as_array()
        .ok_or("Cloud CLI returned an invalid resource list")?;
    match rows.as_slice() {
        [] => Ok(None),
        [row] => Ok(Some(row.clone())),
        _ => Err("Cloud CLI returned multiple resources for an exact lookup".into()),
    }
}

fn required<'a>(value: &'a Value, key: &str) -> Res<&'a str> {
    value[key]
        .as_str()
        .filter(|s| super::bounded(s, 512))
        .ok_or_else(|| "Cloud resource identity or state is incomplete".into())
}

fn timestamp(value: &str) -> Res<&str> {
    fn split_numbers(value: &str, sep: char, widths: &[usize]) -> Option<Vec<u32>> {
        let fields: Vec<_> = value.split(sep).collect();
        (fields.len() == widths.len()).then_some(())?;
        fields
            .iter()
            .zip(widths)
            .map(|(s, &n)| digits(s, n).then(|| s.parse().ok()).flatten())
            .collect()
    }
    let parse = || {
        let (date, time) = value.split_once('T')?;
        let date = split_numbers(date, '-', &[4, 2, 2])?;
        let days = match date[1] {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if date[0] % 4 == 0 && (date[0] % 100 != 0 || date[0] % 400 == 0) => 29,
            2 => 28,
            _ => return None,
        };
        if date[0] == 0 || !(1..=days).contains(&date[2]) {
            return None;
        }
        let seconds = if let Some(time) = time.strip_suffix('Z') {
            time
        } else {
            let i = time.find(['+', '-'])?;
            let offset = split_numbers(time.get(i + 1..)?, ':', &[2, 2])?;
            if offset[0] > 23 || offset[1] > 59 {
                return None;
            }
            &time[..i]
        };
        let whole = if let Some((whole, fraction)) = seconds.split_once('.') {
            if fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            whole
        } else {
            seconds
        };
        let clock = split_numbers(whole, ':', &[2, 2, 2])?;
        (clock[0] < 24 && clock[1] < 60 && clock[2] < 60).then_some(value)
    };
    parse().ok_or_else(|| "Invalid cloud recovery timestamp".into())
}

fn state(value: &str, done: &str, pending: &[&str]) -> Res<bool> {
    if value == done {
        Ok(true)
    } else if pending.contains(&value) {
        Ok(false)
    } else {
        Err("Provider recovery resource is in an unsuccessful state".into())
    }
}

pub(super) fn valid_destination(value: &str) -> bool {
    label(value, 63)
}

fn label(value: &str, max: usize) -> bool {
    value.len() <= max
        && value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn token(value: &str, max: usize, extra: &[u8]) -> bool {
    value.len() <= max
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

fn digits(value: &str, n: usize) -> bool {
    value.len() == n && value.bytes().all(|b| b.is_ascii_digit())
}

fn hex(value: &str, n: usize) -> bool {
    value.len() == n && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn uuid(value: &str) -> bool {
    let fields: Vec<_> = value.split('-').collect();
    fields.len() == 5 && fields.iter().zip([8, 4, 4, 4, 12]).all(|(v, n)| hex(v, n))
}

fn home(path: &str) -> bool {
    path.len() <= 256
        && path != "/"
        && Path::new(path).is_absolute()
        && Path::new(path).components().all(|part| match part {
            Component::RootDir => true,
            Component::Normal(s) => s.to_str().is_some_and(|s| token(s, 128, b"_.-")),
            _ => false,
        })
}

fn destination(name: &str, source: &str, prefix: &str) -> Res<()> {
    if name == source
        || !name
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('-'))
    {
        return Err(
            "Cloud restore destination must be distinct and use the configured prefix".into(),
        );
    }
    Ok(())
}
