use super::*;

const BLOB: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJxhYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ejAxMjM0";

fn key(kind: &str) -> HostKey {
    HostKey {
        fingerprint: format!("SHA256:{}", "a".repeat(43)),
        kind: kind.into(),
        blob: BLOB.into(),
        banner: "2.0-OpenSSH_9.9".into(),
    }
}

#[test]
fn addresses_split_and_nothing_else_passes() {
    assert_eq!(
        host_port("web.example.org").unwrap(),
        ("web.example.org".into(), 22)
    );
    assert_eq!(
        host_port("10.0.0.5:2222").unwrap(),
        ("10.0.0.5".into(), 2222)
    );
    assert_eq!(host_port("[fd00::5]:23").unwrap(), ("fd00::5".into(), 23));
    for bad in [
        "",
        "-oProxyCommand=x",
        "a b",
        "a\nPort 1",
        "https://x",
        "x/y",
        "x:0",
        "x:99999",
        "u@x",
    ] {
        assert!(host_port(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn only_the_accepted_server_is_signed_in_to() {
    let found = key("ssh-ed25519");
    let right = found.fingerprint.clone();
    assert_eq!(
        found.clone().accept(&right).unwrap(),
        Accepted(found.clone())
    );
    for other in ["", "SHA256:", &right[..40], &right.to_lowercase()] {
        assert!(
            found
                .clone()
                .accept(other)
                .unwrap_err()
                .contains("not the one you accepted")
        );
    }
}

#[test]
fn ssh_trusts_only_the_accepted_key() {
    let text = config(
        Path::new("/k"),
        "sys-1",
        "web:2222",
        ACCOUNT,
        &Accepted(key("ssh-ed25519")),
        "",
    )
    .unwrap();
    for line in [
        "Host sys-1\n",
        "HostName web\n",
        "Port 2222\n",
        "HostKeyAlgorithms ssh-ed25519\n",
        "UserKnownHostsFile /k/known_hosts\n",
        "GlobalKnownHostsFile /dev/null\n",
        "StrictHostKeyChecking yes\n",
        "UpdateHostKeys no\n",
        "IdentityAgent none\n",
    ] {
        assert!(text.contains(line), "{line}");
    }
    assert!(
        config(
            Path::new("/k"),
            "a",
            "web",
            "root",
            &Accepted(key("ssh-rsa")),
            ""
        )
        .unwrap()
        .contains("HostKeyAlgorithms rsa-sha2-512,rsa-sha2-256\n")
    );
}

#[test]
fn a_refused_login_is_told_apart() {
    use std::os::unix::process::ExitStatusExt;
    let secret: Secret = serde_json::from_str("\"x\"").unwrap();
    let login = Login {
        address: "web",
        user: "me",
        auth: Auth::Password(&secret),
    };
    let said = |errors: &str| refused(&login, errors, ExitStatus::from_raw(255 << 8));
    assert!(said("me@web: Permission denied (publickey).").contains("only a key"));
    assert!(
        said("me@web: Permission denied (publickey,password).")
            .contains("did not accept that user name and password")
    );
    assert!(
        said("me@web: Permission denied (publickey,keyboard-interactive).")
            .contains("did not accept that user name")
    );
    assert!(said("Host key verification failed.").contains("identity has changed"));
}

#[test]
fn a_server_that_takes_only_keys_is_known_before_anyone_types_a_password() {
    for (said, takes) in [
        ("me@web: Permission denied (publickey).", Takes::Key),
        (
            "me@web: Permission denied (publickey,gssapi-with-mic).",
            Takes::Key,
        ),
        (
            "me@web: Permission denied (publickey,password).",
            Takes::Password,
        ),
        ("Permission denied (keyboard-interactive).", Takes::Password),
        ("Connection closed by 10.0.0.5 port 22", Takes::Unknown),
    ] {
        assert_eq!(offered(said), takes, "{said}");
    }
}
