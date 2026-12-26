//! The whole path against a pretend B2 on this machine and a real small store, with packs
//! shared between a system that is gone and one that is still backed up.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::b2::{Api, Key};
use super::run::{
    Asked, CHANGED, HOLD_UNKNOWN, Site, advance, cancel, due, record, remove, set_rule, unset_rule,
};
use super::scan::{Decrypt, Places, Source, scan};
use crate::cleanup_plan::tests::{self as made, member};
use crate::cleanup_plan::*;
use crate::hash::pseudo_random;
use crate::native_point::{Consistency, Lineage, Workload};
use crate::store::Repo as Store;
use crate::store::retention_guard::{Pins, Points};
use crate::store::tests::{backup, reopen, small_repo};
use crate::testdir::TempDir;
use crate::util::{Res, stamp, unix_now};

const DAY: i64 = 86_400;
const EVERY: &[&str] = &[
    "listBuckets",
    "listFiles",
    "readFiles",
    "readFileRetentions",
    "readFileLegalHolds",
    "deleteFiles",
];
const READS: &[&str] = &[
    "listBuckets",
    "listFiles",
    "readFiles",
    "readFileRetentions",
    "readFileLegalHolds",
];

#[derive(Clone)]
struct Obj {
    key: String,
    id: String,
    body: Vec<u8>,
    at: i64,
    hide: bool,
    until: Option<i64>,
    hold: bool,
}

struct Login {
    id: String,
    can: Vec<String>,
    only: Option<String>,
}

type Surprise = Box<dyn FnOnce(&mut World) + Send>;

#[derive(Default)]
struct World {
    buckets: BTreeMap<String, Vec<Obj>>,
    logins: Vec<Login>,
    next: u64,
    now: i64,
    deletes: Vec<String>,
    /// How far B2's clock is from `now`, or no `Date` header at all.
    drift: Option<i64>,
    /// Runs just before the first delete request is answered.
    surprise: Option<Surprise>,
    /// Delete requests to answer before every further one fails.
    fail_after: Option<usize>,
    /// The version B2 lists but fails to hand out.
    withheld: Option<String>,
    /// A file whose deletion is confirmed but does not happen.
    keeps: Option<String>,
    /// Deletions after which the first login, the stored key, is refused.
    lose_reader_after: Option<usize>,
    reader_lost: bool,
    /// B2 hides every hold, whatever the keys claim they may read.
    mute: bool,
}

impl World {
    fn put(&mut self, bucket: &str, key: &str, body: &[u8], until: Option<i64>) -> String {
        self.next += 1;
        let id = format!("4_z{:06}", self.next);
        let at = self.now;
        self.buckets.entry(bucket.into()).or_default().push(Obj {
            key: key.into(),
            id: id.clone(),
            body: body.into(),
            at,
            hide: false,
            until,
            hold: false,
        });
        id
    }
    fn of(&mut self, bucket: &str, key: &str) -> &mut Obj {
        let all = self.buckets.get_mut(bucket).unwrap();
        all.iter_mut().find(|o| o.key == key).unwrap()
    }
    fn keys(&self, bucket: &str) -> BTreeSet<String> {
        self.buckets[bucket].iter().map(|o| o.key.clone()).collect()
    }
}

#[derive(Clone)]
struct Cloud {
    url: String,
    world: Arc<Mutex<World>>,
}

impl Cloud {
    fn new(now: i64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let world = Arc::new(Mutex::new(World {
            now,
            drift: Some(0),
            ..World::default()
        }));
        world
            .lock()
            .unwrap()
            .buckets
            .insert("archive".into(), vec![]);
        let (at, shared) = (url.clone(), world.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (url, world) = (at.clone(), shared.clone());
                std::thread::spawn(move || answer(stream, &url, &world));
            }
        });
        Self { url, world }
    }
    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }
    fn login(&self, can: &[&str], only: Option<&str>) -> Api {
        let mut w = self.world();
        let id = format!("key{}", w.logins.len());
        w.logins.push(Login {
            id: id.clone(),
            can: can.iter().map(|c| (*c).into()).collect(),
            only: only.map(str::to_owned),
        });
        drop(w);
        Api::connect(
            &format!("{}/b2api/v4/b2_authorize_account", self.url),
            Key {
                id: Zeroizing::new(id),
                secret: Zeroizing::new("made-for-this-test".into()),
            },
        )
        .unwrap()
    }
    fn source(&self, can: &[&str]) -> Source {
        let api = self.login(can, None);
        let bucket = api.bucket("archive").unwrap();
        Source { api, bucket }
    }
}

fn answer(stream: TcpStream, url: &str, world: &Mutex<World>) {
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    if r.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let path = line.split(' ').nth(1).unwrap_or("").to_owned();
    let (mut size, mut auth, mut range) = (0usize, String::new(), None);
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        let Some((k, v)) = h.trim_end().split_once(": ") else {
            break;
        };
        match k.to_ascii_lowercase().as_str() {
            "content-length" => size = v.parse().unwrap(),
            "authorization" => auth = v.into(),
            "range" => {
                let (a, b) = v.trim_start_matches("bytes=").split_once('-').unwrap();
                range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
            }
            _ => {}
        }
    }
    let mut body = vec![0; size];
    r.read_exact(&mut body).unwrap();
    let ask: Value = serde_json::from_slice(&body).unwrap_or_default();
    let mut w = world.lock().unwrap();
    let (status, reply) = respond(&mut w, url, &path, &auth, &ask, range);
    let date = w.drift.map_or_else(String::new, |d| {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs((w.now + d) as u64);
        format!("Date: {}\r\n", httpdate::fmt_http_date(at))
    });
    drop(w);
    let mut s = r.into_inner();
    let _ = write!(
        s,
        "HTTP/1.1 {status} X\r\n{date}Content-Length: {}\r\nConnection: close\r\n\r\n",
        reply.len()
    );
    let _ = s.write_all(&reply);
}

fn respond(
    w: &mut World,
    url: &str,
    path: &str,
    auth: &str,
    ask: &Value,
    range: Option<(usize, usize)>,
) -> (u16, Vec<u8>) {
    let fail = |status, code: &str| {
        (
            status,
            json!({"status": status, "code": code, "message": "x"})
                .to_string()
                .into_bytes(),
        )
    };
    if path.ends_with("/b2_authorize_account") {
        let found = w.logins.iter().find(|l| {
            let plain = format!("{}:made-for-this-test", l.id);
            auth == format!("Basic {}", *super::b2::base64(plain.as_bytes()))
        });
        let Some(l) = found else {
            return fail(401, "unauthorized");
        };
        let only = l
            .only
            .as_ref()
            .map(|b| json!([{"id": format!("id-{b}"), "name": b}]));
        return (
            200,
            json!({"accountId": "acct", "authorizationToken": format!("token-{}", l.id),
            "apiInfo": {"storageApi": {"apiUrl": url, "downloadUrl": url,
                "allowed": {"capabilities": l.can, "buckets": only, "namePrefix": null}}}})
            .to_string()
            .into_bytes(),
        );
    }
    let Some(l) = w.logins.iter().find(|l| auth == format!("token-{}", l.id)) else {
        return fail(401, "bad_auth_token");
    };
    if w.reader_lost && l.id == "key0" {
        return fail(401, "bad_auth_token");
    }
    let can = |c: &str| l.can.iter().any(|x| x == c);
    let (retentions, holds, deletes, reads) = (
        can("readFileRetentions"),
        can("readFileLegalHolds") && !w.mute,
        can("deleteFiles"),
        can("readFiles"),
    );
    let bucket = ask["bucketId"]
        .as_str()
        .unwrap_or("")
        .trim_start_matches("id-")
        .to_owned();
    if path.ends_with("/b2_list_buckets") {
        let name = ask["bucketName"].as_str().unwrap();
        let rows = if w.buckets.contains_key(name) {
            json!([{"bucketId": format!("id-{name}"), "bucketName": name,
                "fileLockConfiguration": {"isClientAuthorizedToRead": true, "value": {"isFileLockEnabled": true}}}])
        } else {
            json!([])
        };
        return (200, json!({"buckets": rows}).to_string().into_bytes());
    }
    if path.ends_with("/b2_list_file_versions") {
        let mut all: Vec<&Obj> = w.buckets[&bucket].iter().collect();
        all.sort_by(|a, b| {
            (&a.key, std::cmp::Reverse(&a.id)).cmp(&(&b.key, std::cmp::Reverse(&b.id)))
        });
        let prefix = ask["prefix"].as_str().unwrap_or("");
        all.retain(|o| o.key.starts_with(prefix));
        let from = ask["startFileId"]
            .as_str()
            .map_or(0, |id| all.iter().position(|o| o.id == id).unwrap());
        // Pages far smaller than asked for, as B2 may send.
        let page = &all[from..all.len().min(from + 3)];
        let next = all.get(from + 3);
        let rows: Vec<Value> = page.iter().map(|o| {
            let seen = |ok: bool, v: Value| json!({"isClientAuthorizedToRead": ok, "value": if ok { v } else { Value::Null }});
            json!({"fileName": o.key, "fileId": o.id, "contentLength": o.body.len(),
                "action": if o.hide { "hide" } else { "upload" }, "uploadTimestamp": o.at * 1000,
                "fileRetention": seen(retentions, json!({"mode": o.until.map(|_| "compliance"), "retainUntilTimestamp": o.until.map(|t| t * 1000)})),
                "legalHold": seen(holds, if o.hold { json!("on") } else { Value::Null })})
        }).collect();
        return (200, json!({"files": rows, "nextFileName": next.map(|o| &o.key), "nextFileId": next.map(|o| &o.id)}).to_string().into_bytes());
    }
    if path.contains("/b2_download_file_by_id?fileId=") {
        let id = path.rsplit('=').next().unwrap();
        if w.withheld.as_deref() == Some(id) {
            return fail(400, "bad_request");
        }
        let (a, b) = range.unwrap();
        return match w.buckets.values().flatten().find(|o| o.id == id) {
            Some(o) if reads => (206, o.body[a..=b.min(o.body.len() - 1)].to_vec()),
            _ => fail(404, "not_found"),
        };
    }
    if path.ends_with("/b2_delete_file_version") {
        if !deletes {
            return fail(401, "unauthorized");
        }
        if let Some(f) = w.surprise.take() {
            f(w);
        }
        if let Some(n) = &mut w.fail_after {
            if *n == 0 {
                return fail(400, "bad_request");
            }
            *n -= 1;
        }
        let (name, id) = (
            ask["fileName"].as_str().unwrap(),
            ask["fileId"].as_str().unwrap(),
        );
        let now = w.now;
        if w.keeps.as_deref() == Some(name) {
            return (200, b"{}".to_vec());
        }
        for objects in w.buckets.values_mut() {
            if let Some(i) = objects.iter().position(|o| o.id == id && o.key == name) {
                if objects[i].hold || objects[i].until.is_some_and(|t| t > now) {
                    return fail(401, "access_denied");
                }
                objects.remove(i);
                w.deletes.push(format!("{name}#{id}"));
                w.reader_lost |= w.lose_reader_after == Some(w.deletes.len());
                return (200, b"{}".to_vec());
            }
        }
        return fail(400, "file_not_present");
    }
    fail(400, "bad_request")
}

/// A store and its offsite copy, with a clock a test can move.
struct Rig {
    dir: TempDir,
    state: TempDir,
    cloud: Cloud,
    start: i64,
    /// What the console would say of the jobs, which a test may change at any moment.
    facts: Arc<Mutex<Facts>>,
}

fn data(seed: u64) -> Vec<u8> {
    pseudo_random(seed, 600 * 1024)
}

impl Rig {
    fn new(tag: &str) -> Self {
        let start = unix_now() as i64;
        Self {
            dir: TempDir::new(tag),
            state: TempDir::new(&format!("{tag}-state")),
            cloud: Cloud::new(start),
            start,
            facts: Arc::new(Mutex::new(facts())),
        }
    }
    fn run(&self, days_ago: i64) -> String {
        stamp((self.start - days_ago * DAY) as u64)
    }
    /// Uploads what B2 lacks, exactly as the nightly copy decides it.
    fn mirror(&self, until: Option<i64>) -> Vec<String> {
        let mut w = self.cloud.world();
        let there = w.keys("archive");
        let mut sent = Vec::new();
        let mut walk = vec![self.dir.0.join("packs"), self.dir.0.join("snapshots")];
        while let Some(d) = walk.pop() {
            for f in std::fs::read_dir(d).unwrap().flatten() {
                if f.path().is_dir() {
                    walk.push(f.path());
                    continue;
                }
                let rel = f
                    .path()
                    .strip_prefix(&self.dir.0)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                let key = format!("airgap-store/{rel}");
                if !there.contains(&key) {
                    w.put("archive", &key, &std::fs::read(f.path()).unwrap(), until);
                    sent.push(key);
                }
            }
        }
        if !there.contains("airgap-store/config.json") {
            let config = std::fs::read(self.dir.0.join("config.json")).unwrap();
            w.put("archive", "airgap-store/config.json", &config, None);
        }
        sent
    }
    fn say(&self, f: Facts) {
        *self.facts.lock().unwrap() = f;
    }
    fn with<T>(&self, source: &Source, f: impl FnOnce(&Site<'_>) -> T) -> T {
        let cache = self.state.0.join("read");
        std::fs::create_dir_all(&cache).unwrap();
        let site = Site {
            state: &self.state.0,
            places: Places {
                archive: Some(source),
                image: None,
                decode: &|_| Ok(BTreeMap::new()),
                decrypt: &|_| Err("no images here".into()),
                cache: &cache,
            },
            open: &|| Ok(reopen(&self.dir)),
            retire: &|repo: &mut Store, names: &[String]| -> Res<Value> {
                let r = repo.collect_after(Pins::default(), Points::Named(names), |_| Ok(()))?;
                serde_json::to_value(r).map_err(|e| e.to_string())
            },
            mounted: &|| Ok(vec![]),
            uncopied: &|| Ok(vec![]),
            facts: &|| Ok(self.facts.lock().unwrap().clone()),
            now: &|| self.cloud.world().now,
        };
        f(&site)
    }
    /// Downloads the whole copy into a new folder and opens it as a store.
    fn restore_from_b2(&self) -> (TempDir, Store) {
        let t = TempDir::new("from-b2");
        std::fs::create_dir_all(t.0.join("tmp")).unwrap();
        std::fs::create_dir_all(t.0.join("snapshots")).unwrap();
        std::fs::create_dir_all(t.0.join("packs")).unwrap();
        for o in &self.cloud.world().buckets["archive"] {
            let Some(rel) = o.key.strip_prefix("airgap-store/") else {
                continue;
            };
            let p = t.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, &o.body).unwrap();
        }
        let repo = reopen(&t);
        (t, repo)
    }
}

fn facts() -> Facts {
    Facts {
        members: vec![member("web", None, "Nightly")],
        ..Facts::default()
    }
}

fn restores(repo: &Store, name: &str, want: &[u8]) {
    let s = repo.load_snapshot(name).unwrap();
    let mut out = Vec::new();
    repo.restore_file(&s.files[0], &mut out).unwrap();
    assert!(out == want, "{name} must restore byte for byte");
}

/// `old` left the jobs. `web` shares data with it, and has one point only B2 still keeps.
struct Pair {
    rig: Rig,
    old: [String; 2],
    web: [(String, Vec<u8>); 3],
}

fn pair(tag: &str, until: impl Fn(i64) -> Option<i64>) -> Pair {
    let rig = Rig::new(tag);
    let mut repo = small_repo(&rig.dir);
    let (common, only_old, first, second) = (data(1), data(2), data(3), data(4));
    let join = |parts: &[&[u8]]| parts.concat();
    let old = [
        backup(
            &mut repo,
            "old",
            &rig.run(40),
            &[("disk", &join(&[&common, &only_old]))],
        )
        .name(),
        backup(
            &mut repo,
            "old",
            &rig.run(39),
            &[("disk", &join(&[&only_old, &common, b"more"]))],
        )
        .name(),
    ];
    let web = [
        (30, join(&[&common, &first])),
        (3, join(&[&common, &second])),
        (1, join(&[&second, &common, b"new"])),
    ]
    .map(|(day, bytes)| {
        (
            backup(&mut repo, "web", &rig.run(day), &[("disk", &bytes)]).name(),
            bytes,
        )
    });
    rig.mirror(until(rig.start));
    // The schedule let the oldest point of `web` go here; its copy in B2 stayed.
    repo.collect_after(
        Pins::default(),
        Points::Named(std::slice::from_ref(&web[0].0)),
        |_| Ok(()),
    )
    .unwrap();
    rig.mirror(until(rig.start));
    Pair { rig, old, web }
}

fn pick(e: &Evidence, system: &str) -> BTreeSet<String> {
    let units = e.repos.iter().flat_map(|r| &r.units);
    units
        .filter(|u| u.system == system)
        .map(|u| u.id.clone())
        .collect()
}

/// `old` is in a job again.
fn back() -> Facts {
    let mut f = facts();
    f.members.push(member("old", None, "Weekly"));
    f
}

fn asked(id: &str) -> Asked<'_> {
    Asked {
        id,
        by: "sam",
        wait: false,
    }
}

fn approve(site: &Site<'_>, ids: &BTreeSet<String>, keys: &[Api]) -> Res<Record> {
    let e = site.look()?;
    let p = plan(&e, &(site.facts)()?, (site.now)(), ids)?;
    remove(site, &asked("act-1"), ids, &p.digest, &p.confirm, keys)
}

fn receipts(state: &Path) -> Vec<Receipt> {
    let text = std::fs::read_to_string(state.join("receipts.jsonl")).unwrap_or_default();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

impl Pair {
    fn web_is_whole(&self) {
        let here = reopen(&self.rig.dir);
        assert!(here.verify().errors.is_empty());
        for (name, bytes) in &self.web[1..] {
            restores(&here, name, bytes);
        }
        let (_keep, there) = self.rig.restore_from_b2();
        assert!(there.verify().errors.is_empty());
        for (name, bytes) in &self.web {
            restores(&there, name, bytes);
        }
    }
    fn old_in_b2(&self) -> usize {
        let keys = self.rig.cloud.world().keys("archive");
        self.old
            .iter()
            .filter(|n| keys.contains(&format!("airgap-store/snapshots/{n}.snap")))
            .count()
    }
}

#[test]
fn a_retired_system_goes_and_the_one_sharing_its_data_restores_from_both_places() {
    let p = pair("retired", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, Some("archive"))];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        let before: usize = p.rig.cloud.world().buckets["archive"]
            .iter()
            .map(|o| o.body.len())
            .sum();
        let r = approve(site, &pick(&e, "old"), &keys).unwrap();
        assert_eq!((r.steps.len(), r.note.as_deref()), (0, None));
        assert_eq!(r.done.local.len(), 2);
        let after: usize = p.rig.cloud.world().buckets["archive"]
            .iter()
            .map(|o| o.body.len())
            .sum();
        let removed: u64 = r.done.removed.iter().map(|g| g.bytes).sum();
        assert_eq!((before - after) as u64, removed);
        assert!(
            removed > 256 * 1024,
            "whole packs of its own went, not only its manifests"
        );
        // A manifest goes before any of its packs.
        let order = p.rig.cloud.world().deletes.clone();
        let first_pack = order.iter().position(|k| k.contains("/packs/")).unwrap();
        assert!(
            order[..first_pack]
                .iter()
                .filter(|k| k.contains("_old"))
                .count()
                == 2
        );
        assert!(site.queue().unwrap().records.is_empty());
        let line = receipts(site.state).pop().unwrap();
        assert!(line.proven && line.by == "sam" && line.done.removed == r.done.removed);
    });
    assert_eq!(p.old_in_b2(), 0);
    let again = p.rig.mirror(None);
    assert!(
        !again.iter().any(|k| k.contains("_old")),
        "the next copy brings nothing back"
    );
    p.web_is_whole();
}

#[test]
fn a_connected_system_no_job_reads_goes_and_the_other_one_restores() {
    let rig = Rig::new("servers");
    let mut repo = small_repo(&rig.dir);
    let vm = |source: &str, name: &str| Workload {
        lineage: Lineage {
            platform: "proxmox".into(),
            source: source.into(),
            instance: Some("cluster".into()),
            object: "qemu:101".into(),
            identity: format!("gen-{source}"),
        },
        name: name.into(),
        label: "PVE".into(),
        consistency: Some(Consistency::Quiesced),
        coordinated_storage: None,
        origin: None,
        server: None,
    };
    let (web, nas) = (vm("sys-1", "web01"), vm("sys-2", "nas"));
    let (common, kept) = (data(1), [data(1), data(3)].concat());
    let mut save = |w: &Workload, days: i64, bytes: &[u8]| {
        let at = (rig.start - days * DAY) as u64;
        let saved = crate::native::ingest(&mut repo, w.clone(), bytes, bytes.len() as u64, at);
        saved.unwrap().snapshot
    };
    let gone = [
        save(&web, 9, &[&common[..], &data(2)].concat()),
        save(&web, 3, &[&common[..], &data(4)].concat()),
    ];
    let stays = save(&nas, 2, &kept);
    rig.mirror(None);
    // This server let the newest one of web01 go, so only B2 can say what it was.
    repo.collect_after(Pins::default(), Points::Named(&gone[1..]), |_| Ok(()))
        .unwrap();
    let slot = web.lineage.slot().unwrap();
    let mut server = web.clone();
    server.lineage.platform = "server".into();
    let names = super::scan::whose(server).names;
    assert_eq!(names, ["PVE", "web01"], "a server goes by its connection");
    let covers = |w: &Workload| {
        let native = Native::of(&w.lineage, vec![w.name.clone()]);
        Facts {
            members: vec![made::runs(native, "Nightly")],
            ..Facts::default()
        }
    };
    let s = rig.cloud.source(READS);
    let keys = [rig.cloud.login(EVERY, None)];
    rig.with(&s, |site| {
        let e = site.look().unwrap();
        for u in e.repos[0].units.iter().filter(|u| u.system == slot) {
            let native = u.native.as_ref().unwrap();
            assert_eq!(
                (u.label.as_str(), native.source.as_str()),
                ("web01", "sys-1")
            );
        }
        rig.say(covers(&web));
        assert!(approve(site, &pick(&e, &slot), &keys).is_err());
        rig.say(covers(&nas));
        assert!(approve(site, &pick(&e, &nas.lineage.slot().unwrap()), &keys).is_err());
        approve(site, &pick(&e, &slot), &keys).unwrap();
    });
    let left = rig.cloud.world().keys("archive");
    assert!(!left.iter().any(|k| k.contains(&slot)), "{left:?}");
    let here = reopen(&rig.dir);
    assert_eq!(here.list_snapshots().unwrap().join(" "), stays);
    restores(&here, &stays, &kept);
    let (_dir, there) = rig.restore_from_b2();
    assert!(there.verify().errors.is_empty());
    restores(&there, &stays, &kept);
}

#[test]
fn locked_copies_wait_for_their_own_dates_and_then_go() {
    let p = pair("locked", |now| Some(now + 5 * DAY));
    let late = format!("airgap-store/snapshots/{}.snap", p.old[1]);
    let start = p.rig.start;
    p.rig.cloud.world().of("archive", &late).until = Some(start + 9 * DAY);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        // Nothing may go from B2 yet, so no key is needed to approve it.
        let r = approve(site, &pick(&e, "old"), &[]).unwrap();
        assert_eq!((r.done.local.len(), r.done.removed.len()), (2, 0));
        let dates: Vec<i64> = r.later().iter().map(|l| l.at).collect();
        assert_eq!(dates, [start + 5 * DAY, start + 9 * DAY]);
        assert!(p.rig.mirror(None).iter().all(|k| !k.contains("_old")));
        for (day, left) in [(4, 2), (5, 1), (8, 1), (9, 0)] {
            p.rig.cloud.world().now = start + day * DAY;
            due(site, &asked("timer"), &keys).unwrap();
            assert_eq!(p.old_in_b2(), left, "day {day}");
            p.web_is_whole();
        }
        assert!(site.queue().unwrap().records.is_empty());
        assert!(receipts(site.state).iter().all(|r| r.proven));
    });
}

#[test]
fn nothing_goes_when_the_review_no_longer_holds() {
    let p = pair("changed", |_| None);
    let s = p.rig.cloud.source(READS);
    let f = facts();
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        let ids = pick(&e, "old");
        let plan = plan(&e, &f, p.rig.start, &ids).unwrap();
        let go = |digest: &str, confirm: &str, keys: &[Api]| {
            remove(site, &asked("act"), &ids, digest, confirm, keys).unwrap_err()
        };
        assert!(go(&"0".repeat(64), "old", &keys).contains("Something changed"));
        assert!(go(&plan.digest, "web", &keys).contains("Type old"));
        assert!(go(&plan.digest, "old", &[]).contains("needs a B2 key"));
        let weak = [p.rig.cloud.login(READS, None)];
        assert!(go(&plan.digest, "old", &weak).contains("may not delete"));
        p.rig.say(back());
        assert!(go(&plan.digest, "old", &keys).contains("newest backup"));
        p.rig.say(f.clone());
        let key = format!("airgap-store/snapshots/{}.snap", p.old[0]);
        let mut w = p.rig.cloud.world();
        let body = w.of("archive", &key).body.clone();
        w.put("archive", &key, &body, None);
        drop(w);
        assert!(go(&plan.digest, "old", &keys).contains("Something changed"));
    });
    assert!(p.rig.cloud.world().deletes.is_empty());
    assert_eq!(reopen(&p.rig.dir).list_snapshots().unwrap().len(), 4);
}

/// Approves one old point of `web` that only B2 has, with something changed first.
fn delete_time(
    tag: &str,
    reads: &[&str],
    deletes: &[&str],
    change: impl FnOnce(&mut World, &str) + Send + 'static,
) -> (Pair, Res<Record>) {
    let p = pair(tag, |_| None);
    let s = p.rig.cloud.source(reads);
    let keys = [p.rig.cloud.login(deletes, None)];
    let f = facts();
    let r = p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        let unit = e.repos[0]
            .units
            .iter()
            .find(|u| u.name == p.web[0].0)
            .unwrap();
        let ids = BTreeSet::from([unit.id.clone()]);
        let plan = plan(&e, &f, p.rig.start, &ids).unwrap();
        let mut r = record("act-1", "sam", None, p.rig.start, plan);
        // After the list was read again, and before the file itself is.
        let key = unit.lead[0].key.clone();
        change(&mut p.rig.cloud.world(), &key);
        site.save(&Queue {
            records: vec![r.clone()],
            ..Queue::default()
        })
        .unwrap();
        advance(site, &mut r, e, &keys).map(|_| r)
    });
    (p, r)
}

#[test]
fn a_lock_made_longer_at_the_last_moment_is_respected() {
    let (p, r) = delete_time("extended", READS, EVERY, |w, key| {
        let until = w.now + 20 * DAY;
        w.of("archive", key).until = Some(until);
    });
    let r = r.unwrap();
    assert!(r.done.removed.is_empty());
    assert!(
        r.note.as_deref().unwrap().contains("longer"),
        "{:?}",
        r.note
    );
    assert_eq!(r.steps[0].at, p.rig.start + 20 * DAY);
    assert!(p.rig.cloud.world().deletes.is_empty());
    p.web_is_whole();
}

#[test]
fn a_hold_nobody_can_read_counts_as_held() {
    let blind: Vec<&str> = READS
        .iter()
        .copied()
        .filter(|c| *c != "readFileLegalHolds")
        .collect();
    let blind_delete: Vec<&str> = EVERY
        .iter()
        .copied()
        .filter(|c| *c != "readFileLegalHolds")
        .collect();
    // Neither key can read it: nothing is asked of B2 at all.
    let (p, r) = delete_time("hold-blind", &blind, &blind_delete, |_, _| {});
    assert!(r.unwrap().note.unwrap().contains("readFileLegalHolds"));
    assert!(p.rig.cloud.world().deletes.is_empty());
    // Both keys claim they can, and B2 answers neither.
    let (p, r) = delete_time("hold-mute", READS, EVERY, |w, _| w.mute = true);
    let r = r.unwrap();
    assert_eq!(r.done.kept[0].why, HOLD_UNKNOWN);
    assert!(p.rig.cloud.world().deletes.is_empty() && r.done.removed.is_empty());
    // Only the delete key can, and it says no hold.
    let (p, r) = delete_time("hold-delete-key", &blind, EVERY, |_, _| {});
    assert!(r.unwrap().done.removed.len() > 1);
    p.rig.cloud.world().deletes.clear();
    // Only the stored key can, and it says there is one.
    let (p, r) = delete_time("hold-on", READS, &blind_delete, |w, key| {
        w.of("archive", key).hold = true
    });
    let r = r.unwrap();
    assert_eq!(r.done.kept[0].why, HELD);
    assert!(p.rig.cloud.world().deletes.is_empty());
    assert!(r.next().is_none(), "nothing waits for ever: {r:?}");
    p.web_is_whole();
}

#[test]
fn a_version_nobody_approved_is_never_deleted() {
    fn again(w: &mut World, key: &str) {
        let body = w.of("archive", key).body.clone();
        w.put("archive", key, &body, None);
    }
    // Uploaded after the last list and before the file is read.
    let (p, r) = delete_time("version-late", READS, EVERY, again);
    let r = r.unwrap();
    assert_eq!(r.done.kept[0].why, CHANGED);
    assert!(p.rig.cloud.world().deletes.is_empty() && r.next().is_none());
    // Uploaded while the removal waited for a lock.
    let p = pair("version-queued", |now| Some(now + 5 * DAY));
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        approve(site, &pick(&e, "old"), &keys).unwrap();
        let mut w = p.rig.cloud.world();
        w.now += 6 * DAY;
        for n in &p.old {
            again(&mut w, &format!("airgap-store/snapshots/{n}.snap"));
        }
        drop(w);
        due(site, &asked("timer"), &keys).unwrap();
        assert!(p.rig.cloud.world().deletes.is_empty());
        assert!(site.queue().unwrap().records.is_empty());
        let line = receipts(site.state).pop().unwrap();
        assert_eq!(line.done.kept[0].why, CHANGED);
        assert_eq!(line.systems, ["old"]);
    });
    p.web_is_whole();
}

#[test]
fn a_pack_a_kept_backup_uses_again_stays() {
    let p = pair("reused", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        // A copy of the manifest under another date: a kept point that needs the same packs.
        let unit = e.repos[0]
            .units
            .iter()
            .find(|u| u.name == p.web[0].0)
            .unwrap();
        let (_dir, repo) = p.rig.restore_from_b2();
        let mut twin = repo.load_snapshot(&unit.name).unwrap();
        twin.run = p.rig.run(29);
        let made = TempDir::new("twin");
        let small = small_repo(&made);
        small.save_snapshot(&twin).unwrap();
        let body = std::fs::read(
            made.0
                .join("snapshots")
                .join(format!("{}.snap", twin.name())),
        )
        .unwrap();
        let key = format!("airgap-store/snapshots/{}.snap", twin.name());
        p.rig.cloud.world().surprise = Some(Box::new(move |w| {
            w.put("archive", &key, &body, None);
        }));
        let r = approve(site, &BTreeSet::from([unit.id.clone()]), &keys).unwrap();
        assert!(
            r.done.kept.iter().any(|k| k.why.contains("uses it now")),
            "{:?}",
            r.done.kept
        );
        assert_eq!(r.done.removed.len(), 1, "only the approved manifest");
        let (_dir, there) = p.rig.restore_from_b2();
        restores(&there, &twin.name(), &p.web[0].1);
    });
}

#[test]
fn an_interrupted_run_leaves_nothing_that_only_looks_usable_and_finishes_later() {
    for stop in 0..5 {
        let p = pair("interrupted", |_| None);
        let s = p.rig.cloud.source(READS);
        let keys = [p.rig.cloud.login(EVERY, None)];
        p.rig.with(&s, |site| {
            let e = site.look().unwrap();
            p.rig.cloud.world().fail_after = Some(stop);
            let r = approve(site, &pick(&e, "old"), &keys).unwrap();
            assert!(
                !r.steps.is_empty() && r.note.is_some(),
                "stopped after {stop}"
            );
            // Whatever is still listed still restores.
            let (_dir, there) = p.rig.restore_from_b2();
            assert!(there.verify().errors.is_empty(), "stopped after {stop}");
            p.web_is_whole();
            p.rig.cloud.world().fail_after = None;
            due(site, &asked("timer"), &keys).unwrap();
            assert!(site.queue().unwrap().records.is_empty());
        });
        assert_eq!(p.old_in_b2(), 0);
        p.web_is_whole();
    }
}

#[test]
fn a_run_that_cannot_look_again_still_gets_its_receipt() {
    let p = pair("receipt", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    let f = facts();
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        let ids = pick(&e, "old");
        // The key that reads the bucket stops working after the last deletion.
        let files = plan(&e, &f, p.rig.start, &ids).unwrap().steps.len();
        p.rig.cloud.world().lose_reader_after = Some(files);
        assert!(approve(site, &ids, &keys).is_err());
        assert!(receipts(site.state).is_empty());
        assert_eq!(site.queue().unwrap().records[0].done.removed.len(), files);
        p.rig.cloud.world().reader_lost = false;
        due(site, &asked("timer"), &keys).unwrap();
        let line = receipts(site.state).pop().unwrap();
        assert!(line.proven && line.done.removed.len() == files && line.done.local.len() == 2);
        assert!(site.queue().unwrap().records.is_empty());
    });
    p.web_is_whole();
}

#[test]
fn cancelling_keeps_what_was_waiting() {
    let p = pair("cancel", |now| Some(now + 5 * DAY));
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        approve(site, &pick(&e, "old"), &keys).unwrap();
        assert!(
            approve(site, &pick(&e, "old"), &keys)
                .unwrap_err()
                .contains("already waiting")
        );
        cancel(site, "act-1").unwrap();
        assert!(cancel(site, "act-1").is_err());
        p.rig.cloud.world().now += 30 * DAY;
        due(site, &asked("timer"), &keys).unwrap();
        assert!(receipts(site.state).pop().unwrap().cancelled);
    });
    assert_eq!(p.old_in_b2(), 2);
    p.web_is_whole();
}

#[test]
fn a_system_backed_up_again_leaves_the_queue() {
    let p = pair("again", |now| Some(now + 5 * DAY));
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        approve(site, &pick(&e, "old"), &keys).unwrap();
        p.rig.cloud.world().now += 6 * DAY;
        p.rig.say(back());
        let said = due(site, &asked("timer"), &keys).unwrap().join(" ");
        assert!(said.contains("stays after all"), "{said}");
    });
    assert_eq!(p.old_in_b2(), 2);
    p.web_is_whole();
}

#[test]
fn a_standing_rule_removes_old_copies_and_never_the_newest() {
    let p = pair("rule", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        site.look().unwrap();
        let of = |system: &str| system_id(&(0, system.into()));
        let refused = set_rule(site, &asked("rule"), &of("web"), 7).unwrap_err();
        assert!(refused.contains("backed up by Nightly"), "{refused}");
        for scope in [&of("old"), "old-points"] {
            set_rule(site, &asked("rule"), scope, 7).unwrap();
        }
        // Without a key a rule does nothing and says what it needs.
        due(site, &asked("timer"), &[]).unwrap();
        assert!(p.rig.cloud.world().deletes.is_empty());
        assert!(
            site.queue()
                .unwrap()
                .rules_note
                .unwrap()
                .contains("needs a B2 key")
        );
        // The same day, once someone brings the key it asked for.
        due(site, &asked("act"), &keys).unwrap();
        assert!(site.queue().unwrap().rules_note.is_none());
        let keys_left = p.rig.cloud.world().keys("archive");
        let has = |n: &str| keys_left.contains(&format!("airgap-store/snapshots/{n}.snap"));
        assert!(!has(&p.web[0].0), "the old copy only B2 had");
        assert!(has(&p.web[1].0) && has(&p.web[2].0));
        assert!(
            has(&p.old[0]) && has(&p.old[1]),
            "this server still keeps these"
        );
        let line = receipts(site.state).pop().unwrap();
        assert!(line.rule.unwrap().starts_with("Old copies in B2"));
        let gone: Vec<_> = line.backups.iter().map(|b| b.system.as_str()).collect();
        assert_eq!(gone, ["web"], "the page names what a rule removed");
    });
}

#[test]
fn a_queued_removal_waits_out_a_server_list_that_is_not_current() {
    let p = pair("waits", |now| Some(now + 5 * DAY));
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    let f = facts();
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        approve(site, &pick(&e, "old"), &keys).unwrap();
        p.rig.cloud.world().now += 6 * DAY;
        let mut blind = facts();
        blind.stale.push("vCenter".into());
        p.rig.say(blind);
        due(site, &asked("timer"), &keys).unwrap();
        p.rig.say(f.clone());
        let waiting = site.queue().unwrap().records;
        assert!(
            waiting[0]
                .note
                .as_deref()
                .unwrap()
                .contains("vCenter is out of date")
        );
        assert_eq!(p.old_in_b2(), 2);
        due(site, &asked("timer"), &keys).unwrap();
        assert!(site.queue().unwrap().records.is_empty());
    });
    assert_eq!(p.old_in_b2(), 0);
}

#[test]
fn an_old_version_never_comes_back_as_the_current_one() {
    let p = pair("versions", |_| None);
    let key = format!("airgap-store/snapshots/{}.snap", p.old[0]);
    let (older, newer) = {
        let mut w = p.rig.cloud.world();
        let first = w.of("archive", &key).id.clone();
        let body = w.of("archive", &key).body.clone();
        w.now += 60;
        let second = w.put("archive", &key, &body, None);
        w.now += 60;
        let marker = w.put("archive", &key, b"", None);
        w.buckets
            .get_mut("archive")
            .unwrap()
            .iter_mut()
            .find(|o| o.id == marker)
            .unwrap()
            .hide = true;
        w.now -= 120;
        (first, [second, marker])
    };
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        approve(site, &pick(&e, "old"), &keys).unwrap();
    });
    let order = p.rig.cloud.world().deletes.clone();
    let at = |id: &str| order.iter().position(|d| d.ends_with(id)).unwrap();
    assert!(
        at(&older) < at(&newer[0]) && at(&newer[0]) < at(&newer[1]),
        "the marker that hides them goes last"
    );
}

#[test]
fn workstation_runs_and_tests_and_strangers_are_told_apart() {
    let rig = Rig::new("others");
    small_repo(&rig.dir);
    let run = |days, tag: &str| format!("{}-{tag}", rig.run(days));
    let (old, new, open) = (run(60, "00000001"), run(2, "00000002"), run(0, "00000003"));
    let pack = |c: &str| c.repeat(32);
    let root = "hosts/desk";
    {
        let mut w = rig.cloud.world();
        w.now -= 60 * DAY;
        for c in ["a", "b", "c"] {
            w.put(
                "archive",
                &format!("{root}/packs/{}.pack", pack(c)),
                &[0; 1000],
                None,
            );
        }
        w.put("archive", &format!("{root}/repository.json"), b"{}", None);
        for (name, packs) in [(&old, ["a", "b"]), (&new, ["b", "b"])] {
            let refs: Vec<_> = packs.iter().map(|c| json!({"name": pack(c)})).collect();
            let record = json!({"run": name, "packs": refs}).to_string();
            w.put(
                "archive",
                &format!("{root}/runs/{name}/success.json"),
                record.as_bytes(),
                None,
            );
            w.put(
                "archive",
                &format!("{root}/runs/{name}/tree.manifest"),
                b"tree",
                None,
            );
        }
        w.put(
            "archive",
            &format!("{root}/runs/{open}/start.json"),
            b"{}",
            None,
        );
        let test = format!("benchmarks/airgap/nvme/{}", "0".repeat(16));
        w.put(
            "archive",
            &format!("{test}/packs/{}.pack", pack("d")),
            &[0; 50],
            None,
        );
        w.put(
            "archive",
            &format!("{test}/runs/{old}/success.json"),
            b"{}",
            None,
        );
        w.put("archive", "gitea/dump.zip", &[0; 7], None);
        w.now += 60 * DAY;
    }
    let s = rig.cloud.source(READS);
    let keys = [rig.cloud.login(EVERY, None)];
    let f = facts();
    rig.with(&s, |site| {
        let e = site.look().unwrap();
        assert_eq!(e.managed.len(), 1);
        assert_eq!(
            (e.managed[0].label.as_str(), e.managed[0].bytes),
            ("gitea", 7)
        );
        let units: Vec<&Unit> = e.repos.iter().flat_map(|r| &r.units).collect();
        let desk: Vec<_> = units.iter().filter(|u| u.label == "desk").collect();
        assert_eq!(desk.len(), 2, "the open run is not offered");
        assert!(
            units
                .iter()
                .any(|u| u.label.starts_with("Speed test of nvme"))
        );
        assert!(plan(&e, &f, rig.start, &BTreeSet::from([desk[1].id.clone()])).is_err());
        let ids = BTreeSet::from([desk[0].id.clone()]);
        approve(site, &ids, &keys).unwrap();
    });
    let left = rig.cloud.world().keys("archive");
    assert!(!left.contains(&format!("{root}/packs/{}.pack", pack("a"))));
    assert!(
        left.contains(&format!("{root}/packs/{}.pack", pack("b"))),
        "the newest run uses it"
    );
    assert!(
        left.contains(&format!("{root}/packs/{}.pack", pack("c"))),
        "nobody knows whose it is"
    );
    let order = rig.cloud.world().deletes.clone();
    assert!(
        order[0].contains("success.json") && order[1].contains("tree.manifest"),
        "{order:?}"
    );
}

#[test]
fn image_exports_are_named_and_removed_descriptor_first() {
    let rig = Rig::new("images");
    small_repo(&rig.dir);
    let stamp = rig.run(90);
    let names: BTreeMap<String, String> = [
        ("e1", format!("old/{stamp}/old.ovf")),
        ("e2", format!("old/{stamp}/disk-0.vmdk")),
        ("e3", "vcenter-dr/file".into()),
    ]
    .map(|(a, b)| (a.to_owned(), b))
    .into();
    {
        let mut w = rig.cloud.world();
        w.now -= 90 * DAY;
        for (k, n) in [("e1", 5), ("e2", 500), ("e3", 9), ("e4", 1)] {
            w.put("archive", k, &vec![1; n], None);
        }
        w.now += 90 * DAY;
    }
    let s = rig.cloud.source(READS);
    let cache = rig.state.0.join("read");
    let decode = |_: &[String]| Ok(names.clone());
    let places = Places {
        archive: None,
        image: Some(&s),
        decode: &decode,
        decrypt: &|_| Ok(ovf(&["disk-0.vmdk"])),
        cache: &cache,
    };
    let e = scan(&reopen(&rig.dir), (&[], &[]), &places, rig.start).unwrap();
    let labels: Vec<_> = e.managed.iter().map(|m| m.label.as_str()).collect();
    assert_eq!(labels, ["Files Airgap cannot name", "vcenter-dr"]);
    let p = plan(&e, &Facts::default(), rig.start, &pick(&e, "old")).unwrap();
    let keys: Vec<_> = p.steps.iter().map(|s| s.file.key.as_str()).collect();
    assert_eq!(
        (keys, p.sums.now, p.confirm.as_str()),
        (vec!["e1", "e2"], 505, "old")
    );
}

/// Nothing in the engine's store may be offered, and no list of unused data may exist.
fn stops_the_store(p: &Pair, site: &Site<'_>) {
    let e = site.look().unwrap();
    let why = e.repos[0].blocked.clone().expect("the store is blocked");
    assert!(why.contains("could not be read"), "{why}");
    assert!(loose(&e).is_empty());
    assert!(plan(&e, &facts(), p.rig.start, &pick(&e, "old")).is_err());
}

/// The packs offered as data no backup uses.
fn loose(e: &Evidence) -> Vec<String> {
    let units = e.repos[0].units.iter().filter(|u| u.kind == Kind::Loose);
    units
        .flat_map(|u| &u.packs)
        .map(|i| e.repos[0].packs[*i as usize].name.clone())
        .collect()
}

#[test]
fn a_backup_that_cannot_be_read_stops_the_whole_store() {
    // One only B2 still has, and one this server has too.
    for point in [0, 1] {
        for withheld in [false, true] {
            let p = pair("damaged", |_| None);
            let key = format!("airgap-store/snapshots/{}.snap", p.web[point].0);
            {
                let mut w = p.rig.cloud.world();
                let o = w.of("archive", &key);
                if withheld {
                    w.withheld = Some(o.id.clone());
                } else {
                    o.body[40] ^= 1;
                }
            }
            let s = p.rig.cloud.source(READS);
            p.rig.with(&s, |site| stops_the_store(&p, site));
        }
    }
}

#[test]
fn a_cache_that_keeps_nothing_changes_no_answer() {
    let p = pair("uncached", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let cached = |id: &str| {
            let name = crate::offsite::sigv4::sha256_hex(id.as_bytes());
            site.places.cache.join(name)
        };
        let ids: Vec<String> = {
            let w = p.rig.cloud.world();
            w.buckets["archive"].iter().map(|o| o.id.clone()).collect()
        };
        // A folder in the way of each file lets no write through, whoever runs this.
        for id in &ids {
            std::fs::create_dir(cached(id).with_extension("tmp")).unwrap();
        }
        let e = site.look().unwrap();
        assert!(ids.iter().all(|id| !cached(id).exists()));
        assert_eq!((e.repos[0].blocked.as_deref(), loose(&e)), (None, vec![]));
        let first = |e: &Evidence| {
            let mut units = e.repos[0].units.iter();
            units.find(|u| u.name == p.web[0].0).cloned().unwrap()
        };
        assert!(first(&e).good && !first(&e).packs.is_empty());
        approve(site, &pick(&e, "old"), &keys).unwrap();
        // Then one that works, and one whose files were damaged.
        for id in &ids {
            std::fs::remove_dir(cached(id).with_extension("tmp")).unwrap();
        }
        let e = site.look().unwrap();
        let kept: Vec<_> = ids.iter().filter(|id| cached(id).exists()).collect();
        assert!(!kept.is_empty());
        for id in kept {
            let mut bytes = std::fs::read(cached(id)).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            std::fs::write(cached(id), bytes).unwrap();
        }
        let again = site.look().unwrap();
        assert_eq!(again.repos, e.repos);
        assert_eq!(again.repos[0].blocked, None);
    });
    assert_eq!(p.old_in_b2(), 0);
    p.web_is_whole();
}

#[test]
fn a_copy_in_b2_answers_for_itself_and_not_the_point_here() {
    let p = pair("differs", |_| None);
    // A point here with the name of one that only B2 kept, made of other data.
    let name = &p.web[0].0;
    let mut repo = reopen(&p.rig.dir);
    let made = backup(&mut repo, "web", &p.rig.run(30), &[("disk", &data(8))]);
    assert_eq!(made.name(), *name);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        assert_eq!((e.repos[0].blocked.as_deref(), loose(&e)), (None, vec![]));
        approve(site, &pick(&e, "old"), &keys).unwrap();
    });
    restores(&reopen(&p.rig.dir), name, &data(8));
    p.web_is_whole();
}

#[test]
fn a_data_file_in_b2_is_not_the_one_here_when_its_size_differs() {
    let p = pair("cut", |_| None);
    let s = p.rig.cloud.source(READS);
    p.rig.with(&s, |site| {
        let of = |e: &Evidence| {
            let units = e.repos[0].units.iter();
            units
                .filter(|u| u.system == "web")
                .cloned()
                .collect::<Vec<_>>()
        };
        let e = site.look().unwrap();
        assert!(of(&e).iter().all(|u| u.good));
        let last = of(&e).pop().unwrap();
        let pack = &e.repos[0].packs[*last.packs.last().unwrap() as usize];
        let key = pack.remote.as_ref().unwrap().key.clone();
        assert!(pack.local.is_some());
        p.rig.cloud.world().of("archive", &key).body.truncate(9);
        assert!(!of(&site.look().unwrap()).pop().unwrap().good);
    });
}

#[test]
fn data_that_is_only_hidden_is_not_called_unused() {
    let p = pair("hidden", |_| None);
    let s = p.rig.cloud.source(READS);
    p.rig.with(&s, |site| {
        let of = |e: &Evidence| {
            let mut units = e.repos[0].units.iter();
            units.find(|u| u.name == p.web[0].0).cloned().unwrap()
        };
        let e = site.look().unwrap();
        let only = of(&e)
            .packs
            .into_iter()
            .map(|i| &e.repos[0].packs[i as usize]);
        let pack = only.into_iter().find(|k| k.local.is_none()).unwrap();
        let key = pack.remote.as_ref().unwrap().key.clone();
        {
            let mut w = p.rig.cloud.world();
            w.now += 60;
            let marker = w.put("archive", &key, b"", None);
            let all = w.buckets.get_mut("archive").unwrap();
            all.iter_mut().find(|o| o.id == marker).unwrap().hide = true;
        }
        let hidden = site.look().unwrap();
        assert!(!of(&hidden).good, "it cannot be restored as it is");
        assert!(!loose(&hidden).contains(&pack.name));
    });
}

#[test]
fn a_backup_that_does_not_say_clearly_whose_it_is_stops_the_store() {
    let p = pair("whose", |_| None);
    let mut repo = reopen(&p.rig.dir);
    let mut odd = repo.load_snapshot(&p.old[0]).unwrap();
    odd.run = p.rig.run(20);
    odd.meta["vmware_identity"] = json!({"instance": 1});
    repo.writer().commit(&odd).unwrap();
    let s = p.rig.cloud.source(READS);
    p.rig.with(&s, |site| stops_the_store(&p, site));
}

#[test]
fn a_kept_key_is_saved_for_its_own_bucket_and_forgotten() {
    let t = TempDir::new("kept-key");
    let store = crate::credentials::Store::at(t.0.join("credentials.d"));
    let of = |bucket: &str| super::kept(&store.load(), bucket);
    assert!(of("archive").unwrap().is_none());
    super::keep(&store, "archive", "made", "up").unwrap();
    super::keep(&store, "images", "other", "key").unwrap();
    let k = of("archive").unwrap().unwrap();
    assert_eq!((k.id.as_str(), k.secret.as_str()), ("made", "up"));
    store.remove(&super::kept_id("archive")).unwrap();
    assert!(of("archive").unwrap().is_none() && of("images").unwrap().is_some());
}

#[test]
fn a_key_airgap_made_goes_with_the_last_file_or_when_it_ends() {
    let t = TempDir::new("made-key");
    let store = crate::credentials::Store::at(t.0.join("credentials.d"));
    let p = pair("made", |start| Some(start + 5 * DAY));
    let s = p.rig.cloud.source(READS);
    let ids = pick(&p.rig.with(&s, |site| site.look()).unwrap(), "old");
    let now = p.rig.cloud.world().now;
    let login = || {
        (
            Zeroizing::new("made".to_owned()),
            Zeroizing::new("up".to_owned()),
        )
    };
    p.rig.with(&s, |site| {
        let keep = |ends: &[Option<i64>]| {
            super::keep_all(site, &store, vec!["archive".into()], &[login()], ends).unwrap();
            super::drop_spent(site, &store).unwrap();
            let q = site.queue().unwrap();
            let here = super::kept(&store.load(), "archive").unwrap().is_some();
            assert_eq!(here, q.kept_keys.contains("archive"));
            assert_eq!(
                here && ends[0].is_some(),
                q.made_keys.contains_key("archive")
            );
            here
        };
        assert!(!keep(&[Some(now + 9 * DAY)]), "nothing waits for it");
        assert!(keep(&[None]), "a person's own key stays until they say so");
        approve(site, &ids, &[]).unwrap();
        assert!(keep(&[Some(now + 9 * DAY)]), "locked files wait");
        assert!(!keep(&[Some(now)]), "Backblaze has ended it");
        assert!(keep(&[Some(now + 9 * DAY)]));
        let id = site.queue().unwrap().records[0].id.clone();
        super::run::cancel(site, &id).unwrap();
        let said = super::drop_spent(site, &store).unwrap();
        let end = &crate::util::rfc3339((now + 9 * DAY) as u64)[..10];
        assert!(
            said.contains("key for archive is gone") && said.contains(end),
            "{said}"
        );
        assert!(super::kept(&store.load(), "archive").unwrap().is_none());
    });
}

#[test]
fn only_a_key_for_one_bucket_that_can_delete_may_stay() {
    let p = pair("single", |_| None);
    p.rig.cloud.world().buckets.insert("other".into(), vec![]);
    let s = p.rig.cloud.source(READS);
    p.rig.with(&s, |site| {
        let one = |k: Api| super::single(site, &[k], 1);
        let cloud = &p.rig.cloud;
        assert_eq!(
            one(cloud.login(EVERY, Some("archive"))).unwrap(),
            ["archive"]
        );
        assert!(
            one(cloud.login(EVERY, None))
                .unwrap_err()
                .contains("one single bucket")
        );
        assert!(one(cloud.login(EVERY, Some("other"))).is_err());
        assert!(
            one(cloud.login(READS, Some("archive")))
                .unwrap_err()
                .contains("may not delete")
        );
    });
}

#[test]
fn an_approved_removal_waits_in_b2_until_someone_brings_a_key() {
    let p = pair("approved", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    let f = facts();
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        let ids = pick(&e, "old");
        let plan = plan(&e, &f, p.rig.start, &ids).unwrap();
        let mut a = asked("act-1");
        a.wait = true;
        let r = remove(site, &a, &ids, &plan.digest, &plan.confirm, &[]).unwrap();
        assert_eq!((r.done.local.len(), r.done.removed.len()), (2, 0));
        assert!(r.note.unwrap().contains("needs a B2 key"));
        assert_eq!(p.old_in_b2(), 2);
        assert!(p.rig.mirror(None).iter().all(|k| !k.contains("_old")));
        due(site, &asked("act-2"), &keys).unwrap();
        assert!(site.queue().unwrap().records.is_empty());
    });
    assert_eq!(p.old_in_b2(), 0);
    p.web_is_whole();
}

#[test]
fn rclone_names_are_read_and_failures_dropped() {
    let text = "abc \t old/20261201-010203/old.ovf\ndef \t Failed to decrypt\n";
    let names = super::decoded(text);
    assert_eq!(names.len(), 1);
    assert_eq!(names["abc"], "old/20261201-010203/old.ovf");
}

/// A descriptor that names these files.
fn ovf(files: &[&str]) -> Vec<u8> {
    let rows = files.iter().map(|f| format!("<File ovf:href=\"{f}\"/>"));
    format!("<Envelope>{}</Envelope>", rows.collect::<String>()).into_bytes()
}

/// What an image bucket holds, by VM, day and file, and what its descriptors name.
fn exports(tag: &str, files: &[(&str, i64, &str)], decrypt: Decrypt<'_>) -> Res<(Rig, Evidence)> {
    let rig = Rig::new(tag);
    small_repo(&rig.dir);
    let mut names = BTreeMap::new();
    for (i, (vm, days, leaf)) in files.iter().enumerate() {
        let mut w = rig.cloud.world();
        w.now -= days * DAY;
        w.put("archive", &format!("e{i}"), leaf.as_bytes(), None);
        w.now += days * DAY;
        names.insert(format!("e{i}"), format!("{vm}/{}/{leaf}", rig.run(*days)));
    }
    let s = rig.cloud.source(READS);
    let cache = rig.state.0.join("read");
    let places = Places {
        archive: None,
        image: Some(&s),
        decode: &|_| Ok(names.clone()),
        decrypt,
        cache: &cache,
    };
    let e = scan(&reopen(&rig.dir), (&[], &[]), &places, rig.start)?;
    Ok((rig, e))
}

#[test]
fn an_export_missing_a_disk_protects_nothing() {
    let two = |_: &[u8]| Ok(ovf(&["a.vmdk", "b.vmdk"]));
    let files = [
        ("old", 30, "vm.ovf"),
        ("old", 30, "a.vmdk"),
        ("old", 30, "b.vmdk"),
        ("old", 10, "vm.ovf"),
        ("old", 10, "a.vmdk"),
    ];
    let (rig, e) = exports("two-disks", &files, &two).unwrap();
    let units = &e.repos[1].units;
    assert_eq!((units[0].good, units[1].good), (true, false));
    // Covered, so that the newest good one has to stay.
    let one = |i: usize| {
        plan(
            &e,
            &back(),
            rig.start,
            &BTreeSet::from([units[i].id.clone()]),
        )
    };
    assert!(one(0).unwrap_err().contains("newest backup"));
    assert_eq!(one(1).unwrap().steps.len(), 2, "the incomplete one may go");
}

#[test]
fn exports_nobody_can_decrypt_are_not_called_incomplete() {
    let shut = |_: &[u8]| Err("wrong passphrase".to_owned());
    let files = [("old", 30, "vm.ovf"), ("old", 30, "a.vmdk")];
    let (_rig, e) = exports("shut", &files, &shut).unwrap();
    let why = e.repos[1].blocked.as_deref().unwrap();
    assert!(why.contains("stored passphrase"), "{why}");
}

#[test]
fn an_export_nobody_could_read_may_be_the_newest_good_one() {
    let half = |b: &[u8]| match b {
        b"new.ovf" => Err("damaged".to_owned()),
        _ => Ok(ovf(&["a.vmdk"])),
    };
    let files = [
        ("old", 30, "vm.ovf"),
        ("old", 30, "a.vmdk"),
        ("old", 10, "new.ovf"),
        ("old", 10, "a.vmdk"),
    ];
    let (rig, e) = exports("half-read", &files, &half).unwrap();
    assert_eq!(e.repos[1].blocked, None);
    let one = |f: &Facts, i: usize| {
        let ids = BTreeSet::from([e.repos[1].units[i].id.clone()]);
        plan(&e, f, rig.start, &ids)
    };
    let why = one(&back(), 1).unwrap_err();
    assert!(why.contains("could not read whether"), "{why}");
    assert!(one(&back(), 0).unwrap_err().contains("newest backup"));
    // A system no job covers may go whole, and a damaged file must not prevent that.
    assert!(one(&Facts::default(), 1).is_ok());
}

#[test]
fn a_system_put_back_into_a_job_stops_the_removal_that_is_running() {
    // On this server and in B2, `old` first and then `also`, each its own batch.
    let p = pair("raced", |_| None);
    let mut repo = reopen(&p.rig.dir);
    let kept = backup(&mut repo, "zoo", &p.rig.run(20), &[("disk", &data(9))]).name();
    p.rig.mirror(None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    let facts = p.rig.facts.clone();
    p.rig.cloud.world().surprise = Some(Box::new(move |_| {
        let mut f = facts.lock().unwrap();
        f.members.push(member("zoo", None, "Weekly"));
    }));
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        let ids = &pick(&e, "old") | &pick(&e, "zoo");
        let r = approve(site, &ids, &keys).unwrap();
        assert!(r.done.kept.iter().any(|k| k.why.contains("zoo")), "{r:?}");
        let line = receipts(site.state).pop().unwrap();
        assert!(line.backups.iter().all(|b| b.system == "old") && line.backups.len() == 2);
    });
    let left = p.rig.cloud.world().keys("archive");
    assert!(left.contains(&format!("airgap-store/snapshots/{kept}.snap")));
    let (_dir, there) = p.rig.restore_from_b2();
    restores(&there, &kept, &data(9));
    assert_eq!(p.old_in_b2(), 0);
}

#[test]
fn a_system_put_back_before_its_copy_here_goes_keeps_it() {
    let p = pair("raced-here", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        let asked_for = std::cell::Cell::new(0);
        // In the job from the moment the plan was made.
        let late = || {
            asked_for.set(asked_for.get() + 1);
            Ok(if asked_for.get() > 3 { back() } else { facts() })
        };
        let site = Site {
            facts: &late,
            places: Places { ..site.places },
            ..*site
        };
        let e = site.look().unwrap();
        let r = approve(&site, &pick(&e, "old"), &keys).unwrap();
        assert!(
            r.done.local.is_empty() && r.done.removed.is_empty(),
            "{r:?}"
        );
    });
    assert_eq!(reopen(&p.rig.dir).list_snapshots().unwrap().len(), 4);
    assert_eq!(p.old_in_b2(), 2);
}

/// Two finished runs of one workstation, the older one free to go, and the file left of it when
/// its record has gone.
fn two_runs(tag: &str) -> (Rig, String) {
    let rig = Rig::new(tag);
    small_repo(&rig.dir);
    let run = |days, tag: &str| format!("{}-{tag}", rig.run(days));
    let (old, new) = (run(60, "00000001"), run(2, "00000002"));
    {
        let mut w = rig.cloud.world();
        for name in [&old, &new] {
            let record = json!({"run": name, "packs": []}).to_string();
            let dir = format!("hosts/desk/runs/{name}");
            w.put(
                "archive",
                &format!("{dir}/success.json"),
                record.as_bytes(),
                None,
            );
            w.put("archive", &format!("{dir}/tree.manifest"), b"tree", None);
        }
    }
    (rig, format!("hosts/desk/runs/{old}/tree.manifest"))
}

#[test]
fn files_of_a_half_deleted_run_stay_in_the_queue_until_b2_no_longer_has_them() {
    let (rig, manifest) = two_runs("half");
    let s = rig.cloud.source(READS);
    let keys = [rig.cloud.login(EVERY, None)];
    rig.with(&s, |site| {
        let e = site.look().unwrap();
        let ids = BTreeSet::from([e.repos[1].units[0].id.clone()]);
        rig.cloud.world().fail_after = Some(1);
        let r = approve(site, &ids, &keys).unwrap();
        assert_eq!((r.done.removed.len(), r.steps.len()), (1, 1));
        // A key Airgap made for the bucket stays as long as the file does.
        let mut q = site.queue().unwrap();
        q.made_keys
            .insert("archive".into(), rig.cloud.world().now + 9 * DAY);
        site.save(&q).unwrap();
        let spent = || super::spent(&site.queue().unwrap(), rig.cloud.world().now);
        // Refused again: still there, still waiting, and no receipt says otherwise.
        due(site, &asked("timer"), &keys).unwrap();
        assert!(rig.cloud.world().keys("archive").contains(&manifest));
        let waiting = site.queue().unwrap().records;
        assert_eq!(waiting[0].steps[0].file.key, manifest);
        assert!(spent().is_empty());
        let told = |n| {
            receipts(site.state)[..n]
                .iter()
                .map(|l| l.done.removed.len())
                .sum::<usize>()
        };
        assert_eq!((receipts(site.state).len(), told(1)), (1, 1));
        rig.cloud.world().fail_after = None;
        due(site, &asked("timer"), &keys).unwrap();
        assert!(!rig.cloud.world().keys("archive").contains(&manifest));
        assert!(site.queue().unwrap().records.is_empty());
        assert_eq!(spent(), ["archive"]);
        assert_eq!(told(2), 2);
        assert!(receipts(site.state)[1].proven);
    });
}

#[test]
fn a_receipt_does_not_call_a_file_gone_that_b2_still_lists() {
    let (rig, manifest) = two_runs("listed");
    let s = rig.cloud.source(READS);
    let keys = [rig.cloud.login(EVERY, None)];
    rig.with(&s, |site| {
        let e = site.look().unwrap();
        // With its record gone, no backup in the list names this file any more.
        let ids = BTreeSet::from([e.repos[1].units[0].id.clone()]);
        rig.cloud.world().keeps = Some(manifest.clone());
        approve(site, &ids, &keys).unwrap();
        assert!(rig.cloud.world().keys("archive").contains(&manifest));
        let told = receipts(site.state).pop().unwrap();
        let note = told.note.unwrap();
        assert!(
            !told.proven && note.contains("still lists 1 of the files"),
            "{note}"
        );
    });
}

#[test]
fn nothing_goes_while_the_two_clocks_disagree() {
    for (drift, says) in [
        (Some(-3 * DAY), "3 days ahead of"),
        (Some(3 * DAY), "3 days behind"),
        (Some(-600), "10 minutes ahead of"),
        (None, "did not say what time"),
    ] {
        let p = pair("clock", |_| None);
        let s = p.rig.cloud.source(READS);
        let keys = [p.rig.cloud.login(EVERY, None)];
        p.rig.with(&s, |site| {
            let e = site.look().unwrap();
            // Approved while the clock was right, then a rule and the timer with a wrong one.
            let ids = pick(&e, "old");
            let r = record(
                "act-1",
                "sam",
                None,
                p.rig.start,
                plan(&e, &facts(), p.rig.start, &ids).unwrap(),
            );
            site.save(&Queue {
                records: vec![r],
                ..Queue::default()
            })
            .unwrap();
            set_rule(site, &asked("rule"), "old-points", 7).unwrap();
            p.rig.cloud.world().drift = drift;
            let said = due(site, &asked("timer"), &keys).unwrap().join(" ");
            assert!(said.contains(says), "{said}");
            let q = site.queue().unwrap();
            assert!(q.rules_note.unwrap().contains(says) && q.rules_checked.is_none());
            site.save(&Queue::default()).unwrap();
            let why = approve(site, &ids, &keys).unwrap_err();
            assert!(
                why.contains(says) && why.contains("Nothing was deleted"),
                "{why}"
            );
        });
        assert!(p.rig.cloud.world().deletes.is_empty());
        assert_eq!(reopen(&p.rig.dir).list_snapshots().unwrap().len(), 4);
    }
    // A minute or two is ordinary.
    let p = pair("clock-near", |_| None);
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.cloud.world().drift = Some(120);
    p.rig.with(&s, |site| {
        let e = site.look().unwrap();
        approve(site, &pick(&e, "old"), &keys).unwrap();
    });
    assert_eq!(p.old_in_b2(), 0);
}

#[test]
fn turning_a_rule_off_also_keeps_what_it_had_waiting() {
    let p = pair("rule-off", |now| Some(now + 5 * DAY));
    let s = p.rig.cloud.source(READS);
    let keys = [p.rig.cloud.login(EVERY, None)];
    p.rig.with(&s, |site| {
        site.look().unwrap();
        set_rule(site, &asked("rule"), "old-points", 7).unwrap();
        // One due by the rule whose deletion B2 refuses, and one a person approved.
        p.rig.cloud.world().now += 6 * DAY;
        p.rig.cloud.world().fail_after = Some(0);
        due(site, &asked("timer"), &keys).unwrap();
        let e = site.look().unwrap();
        approve(site, &pick(&e, "old"), &keys).unwrap();
        p.rig.cloud.world().fail_after = None;
        assert_eq!(site.queue().unwrap().records.len(), 2);
        unset_rule(site, "old-points").unwrap();
        let left = site.queue().unwrap().records;
        assert!(left.len() == 1 && left[0].rule.is_none());
        assert!(receipts(site.state).pop().unwrap().cancelled);
        due(site, &asked("timer"), &keys).unwrap();
    });
    assert_eq!(p.old_in_b2(), 0);
    p.web_is_whole();
}

/// The one part no fixture can stand in for: rclone writes an export the way the image job does,
/// and the scan's own commands read its name and content back without any network.
#[test]
#[ignore = "needs rclone on the PATH"]
fn rclone_reads_back_an_export_it_encrypted() {
    let t = TempDir::new("rclone");
    let (bucket, plain) = (t.0.join("bucket"), t.0.join("vm.ovf"));
    std::fs::create_dir_all(&bucket).unwrap();
    std::fs::write(&plain, ovf(&["a.vmdk"])).unwrap();
    let hidden = super::obscured(Some("made for this test")).unwrap();
    let to = "vmcrypt:old/20261201-010203/vm.ovf";
    super::crypt(&hidden, &bucket, &["copyto", plain.to_str().unwrap(), to]).unwrap();
    let mut at = bucket.clone();
    while at.is_dir() {
        at = std::fs::read_dir(&at)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
    }
    let key = at
        .strip_prefix(&bucket)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let names = super::decode(&hidden, std::slice::from_ref(&key)).unwrap();
    assert_eq!(names[&key], "old/20261201-010203/vm.ovf");
    let sealed = std::fs::read(&at).unwrap();
    let opened = t.0.join("opened");
    assert_eq!(
        super::decrypt(&hidden, &opened, &sealed).unwrap(),
        ovf(&["a.vmdk"])
    );
    let wrong = super::obscured(Some("another")).unwrap();
    assert!(super::decrypt(&wrong, &opened, &sealed).is_err());
    assert_eq!(std::fs::read_dir(&opened).unwrap().count(), 0);
}
