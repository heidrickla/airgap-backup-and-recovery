use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Matrix {
    releases: BTreeMap<u8, Release>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    bin: PathBuf,
    #[serde(default)]
    library: Option<PathBuf>,
}

impl Release {
    fn tools(self, major: u8) -> Tools {
        assert!(
            self.bin.is_absolute(),
            "PostgreSQL {major} needs an absolute bin path"
        );
        assert!(self.library.as_deref().is_none_or(Path::is_absolute));
        let tools = Tools {
            bin: self.bin,
            library: self.library,
        };
        for executable in [
            "initdb",
            "postgres",
            "pg_isready",
            "psql",
            "pg_dump",
            "pg_restore",
        ] {
            let output = checked(tools.command(executable, "10s", None).arg("--version"));
            let version = String::from_utf8(output).unwrap();
            assert_eq!(
                version
                    .split_whitespace()
                    .nth(2)
                    .and_then(|v| v.split('.').next()),
                Some(major.to_string().as_str()),
                "The {major} toolchain has a different {executable}: {version}"
            );
        }
        tools
    }
}

fn fixture(
    cluster: &Cluster,
    tools: &Tools,
    root: &Path,
    peer: &str,
    major: u8,
) -> (Database, u32) {
    cluster.sql(tools, "postgres", &format!("CREATE ROLE {USER} LOGIN"));
    cluster.sql(tools, "postgres", "CREATE DATABASE ledger");
    cluster.sql(
        tools,
        "ledger",
        &format!(
            "CREATE SCHEMA airgap_backup;
             CREATE TABLE airgap_backup.identity(source_id uuid PRIMARY KEY);
             INSERT INTO airgap_backup.identity VALUES ('{MARKER}');
             CREATE TABLE public.ledger AS
               SELECT n, md5(n::text) AS entry FROM generate_series(1,5000) n;
             ALTER TABLE public.ledger ADD PRIMARY KEY (n);
             CREATE UNLOGGED TABLE public.scratch AS SELECT n FROM generate_series(1,23) n;
             CREATE SEQUENCE public.ledger_seq START WITH 101;
             SELECT nextval('public.ledger_seq');
             GRANT USAGE ON SCHEMA airgap_backup, public TO {USER};
             GRANT SELECT ON airgap_backup.identity, public.ledger, public.scratch, public.ledger_seq TO {USER};"
        ),
    );
    let oid = cluster
        .sql(
            tools,
            "ledger",
            "SELECT oid FROM pg_database WHERE datname=current_database()",
        )
        .parse()
        .unwrap();
    let version: u32 = cluster
        .sql(tools, "ledger", "SHOW server_version_num")
        .parse()
        .unwrap();
    assert_eq!(version / 10000, u32::from(major));
    let db = Database {
        service_file: root.join("service"),
        service: "backup".into(),
        database: "ledger".into(),
        database_oid: oid,
        user: USER.into(),
        server_major: major,
        endpoint: Endpoint::Socket {
            directory: cluster.socket.clone(),
            port: cluster.port,
            peer: peer.into(),
        },
    };
    named_service(
        &db.service_file,
        &format!(
            "[backup]\nhost={}\nport={}\ndbname=ledger\nuser={USER}\nsslmode=disable\nrequirepeer={peer}\n",
            cluster.socket.display(),
            cluster.port
        ),
    );
    db.check(MARKER).unwrap();
    (db, version)
}

fn fingerprint(cluster: &Cluster, tools: &Tools, db: &str) -> String {
    cluster.sql(
        tools,
        db,
        "SELECT concat_ws(chr(10),
             (SELECT count(*) || ':' || sum(n) || ':' || md5(string_agg(entry, ',' ORDER BY n)) FROM public.ledger),
             (SELECT source_id::text FROM airgap_backup.identity),
             (SELECT last_value || ':' || is_called FROM public.ledger_seq),
             (SELECT count(*) FROM public.scratch),
             (SELECT relpersistence FROM pg_class WHERE oid = 'public.scratch'::regclass),
             EXISTS (SELECT 1 FROM pg_constraint WHERE conrelid = 'public.ledger'::regclass AND contype='p'));",
    )
}

fn capture(db: &Database, tools: &Tools, destination: &Path, owner: u32) {
    let start = now();
    let captured = db
        .capture_with(MARKER, destination, 10 << 20, tools, owner)
        .unwrap_or_else(|e| panic!("PostgreSQL {} capture failed: {e}", db.server_major));
    assert!((start..=now()).contains(&captured));
}

fn restore(target: &Cluster, tools: &Tools, database: &str, staged: &Path) -> std::process::Output {
    target.sql(tools, "postgres", &format!("CREATE DATABASE {database}"));
    let mut command = tools.command("pg_restore", "45s", None);
    target.settings(&mut command, database);
    command
        .args([
            "--exit-on-error",
            "--single-transaction",
            "--no-owner",
            "--no-acl",
        ])
        .arg(staged)
        .output()
        .unwrap()
}

fn stage_archive(dir: &Path, name: &str, archive: &Path) -> PathBuf {
    super::super::super::recover_file(dir, archive, name, "dump").unwrap();
    let staged = dir.join(format!("{name}.dump"));
    assert_eq!(fs::read(&staged).unwrap(), fs::read(archive).unwrap());
    staged
}

fn assert_restored(output: std::process::Output, lane: &str, version: u32) {
    assert!(
        output.status.success(),
        "PostgreSQL {version} {lane} restore failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires seven explicitly supplied local PostgreSQL toolchains"]
fn postgres_release_matrix() {
    let specification = std::env::var_os("AIRGAP_TEST_POSTGRES_MATRIX")
        .expect("Set AIRGAP_TEST_POSTGRES_MATRIX to the matrix JSON file");
    let data = fs::read(&specification).expect("Read the PostgreSQL matrix JSON");
    let Matrix { releases } =
        serde_json::from_slice(&data).expect("Parse the PostgreSQL matrix JSON");
    assert!(
        releases.keys().copied().eq(12..=18),
        "Supply toolchains for every major from 12 to 18"
    );
    let installed: BTreeMap<_, _> = releases
        .into_iter()
        .map(|(n, spec)| (n, spec.tools(n)))
        .collect();
    let current = &installed[&18];
    let owner = unsafe { libc::geteuid() };
    assert_ne!(
        owner, 0,
        "Run the PostgreSQL matrix as an unprivileged user"
    );
    let peer = String::from_utf8(checked(crate::sys::isolated_cmd("/usr/bin/id").arg("-un")))
        .unwrap()
        .trim()
        .to_owned();
    let root = TempDir::new("pgmx");
    fs::set_permissions(&*root, fs::Permissions::from_mode(0o700)).unwrap();
    // Only the source and one disposable target run concurrently. The same
    // PostgreSQL 18 target receives the forward rehearsal for every release.
    let forward = Cluster::start(&root.join("v"), current, false);
    for (major, tools) in &installed {
        let lab = root.join(major.to_string());
        fs::create_dir(&lab).unwrap();
        fs::set_permissions(&lab, fs::Permissions::from_mode(0o700)).unwrap();
        let source = Cluster::start(&lab.join("s"), tools, false);
        let (db, version) = fixture(&source, tools, &lab, &peer, *major);
        let expected = fingerprint(&source, tools, "ledger");
        assert!(expected.starts_with("5000:12502500:"), "{expected}");
        assert!(
            expected.ends_with(&format!("{MARKER}\n101:true\n23\nu\nt")),
            "{expected}"
        );
        let native = lab.join("native.dump");
        let newer = lab.join("newer.dump");
        capture(&db, tools, &native, owner);
        if *major < 18 {
            capture(&db, current, &newer, owner);
        }
        drop(source);

        let target = Cluster::start(&lab.join("t"), tools, false);
        let stage = lab.join("stage");
        fs::create_dir(&stage).unwrap();
        let matching = stage_archive(&stage, "match", &native);
        let versions = tools.verify(&matching, Some(("ledger", *major))).unwrap();
        assert_eq!((versions.server, versions.writer), (*major, *major));
        assert!(versions.recovery_hint().contains(&format!(
            "pg_restore {major} on PostgreSQL {major} or newer"
        )));
        let forward_archive = if *major < 18 {
            stage_archive(&stage, "new-client", &newer)
        } else {
            matching.clone()
        };
        assert_restored(
            restore(&target, tools, "recovered", &matching),
            "same-major",
            version,
        );
        assert_eq!(fingerprint(&target, tools, "recovered"), expected);
        if *major < 18 {
            let backwards = restore(&target, current, "with_new_client", &forward_archive);
            if backwards.status.success() {
                assert_eq!(fingerprint(&target, tools, "with_new_client"), expected);
                println!("PostgreSQL {version}: 18-client same-major rehearsal also restored");
            } else {
                // A new-client archive is supported on the new target. Some
                // old targets reject SQL settings emitted by the new client.
                // Require a clean rollback before recording that boundary.
                assert_eq!(
                    target.sql(
                        tools,
                        "with_new_client",
                        "SELECT to_regclass('public.ledger') IS NULL"
                    ),
                    "t",
                );
                println!(
                    "PostgreSQL {version}: 18-client same-major rehearsal rejected: {}",
                    String::from_utf8_lossy(&backwards.stderr)
                        .lines()
                        .next()
                        .unwrap_or("pg_restore failed")
                );
            }
        }
        drop(target);

        let forward_name = format!("rehearsal_{major}");
        let versions = current
            .verify(&forward_archive, Some(("ledger", *major)))
            .unwrap();
        assert_eq!((versions.server, versions.writer), (*major, 18));
        assert!(
            versions
                .recovery_hint()
                .contains("pg_restore 18 on PostgreSQL 18 or newer")
        );
        assert_restored(
            restore(&forward, current, &forward_name, &forward_archive),
            "18-client forward",
            version,
        );
        assert_eq!(fingerprint(&forward, current, &forward_name), expected);
        println!(
            "PostgreSQL {version}: matched-client restore and 18-client restore to PostgreSQL 18 verified, including 5000 rows, identity, primary key, sequence and unlogged table"
        );
    }
}
