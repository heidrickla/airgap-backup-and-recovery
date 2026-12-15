mod matrix;

use super::*;
use crate::testdir::TempDir;
use std::{fs, net::TcpListener, os::unix::fs::PermissionsExt, thread};

const MARKER: &str = "9463c50d-b4ca-45b8-b3ab-9e9fda329178";
const USER: &str = "airgap_reader";
const TEST_PASSWORD: &str = "synthetic-fixture-password";

fn named_service(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn rejects_service_indirection_ambiguous_profiles_and_password_fields() {
    let ok = "[backup]\nhost=db.example.test\nport=5432\ndbname=database\nuser=backup\nsslmode=verify-full\nsslrootcert=system\n";
    assert_eq!(
        selected_service(ok, "backup").unwrap()["host"],
        "db.example.test"
    );
    for extra in [
        "password=environment secret",
        "hostaddr=192.0.2.1",
        "options=-csearch_path=public",
        "host=a.example.test",
        "[backup]\nport=6432",
        "passfile=/tmp/\tsecret",
        "user=another",
        "sslnegotiation=direct",
    ] {
        assert!(
            selected_service(&format!("{ok}{extra}\n"), "backup").is_err(),
            "{extra}"
        );
    }
    assert!(selected_service(ok, "other").is_err());
    assert!(snapshot_id("00000003-0000001B-1"));
    assert!(!snapshot_id("-x"));
    assert!(!uuid("00000000-0000-0000-0000-000000000000"));
    assert!(uuid(MARKER));
    assert!(hostname("db-west.example.test"));
    assert!(!hostname("db.example.test,localhost"));
}

#[test]
fn archive_writer_major_guides_target_and_cannot_precede_source() {
    let catalog = ";     Dumped from database version: 12.22 (Ubuntu build)
;     Dumped by pg_dump version: 18.7";
    let versions = ArchiveVersions::from_toc(catalog).unwrap();
    assert_eq!((versions.server, versions.writer), (12, 18));
    assert_eq!(
        versions.recovery_hint(),
        "Source PostgreSQL 12. Archive written by pg_dump 18. Rehearse with pg_restore 18 on PostgreSQL 18 or newer."
    );
    assert!(ArchiveVersions::from_toc(&catalog.replace("18.7", "11.22")).is_err());
    assert!(ArchiveVersions::from_toc(catalog.lines().next().unwrap()).is_err());
}

struct Cluster {
    process: Child,
    socket: PathBuf,
    port: u16,
}

impl Cluster {
    fn start(root: &Path, tools: &Tools, tcp: bool) -> Self {
        fs::create_dir(root).unwrap();
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        let data = root.join("data");
        let socket = root.join("s");
        fs::create_dir(&socket).unwrap();
        checked(
            tools
                .command("initdb", "40s", None)
                .args([
                    "--no-locale",
                    "--encoding=UTF8",
                    "--auth=trust",
                    "--username=fixture_admin",
                    "-D",
                ])
                .arg(&data),
        );
        let port = if tcp {
            TcpListener::bind(("127.0.0.1", 0))
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        } else {
            5432
        };
        let mut command = crate::sys::isolated_cmd(
            tools
                .bin
                .join("postgres")
                .to_str()
                .expect("fixture client path is UTF-8"),
        );
        command.env("PATH", "/usr/bin:/bin");
        if let Some(lib) = &tools.library {
            command.env("LD_LIBRARY_PATH", lib);
        }
        command.arg("-D").arg(&data).arg("-k").arg(&socket).args([
            "-p",
            &port.to_string(),
            "-c",
            "max_connections=12",
        ]);
        if tcp {
            fs::write(data.join("pg_hba.conf"),
                "local all all trust\nhostssl ledger airgap_reader 127.0.0.1/32 scram-sha-256\nhostnossl all all 127.0.0.1/32 reject\n").unwrap();
            let cert = root.join("server.crt");
            let key = root.join("server.key");
            checked(
                crate::sys::isolated_cmd("/usr/bin/openssl")
                    .args([
                        "req",
                        "-x509",
                        "-newkey",
                        "rsa:2048",
                        "-nodes",
                        "-days",
                        "2",
                        "-subj",
                        "/CN=localhost",
                        "-addext",
                        "subjectAltName=DNS:localhost",
                        "-out",
                    ])
                    .arg(&cert)
                    .arg("-keyout")
                    .arg(&key),
            );
            fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&cert, fs::Permissions::from_mode(0o644)).unwrap();
            command
                .args(["-c", "listen_addresses=127.0.0.1", "-c", "ssl=on"])
                .arg("-c")
                .arg(format!("ssl_cert_file={}", cert.display()))
                .arg("-c")
                .arg(format!("ssl_key_file={}", key.display()));
        } else {
            command.args(["-c", "listen_addresses="]);
        }
        let log = File::create(root.join("postgres.log")).unwrap();
        let process = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut instance = Self {
            process,
            socket,
            port,
        };
        for _ in 0..160 {
            if instance.socket.join(format!(".s.PGSQL.{port}")).exists()
                && tools
                    .command("pg_isready", "1s", None)
                    .args(["--quiet", "--host"])
                    .arg(&instance.socket)
                    .args(["--port", &port.to_string()])
                    .status()
                    .is_ok_and(|status| status.success())
            {
                return instance;
            }
            assert!(
                instance.process.try_wait().unwrap().is_none(),
                "{}",
                fs::read_to_string(root.join("postgres.log")).unwrap()
            );
            thread::sleep(Duration::from_millis(25));
        }
        panic!(
            "PostgreSQL fixture did not start: {}",
            fs::read_to_string(root.join("postgres.log")).unwrap()
        );
    }

    fn settings(&self, command: &mut Command, db: &str) {
        command
            .args(["--no-password", "--host"])
            .arg(&self.socket)
            .args([
                "--port",
                &self.port.to_string(),
                "--username",
                "fixture_admin",
                "--dbname",
                db,
            ]);
    }

    fn sql(&self, tools: &Tools, db: &str, sql: &str) -> String {
        let mut command = tools.command("psql", "15s", None);
        self.settings(&mut command, db);
        let out = checked(command.args([
            "--no-psqlrc",
            "--tuples-only",
            "--no-align",
            "--quiet",
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            sql,
        ]));
        String::from_utf8(out).unwrap().trim().into()
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        // SIGINT asks this test postmaster to stop all of its children and clean its socket.
        unsafe {
            libc::kill(self.process.id() as i32, libc::SIGINT);
        }
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if self.process.try_wait().is_ok_and(|s| s.is_some()) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn checked(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "fixture command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn local_socket_and_verified_tls_archives_restore_real_postgresql_data() {
    let Some(bin) = std::env::var_os("AIRGAP_TEST_POSTGRES_BIN") else {
        return;
    };
    let tools = Tools {
        bin: bin.into(),
        library: std::env::var_os("AIRGAP_TEST_POSTGRES_LIB").map(PathBuf::from),
    };
    let root = TempDir::new("pg");
    fs::set_permissions(&*root, fs::Permissions::from_mode(0o700)).unwrap();
    let source_root = root.join("a");
    let source = Cluster::start(&source_root, &tools, true);
    let target = Cluster::start(&root.join("b"), &tools, false);
    source.sql(
        &tools,
        "postgres",
        &format!("CREATE ROLE {USER} LOGIN PASSWORD '{TEST_PASSWORD}'"),
    );
    source.sql(&tools, "postgres", "CREATE DATABASE ledger");
    source.sql(&tools, "ledger", &format!(
        "CREATE SCHEMA airgap_backup; \
         CREATE TABLE airgap_backup.identity(source_id uuid PRIMARY KEY); \
         INSERT INTO airgap_backup.identity VALUES ('{MARKER}'); \
         CREATE TABLE public.ledger AS SELECT n, md5(n::text) AS entry FROM generate_series(1,5000) n; \
         ALTER TABLE public.ledger ADD PRIMARY KEY (n); \
         GRANT USAGE ON SCHEMA airgap_backup, public TO {USER}; \
         GRANT SELECT ON airgap_backup.identity, public.ledger TO {USER};"
    ));
    let oid: u32 = source
        .sql(
            &tools,
            "ledger",
            "SELECT oid FROM pg_database WHERE datname = current_database()",
        )
        .parse()
        .unwrap();
    let version: u32 = source
        .sql(&tools, "ledger", "SHOW server_version_num")
        .parse()
        .unwrap();
    let peer = std::env::var("USER").unwrap();
    let who = unsafe { libc::geteuid() };
    let mut database = Database {
        service_file: root.join("services.conf"),
        service: "backup".into(),
        database: "ledger".into(),
        database_oid: oid,
        user: USER.into(),
        server_major: (version / 10000) as u8,
        endpoint: Endpoint::Socket {
            directory: source.socket.clone(),
            port: source.port,
            peer: peer.clone(),
        },
    };
    named_service(
        &database.service_file,
        &format!(
            "[backup]\nhost={}\nport={}\ndbname=ledger\nuser={USER}\nsslmode=disable\nrequirepeer={peer}\n",
            source.socket.display(),
            source.port
        ),
    );
    database.check(MARKER).unwrap();
    let socket_archive = root.join("socket.dump");
    let original = now();
    let captured = database
        .capture_with(MARKER, &socket_archive, 10 << 20, &tools, who)
        .unwrap_or_else(|e| {
            panic!(
                "{e}: {}",
                fs::read_to_string(source_root.join("postgres.log")).unwrap()
            )
        });
    assert!((original..=now()).contains(&captured));

    let ca = source_root.join("server.crt");
    let passfile = root.join("pgpass");
    named_service(
        &passfile,
        &format!("*:{}:ledger:{USER}:{TEST_PASSWORD}\n", source.port),
    );
    let provision_tls = |host: &str| {
        named_service(
            &database.service_file,
            &format!(
                "[backup]\nhost={host}\nport={}\ndbname=ledger\nuser={USER}\nsslmode=verify-full\nsslrootcert={}\npassfile={}\n",
                source.port,
                ca.display(),
                passfile.display()
            ),
        )
    };
    provision_tls("127.0.0.1");
    database.endpoint = Endpoint::Tls {
        host: "127.0.0.1".into(),
        port: source.port,
    };
    let wrong_name = root.join("wrong-name.dump");
    assert!(
        database
            .capture_with(MARKER, &wrong_name, 10 << 20, &tools, who)
            .is_err()
    );
    assert!(!wrong_name.exists());

    provision_tls("localhost");
    database.endpoint = Endpoint::Tls {
        host: "localhost".into(),
        port: source.port,
    };
    let wrong_marker = "9463c50d-b4ca-45b8-b3ab-9e9fda329179";
    let wrong = root.join("wrong.dump");
    named_service(
        &passfile,
        &format!("*:{}:ledger:{USER}:invalid-fixture-password\n", source.port),
    );
    assert!(
        database
            .capture_with(MARKER, &wrong, 10 << 20, &tools, who)
            .is_err()
    );
    assert!(!wrong.exists());
    named_service(
        &passfile,
        &format!("*:{}:ledger:{USER}:{TEST_PASSWORD}\n", source.port),
    );
    assert!(
        database
            .capture_with(wrong_marker, &wrong, 10 << 20, &tools, who)
            .unwrap_err()
            .contains("does not match enrollment")
    );
    database.database_oid += 1;
    assert!(
        database
            .capture_with(MARKER, &wrong, 10 << 20, &tools, who)
            .is_err()
    );
    database.database_oid -= 1;
    assert!(!wrong.exists());
    let capped = root.join("capped.dump");
    assert!(
        database
            .capture_with(MARKER, &capped, 16, &tools, who)
            .unwrap_err()
            .contains("larger than the declared capacity")
    );
    assert!(fs::metadata(capped).unwrap().len() <= 16);
    let tls_archive = root.join("tls.dump");
    database
        .capture_with(MARKER, &tls_archive, 10 << 20, &tools, who)
        .unwrap();

    let damaged = root.join("truncated.dump");
    let bytes = fs::read(&tls_archive).unwrap();
    fs::write(&damaged, &bytes[..bytes.len() / 2]).unwrap();
    assert!(tools.verify(&damaged, None).is_err());
    let staged = root.join("staged");
    fs::create_dir(&staged).unwrap();
    let staged_archive = staged.join("recovered.dump");
    super::super::recover_file(&staged, &tls_archive, "recovered", "dump").unwrap();
    assert_eq!(fs::read(&staged_archive).unwrap(), bytes);
    assert!(super::super::recover_file(&staged, &tls_archive, "recovered", "dump").is_err());
    for (db, archive) in [
        ("recovery_socket", socket_archive),
        ("recovery_tls", staged_archive),
    ] {
        target.sql(&tools, "postgres", &format!("CREATE DATABASE {db}"));
        let mut restore = tools.command("pg_restore", "30s", None);
        target.settings(&mut restore, db);
        checked(
            restore
                .args([
                    "--exit-on-error",
                    "--single-transaction",
                    "--no-owner",
                    "--no-acl",
                ])
                .arg(archive),
        );
        let probe = "SELECT count(*) || ':' || sum(n) || ':' || md5(string_agg(entry, ',' ORDER BY n)) FROM public.ledger";
        assert_eq!(
            target.sql(&tools, db, probe),
            source.sql(&tools, "ledger", probe)
        );
        assert_eq!(
            target.sql(
                &tools,
                db,
                "SELECT source_id::text FROM airgap_backup.identity"
            ),
            MARKER
        );
    }
}
