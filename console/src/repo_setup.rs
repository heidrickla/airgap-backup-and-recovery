//! Use the named backup writer for filesystem setup and the registered credentials for B2 audits.
use crate::{approvals::digest_ok, destinations::profile_id, paths::ENGINE_BIN, sys};
use serde_json::Value;
use std::{os::unix::process::CommandExt, process::Stdio};

const WRITER: &str = "airgap-repo";
type Res<T> = Result<T, String>;

pub fn valid(target: &str, prepare: bool, review: Option<&str>) -> bool {
    if prepare {
        (target == "local" || digest_ok(target)) && review.is_some_and(digest_ok)
    } else {
        review.is_none() && (target == "local" || digest_ok(target) || profile_id(target))
    }
}

fn writer(text: &str) -> Res<(u32, u32)> {
    text.lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            if fields.next()? != WRITER {
                return None;
            }
            let uid: u32 = fields.nth(1)?.parse().ok()?;
            let gid: u32 = fields.next()?.parse().ok()?;
            (uid != 0 && gid != 0).then_some((uid, gid))
        })
        .ok_or_else(|| {
            "Provision the dedicated airgap-repo user and group before inspecting this workspace."
                .into()
        })
}

pub fn run(target: &str, prepare: bool, review: Option<&str>) -> Res<Value> {
    if !valid(target, prepare, review) {
        return Err("Invalid repository setup request.".into());
    }
    let mut command = sys::cmd(ENGINE_BIN)?;
    if profile_id(target) {
        command.args(["archive", "audit", target]);
    } else {
        let passwd = std::fs::read_to_string("/etc/passwd")
            .map_err(|_| "Cannot load the dedicated repository writer account.")?;
        let (uid, gid) = writer(&passwd)?;
        if sys::gid_of(WRITER) != Some(gid) {
            return Err("The repository writer must use its dedicated airgap-repo group.".into());
        }
        command
            .env_clear()
            .gid(gid)
            .uid(uid)
            .arg("repository-setup");
        if let Some(review) = review {
            command.args(["prepare-target", target, review]);
        } else {
            command.args(["inspect-target", target]);
        }
    }
    command.stdin(Stdio::null());
    let report = sys::output(&mut command)?;
    serde_json::from_str(&report)
        .map_err(|_| "The repository checker returned an invalid report.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_a_named_non_root_writer_and_declared_operation_shapes() {
        let fixtures = "root:x:0:0:root:/root:/bin/sh\nairgap-repo:x:1101:1102::/nonexistent:/usr/sbin/nologin\n";
        assert_eq!(writer(fixtures).unwrap(), (1101, 1102));
        assert!(writer(&fixtures.replace("1101:1102", "0:1102")).is_err());
        assert!(writer(&fixtures.replace("1101:1102", "1101:0")).is_err());
        assert!(valid("local", true, Some(&"a".repeat(64))));
        assert!(!valid("local", true, None));
        assert!(valid(&"a".repeat(16), false, None));
        assert!(!valid(&"a".repeat(16), true, Some(&"b".repeat(64))));
        assert!(!valid("/other/path", false, None));
    }
}
