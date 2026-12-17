//! A bounded reader and subset writer for SQLite databases copied from a recovery point.
use super::Res;
use crate::sys;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, chown},
        process::CommandExt,
    },
    path::Path,
    process::Stdio,
};

const MAX_OUTPUT: usize = 20 * 1024 * 1024;
const MAX_CELL: usize = 1024 * 1024;
const MAX_EXPORT: usize = 8 * 1024 * 1024;
const MAX_COLUMNS: usize = 48;
const MAX_TABLES: usize = 256;
const PREVIEW_BYTES: usize = 192;
const KEY_BYTES: usize = 128;
pub const PAGE: usize = 25;
pub const MAX_OFFSET: usize = 25_000;
pub const MAX_SELECTION: usize = 25;

const SAFE: &str = "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;";

pub(super) struct Sqlite<'a> {
    pub executable: &'a Path,
    pub account: Option<(u32, u32)>,
}

impl Sqlite<'_> {
    fn call(&self, path: &Path, write: bool, sql: &str) -> Res<Vec<Value>> {
        self.run(path, write, 24 * 1024 * 1024, sql)
    }

    fn run(&self, path: &Path, write: bool, file_limit: u64, sql: &str) -> Res<Vec<Value>> {
        let program = self.executable;
        if !program.is_file() {
            return Err(
                "Install SQLite 3.37 or later on the backup server to recover application records."
                    .into(),
            );
        }
        let mut cmd = sys::cmd("/usr/bin/timeout")?;
        cmd.env_clear()
            .env("LC_ALL", "C")
            .args(["--kill-after=1s", if write { "25s" } else { "20s" }])
            .arg(program)
            .args(["-safe", "-batch", "-bail", "-init", "/dev/null", "-json"]);
        if write {
            cmd.arg(path);
        } else {
            cmd.arg("-readonly").arg(immutable_uri(path));
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some((uid, gid)) = self.account {
            cmd.uid(uid).gid(gid);
        }
        // Apply kernel resource caps before the child executes any database code.
        unsafe {
            cmd.pre_exec(move || {
                let cap = |value| libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || libc::setrlimit(libc::RLIMIT_AS, &cap(512 * 1024 * 1024)) != 0
                    || libc::setrlimit(libc::RLIMIT_FSIZE, &cap(file_limit)) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|_| "Cannot start the restricted SQLite process.")?;
        let mut input = child.stdin.take().expect("piped SQLite stdin");
        let mut output = child.stdout.take().expect("piped SQLite stdout");
        let prefix = if write {
            SAFE
        } else {
            "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA query_only=ON;"
        };
        let mut bytes = Vec::new();
        let io = std::thread::scope(|scope| {
            let writer = scope.spawn(move || {
                writeln!(input, "{prefix}")?;
                writeln!(input, "{sql}")
            });
            let read = (&mut output)
                .take(MAX_OUTPUT as u64 + 1)
                .read_to_end(&mut bytes);
            if bytes.len() > MAX_OUTPUT {
                // Keep the time limit active and consume surplus without retaining any more bytes.
                let _ = io::copy(&mut output, &mut io::sink());
            }
            (read, writer.join().ok())
        });
        let state = child
            .wait()
            .map_err(|_| "Cannot read the SQLite process status.")?;
        if state.code() == Some(124) || state.code() == Some(137) {
            return Err("The SQLite operation exceeded its time limit.".into());
        }
        if !state.success() || io.0.is_err() || io.1.is_none_or(|r| r.is_err()) {
            return Err("SQLite could not read or validate the database. It may be corrupt or use unsupported features.".into());
        }
        if bytes.len() > MAX_OUTPUT {
            return Err("The selected records exceed the output limit.".into());
        }
        if bytes.is_empty() {
            return Ok(vec![]);
        }
        serde_json::from_slice(&bytes).map_err(|_| "SQLite returned an invalid result.".into())
    }

    // Immutable reads omit the WAL on some SQLite builds. Let SQLite itself replay
    // checked frames onto a disposable copy before exposing it as an immutable file.
    pub fn checkpoint(&self, path: &Path, limit: u64) -> Res<()> {
        let rows = self.run(path, true, limit, "PRAGMA main.wal_checkpoint(TRUNCATE);")?;
        if rows.len() == 1
            && rows[0]["busy"] == 0
            && rows[0]["log"] == 0
            && rows[0]["checkpointed"] == 0
        {
            Ok(())
        } else {
            Err("SQLite did not checkpoint the copied WAL completely.".into())
        }
    }

    pub fn check(&self, path: &Path) -> Res<()> {
        let encoding = self.call(path, false, "PRAGMA encoding;")?;
        if encoding.first().and_then(|r| r["encoding"].as_str()) != Some("UTF-8") {
            return Err("Application recovery supports UTF-8 SQLite databases.".into());
        }
        let report = self.call(path, false, "PRAGMA quick_check(1);")?;
        if report.len() == 1 && report[0]["quick_check"] == "ok" {
            Ok(())
        } else {
            Err("The database did not pass SQLite's integrity check.".into())
        }
    }

    fn catalog(&self, path: &Path) -> Res<Vec<(String, bool)>> {
        let rows = self.call(path, false, "SELECT name, wr FROM pragma_table_list WHERE schema='main' AND type='table' AND name NOT GLOB 'sqlite_*' ORDER BY name LIMIT 257;")?;
        if rows.len() > MAX_TABLES {
            return Err("The database exceeds the supported table count.".into());
        }
        rows.into_iter()
            .map(|row| {
                let name = row["name"]
                    .as_str()
                    .filter(|name| name_ok(name))
                    .ok_or("Unsupported SQLite table name.")?;
                Ok((name.to_owned(), row["wr"] == 1))
            })
            .collect()
    }

    pub fn tables(&self, path: &Path) -> Res<Vec<String>> {
        Ok(self
            .catalog(path)?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    fn schema(&self, path: &Path, table: &str) -> Res<Schema> {
        let (_, without_rowid) = self
            .catalog(path)?
            .into_iter()
            .find(|(name, _)| name == table)
            .ok_or("Choose an ordinary table from the selected database.")?;
        let rows = self.call(
            path,
            false,
            &format!("PRAGMA main.table_xinfo({});", identifier(table)),
        )?;
        let mut columns = Vec::new();
        let mut primary = Vec::new();
        let mut seen = BTreeSet::new();
        for column in rows {
            let name = column["name"]
                .as_str()
                .filter(|name| name_ok(name))
                .ok_or("Unsupported SQLite column name.")?;
            seen.insert(name.to_ascii_lowercase());
            if column["hidden"] != 0 {
                continue;
            }
            if let Some(rank) = column["pk"].as_u64().filter(|rank| *rank != 0) {
                primary.push((rank, name.to_owned()));
            }
            columns.push(name.to_owned());
        }
        if columns.is_empty() || columns.len() > MAX_COLUMNS {
            return Err("The table must have between 1 and 48 ordinary columns.".into());
        }
        let keys = if without_rowid {
            primary.sort_unstable();
            primary
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>()
        } else {
            let rowid = ["_rowid_", "rowid", "oid"]
                .into_iter()
                .find(|name| !seen.contains(*name))
                .ok_or("The table shadows every SQLite row identifier.")?;
            vec![rowid.to_owned()]
        };
        if keys.is_empty() {
            return Err("The table has no supported stable row identifier.".into());
        }
        Ok(Schema { columns, keys })
    }

    pub fn page(
        &self,
        path: &Path,
        scope: &str,
        table: &str,
        search: &str,
        offset: usize,
    ) -> Res<Page> {
        let schema = self.schema(path, table)?;
        let filter = if search.is_empty() {
            String::new()
        } else {
            let term = hex(search.as_bytes());
            let matches = schema.columns.iter().map(|name| {
                let name = identifier(name);
                format!("(typeof({name})='text' AND instr(substr({name},1,4096),CAST(X'{term}' AS TEXT))>0)")
            }).collect::<Vec<_>>().join(" OR ");
            format!(" WHERE {matches}")
        };
        let query = format!(
            "{}{} ORDER BY {} LIMIT {} OFFSET {offset};",
            schema.select(table, PREVIEW_BYTES),
            filter,
            names(&schema.keys),
            PAGE + 1
        );
        let rows = self.call(path, false, &query)?;
        let more = rows.len() > PAGE && offset + PAGE <= MAX_OFFSET;
        let rows = rows
            .into_iter()
            .take(PAGE)
            .map(|row| {
                let key = schema
                    .key(&row)?
                    .map(|key| encode_key(scope, &key))
                    .transpose()?
                    .filter(|key| key.len() <= 2048);
                let cells = (0..schema.columns.len())
                    .map(|n| raw_cell(&row, "c", n).map(|(value, length)| value.preview(length)))
                    .collect::<Res<Vec<_>>>()?;
                Ok(PageRow { key, cells })
            })
            .collect::<Res<Vec<_>>>()?;
        Ok(Page {
            columns: schema.columns,
            rows,
            offset,
            more,
        })
    }

    pub fn export(
        &self,
        path: &Path,
        scope: &str,
        table: &str,
        tokens: &[String],
        output: &Path,
    ) -> Res<usize> {
        if !selection_ok(tokens) {
            return Err("Choose distinct rows from the database preview.".into());
        }
        let schema = self.schema(path, table)?;
        let requested = tokens
            .iter()
            .map(|token| {
                let (selected, key) = decode_key(token)?;
                if selected != scope {
                    return Err(
                        "The selected rows belong to another recovery point or table.".into(),
                    );
                }
                Ok(key)
            })
            .collect::<Res<Vec<_>>>()?;
        let mut conditions = Vec::new();
        for key in &requested {
            if key.len() != schema.keys.len() {
                return Err("A selected row key does not match the table.".into());
            }
            let terms = schema
                .keys
                .iter()
                .zip(key)
                .map(|(col, cell)| Ok(format!("{} IS {}", identifier(col), cell.literal()?)))
                .collect::<Res<Vec<_>>>()?;
            conditions.push(format!("({})", terms.join(" AND ")));
        }
        let query = format!(
            "{} WHERE {} ORDER BY {} LIMIT {};",
            schema.select(table, MAX_CELL),
            conditions.join(" OR "),
            names(&schema.keys),
            MAX_SELECTION + 1
        );
        let rows = self.call(path, false, &query)?;
        let expected = tokens.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let mut actual = BTreeSet::new();
        let mut selected = Vec::new();
        let mut total = 0usize;
        for row in rows {
            let key = schema
                .key(&row)?
                .ok_or("A selected row has an unsupported key.")?;
            actual.insert(encode_key(scope, &key)?);
            let mut values = Vec::new();
            for n in 0..schema.columns.len() {
                let (cell, size) = raw_cell(&row, "c", n)?;
                total = total.saturating_add(size);
                if size > MAX_CELL || total > MAX_EXPORT {
                    return Err("Selected records exceed the SQLite export size limit.".into());
                }
                values.push(cell);
            }
            selected.push(values);
        }
        if selected.len() != tokens.len()
            || actual.iter().map(String::as_str).collect::<BTreeSet<_>>() != expected
        {
            return Err("A selected row is missing or changed. Search and select it again.".into());
        }
        let table = identifier(table);
        let mut sql = format!("BEGIN; CREATE TABLE {table} ({});", names(&schema.columns));
        for values in &selected {
            let values = values.iter().map(Cell::literal).collect::<Res<Vec<_>>>()?;
            write!(sql, "INSERT INTO {table} VALUES ({});", values.join(","))
                .map_err(|_| "Cannot encode selected rows.")?;
        }
        sql.push_str("COMMIT;");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(output)
            .map_err(|_| "The new SQLite output path is in use or cannot be reserved.")?;
        drop(file);
        let result = (|| {
            if let Some((uid, gid)) = self.account {
                chown(output, Some(uid), Some(gid))
                    .map_err(|_| "Cannot set the SQLite writer's output ownership.")?;
            }
            self.call(output, true, &sql)?;
            self.check(output)?;
            let verify = format!(
                "SELECT {} FROM {table};",
                schema.fields("c", &schema.columns, MAX_CELL)
            );
            let checked = self.call(output, false, &verify)?;
            let mut restored = checked
                .iter()
                .map(|row| {
                    (0..schema.columns.len())
                        .map(|n| raw_cell(row, "c", n).map(|(cell, _)| cell))
                        .collect::<Res<Vec<_>>>()
                })
                .collect::<Res<Vec<_>>>()?;
            // Record order is unspecified. Compare every typed value and duplicate count.
            restored.sort_unstable();
            selected.sort_unstable();
            if restored != selected {
                return Err(
                    "The new database did not read back the selected values and storage types."
                        .into(),
                );
            }
            Ok(selected.len())
        })();
        if result.is_err() {
            let _ = fs::remove_file(output);
        }
        result
    }
}

fn immutable_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/_.-".contains(byte) {
            uri.push(char::from(*byte));
        } else {
            write!(uri, "%{byte:02X}").expect("write to string");
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

pub fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}

fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn names(names: &[String]) -> String {
    names
        .iter()
        .map(|name| identifier(name))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() {
        return None;
    }
    let (pairs, tail) = text.as_bytes().as_chunks::<2>();
    if !tail.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|pair| {
            let hi = char::from(pair[0]).to_digit(16)?;
            let lo = char::from(pair[1]).to_digit(16)?;
            Some(((hi << 4) | lo) as u8)
        })
        .collect()
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "value",
    rename_all = "lowercase",
    deny_unknown_fields
)]
enum Cell {
    Null,
    Integer(String),
    Real(String),
    Text(String),
    Blob(String),
}

impl Cell {
    fn literal(&self) -> Res<String> {
        match self {
            Self::Null => Ok("NULL".into()),
            Self::Integer(text) => text
                .parse::<i64>()
                .map(|n| n.to_string())
                .map_err(|_| "Invalid SQLite integer.".into()),
            Self::Real(text) => {
                let n = text
                    .parse::<f64>()
                    .map_err(|_| "Invalid SQLite real value.")?;
                if n.is_nan() {
                    return Err("Invalid SQLite real value.".into());
                }
                Ok(if n == f64::INFINITY {
                    "9e999".into()
                } else if n == f64::NEG_INFINITY {
                    "-9e999".into()
                } else {
                    format!("{n:.17e}")
                })
            }
            Self::Text(data) | Self::Blob(data)
                if data.len() <= MAX_CELL * 2 && unhex(data).is_some() =>
            {
                if matches!(self, Self::Text(_)) {
                    Ok(format!("CAST(X'{data}' AS TEXT)"))
                } else {
                    Ok(format!("X'{data}'"))
                }
            }
            _ => Err("Invalid SQLite byte value.".into()),
        }
    }

    fn preview(&self, length: usize) -> PreviewCell {
        let (storage, sample) = match self {
            Self::Null => ("null", String::new()),
            Self::Integer(text) => ("integer", text.clone()),
            Self::Real(text) => ("real", text.clone()),
            Self::Blob(text) => ("blob", text.clone()),
            Self::Text(text) => (
                "text",
                String::from_utf8_lossy(&unhex(text).unwrap_or_default()).into_owned(),
            ),
        };
        PreviewCell {
            storage,
            sample,
            length,
            truncated: length > PREVIEW_BYTES,
        }
    }
}

fn raw_cell(row: &Value, prefix: &str, index: usize) -> Res<(Cell, usize)> {
    let base = format!("{prefix}{index}");
    let data = row[format!("{base}d")]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let cell = match row[format!("{base}t")].as_str() {
        Some("null") => Cell::Null,
        Some("integer") => Cell::Integer(data),
        Some("real") => Cell::Real(data),
        Some("text") => Cell::Text(data),
        Some("blob") => Cell::Blob(data),
        _ => return Err("Unsupported SQLite storage type.".into()),
    };
    let size = row[format!("{base}b")]
        .as_u64()
        .and_then(|size| usize::try_from(size).ok())
        .ok_or("Invalid SQLite field length.")?;
    Ok((cell, size))
}

fn encode_key(scope: &str, key: &[Cell]) -> Res<String> {
    let body =
        serde_json::to_vec(&(scope, key)).map_err(|_| "Cannot encode a selected row key.")?;
    Ok(hex(&body))
}

fn decode_key(token: &str) -> Res<(String, Vec<Cell>)> {
    let bytes = unhex(token).ok_or("Invalid selected row key.")?;
    serde_json::from_slice(&bytes).map_err(|_| "Invalid selected row key.".into())
}

pub fn selection_ok(tokens: &[String]) -> bool {
    (1..=MAX_SELECTION).contains(&tokens.len())
        && tokens.iter().collect::<BTreeSet<_>>().len() == tokens.len()
        && tokens.iter().all(|t| {
            t.len() <= 2048
                && decode_key(t).is_ok_and(|(scope, key)| {
                    scope.len() == 64 && !key.is_empty() && key.len() <= MAX_COLUMNS
                })
        })
}

struct Schema {
    columns: Vec<String>,
    keys: Vec<String>,
}

impl Schema {
    fn fields(&self, prefix: &str, names: &[String], max: usize) -> String {
        names.iter().enumerate().map(|(n, name)| {
            let name = identifier(name);
            format!("typeof({name}) AS {prefix}{n}t, CASE typeof({name}) WHEN 'integer' THEN CAST({name} AS TEXT) WHEN 'real' THEN printf('%!.17g',{name}) WHEN 'text' THEN hex(substr(CAST({name} AS BLOB),1,{max})) WHEN 'blob' THEN hex(substr({name},1,{max})) ELSE NULL END AS {prefix}{n}d, CASE typeof({name}) WHEN 'text' THEN length(CAST({name} AS BLOB)) WHEN 'blob' THEN length({name}) ELSE 0 END AS {prefix}{n}b")
        }).collect::<Vec<_>>().join(",")
    }

    fn select(&self, table: &str, max: usize) -> String {
        format!(
            "SELECT {},{} FROM {}",
            self.fields("c", &self.columns, max),
            self.fields("k", &self.keys, KEY_BYTES),
            identifier(table)
        )
    }

    fn key(&self, row: &Value) -> Res<Option<Vec<Cell>>> {
        let mut keys = Vec::new();
        for n in 0..self.keys.len() {
            let (value, size) = raw_cell(row, "k", n)?;
            if size > KEY_BYTES || value == Cell::Null {
                return Ok(None);
            }
            keys.push(value);
        }
        Ok(Some(keys))
    }
}

#[derive(Serialize)]
pub struct Page {
    columns: Vec<String>,
    rows: Vec<PageRow>,
    offset: usize,
    more: bool,
}

#[derive(Serialize)]
struct PageRow {
    key: Option<String>,
    cells: Vec<PreviewCell>,
}

#[derive(Serialize)]
struct PreviewCell {
    storage: &'static str,
    sample: String,
    length: usize,
    truncated: bool,
}
