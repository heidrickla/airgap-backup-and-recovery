use super::*;
use crate::testdir::TempDir;

const SCOPE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ID: &str = "20261214T031100-abcdef";

fn executable() -> PathBuf {
    std::env::var_os("AIRGAP_TEST_SQLITE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/bin/sqlite3"))
}

fn fixture(path: &Path, sql: &str) -> Vec<Value> {
    let executable = executable();
    let raw = sys::cmd(executable.to_str().unwrap())
        .unwrap()
        .args(["-safe", "-batch", "-bail", "-init", "/dev/null", "-json"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        raw.status.success(),
        "{}",
        String::from_utf8_lossy(&raw.stderr)
    );
    if raw.stdout.is_empty() {
        vec![]
    } else {
        serde_json::from_slice(&raw.stdout).unwrap()
    }
}

fn storage(root: &Path) -> Storage {
    Storage {
        dir: root.into(),
        owner: unsafe { libc::geteuid() },
        group: None,
    }
}

#[test]
fn new_workspace_grants_group_access_and_keeps_lock_private() {
    let root = TempDir::new("sqlite-permissions");
    let s = storage(&root.join("workspace"));
    let _guard = s.lock(true, true).unwrap();
    assert_eq!(fs::metadata(&s.dir).unwrap().mode() & 0o777, 0o750);
    assert_eq!(
        fs::metadata(s.dir.join(".lock")).unwrap().mode() & 0o777,
        0o600
    );
}

#[test]
fn failed_stage_report_does_not_publish_an_unreachable_workspace() {
    let root = TempDir::new("sqlite-stage-report");
    let store = storage(&root.0);
    let stage = Pending::new(
        root.join(format!(".pending-{ID}")),
        store.owner,
        None,
        0o750,
    )
    .unwrap();
    let oversized = json!({"stage":ID,"message":"a".repeat(REPORT_MAX as usize)});
    assert!(store.publish(&stage, ID, &oversized).is_err());
    drop(stage);
    assert!(!root.join(ID).exists());
    assert!(!root.join(format!(".pending-{ID}")).exists());

    let stage = Pending::new(
        root.join(format!(".pending-{ID}")),
        store.owner,
        None,
        0o750,
    )
    .unwrap();
    fs::write(stage.0.join(DB), b"fixture").unwrap();
    let record = Workspace {
        point: RecoveryPoint::Engine("fixture".into()),
        created: 10,
        db: FileStamp::read(&stage.0.join(DB)).unwrap(),
    };
    store
        .save(&stage.0.join("workspace.json"), &record)
        .unwrap();
    let report = json!({"stage":ID,"tables":["states"]});
    store.publish(&stage, ID, &report).unwrap();
    assert_eq!(store.report(ID, 10), Some(report.clone()));
    // A stage created by an older Console still has its flat report.
    fs::rename(
        root.join(ID).join("stage.json"),
        root.join(format!("{ID}.json")),
    )
    .unwrap();
    assert_eq!(store.report(ID, 10), Some(report));
    assert!(store.report(ID, 10 + TTL).is_none());
    store.close(ID).unwrap();
    store.close(ID).unwrap();
    assert!(store.report(ID, 10).is_none());
}

#[test]
fn workspace_refuses_a_link_and_leaves_existing_permissions_alone() {
    let root = TempDir::new("sqlite-private");
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700)).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&workspace, &alias).unwrap();
    assert!(storage(&alias).lock(true, true).is_err());
    assert!(!workspace.join(".lock").exists());
    let _guard = storage(&workspace).lock(true, true).unwrap();
    assert_eq!(fs::metadata(workspace).unwrap().mode() & 0o777, 0o700);
}

fn rows(page: &Value) -> &[Value] {
    page["rows"].as_array().unwrap()
}

#[test]
fn without_rowid_exports_typed_rows_that_use_every_rowid_alias() {
    let work = TempDir::new("sqlite-shadowed-rowids");
    let db = work.join("source.db");
    fixture(&db, "CREATE TABLE entries (entry TEXT COLLATE NOCASE PRIMARY KEY, _rowid_, rowid, oid) WITHOUT ROWID;
        INSERT INTO entries VALUES ('Z', NULL, X'FF', 1.25), ('a', 3, '3', ''), ('unused', 0, 0, 0);");
    let executable = executable();
    let sqlite = sqlite::Sqlite {
        executable: &executable,
        account: None,
    };
    assert_eq!(sqlite.tables(&db).unwrap(), ["entries"]);
    let page = serde_json::to_value(sqlite.page(&db, SCOPE, "entries", "", 0).unwrap()).unwrap();
    let keys = [2, 0].map(|i| rows(&page)[i]["key"].as_str().unwrap().to_owned());
    let output = work.join("selection.sqlite3");
    assert_eq!(
        sqlite
            .export(&db, SCOPE, "entries", &keys, &output)
            .unwrap(),
        2
    );
    assert_eq!(
        fixture(
            &output,
            "SELECT entry, typeof(_rowid_) AS a, typeof(rowid) AS b, typeof(oid) AS c FROM entries ORDER BY entry;"
        ),
        [
            json!({"entry":"Z","a":"null","b":"blob","c":"real"}),
            json!({"entry":"a","a":"integer","b":"text","c":"text"})
        ]
    );
}

#[test]
fn sqlite_previews_and_exports_exact_typed_records_into_a_new_database() {
    let work = TempDir::new("sqlite-records");
    let db = work.join("source.db");
    fixture(
        &db,
        r#"
        CREATE TABLE states (id INTEGER PRIMARY KEY, name TEXT, data BLOB, sample REAL, optional);
        INSERT INTO states VALUES (9223372036854775807, CAST(X'6127006200' AS TEXT), X'001AFF', 1.2345678901234567, NULL);
        INSERT INTO states VALUES (1, 'filtered value', X'AA', 9.25, 3);
        CREATE TABLE "quotes""; DROP TABLE states;--" ("rowid" TEXT NOT NULL, "bin" BLOB NOT NULL, PRIMARY KEY ("rowid","bin")) WITHOUT ROWID;
        INSERT INTO "quotes""; DROP TABLE states;--" VALUES ('record', X'01'), ('record', X'02');
        CREATE VIEW untrusted_view AS SELECT * FROM states;
    "#,
    );
    let before = fs::read(&db).unwrap();
    let exe = executable();
    let sqlite = sqlite::Sqlite {
        executable: &exe,
        account: None,
    };
    sqlite.check(&db).unwrap();
    assert_eq!(
        sqlite.tables(&db).unwrap(),
        ["quotes\"; DROP TABLE states;--", "states"]
    );
    let search =
        serde_json::to_value(sqlite.page(&db, SCOPE, "states", "filtered", 0).unwrap()).unwrap();
    assert_eq!(rows(&search).len(), 1);
    assert_eq!(rows(&search)[0]["cells"][1]["sample"], "filtered value");
    let page = serde_json::to_value(sqlite.page(&db, SCOPE, "states", "", 0).unwrap()).unwrap();
    let selected = rows(&page)[1]["key"].as_str().unwrap().to_owned();
    let output = work.join("restored.sqlite");
    assert!(
        sqlite
            .export(
                &db,
                &"b".repeat(64),
                "states",
                std::slice::from_ref(&selected),
                &output
            )
            .is_err()
    );
    assert!(!output.exists());
    assert_eq!(
        sqlite
            .export(
                &db,
                SCOPE,
                "states",
                std::slice::from_ref(&selected),
                &output
            )
            .unwrap(),
        1
    );
    let inspected = fixture(
        &output,
        "SELECT CAST(id AS TEXT) AS id, hex(CAST(name AS BLOB)) AS name, hex(data) AS data, printf('%!.17g',sample) AS value, typeof(optional) AS empty FROM states;",
    );
    assert_eq!(inspected[0]["id"], "9223372036854775807");
    assert_eq!(inspected[0]["name"], "6127006200");
    assert_eq!(inspected[0]["data"], "001AFF");
    assert_eq!(inspected[0]["empty"], "null");
    let restored = fs::read(&output).unwrap();
    assert!(
        sqlite
            .export(&db, SCOPE, "states", &[selected], &output)
            .is_err()
    );
    assert_eq!(restored, fs::read(&output).unwrap());
    let named = "quotes\"; DROP TABLE states;--";
    let page = serde_json::to_value(sqlite.page(&db, SCOPE, named, "record", 0).unwrap()).unwrap();
    assert_ne!(rows(&page)[0]["key"], rows(&page)[1]["key"]);
    let second = rows(&page)[1]["key"].as_str().unwrap().to_owned();
    let keyed = work.join("keyed.sqlite");
    assert_eq!(
        sqlite.export(&db, SCOPE, named, &[second], &keyed).unwrap(),
        1
    );
    assert_eq!(
        fixture(
            &keyed,
            r#"SELECT hex(bin) AS value FROM "quotes""; DROP TABLE states;--";"#
        )[0]["value"],
        "02"
    );
    assert_eq!(fs::read(&db).unwrap(), before);
}

#[test]
fn sqlite_wal_commits_are_visible_and_corruption_or_mutation_is_refused() {
    let work = TempDir::new("sqlite-wal");
    let guest = work.join("guest");
    let stage = work.join(ID);
    fs::create_dir(&guest).unwrap();
    fs::create_dir(&stage).unwrap();
    const CREATE: &str = r#"
import pathlib, shutil, sqlite3, sys
out = pathlib.Path(sys.argv[1])
src = out / "writing.db"
db = sqlite3.connect(src)
db.execute("PRAGMA journal_mode=WAL")
db.execute("PRAGMA wal_autocheckpoint=0")
db.execute("CREATE TABLE states (id INTEGER PRIMARY KEY, value TEXT)")
db.commit()
db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
db.execute("INSERT INTO states VALUES (1, 'committed only in the WAL')")
db.commit()
shutil.copyfile(src, out / "recorder.db")
shutil.copyfile(str(src) + "-wal", out / "recorder.db-wal")
db.close()
"#;
    let process = sys::cmd("/usr/bin/python3")
        .unwrap()
        .args(["-c", CREATE])
        .arg(&guest)
        .output()
        .unwrap();
    assert!(
        process.status.success(),
        "{}",
        String::from_utf8_lossy(&process.stderr)
    );
    let root = storage(&work);
    let before = fs::read(guest.join("recorder.db")).unwrap();
    let before_wal = fs::read(guest.join("recorder.db-wal")).unwrap();
    let raw = stage.join("copy");
    fs::create_dir(&raw).unwrap();
    let (has_wal, commits) = root
        .take_files(&guest, "/recorder.db", &raw, MAX_BYTES)
        .unwrap();
    assert!(has_wal);
    assert_eq!(commits, 1);
    let damaged = work.join("corrupt-wal");
    let mut bytes = before_wal.clone();
    bytes[45] ^= 1;
    fs::write(&damaged, &bytes).unwrap();
    assert!(wal::verify(&damaged, wal::page_size(&raw.join(DB)).unwrap()).is_err());

    let exe = executable();
    let sqlite = sqlite::Sqlite {
        executable: &exe,
        account: None,
    };
    let copied = stage.join(DB);
    let db = root.seal_copy(&raw, &copied, &sqlite, MAX_BYTES).unwrap();
    let meta = Workspace {
        point: RecoveryPoint::Engine("20261214-010000_lab".into()),
        created: 1000,
        db,
    };
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o750)).unwrap();
    root.save(&stage.join("workspace.json"), &meta).unwrap();
    root.open(ID, 1000 + TTL - 1).unwrap();
    assert!(root.open(ID, 1000 + TTL).is_err());
    sqlite.check(&copied).unwrap();
    let page =
        serde_json::to_value(sqlite.page(&copied, SCOPE, "states", "only in", 0).unwrap()).unwrap();
    assert_eq!(rows(&page).len(), 1);
    assert_eq!(
        rows(&page)[0]["cells"][1]["sample"],
        "committed only in the WAL"
    );
    assert_eq!(fs::read(guest.join("recorder.db")).unwrap(), before);
    assert_eq!(fs::read(guest.join("recorder.db-wal")).unwrap(), before_wal);
    fs::set_permissions(&copied, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&copied, b"test mutation").unwrap();
    assert!(root.open(ID, 1001).err().unwrap().contains("changed"));
}

#[test]
fn ui_fixture_application_records() {
    let Some(report_path) = std::env::var_os("AIRGAP_APPLICATION_UI").map(PathBuf::from) else {
        return;
    };
    let work = TempDir::new("sqlite-ui");
    let db = work.join("guest.db");
    fixture(
        &db,
        r#"
        CREATE TABLE states (id INTEGER PRIMARY KEY, state TEXT, attributes BLOB);
        INSERT INTO states VALUES (1, 'Home <ab-tag>', X'CAFE');
        WITH RECURSIVE ids(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM ids WHERE n<31)
        INSERT INTO states SELECT n, 'sample ' || n, NULL FROM ids;
    "#,
    );
    let exe = executable();
    let sqlite = sqlite::Sqlite {
        executable: &exe,
        account: None,
    };
    sqlite.check(&db).unwrap();
    let first = serde_json::to_value(sqlite.page(&db, SCOPE, "states", "", 0).unwrap()).unwrap();
    let second = serde_json::to_value(sqlite.page(&db, SCOPE, "states", "", 25).unwrap()).unwrap();
    let search =
        serde_json::to_value(sqlite.page(&db, SCOPE, "states", "sample 31", 0).unwrap()).unwrap();
    let first_key = rows(&first)[0]["key"].as_str().unwrap().to_owned();
    let second_key = rows(&search)[0]["key"].as_str().unwrap().to_owned();
    let output = report_path.with_extension("sqlite");
    assert_eq!(
        sqlite
            .export(&db, SCOPE, "states", &[first_key, second_key], &output)
            .unwrap(),
        2
    );
    let saved = fixture(&output, "SELECT id, state FROM states ORDER BY id;");
    assert_eq!(
        saved,
        [
            json!({"id":1,"state":"Home <ab-tag>"}),
            json!({"id":31,"state":"sample 31"})
        ]
    );
    let report = json!({
        "stage": ID,
        "tables": sqlite.tables(&db).unwrap(),
        "first": first,
        "second": second,
        "search": search,
    });
    fs::write(report_path, serde_json::to_vec(&report).unwrap()).unwrap();
}

#[test]
fn unsupported_or_oversized_inputs_cannot_be_staged() {
    let work = TempDir::new("sqlite-refused");
    let original = work.join("source.db");
    fixture(
        &original,
        "CREATE TABLE events (name); INSERT INTO events VALUES ('sample');",
    );
    let stage = work.join("stage");
    fs::create_dir(&stage).unwrap();
    let root = storage(&work);
    assert!(root.take_files(&work, "/source.db", &stage, 2).is_err());
    assert!(!stage.join(DB).exists());
    fs::write(work.join("source.db-journal"), "fixture journal").unwrap();
    assert!(
        root.take_files(&work, "/source.db", &stage, MAX_BYTES)
            .err()
            .unwrap()
            .contains("rollback journal")
    );
    assert!(!stage.join(DB).exists());
    fs::remove_file(work.join("source.db-journal")).unwrap();
    std::os::unix::fs::symlink(&original, work.join("source.db-wal")).unwrap();
    assert!(
        root.take_files(&work, "/source.db", &stage, MAX_BYTES)
            .is_err()
    );
    assert!(!stage.join(DB).exists());
    fs::write(work.join("fake.db"), [0; 1024]).unwrap();
    assert!(
        root.take_files(&work, "/fake.db", &stage, MAX_BYTES)
            .err()
            .unwrap()
            .contains("not a SQLite database")
    );
}
