//! The console's recent inventory is a preview. Older config versions are read from the
//! same Git history, pinned to the preview's tip so new backups do not move page boundaries.

use crate::model::{HaCommit, Inventory};
use crate::validate::{Action, ha_path_ok, rev_ok};
use serde::Serialize;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;

const PAGE_SIZE: usize = 100;

fn git(repo: &Path, args: &[&str], limit: usize) -> Result<Vec<u8>, String> {
    let mut child = crate::sys::cmd("git")?
        .arg("-c")
        .arg(format!("safe.directory={}", repo.display()))
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Cannot start Git to read the HA config history.")?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("piped stdout")
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > limit {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Could not read the HA config history within the output limit.".into());
    }
    if !child
        .wait()
        .map_err(|_| "Cannot finish reading the HA config history.")?
        .success()
    {
        return Err("Git could not read this version of the HA config history.".into());
    }
    Ok(bytes)
}

pub fn reachable(repo: &Path, rev: &str) -> Result<(), String> {
    if !rev_ok(rev) {
        return Err("Revision must be a full commit hash.".into());
    }
    if git(repo, &["cat-file", "-t", rev], 32)? != b"commit\n" {
        return Err("The revision must identify a commit.".into());
    }
    git(repo, &["merge-base", "--is-ancestor", rev, "HEAD"], 0).map_err(|_| {
        "Cannot verify that this revision belongs to the current HA config history.".to_string()
    })?;
    Ok(())
}

fn commits(repo: &Path, anchor: &str, offset: u32, count: usize) -> Result<Vec<HaCommit>, String> {
    let rows = git(
        repo,
        &[
            "log",
            "--no-show-signature",
            "--no-notes",
            "--no-decorate",
            "--format=%H%x09%ct%x09%<(256,trunc)%s",
            &format!("--skip={offset}"),
            &format!("--max-count={count}"),
            anchor,
            "--",
        ],
        1024 * 1024,
    )?;
    String::from_utf8_lossy(&rows)
        .lines()
        .map(|line| {
            let mut fields = line.splitn(3, '\t');
            let rev = fields
                .next()
                .filter(|r| rev_ok(r))
                .ok_or("Invalid history revision.")?;
            let time = fields
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or("Invalid history timestamp.")?;
            let subject = fields.next().ok_or("Missing history subject.")?.trim_end();
            Ok(HaCommit {
                rev: rev.into(),
                time,
                subject: subject.into(),
            })
        })
        .collect()
}

#[derive(Serialize)]
pub struct Page {
    anchor: String,
    commits: Vec<HaCommit>,
    next_offset: Option<u32>,
}

pub fn page(repo: &Path, anchor: String, offset: u32) -> Result<Page, String> {
    reachable(repo, &anchor)?;
    let mut commits = commits(repo, &anchor, offset, PAGE_SIZE + 1)?;
    let next_offset = if commits.len() > PAGE_SIZE {
        commits.pop();
        Some(
            offset
                .checked_add(PAGE_SIZE as u32)
                .ok_or("History offset is too large.")?,
        )
    } else {
        None
    };
    Ok(Page {
        anchor,
        commits,
        next_offset,
    })
}

/// Extend only this request's inventory. The ordinary action validator still checks the
/// exact revision, allowed path and rollback confirmation at intake and in the worker.
pub fn include_action(repo: &Path, action: &Action, inv: &mut Inventory) -> Result<(), String> {
    let (Action::HaDiff { rev, .. } | Action::HaRollback { rev, .. }) = action else {
        return Ok(());
    };
    reachable(repo, rev)?;
    if !inv.ha.commits.iter().any(|c| &c.rev == rev) {
        let row = commits(repo, rev, 0, 1)?
            .pop()
            .filter(|c| &c.rev == rev)
            .ok_or("The requested HA version is unavailable.")?;
        inv.ha.commits.push(row);
    }
    Ok(())
}

pub fn file_version(repo: &Path, rev: &str, path: &str) -> Result<Vec<u8>, String> {
    reachable(repo, rev)?;
    if !ha_path_ok(path) {
        return Err("Invalid HA configuration path.".into());
    }
    let object = format!("{rev}:{path}");
    let size = git(repo, &["cat-file", "-s", &object], 32)?;
    let size = std::str::from_utf8(&size)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|n| *n <= isize::MAX as usize)
        .ok_or("Invalid historical HA file size.")?;
    let bytes = git(repo, &["cat-file", "blob", &object], size)?;
    if bytes.len() != size {
        return Err("The historical HA file was incomplete.".into());
    }
    Ok(bytes)
}

pub fn files(repo: &Path, rev: &str) -> Result<Vec<String>, String> {
    reachable(repo, rev)?;
    let out = git(
        repo,
        &["ls-tree", "-rz", "--name-only", rev],
        8 * 1024 * 1024,
    )?;
    Ok(out
        .split(|&b| b == 0)
        .filter_map(|raw| std::str::from_utf8(raw).ok())
        .filter(|path| ha_path_ok(path))
        .take(5000)
        .map(String::from)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use crate::validate::{RecoveryPoint, Request};
    use std::fmt::Write as _;
    use std::io::Write as _;

    fn id(repo: &Path, name: &str) -> String {
        String::from_utf8(git(repo, &["rev-parse", "--verify", name], 64).unwrap())
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn paged_history_and_actions_use_only_commits_reachable_from_the_backup_head() {
        let repo = TempDir::new("ha-history");
        git(
            &repo,
            &[
                "init",
                "-q",
                "--initial-branch=main",
                "--object-format=sha1",
            ],
            0,
        )
        .unwrap();
        let mut stream = String::from("blob\nmark :1\ndata 4\ntest\n");
        for i in 0..503 {
            writeln!(stream, "commit refs/heads/main\ncommitter Sample <sample@example.test> 1700000000 +0000\ndata {}\nPoint {i}", format!("Point {i}").len()).unwrap();
            if i == 0 {
                stream.push_str("M 100644 :1 configuration.yaml\n");
            }
            stream.push('\n');
        }
        stream.push_str("commit refs/heads/other\ncommitter Sample <sample@example.test> 1700000001 +0000\ndata 8\nUnlisted\n\ndone\n");
        let mut import = crate::sys::cmd("git")
            .unwrap()
            .arg("-C")
            .arg(&*repo)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        import
            .stdin
            .take()
            .unwrap()
            .write_all(stream.as_bytes())
            .unwrap();
        assert!(import.wait().unwrap().success());

        let tip = id(&repo, "HEAD");
        let anchor = id(&repo, "HEAD~2");
        git(&repo, &["update-ref", "HEAD", &anchor], 0).unwrap();
        let first = page(&repo, anchor.clone(), 400).unwrap();
        assert_eq!(first.commits.len(), 100);
        assert_eq!(first.commits[0].subject, "Point 100");
        assert_eq!(first.commits.last().unwrap().subject, "Point 1");
        assert_eq!(first.next_offset, Some(500));
        git(&repo, &["update-ref", "HEAD", &tip], 0).unwrap();
        let last = page(&repo, first.anchor, first.next_offset.unwrap()).unwrap();
        assert_eq!(last.commits.len(), 1);
        assert_eq!(last.commits[0].subject, "Point 0");
        assert_eq!(last.next_offset, None);
        let old = &last.commits[0].rev;
        assert_eq!(files(&repo, old).unwrap(), ["configuration.yaml"]);
        assert_eq!(
            file_version(&repo, old, "configuration.yaml").unwrap(),
            b"test"
        );
        assert!(file_version(&repo, old, "missing.yaml").is_err());

        let request = |rev: &str, path: &str, confirm: &str| Request {
            id: "20261213T010000-000001".into(),
            requested_by: "local-test".into(),
            actor: None,
            requested_at: 1,
            action: Action::HaRollback {
                rev: rev.into(),
                path: path.into(),
                confirm: confirm.into(),
            },
        };
        let mut inv = Inventory::default();
        let action = request(old, "configuration.yaml", "configuration.yaml");
        assert!(action.validated_recovery_point(&inv).is_err());
        assert_eq!(
            action.validate_current(&mut inv, &repo).unwrap(),
            Some(RecoveryPoint::Ha(old.clone()))
        );
        assert!(
            request(old, "configuration.yaml", "wrong")
                .validate_current(&mut inv, &repo)
                .is_err()
        );
        assert!(
            request(old, "../file", "../file")
                .validate_current(&mut inv, &repo)
                .is_err()
        );
        let unrelated = id(&repo, "refs/heads/other");
        let blob = id(&repo, "HEAD:configuration.yaml");
        for rev in [&unrelated, &blob, "HEAD"] {
            assert!(page(&repo, rev.into(), 0).is_err());
            assert!(files(&repo, rev).is_err());
            assert!(
                request(rev, "configuration.yaml", "configuration.yaml")
                    .validate_current(&mut inv, &repo)
                    .is_err()
            );
        }
        git(&repo, &["update-ref", "HEAD", &unrelated], 0).unwrap();
        assert!(
            action.validate_current(&mut inv, &repo).is_err(),
            "a cached revision lost reachability"
        );
        assert!(page(&repo, anchor, 400).is_err());
    }
}
