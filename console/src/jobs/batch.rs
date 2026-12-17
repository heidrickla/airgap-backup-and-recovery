//! Saved per-system results for one invocation. Dispatch, availability and a
//! completed backup are three separate facts. Only a completion clears a miss.
use super::*;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Receipt {
    Workstation {
        host: String,
        previous: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(super) enum Point {
    Vm {
        id: String,
        finished: i64,
    },
    Engine {
        id: String,
    },
    Media {
        id: String,
    },
    Native {
        id: String,
    },
    Tree {
        id: String,
    },
    Workstation {
        id: String,
        invocation: String,
        sha256: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum State {
    Waiting,
    Running,
    Missing,
    Queued,
    Done,
    Failed,
    Unconfirmed,
}

/// PID alone can be reused, including across a restart of the backup host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(super) struct Worker {
    boot: String,
    pid: u32,
    ticks: u64,
}

impl Worker {
    pub fn current() -> Res<Self> {
        let pid = std::process::id();
        let (ticks, _) =
            Self::stat(pid).map_err(|e| format!("Cannot identify backup worker: {e}"))?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|e| format!("Cannot identify backup host boot: {e}"))?;
        Ok(Self { boot, pid, ticks })
    }

    fn stat(pid: u32) -> std::io::Result<(u64, bool)> {
        let data = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        Self::parse_stat(&data).ok_or_else(|| std::io::Error::other("invalid worker stat"))
    }

    pub(super) fn parse_stat(data: &str) -> Option<(u64, bool)> {
        let mut fields = data.rsplit_once(") ")?.1.split_whitespace();
        let dead = matches!(fields.next()?, "Z" | "X" | "x");
        Some((fields.nth(18)?.parse().ok()?, dead))
    }

    fn stopped(&self, boot: &str) -> bool {
        self.boot != boot
            || match Self::stat(self.pid) {
                Ok((ticks, dead)) => dead || ticks != self.ticks,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let Ok(pid) = i32::try_from(self.pid) else {
                        return false;
                    };
                    // A private procfs can hide a live process. Signal zero checks existence
                    // without delivering a signal, and EPERM is still evidence it exists.
                    pid > 0
                        && unsafe { libc::kill(pid, 0) } != 0
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                }
                Err(_) => false,
            }
    }

    pub fn has_stopped(&self) -> bool {
        fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|boot| self.stopped(&boot))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Entry {
    pub member: Member,
    pub state: State,
    pub missed: bool,
    pub message: String,
    pub attempt: i64,
    pub receipt: Option<Receipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<Point>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<Worker>,
}

impl Entry {
    pub fn update(&mut self, state: State, message: impl Into<String>) {
        self.state = state;
        self.message = message.into();
        if state != State::Running {
            self.worker = None;
        }
        match state {
            State::Missing => self.missed = true,
            State::Done => self.missed = false,
            _ => {}
        }
    }

    pub fn begin(&mut self, t: i64, worker: Option<&Worker>) {
        self.attempt = t;
        self.point = None;
        self.update(State::Running, "Backup started");
        self.worker = worker.cloned();
    }
    #[cfg(test)]
    pub fn queued(&mut self, receipt: Receipt) {
        self.receipt = Some(receipt);
        self.update(State::Queued, "Waiting for backup confirmation");
    }
    pub fn complete(&mut self, result: Res<String>) {
        match result {
            Ok(msg) => self.update(State::Done, msg),
            Err(e) => self.update(State::Failed, e),
        }
    }

    fn retryable(&self, scope: membership::Scope<'_>) -> bool {
        matches!(self.state, State::Missing | State::Failed)
            && self.receipt.is_none()
            && scope.current(&self.member).is_some()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Batch {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_id: String,
    pub started: i64,
    pub until: i64,
    pub scheduled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub coverage: bool,
    pub results: Vec<Entry>,
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_membership: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outstanding: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_retry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_worker: Option<Worker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<Worker>,
}

impl Batch {
    pub fn start(job: &Job, scheduled: bool, started: i64, previous: Option<&Self>) -> Self {
        Self::with_members(
            job,
            membership::Scope::exact(&job.members),
            scheduled,
            false,
            started,
            previous,
        )
    }

    pub fn with_members(
        job: &Job,
        scope: membership::Scope<'_>,
        scheduled: bool,
        coverage: bool,
        started: i64,
        previous: Option<&Self>,
    ) -> Self {
        let retain_unknown =
            coverage || (scheduled && previous.is_some_and(|b| b.in_window(started)));
        let outstanding = |r: &&Entry| {
            (r.receipt.is_some() && matches!(r.state, State::Queued | State::Failed))
                || (retain_unknown && r.state == State::Unconfirmed)
        };
        let previous_rows = || previous.into_iter().flat_map(Self::entries);
        let results = scope
            .members
            .iter()
            .map(|m| {
                let previous = previous_rows().find(|r| scope.matches(&r.member, m));
                if let Some(row) = previous.filter(outstanding) {
                    return Entry {
                        member: m.clone(),
                        ..row.clone()
                    };
                }
                let mut row = Entry {
                    member: m.clone(),
                    missed: previous.is_some_and(|r| r.missed),
                    state: State::Waiting,
                    message: "Checking availability".into(),
                    attempt: 0,
                    receipt: None,
                    point: None,
                    retry_action: None,
                    worker: None,
                };
                if m.selection.is_empty() {
                    row.update(
                        State::Missing,
                        "VM identity is unavailable. Start a new run after inventory verifies this system.",
                    );
                }
                row
            })
            .collect();
        Self {
            run_id: String::new(),
            started,
            until: started + i64::from(job.window_minutes) * 60,
            scheduled,
            coverage,
            results,
            issue: None,
            pending_membership: None,
            outstanding: previous_rows()
                .filter(outstanding)
                .filter(|row| !scope.members.iter().any(|m| scope.matches(&row.member, m)))
                .cloned()
                .collect(),
            manual_retry: None,
            manual_worker: None,
            worker: None,
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.results.iter().chain(&self.outstanding)
    }

    pub fn running(&self) -> bool {
        self.results.iter().any(|row| {
            match row.state {
                State::Waiting => self.worker.as_ref(),
                State::Running => row.worker.as_ref(),
                _ => None,
            }
            .is_some_and(|worker| !worker.has_stopped())
        })
    }

    pub fn effective_until(&self, minutes: u16) -> i64 {
        self.until
            .min(self.started.saturating_add(i64::from(minutes) * 60))
    }

    pub fn settle_stopped(&mut self) -> bool {
        if !self
            .results
            .iter()
            .any(|r| matches!(r.state, State::Waiting | State::Running))
        {
            return false;
        }
        let Ok(boot) = fs::read_to_string("/proc/sys/kernel/random/boot_id") else {
            return false;
        };
        self.settle_workers(|worker| worker.stopped(&boot))
    }

    pub(super) fn settle_workers(&mut self, mut stopped: impl FnMut(&Worker) -> bool) -> bool {
        let initial_stopped = self.worker.as_ref().is_some_and(&mut stopped);
        let mut changed = false;
        for row in &mut self.results {
            if row.state == State::Waiting && initial_stopped {
                row.update(
                    State::Failed,
                    "The job stopped before it started this member.",
                );
                changed = true;
            } else if row.state == State::Running && row.worker.as_ref().is_some_and(&mut stopped) {
                if let Some(Receipt::Workstation {
                    request: Some(_), ..
                }) = &row.receipt
                {
                    row.update(State::Queued, "The worker stopped after reserving a workstation request. Waiting for its receipt.");
                } else {
                    row.update(
                        State::Unconfirmed,
                        "The worker stopped without a result. Check the job log and recovery points.",
                    );
                }
                changed = true;
            }
        }
        changed
    }

    pub fn in_window(&self, t: i64) -> bool {
        self.started <= t && t < self.until
    }

    pub fn queued(&self) -> bool {
        self.entries().any(|e| e.state == State::Queued)
    }

    pub fn awaiting_membership(&self, t: i64) -> bool {
        self.in_window(t)
            && (self.pending_membership.is_some()
                || self
                    .results
                    .iter()
                    .any(|e| e.state == State::Missing && !e.member.selection.is_empty()))
    }

    pub fn due(&self, t: i64) -> bool {
        self.queued() || (!self.coverage && self.awaiting_membership(t))
    }

    pub fn eligible(&self, scope: membership::Scope<'_>, retry: bool, t: i64) -> Vec<usize> {
        if self.pending_membership.is_some() || (retry && (self.coverage || !self.in_window(t))) {
            return vec![];
        }
        self.results
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                if retry {
                    e.state == State::Missing && e.retryable(scope)
                } else {
                    e.state == State::Waiting
                }
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn retry_members(&self, scope: membership::Scope<'_>) -> Vec<usize> {
        if self.pending_membership.is_some() {
            return vec![];
        }
        self.results
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.retryable(scope).then_some(i))
            .collect()
    }

    pub fn retry_token(&self) -> String {
        digest(&json!(self))
    }

    pub fn reviewed(&self, scope: membership::Scope<'_>, run: &str, members: &[usize]) -> Res<()> {
        if run != self.retry_token() {
            return Err("The backup run changed. Review the latest result before retrying.".into());
        }
        let eligible = self.retry_members(scope);
        let selections: BTreeSet<_> = members.iter().copied().collect();
        if selections.is_empty()
            || selections.len() != members.len()
            || selections.iter().any(|i| !eligible.contains(i))
        {
            return Err("Choose eligible missing or failed systems from this run.".into());
        }
        Ok(())
    }

    pub fn ok(&self) -> bool {
        self.issue.is_none()
            && !self.results.is_empty()
            && self.results.iter().all(|e| e.state == State::Done)
    }

    pub fn document(&self, t: i64) -> Res<Value> {
        let mut doc = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let count = |state| self.results.iter().filter(|e| e.state == state).count();
        let missing = self
            .results
            .iter()
            .filter(|e| e.missed)
            .map(|e| e.member.name.as_str())
            .collect::<Vec<_>>();
        let complete = count(State::Done);
        let failed = count(State::Failed);
        let unconfirmed = count(State::Unconfirmed);
        let queued = count(State::Queued);
        let mut message = format!("{} of {} systems backed up.", complete, self.results.len());
        if !missing.is_empty() {
            message.push_str(&format!(" Missing from backup: {}.", missing.join(", ")));
        }
        if failed > 0 {
            message.push_str(&format!(" {failed} failed."));
        }
        if queued > 0 {
            message.push_str(&format!(" {queued} awaiting confirmation."));
        }
        if unconfirmed > 0 {
            message.push_str(&format!(" {unconfirmed} with unknown outcomes."));
        }
        if let Some(issue) = &self.issue {
            message.push(' ');
            message.push_str(issue)
        }
        doc["time"] = json!(t);
        doc["ok"] = json!(self.ok());
        doc["partial"] =
            json!(complete > 0 && (failed > 0 || unconfirmed > 0 || !missing.is_empty()));
        doc["missing"] = json!(missing);
        doc["completed"] = json!(complete);
        doc["submitted"] = json!(queued > 0);
        doc["unconfirmed"] = json!(unconfirmed);
        doc["message"] = json!(message);
        Ok(doc)
    }

    pub fn alerts(
        &self,
        id: &str,
        job: &Job,
        scope: membership::Scope<'_>,
    ) -> Vec<crate::model::Alert> {
        let mut alerts = Vec::new();
        for e in self.entries().filter(|e| {
            (e.missed || matches!(e.state, State::Failed | State::Unconfirmed))
                && scope
                    .members
                    .iter()
                    .any(|member| scope.matches(&e.member, member))
        }) {
            let name = &e.member.name;
            let title = if e.state == State::Unconfirmed {
                format!("Backup outcome unknown for {name} · {}", job.name)
            } else if e.missed {
                format!("{name} missing from backup · {}", job.name)
            } else {
                format!("Backup failed for {name} · {}", job.name)
            };
            let detail = if e.state == State::Missing && !e.member.selection.is_empty() {
                format!(
                    "{} · Backup window ends {}",
                    e.message,
                    crate::timefmt::iso(self.until)
                )
            } else {
                e.message.clone()
            };
            alerts.push(crate::model::Alert {
                level: "bad".into(),
                title,
                detail,
                time: Some(self.started),
                key: format!("job-member:{id}:{}:{}", e.member.source, e.member.object),
            })
        }
        if let Some(issue) = &self.issue {
            alerts.push(crate::model::Alert {
                level: "bad".into(),
                title: format!("{} needs attention", job.name),
                detail: issue.clone(),
                time: Some(self.started),
                key: format!("job-issue:{id}"),
            })
        }
        alerts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_pid_or_boot_is_not_the_original_worker() {
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        let worker = Worker::current().unwrap();
        assert!(!worker.stopped(&boot));
        assert!(worker.stopped("other boot"));
        let mut reused = worker;
        reused.ticks += 1;
        assert!(reused.stopped(&boot));
        let zombie = format!("1 (backup) job) Z {} 1000", "0 ".repeat(18));
        assert_eq!(Worker::parse_stat(&zombie), Some((1000, true)));
        assert_eq!(Worker::parse_stat("1 broken"), None);
    }
}
