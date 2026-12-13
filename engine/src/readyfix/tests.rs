use super::*;
use crate::journal::{Remover, allowed, execute, plan};
use crate::testdir::{TempDir, stub};
use std::cell::RefCell;

const VM: &str = "Wiki";

#[test]
fn live_fix_requires_the_latest_inspection() {
    let mut row = linux_row();
    assert!(require_latest(VM, &row, "02_Wiki").is_err());
    row["snapshot"] = json!("01_Wiki");
    assert!(require_latest(VM, &row, "02_Wiki").is_err());
    assert!(require_latest(VM, &row, "01_Wiki").is_ok());
}

fn linux_row() -> Value {
    json!({
        "os": "linux", "verdict": "not ready",
        "kernel": {"kernel": "6.8.0-88-generic"},
        "missing": [
            {"kind": "fstab", "device": "/dev/sda2", "mount": "/boot", "item": "/etc/fstab mounts /boot by /dev/sda2"},
            {"kind": "grub-root", "item": "the boot entry's root=/dev/sda1"},
            {"kind": "net-name", "names": ["ens192"], "item": "netplan matches ens192 by name"},
            {"kind": "initramfs-module", "module": "virtio_scsi", "item": "virtio_scsi in the initramfs"},
            {"kind": "vmware-tools", "item": "legacy VMware Tools installed"},
        ]
    })
}

fn linux_plan() -> FixPlan {
    plan_for(VM, &linux_row(), "20261117-010000").unwrap()
}

const ALL: [&str; 4] = ["fstab", "grub", "net", "initramfs"];

/// vCenter and one guest in memory. Every call ticks twice, before and after its effect, so a
/// kill can land on either side of it.
#[derive(Default)]
struct St {
    /// (name, moref, the guest as it was when the snapshot was made)
    snaps: Vec<(String, String, Vec<String>)>,
    current: Option<String>,
    /// The steps applied in the guest.
    guest: Vec<String>,
    made: u32,
    ticks: u32,
    kill_at: Option<u32>,
    fail_step: Option<&'static str>,
    revert_fails: bool,
    revert_applies_error: bool,
    remove_fails: bool,
    /// snapshot.create cut off: vCenter's task may or may not make it.
    create_unknown: bool,
    reverts: u32,
    removes: u32,
    /// The guest's VMware Tools stopped.
    tools_down: bool,
    guest_check_fails: bool,
    answer_calls: u32,
    /// The guest login cannot act as root.
    login_fails: bool,
    prechecks: u32,
    answer_needs_precheck: bool,
    /// The state file, replaced by one of another shape when a revert takes effect.
    break_on_revert: Option<PathBuf>,
}

#[derive(Default)]
struct Fake {
    st: RefCell<St>,
}

impl Fake {
    fn tick(&self) {
        let kill = {
            let mut s = self.st.borrow_mut();
            s.ticks += 1;
            s.kill_at == Some(s.ticks)
        };
        if kill {
            panic!("killed at tick");
        }
    }
    fn call<T>(&self, what: &str, f: impl FnOnce(&mut St) -> T) -> T {
        let _ = what;
        self.tick();
        let r = f(&mut self.st.borrow_mut());
        self.tick();
        r
    }
}

impl Vc for Fake {
    fn snapshots(&self, _: &str) -> Res<Option<Vec<(String, String)>>> {
        self.call("snapshots", |s| {
            Ok(Some(
                s.snaps
                    .iter()
                    .map(|(n, m, _)| (n.clone(), m.clone()))
                    .collect(),
            ))
        })
    }
    fn current_snapshot(&self, _: &str) -> Res<Option<String>> {
        self.call("current", |s| Ok(s.current.clone()))
    }
    fn task_state(&self, _: &str, name: &str, task: SnapshotTask, since: u64) -> Res<TaskState> {
        self.call("task", |s| {
            let morefs: Vec<&str> = s
                .snaps
                .iter()
                .filter(|(n, _, _)| n == name)
                .map(|(_, m, _)| m.as_str())
                .collect();
            Ok(task_verdict(
                task,
                &morefs,
                s.current.as_deref(),
                unix_now(),
                since,
            ))
        })
    }
    fn snapshot_create(&self, _: &str, name: &str) -> Res<()> {
        self.call("create", |s| {
            if s.create_unknown {
                return Err(format!("{} snapshot.create timed out", exec::UNKNOWN));
            }
            s.made += 1;
            let g = s.guest.clone();
            s.current = Some(format!("snapshot-{}", s.made));
            s.snaps
                .push((name.into(), format!("snapshot-{}", s.made), g));
            Ok(())
        })
    }
    fn snapshot_revert(&self, _: &str, moref: &str) -> Res<()> {
        self.call("revert", |s| {
            if s.revert_fails {
                return Err("revert refused".into());
            }
            let g = s
                .snaps
                .iter()
                .find(|x| x.1 == moref)
                .ok_or("no such")?
                .2
                .clone();
            s.guest = g;
            s.reverts += 1;
            s.current = Some(moref.into());
            if s.revert_applies_error {
                return Err("govc lost the successful response".into());
            }
            if let Some(p) = &s.break_on_revert {
                std::fs::write(p, "[]").unwrap();
            }
            Ok(())
        })
    }
    fn snapshot_remove(&self, _: &str, moref: &str) -> Res<()> {
        self.call("remove", |s| {
            if s.remove_fails {
                return Err("remove refused".into());
            }
            s.snaps.retain(|x| x.1 != moref);
            s.removes += 1;
            Ok(())
        })
    }
    fn tools_running(&self, _: &str) -> Res<bool> {
        self.call("tools", |s| Ok(!s.tools_down))
    }
    fn upload(&self, _: &str, _: &Path, _: &str) -> Res<()> {
        self.call("upload", |_| Ok(()))
    }
    fn precheck(&self, _: &str, _: Os) -> Res<String> {
        self.call("precheck", |s| {
            s.prechecks += 1;
            if s.login_fails {
                Err("sudo: a password is required".into())
            } else {
                Ok("logged in".into())
            }
        })
    }
    fn run(&self, _: &str, _: Os, id: &str, _: &str) -> Res<String> {
        self.call(&format!("run:{id}"), |s| {
            if id == "answer" {
                s.answer_calls += 1;
                if s.answer_needs_precheck && s.prechecks == 0 {
                    return Err("sudo mode was not selected".into());
                }
                if s.guest_check_fails {
                    return Err("guest.run login failed".into());
                }
                return Ok(String::new());
            }
            if s.fail_step == Some(id) {
                return Err(format!("{id} broke"));
            }
            s.guest.push(id.into());
            Ok("ok".into())
        })
    }
}

/// Reconcile's remover over the fake, one per pass as `GovcRemover` is.
struct Rm<'a>(&'a Fake, PathBuf, FixUndo);
impl Remover for Rm<'_> {
    fn remove(&self, r: &Resource) -> Removal {
        self.2.remove(self.0, r, unix_now(), &self.1)
    }
}

struct Run {
    _t: TempDir,
    j: Journal,
    state: PathBuf,
}

fn setup(tag: &str) -> Run {
    let t = TempDir::new(tag);
    let j = Journal::at(&t.0);
    let mut r = Row::new("started", "ready-fix-test");
    r.cmd = Some("ready-fix".into());
    r.pid = Some(1);
    r.pid_start = Some(1);
    r.boot = Some("b".into());
    j.append(&r).unwrap();
    let state = t.0.join("readyfix.json");
    Run { j, state, _t: t }
}

fn run_fix(r: &Run, f: &Fake) -> Res<String> {
    let mut t = Track::new(Journal::at(r.j.path.parent().unwrap()), "ready-fix-test");
    fix(f, &mut t, VM, &linux_plan(), unix_now(), &r.state)
}

fn reconcile(r: &Run, f: &Fake) -> crate::journal::Report {
    let p = plan(&r.j.state().unwrap(), &|_| false);
    execute(
        &r.j,
        &p,
        &Rm(f, r.state.clone(), FixUndo::default()),
        "test",
    )
}

fn open_rows(r: &Run) -> usize {
    plan(&r.j.state().unwrap(), &|_| false).remove.len()
}

fn live_of(r: &Run) -> Value {
    read_state(&r.state).unwrap().unwrap()["vms"][VM]["live"].clone()
}

/// After a kill and one reconcile, the clock passes the create window and reconcile runs again:
/// every row has closed, or its snapshot is kept and the live record says a person decides.
fn settled_or_shown_to_a_person(r: &Run, f: &Fake, at: &str) {
    crate::util::skew_clock(create_wait() + 1);
    reconcile(r, f);
    crate::util::skew_clock(0);
    if f.st.borrow().snaps.is_empty() {
        assert_eq!(open_rows(r), 0, "{at}: a row stayed open with no snapshot");
    } else {
        assert!(open_rows(r) > 0, "{at}: untracked snapshot");
        let live = live_of(r);
        assert!(
            live["status"] == "failed" && live["snapshot_kept"] == true && live["pending"] != true,
            "{at}: a kept snapshot is not shown to a person: {live}"
        );
    }
}

#[test]
fn a_fix_that_passes_keeps_the_changes_and_removes_its_snapshot() {
    let r = setup("fix-ok");
    let f = Fake::default();
    let out = run_fix(&r, &f).unwrap();
    assert!(out.contains("fixed live"), "{out}");
    let s = f.st.borrow();
    assert_eq!(s.guest, ALL);
    assert!(s.snaps.is_empty());
    assert_eq!((s.reverts, s.removes), (0, 1));
    assert!(
        s.answer_calls >= 1,
        "the final guest command check did not run"
    );
    assert_eq!(open_rows(&r), 0);
    let l = live_of(&r);
    assert_eq!(l["status"], "fixed");
    assert!(l["at_stamp"].as_str().is_some_and(crate::util::valid_stamp));
    assert_eq!(l["left"], json!(["legacy VMware Tools installed"]));
    assert!(cbt_floor_in(&r).is_none());
}

fn cbt_floor_in(r: &Run) -> Option<String> {
    read_state(&r.state).unwrap().and_then(|v| {
        v["vms"][VM]["reverted"]["at_stamp"]
            .as_str()
            .map(str::to_string)
    })
}

#[test]
fn a_failed_step_reverts_the_vm_and_removes_the_snapshot() {
    let r = setup("fix-step-fails");
    let f = Fake::default();
    f.st.borrow_mut().fail_step = Some("net");
    let e = run_fix(&r, &f).unwrap_err();
    assert!(e.contains("net failed: net broke"), "{e}");
    assert!(e.contains("back as it was"), "{e}");
    let s = f.st.borrow();
    assert!(s.guest.is_empty(), "fstab and grub ran, then were reverted");
    assert!(s.snaps.is_empty());
    assert_eq!((s.reverts, s.removes), (1, 1));
    assert_eq!(open_rows(&r), 0);
    let l = live_of(&r);
    assert_eq!(
        (l["status"].as_str(), l["step"].as_str()),
        (Some("failed"), Some("net"))
    );
    assert_eq!(l["reverted"], true);
    // The next backup of the VM reads it whole.
    assert!(cbt_floor_in(&r).is_some());
}

#[test]
fn a_failed_revert_is_never_followed_by_the_remove() {
    let r = setup("fix-revert-fails");
    let f = Fake::default();
    {
        let mut s = f.st.borrow_mut();
        s.fail_step = Some("grub");
        s.revert_fails = true;
    }
    let e = run_fix(&r, &f).unwrap_err();
    assert!(e.contains("the snapshot is kept"), "{e}");
    assert_eq!(f.st.borrow().snaps.len(), 1);
    assert_eq!(f.st.borrow().removes, 0);
    assert_eq!(live_of(&r)["snapshot_kept"], true);
    // The uncertain revert keeps a conservative CBT floor.
    assert!(cbt_floor_in(&r).is_some());
    assert_eq!(open_rows(&r), 1);
    let rep = reconcile(&r, &f);
    assert_eq!(rep.failed.len(), 1, "{:?}", rep.failed);
    assert_eq!(f.st.borrow().snaps.len(), 1);
    assert_eq!(f.st.borrow().removes, 0);
    // A later healthy guest does not make an uncertain revert safe to repeat.
    f.st.borrow_mut().revert_fails = false;
    let rep = reconcile(&r, &f);
    assert_eq!(rep.failed.len(), 1, "{:?}", rep.removed);
    assert_eq!(f.st.borrow().reverts, 0);
    f.st.borrow_mut().snaps.clear();
    assert_eq!(reconcile(&r, &f).removed.len(), 1);
    assert_eq!(open_rows(&r), 0);
}

#[test]
fn a_vm_is_reverted_at_most_once() {
    // The fix reverts, the remove fails; reconcile only removes, never reverts again.
    let r = setup("fix-revert-once");
    let f = Fake::default();
    {
        let mut s = f.st.borrow_mut();
        s.fail_step = Some("initramfs");
        s.remove_fails = true;
    }
    run_fix(&r, &f).unwrap_err();
    assert_eq!(f.st.borrow().reverts, 1);
    f.st.borrow_mut()
        .guest
        .push("work the guest did since".into());
    f.st.borrow_mut().remove_fails = false;
    let rep = reconcile(&r, &f);
    assert_eq!(rep.removed.len(), 1, "{:?}", rep.failed);
    let s = f.st.borrow();
    assert_eq!(s.reverts, 1);
    assert_eq!(s.guest, ["work the guest did since"]);
    assert!(s.snaps.is_empty());
}

#[test]
fn an_applied_revert_with_a_lost_response_is_never_repeated() {
    let r = setup("fix-revert-lost-response");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    f.st.borrow_mut().guest.push("step".into());
    f.st.borrow_mut().revert_applies_error = true;
    open_row(&r, 1, unix_now(), true, 0);
    assert_eq!(reconcile(&r, &f).failed.len(), 1);
    assert_eq!(f.st.borrow().reverts, 1);
    f.st.borrow_mut().revert_applies_error = false;
    f.st.borrow_mut().guest.push("new work".into());
    reconcile(&r, &f);
    assert_eq!(
        f.st.borrow().reverts,
        1,
        "reconcile repeated a revert with an unknown outcome"
    );
    assert_eq!(f.st.borrow().guest, ["new work"]);
}

#[test]
fn a_missing_snapshot_allows_manual_resolution_of_an_unknown_revert() {
    let r = setup("fix-missing-revert-snapshot");
    let f = Fake::default();
    record_revert(&r.state, VM, SNAP, unix_now(), false, "test", None).unwrap();
    assert_eq!(
        undo(&f, VM, SNAP, unix_now(), Undo::Revert, unix_now(), &r.state),
        Removal::Gone
    );
    assert_eq!(revert_record(&r.state, VM, SNAP).unwrap(), Some(false));
}

#[test]
fn a_completed_step_needs_the_guest_command_check() {
    let r = setup("fix-guest-command-fails");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    open_row(&r, 1, unix_now(), false, 1);
    f.st.borrow_mut().guest_check_fails = true;
    assert_eq!(reconcile(&r, &f).failed.len(), 1);
    assert_eq!(f.st.borrow().snaps.len(), 1);
}

#[test]
fn a_completed_fix_keeps_its_snapshot_until_the_guest_check_passes() {
    let r = setup("fix-final-answer-fails");
    let f = Fake::default();
    f.st.borrow_mut().guest_check_fails = true;
    let mut plan = linux_plan();
    plan.steps.retain(|s| s.id == "fstab");
    let mut t = Track::new(Journal::at(r.j.path.parent().unwrap()), "ready-fix-test");
    let err = fix(&f, &mut t, VM, &plan, unix_now(), &r.state).unwrap_err();
    assert!(err.contains("guest stopped answering"), "{err}");
    assert!(f.st.borrow().answer_calls >= ANSWER_TRIES);
    assert_eq!(f.st.borrow().reverts, 1);
}

#[test]
fn an_unlisted_create_is_closed_after_the_client_timeout() {
    let r = setup("fix-create-timeout");
    let f = Fake::default();
    open_row(&r, 1, unix_now() - create_wait() - 1, false, 0);
    set_live(
        &r.state,
        VM,
        json!({"status": "running", "snapshot": SNAP, "os": "linux"}),
    );
    assert_eq!(reconcile(&r, &f).removed.len(), 1);
    assert_eq!(open_rows(&r), 0);
    assert!(live_of(&r)["pending"].is_null());
}

#[test]
fn reconcile_prechecks_before_a_completed_steps_guest_command() {
    let r = setup("fix-reconcile-precheck");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    open_row(&r, 1, unix_now(), false, 1);
    f.st.borrow_mut().answer_needs_precheck = true;
    assert_eq!(reconcile(&r, &f).removed.len(), 1);
    assert_eq!(f.st.borrow().prechecks, 1);
}

#[test]
fn reconcile_keeps_the_snapshot_and_names_a_failed_precheck() {
    let r = setup("fix-reconcile-login-failed");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    open_row(&r, 1, unix_now(), false, 1);
    f.st.borrow_mut().login_fails = true;
    let report = reconcile(&r, &f);
    assert_eq!(report.failed.len(), 1);
    assert!(
        report.failed[0]
            .to_string()
            .contains("sudo: a password is required"),
        "{report:?}"
    );
    assert_eq!(f.st.borrow().snaps.len(), 1);
}

#[test]
fn reconcile_asks_whether_tools_run_before_any_guest_call() {
    let r = setup("fix-reconcile-tools-first");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    open_row(&r, 1, unix_now(), false, 1);
    f.st.borrow_mut().tools_down = true;
    let rep = reconcile(&r, &f);
    assert_eq!(rep.failed.len(), 1);
    let said = rep.failed[0].to_string();
    assert!(said.contains("VMware Tools are not running"), "{said}");
    let s = f.st.borrow();
    assert_eq!(
        (s.prechecks, s.answer_calls),
        (0, 0),
        "a guest call was made"
    );
    assert_eq!(s.snaps.len(), 1);
}

#[test]
fn a_lost_revert_response_is_proven_by_a_reference_that_was_read_and_changed() {
    let r = setup("fix-before-changed");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    f.st.borrow_mut().current = Some("snapshot-0".into());
    f.st.borrow_mut().revert_applies_error = true;
    open_row(&r, 1, unix_now(), true, 0);
    let rep = reconcile(&r, &f);
    assert_eq!((rep.removed.len(), rep.failed.len()), (1, 0), "{rep:?}");
    let s = f.st.borrow();
    assert_eq!((s.reverts, s.snaps.len()), (1, 0));
    drop(s);
    // The response was lost before the outcome was recorded: a later reconcile proves it too.
    let r = setup("fix-before-changed-later");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    record_revert(
        &r.state,
        VM,
        SNAP,
        unix_now(),
        false,
        "test",
        Some("snapshot-0"),
    )
    .unwrap();
    let out = undo(
        &f,
        VM,
        SNAP,
        unix_now(),
        Undo::RevertWithinBound,
        unix_now(),
        &r.state,
    );
    assert!(matches!(out, Removal::Removed(_)), "{out:?}");
    assert_eq!(revert_record(&r.state, VM, SNAP).unwrap(), Some(true));
    assert_eq!(f.st.borrow().reverts, 0);
}

#[test]
fn a_revert_whose_previous_reference_was_not_read_stays_unknown() {
    let r = setup("fix-before-unread");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    f.st.borrow_mut().current = None;
    f.st.borrow_mut().revert_applies_error = true;
    open_row(&r, 1, unix_now(), true, 0);
    // The revert took effect and the reference now names the snapshot, but nothing was read
    // before it to compare with: a person decides.
    let rep = reconcile(&r, &f);
    assert_eq!((rep.removed.len(), rep.failed.len()), (0, 1), "{rep:?}");
    assert_eq!(f.st.borrow().snaps.len(), 1);
    assert_eq!(revert_record(&r.state, VM, SNAP).unwrap(), Some(false));
    f.st.borrow_mut().revert_applies_error = false;
    let rep = reconcile(&r, &f);
    assert_eq!((rep.removed.len(), rep.failed.len()), (0, 1), "{rep:?}");
    let s = f.st.borrow();
    assert_eq!((s.reverts, s.snaps.len()), (1, 1));
}

#[test]
fn an_uncertain_revert_row_is_not_pending_and_names_what_a_person_does() {
    let r = setup("fix-uncertain-row");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    f.st.borrow_mut().revert_applies_error = true;
    open_row(&r, 1, unix_now(), true, 0);
    set_live(
        &r.state,
        VM,
        json!({"status": "running", "snapshot": SNAP, "os": "linux"}),
    );
    assert_eq!(reconcile(&r, &f).failed.len(), 1);
    let live = live_of(&r);
    assert_eq!(live["status"], "failed");
    assert_ne!(live["pending"], true, "{live}");
    assert_eq!(live["snapshot_kept"], true);
    let said = live["error"].as_str().unwrap();
    for part in [
        "inspect",
        "vCenter",
        "by hand",
        "remove the snapshot",
        "run reconcile",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(!said.contains("tries again"), "{said}");
    // A pass that follows leaves the row as it is and issues no second revert.
    reconcile(&r, &f);
    assert_eq!(f.st.borrow().reverts, 1);
    assert_eq!(live_of(&r), live);
}

/// A govc stand-in that answers `vm.info -json <vm>` with the file `info-<vm>` and nothing else.
fn govc_serving(d: &Path, infos: &[(&str, &str)]) -> Govc {
    let bin = d.join("govc");
    stub(
        &bin,
        "#!/bin/sh\nif [ \"$1 $2\" = 'vm.info -json' ] && [ -f \"$FAKE_DIR/info-$3\" ]; then cat \"$FAKE_DIR/info-$3\"; else exit 2; fi\n",
    );
    for (vm, text) in infos {
        std::fs::write(d.join(format!("info-{vm}")), text).unwrap();
    }
    let mut env = BTreeMap::new();
    env.insert("FAKE_DIR".into(), d.to_string_lossy().into_owned());
    Govc::fake(&bin.to_string_lossy(), env)
}

/// vm.info -json of `VM` with these (name, moref) snapshots and this current reference.
fn info_with(snaps: &[(&str, &str)], current: Option<&str>) -> String {
    let list: Vec<Value> = snaps
        .iter()
        .map(|(n, m)| {
            json!({"name": n, "snapshot": {"type": "VirtualMachineSnapshot", "value": m},
                "childSnapshotList": []})
        })
        .collect();
    let mut snapshot = json!({"rootSnapshotList": list});
    if let Some(c) = current {
        snapshot["currentSnapshot"] = json!({"type": "VirtualMachineSnapshot", "value": c});
    }
    json!({"virtualMachines": [{"name": VM, "snapshot": snapshot}]}).to_string()
}

#[test]
fn govc_proves_create_and_revert_from_recorded_snapshot_fields() {
    let r = setup("fix-govc-proof");
    let d = r.j.path.parent().unwrap();
    let g = govc_serving(
        d,
        &[
            (
                VM,
                include_str!("../../tests/samples/readyfix-vm-info.json"),
            ),
            (
                "CertStore",
                include_str!("../../../console/tests/samples/vminfo.json"),
            ),
        ],
    );
    let vc = GovcVc::vcenter(&g);
    assert_eq!(
        vc.snapshots(VM).unwrap().unwrap(),
        vec![(SNAP.into(), "snapshot-67".into())]
    );
    assert_eq!(
        vc.task_state(VM, SNAP, SnapshotTask::Create, unix_now())
            .unwrap(),
        TaskState::Succeeded
    );
    assert_eq!(
        vc.task_state(VM, SNAP, SnapshotTask::Revert, unix_now())
            .unwrap(),
        TaskState::Succeeded
    );
    // The console's captured vm.info fixture has no snapshot: absence after the
    // client timeout proves a refused or never-sent create without TaskInfo.
    assert!(vc.snapshots("CertStore").unwrap().unwrap().is_empty());
    assert_eq!(
        vc.task_state(
            "CertStore",
            SNAP,
            SnapshotTask::Create,
            unix_now() - create_wait() - 1
        )
        .unwrap(),
        TaskState::Failed
    );
}

#[test]
fn govc_task_state_holds_each_negative_rule() {
    let r = setup("fix-govc-negative");
    let d = r.j.path.parent().unwrap();
    let state = |g: &Govc, task, since| {
        GovcVc::vcenter(g)
            .task_state(VM, SNAP, task, since)
            .unwrap()
    };
    let now = unix_now();
    // No snapshot of the name: a create is still running inside the window, failed after it.
    let none = govc_serving(
        d,
        &[(
            VM,
            &info_with(&[("other", "snapshot-1")], Some("snapshot-1")),
        )],
    );
    assert_eq!(state(&none, SnapshotTask::Create, now), TaskState::Running);
    assert_eq!(
        state(&none, SnapshotTask::Create, now - create_wait() - 1),
        TaskState::Failed
    );
    // Two snapshots of one name prove neither a create nor a revert, current or not.
    let two = govc_serving(
        d,
        &[(
            VM,
            &info_with(
                &[(SNAP, "snapshot-2"), (SNAP, "snapshot-3")],
                Some("snapshot-2"),
            ),
        )],
    );
    assert_eq!(state(&two, SnapshotTask::Create, now), TaskState::Unknown);
    assert_eq!(state(&two, SnapshotTask::Revert, now), TaskState::Unknown);
    // A revert is proven only by the target being the current snapshot.
    let elsewhere = govc_serving(
        d,
        &[(
            VM,
            &info_with(
                &[(SNAP, "snapshot-2"), ("other", "snapshot-1")],
                Some("snapshot-1"),
            ),
        )],
    );
    assert_eq!(
        state(&elsewhere, SnapshotTask::Revert, now),
        TaskState::Unknown
    );
    let unset = govc_serving(d, &[(VM, &info_with(&[(SNAP, "snapshot-2")], None))]);
    assert_eq!(state(&unset, SnapshotTask::Revert, now), TaskState::Unknown);
    let at_target = govc_serving(
        d,
        &[(
            VM,
            &info_with(
                &[(SNAP, "snapshot-2"), ("other", "snapshot-1")],
                Some("snapshot-2"),
            ),
        )],
    );
    assert_eq!(
        state(&at_target, SnapshotTask::Revert, now),
        TaskState::Succeeded
    );
}

#[test]
fn a_maximum_length_job_id_still_makes_a_short_snapshot_name() {
    let r = setup("fix-max-name");
    let f = Fake::default();
    let job = format!("ready-fix-20261117-010000-{}", "9".repeat(40));
    let mut t = Track::new(Journal::at(r.j.path.parent().unwrap()), &job);
    fix(&f, &mut t, VM, &linux_plan(), unix_now(), &r.state).unwrap();
    let name = live_of(&r)["snapshot"].as_str().unwrap().to_owned();
    assert!(name.len() <= 80, "{} characters: {name}", name.len());
    assert!(valid_fix_name(&name));
}

#[test]
fn a_late_create_is_removed_after_it_appears() {
    let r = setup("fix-create-late");
    let f = Fake::default();
    open_row(&r, 1, unix_now(), false, 0);
    assert_eq!(reconcile(&r, &f).failed.len(), 1);
    f.snapshot_create(VM, SNAP).unwrap();
    assert_eq!(reconcile(&r, &f).removed.len(), 1);
    assert!(f.st.borrow().snaps.is_empty());
}

#[test]
fn a_refused_create_releases_its_absent_snapshot_after_the_wait() {
    let r = setup("fix-create-failed");
    let f = Fake::default();
    open_row(&r, 1, unix_now() - create_wait() - 1, false, 0);
    assert_eq!(reconcile(&r, &f).removed.len(), 1);
    assert_eq!(open_rows(&r), 0);
}

#[test]
fn snapshot_names_differ_for_fixes_at_the_same_second() {
    let r = setup("fix-name-unique");
    let f = Fake::default();
    let now = unix_now();
    let mut first = Track::new(Journal::at(r.j.path.parent().unwrap()), "ready-fix-test");
    fix(&f, &mut first, VM, &linux_plan(), now, &r.state).unwrap();
    let mut second = Track::new(Journal::at(r.j.path.parent().unwrap()), "ready-fix-test");
    fix(&f, &mut second, VM, &linux_plan(), now, &r.state).unwrap();
    let names: Vec<String> =
        r.j.rows()
            .unwrap()
            .iter()
            .filter_map(|row| match &row.res {
                Some(Resource::FixSnapshot { name, .. }) => Some(name.clone()),
                _ => None,
            })
            .collect();
    assert!(names.len() >= 2);
    assert_ne!(names[0], *names.last().unwrap());
}

#[test]
fn a_fix_killed_before_and_after_every_journal_write_reconciles_safely() {
    for fail_step in [None, Some("net")] {
        let reference = Fake::default();
        reference.st.borrow_mut().fail_step = fail_step;
        let r = setup("fix-write-reference");
        fault_at(None);
        let _ = run_fix(&r, &reference);
        let writes = fault_at(None);
        assert!(
            writes >= 12,
            "only {writes} journal boundaries were observed"
        );
        for at in 1..=writes {
            let r = setup("fix-write-kill");
            let f = Fake::default();
            f.st.borrow_mut().fail_step = fail_step;
            fault_at(Some(at));
            let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_fix(&r, &f)));
            fault_at(None);
            assert!(killed.is_err(), "write tick {at} did not kill the fix");
            let rep = reconcile(&r, &f);
            let s = f.st.borrow();
            assert!(s.reverts <= 1, "revert repeated at write tick {at}");
            assert!(
                s.snaps.is_empty() || open_rows(&r) > 0,
                "snapshot lost from the journal at write tick {at}"
            );
            drop(s);
            settled_or_shown_to_a_person(&r, &f, &format!("write tick {at}"));
            let s = f.st.borrow();
            if s.snaps.is_empty() && !s.guest.is_empty() && s.reverts == 0 {
                assert!(
                    s.answer_calls > 0,
                    "snapshot removed without a guest command check at write tick {at}; report={rep:?}; rows={:?}",
                    r.j.rows().unwrap()
                );
            }
        }
    }
}

/// A fix killed at every tick, before or after each effect, is reconciled to the one outcome its
/// open row names, worked out from where the kill landed: before the create nothing exists; in
/// the create the row waits for the create's limit; between the create and the end of the last
/// step the VM is reverted once; after it every step stays. A kill inside the fix's own revert
/// leaves the snapshot for a person, never a second revert.
#[test]
fn a_fix_killed_partway_is_reconciled_to_exactly_one_outcome() {
    let all: Vec<String> = ALL.iter().map(|s| s.to_string()).collect();
    for fail_step in [None, Some("grub")] {
        let reference = Fake::default();
        reference.st.borrow_mut().fail_step = fail_step;
        let _ = run_fix(&setup("fix-kill-ref"), &reference);
        let total = reference.st.borrow().ticks;
        for k in 1..=total {
            let r = setup("fix-kill");
            let f = Fake::default();
            {
                let mut s = f.st.borrow_mut();
                s.fail_step = fail_step;
                s.kill_at = Some(k);
            }
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_fix(&r, &f)));
            assert_eq!(res.is_err(), k <= total, "killed at {k}");
            f.st.borrow_mut().kill_at = None;
            reconcile(&r, &f);
            let s = f.st.borrow();
            assert!(s.reverts <= 1, "reverted twice at tick {k}");
            if !s.snaps.is_empty() {
                assert!(open_rows(&r) > 0, "untracked snapshot at tick {k}");
            }
            if s.snaps.is_empty() && !s.guest.is_empty() {
                assert_eq!(s.guest, all, "partial work without rollback at tick {k}");
            }
            if let Some(v) = read_state(&r.state).unwrap() {
                let l = &v["vms"][VM]["live"];
                if open_rows(&r) == 0 {
                    assert_ne!(l["status"], "running", "fail_step {fail_step:?}, tick {k}");
                }
            }
            drop(s);
            settled_or_shown_to_a_person(&r, &f, &format!("fail_step {fail_step:?}, tick {k}"));
        }
    }
}

/// Appends an open fix row, as a fix would have left it.
fn open_row(r: &Run, id: u64, since: u64, revert: bool, steps_done: u32) {
    let mut row = Row::new("acquired", "ready-fix-test");
    row.id = Some(id);
    row.res = Some(Resource::FixSnapshot {
        vm: VM.into(),
        name: SNAP.into(),
        since,
        revert,
        steps_done,
        steps: 4,
    });
    r.j.append(&row).unwrap();
}

const SNAP: &str = "airgap-readyfix-20261117-010000";

#[test]
fn a_row_kept_by_a_newer_row_is_kept_with_it() {
    // Killed between writing the step's revert row and closing the row before it: both open.
    // Past the bound the revert row keeps the snapshot for a person, and the older remove-only
    // row must not delete it.
    let r = setup("fix-memo");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    let since = unix_now() - 2 * REVERT_BOUND;
    open_row(&r, 1, since, false, 1);
    open_row(&r, 2, since, true, 1);
    let rep = reconcile(&r, &f);
    assert_eq!(
        (rep.removed.len(), rep.failed.len()),
        (0, 2),
        "{:?}",
        rep.removed
    );
    let s = f.st.borrow();
    assert_eq!((s.reverts, s.removes, s.snaps.len()), (0, 0, 1));
}

#[test]
fn a_guest_that_stopped_answering_after_a_step_keeps_its_snapshot() {
    let r = setup("fix-guest-down");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    open_row(&r, 1, unix_now(), false, 2);
    set_live(&r.state, VM, json!({"status": "running", "snapshot": SNAP}));
    f.st.borrow_mut().tools_down = true;
    let rep = reconcile(&r, &f);
    assert_eq!(rep.failed.len(), 1);
    assert!(
        rep.failed[0].to_string().contains("guest check failed"),
        "{:?}",
        rep.failed
    );
    assert_eq!(f.st.borrow().snaps.len(), 1);
    // The card no longer reads running: failed, with the undo still pending.
    let l = live_of(&r);
    assert_eq!(
        (l["status"].as_str(), &l["pending"]),
        (Some("failed"), &json!(true))
    );
    // The guest answers again: removed only, the two steps kept, and the card says so.
    f.st.borrow_mut().tools_down = false;
    let rep = reconcile(&r, &f);
    assert_eq!(rep.removed.len(), 1, "{:?}", rep.failed);
    assert_eq!((f.st.borrow().reverts, f.st.borrow().snaps.len()), (0, 0));
    let l = live_of(&r);
    assert!(l["pending"].is_null(), "{l}");
    assert!(
        l["error"].as_str().unwrap().contains("after 2 of 4 steps"),
        "{l}"
    );
}

#[test]
fn a_snapshot_kept_for_a_person_and_reverted_by_hand_sets_the_cbt_floor() {
    // The guest stopped after a step, so reconcile kept the snapshot; a person reverted to it in
    // vCenter (keeping it) and the guest came back. Reconcile then only removes, and the disk the
    // next backup reads is not the one CBT last described.
    let r = setup("fix-person-revert");
    let f = Fake::default();
    f.snapshot_create(VM, SNAP).unwrap();
    open_row(&r, 1, unix_now(), false, 2);
    f.st.borrow_mut().tools_down = true;
    assert_eq!(reconcile(&r, &f).failed.len(), 1);
    f.snapshot_revert(VM, "snapshot-1").unwrap();
    f.st.borrow_mut().tools_down = false;
    let rep = reconcile(&r, &f);
    assert_eq!(rep.removed.len(), 1, "{:?}", rep.failed);
    assert!(cbt_floor_in(&r).is_some());
}

#[test]
fn a_revert_whose_record_failed_is_never_repeated() {
    let r = setup("fix-record-fails");
    let f = Fake::default();
    {
        let mut s = f.st.borrow_mut();
        s.fail_step = Some("net");
        s.break_on_revert = Some(r.state.clone());
    }
    // The revert lands, and the state file breaks before its outcome is written.
    let e = run_fix(&r, &f).unwrap_err();
    assert!(e.contains("recording it failed"), "{e}");
    assert_eq!(f.st.borrow().reverts, 1);
    // The file is mended as it was just before the revert: the intent, never its outcome.
    std::fs::remove_file(&r.state).unwrap();
    record_revert(
        &r.state,
        VM,
        &live_name(&f),
        unix_now(),
        false,
        "the engine",
        None,
    )
    .unwrap();
    f.st.borrow_mut().break_on_revert = None;
    f.st.borrow_mut().guest.push("work since".into());
    let rep = reconcile(&r, &f);
    assert_eq!(rep.failed.len(), 1, "{:?}", rep.removed);
    let s = f.st.borrow();
    assert_eq!((s.reverts, s.snaps.len()), (1, 1));
    assert_eq!(s.guest, ["work since"]);
    // The next backup reads the disk whole.
    drop(s);
    f.st.borrow_mut().snaps.clear();
    assert_eq!(reconcile(&r, &f).removed.len(), 1);
    assert!(cbt_floor_in(&r).is_some());
}

fn live_name(f: &Fake) -> String {
    f.st.borrow().snaps[0].0.clone()
}

#[test]
fn a_snapshot_found_gone_after_a_step_sets_the_cbt_floor() {
    // A person reverted to the snapshot and removed it: CBT no longer describes the disk.
    let r = setup("fix-gone-floor");
    let f = Fake::default();
    open_row(&r, 1, unix_now(), false, 3);
    let rep = reconcile(&r, &f);
    assert_eq!(rep.removed.len(), 1, "{:?}", rep.failed);
    assert!(cbt_floor_in(&r).is_some());
    // Gone before any step changed nothing: no floor.
    let r = setup("fix-gone-nofloor");
    open_row(&r, 1, unix_now() - create_wait() - 1, false, 0);
    let rep = reconcile(&r, &f);
    assert_eq!(rep.removed.len(), 1, "{:?}", rep.failed);
    assert!(cbt_floor_in(&r).is_none());
}

#[test]
fn the_create_wait_is_snapshot_creates_own_limit() {
    let s = spec_for(&["snapshot.create"], "");
    assert_eq!(
        create_wait(),
        s.overall.unwrap().as_secs() * u64::from(s.attempts)
    );
    assert!(create_wait() >= 3600);
}

#[test]
fn past_the_bound_reconcile_reverts_nothing_and_a_person_decides() {
    let t = TempDir::new("fix-bound");
    let state = t.0.join("readyfix.json");
    let f = Fake::default();
    f.snapshot_create(VM, "airgap-readyfix-20261117-010000")
        .unwrap();
    let now = unix_now();
    let res = Resource::FixSnapshot {
        vm: VM.into(),
        name: "airgap-readyfix-20261117-010000".into(),
        since: now - REVERT_BOUND - 60,
        revert: true,
        steps_done: 0,
        steps: 4,
    };
    let out = reconcile_undo(&f, &res, now, &state);
    assert!(
        matches!(&out, Removal::Failed(e) if e.contains("past the 60-minute bound")),
        "{out:?}"
    );
    assert_eq!((f.st.borrow().reverts, f.st.borrow().removes), (0, 0));
    // A person removed it in vCenter: released.
    f.st.borrow_mut().snaps.clear();
    assert_eq!(reconcile_undo(&f, &res, now, &state), Removal::Gone);
}

#[test]
fn an_unreadable_state_file_reverts_and_removes_nothing() {
    let t = TempDir::new("fix-state-bad");
    let state = t.0.join("readyfix.json");
    std::fs::write(&state, b"[]").unwrap();
    let f = Fake::default();
    f.snapshot_create(VM, "airgap-readyfix-20261117-010000")
        .unwrap();
    let res = Resource::FixSnapshot {
        vm: VM.into(),
        name: "airgap-readyfix-20261117-010000".into(),
        since: unix_now(),
        revert: true,
        steps_done: 0,
        steps: 4,
    };
    assert!(matches!(
        reconcile_undo(&f, &res, unix_now(), &state),
        Removal::Failed(_)
    ));
    assert_eq!((f.st.borrow().reverts, f.st.borrow().removes), (0, 0));
    // And no fix starts on it.
    let j = Journal::at(&t.0);
    let mut tr = Track::new(j, "ready-fix-test");
    assert!(fix(&f, &mut tr, VM, &linux_plan(), unix_now(), &state).is_err());
    assert_eq!(f.st.borrow().snaps.len(), 1);
}

#[test]
fn a_confirm_vm_is_never_fixed_live_without_its_own_confirmation() {
    let site = r#"{"confirm_fix_vms": ["secrets"]}"#;
    crate::site::tests::with_site("confirm", Some(site), || {
        for c in [None, Some(""), Some("Secrets"), Some(VM), Some("secrets ")] {
            let e = confirmed("secrets", c).unwrap_err();
            assert!(e.starts_with("refused"), "{e}");
            // The command refuses before it reads anything or reaches vCenter.
            assert!(live("secrets", c).unwrap_err().starts_with("refused"));
        }
        assert!(confirmed("secrets", Some("secrets")).is_ok());
        assert!(confirmed(VM, None).is_ok());
    });
    // Without the list, no live fix runs at all.
    for site in [None, Some(r#"{"engine": {}}"#)] {
        crate::site::tests::with_site("confirm-none", site, || {
            let e = live(VM, None).unwrap_err();
            assert!(
                e.starts_with("refused") && e.contains("confirm_fix_vms"),
                "{e}"
            );
        });
    }
}

#[test]
fn a_forged_fix_snapshot_row_is_refused() {
    let r = |vm: &str, name: &str| Resource::FixSnapshot {
        vm: vm.into(),
        name: name.into(),
        since: 0,
        revert: true,
        steps_done: 0,
        steps: 4,
    };
    assert!(allowed(&r(VM, "airgap-readyfix-20261117-010000")).is_ok());
    for (vm, name) in [
        (VM, "airgap-engine-20261117-010000"),
        (VM, "before-upgrade"),
        (VM, "airgap-readyfix-"),
        (VM, "airgap-readyfix-20261117-010000-x"),
        ("../x", "airgap-readyfix-20261117-010000"),
        ("", "airgap-readyfix-20261117-010000"),
    ] {
        assert!(allowed(&r(vm, name)).is_err(), "{vm} {name}");
    }
    // Reconcile never acts on one: released as refused, the remover not called.
    let run = setup("fix-forged");
    let mut row = Row::new("acquired", "ready-fix-test");
    row.id = Some(1);
    row.res = Some(r(VM, "before-upgrade"));
    run.j.append(&row).unwrap();
    let f = Fake::default();
    f.snapshot_create(VM, "before-upgrade").unwrap();
    let rep = reconcile(&run, &f);
    assert_eq!(rep.failed.len(), 1);
    assert_eq!((f.st.borrow().reverts, f.st.borrow().removes), (0, 0));
}

#[test]
fn the_plan_follows_the_report_and_refuses_what_it_cannot_trust() {
    let p = linux_plan();
    assert_eq!(p.os, Os::Linux);
    assert_eq!(p.steps.iter().map(|s| s.id).collect::<Vec<_>>(), ALL);
    assert_eq!(p.left, ["legacy VMware Tools installed"]);
    // net rebuilds no initramfs when the module step does it after.
    assert!(!p.steps[2].script.contains("update-initramfs"));
    let mut row = linux_row();
    row["missing"] = json!([{"kind": "net-name", "names": ["ens192"], "item": "x"}]);
    let p = plan_for(VM, &row, "20261117-010000").unwrap();
    assert!(p.steps[0].script.contains("update-initramfs"));
    // An older report, an odd OS, a value that could leave its quotes: refused.
    let mut old = linux_row();
    old["missing"][0].as_object_mut().unwrap().remove("kind");
    assert!(
        plan_for(VM, &old, "s")
            .err()
            .unwrap()
            .contains("older engine")
    );
    let mut os = linux_row();
    os["os"] = json!("bsd");
    assert!(plan_for(VM, &os, "s").is_err());
    for bad in [
        json!({"kind": "fstab", "device": "/dev/sda1';reboot;'", "item": "x"}),
        json!({"kind": "net-name", "names": ["eth0 x"], "item": "x"}),
        json!({"kind": "initramfs-module", "module": "evil", "item": "x"}),
    ] {
        let mut r = linux_row();
        r["missing"] = json!([bad]);
        assert!(plan_for(VM, &r, "s").is_err(), "{r}");
    }
    // Windows: drivers and the agent from the staged MSIs, then the boot settings.
    let w = json!({"os": "windows", "verdict": "not ready", "missing": [
        {"kind": "win-storage", "item": "no virtio storage driver starts at boot"},
        {"kind": "win-agent", "item": "QEMU guest agent not installed"},
        {"kind": "win-netkvm-start", "item": "netkvm is disabled (Start=4)"},
    ]});
    let p = plan_for("secrets", &w, "s").unwrap();
    assert_eq!(
        p.steps.iter().map(|s| s.id).collect::<Vec<_>>(),
        [
            "virtio-drivers",
            "qemu-ga",
            "storage-start",
            "critical-devices",
            "netkvm-start"
        ]
    );
    assert_eq!(p.steps[0].uploads[0].0, Path::new(MSI_DIR).join(VIRTIO_MSI));
    let drivers = &p.steps[0].script;
    assert!(drivers.contains(".ImagePath"));
    let install = drivers.find("Start-Process msiexec").unwrap();
    let verify = drivers.find("Get-AuthenticodeSignature").unwrap();
    let register = drivers
        .find("::SetupInstallServicesFromInfSection")
        .unwrap();
    assert!(install < verify && verify < register);
    assert!(
        !p.steps[1]
            .script
            .contains("SetupInstallServicesFromInfSection")
    );
    assert!(
        p.steps[3]
            .script
            .contains("pci#ven_1af4&dev_1004&subsys_00081af4&rev_00")
    );
}

/// The guest login table as the site file holds it.
fn site_logins() -> Vec<GuestLogin> {
    parse_logins(&json!({
        "monitor": {"user": "svc-monitor", "password_env": "GUEST_MONITOR_PASSWORD"},
        "builder": {"user_env": "GUEST_BUILDER_USER", "password_env": "GUEST_BUILDER_PASSWORD"},
        "sso": {"user": "svcadmin", "password_env": "GUEST_SVCADMIN_PASSWORD"},
        "certs": {"user": "svcadmin", "password_env": "GUEST_SVCADMIN_PASSWORD"},
        "secrets": {"user": "svcadmin", "password_env": "GUEST_SVCADMIN_PASSWORD"}
    }))
    .unwrap()
}

#[test]
fn guest_logins_come_from_the_site_file_and_creds_env() {
    let logins = site_logins();
    let env = |kv: &[(&str, &str)]| -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    // A VM not in the table has no login, whatever creds.env holds.
    assert!(login_keys(&logins, VM).is_empty());
    let all = env(&[
        ("GUEST_MONITOR_PASSWORD", "z"),
        ("GUEST_BUILDER_USER", "dev"),
        ("GUEST_BUILDER_PASSWORD", "a"),
        ("GUEST_SVCADMIN_PASSWORD", "s"),
        ("GUEST_INVENTORY_USER", "root"),
        ("GUEST_INVENTORY_PASSWORD", "n"),
    ]);
    assert!(login_in(&logins, &all, VM).is_none());
    let user = |vm: &str| login_in(&logins, &all, vm).map(|l| (l.user.clone(), l.password.clone()));
    assert_eq!(user("monitor"), Some(("svc-monitor".into(), "z".into())));
    assert_eq!(user("builder"), Some(("dev".into(), "a".into())));
    for vm in ["sso", "certs", "secrets"] {
        assert_eq!(user(vm), Some(("svcadmin".into(), "s".into())), "{vm}");
        assert_eq!(login_keys(&logins, vm), ["GUEST_SVCADMIN_PASSWORD"]);
    }
    assert_eq!(
        login_keys(&logins, "builder"),
        ["GUEST_BUILDER_USER", "GUEST_BUILDER_PASSWORD"]
    );
    // A missing or empty piece is no login.
    let only_pw = env(&[("GUEST_BUILDER_PASSWORD", "a")]);
    assert!(login_in(&logins, &only_pw, "builder").is_none());
    let empty = env(&[("GUEST_MONITOR_PASSWORD", "")]);
    assert!(login_in(&logins, &empty, "monitor").is_none());
}

#[test]
fn a_guest_login_entry_names_one_user_and_a_password_name() {
    for bad in [
        json!({"monitor": {"password_env": "GUEST_MONITOR_PASSWORD"}}),
        json!({"monitor": {"user": "u", "user_env": "GUEST_U", "password_env": "GUEST_P"}}),
        json!({"monitor": {"user": "u"}}),
        json!({"monitor": {"user": "u", "password_env": "guest pw"}}),
        json!({"../x": {"user": "u", "password_env": "GUEST_P"}}),
        json!(["monitor"]),
    ] {
        assert!(parse_logins(&bad).is_err(), "{bad}");
    }
    let e = crate::site::tests::with_site("no-logins", Some(r#"{"engine": {}}"#), || {
        guest_logins().unwrap_err()
    });
    assert!(e.contains("engine.guest_logins"), "{e}");
}

/// A stand-in govc: vm.info, snapshots and guest commands over files in `$FAKE_DIR`. guest.run
/// fails, printing the login it was given, when the script runs update-grub.
const FAKE_GOVC: &str = r#"#!/bin/sh
d="$FAKE_DIR"
if [ -n "${GOVC_GUEST_LOGIN:-}" ]; then l=yes; else l=no; fi
printf '%s login=%s\n' "$*" "$l" >> "$d/args"
for last in "$@"; do :; done
cmd="$1"
case "$cmd" in
vm.info)
  cur=$(tail -n 1 "$d/reverted" 2>/dev/null || true)
  [ -n "$cur" ] || cur=$(awk 'END {print $2}' "$d/snaps")
  printf '{"virtualMachines":[{"name":"x","guest":{"toolsRunningStatus":"guestToolsRunning"},"snapshot":{"rootSnapshotList":['
  sep=""
  while read -r n m; do printf '%s{"name":"%s","snapshot":{"value":"%s"},"childSnapshotList":[]}' "$sep" "$n" "$m"; sep=","; done < "$d/snaps"
  printf '],"currentSnapshot":{"value":"%s"}}}]}\n' "$cur" ;;
snapshot.create)
  n=$(wc -l < "$d/snaps"); echo "$last snapshot-$n" >> "$d/snaps"; cp "$d/guest" "$d/saved-$last" ;;
snapshot.revert)
  name=$(awk -v m="$last" '$2 == m { print $1 }' "$d/snaps"); cp "$d/saved-$name" "$d/guest"; echo "$last" >> "$d/reverted" ;;
snapshot.remove)
  grep -v " $last\$" "$d/snaps" > "$d/snaps.t" || true; mv "$d/snaps.t" "$d/snaps" ;;
guest.run)
  case " $* " in
    *" /bin/rm -f -- "*) [ ! -e "$d/fail-rm" ] || { echo "temporary cleanup failure" >&2; exit 1; }; rm -f "$d/up-$(basename "$last")"; exit 0 ;;
    *" Remove-Item "*) rm -f "$d"/up-*.ps1; exit 0 ;;
  esac
  cat > "$d/stdin"; { cat "$d/stdin"; echo "--"; } >> "$d/stdin-log"
  body="$d/stdin"
  case " $* " in
  *" /usr/bin/sudo -n "*)
    [ "$(cat "$d/sudo")" = nopasswd ] || { echo "sudo: a password is required" >&2; exit 1; } ;;
  *" /usr/bin/sudo -S -k "*)
    { [ "$(cat "$d/sudo")" != none ] && [ "$(head -n 1 "$d/stdin")" = "$(cat "$d/pw")" ] && [ "$(wc -l < "$d/stdin")" = 1 ]; } || { echo "sudo: incorrect password attempt" >&2; exit 1; }
    body="$d/up-$(basename "$last")" ;;
  esac
  if grep -q update-grub "$body"; then echo "permission denied for $GOVC_GUEST_LOGIN" >&2; exit 1; fi
  if grep -q "set -eu" "$body"; then echo step >> "$d/guest"; fi
  echo "ran as $GOVC_GUEST_LOGIN" ;;
guest.upload)
  cp "$5" "$d/up-$(basename "$6")" ;;
*) echo "fake govc: $cmd" >&2; exit 2 ;;
esac
"#;

#[test]
fn the_guest_login_reaches_only_guest_commands_and_never_an_argument_a_message_or_a_file() {
    let r = setup("fix-govc");
    let d = r.j.path.parent().unwrap().to_path_buf();
    let bin = d.join("govc");
    stub(&bin, FAKE_GOVC);
    for f in ["snaps", "guest", "args"] {
        std::fs::write(d.join(f), "").unwrap();
    }
    std::fs::write(d.join("sudo"), "nopasswd").unwrap();
    let mut env = BTreeMap::new();
    env.insert("FAKE_DIR".to_string(), d.to_string_lossy().into_owned());
    let g = Govc::fake(&bin.to_string_lossy(), env);
    let pw = "s3cret-PW";
    let vc = GovcVc::with_login(&g, Login::new("root", pw)).scripts_in(&d.join("scripts"));
    let mut t = Track::new(Journal::at(&d), "ready-fix-test");
    let e = fix(&vc, &mut t, VM, &linux_plan(), unix_now(), &r.state).unwrap_err();
    assert!(e.contains("grub failed"), "{e}");
    assert!(e.contains("<guest login>"), "{e}");
    assert!(!e.contains(pw), "{e}");
    // fstab ran, then the VM was reverted to the snapshot and the snapshot removed.
    let read = |f: &str| std::fs::read_to_string(d.join(f)).unwrap_or_default();
    assert_eq!(read("guest"), "");
    assert_eq!(read("snaps"), "");
    assert_eq!(read("reverted").lines().count(), 1);
    let args = read("args");
    assert!(!args.contains(pw), "{args}");
    for l in args.lines() {
        let guest = l.starts_with("guest.");
        assert_eq!(l.ends_with("login=yes"), guest, "{l}");
    }
    assert!(
        args.contains("guest.run -vm Wiki -d - /bin/sh -s login=yes"),
        "{args}"
    );
    assert!(
        args.contains("snapshot.create -vm Wiki -m=true -q=false airgap-readyfix-"),
        "{args}"
    );
    for f in ["journal.jsonl", "readyfix.json"] {
        let text = read(f);
        assert!(!text.is_empty(), "{f}");
        assert!(!text.contains(pw), "{f}: {text}");
    }
    // Another user runs the script through sudo -n.
    let vc = GovcVc::with_login(&g, Login::new("ops", pw));
    vc.run(VM, Os::Linux, "answer", "true\n").unwrap();
    assert!(read("args").contains("-d - /usr/bin/sudo -n /bin/sh -s login=yes"));
    assert!(!read("stdin-log").contains(pw));
    // Snapshots alone carry no guest login at all.
    let vc = GovcVc::vcenter(&g);
    assert!(vc.run(VM, Os::Linux, "answer", "true\n").is_err());
}

/// The precheck decides how a user login becomes root, with the steps' own invocation, before
/// the snapshot: passwordless sudo never puts the password on stdin; sudo with a password gets
/// only the password on stdin and the script as a file; a login that cannot become root makes
/// nothing.
#[test]
fn the_precheck_picks_the_sudo_the_steps_use_and_the_password_never_reaches_a_script() {
    let pw = "s3cret-PW";
    for mode in ["nopasswd", "passwd", "none"] {
        let r = setup(&format!("fix-sudo-{mode}"));
        let d = r.j.path.parent().unwrap().to_path_buf();
        let bin = d.join("govc");
        stub(&bin, FAKE_GOVC);
        for f in ["snaps", "guest", "args", "stdin-log"] {
            std::fs::write(d.join(f), "").unwrap();
        }
        std::fs::write(d.join("sudo"), mode).unwrap();
        std::fs::write(d.join("pw"), pw).unwrap();
        let mut env = BTreeMap::new();
        env.insert("FAKE_DIR".to_string(), d.to_string_lossy().into_owned());
        let g = Govc::fake(&bin.to_string_lossy(), env);
        let vc = GovcVc::with_login(&g, Login::new("svcadmin", pw)).scripts_in(&d.join("scripts"));
        let mut t = Track::new(Journal::at(&d), "ready-fix-test");
        let mut plan = linux_plan();
        plan.steps.retain(|s| s.id != "grub");
        let out = fix(&vc, &mut t, VM, &plan, unix_now(), &r.state);
        let read = |f: &str| std::fs::read_to_string(d.join(f)).unwrap_or_default();
        let (args, stdin) = (read("args"), read("stdin-log"));
        assert!(!args.contains(pw), "{mode}: {args}");
        match mode {
            "nopasswd" => {
                assert!(out.is_ok(), "{out:?}");
                assert!(
                    !stdin.contains(pw),
                    "the password went to a passwordless sudo's stdin"
                );
                assert!(!args.contains("sudo -S"), "{args}");
                assert_eq!(read("guest").lines().count(), 3);
            }
            "passwd" => {
                assert!(out.is_ok(), "{out:?}");
                assert_eq!(read("guest").lines().count(), 3);
                // Every -S call carried the password and nothing else; every script went as a file.
                let sudo_s: Vec<&str> = stdin.split("--\n").filter(|b| b.starts_with(pw)).collect();
                assert!(sudo_s.len() >= 4, "{stdin}");
                assert!(sudo_s.iter().all(|b| *b == format!("{pw}\n")), "{stdin}");
                assert!(
                    !stdin.contains("set -eu"),
                    "a script went on stdin: {stdin}"
                );
                assert!(
                    args.contains("/usr/bin/sudo -S -k /bin/sh /tmp/airgap-readyfix-fstab.sh"),
                    "{args}"
                );
                // The local copies are gone.
                assert_eq!(std::fs::read_dir(d.join("scripts")).unwrap().count(), 0);
            }
            _ => {
                let e = out.unwrap_err();
                assert!(e.contains("cannot run commands as root"), "{e}");
                assert!(
                    !d.join("up-airgap-readyfix-login.sh").exists(),
                    "uploaded script remains after sudo failure"
                );
                assert!(!e.contains(pw), "{e}");
                assert!(!args.contains("snapshot.create"), "{args}");
                assert!(
                    read("journal.jsonl")
                        .lines()
                        .all(|l| !l.contains("acquired"))
                );
            }
        }
    }
}

#[test]
fn a_failed_uploaded_script_removal_does_not_revert_a_successful_step() {
    let r = setup("fix-script-cleanup");
    let d = r.j.path.parent().unwrap();
    let bin = d.join("govc");
    stub(&bin, FAKE_GOVC);
    for file in ["snaps", "guest", "args", "stdin-log"] {
        std::fs::write(d.join(file), "").unwrap();
    }
    std::fs::write(d.join("sudo"), "passwd").unwrap();
    std::fs::write(d.join("pw"), "test-password").unwrap();
    std::fs::write(d.join("fail-rm"), "1").unwrap();
    let mut env = BTreeMap::new();
    env.insert("FAKE_DIR".into(), d.to_string_lossy().into_owned());
    let g = Govc::fake(&bin.to_string_lossy(), env);
    let vc = GovcVc::with_login(&g, Login::new("svcadmin", "test-password"))
        .scripts_in(&d.join("scripts"));
    let mut plan = linux_plan();
    plan.steps.retain(|s| s.id == "fstab");
    let mut t = Track::new(Journal::at(d), "ready-fix-test");
    assert!(fix(&vc, &mut t, VM, &plan, unix_now(), &r.state).is_ok());
    assert_eq!(
        std::fs::read_to_string(d.join("guest")).unwrap().trim(),
        "step"
    );
    assert_eq!(live_of(&r)["status"], "fixed");
}

#[test]
fn windows_uploaded_powershell_is_deleted_after_execution() {
    let r = setup("fix-windows-cleanup");
    let d = r.j.path.parent().unwrap().to_path_buf();
    let bin = d.join("govc");
    stub(&bin, FAKE_GOVC);
    for f in ["snaps", "guest", "args", "stdin-log", "sudo"] {
        std::fs::write(d.join(f), "").unwrap();
    }
    let mut env = BTreeMap::new();
    env.insert("FAKE_DIR".into(), d.to_string_lossy().into_owned());
    let g = Govc::fake(&bin.to_string_lossy(), env);
    let vc = GovcVc::with_login(&g, Login::new("Administrator", "throwaway-password"))
        .scripts_in(&d.join("scripts"));
    vc.run(VM, Os::Windows, "answer", "exit 0\n").unwrap();
    assert!(!d.join("up-airgap-readyfix-answer.ps1").exists());
    assert!(
        std::fs::read_to_string(d.join("args"))
            .unwrap()
            .contains("Remove-Item")
    );
}

fn sh(script: &str, path: Option<&str>) -> std::process::Output {
    use std::io::Write;
    let mut c = std::process::Command::new("sh");
    c.arg("-s")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(p) = path {
        c.env("PATH", p);
    }
    let mut ch = c.spawn().unwrap();
    ch.stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    ch.wait_with_output().unwrap()
}

/// Every Linux step, and the no-op, is a script `sh` parses.
#[test]
fn every_linux_step_parses_as_sh() {
    let mut row = linux_row();
    row["missing"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "initramfs-module", "module": "virtio_blk", "item": "x"}));
    let mut scripts: Vec<String> = linux_plan().steps.into_iter().map(|s| s.script).collect();
    scripts.extend(
        plan_for(VM, &row, "s")
            .unwrap()
            .steps
            .into_iter()
            .map(|s| s.script),
    );
    let mut net = linux_row();
    net["missing"] = json!([{"kind": "net-name", "names": ["ens192", "ens224"], "item": "x"}]);
    scripts.extend(
        plan_for(VM, &net, "s")
            .unwrap()
            .steps
            .into_iter()
            .map(|s| s.script),
    );
    scripts.push(noop(Os::Linux).into());
    for s in &scripts {
        let o = sh(&format!("set -n\n{s}"), None);
        assert!(
            o.status.success(),
            "{}\n{s}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

fn stubs(dir: &std::path::Path, bins: &[(&str, &str)]) -> String {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (name, body) in bins {
        let p = bin.join(name);
        stub(&p, body);
    }
    format!("{}:/usr/bin:/bin", bin.display())
}

/// The fstab step run for real against a copy, with a stand-in blkid and a findmnt that judges
/// the file it is given: the named device's entry is rewritten to its UUID and nothing else
/// changes, and both the original and the rewritten file were verified. A device with no UUID,
/// a UUID two devices carry, a rewrite findmnt rejects and an original findmnt already rejects
/// each change nothing at all.
#[test]
fn the_fstab_step_rewrites_only_the_named_device() {
    let t = TempDir::new("fix-fstab");
    let d = t.0.to_string_lossy().into_owned();
    let path = stubs(
        &t.0,
        &[
            // `blkid -s UUID -o value <dev>` (the device is $5), and
            // `blkid -c /dev/null -t UUID=<u> -o device` (the token is $4).
            (
                "blkid",
                "#!/bin/sh\nif [ \"$1\" = -c ]; then case \"$4\" in UUID=dup-uuid) echo /dev/sda3; echo /dev/sdb3 ;; UUID=?*) echo /dev/one ;; esac; exit 0; fi\n\
                 case \"$5\" in /dev/sda2) echo 1111-2222 ;; /dev/sda3) echo dup-uuid ;; /dev/sda4) echo bad-uuid ;; *) exit 2 ;; esac\n",
            ),
            (
                "findmnt",
                "#!/bin/sh\ncase \"$1\" in --help) echo '  -x, --verify    verify mount table content'; exit 0 ;; esac\n\
                 echo \"$3\" >> \"$(dirname \"$0\")/../findmnt.log\"\n\
                 if grep -q broken \"$3\" || grep -q UUID=bad-uuid \"$3\"; then echo \"$3: parse error\" >&2; exit 1; fi\n",
            ),
        ],
    );
    let fstab = "# /dev/sda2 /old ext4\nUUID=abcd / ext4 defaults 0 1\n/dev/sda2\t/boot ext4 defaults 0 2\n/dev/sda22 /srv ext4 defaults 0 2\n/dev/sda3 /a ext4 defaults 0 2\n/dev/sda4 /b ext4 defaults 0 2\n";
    let file = t.0.join("fstab");
    let log = t.0.join("findmnt.log");
    let run = |dev: &str, stamp: &str| {
        let _ = std::fs::remove_file(&log);
        let step = linux_fstab(&[dev.into()], stamp);
        sh(
            &step.script.replace("/etc/fstab", &format!("{d}/fstab")),
            Some(&path),
        )
    };
    std::fs::write(&file, fstab).unwrap();
    let o = run("/dev/sda2", "20261117-010000");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        fstab.replace("/dev/sda2\t/boot", "UUID=1111-2222\t/boot")
    );
    assert_eq!(
        std::fs::read_to_string(t.0.join("fstab.airgap-20261117-010000")).unwrap(),
        fstab
    );
    assert!(!t.0.join("fstab.airgap-new").exists());
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        format!("{d}/fstab\n{d}/fstab.airgap-new\n"),
        "the original and the rewrite are each verified, in that order"
    );
    for (dev, original, why) in [
        ("/dev/sda22", fstab.to_string(), "no UUID for /dev/sda22"),
        (
            "/dev/sda3",
            fstab.to_string(),
            "UUID=dup-uuid of /dev/sda3 is on 2 devices",
        ),
        (
            "/dev/sda4",
            fstab.to_string(),
            "findmnt --verify rejects the rewritten fstab",
        ),
        (
            "/dev/sda2",
            format!("{fstab}broken line\n"),
            "already rejects",
        ),
    ] {
        std::fs::write(&file, &original).unwrap();
        let o = run(dev, "20261117-020000");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success() && err.contains(why), "{dev}: {err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original, "{dev}");
        assert!(!t.0.join("fstab.airgap-new").exists(), "{dev}");
        assert!(!t.0.join("fstab.airgap-20261117-020000").exists(), "{dev}");
    }
}

/// The net step run against a stand-in /sys/class/net: only physical interfaces get a .link,
/// a bond member by its permanent MAC, and readiness of the result reads every config that names
/// them as pinned. Two physical interfaces on one MAC, or a named interface that is not there,
/// are refused before any file is written.
#[test]
fn the_net_step_pins_physical_interfaces_only_and_readiness_agrees() {
    let t = TempDir::new("fix-net");
    let root = t.0.join("root");
    let sys = root.join("sys/class/net");
    let iface = |n: &str, files: &[(&str, &str)]| {
        let d = sys.join(n);
        std::fs::create_dir_all(&d).unwrap();
        for (f, body) in files {
            let p = d.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            if f.ends_with('/') {
                std::fs::create_dir_all(&p).unwrap();
            } else {
                std::fs::write(p, format!("{body}\n")).unwrap();
            }
        }
    };
    let (a, b, bond) = (
        "02:00:5e:00:53:11",
        "02:00:5e:00:53:12",
        "02:00:5e:00:53:11",
    );
    iface("ens192", &[("device/", ""), ("address", a)]);
    // A bond member carries the bond's MAC; its own is under bonding_slave.
    iface(
        "ens224",
        &[
            ("device/", ""),
            ("address", bond),
            ("bonding_slave/perm_hwaddr", b),
        ],
    );
    iface("bond0", &[("address", bond)]);
    iface("ens192.100", &[("address", a)]);
    iface("wg0", &[]);
    iface("lo", &[("address", "00:00:00:00:00:00")]);
    let links = root.join("etc/systemd/network");
    let run = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let step = linux_net(&names, false);
        sh(
            &step
                .script
                .replace("/sys/class/net", &sys.to_string_lossy())
                .replace("/etc/systemd/network", &links.to_string_lossy()),
            None,
        )
    };
    let o = run(&["ens192", "ens224", "ens192.100", "bond0", "wg0"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let mut written: Vec<String> = std::fs::read_dir(&links)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    written.sort();
    assert_eq!(written, ["10-airgap-ens192.link", "10-airgap-ens224.link"]);
    assert_eq!(
        std::fs::read_to_string(links.join("10-airgap-ens224.link")).unwrap(),
        format!(
            "[Match]\nMACAddress={b}\nOriginalName=eth[0-9] eth[0-9][0-9]\n\n[Link]\nName=ens224\n"
        )
    );
    let o = run(&["ens224"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    // The .link files are the whole record: no side file of pins is written.
    assert!(!root.join("etc/airgap-readyfix-net-pins").exists());
    assert!(links.join("10-airgap-ens192.link").exists());
    // Readiness of the fixed guest, with config naming the physical and the virtual interfaces.
    let netplan = root.join("etc/netplan");
    std::fs::create_dir_all(&netplan).unwrap();
    std::fs::write(
        netplan.join("50.yaml"),
        "network:\n  version: 2\n  ethernets:\n    ens192: {}\n    ens224: {}\n  bonds:\n    bond0:\n      interfaces: [ens224]\n  vlans:\n    ens192.100:\n      id: 100\n      link: ens192\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("etc/network")).unwrap();
    std::fs::write(
        root.join("etc/network/interfaces"),
        "iface ens192 inet manual\niface bond0 inet dhcp\n    bond-slaves ens224\niface ens192.100 inet dhcp\niface wg0 inet manual\n",
    )
    .unwrap();
    let v = crate::readiness::inspect_linux_with_nics(&root, "bios", &[a.into(), b.into()]);
    assert_eq!(v["network_by_name"], json!([]), "{v}");
    assert!(
        !v["missing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "net-name"),
        "{v}"
    );

    // ens256 shares ens192's MAC: refused, and ens224, named first, is not written either.
    std::fs::remove_dir_all(&links).unwrap();
    iface("ens256", &[("device/", ""), ("address", a)]);
    let o = run(&["ens224", "ens192"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        !o.status.success() && err.contains("ens192 and ens256 share MAC"),
        "{err}"
    );
    assert!(!links.exists());
    std::fs::remove_dir_all(sys.join("ens256")).unwrap();
    let o = run(&["ens224", "ens999"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        !o.status.success() && err.contains("ens999 is not an interface"),
        "{err}"
    );
    assert!(!links.exists());
}

/// The grub step declines the layouts readiness hands to a person (BLS entries, a full grub.cfg
/// on the ESP of a UEFI guest) before it changes anything, and runs where an ESP stub hands over
/// to /boot. A boot layout readiness calls not live-fixable plans no grub step at all.
#[test]
fn the_grub_step_declines_layouts_it_does_not_rewrite() {
    let t = TempDir::new("fix-grub");
    let d = t.0.to_string_lossy().into_owned();
    let cfg_out = format!("{d}/boot/grub/grub.cfg");
    let path = stubs(
        &t.0,
        &[(
            "update-grub",
            &format!(
                "#!/bin/sh\nprintf 'menuentry x {{\\n\\tlinux /vmlinuz root=UUID=abcd ro\\n}}\\n' > '{cfg_out}'\n"
            ),
        )],
    );
    let put = |f: &str, body: &str| {
        let p = t.0.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    };
    let run = || {
        let script = linux_grub("20261117-010000")
            .script
            .replace("/sys/firmware/efi", &format!("{d}/efi-fw"))
            .replace("/etc/default/grub", &format!("{d}/default-grub"))
            .replace("/boot", &format!("{d}/boot"));
        sh(&script, Some(&path))
    };
    let reset = || {
        for x in ["boot", "efi-fw"] {
            let _ = std::fs::remove_dir_all(t.0.join(x));
        }
        let _ = std::fs::remove_file(t.0.join("default-grub.airgap-20261117-010000"));
        put("default-grub", "GRUB_DISABLE_LINUX_UUID=true\n");
    };
    let untouched = |what: &str| {
        assert_eq!(
            std::fs::read_to_string(t.0.join("default-grub")).unwrap(),
            "GRUB_DISABLE_LINUX_UUID=true\n",
            "{what}"
        );
        assert!(
            !t.0.join("default-grub.airgap-20261117-010000").exists(),
            "{what}"
        );
    };
    reset();
    put("boot/grub2/grub.cfg", "insmod blscfg\nblscfg\n");
    let o = run();
    assert!(
        !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("loads BLS entries")
    );
    untouched("blscfg");
    reset();
    put("boot/grub2/grub.cfg", "set timeout=5\n");
    put("boot/loader/entries/a.conf", "linux /vmlinuz\n");
    let o = run();
    assert!(
        !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("/loader/entries holds")
    );
    untouched("loader entries");
    reset();
    std::fs::create_dir_all(t.0.join("efi-fw")).unwrap();
    put(
        "boot/efi/EFI/redhat/grub.cfg",
        "menuentry x {\n\tlinuxefi /vmlinuz root=/dev/sda3\n}\n",
    );
    let o = run();
    assert!(
        !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("real grub.cfg (UEFI)")
    );
    untouched("UEFI grub.cfg");
    reset();
    std::fs::create_dir_all(t.0.join("efi-fw")).unwrap();
    put(
        "boot/efi/EFI/redhat/grub.cfg",
        "# configfile $prefix/grub.cfg\nmenuentry x {\n linuxefi /vmlinuz root=/dev/sda3\n}\n",
    );
    let o = run();
    assert!(
        !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("real grub.cfg (UEFI)")
    );
    untouched("commented configfile");
    reset();
    std::fs::create_dir_all(t.0.join("efi-fw")).unwrap();
    put(
        "boot/efi/EFI/ubuntu/grub.cfg",
        "configfile $prefix/grub.cfg\n",
    );
    put(
        "boot/grub/grub.cfg",
        "menuentry x {\n\tlinux /vmlinuz root=/dev/sda2 ro\n}\n",
    );
    let o = run();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        std::fs::read_to_string(t.0.join("default-grub")).unwrap(),
        "GRUB_DISABLE_LINUX_UUID=false\n"
    );

    let mut row = linux_row();
    row["missing"] = json!([{"kind": "grub-root-layout", "layout": "bls", "item": "the boot entry's root=/dev/sda2 (bls)"}]);
    let plan = plan_for(VM, &row, "s").unwrap();
    assert!(plan.steps.is_empty());
    assert_eq!(plan.left, ["the boot entry's root=/dev/sda2 (bls)"]);
}

/// A virtio module the kernel has built in needs no .ko in the initramfs: the step names it and
/// adds nothing for it.
#[test]
fn the_initramfs_step_counts_a_built_in_module_as_present() {
    let t = TempDir::new("fix-mods");
    let builtin = t.0.join("modules.builtin");
    std::fs::write(
        &builtin,
        "kernel/drivers/block/virtio_blk.ko\nkernel/drivers/scsi/virtio_scsi.ko\n",
    )
    .unwrap();
    let step = linux_modules(
        &["virtio_blk".into(), "virtio_scsi".into()],
        "6.1.0-9-amd64",
    );
    let o = sh(
        &step.script.replace(
            "/lib/modules/$ver/modules.builtin",
            &builtin.to_string_lossy(),
        ),
        None,
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(
        out.contains("virtio_blk is built into 6.1.0-9-amd64")
            && out.contains("virtio_scsi is built into")
            && out.contains("nothing to add"),
        "{out}"
    );
}

/// Writes every generated Windows script to `$AIRGAP_PS_DUMP` for a PowerShell parse check on a
/// Windows host (`cargo test -- --ignored dump_windows_scripts`).
#[test]
#[ignore]
fn dump_windows_scripts() {
    let dir = PathBuf::from(std::env::var("AIRGAP_PS_DUMP").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let w = json!({"os": "windows", "missing": [
        {"kind": "win-storage", "item": "x"}, {"kind": "win-agent", "item": "x"},
        {"kind": "win-netkvm-start", "item": "x"}]});
    for s in plan_for("secrets", &w, "s").unwrap().steps {
        std::fs::write(dir.join(format!("{}.ps1", s.id)), s.script).unwrap();
    }
    std::fs::write(dir.join("answer.ps1"), noop(Os::Windows)).unwrap();
}

#[test]
fn a_failed_step_reverts_however_long_the_fix_took() {
    // The lock wait and the steps took past the bound: the fix's own failure still reverts,
    // while reconcile, for the same snapshot, would leave it to a person.
    let r = setup("fix-slow");
    let f = Fake::default();
    f.st.borrow_mut().fail_step = Some("initramfs");
    let mut t = Track::new(Journal::at(r.j.path.parent().unwrap()), "ready-fix-test");
    let since = unix_now() - 2 * REVERT_BOUND;
    let e = fix(&f, &mut t, VM, &linux_plan(), since, &r.state).unwrap_err();
    assert!(e.contains("back as it was"), "{e}");
    let s = f.st.borrow();
    assert!(s.guest.is_empty() && s.snaps.is_empty());
    assert_eq!(s.reverts, 1);
}

#[test]
fn a_fix_snapshot_already_on_the_vm_stops_a_second_fix() {
    let r = setup("fix-stacked");
    let f = Fake::default();
    f.snapshot_create(VM, "airgap-readyfix-20261116-010000")
        .unwrap();
    let e = run_fix(&r, &f).unwrap_err();
    assert!(
        e.contains("already has the fix snapshot airgap-readyfix-20261116-010000"),
        "{e}"
    );
    let s = f.st.borrow();
    assert_eq!((s.snaps.len(), s.guest.len()), (1, 0));
    assert_eq!(open_rows(&r), 0);
    assert!(read_state(&r.state).unwrap().is_none(), "no status written");
}

#[test]
fn a_snapshot_of_unknown_outcome_stays_journaled_and_is_never_reverted_to() {
    let r = setup("fix-unknown");
    let f = Fake::default();
    f.st.borrow_mut().create_unknown = true;
    let e = run_fix(&r, &f).unwrap_err();
    assert!(e.contains("outcome is unknown"), "{e}");
    assert!(f.st.borrow().guest.is_empty(), "no step ran");
    assert_eq!(open_rows(&r), 1);
    // Not listed yet: kept open while snapshot.create may still finish, never read as gone.
    let rep = reconcile(&r, &f);
    assert_eq!(
        (rep.removed.len(), rep.failed.len()),
        (0, 1),
        "{:?}",
        rep.removed
    );
    assert_eq!(open_rows(&r), 1);
    // A second fix does not stack on it.
    f.st.borrow_mut().create_unknown = false;
    let e = run_fix(&r, &f).unwrap_err();
    assert!(e.contains("open fix row"), "{e}");
    assert!(f.st.borrow().snaps.is_empty());
    // vCenter made it after all, and the guest worked since: removed, not reverted to.
    f.st.borrow_mut().create_unknown = false;
    f.snapshot_create(VM, live_of(&r)["snapshot"].as_str().unwrap())
        .unwrap();
    f.st.borrow_mut().guest.push("work since".into());
    let rep = reconcile(&r, &f);
    assert_eq!(rep.removed.len(), 1, "{:?}", rep.failed);
    let s = f.st.borrow();
    assert_eq!((s.reverts, s.snaps.len()), (0, 0));
    assert_eq!(s.guest, ["work since"]);
}

#[test]
fn running_is_written_only_once_the_journal_holds_the_snapshot() {
    let t = TempDir::new("fix-nojournal");
    let state = t.0.join("readyfix.json");
    // A journal that cannot be written: a directory where the file goes.
    std::fs::create_dir_all(t.0.join("j").join("journal.jsonl")).unwrap();
    let mut tr = Track::new(Journal::at(&t.0.join("j")), "ready-fix-test");
    let f = Fake::default();
    assert!(fix(&f, &mut tr, VM, &linux_plan(), unix_now(), &state).is_err());
    assert!(read_state(&state).unwrap().is_none());
    assert!(f.st.borrow().snaps.is_empty());
}

#[test]
fn a_conversion_mark_is_set_and_cleared() {
    let t = TempDir::new("fix-mark");
    let p = t.0.join("readyfix.json");
    assert!(mark_at(&p, VM, "convert").unwrap());
    assert_eq!(
        read_state(&p).unwrap().unwrap()["vms"][VM]["mark"],
        "convert"
    );
    assert!(mark_at(&p, VM, "none").unwrap());
    assert!(read_state(&p).unwrap().unwrap()["vms"][VM]["mark"].is_null());
    assert!(mark_at(&p, VM, "maybe").is_err());
    assert!(mark_at(&p, "../x", "convert").is_err());
    // A file of another shape is unreadable, and the mark does not replace it.
    std::fs::write(&p, "[]").unwrap();
    assert!(mark_at(&p, VM, "convert").is_err());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "[]");
}
