use super::*;
use crate::testdir::TempDir;

#[test]
fn transfer_verifies_and_resumes_before_publish() {
    let source = TempDir::new("primary-from");
    let target = TempDir::new("primary-to");
    fs::create_dir(target.join("tmp")).unwrap();
    fs::write(source.join("config.json"), b"cfg").unwrap();
    fs::write(source.join("other"), b"point").unwrap();
    let wanted = BTreeMap::from([
        (PathBuf::from("config.json"), 3),
        (PathBuf::from("other"), 5),
    ]);
    let present = BTreeMap::from([(PathBuf::from("config.json"), 3)]);
    fs::write(target.join("config.json"), b"cfg").unwrap();
    assert_eq!(
        transfer(&source.0, &target.0, &wanted, &present, |_| Ok(u64::MAX)),
        Ok(5)
    );
    assert_eq!(fs::read(target.join("other")).unwrap(), b"point");
    assert_eq!(
        transfer(&source.0, &target.0, &wanted, &wanted, |_| Ok(u64::MAX)),
        Ok(0)
    );
    fs::write(target.join("other"), b"wrong").unwrap();
    assert!(
        transfer(&source.0, &target.0, &wanted, &wanted, |_| panic!(
            "conflict reached write preflight"
        ))
        .is_err()
    );
    assert_eq!(fs::read(target.join("other")).unwrap(), b"wrong");
    assert_eq!(fs::read(source.join("other")).unwrap(), b"point");
}

#[test]
fn a_short_copy_never_publishes_its_final_filename() {
    let source = TempDir::new("primary-short-from");
    let target = TempDir::new("primary-short-to");
    fs::create_dir(target.join("tmp")).unwrap();
    fs::write(source.join("config.json"), b"x").unwrap();
    let wanted = BTreeMap::from([(PathBuf::from("config.json"), 3)]);
    assert!(
        transfer(&source.0, &target.0, &wanted, &BTreeMap::new(), |_| Ok(
            u64::MAX
        ))
        .is_err()
    );
    assert!(!target.join("config.json").exists());
    assert_eq!(fs::read_dir(target.join("tmp")).unwrap().count(), 0);
}

#[test]
fn selection_publication_uses_private_atomic_replacement() {
    let dir = TempDir::new("primary-pointer");
    let path = dir.join("primary.json");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("prior"), b"retained").unwrap();
    assert!(publish(&path, b"candidate", None).is_err());
    assert_eq!(fs::read(path.join("prior")).unwrap(), b"retained");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    let record = dir.join("selection");
    fs::write(&record, b"old").unwrap();
    publish(&record, b"new", None).unwrap();
    assert_eq!(fs::read(&record).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&record).unwrap().permissions().mode() & 0o777,
        0o640
    );
}
