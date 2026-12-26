use super::*;
use crate::{
    native::{ingest_stream, members::tests::tar, point, read},
    native_point::{Consistency, Filesystem, LeftOut, Lineage, ReadFrom, Receipt, Workload},
    testdir::TempDir,
};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, symlink};

fn receipt(mounts: &[&str]) -> Receipt {
    let server = ServerCapture {
        filesystems: mounts
            .iter()
            .map(|mount| Filesystem {
                mount: (*mount).into(),
                kind: "ext4".into(),
                read: ReadFrom::Live,
                why: Some("unsupported".into()),
                changed: 0,
                vanished: 0,
            })
            .collect(),
        left_out: vec![LeftOut {
            mount: "/mnt/nas".into(),
            why: "network".into(),
        }],
        ..ServerCapture::default()
    };
    Receipt {
        workload: Workload {
            lineage: Lineage {
                platform: "server".into(),
                source: "web".into(),
                instance: None,
                object: "server".into(),
                identity: "a".repeat(64),
            },
            name: "web".into(),
            label: "Linux server".into(),
            consistency: Some(server.consistency()),
            coordinated_storage: None,
            origin: None,
            server: Some(server),
        },
        layout: vec!["sda 20G disk".into()],
    }
}

fn pieces(bundle: &[u8], size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for piece in bundle.chunks(size) {
        out.extend((piece.len() as u32).to_le_bytes());
        out.extend(piece);
    }
    out.extend([0; 4]);
    out
}

fn sent(bundle: &[u8], receipt: &Receipt) -> Vec<u8> {
    let mut out = pieces(bundle, 65_537);
    out.extend(serde_json::to_vec(receipt).unwrap());
    out
}

fn store(root: &TempDir) -> Repo {
    let path = root.join("store");
    Repo::init(&path, &[42; 32], 1 << 20, 8 << 20).unwrap();
    Repo::open(&path, &[42; 32]).unwrap()
}

/// A server with a root filesystem and two more mounted on it, one below a folder the root
/// archive does not hold.
fn server(root: &TempDir) -> Vec<u8> {
    let base = root.join("root");
    std::fs::create_dir_all(base.join("etc/app")).unwrap();
    std::fs::create_dir_all(base.join("srv/data")).unwrap();
    std::fs::write(base.join("etc/hostname"), "web\n").unwrap();
    std::fs::write(base.join("etc/app/secret"), "s").unwrap();
    std::fs::set_permissions(
        base.join("etc/app/secret"),
        std::fs::Permissions::from_mode(0o4750),
    )
    .unwrap();
    std::fs::hard_link(base.join("etc/hostname"), base.join("etc/name")).unwrap();
    symlink("/etc/hostname", base.join("etc/link")).unwrap();
    let holes = File::create(base.join("etc/holes")).unwrap();
    holes.write_all_at(b"end", (12 << 20) - 3).unwrap();
    let data = root.join("data");
    std::fs::create_dir_all(data.join("www")).unwrap();
    std::fs::write(data.join("www/index.html"), vec![b'x'; 3 << 20]).unwrap();
    let deep = root.join("deep");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("file"), "deep").unwrap();
    [tar(&base), tar(&data), tar(&deep)].concat()
}

const MOUNTS: &[&str] = &["/", "/srv/data", "/run/media/deep"];

fn saved(root: &TempDir) -> (Repo, String, Vec<u8>) {
    let mut repo = store(root);
    let bundle = server(root);
    let point = ingest_stream(
        &mut repo,
        &sent(&bundle, &receipt(MOUNTS))[..],
        &root.0,
        100,
    )
    .unwrap();
    assert_eq!(point.bytes, bundle.len() as u64);
    (repo, point.snapshot, bundle)
}

fn names(listing: &Listing) -> Vec<(&str, char)> {
    listing
        .entries
        .iter()
        .map(|e| (e.name.as_str(), e.kind))
        .collect()
}

#[test]
fn a_streamed_server_reads_back_whole_and_its_folders_open() -> Res<()> {
    let root = TempDir::new("server-list");
    let (repo, name, bundle) = saved(&root);
    let mut out = Vec::new();
    let point = read(&repo, &name, &mut out)?;
    assert!(out == bundle, "the bundle came back changed");
    assert_eq!(
        point.workload.consistency,
        Some(Consistency::ReadWhileRunning)
    );
    let top = list(&repo, &name, "/")?;
    assert_eq!(names(&top), [("etc", 'd'), ("run", 'd'), ("srv", 'd')]);
    let etc = list(&repo, &name, "/etc/")?;
    assert_eq!(
        names(&etc),
        [
            ("app", 'd'),
            ("holes", 'f'),
            ("hostname", 'f'),
            ("link", 'l'),
            ("name", 'f')
        ]
    );
    assert_eq!(etc.entries[1].size, 12 << 20);
    assert_eq!(
        etc.entries[4].size, 4,
        "a second name shows the file's size"
    );
    assert_eq!(etc.entries[3].target.as_deref(), Some("/etc/hostname"));
    assert_eq!(names(&list(&repo, &name, "/srv")?), [("data", 'd')]);
    assert_eq!(names(&list(&repo, &name, "/srv/data")?), [("www", 'd')]);
    assert_eq!(names(&list(&repo, &name, "/run")?), [("media", 'd')]);
    assert_eq!(
        names(&list(&repo, &name, "/run/media/deep")?),
        [("file", 'f')]
    );
    for path in ["/none", "/etc/hostname", "etc", "/etc/../etc", "//etc"] {
        assert!(list(&repo, &name, path).is_err(), "{path}");
    }
    Ok(())
}

#[test]
fn one_file_comes_out_whole_and_nothing_else_does() -> Res<()> {
    let root = TempDir::new("server-file");
    let (repo, name, _) = saved(&root);
    let get = |path: &str, to: &str| fetch(&repo, &name, path, 64 << 20, &root.join(to));
    assert_eq!(get("/etc/name", "a")?.size, 4);
    assert_eq!(std::fs::read(root.join("a")).unwrap(), b"web\n");
    assert_eq!(
        std::fs::metadata(root.join("a")).unwrap().mode() & 0o777,
        0o600
    );
    get("/etc/holes", "b")?;
    let holes = std::fs::read(root.join("b")).unwrap();
    assert_eq!(
        (holes.len(), &holes[(12 << 20) - 3..]),
        (12 << 20, &b"end"[..])
    );
    get("/srv/data/www/index.html", "c")?;
    assert_eq!(std::fs::read(root.join("c")).unwrap(), vec![b'x'; 3 << 20]);
    assert!(get("/etc/hostname", "a").is_err(), "never over a file");
    assert_eq!(std::fs::read(root.join("a")).unwrap(), b"web\n");
    for (path, why) in [
        ("/etc", "folder"),
        ("/etc/link", "link to /etc/hostname"),
        ("/etc/none", "not in this backup"),
    ] {
        assert!(get(path, "d").unwrap_err().contains(why), "{path}");
    }
    assert!(
        fetch(&repo, &name, "/etc/holes", 1 << 20, &root.join("d"))
            .unwrap_err()
            .contains("too large")
    );
    assert!(!root.join("d").exists());
    Ok(())
}

#[test]
fn a_restored_tree_is_the_server_again() -> Res<()> {
    let root = TempDir::new("server-tree");
    let (repo, name, _) = saved(&root);
    let target = root.join("restore");
    let done = restore_tree(&repo, &name, &target)?;
    assert!(done.apart.is_empty(), "{done:?}");
    let files = target.join("files");
    let stat = |path: &str| std::fs::symlink_metadata(files.join(path)).unwrap();
    assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o7777, 0o700);
    assert_eq!(stat("etc/app/secret").mode() & 0o7777, 0o4750);
    assert_eq!(stat("etc/hostname").ino(), stat("etc/name").ino());
    assert_eq!(
        std::fs::read_link(files.join("etc/link")).unwrap(),
        Path::new("/etc/hostname")
    );
    assert_eq!(stat("etc/holes").len(), 12 << 20);
    assert!(stat("etc/holes").blocks() < 1024, "holes stay holes");
    assert_eq!(stat("srv/data/www/index.html").len(), 3 << 20);
    assert_eq!(
        std::fs::read(files.join("run/media/deep/file")).unwrap(),
        b"deep"
    );
    let layout = std::fs::read_to_string(target.join("disks.txt")).unwrap();
    assert!(layout.contains("sda 20G disk") && layout.contains("filesystem /srv/data ext4"));
    assert!(
        restore_tree(&repo, &name, &target)
            .unwrap_err()
            .contains("not empty")
    );
    Ok(())
}

/// The server chose every name in its backup. A link it left where its second filesystem was
/// mounted must not steer that filesystem out of the chosen folder.
#[test]
fn a_link_in_one_filesystem_never_redirects_the_next() -> Res<()> {
    let root = TempDir::new("server-link");
    let outside = root.join("outside");
    std::fs::create_dir_all(outside.join("data")).unwrap();
    let base = root.join("root");
    std::fs::create_dir_all(&base).unwrap();
    symlink(&outside, base.join("srv")).unwrap();
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("planted"), "x").unwrap();
    let mut repo = store(&root);
    let bundle = [tar(&base), tar(&data)].concat();
    let point = ingest_stream(
        &mut repo,
        &sent(&bundle, &receipt(&["/", "/srv/data"]))[..],
        &root.0,
        100,
    )?;
    let target = root.join("restore");
    let done = restore_tree(&repo, &point.snapshot, &target)?;
    assert_eq!(done.apart, ["/srv/data is in part-1"]);
    assert!(target.join("part-1/planted").exists());
    assert_eq!(std::fs::read_dir(outside.join("data")).unwrap().count(), 0);
    Ok(())
}

#[test]
fn files_hidden_under_a_mount_are_kept_apart() -> Res<()> {
    let root = TempDir::new("server-under");
    let base = root.join("root");
    std::fs::create_dir_all(base.join("srv")).unwrap();
    std::fs::write(base.join("srv/hidden"), "h").unwrap();
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("seen"), "s").unwrap();
    let mut repo = store(&root);
    let bundle = [tar(&base), tar(&data)].concat();
    let sent = sent(&bundle, &receipt(&["/", "/srv"]));
    let name = ingest_stream(&mut repo, &sent[..], &root.0, 100)?.snapshot;
    assert_eq!(names(&list(&repo, &name, "/srv")?), [("seen", 'f')]);
    let target = root.join("restore");
    restore_tree(&repo, &name, &target)?;
    assert!(target.join("files/srv/seen").exists());
    assert!(target.join("files/srv.under-mount/hidden").exists());
    Ok(())
}

#[test]
fn only_a_new_or_empty_folder_of_its_own_is_restored_into() {
    let root = TempDir::new("server-dest");
    let backups = root.join("store");
    std::fs::create_dir_all(&backups).unwrap();
    std::fs::create_dir_all(root.join("full/x")).unwrap();
    std::fs::create_dir_all(root.join("real")).unwrap();
    symlink(root.join("real"), root.join("link")).unwrap();
    let try_it = |path: &Path| destination(path, std::slice::from_ref(&backups)).map(|_| ());
    try_it(&root.join("new")).unwrap();
    try_it(&root.join("real")).unwrap();
    for path in [
        root.join("full"),
        root.join("link"),
        root.join("link/below"),
        root.join("none/below"),
        root.join("real/../new2"),
        backups.join("inside"),
        backups.clone(),
        root.0.clone(),
        "/etc/airgap-restore".into(),
        "/usr".into(),
        "/".into(),
        "relative".into(),
    ] {
        let why = try_it(&path).unwrap_err();
        if path.starts_with("/etc") || path.starts_with("/usr") {
            assert!(why.contains("system folders"), "{}: {why}", path.display());
        }
    }
    assert!(!root.join("new2").exists());
}

/// An open store is known by its descriptor and can have more than one volume. No path into one
/// of them is a place for files that are not encrypted, and the folder beside it is.
#[test]
fn no_way_into_an_open_store_is_restored_into() -> Res<()> {
    let root = TempDir::new("server-pinned");
    let (repo, name, _) = saved(&root);
    let first = std::fs::canonicalize(repo.logical_root()).unwrap();
    drop(repo);
    let second = std::fs::canonicalize(&root.0).unwrap().join("second");
    for folder in ["packs", "tmp"] {
        std::fs::create_dir_all(second.join(folder)).unwrap();
    }
    let pins = [&first, &second].map(|path| crate::repository::pin_test(path).unwrap());
    let repo = Repo::open_pinned(pins.into(), &[42; 32])?;
    assert!(repo.roots().iter().all(|r| r.starts_with("/proc")));
    for inside in [
        first.join("restore"),
        first.join("packs/restore"),
        second.join("restore"),
        second.join("tmp/restore"),
    ] {
        let why = restore_tree(&repo, &name, &inside).unwrap_err();
        assert!(
            why.contains("outside the one that holds the backups"),
            "{why}"
        );
        assert!(!inside.exists(), "{}", inside.display());
    }
    let beside = first.with_file_name("beside");
    restore_tree(&repo, &name, &beside)?;
    assert!(beside.join("files/etc/hostname").exists());
    Ok(())
}

/// The folder someone prepared for the restore must not stay open to them, or to anyone they
/// shared it with, while the server's files come back.
#[test]
fn a_folder_that_was_there_is_closed_to_everyone_else() {
    let root = TempDir::new("server-private");
    let shared = root.join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    // user::rwx, user:65534:rwx, group::---, mask::rwx, other::---
    let mut list = 2u32.to_le_bytes().to_vec();
    for (tag, rights, id) in [
        (1u16, 7u16, u32::MAX),
        (2, 7, 65534),
        (4, 0, u32::MAX),
        (16, 7, u32::MAX),
        (32, 0, u32::MAX),
    ] {
        list.extend(tag.to_le_bytes());
        list.extend(rights.to_le_bytes());
        list.extend(id.to_le_bytes());
    }
    let path = std::ffi::CString::new(shared.as_os_str().as_bytes()).unwrap();
    let lists = [c"system.posix_acl_access", c"system.posix_acl_default"];
    for name in lists {
        // SAFETY: two C strings, and a value with its length.
        let set = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                list.as_ptr().cast(),
                list.len(),
                0,
            )
        };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }
    std::fs::create_dir(root.join("store")).unwrap();
    destination(&shared, &[root.join("store")]).unwrap();
    let mode = std::fs::metadata(&shared).unwrap().mode();
    assert_eq!(mode & 0o7777, 0o700);
    for name in lists {
        // SAFETY: two C strings; with no buffer only the length is asked for.
        let length =
            unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        assert_eq!(length, -1, "{name:?} is still there");
    }
}

/// Only root can give a folder away, so the ownership half needs it. AIRGAP_NO_OWNERS is a folder
/// on a disk that stores none, such as a FAT one.
#[test]
#[ignore = "needs root"]
fn a_folder_of_another_user_becomes_root_s_own() {
    let root = TempDir::new("server-owner");
    let theirs = root.join("theirs");
    std::fs::create_dir(&theirs).unwrap();
    std::os::unix::fs::chown(&theirs, Some(65534), Some(65534)).unwrap();
    std::fs::set_permissions(&*root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let they_can = |script: &str| {
        use std::os::unix::process::CommandExt;
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", script, "sh"]).arg(&theirs);
        shell.uid(65534).gid(65534).stderr(Stdio::null());
        shell.status().unwrap().success()
    };
    assert!(they_can("ls \"$1\" && chmod 755 \"$1\""));
    std::fs::create_dir(root.join("store")).unwrap();
    let dir = destination(&theirs, &[root.join("store")]).unwrap();
    std::fs::write(at(&dir, "secret"), "x").unwrap();
    for script in ["ls \"$1\"", "cat \"$1/secret\"", "chmod 755 \"$1\""] {
        assert!(!they_can(script), "{script}");
    }
    let m = std::fs::metadata(&theirs).unwrap();
    assert_eq!((m.uid(), m.gid(), m.mode() & 0o7777), (0, 0, 0o700));
    if let Some(disk) = std::env::var_os("AIRGAP_NO_OWNERS") {
        let folder = Path::new(&disk).join("restore");
        let why = destination(&folder, &[root.join("store")]).unwrap_err();
        assert!(why.contains("keep other users out"), "{why}");
        assert!(!folder.exists());
    }
}

/// The places come from the other machine. None may lead out of the restored tree.
#[test]
fn a_mount_is_only_ever_put_below_the_tree() {
    const BAD: [&str; 8] = [
        "/..",
        "/../x",
        "/srv/../../x",
        "/a/./b",
        "//x",
        "/a//b",
        "/a/",
        "srv",
    ];
    for mount in BAD {
        assert!(!receipt(&["/", mount]).workload.valid_capture(), "{mount}");
    }
    for mount in ["/srv", "/srv/data", "/a/..b/c. d"] {
        assert!(receipt(&["/", mount]).workload.valid_capture(), "{mount}");
    }
    let root = TempDir::new("server-beneath");
    for folder in ["tree/srv", "part"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    let tree = open_dir(&root.join("tree")).unwrap();
    for mount in ["/..", "/../x", "/srv/../../x", "/"] {
        mount_into(&tree, mount, &root.join("part")).unwrap_err();
        assert!(root.join("part").exists() && !root.join("x").exists());
    }
}

#[test]
fn nothing_is_kept_of_a_stream_that_is_cut_or_does_not_match() {
    let root = TempDir::new("server-cut");
    let mut repo = store(&root);
    let bundle = server(&root);
    let good = sent(&bundle, &receipt(MOUNTS));
    let framed = pieces(&bundle, 65_537).len();
    let mut trailing = pieces(&bundle[..bundle.len() - 10_240], 65_537);
    trailing.extend(serde_json::to_vec(&receipt(MOUNTS)).unwrap());
    let mut large = good.clone();
    large.resize(framed + crate::native::RECEIPT_LIMIT as usize + 1, b' ');
    let mut other = receipt(MOUNTS);
    other.workload.consistency = Some(Consistency::CrashConsistent);
    for (what, stream) in [
        ("empty", vec![]),
        ("cut in a length", good[..2].to_vec()),
        ("cut in a piece", good[..framed / 2].to_vec()),
        ("no end mark", good[..framed - 4].to_vec()),
        ("no receipt", good[..framed].to_vec()),
        ("half a receipt", good[..good.len() - 1].to_vec()),
        ("an archive cut short", trailing),
        (
            "one filesystem too few",
            sent(&bundle, &receipt(&MOUNTS[..2])),
        ),
        ("a better label than earned", sent(&bundle, &other)),
        ("a receipt without end", large),
    ] {
        let said = ingest_stream(&mut repo, &stream[..], &root.0, 100).unwrap_err();
        if what == "empty" || what == "no end mark" || what.starts_with("cut in") {
            assert!(
                said.contains("stopped before it was complete"),
                "{what}: {said}"
            );
        }
        assert!(repo.list_snapshots().unwrap().is_empty(), "{what}");
    }
    // Also as the first thing the engine does on a new backup server.
    ingest_stream(&mut repo, &good[..], &root.join("new/state"), 100).unwrap();
    let name = &repo.list_snapshots().unwrap()[0];
    let whole = repo.load_snapshot(name).unwrap();
    assert!(point(&whole).is_some());
    let mut bare = whole.clone();
    bare.files.pop();
    assert!(point(&bare).is_none(), "a server's list belongs to it");
    let mut damaged = whole;
    damaged.meta["blake3"][INDEX] = serde_json::json!("0".repeat(64));
    repo.replace_fixture_snapshot(&damaged).unwrap();
    assert!(read(&repo, name, &mut io::sink()).is_err());
}

/// tar calls it a success when a disk will not take an attribute, so the restore has to say it.
#[test]
fn an_attribute_that_could_not_be_set_is_reported() {
    let root = TempDir::new("native-server-attribute");
    let base = root.join("base");
    std::fs::create_dir(&base).unwrap();
    std::fs::write(base.join("file"), "x").unwrap();
    // No kernel lets anyone set an attribute outside the known families.
    let bundle = Command::new(TAR)
        .args(["--create", "--file=-", "--format=posix", "--xattrs"])
        .arg("--pax-option=SCHILY.xattr.airgap.unknown:=v")
        .arg("--directory")
        .arg(&base)
        .arg(".")
        .output()
        .unwrap()
        .stdout;
    let mut repo = store(&root);
    let point = ingest_stream(
        &mut repo,
        &sent(&bundle, &receipt(&["/"]))[..],
        &root.0,
        100,
    )
    .unwrap();
    let out = root.join("out");
    let done = restore_tree(&repo, &point.snapshot, &out).unwrap();
    assert_eq!(std::fs::read(out.join("files/file")).unwrap(), b"x");
    assert_eq!(done.apart.len(), 1, "{:?}", done.apart);
    assert!(
        done.apart[0].starts_with("2 extended attributes of / could not be set"),
        "{:?}",
        done.apart
    );
}

#[test]
fn a_server_is_only_as_still_as_its_weakest_filesystem() {
    let mut server = receipt(&["/", "/boot", "/srv"]).workload.server.unwrap();
    server.filesystems[0].read = ReadFrom::Lvm;
    server.filesystems[2].read = ReadFrom::Btrfs;
    assert_eq!(server.consistency(), Consistency::CrashConsistent);
    server.filesystems[1].changed = 1;
    assert_eq!(server.consistency(), Consistency::ReadWhileRunning);
    server.filesystems[1].changed = 0;
    server.filesystems[2].read = ReadFrom::Live;
    assert_eq!(server.consistency(), Consistency::ReadWhileRunning);
}
