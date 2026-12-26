use super::*;
use crate::testdir::TempDir;

fn folder(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    fs::create_dir(&path).unwrap();
    fs::write(path.join("workload.bundle"), b"not encrypted").unwrap();
    path
}

fn native(root: &Path, digit: char) -> PathBuf {
    folder(root, &native_folder(&digit.to_string().repeat(64)))
}

fn lock(root: &Path) -> crate::operation_lock::OperationLock {
    let lock = File::create(root.join(LOCK)).unwrap();
    let lock = crate::operation_lock::OperationLock::of(lock);
    lock.try_lock().unwrap();
    lock
}

fn left(root: &Path) -> Vec<std::ffi::OsString> {
    fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect()
}

#[test]
fn the_folder_of_a_running_backup_stays_and_goes_once_its_owner_is_gone() {
    let temp = TempDir::new("native-owner");
    let run = lock(&temp.0);
    let live = native(&temp.0, 'a');
    sweep_at(&temp.0).unwrap();
    assert!(live.join("workload.bundle").exists());

    // The kernel closes the file of a process that ended, whatever ended it.
    drop(run);
    sweep_at(&temp.0).unwrap();
    assert!(!live.exists());
    assert_eq!(left(&temp.0), [LOCK]);
}

#[test]
fn the_next_backup_removes_what_was_left_before_it_makes_its_own_folder() {
    let temp = TempDir::new("native-next");
    native(&temp.0, 'a');
    native(&temp.0, 'b');
    let run = lock(&temp.0);
    clear_abandoned(&temp.0, &run).unwrap();
    assert_eq!(left(&temp.0), [LOCK]);
}

#[test]
fn a_removal_that_was_cut_off_is_finished_even_while_a_backup_runs() {
    let temp = TempDir::new("native-aside");
    let aside = folder(
        &temp.0,
        &format!("{ABANDONED}{}", native_folder(&"c".repeat(64))),
    );
    let _run = lock(&temp.0);
    let live = native(&temp.0, 'a');
    sweep_at(&temp.0).unwrap();
    assert!(!aside.exists());
    assert!(live.exists());
}

#[test]
fn only_folders_that_a_native_backup_made_are_removed() {
    let temp = TempDir::new("native-names");
    let hex = "a".repeat(24);
    let others = [
        "20261225T122417-35d132".to_string(),
        "engine-20261225".into(),
        format!("native-{}", &hex[1..]),
        format!("native-{hex}a"),
        format!("native-{}", hex.to_uppercase()),
        format!("native-{}g", &hex[1..]),
        format!("my-native-{hex}"),
        ".abandoned-notes".into(),
    ]
    .map(|name| folder(&temp.0, &name));
    let elsewhere = TempDir::new("native-elsewhere");
    let link = temp.0.join(format!("native-{}", "d".repeat(24)));
    std::os::unix::fs::symlink(&elsewhere.0, &link).unwrap();
    let file = temp.0.join(format!("native-{}", "e".repeat(24)));
    fs::write(&file, b"").unwrap();
    sweep_at(&temp.0).unwrap();
    assert!(others.iter().all(|path| path.exists()));
    assert!(link.is_symlink() && file.exists() && elsewhere.0.exists());
}

#[test]
fn only_folders_root_controls_lead_to_a_working_copy() {
    assert!(protected_above(Path::new("/usr/airgap-working")).is_ok());
    // Everybody may write in /tmp, as on a data disk a person opened up for themselves.
    assert!(protected_above(Path::new("/tmp/airgap-working")).is_err());
    let dir = TempDir::new("protected");
    assert!(protected_above(&dir.join("airgap-working")).is_err());
    assert!(protected_above(Path::new("/not-there/airgap-working")).is_err());
}

#[test]
fn an_unfinished_restore_goes_and_a_complete_one_stays() {
    let temp = TempDir::new("engine-stage");
    let stage = |action: &str| temp.0.join(engine_folder(action));
    let [cut, empty, done, live] =
        ["1", "2", "3", "4"].map(|n| stage(&format!("20261225T122417-35d13{n}")));
    for path in [&cut, &empty, &done] {
        fs::create_dir(path).unwrap();
    }
    fs::write(cut.join(".working-file"), b"not encrypted").unwrap();
    fs::create_dir(empty.join("files")).unwrap();
    // Its publication failed, and the message of the action names this file.
    folder(&done, "files");
    // An earlier removal of this one was cut off as well.
    let aside = temp.0.join(format!(
        "{ABANDONED}{}",
        engine_folder("20261225T122417-35d135")
    ));
    fs::create_dir(&aside).unwrap();
    let run = lock(&temp.0);
    sweep_at(&temp.0).unwrap();
    assert!(cut.exists() && empty.exists());
    drop(run);
    sweep_at(&temp.0).unwrap();
    assert!(!cut.exists() && !empty.exists() && !aside.exists());
    assert!(done.join("files/workload.bundle").exists());

    fs::create_dir(&live).unwrap();
    let run = lock(&temp.0);
    clear_abandoned(&temp.0, &run).unwrap();
    assert!(!live.exists() && done.exists());
}

#[test]
fn the_next_request_clears_a_spool_unless_another_one_works_there() {
    let temp = TempDir::new("spool");
    let first = enter_spool(&temp.0).unwrap();
    let live = native(&temp.0, 'a');
    let second = enter_spool(&temp.0).unwrap();
    assert!(live.exists());
    drop(first);
    // The second one still runs, and may own the folder for all anyone knows.
    let third = enter_spool(&temp.0).unwrap();
    assert!(live.exists());
    drop((second, third));
    let _next = enter_spool(&temp.0).unwrap();
    assert_eq!(left(&temp.0), [LOCK]);
}
