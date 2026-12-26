use super::*;
use crate::{
    store::{
        pack::pack_path,
        tests::{backup, reopen, small_repo},
    },
    testdir::TempDir,
};
use std::fs;

const ALL: Duration = Duration::from_secs(3600);

/// Changes one byte of a stored block, which its pack's index does not show.
fn spoil(repo: &Repo, root: &TempDir, id: &Id) {
    let (pack, offset) = repo.where_is(id);
    let path = pack_path(root, &pack);
    let mut bytes = fs::read(&path).unwrap();
    bytes[offset as usize + 30] ^= 1;
    fs::write(&path, bytes).unwrap();
}

#[test]
fn a_damaged_backup_is_named_and_the_others_stay_usable() {
    let t = TempDir::new("takeover-mixed");
    let mut repo = small_repo(&t);
    let data = crate::hash::pseudo_random(5, 200_000);
    let more = crate::hash::pseudo_random(6, 200_000);
    let good = backup(&mut repo, "web", "20261201-100000", &[("d", &data)]);
    let bad = backup(&mut repo, "db", "20261202-100000", &[("d", &more)]);
    let spoiled = bad.files[0].chunks[1].0;
    spoil(&repo, &t, &spoiled);
    let mut repo = reopen(&t);
    // Nothing shows it without reading the blocks.
    assert!(undamaged(&repo));

    let health = examine(&mut repo, ALL).unwrap();
    assert_eq!(health.good, [good.name()]);
    assert_eq!(health.damaged, [bad.name()]);
    refuse_useless("Office", &health).unwrap();

    // The damaged block is gone, and its neighbours in the same pack are not.
    let mut repo = reopen(&t);
    assert!(!repo.index.contains_key(&spoiled));
    for (id, _) in bad.files[0].chunks.iter().filter(|(id, _)| *id != spoiled) {
        repo.read_chunk(id).unwrap();
    }
    // So a new backup of the same data does not rely on it.
    let again = backup(&mut repo, "db", "20261203-100000", &[("d", &more)]);
    let mut out = Vec::new();
    repo.restore_file(&again.files[0], &mut out).unwrap();
    assert_eq!(out, more);
}

#[test]
fn a_copy_without_a_usable_backup_is_refused_and_left_as_it_is() {
    let t = TempDir::new("takeover-none");
    let mut repo = small_repo(&t);
    let data = crate::hash::pseudo_random(7, 100_000);
    let one = backup(&mut repo, "web", "20261201-100000", &[("d", &data)]);
    let two = backup(&mut repo, "db", "20261202-100000", &[("d", b"small")]);
    spoil(&repo, &t, &one.files[0].chunks[0].0);
    fs::write(t.join(format!("snapshots/{}.snap", two.name())), "nothing").unwrap();
    let mut repo = reopen(&t);
    let health = examine(&mut repo, ALL).unwrap();
    assert!(health.good.is_empty());
    let error = refuse_useless("Office", &health).unwrap_err();
    assert!(error.contains("None of the backups on Office"), "{error}");
    assert!(
        error.contains(&one.name()) && error.contains(&two.name()),
        "{error}"
    );
    assert!(!t.join("quarantine").exists());

    let t = TempDir::new("takeover-empty");
    let mut empty = small_repo(&t);
    let health = examine(&mut empty, ALL).unwrap();
    let error = refuse_useless("Office", &health).unwrap_err();
    assert!(error.contains("no finished backup yet"), "{error}");
}

#[test]
fn what_was_not_read_in_time_is_not_called_good() {
    let t = TempDir::new("takeover-slow");
    let mut repo = small_repo(&t);
    let point = backup(&mut repo, "web", "20261201-100000", &[("d", b"blocks")]);
    let health = examine(&mut repo, Duration::ZERO).unwrap();
    assert_eq!(health.unchecked, [point.name()]);
    assert!(health.good.is_empty());
    let error = refuse_useless("Office", &health).unwrap_err();
    assert!(error.contains("so slow"), "{error}");
}

#[test]
fn an_unreadable_pack_goes_and_the_rest_is_kept() {
    let t = TempDir::new("takeover-pack");
    let mut repo = small_repo(&t);
    let good = backup(&mut repo, "web", "20261201-100000", &[("d", b"kept")]);
    let bad = backup(&mut repo, "db", "20261202-100000", &[("d", b"lost")]);
    let (pack, _) = repo.where_is(&bad.files[0].chunks[0].0);
    fs::write(pack_path(&t, &pack), "no pack").unwrap();
    let mut repo = reopen(&t);
    let health = examine(&mut repo, ALL).unwrap();
    assert_eq!(
        (health.good, health.damaged),
        (vec![good.name()], vec![bad.name()])
    );
}

#[test]
fn a_pack_the_disk_cannot_read_counts_as_damaged() {
    let t = TempDir::new("takeover-unread");
    let mut repo = small_repo(&t);
    let good = backup(&mut repo, "web", "20261201-100000", &[("d", b"kept")]);
    let bad = backup(&mut repo, "db", "20261202-100000", &[("d", b"lost")]);
    let mut repo = reopen(&t);
    let (pack, _) = repo.where_is(&bad.files[0].chunks[0].0);
    let path = pack_path(&t, &pack);
    // It ends too early, which reads like a disk that gives up in the middle.
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(10)
        .unwrap();
    let health = examine(&mut repo, ALL).unwrap();
    assert_eq!(
        (health.good, health.damaged),
        (vec![good.name()], vec![bad.name()])
    );
    assert!(!path.exists());
}

#[test]
fn a_place_that_changed_while_it_was_read_does_not_take_over() {
    let t = TempDir::new("takeover-again");
    let store = |name: &str| {
        let root = t.join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("config.json"), "one").unwrap();
        root
    };
    let root = store("copy");
    let read = repository::pin_test(&root).unwrap();
    let digest = repository::config_digest(&root).unwrap();
    let check = || still_there("Office", &read, &digest, || repository::pin_test(&root));
    check().unwrap();

    fs::write(root.join("config.json"), "two").unwrap();
    let error = check().unwrap_err();
    assert!(error.contains("settings"), "{error}");
    fs::write(root.join("config.json"), "one").unwrap();
    check().unwrap();

    // Another disk is at its path now, with a copy that looks the same.
    fs::rename(&root, t.join("away")).unwrap();
    store("copy");
    let error = check().unwrap_err();
    assert!(
        error.starts_with("Office was disconnected or changed")
            && error.contains("nothing was changed"),
        "{error}"
    );
    let gone = still_there("Office", &read, &digest, || Err("not mounted".into())).unwrap_err();
    assert!(gone.contains("not mounted"), "{gone}");
}
