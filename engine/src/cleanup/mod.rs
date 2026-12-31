//! Deletes old backups an administrator chose in the console, here and in B2. The plan is
//! `cleanup_plan`, shared with the console; this side reads what is there and carries it out.
//! Nothing here runs unless the console asks.

mod b2;
mod follow;
mod run;
mod scan;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use serde::Deserialize;
use zeroize::Zeroizing;

use crate::cleanup_plan::{Facts, Queue, Task};
use crate::credentials::{Loaded, Store, family};
use crate::paths::{CREDS_ENV, STATE_DIR};
use crate::util::{Res, gc_lock, lock_at, log, read_credentials, unix_now};
use b2::{AUTHORIZE, Api, Key};
use run::{Asked, Site};
use scan::{Places, Source};

const CONSOLE: &str = "/usr/bin/airgap-console";
const MAX_REQUEST: u64 = 4 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asking {
    id: String,
    by: String,
    task: Task,
    #[serde(default)]
    keys: Vec<Pasted>,
    /// Nobody could be asked for a key: copies in B2 wait in the queue for one.
    #[serde(default)]
    wait: bool,
}

type Login = (Zeroizing<String>, Zeroizing<String>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pasted {
    id: String,
    key: String,
    /// When Backblaze ends it, for a key Airgap made.
    #[serde(default)]
    expires: Option<i64>,
}

fn now() -> i64 {
    unix_now().try_into().unwrap_or(i64::MAX)
}

/// What the jobs cover now. Only the console can work that out: it knows the servers, their
/// systems and the rules that pick them.
fn facts() -> Res<Facts> {
    let fail =
        |why: &str| format!("Airgap could not check which systems your jobs back up ({why}).");
    let out = Command::new(CONSOLE)
        .arg("cleanup-facts")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| fail(&e.to_string()))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(fail(said.lines().last().unwrap_or("it gave no reason")));
    }
    serde_json::from_slice(&out.stdout).map_err(|_| fail("the answer was not readable"))
}

fn source(creds: &BTreeMap<String, String>, family: &str) -> Res<Option<Source>> {
    let get = |s: &str| {
        creds
            .get(&format!("{family}_{s}"))
            .filter(|v| !v.is_empty())
            .cloned()
    };
    let (Some(id), Some(key), Some(bucket)) = (get("KEY_ID"), get("APP_KEY"), get("BUCKET")) else {
        return Ok(None);
    };
    let api = Api::connect(
        AUTHORIZE,
        Key {
            id: Zeroizing::new(id),
            secret: Zeroizing::new(key),
        },
    )
    .map_err(|e| format!("The stored B2 key for {bucket} does not work. {e}"))?;
    let bucket = api.bucket(&bucket)?;
    Ok(Some(Source { api, bucket }))
}

/// The passphrase of the image job as rclone wants it in its settings.
fn obscured(pass: Option<&str>) -> Res<Zeroizing<String>> {
    use std::io::Write;
    let pass = pass.ok_or(
        "The passphrase of the VM image exports is not stored here, so they cannot be read.",
    )?;
    let fail = |e: std::io::Error| format!("rclone: {e}");
    let mut child = Command::new("rclone")
        .args(["obscure", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(fail)?;
    child
        .stdin
        .take()
        .ok_or("rclone has no input")?
        .write_all(pass.as_bytes())
        .map_err(fail)?;
    let out = child.wait_with_output().map_err(fail)?;
    let hidden = Zeroizing::new(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    if !out.status.success() || hidden.is_empty() {
        return Err("rclone could not prepare the image passphrase.".into());
    }
    Ok(hidden)
}

/// rclone's crypt over a folder on this server. It never talks to B2.
fn crypt(hidden: &str, over: &Path, args: &[&str]) -> Res<Vec<u8>> {
    let out = Command::new("rclone")
        .args(["--config", "/dev/null"])
        .args(args)
        .env("RCLONE_CONFIG_VMCRYPT_TYPE", "crypt")
        .env("RCLONE_CONFIG_VMCRYPT_REMOTE", over)
        .env("RCLONE_CONFIG_VMCRYPT_PASSWORD", hidden)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("rclone: {e}"))?;
    if !out.status.success() {
        return Err("rclone could not read the image exports.".into());
    }
    Ok(out.stdout)
}

/// Names the image job's files, from the passphrase alone.
fn decode(hidden: &str, names: &[String]) -> Res<BTreeMap<String, String>> {
    decode_batches(names, |args| crypt(hidden, Path::new("/nonexistent"), args))
}

fn decode_batches(
    names: &[String],
    mut run: impl FnMut(&[&str]) -> Res<Vec<u8>>,
) -> Res<BTreeMap<String, String>> {
    // rclone cryptdecode accepts at most ten names, even on a local crypt remote.
    let mut plain = BTreeMap::new();
    for part in names.chunks(10) {
        let mut args = vec!["cryptdecode", "--", "vmcrypt:"];
        args.extend(part.iter().map(String::as_str));
        let out = run(&args)?;
        plain.extend(decoded(&String::from_utf8_lossy(&out)));
    }
    Ok(plain)
}

/// What is in one of its files. The name plays no part in how the content is encrypted, so the
/// copy rclone reads has a plain one.
fn decrypt(hidden: &str, dir: &Path, sealed: &[u8]) -> Res<Vec<u8>> {
    let name = crate::offsite::sigv4::sha256_hex(sealed);
    let copy = dir.join(format!("{name}.bin"));
    let fail = |e: std::io::Error| format!("{}: {e}", copy.display());
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .and_then(|()| fs::write(&copy, sealed))
        .map_err(fail)?;
    let from = format!("vmcrypt:{name}");
    let args = [
        "cat",
        "--crypt-filename-encryption",
        "off",
        "--crypt-directory-name-encryption=false",
        &from,
    ];
    let out = crypt(hidden, dir, &args);
    fs::remove_file(&copy).map_err(fail)?;
    out
}

/// `cryptdecode` prints the name, a tab and what it stands for, or that it failed.
fn decoded(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(a, b)| (a.trim().to_owned(), b.trim().to_owned()))
        .filter(|(_, b)| !b.is_empty() && b != "Failed to decrypt")
        .collect()
}

fn bucket_ok(b: &str) -> bool {
    (3..=63).contains(&b.len())
        && b.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

/// The id a bucket's kept delete key is saved under in the credential store.
fn kept_id(bucket: &str) -> String {
    let digest = crate::repository::checksum(format!("cleanup:{bucket}").as_bytes());
    format!("dst-{}", &digest[..8])
}

/// A delete key an administrator chose to keep, for removals that finish by themselves.
fn kept(logins: &Loaded, bucket: &str) -> Res<Option<Key>> {
    let family = family(&kept_id(bucket));
    let get = |part: &str| logins.get(&format!("{family}_{part}"));
    match (get("KEY_ID")?, get("APP_KEY")?) {
        (Some(id), Some(secret)) => Ok(Some(Key {
            id: Zeroizing::new(id.into()),
            secret: Zeroizing::new(secret.into()),
        })),
        (None, None) => Ok(None),
        _ => Err(format!(
            "The kept key for {bucket} is not complete. Forget it and paste the key again."
        )),
    }
}

fn key_ok(s: &str) -> bool {
    (1..=256).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))
}

fn keep(store: &Store, bucket: &str, id: &str, secret: &str) -> Res<()> {
    let id_of = kept_id(bucket);
    let family = family(&id_of);
    store.write(
        &id_of,
        &[
            (&format!("{family}_KEY_ID"), id),
            (&format!("{family}_APP_KEY"), secret),
        ],
    )
}

/// The one bucket each pasted key is for. Only such a key may stay here: whoever takes over
/// this server could use it.
fn single(site: &Site<'_>, keys: &[Api], pasted: usize) -> Res<Vec<String>> {
    let sources = [site.places.archive, site.places.image];
    keys.iter()
        .take(pasted)
        .map(|api| {
            let only = sources.into_iter().flatten().find(|s| api.only_covers(&s.bucket));
            let only = only.ok_or("Only a key made for one single bucket can be kept here, and this one reaches more. Nothing was deleted.")?;
            site.key(std::slice::from_ref(api), &only.bucket.name)?;
            Ok(only.bucket.name.clone())
        })
        .collect()
}

/// Saves the pasted keys for their buckets and notes it in the queue, for the page.
fn keep_all(
    site: &Site<'_>,
    store: &Store,
    buckets: Vec<String>,
    pasted: &[Login],
    ends: &[Option<i64>],
) -> Res<()> {
    for ((bucket, (id, key)), end) in buckets.into_iter().zip(pasted).zip(ends) {
        keep(store, &bucket, id, key)?;
        let mut q = site.queue()?;
        match end {
            Some(end) => q.made_keys.insert(bucket.clone(), *end),
            None => q.made_keys.remove(&bucket),
        };
        q.kept_keys.insert(bucket);
        site.save(&q)?;
    }
    Ok(())
}

/// The kept keys that have done their work: Airgap made them, and they have ended or no file or
/// rule waits for them.
fn spent(q: &Queue, now: i64) -> Vec<String> {
    let waits = |bucket: &String| {
        let mut steps = q.records.iter().flat_map(|r| &r.steps);
        !q.rules.is_empty() || steps.any(|s| s.file.bucket == *bucket)
    };
    q.made_keys
        .iter()
        .filter(|(bucket, end)| **end <= now || !waits(bucket))
        .map(|(bucket, _)| bucket.clone())
        .collect()
}

/// Drops the keys Airgap made that nothing waits for any more, or that Backblaze has ended.
/// After that a person is asked again if something is left. Returns what to say about keys that
/// still work at Backblaze.
fn drop_spent(site: &Site<'_>, store: &Store) -> Res<String> {
    let mut q = site.queue()?;
    let now = (site.now)();
    let spent = spent(&q, now);
    if spent.is_empty() {
        return Ok(String::new());
    }
    let mut said = String::new();
    for bucket in spent {
        store.remove(&kept_id(&bucket))?;
        q.kept_keys.remove(&bucket);
        if let Some(end) = q.made_keys.remove(&bucket).filter(|end| *end > now) {
            said.push_str(&format!(" {}", let_go(&bucket, end)));
        }
    }
    site.save(&q)?;
    Ok(said)
}

fn let_go(bucket: &str, end: i64) -> String {
    format!(
        "The delete key for {bucket} is gone from this server. Backblaze ends it on {}. Delete it there if you want it gone sooner.",
        &crate::util::rfc3339(u64::try_from(end).unwrap_or(0))[..10]
    )
}

/// One request on stdin. Its last line on stdout is the sentence the console shows.
pub fn main() -> Res<bool> {
    let mut raw = Zeroizing::new(Vec::new());
    std::io::stdin()
        .take(MAX_REQUEST)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    // serde's message can quote the input, and the input can hold a key.
    let ask: Asking =
        serde_json::from_slice(&raw).map_err(|_| "The cleanup request is not valid.")?;
    drop(raw);
    ask.task.check()?;
    let ends: Vec<Option<i64>> = ask.keys.iter().map(|k| k.expires).collect();
    let pasted: Vec<Login> = ask
        .keys
        .into_iter()
        .map(|k| (Zeroizing::new(k.id), Zeroizing::new(k.key)))
        .collect();
    let state = Path::new(STATE_DIR).join("cleanup");
    let cache = state.join("read");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&state)
        .and_then(|()| {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&cache)
        })
        .map_err(|e| format!("{}: {e}", state.display()))?;
    let quick = match ask.task {
        // A rule needs B2 only to check the key that came with it.
        Task::Rule { .. } => pasted.is_empty(),
        Task::Cancel { .. } | Task::Unrule { .. } | Task::ForgetKey { .. } => true,
        _ => false,
    };
    let creds = if quick {
        BTreeMap::new()
    } else {
        read_credentials(CREDS_ENV)?
    };
    let archive = source(&creds, crate::offsite::PRODUCTION_CREDS)?;
    let image = source(&creds, crate::offsite::DEFAULT_CREDS)?
        .filter(|i| archive.as_ref().is_none_or(|a| a.bucket.id != i.bucket.id));
    let pass = creds.get("B2_VMIMAGES_CRYPT_PASS").map(String::as_str);
    let once = OnceLock::new();
    let hidden = || {
        once.get_or_init(|| obscured(pass))
            .as_ref()
            .map_err(String::clone)
    };
    let opened = state.join("opened");
    let site = Site {
        state: &state,
        places: Places {
            archive: archive.as_ref(),
            image: image.as_ref(),
            decode: &|names| decode(hidden()?, names),
            decrypt: &|sealed| decrypt(hidden()?, &opened, sealed),
            cache: &cache,
        },
        open: &crate::store::open_default,
        retire: &|repo, names| {
            let report = crate::backup::delete_chosen(repo, names);
            crate::backup::write_state(repo, None)?;
            report
        },
        mounted: &|| {
            Ok(crate::mount::active()?
                .into_iter()
                .map(|(n, _)| n)
                .collect())
        },
        uncopied: &crate::destinations::awaiting_copy,
        facts: &facts,
        now: &now,
    };
    let asked = Asked {
        id: &ask.id,
        by: &ask.by,
        wait: ask.wait,
    };
    let store = Store::system();
    let queue_lock = || lock_at(&state.join("lock"), false, "the cleanup queue");
    let said = match &ask.task {
        Task::Scan {} => {
            // Backups may run meanwhile; only a collection that moves packs may not.
            let _gc = gc_lock(true)?;
            let e = site.look()?;
            let n: usize = e.repos.iter().map(|r| r.units.len()).sum();
            format!("Looked at {n} backups on this server and in B2.")
        }
        Task::Remove {
            points,
            digest,
            confirm,
            keep_key,
        } => {
            let _job = crate::journal::job("old-backups", None)?;
            let _queue = queue_lock()?;
            let keys = keys(&site, &pasted, &store)?;
            let mut to_keep = Vec::new();
            if *keep_key {
                to_keep = single(&site, &keys, pasted.len())?;
            }
            let ids: BTreeSet<String> = points.iter().cloned().collect();
            let r = run::remove(&site, &asked, &ids, digest, confirm, &keys)?;
            keep_all(&site, &store, to_keep, &pasted, &ends)?;
            let gone = drop_spent(&site, &store)?;
            // The Console deletes a key it made for this run at Backblaze itself.
            let gone = if pasted.is_empty() { &gone } else { "" };
            format!("{}{gone}", run::sentence(&r, r.done.freed()))
        }
        Task::Due {} => {
            let q = site.queue()?;
            if !q.due(now()) && q.rules_note.is_none() {
                println!("cleanup: Nothing is due.");
                return Ok(true);
            }
            let _job = crate::journal::job("old-backups", None)?;
            let _queue = queue_lock()?;
            drop_spent(&site, &store)?;
            let keys = keys(&site, &pasted, &store)?;
            let said = run::due(&site, &asked, &keys)?;
            let gone = drop_spent(&site, &store)?;
            if said.is_empty() {
                format!("Nothing is due.{gone}")
            } else {
                said.join(" ") + &gone
            }
        }
        Task::Cancel { id } => {
            let _queue = queue_lock()?;
            run::cancel(&site, id)?;
            let gone = drop_spent(&site, &store)?;
            format!("Cancelled. What was still waiting stays.{gone}")
        }
        Task::Rule { scope, days } => {
            let _queue = queue_lock()?;
            let keys = if quick {
                vec![]
            } else {
                keys(&site, &pasted, &store)?
            };
            let to_keep = single(&site, &keys, pasted.len())?;
            let name = run::set_rule(&site, &asked, scope, *days)?;
            keep_all(&site, &store, to_keep, &pasted, &ends)?;
            format!(
                "{name}: copies in B2 older than {days} days are now removed once their lock ends. The newest good one always stays."
            )
        }
        Task::Unrule { scope } => {
            let _queue = queue_lock()?;
            run::unset_rule(&site, scope)?;
            let gone = drop_spent(&site, &store)?;
            format!(
                "The rule is off. What it still had waiting stays, and nothing more is removed by it.{gone}"
            )
        }
        Task::ForgetKey { bucket } => {
            let _queue = queue_lock()?;
            if !bucket_ok(bucket) {
                return Err("That is not a bucket name.".into());
            }
            store.remove(&kept_id(bucket))?;
            let mut q = site.queue()?;
            q.kept_keys.remove(bucket);
            let end = q.made_keys.remove(bucket);
            site.save(&q)?;
            match end {
                Some(end) => let_go(bucket, end),
                None => "The kept key is gone from this server. Delete it in Backblaze too.".into(),
            }
        }
    };
    println!("cleanup: {said}");
    Ok(true)
}

/// Pasted keys first, in the order given, then the kept ones.
fn keys(site: &Site<'_>, pasted: &[Login], store: &Store) -> Res<Vec<Api>> {
    let mut out = Vec::new();
    for (id, key) in pasted {
        if !key_ok(id) || !key_ok(key) {
            return Err(
                "That key has characters a B2 key never has. Copy it again. Nothing was deleted."
                    .into(),
            );
        }
        out.push(Api::connect(
            AUTHORIZE,
            Key {
                id: id.clone(),
                secret: key.clone(),
            },
        )?);
    }
    let logins = store.load();
    for s in [site.places.archive, site.places.image]
        .into_iter()
        .flatten()
    {
        match kept(&logins, &s.bucket.name) {
            Ok(None) => {}
            Ok(Some(key)) => match Api::connect(AUTHORIZE, key) {
                Ok(api) => out.push(api),
                Err(e) => log(&format!("cleanup: the kept key for {}: {e}", s.bucket.name)),
            },
            Err(e) => log(&format!("cleanup: {e}")),
        }
    }
    Ok(out)
}
