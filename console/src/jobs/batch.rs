//! Saved per-system results for one invocation. Dispatch, availability and a
//! completed backup are three separate facts. Only a completion clears a miss.
use super::*;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Receipt {
    Workstation { host: String, previous: Vec<String> },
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
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Entry {
    pub member: Member,
    pub state: State,
    pub missed: bool,
    pub message: String,
    pub attempt: i64,
    pub receipt: Option<Receipt>,
}

impl Entry {
    pub fn update(&mut self, state: State, message: impl Into<String>) {
        self.state = state;
        self.message = message.into();
        if state != State::Queued {
            self.receipt = None;
        }
        match state {
            State::Missing => self.missed = true,
            State::Done => self.missed = false,
            _ => {}
        }
    }

    pub fn begin(&mut self, t: i64) {
        self.attempt = t;
        self.update(State::Running, "Backup started");
    }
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
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Batch {
    pub started: i64,
    pub until: i64,
    pub scheduled: bool,
    pub results: Vec<Entry>,
    pub issue: Option<String>,
}

impl Batch {
    pub fn start(job: &Job, scheduled: bool, started: i64, previous: Option<&Self>) -> Self {
        let results = job
            .members
            .iter()
            .map(|m| Entry {
                member: m.clone(),
                missed: previous
                    .is_some_and(|b| b.results.iter().any(|r| r.member == *m && r.missed)),
                state: State::Waiting,
                message: "Checking availability".into(),
                attempt: 0,
                receipt: None,
            })
            .collect();
        Self {
            started,
            until: started + i64::from(job.window_minutes) * 60,
            scheduled,
            results,
            issue: None,
        }
    }

    pub fn in_window(&self, t: i64) -> bool {
        self.started <= t && t < self.until
    }

    pub fn due(&self, t: i64) -> bool {
        self.results
            .iter()
            .any(|e| e.state == State::Queued || (e.state == State::Missing && self.in_window(t)))
    }

    pub fn eligible(&self, job: &Job, retry: bool, t: i64) -> Vec<usize> {
        if retry && !self.in_window(t) {
            return vec![];
        }
        self.results
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                if retry {
                    e.state == State::Missing && job.members.contains(&e.member)
                } else {
                    e.state == State::Waiting
                }
            })
            .map(|(i, _)| i)
            .collect()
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
        if let Some(issue) = &self.issue {
            message.push(' ');
            message.push_str(issue)
        }
        doc["time"] = json!(t);
        doc["ok"] = json!(self.ok());
        doc["partial"] = json!(complete > 0 && (failed > 0 || !missing.is_empty()));
        doc["missing"] = json!(missing);
        doc["completed"] = json!(complete);
        doc["submitted"] = json!(queued > 0);
        doc["message"] = json!(message);
        Ok(doc)
    }

    pub fn alerts(&self, id: &str, job: &Job) -> Vec<crate::model::Alert> {
        let mut alerts = Vec::new();
        for e in self
            .results
            .iter()
            .filter(|e| (e.missed || e.state == State::Failed) && job.members.contains(&e.member))
        {
            let name = &e.member.name;
            let title = if e.missed {
                format!("{name} missing from backup · {}", job.name)
            } else {
                format!("Backup failed for {name} · {}", job.name)
            };
            let detail = if e.state == State::Missing {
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
