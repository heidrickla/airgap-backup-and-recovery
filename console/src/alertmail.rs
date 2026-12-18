//! The alert mail. Each `airgap-console inventory` pass compares the alerts the page shows with
//! those the last delivered mail left open (`ALERT_STATE`) and sends at most one mail: every alert
//! that appeared, and a short line for each that went away. An alert that stays is not mailed
//! again. The mail goes through `/opt/backups/send_mail.py`, as the shell jobs' failure mail does;
//! the relay credentials reach it through its environment only, and the body is scrubbed of every
//! credential value in this process's environment.

use crate::model::Alert;
use crate::paths::*;
use crate::sys;
use crate::timefmt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::process::Stdio;

/// Keys of the page's note that mail failed; that note is never mailed itself.
pub const MAIL_KEY_PREFIX: &str = "mail:";
/// Keys whose going away is no recovery (a failed action ages off the page): no cleared line,
/// unless the pass names the key resolved (a later success of the same action).
const NO_CLEARED: &[&str] = &["action:"];
const DETAIL_MAX: usize = 600;
const SUBJECT_MAX: usize = 160;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Sent {
    pub level: String,
    pub title: String,
    /// When the mail that announced it went out.
    pub since: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct LastMail {
    pub time: i64,
    pub ok: bool,
    pub subject: String,
    pub error: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct State {
    pub schema: u32,
    pub updated: i64,
    /// The alerts the last delivered mail left open, by key.
    pub open: BTreeMap<String, Sent>,
    pub last_mail: Option<LastMail>,
}

pub struct Options {
    pub state: String,
    /// Adds one alert that no failure stands behind, to prove the mail path by hand.
    pub test_alert: bool,
}

impl Options {
    /// `inventory [--test-alert] [--alert-state <path>]`
    pub fn parse(args: &[String]) -> Result<Options, String> {
        let mut o = Options {
            state: ALERT_STATE.into(),
            test_alert: false,
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--test-alert" => o.test_alert = true,
                "--alert-state" => {
                    o.state = it
                        .next()
                        .filter(|p| p.starts_with('/'))
                        .ok_or("--alert-state needs an absolute path")?
                        .clone()
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(o)
    }
}

pub fn key_of(a: &Alert) -> String {
    if a.key.is_empty() {
        format!("{}|{}", a.level, a.title)
    } else {
        a.key.clone()
    }
}

pub fn load(path: &str) -> Result<State, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{path}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(format!("{path}: {e}")),
    }
}

fn save(path: &str, st: &State) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(st).map_err(|e| e.to_string())?;
    sys::write_atomic(path, &body, 0o640, sys::gid_of(GROUP))
}

/// The current alerts by key, the first of a key standing for it; the mail note left out.
fn current(alerts: &[Alert]) -> BTreeMap<String, &Alert> {
    let mut m = BTreeMap::new();
    for a in alerts {
        let k = key_of(a);
        if !k.starts_with(MAIL_KEY_PREFIX) {
            m.entry(k).or_insert(a);
        }
    }
    m
}

pub struct Diff<'a> {
    pub new: Vec<&'a Alert>,
    pub cleared: Vec<Sent>,
    /// Open and already mailed.
    pub open: Vec<&'a Alert>,
    /// The set of open keys differs from the state's, so the state is rewritten.
    pub changed: bool,
}

/// Open alerts that are gone only because an engine file they are derived from is unknown now
/// (a current `engine-file:<file>` alert: unreadable, or written before the upgrade): their
/// outcome is unknown, so they stay open, neither cleared nor mailed again when the file reads.
/// A clearance needs the rewritten file's confirmed outcome.
fn held<'a>(prev: &'a State, cur: &BTreeMap<String, &Alert>) -> BTreeMap<&'a String, &'a Sent> {
    let unknown: Vec<&str> = cur
        .keys()
        .filter_map(|k| k.strip_prefix("engine-file:"))
        .collect();
    prev.open
        .iter()
        .filter(|(k, _)| !cur.contains_key(*k))
        .filter(|(k, _)| {
            crate::engine::alert_sources(k)
                .iter()
                .any(|f| unknown.contains(f))
        })
        .collect()
}

pub fn diff<'a>(prev: &State, alerts: &'a [Alert], resolved: &[String]) -> Diff<'a> {
    let cur = current(alerts);
    let held = held(prev, &cur);
    let new: Vec<&Alert> = cur
        .iter()
        .filter(|(k, _)| !prev.open.contains_key(*k))
        .map(|(_, a)| *a)
        .collect();
    let open: Vec<&Alert> = cur
        .iter()
        .filter(|(k, _)| prev.open.contains_key(*k))
        .map(|(_, a)| *a)
        .collect();
    let gone: Vec<(&String, &Sent)> = prev
        .open
        .iter()
        .filter(|(k, _)| !cur.contains_key(*k) && !held.contains_key(k))
        .collect();
    let changed = !new.is_empty() || !gone.is_empty();
    let cleared = gone
        .into_iter()
        .filter(|(k, _)| resolved.contains(k) || !NO_CLEARED.iter().any(|p| k.starts_with(p)))
        .map(|(_, s)| s.clone())
        .collect();
    Diff {
        new,
        cleared,
        open,
        changed,
    }
}

/// The state after a delivered mail: every current alert open, keeping when it was first mailed.
pub fn next_state(prev: &State, alerts: &[Alert], t: i64) -> State {
    let cur = current(alerts);
    let kept: Vec<(String, Sent)> = held(prev, &cur)
        .into_iter()
        .map(|(k, s)| (k.clone(), s.clone()))
        .collect();
    let open = cur
        .into_iter()
        .map(|(k, a)| {
            let since = prev.open.get(&k).map(|s| s.since).unwrap_or(t);
            (
                k,
                Sent {
                    level: a.level.clone(),
                    title: a.title.clone(),
                    since,
                },
            )
        })
        .chain(kept)
        .collect();
    State {
        schema: 1,
        updated: t,
        open,
        last_mail: prev.last_mail.clone(),
    }
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        format!("{}...", flat.chars().take(max).collect::<String>())
    } else {
        flat
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Where a mail comes from: the VM's host name, and the console's address its last line links.
pub struct Origin<'a> {
    pub host: &'a str,
    pub url: &'a str,
}

/// The one mail of a pass, or None when nothing appeared or cleared.
pub fn compose(d: &Diff, from: &Origin, t: i64) -> Option<(String, String)> {
    let Origin { host, url } = from;
    if d.new.is_empty() && d.cleared.is_empty() {
        return None;
    }
    let subject = match (d.new.len(), d.cleared.len()) {
        (1, 0) => format!("[homelab] airgap alert: {}", d.new[0].title),
        (0, 1) => format!("[homelab] airgap cleared: {}", d.cleared[0].title),
        (n, 0) => format!("[homelab] airgap: {}", plural(n, "new alert", "new alerts")),
        (0, c) => format!("[homelab] airgap: {} cleared", plural(c, "alert", "alerts")),
        (n, c) => format!(
            "[homelab] airgap: {}, {} cleared",
            plural(n, "new alert", "new alerts"),
            c
        ),
    };
    let mut b = format!(
        "Airgap Console on {host}, {}: {} new, {} cleared, {} still open.\n",
        timefmt::iso(t),
        d.new.len(),
        d.cleared.len(),
        d.open.len()
    );
    if !d.new.is_empty() {
        b.push_str("\nNew:\n");
        for a in &d.new {
            b.push_str(&format!("[{}] {}\n", a.level, one_line(&a.title, 300)));
            if let Some(at) = a.time {
                b.push_str(&format!("  at {}\n", timefmt::iso(at)));
            }
            if !a.detail.trim().is_empty() {
                b.push_str(&format!("  {}\n", one_line(&a.detail, DETAIL_MAX)));
            }
        }
    }
    if !d.cleared.is_empty() {
        b.push_str("\nCleared:\n");
        for s in &d.cleared {
            b.push_str(&format!(
                "[{}] {}, mailed {}\n",
                s.level,
                one_line(&s.title, 300),
                timefmt::iso(s.since)
            ));
        }
    }
    if !d.open.is_empty() {
        b.push_str("\nStill open, mailed before:\n");
        for a in &d.open {
            b.push_str(&format!("[{}] {}\n", a.level, one_line(&a.title, 300)));
        }
    }
    b.push_str(&format!("\n{url}\n"));
    Some((one_line(&subject, SUBJECT_MAX), b))
}

/// Every nonempty credential value is replaced, including short legacy values.
pub fn scrub(text: &str, secrets: &[String]) -> String {
    let mut s: Vec<&String> = secrets.iter().filter(|v| !v.is_empty()).collect();
    s.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let remaining = &text[at..];
        if let Some(secret) = s.iter().find(|v| remaining.starts_with(v.as_str())) {
            out.push_str("[redacted]");
            at += secret.len();
        } else if let Some(ch) = remaining.chars().next() {
            out.push(ch);
            at += ch.len_utf8();
        }
    }
    out
}

/// The credential part of every URL in `text` (`scheme://user:secret@host`) replaced, whether or
/// not its value is one this process knows: a minted token (a GitHub App's `ghs_`) never is.
pub fn mask_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || "/?#\"'<>".contains(c))
            .unwrap_or(tail.len());
        match tail[..end].rfind('@') {
            Some(at) if at > 0 => {
                out.push_str("[redacted]");
                rest = &tail[at..];
            }
            _ => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// Text that leaves the backups VM for the page or a mail: every credential value and every
/// URL's userinfo taken out.
pub fn redact(text: &str, secrets: &[String]) -> String {
    mask_userinfo(&scrub(text, secrets))
}

fn test_alert(t: i64) -> Alert {
    Alert {
        level: "warn".into(),
        title: "test alert from airgap-console inventory --test-alert".into(),
        detail: "Forced by hand to prove the alert mail; no failure stands behind it.".into(),
        time: Some(t),
        key: format!("test:{t}"),
    }
}

/// One pass: at most one call of `send` with the scrubbed subject and body. The state moves on
/// only when the mail went out, so an undelivered alert is tried again on the next pass.
pub fn run_pass(
    alerts: Vec<Alert>,
    resolved: &[String],
    opts: &Options,
    t: i64,
    from: &Origin,
    secrets: &[String],
    send: impl FnOnce(&str, &str) -> Result<String, String>,
) -> Result<String, String> {
    let prev = load(&opts.state).unwrap_or_else(|e| {
        eprintln!("alert mail: state unreadable ({e}); every alert counts as new");
        State::default()
    });
    let mut alerts = alerts;
    if opts.test_alert {
        alerts.push(test_alert(t));
    }
    let d = diff(&prev, &alerts, resolved);
    if !d.changed {
        return Ok(format!("no change, {} open", d.open.len()));
    }
    let next = next_state(&prev, &alerts, t);
    let Some((subject, body)) = compose(&d, from, t) else {
        save(&opts.state, &next)?;
        return Ok("no mail: only aged-out failed actions went".into());
    };
    let (n_new, n_cleared) = (d.new.len(), d.cleared.len());
    let subject = scrub(&subject, secrets);
    let body = scrub(&body, secrets);
    match send(&subject, &body) {
        Ok(id) => {
            let st = State {
                last_mail: Some(LastMail {
                    time: t,
                    ok: true,
                    subject: subject.clone(),
                    error: String::new(),
                }),
                ..next
            };
            save(&opts.state, &st).map_err(|e| {
                format!("sent \"{subject}\" ({id}) but the state was not saved, so the next pass mails it again: {e}")
            })?;
            Ok(format!(
                "sent \"{subject}\" ({id}): {n_new} new, {n_cleared} cleared"
            ))
        }
        Err(e) => {
            let e = scrub(&e, secrets);
            let st = State {
                schema: 1,
                updated: t,
                last_mail: Some(LastMail {
                    time: t,
                    ok: false,
                    subject: subject.clone(),
                    error: e.clone(),
                }),
                ..prev
            };
            save(&opts.state, &st)?;
            Err(format!("\"{subject}\" not sent: {e}"))
        }
    }
}

/// The pass `inventory` runs, mailing through send_mail.py to `ALERT_TO` from the environment,
/// else the site file's `console.alert_to`, with a link to the site file's `console.url`. Refused
/// while the credential names are unknown, since the mail could not be redacted.
pub fn pass(
    alerts: Vec<Alert>,
    resolved: &[String],
    opts: &Options,
    t: i64,
) -> Result<String, String> {
    if !opts.test_alert
        && crate::site::auto_inventory()
        && std::env::var_os("ALERT_TO").is_none()
        && crate::site::value("console.alert_to").is_err()
        && !std::path::Path::new(&opts.state).exists()
    {
        return Ok("email notifications are not configured".into());
    }
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "backups".into());
    let to = alert_recipient()?;
    let url = crate::site::string("console.url")?;
    let secrets = sys::cred_values()?;
    let from = Origin {
        host: &host,
        url: &url,
    };
    run_pass(alerts, resolved, opts, t, &from, &secrets, |s, b| {
        send_mail(&to, s, b)
    })
}

fn alert_recipient() -> Result<String, String> {
    std::env::var("ALERT_TO")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map_or_else(|| crate::site::string("console.alert_to"), Ok)
}

pub(crate) fn test_delivery() -> Result<String, String> {
    test_delivery_with(alert_recipient(), send_mail)
}

/// A report notice contains a sign-in instruction. The report stays in the protected console.
pub(crate) fn report_notice() -> Result<(), String> {
    let to = alert_recipient().map_err(|_| "Report notice recipient is unavailable.")?;
    let body = "A recurring Airgap report was archived. Sign in to Airgap Console and open Reports, then Recurring reports to view the archive.\n";
    send_mail_with_limit(&to, "Airgap Console recurring report is ready", body, true)
        .map(|_| ())
        .map_err(|_| "The mail relay did not confirm the report notice.".into())
}

fn test_delivery_with(
    recipient: Result<String, String>,
    send: impl FnOnce(&str, &str, &str) -> Result<String, String>,
) -> Result<String, String> {
    let to = recipient.map_err(|_| "Set an alert recipient on the backup server.")?;
    send(
        &to,
        "Airgap Console alert delivery test",
        "Airgap Console sent this message to test alert delivery.\n",
    )
    .map(|_| "Mail relay accepted the test message. Check the configured alert inbox.".into())
    .map_err(|_| {
        "Alert delivery test failed. Check the backup server's mail configuration and relay.".into()
    })
}

/// send_mail.py with a cleared environment holding only PATH, the locale and the relay's
/// GMAIL_ADDRESS, GMAIL_APP_PASSWORD and MAIL_FROM_ADDR; the body on stdin.
fn send_mail(to: &str, subject: &str, body: &str) -> Result<String, String> {
    send_mail_with_limit(to, subject, body, false)
}

fn send_mail_with_limit(
    to: &str,
    subject: &str,
    body: &str,
    report_notice: bool,
) -> Result<String, String> {
    let get = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
    let (Some(addr), Some(pw)) = (get("GMAIL_ADDRESS"), get("GMAIL_APP_PASSWORD")) else {
        return Err(
            "GMAIL_ADDRESS or GMAIL_APP_PASSWORD is not in the environment (the unit sources /etc/backups/creds.env)"
                .into(),
        );
    };
    let mut c = if report_notice {
        let mut command = sys::cmd("timeout")?;
        command.args(["--kill-after=3s", "15s", "python3"]);
        command
    } else {
        sys::cmd("python3")?
    };
    c.env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("LC_ALL", "C.UTF-8")
        .env("GMAIL_ADDRESS", addr)
        .env("GMAIL_APP_PASSWORD", pw);
    if let Some(f) = get("MAIL_FROM_ADDR") {
        c.env("MAIL_FROM_ADDR", f);
    }
    c.args([
        SEND_MAIL,
        "--to",
        to,
        "--from-name",
        "Airgap Console",
        "--subject",
        subject,
        "--body-stdin",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| format!("python3 {SEND_MAIL}: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("send_mail.py stdin")?
        .write_all(body.as_bytes())
        .map_err(|e| format!("send_mail.py stdin: {e}"))?;
    let out = child
        .wait_with_output()
        .map_err(|e| format!("send_mail.py: {e}"))?;
    if out.status.success() {
        let so = String::from_utf8_lossy(&out.stdout);
        // "SENT ok: <from> -> <to>  (Message-ID <id>)": only the id is kept.
        Ok(so
            .find("Message-ID")
            .map(|i| so[i..].trim().trim_end_matches(')').to_string())
            .unwrap_or_else(|| "sent".into()))
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .chars()
            .take(300)
            .collect::<String>();
        Err(format!(
            "send_mail.py exited {}: {last}",
            out.status.code().unwrap_or(-1)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn delivery_test_sends_one_fixed_message_and_hides_relay_details() {
        let to = "alerts@example.test";
        let result = test_delivery_with(Ok(to.into()), |recipient, subject, body| {
            assert_eq!(recipient, to);
            assert_eq!(subject, "Airgap Console alert delivery test");
            assert_eq!(
                body,
                "Airgap Console sent this message to test alert delivery.\n"
            );
            Ok(format!("Message-ID test-message-id for {to}"))
        })
        .unwrap();
        assert_eq!(
            result,
            "Mail relay accepted the test message. Check the configured alert inbox."
        );
        let failure = test_delivery_with(Ok(to.into()), |_, _, _| {
            Err(format!("relay failed for {to} with private details"))
        })
        .unwrap_err();
        assert_eq!(
            failure,
            "Alert delivery test failed. Check the backup server's mail configuration and relay."
        );
    }

    #[test]
    fn delivery_test_with_no_recipient_never_calls_the_sender() {
        let result = test_delivery_with(Err("private settings".into()), |_, _, _| {
            panic!("unexpected mail")
        });
        assert_eq!(
            result.unwrap_err(),
            "Set an alert recipient on the backup server."
        );
    }

    #[test]
    fn delivery_test_results_do_not_create_or_resolve_alerts() {
        use crate::{act::ActResult, maintenance::Task, serve::api, validate::Action};

        let action = Action::Maintenance {
            task: Task::TestAlertDelivery {},
            confirm: "SEND TEST ALERT".into(),
        };
        let failed = ActResult {
            id: "20261213T060000-aaaaaa".into(),
            kind: action.kind().into(),
            summary: action.summary(),
            requested_by: "fixture-admin".into(),
            state: "failed".into(),
            requested_at: 14,
            started: 15,
            finished: Some(16),
            ..Default::default()
        };
        assert!(api::action_alerts(std::slice::from_ref(&failed), 17).is_empty());
        let passed = ActResult {
            id: "20261213T060001-aaaaaa".into(),
            state: "ok".into(),
            requested_at: 18,
            ..failed.clone()
        };
        assert!(api::resolved_action_keys(&[failed, passed]).is_empty());
    }

    fn al(key: &str, title: &str) -> Alert {
        Alert {
            level: "bad".into(),
            title: title.into(),
            detail: format!("detail of {title}"),
            time: Some(1_000),
            key: key.into(),
        }
    }

    const FROM: Origin = Origin {
        host: "backups",
        url: "https://backups.example.com/",
    };

    /// Options whose state file lives in a scratch folder that goes with the returned guard.
    fn opts(name: &str) -> (crate::testdir::TempDir, Options) {
        let d = crate::testdir::TempDir::new(&format!("alertmail-{name}"));
        let o = Options {
            state: d.join("alerts-sent.json").to_string_lossy().to_string(),
            test_alert: false,
        };
        (d, o)
    }

    /// Runs a pass with a recording sender; returns the result and every (subject, body) sent.
    fn pass_with(
        alerts: Vec<Alert>,
        o: &Options,
        t: i64,
        secrets: &[String],
        reply: Result<String, String>,
    ) -> (Result<String, String>, Vec<(String, String)>) {
        let sent = RefCell::new(Vec::new());
        let r = run_pass(alerts, &[], o, t, &FROM, secrets, |s, b| {
            sent.borrow_mut().push((s.to_string(), b.to_string()));
            reply
        });
        (r, sent.into_inner())
    }

    #[test]
    fn new_cleared_and_unchanged() {
        let mut prev = State::default();
        for (k, title) in [("unit:a", "a: failed"), ("proxy:p", "proxy p: broken")] {
            prev.open.insert(
                k.into(),
                Sent {
                    level: "bad".into(),
                    title: title.into(),
                    since: 10,
                },
            );
        }
        let now = vec![
            al("unit:a", "a: failed"),
            al("bootcheck:v", "v: boot check failed"),
        ];
        let d = diff(&prev, &now, &[]);
        assert_eq!(d.new.len(), 1);
        assert_eq!(d.new[0].title, "v: boot check failed");
        assert_eq!(d.cleared.len(), 1);
        assert_eq!(d.cleared[0].title, "proxy p: broken");
        assert_eq!(d.open.len(), 1);
        assert!(d.changed);
        let (subject, body) = compose(&d, &FROM, 20).unwrap();
        assert!(body.ends_with("\nhttps://backups.example.com/\n"), "{body}");
        assert_eq!(subject, "[homelab] airgap: 1 new alert, 1 cleared");
        assert!(body.contains("New:\n[bad] v: boot check failed"));
        assert!(body.contains("Cleared:\n[bad] proxy p: broken"));
        assert!(body.contains("Still open, mailed before:\n[bad] a: failed"));
        let st = next_state(&prev, &now, 20);
        assert_eq!(st.open["unit:a"].since, 10, "first mailed time is kept");
        assert_eq!(st.open["bootcheck:v"].since, 20);
        assert!(!st.open.contains_key("proxy:p"));
    }

    /// An engine alert that goes only because the file it is derived from became unreadable is
    /// not mailed as cleared: its cause is unknown, and the "unreadable" alert says why. It stays
    /// open, so a pass that reads the file again does not mail it as new either.
    #[test]
    fn an_alert_whose_source_file_is_unreadable_is_not_cleared() {
        let mut prev = State::default();
        for (k, title) in [
            (
                "engine-leftover:snapshot:snapshot x on zabbix",
                "engine left snapshot x",
            ),
            ("engine-store:damaged", "engine store: 1 snapshots damaged"),
            ("engine-backup:zabbix", "zabbix: engine backup failed"),
        ] {
            prev.open.insert(
                k.into(),
                Sent {
                    level: "bad".into(),
                    title: title.into(),
                    since: 10,
                },
            );
        }
        let now = vec![al(
            "engine-file:backups.json",
            "engine state backups.json unreadable",
        )];
        let d = diff(&prev, &now, &[]);
        let cleared: Vec<&str> = d.cleared.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            cleared,
            ["zabbix: engine backup failed"],
            "only an alert whose own source still reads clears"
        );
        let st = next_state(&prev, &now, 20);
        assert!(st.open.contains_key("engine-store:damaged"));
        assert!(
            st.open
                .contains_key("engine-leftover:snapshot:snapshot x on zabbix")
        );
        // The file reads again and the damage is still there: no new mail for it.
        let again = vec![al(
            "engine-store:damaged",
            "engine store: 1 snapshots damaged",
        )];
        let d = diff(&st, &again, &[]);
        assert!(d.new.is_empty());
    }

    /// The upgrade: a copy failure mailed before it, an offsite.json from the old engine and
    /// only an unattributed failure in runs.jsonl. The production outcome is unknown, so the
    /// alert stays open with no cleared line; only a rewritten file's confirmed success clears it.
    #[test]
    fn a_mailed_copy_failure_clears_only_on_a_confirmed_production_success() {
        let d = crate::testdir::TempDir::new("upgrade");
        let failed = r#"{"kind": "offsite", "run": "20261116-030000", "started": "2026-11-16T03:00:00Z", "ok": false, "errors": ["HTTP 503"]}"#;
        std::fs::write(d.0.join("runs.jsonl"), format!("{failed}\n")).unwrap();
        std::fs::write(
            d.0.join("offsite.json"),
            r#"{"schema": 1, "prefix": "airgap-store/", "pending": 0, "last_run": {}}"#,
        )
        .unwrap();
        let mut prev = State::default();
        prev.open.insert(
            "offsite-run:copy".into(),
            Sent {
                level: "bad".into(),
                title: "offsite copy 20261116-030000 failed".into(),
                since: 10,
            },
        );
        let pass = |prev: &State| {
            let f = crate::engine::load(&d.0);
            let v = crate::engine::view(&f, &Default::default(), "", vec![]);
            let now = crate::engine::alerts(&v, 1_763_300_000);
            let diff = diff(prev, &now, &[]);
            let cleared: Vec<String> = diff.cleared.iter().map(|s| s.title.clone()).collect();
            (cleared, next_state(prev, &now, 20))
        };
        let (cleared, st) = pass(&prev);
        assert!(
            cleared.is_empty(),
            "cleared on an unknown outcome: {cleared:?}"
        );
        assert!(st.open.contains_key("offsite-run:copy"));
        // The first production copy after the upgrade succeeds and rewrites offsite.json.
        let ok = r#"{"kind": "offsite", "run": "20261117-030000", "started": "2026-11-17T03:00:00Z", "ok": true, "bucket": "airgap-lock", "prefix": "airgap-store/", "production": true, "test_subset": false, "errors": []}"#;
        std::fs::write(d.0.join("runs.jsonl"), format!("{failed}\n{ok}\n")).unwrap();
        std::fs::write(
            d.0.join("offsite.json"),
            format!(r#"{{"schema": 1, "bucket": "airgap-lock", "prefix": "airgap-store/", "pending": 0, "last_run": {ok}}}"#),
        )
        .unwrap();
        let (cleared, st) = pass(&st);
        assert!(
            cleared.contains(&"offsite copy 20261116-030000 failed".to_string()),
            "{cleared:?}"
        );
        assert!(!st.open.contains_key("offsite-run:copy"));
    }

    /// The guard: an alert that stays, even with new wording, is not mailed a second time.
    #[test]
    fn an_alert_that_stays_is_not_mailed_again() {
        let (_d, o) = opts("stays");
        let (r, sent) = pass_with(
            vec![al("unit:heartbeat", "heartbeat: failed (exit 1)")],
            &o,
            100,
            &[],
            Ok("id1".into()),
        );
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].0,
            "[homelab] airgap alert: heartbeat: failed (exit 1)"
        );
        for t in [200, 300] {
            let (r, sent) = pass_with(
                vec![al("unit:heartbeat", "heartbeat: failed (exit 2)")],
                &o,
                t,
                &[],
                Ok("id2".into()),
            );
            assert!(sent.is_empty(), "mailed again at {t}: {sent:?}");
            assert_eq!(r.unwrap(), "no change, 1 open");
        }
        // It goes away: one short cleared mail, then nothing.
        let (_, sent) = pass_with(vec![], &o, 400, &[], Ok("id3".into()));
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].0,
            "[homelab] airgap cleared: heartbeat: failed (exit 1)"
        );
        let (_, sent) = pass_with(vec![], &o, 500, &[], Ok("id4".into()));
        assert!(sent.is_empty());
        let _ = std::fs::remove_file(&o.state);
    }

    #[test]
    fn one_mail_per_pass_batches_every_alert() {
        let (_d, o) = opts("batch");
        let now: Vec<Alert> = (0..5)
            .map(|i| al(&format!("k{i}"), &format!("alert {i}")))
            .collect();
        let (r, sent) = pass_with(now, &o, 100, &[], Ok("id".into()));
        assert!(r.is_ok());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "[homelab] airgap: 5 new alerts");
        for i in 0..5 {
            assert!(sent[0].1.contains(&format!("alert {i}")));
        }
        let _ = std::fs::remove_file(&o.state);
    }

    #[test]
    fn an_undelivered_mail_is_tried_on_the_next_pass() {
        let (_d, o) = opts("retry");
        let a = || vec![al("engine-run:r1", "engine run r1 failed")];
        let (r, sent) = pass_with(a(), &o, 100, &[], Err("smtp down".into()));
        assert_eq!(sent.len(), 1);
        assert!(r.unwrap_err().contains("smtp down"));
        let st = load(&o.state).unwrap();
        assert!(st.open.is_empty(), "nothing counts as mailed");
        assert_eq!(st.last_mail.as_ref().map(|m| m.ok), Some(false));
        let (r, sent) = pass_with(a(), &o, 200, &[], Ok("id".into()));
        assert!(r.is_ok());
        assert_eq!(sent.len(), 1, "sent again once delivery works");
        let st = load(&o.state).unwrap();
        assert!(st.open.contains_key("engine-run:r1"));
        assert_eq!(st.last_mail.map(|m| m.ok), Some(true));
        let _ = std::fs::remove_file(&o.state);
    }

    #[test]
    fn an_aged_out_action_sends_no_cleared_line() {
        let (_d, o) = opts("action");
        let (_, sent) = pass_with(
            vec![al("action:20261116T010000-ab", "action failed: stage x")],
            &o,
            100,
            &[],
            Ok("id".into()),
        );
        assert_eq!(sent.len(), 1);
        let (r, sent) = pass_with(vec![], &o, 200, &[], Ok("id".into()));
        assert!(sent.is_empty(), "{sent:?}");
        assert!(r.unwrap().starts_with("no mail"));
        assert!(load(&o.state).unwrap().open.is_empty());
        let _ = std::fs::remove_file(&o.state);
    }

    #[test]
    fn a_resolved_action_sends_a_cleared_line() {
        let (_d, o) = opts("resolved");
        let key = "action:20261116T010000-ab".to_string();
        let (_, sent) = pass_with(
            vec![al(&key, "action failed: stage x")],
            &o,
            100,
            &[],
            Ok("id".into()),
        );
        assert_eq!(sent.len(), 1);
        // A later success of the same action resolved it: the cleared line goes out.
        let r = run_pass(
            vec![],
            std::slice::from_ref(&key),
            &o,
            200,
            &FROM,
            &[],
            |s, _| {
                assert!(s.contains("cleared"), "{s}");
                Ok("id2".into())
            },
        );
        assert!(r.unwrap().contains("1 cleared"));
        assert!(load(&o.state).unwrap().open.is_empty());
        let _ = std::fs::remove_file(&o.state);
    }

    #[test]
    fn the_mail_note_is_never_mailed() {
        let note = al("mail:failed", "alert mail not delivered");
        let d = diff(&State::default(), std::slice::from_ref(&note), &[]);
        assert!(!d.changed);
        assert!(compose(&d, &FROM, 1).is_none());
    }

    #[test]
    fn credentials_never_reach_the_mail_or_the_state() {
        let (_d, o) = opts("secrets");
        let secret = ["planted", "mail", "secret"].join("-");
        let mut a = al("unit:x", "x: failed");
        a.detail = format!("curl -u {} failed", ["user", secret.as_str()].join(":"));
        let (r, sent) = pass_with(
            vec![a],
            &o,
            100,
            std::slice::from_ref(&secret),
            Err(format!("auth refused for {secret}")),
        );
        assert!(!sent[0].1.contains(&secret));
        assert!(sent[0].1.contains("user:[redacted] failed"));
        assert!(!r.unwrap_err().contains(&secret));
        assert!(!std::fs::read_to_string(&o.state).unwrap().contains(&secret));
        assert_eq!(
            scrub("ab abc", &["abc".into()]),
            "ab [redacted]",
            "short values are redacted too"
        );
        let _ = std::fs::remove_file(&o.state);
    }

    #[test]
    fn redaction_does_not_scan_its_own_marker_again() {
        assert_eq!(scrub("abc", &["abc".into(), "red".into()]), "[redacted]");
    }

    #[test]
    fn test_alert_and_options() {
        let o = Options::parse(&[
            "--test-alert".into(),
            "--alert-state".into(),
            "/tmp/s.json".into(),
        ])
        .unwrap();
        assert!(o.test_alert);
        assert_eq!(o.state, "/tmp/s.json");
        assert_eq!(Options::parse(&[]).unwrap().state, ALERT_STATE);
        assert!(Options::parse(&["--alert-state".into(), "rel".into()]).is_err());
        assert!(Options::parse(&["--bogus".into()]).is_err());
        let (_d, mut t) = opts("test");
        t.test_alert = true;
        let (_, sent) = pass_with(vec![], &t, 100, &[], Ok("id".into()));
        assert_eq!(
            sent[0].0,
            "[homelab] airgap alert: test alert from airgap-console inventory --test-alert"
        );
        let _ = std::fs::remove_file(&t.state);
    }

    #[test]
    fn unkeyed_alerts_key_on_level_and_title() {
        let mut a = al("", "t");
        assert_eq!(key_of(&a), "bad|t");
        a.key = "k".into();
        assert_eq!(key_of(&a), "k");
    }
}
