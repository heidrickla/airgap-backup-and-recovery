use super::*;
use crate::testdir::{TempDir, stub};

const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn target() -> Target {
    let profile: Profile = serde_json::from_value(json!({
        "platform":"server","address":"web.example.org","ssh":"sys-1","native":{"ssh":"sys-1"}
    }))
    .unwrap();
    profile.check().unwrap();
    let object = Object {
        id: "server".into(),
        kind: "server".into(),
        name: "web".into(),
        identity: Some(ID.into()),
        ..Object::default()
    };
    let source: Source = serde_json::from_value(json!({
        "id":"web","connection":"sys-1","platform":"server","label":"Web server",
        "address":"web.example.org","instance":ID,"scanned":1,"attempted":1,"objects":[object]
    }))
    .unwrap();
    Target::new(&source, &object, &profile).unwrap()
}

/// Runs a capture between a stand-in server and a stand-in engine. The engine keeps what it
/// was sent and commits only when `commit` says so.
fn run(root: &TempDir, server: &str, engine: &str) -> Res<Point> {
    let ssh = root.join("ssh");
    let store = root.join("engine");
    stub(&ssh, &format!("#!/bin/sh\ncat >/dev/null &\n{server}"));
    stub(&store, &format!("#!/bin/sh\n{engine}"));
    let mut store = sys::cmd(store.to_str().unwrap()).unwrap();
    store.current_dir(&root.0);
    capture_with(
        &target(),
        sys::cmd(ssh.to_str().unwrap()).unwrap(),
        "program",
        store,
        &mut Log::journal(),
    )
}

fn said(identity: &str, end: &str) -> String {
    format!(
        "printf 'the files'\nprintf '@identity\\t{identity}\\n@fs\\t0\\t/\\text4\\tlive\\tunsupported\\n@begin\\t0\\n{end}' >&2\n"
    )
}

/// A failed capture ends the engine at any moment. The part that keeps what was sent runs beside
/// it, so it still reads to the end and only then gives the file its name.
const KEEP: &str = "exec 3<&0\n(cat <&3 >part && mv part sent) &\necho ready\nwait\n";
const WHOLE: &str = "@end\\t0\\t0\\n@done\\t1\\n";

/// Splits what the engine was sent into the bundle, the end mark, and the receipt.
fn sent(root: &TempDir) -> (Vec<u8>, bool, Vec<u8>) {
    let kept = root.join("sent");
    let start = std::time::Instant::now();
    while !kept.exists() {
        assert!(start.elapsed().as_secs() < 60, "the record never ended");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let bytes = fs::read(kept).unwrap();
    let (mut at, mut bundle) = (0, vec![]);
    while let Some(length) = bytes.get(at..at + 4) {
        let length = u32::from_le_bytes(length.try_into().unwrap()) as usize;
        at += 4;
        if length == 0 {
            return (bundle, true, bytes[at..].to_vec());
        }
        bundle.extend(&bytes[at..at + length]);
        at += length;
    }
    (bundle, false, vec![])
}

#[test]
fn a_whole_capture_ends_with_its_receipt() {
    let root = TempDir::new("server-whole");
    // This engine never answers with a point, so the capture fails, after sending all of it.
    let e = run(&root, &said(ID, WHOLE), KEEP).unwrap_err();
    assert!(e.contains("no receipt"), "{e}");
    let (bundle, ended, receipt) = sent(&root);
    assert_eq!((bundle.as_slice(), ended), (&b"the files"[..], true));
    let receipt: Receipt = serde_json::from_slice(&receipt).unwrap();
    assert!(receipt.workload.valid_capture());
    assert_eq!(receipt.workload.lineage.platform, "server");
    assert_eq!(receipt.workload.lineage.identity, ID);
    assert_eq!(
        receipt.workload.consistency,
        Some(Consistency::ReadWhileRunning)
    );
}

/// The engine commits on the end mark, so it must never be sent after a failure.
#[test]
fn a_failed_capture_never_sends_the_end_mark() {
    let other = "f".repeat(64);
    for (what, server, want) in [
        ("cut off", said(ID, ""), "before the end"),
        (
            "unreadable",
            said(
                ID,
                "tar: ./x: Cannot open: Permission denied\\n@end\\t0\\t2\\n@done\\t1\\n",
            ),
            "Permission denied",
        ),
        ("bad exit", said(ID, WHOLE) + "exit 255\n", "ended early"),
        ("another machine", said(&other, WHOLE), "Another machine"),
        ("no name", said("x", WHOLE), "does not understand"),
    ] {
        let root = TempDir::new("server-failed");
        let e = run(&root, &server, KEEP).unwrap_err();
        assert!(e.contains(want), "{what}: {e}");
        let (bundle, ended, _) = sent(&root);
        assert_eq!(
            (bundle.as_slice(), ended),
            (&b"the files"[..], false),
            "{what}"
        );
    }
}

#[test]
fn the_server_is_left_alone_until_the_store_is_ready() {
    let root = TempDir::new("server-ready");
    let touched = root.join("touched");
    let server = format!("touch '{}'\n{}", touched.display(), said(ID, WHOLE));
    let e = run(
        &root,
        &server,
        "echo 'airgap-engine: no space: the store is full' >&2\nexit 1\n",
    )
    .unwrap_err();
    assert!(e.contains("disk that holds the backups is full"), "{e}");
    assert!(!touched.exists());
    let e = run(&root, &server, "echo ready\nhead -c 4 >/dev/null\necho 'airgap-engine: the store is damaged' >&2\nexit 1\n").unwrap_err();
    assert!(e.contains("the store is damaged"), "{e}");
}

fn point(server: bool) -> Point {
    let mut workload = target().workload();
    if server {
        workload.server = Some(crate::native_point::ServerCapture::default());
    } else {
        workload.lineage.platform = "docker".into();
    }
    Point {
        snapshot: "20261225-000000_x".into(),
        time: String::new(),
        bytes: 1,
        workload,
    }
}

#[test]
fn only_a_servers_files_open_and_only_by_plain_paths() {
    let browse = |path: &str| Task::Browse {
        snapshot: "s".into(),
        path: path.into(),
    };
    let restore = |destination: &str, revision: &str| Task::Restore {
        snapshot: "s".into(),
        destination: destination.into(),
        revision: revision.into(),
    };
    assert_eq!(handles(&browse("/etc"), &point(true)), Ok(true));
    assert!(handles(&browse("/etc"), &point(false)).is_err());
    for path in ["etc", "/etc/../x", "/etc/", "", "--help"] {
        assert!(handles(&browse(path), &point(true)).is_err(), "{path}");
    }
    assert_eq!(
        handles(&restore("/srv/back", LOCAL), &point(true)),
        Ok(true)
    );
    assert_eq!(handles(&restore("copy", "x"), &point(false)), Ok(false));
    for (path, revision) in [
        ("/srv/back", "x"),
        ("/", LOCAL),
        ("back", LOCAL),
        ("/a/../b", LOCAL),
    ] {
        assert!(
            handles(&restore(path, revision), &point(true)).is_err(),
            "{path}"
        );
    }
    let verify = Task::Verify {
        snapshot: "s".into(),
    };
    assert_eq!(handles(&verify, &point(true)), Ok(false));
}
