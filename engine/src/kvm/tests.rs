use super::*;
use crate::govc::{Disk, NicHw};
use crate::journal::{Journal, Remover, allowed, execute, plan};
use crate::store::tests::{backup, disk_like, small_repo};
use crate::testdir::TempDir;

const RUN: &str = "20261116-070000";
const STAMP: &str = "20261117-090000";

fn disk(part: &str, controller: &str, capacity: u64) -> Disk {
    Disk {
        part: part.into(),
        key: 2000,
        label: format!("Hard disk {part}"),
        capacity,
        file: format!("[ds] vm/{part}.vmdk"),
        thin: true,
        controller_key: 1000,
        unit: 0,
        controller: controller.into(),
    }
}

fn hw(guest_id: &str, controllers: &[&str]) -> Hardware {
    Hardware {
        cpus: 2,
        memory_mb: 4096,
        guest_id: guest_id.into(),
        firmware: "efi".into(),
        controller: "pvscsi".into(),
        nic_adapter: "vmxnet3".into(),
        disks: controllers
            .iter()
            .enumerate()
            .map(|(i, c)| disk(&format!("disk{i}"), c, 1 << 20))
            .collect(),
        secure_boot: false,
        nics: vec![NicHw {
            mac: "02:00:5e:00:53:01".into(),
            adapter: "vmxnet3".into(),
            port_group: Some("LAN".into()),
        }],
    }
}

/// A store with one snapshot of `vm` (two disks with zero runs), a destination, a mark file and a
/// stand-in converter that records each call and does what `mode` says.
struct World {
    /// The store, and nothing else.
    st: TempDir,
    /// The destination, the mark and state files, the journal and the stand-in.
    t: TempDir,
    repo: Repo,
    snap: Snapshot,
    images: Vec<Vec<u8>>,
    p: Paths,
}

impl World {
    fn new(tag: &str, vm: &str, guest_id: &str, mark: Option<&str>, mode: &str) -> World {
        let st = TempDir::new(&format!("{tag}-store"));
        let t = TempDir::new(tag);
        let mut repo = small_repo(&st);
        let images = vec![disk_like(5, 1 << 20), {
            let mut v = vec![0u8; 1 << 20];
            v[300_000..300_010].copy_from_slice(b"second-dsk");
            v
        }];
        let mut s = backup(
            &mut repo,
            vm,
            RUN,
            &[("disk0.raw", &images[0]), ("disk1.raw", &images[1])],
        );
        s.meta = json!({"hardware": hw(guest_id, &["pvscsi", "pvscsi"])});
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let readyfix = t.0.join("readyfix.json");
        if let Some(m) = mark {
            fs::write(&readyfix, m).unwrap();
        }
        fs::create_dir(t.0.join("obs")).unwrap();
        let v2v = t.0.join("fake-v2v");
        let calls = t.0.join("calls");
        // The stand-in: `--version` answers; a conversion records its argv and environment,
        // marks each image it was given as converted, then does what the mode says.
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo "virt-v2v-in-place 2.6.0"; echo version >> '{calls}'; exit 0; fi
{{ printf 'argv'; for a in "$@"; do printf ' %s' "$a"; done; echo; echo "tmp=$VIRT_V2V_TMPDIR"; echo "win=${{VIRTIO_WIN:-}}"; }} >> '{calls}'
xml=""; for a in "$@"; do xml="$a"; done
[ -d "$VIRT_V2V_TMPDIR" ] || exit 9
for f in $(sed -n "s/.*<source file='\([^']*\)'.*/\1/p" "$xml"); do printf 'CONVERTED' | dd of="$f" bs=1 seek=0 conv=notrunc 2>/dev/null; done
case '{mode}' in
  ok) echo 'converted'; exit 0 ;;
  fail) echo 'virt-v2v-in-place: error: inspection could not detect the source guest' >&2; exit 1 ;;
  observe) cp '{journal}' '{obs}/journal.jsonl'; cp '{state}' '{obs}/state.json'; ls '{dest}' > '{obs}/dest'; cp -a '{dest}' '{obs}/dest-tree'; exit 0 ;;
esac
"#,
            calls = calls.display(),
            journal = t.0.join("journal.jsonl").display(),
            state = t.0.join("kvm-restores.json").display(),
            obs = t.0.join("obs").display(),
            dest = dest.display(),
        );
        crate::testdir::stub(&v2v, &script);
        let iso = t.0.join("virtio-win.iso");
        World {
            p: Paths {
                state: t.0.join("kvm-restores.json"),
                readyfix,
                virtio_win: iso,
                v2v,
            },
            st,
            t,
            repo,
            snap: s,
            images,
        }
    }

    fn dest(&self) -> PathBuf {
        self.t.0.join("dest")
    }

    fn run(&self) -> Res<String> {
        let mut tr = Track::new(Journal::at(&self.t.0), "restore-kvm-test");
        restore(
            &self.repo,
            &self.snap,
            &self.dest(),
            STAMP,
            &self.p,
            &mut tr,
            1_763_370_000,
        )
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.t.0.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn listing(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.dest())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn status(&self, name: &str) -> Value {
        read_state(&self.p.state).unwrap().unwrap()["restores"][name].clone()
    }

    /// Every pack and manifest in the store, with its bytes.
    fn store_bytes(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(d: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for e in fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push((p.clone(), fs::read(&p).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.st.0, &mut out);
        out.sort();
        out
    }
}

const MARKED: &str = r#"{"schema":1,"vms":{"Wiki":{"mark":"convert"}}}"#;

fn name() -> String {
    restore_name("Wiki", STAMP)
}

/// Route b's whole path: a marked VM's images are written, converted once by virt-v2v-in-place
/// with paths only inside the work directory, and only then renamed to the final name.
#[test]
fn a_marked_vm_is_converted_once_and_only_then_takes_its_name() {
    let w = World::new("kvm-ok", "Wiki", "ubuntu64Guest", Some(MARKED), "ok");
    let said = w.run().unwrap();
    assert!(said.contains("converted by virt-v2v-in-place"), "{said}");
    assert_eq!(w.listing(), [name()]);
    let done = w.dest().join(name());
    let work = w.dest().join(format!("{}.work", name()));
    let calls = w.calls();
    assert_eq!(calls[0], "version", "{calls:?}");
    let argv: Vec<_> = calls.iter().filter(|c| c.starts_with("argv")).collect();
    assert_eq!(argv.len(), 1, "{calls:?}");
    assert_eq!(
        *argv[0],
        format!(
            "argv -i libvirtxml --root single --block-driver virtio-scsi --machine-readable {}",
            work.join("domain.xml").display()
        )
    );
    assert_eq!(calls[2], format!("tmp={}", work.join("v2v-tmp").display()));
    assert_eq!(calls[3], "win=", "a Linux guest gets no VIRTIO_WIN");
    // The converter changed the images it was given and nothing else; the rest is the backup.
    for (i, img) in w.images.iter().enumerate() {
        let got = fs::read(done.join(format!("disk{i}.raw"))).unwrap();
        assert_eq!(&got[..9], b"CONVERTED");
        assert_eq!(got[9..], img[9..], "disk{i}");
    }
    let notes: Value = serde_json::from_slice(&fs::read(done.join("kvm.json")).unwrap()).unwrap();
    assert_eq!(notes["converted"], true);
    assert_eq!(notes["disk_bus"], BLOCK_DRIVER);
    assert_eq!(notes["virt_v2v"], "virt-v2v-in-place 2.6.0");
    // The converter ran against the private work paths, but a published XML
    // must point at the files that still exist after the atomic rename.
    let xml = fs::read_to_string(done.join("domain.xml")).unwrap();
    assert!(!xml.contains(&work.to_string_lossy().to_string()));
    for index in 0..w.images.len() {
        let path = done.join(format!("disk{index}.raw"));
        assert!(xml.contains(&format!("source file='{}'", esc(&path.to_string_lossy()))));
    }
    assert!(
        !done.join("v2v-tmp").exists(),
        "the overlay directory is removed"
    );
    assert_eq!(w.status(&name())["status"], "ready");
    let jobs = Journal::at(&w.t.0).state().unwrap();
    assert_eq!(jobs["restore-kvm-test"].unreleased().count(), 0);
}

/// An unmarked VM is restored as the backup's bytes, sparse, and the converter is never run.
#[test]
fn an_unmarked_vm_is_restored_without_calling_the_converter() {
    // Wiki's mark was cleared; another VM's mark is not Wiki's.
    let marks =
        r#"{"vms":{"Wiki":{"marked":"2026-11-17T01:00:00Z"},"monitor":{"mark":"convert"}}}"#;
    let w = World::new("kvm-plain", "Wiki", "ubuntu64Guest", Some(marks), "ok");
    let said = w.run().unwrap();
    assert!(said.contains("not converted"), "{said}");
    assert!(w.calls().is_empty(), "{:?}", w.calls());
    let done = w.dest().join(name());
    for (i, img) in w.images.iter().enumerate() {
        assert_eq!(&fs::read(done.join(format!("disk{i}.raw"))).unwrap(), img);
    }
    assert!(!done.join("domain.xml").exists());
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(done.join("disk1.raw")).unwrap();
    assert!(m.blocks() * 512 < m.len() / 2, "the zero chunks are holes");
    assert_eq!(w.status(&name())["convert"], false);
}

/// A conversion that fails leaves no final name: the half-converted images are kept as
/// `.failed` with the log and a note, the state says failed (the console's alert), and the store
/// is byte for byte what it was.
#[test]
fn a_failed_conversion_keeps_the_images_under_a_failed_name_and_never_the_final_one() {
    let w = World::new("kvm-fail", "Wiki", "ubuntu64Guest", Some(MARKED), "fail");
    let before = w.store_bytes();
    let e = w.run().unwrap_err();
    assert!(
        e.contains("conversion failed") && e.contains("exited 1"),
        "{e}"
    );
    let failed = format!("{}.failed", name());
    assert_eq!(w.listing(), std::slice::from_ref(&failed));
    let dir = w.dest().join(&failed);
    let log = fs::read_to_string(dir.join("v2v.log")).unwrap();
    assert!(log.contains("could not detect the source guest"), "{log}");
    assert!(
        fs::read_to_string(dir.join("FAILED.txt"))
            .unwrap()
            .contains("never import or boot")
    );
    let st = w.status(&name());
    assert_eq!(st["status"], "failed");
    assert!(st["error"].as_str().unwrap().contains("exited 1"));
    assert_eq!(w.store_bytes(), before, "the backup is untouched");
    let jobs = Journal::at(&w.t.0).state().unwrap();
    assert_eq!(jobs["restore-kvm-test"].unreleased().count(), 0);
}

/// A kill during the conversion: what the stand-in saw mid-run is what a kill leaves (the work
/// directory under its work name, its journal row unreleased, the state working, no final name),
/// and reconcile's undo deletes the directory and marks the restore failed.
#[test]
fn a_kill_mid_conversion_leaves_a_work_directory_reconcile_deletes() {
    let w = World::new("kvm-kill", "Wiki", "ubuntu64Guest", Some(MARKED), "observe");
    w.run().unwrap();
    let work = w.dest().join(format!("{}.work", name()));
    let obs = w.t.0.join("obs");
    assert_eq!(
        fs::read_to_string(obs.join("dest")).unwrap().trim(),
        format!("{}.work", name()),
        "mid-conversion only the work name exists"
    );
    let held = Journal::at(&obs).state().unwrap();
    let held: Vec<_> = held["restore-kvm-test"]
        .unreleased()
        .map(|(_, h)| h.res.clone())
        .collect();
    assert_eq!(
        held,
        [Resource::KvmWork {
            dir: work.to_string_lossy().into_owned()
        }]
    );
    let mid_state: Value =
        serde_json::from_slice(&fs::read(obs.join("state.json")).unwrap()).unwrap();
    assert_eq!(mid_state["restores"][name()]["status"], "working");

    // Put back exactly what the kill leaves: the work tree and state as the stand-in saw them.
    fs::remove_dir_all(w.dest()).unwrap();
    std::process::Command::new("cp")
        .args(["-a"])
        .arg(obs.join("dest-tree"))
        .arg(w.dest())
        .status()
        .unwrap();
    assert!(work.join("disk0.raw").is_file());
    fs::copy(obs.join("state.json"), &w.p.state).unwrap();
    // Reconcile over the journal the kill left, by the journal's own plan and execute: the
    // remover is the GovcRemover's kvm-work arm with the test's state file.
    struct Rm<'a>(&'a Path);
    impl Remover for Rm<'_> {
        fn remove(&self, r: &Resource) -> Removal {
            match r {
                Resource::KvmWork { dir } => reconcile_work(Path::new(dir), self.0, 1_763_380_000),
                _ => Removal::Failed("not kvm-work".into()),
            }
        }
    }
    let j = Journal::at(&obs);
    let p = plan(&j.state().unwrap(), &|_| false);
    assert_eq!(p.remove.len(), 1, "{p:?}");
    let rep = execute(&j, &p, &Rm(&w.p.state), "test");
    assert_eq!(
        (rep.removed.len(), rep.failed.len()),
        (1, 0),
        "{:?}",
        rep.failed
    );
    assert!(
        fs::read_dir(w.dest()).unwrap().next().is_none(),
        "nothing left to import"
    );
    let st = read_state(&w.p.state).unwrap().unwrap();
    assert_eq!(st["restores"][name()]["status"], "failed");
    // Every row is closed, and a second pass finds nothing to do.
    assert!(plan(&j.state().unwrap(), &|_| false).remove.is_empty());
    assert!(matches!(
        reconcile_work(&work, &w.p.state, 1_763_390_000),
        Removal::Gone
    ));
}

/// A kill after the rename and before the state was written: the finished restore is kept.
#[test]
fn reconcile_after_the_rename_keeps_the_finished_restore() {
    let t = TempDir::new("kvm-after-rename");
    let done = t.0.join(name());
    fs::create_dir(&done).unwrap();
    let state = t.0.join("kvm-restores.json");
    fs::write(
        &state,
        format!(r#"{{"restores":{{"{}":{{"status":"working"}}}}}}"#, name()),
    )
    .unwrap();
    let out = reconcile_work(&t.0.join(format!("{}.work", name())), &state, 1);
    assert!(matches!(out, Removal::Gone));
    assert!(done.is_dir());
    assert_eq!(
        read_state(&state).unwrap().unwrap()["restores"][name()]["status"],
        "ready"
    );
}

/// The journal lets reconcile delete only a work directory this module names.
#[test]
fn the_journal_deletes_only_kvm_work_directories() {
    for (dir, ok) in [
        ("/srv/x/Wiki-kvm-20261117-090000.work", true),
        ("/srv/x/Wiki-kvm-20261117-090000", false),
        ("/srv/x/Wiki-kvm-2026.work", false),
        ("relative/Wiki-kvm-20261117-090000.work", false),
        ("/srv/../Wiki-kvm-20261117-090000.work", false),
        ("/srv/x/.hidden-kvm-20261117-090000.work", false),
        ("/", false),
    ] {
        let r = Resource::KvmWork { dir: dir.into() };
        assert_eq!(allowed(&r).is_ok(), ok, "{dir}");
    }
}

/// The input description follows the man page's template, on the disks' own buses.
#[test]
fn the_libvirt_description_names_every_image_on_its_source_bus() {
    let mut h = hw("ubuntu64Guest", &["pvscsi", "sata", "ide", ""]);
    h.disks[0].part = "disk0".into();
    let x = domain_xml("a&b", &h, Path::new("/srv/r/w'x")).unwrap();
    assert!(x.contains("<name>a&amp;b</name>"), "{x}");
    assert!(x.contains("<memory>4194304</memory>") && x.contains("<vcpu>2</vcpu>"));
    for (i, (dev, bus)) in [
        ("sda", "scsi"),
        ("sdb", "sata"),
        ("hda", "ide"),
        ("sdc", "scsi"),
    ]
    .iter()
    .enumerate()
    {
        assert!(
            x.contains(&format!(
                "<source file='/srv/r/w&apos;x/disk{i}.raw'/>\n      <target dev='{dev}' bus='{bus}'/>"
            )),
            "disk{i}: {x}"
        );
    }
    assert!(x.contains("<mac address='02:00:5e:00:53:01'/>"));
    assert!(!x.contains("firmware") && !x.contains("loader"));
    assert_eq!(target("sd", 26), "sdaa");
    let e = domain_xml("n", &hw("ubuntu64Guest", &["nvme"]), Path::new("/")).unwrap_err();
    assert!(e.contains("nvme"), "{e}");
}

/// A Windows guest takes its drivers from the virtio-win ISO; without it nothing is written.
#[test]
fn a_windows_guest_converts_only_with_the_virtio_win_iso() {
    let marked = r#"{"vms":{"builder":{"mark":"convert"}}}"#;
    let w = World::new(
        "kvm-win-noiso",
        "builder",
        "windows9_64Guest",
        Some(marked),
        "ok",
    );
    let e = w.run().unwrap_err();
    assert!(e.contains("virtio-win.iso is missing"), "{e}");
    assert!(w.listing().is_empty() && w.calls().is_empty());
    assert!(!w.p.state.exists(), "refused before anything was recorded");

    let w = World::new("kvm-win", "builder", "windows9_64Guest", Some(marked), "ok");
    fs::write(&w.p.virtio_win, b"iso").unwrap();
    w.run().unwrap();
    assert!(
        w.calls()
            .contains(&format!("win={}", w.p.virtio_win.display())),
        "{:?}",
        w.calls()
    );
}

/// An unreadable mark file is never read as "not marked": the restore stops.
#[test]
fn an_unreadable_mark_file_stops_the_restore() {
    let w = World::new("kvm-badmark", "Wiki", "ubuntu64Guest", Some("[1,2]"), "ok");
    let e = w.run().unwrap_err();
    assert!(e.contains("readyfix.json"), "{e}");
    assert!(w.listing().is_empty() && w.calls().is_empty());
}

/// Too little room for the images (holes not counted) and the converter's overlay stops it
/// before anything is written.
#[test]
fn too_little_space_stops_the_restore_first() {
    let w = World::new("kvm-space", "Wiki", "ubuntu64Guest", Some(MARKED), "ok");
    let h = hw("ubuntu64Guest", &["pvscsi"]);
    let e = prepare(V2V_TMP_SPACE, 1000, "Wiki", &h, &w.p).unwrap_err();
    assert!(e.contains("GB needed"), "{e}");
    assert!(prepare(V2V_TMP_SPACE + 2000, 1000, "Wiki", &h, &w.p).is_ok());
    let unmarked = World::new("kvm-space-plain", "monitor", "ubuntu64Guest", None, "ok");
    assert!(prepare(1100, 1000, "monitor", &h, &unmarked.p).is_ok());
}

/// A restore never writes over an earlier one of the same name.
#[test]
fn an_existing_restore_of_the_same_name_is_never_written_over() {
    let w = World::new("kvm-exists", "Wiki", "ubuntu64Guest", None, "ok");
    fs::create_dir(w.dest().join(format!("{}.failed", name()))).unwrap();
    let e = w.run().unwrap_err();
    assert!(e.contains("never writes over"), "{e}");
}
