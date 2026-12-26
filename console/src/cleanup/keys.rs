//! The keys a clean-up deletes with. A person pastes the account's master key once. The engine
//! makes a delete key for each bucket with it, and Backblaze ends those by itself, because a key
//! for one bucket cannot delete itself. A key a person made for one bucket works as well.

use super::Res;
use crate::cleanup_plan::DAY;
use crate::connect::b2::{Key, Login, Removal, Removed, call};
use crate::connect::secret::{Ask, Secrets};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

/// Longer than a run takes, for a key that is deleted right after it.
const ONE_RUN: i64 = 2 * DAY;
/// Room after the last lock ends for a server that is off or cannot reach B2.
const ROOM: i64 = 14 * DAY;
/// Backblaze takes less than 1000 days.
const LONGEST: i64 = 999 * DAY;

/// How long the made keys are needed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Keep {
    ThisRun,
    /// Until the locked files are gone.
    UntilGone,
    /// As long as a rule is on.
    ForRule,
}

/// A B2 key that may delete.
pub struct DeleteKey {
    pub id: Zeroizing<String>,
    pub key: Zeroizing<String>,
    /// When Backblaze ends it, for a key Airgap made.
    pub expires: Option<i64>,
}

#[derive(Serialize)]
struct Target<'a> {
    name: &'a str,
    seconds: i64,
}

#[derive(Serialize)]
struct Request<'a> {
    key: Login<'a>,
    buckets: Vec<Target<'a>>,
    label: &'a str,
}

#[derive(Deserialize)]
struct Prepared {
    made: Vec<Made>,
    reaches: Vec<String>,
}

#[derive(Deserialize)]
struct Made {
    bucket: String,
    #[serde(flatten)]
    key: Key,
    key_name: String,
    expires: i64,
}

/// The keys for one run, and what it takes to delete the made ones afterwards.
#[derive(Default)]
pub(super) struct Held {
    pub keys: Vec<DeleteKey>,
    made: Vec<Made>,
    with: Option<Secrets>,
    label: String,
}

/// How long a new key for a bucket has to work when its last file goes at `last`.
pub(super) fn seconds(keep: Keep, last: i64, now: i64) -> i64 {
    match keep {
        Keep::ThisRun => ONE_RUN,
        Keep::UntilGone => ((last - now).max(0) + ROOM).min(LONGEST),
        Keep::ForRule => LONGEST,
    }
}

fn list<'a>(buckets: impl Iterator<Item = &'a String>) -> String {
    buckets
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" and ")
}

pub(super) fn ask(needs: &BTreeMap<String, i64>, keep: Keep) -> Ask {
    let buckets = list(needs.keys());
    let after = match keep {
        Keep::ThisRun => "and deletes that again when it is done",
        Keep::UntilGone => "and keeps only that one, until the locked backups are gone",
        Keep::ForRule => {
            "and keeps only that one, until the rule is off or you choose Forget this key"
        }
    };
    fields(&format!(
        "Paste your Backblaze account's Master Application Key within three minutes. To get one, sign in at backblaze.com, open Application Keys and choose Generate New Master Application Key. It replaces an earlier master key. Airgap makes a key with it that can delete only in {buckets}, {after}. It does not keep the key you paste."
    ))
}

/// After a key somebody made for one bucket, for the buckets it does not reach.
fn ask_again(needs: &BTreeMap<String, i64>) -> Ask {
    fields(&format!(
        "That key does not reach {}. Paste one that may delete files there, or the account's Master Application Key, within three minutes. Nothing is deleted yet.",
        list(needs.keys())
    ))
}

fn fields(prompt: &str) -> Ask {
    Ask::new(prompt, &[("key_id", "keyID"), ("key", "applicationKey")])
}

fn login(typed: &Secrets) -> Res<Login<'_>> {
    Ok(Login {
        key_id: typed.get("key_id")?.expose().trim(),
        application_key: typed.get("key")?.expose().trim(),
    })
}

/// Keys for all buckets in `needs`, each with the seconds a new one has to last. Asks again only
/// after a key made for one bucket of several.
pub(super) fn collect(
    engine: &str,
    id: &str,
    mut needs: BTreeMap<String, i64>,
    keep: Keep,
    mut paste: impl FnMut(Ask) -> Res<Secrets>,
) -> Res<Held> {
    let mut held = Held {
        // Backblaze takes letters, digits and hyphens.
        label: id
            .chars()
            .map(|c| c.to_ascii_lowercase())
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(40)
            .collect(),
        ..Held::default()
    };
    let mut question = ask(&needs, keep);
    while !needs.is_empty() {
        let typed = paste(question)?;
        let buckets = needs.iter().map(|(name, seconds)| Target {
            name,
            seconds: *seconds,
        });
        let ready: Prepared = call(
            engine,
            "b2-delete-keys",
            &Request {
                key: login(&typed)?,
                buckets: buckets.collect(),
                label: &held.label,
            },
        )?;
        if ready.made.is_empty() {
            let before = needs.len();
            needs.retain(|name, _| !ready.reaches.contains(name));
            if needs.len() == before {
                return Err("This key does not reach the bucket. Nothing was deleted.".into());
            }
            let key = login(&typed)?;
            held.keys.push(DeleteKey {
                id: Zeroizing::new(key.key_id.into()),
                key: Zeroizing::new(key.application_key.into()),
                expires: None,
            });
        } else {
            held.keys.extend(ready.made.iter().map(|made| DeleteKey {
                id: Zeroizing::new(made.key.key_id.clone()),
                key: made.key.application_key.clone(),
                expires: Some(made.expires),
            }));
            held.made = ready.made;
            held.with = Some(typed);
            break;
        }
        question = ask_again(&needs);
    }
    Ok(held)
}

impl Held {
    /// Deletes the made keys at Backblaze, except those this server keeps now. Returns what a
    /// person should know when that did not work.
    pub(super) fn give_back(self, engine: &str, kept: &BTreeMap<String, i64>) -> Option<String> {
        let with = self.with.as_ref()?;
        let gone: Vec<&Made> = self
            .made
            .iter()
            .filter(|made| kept.get(&made.bucket) != Some(&made.expires))
            .collect();
        if gone.is_empty() {
            return None;
        }
        let done = login(with).and_then(|with| {
            call::<Removed>(
                engine,
                "b2-remove-keys",
                &Removal {
                    keys: gone.iter().map(|made| made.key.login()).collect(),
                    with: Some(with),
                    label: &self.label,
                    everything: false,
                },
            )
        });
        done.err().map(|_| {
            let names: Vec<_> = gone.iter().map(|made| made.key_name.as_str()).collect();
            let end = gone.iter().map(|made| made.expires).max().unwrap_or(0);
            format!(
                "Airgap could not delete {} at Backblaze. Delete it under Application Keys there, or leave it: it stops working on {}.",
                names.join(" and "),
                &crate::timefmt::iso(end)[..10]
            )
        })
    }
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod tests;
