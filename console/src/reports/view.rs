use super::*;
use serde_json::{Value, json};
use std::fmt::Write;

const PAGE_ROWS: usize = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    #[default]
    Overview,
    Jobs,
    Coverage,
    Repositories,
    Forests,
    Replicas,
    Changes,
}

impl Kind {
    fn title(self) -> &'static str {
        match self {
            Self::Overview => "Backup operations overview",
            Self::Jobs => "Job performance",
            Self::Coverage => "Workload protection",
            Self::Repositories => "Repository capacity",
            Self::Forests => "Active Directory forest protection",
            Self::Replicas => "Replica evidence",
            Self::Changes => "Changes and audit",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    #[default]
    All,
    Attention,
    Succeeded,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Basis {
    #[default]
    All,
    ProtectionJob,
    Service,
    Engine,
    EngineOffsite,
}

impl Basis {
    fn matches(self, source: &str) -> bool {
        match self {
            Self::All => true,
            Self::ProtectionJob => source == "protection_job",
            Self::Service => source == "service",
            Self::Engine => source == "engine",
            Self::EngineOffsite => source == "engine_offsite",
        }
    }
}

fn default_days() -> u16 {
    30
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filter {
    #[serde(default)]
    pub(crate) kind: Kind,
    #[serde(default = "default_days")]
    pub(crate) days: u16,
    #[serde(default)]
    state: State,
    #[serde(default)]
    basis: Basis,
    #[serde(default)]
    q: String,
    #[serde(default)]
    detail: String,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            kind: Kind::Overview,
            days: default_days(),
            state: State::All,
            basis: Basis::All,
            q: String::new(),
            detail: String::new(),
        }
    }
}

impl Filter {
    pub(crate) fn validate(&self) -> Res<()> {
        if !matches!(self.days, 7 | 30 | 90 | 180)
            || self.q.len() > 128
            || self.q.chars().any(char::is_control)
            || (!self.detail.is_empty() && !source::key_ok(&self.detail))
            || (self.kind != Kind::Jobs && self.basis != Basis::All)
        {
            return Err("Invalid report filter.".into());
        }
        Ok(())
    }

    pub(super) fn validate_schedule(&self) -> Res<()> {
        self.validate()?;
        if !self.q.trim().is_empty() {
            return Err("Use the status, job source or a drilldown for scheduled reports. Clear free-text search.".into());
        }
        Ok(())
    }

    fn matches_text(&self, columns: &[&str]) -> bool {
        let q = self.q.trim().to_lowercase();
        q.is_empty() || columns.iter().any(|s| s.to_lowercase().contains(&q))
    }

    fn matches_outcome(&self, state: Outcome) -> bool {
        self.matches_status(state.name())
    }

    fn matches_status(&self, status: &str) -> bool {
        match self.state {
            State::All => true,
            State::Attention => matches!(
                status,
                "failed"
                    | "partial"
                    | "skipped"
                    | "overdue"
                    | "missing"
                    | "backup_gap"
                    | "replica_interrupted"
                    | "replica_missing"
                    | "retention_gap"
                    | "low_space"
                    | "refused"
            ),
            State::Succeeded => {
                matches!(status, "succeeded" | "current" | "compliant" | "available")
            }
            State::Unknown => matches!(
                status,
                "unknown"
                    | "not_observed"
                    | "evidence_unknown"
                    | "inventory_unknown"
                    | "replica_unverified"
                    | "replica_pending"
            ),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Report {
    pub(crate) title: String,
    pub(crate) filter: Filter,
    pub(crate) generated: i64,
    pub(crate) from: i64,
    pub(crate) observed: Option<i64>,
    pub(crate) first_observed: Option<i64>,
    pub(crate) notes: Vec<String>,
    cards: Vec<Card>,
    chart: Option<Chart>,
    tables: Vec<Table>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Chart {
    title: String,
    format: Format,
    ceiling: Option<f64>,
    points: Vec<(i64, Option<f64>)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Card {
    label: String,
    value: Value,
    format: Format,
    detail: String,
    link: Option<Link>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Table {
    key: String,
    title: String,
    caption: String,
    columns: Vec<Column>,
    rows: Vec<Row>,
    total: usize,
    page: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Column {
    label: String,
    format: Format,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Format {
    Text,
    Status,
    Time,
    Days,
    Duration,
    Bytes,
    Rate,
    PerDay,
    Growth,
    Percent,
    Number,
    Bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Row {
    cells: Vec<Value>,
    link: Option<Link>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Link {
    kind: Kind,
    detail: String,
    label: String,
}

impl Link {
    fn new(kind: Kind, detail: &str, label: &str) -> Self {
        Self {
            kind,
            detail: detail.into(),
            label: label.into(),
        }
    }
}

impl Row {
    fn new(cells: Value) -> Self {
        Self {
            cells: cells.as_array().expect("report row is an array").clone(),
            link: None,
        }
    }

    fn with_link(mut self, link: Link) -> Self {
        self.link = Some(link);
        self
    }
}

impl Table {
    fn new(
        key: &str,
        title: &str,
        caption: &str,
        columns: &[(&str, Format)],
        rows: Vec<Row>,
    ) -> Self {
        debug_assert!(rows.iter().all(|row| row.cells.len() == columns.len()));
        Self {
            key: key.into(),
            title: title.into(),
            caption: caption.into(),
            columns: columns
                .iter()
                .map(|(label, format)| Column {
                    label: (*label).into(),
                    format: *format,
                })
                .collect(),
            total: rows.len(),
            page: 0,
            rows,
        }
    }
}

impl Report {
    pub(super) fn build(ledger: &Ledger, filter: Filter, t: i64) -> Self {
        let from = (t.div_euclid(DAY) - i64::from(filter.days) + 1) * DAY;
        let mut notes = Vec::new();
        let observed = (ledger.latest.at > 0).then_some(ledger.latest.at);
        if let Some(at) = observed {
            if !current_at(at, t) {
                notes.push("The last collection is stale. Current job and protection state is unavailable.".into());
            }
            if ledger.latest.incomplete {
                notes.push(
                    "The inventory exceeded a reporting row limit. Coverage totals are partial."
                        .into(),
                );
            }
            if ledger
                .latest
                .inventory_at
                .is_none_or(|inventory| !current_at(inventory, t))
            {
                notes.push("The working backup inventory is stale or unavailable. Point timestamps show the last observation.".into());
            }
        } else {
            notes.push(
                "Report history starts after the first successful Inventory collection.".into(),
            );
        }
        notes.extend(ledger.limits_reached.iter().cloned());
        let mut report = Self {
            title: filter.kind.title().into(),
            filter,
            generated: t,
            from,
            observed,
            first_observed: (ledger.first > 0).then_some(ledger.first),
            notes,
            cards: vec![],
            chart: None,
            tables: vec![],
        };
        match report.filter.kind {
            Kind::Overview => report.overview(ledger),
            Kind::Jobs => report.jobs(ledger),
            Kind::Coverage => report.coverage(ledger),
            Kind::Repositories => report.repositories(ledger),
            Kind::Forests => report.forests(ledger),
            Kind::Replicas => report.replicas(ledger),
            Kind::Changes => report.changes(ledger),
        }
        report
    }

    pub(crate) fn window(mut self, section: &str, page: usize) -> Self {
        for table in &mut self.tables {
            table.page = if table.key == section {
                page.min(table.total.saturating_sub(1) / PAGE_ROWS)
            } else {
                0
            };
            table.rows = table
                .rows
                .drain(..)
                .skip(table.page * PAGE_ROWS)
                .take(PAGE_ROWS)
                .collect();
        }
        self
    }

    pub(crate) fn printable(mut self) -> Self {
        const PRINT_LIMIT: usize = 1_000;
        let mut limited = false;
        for table in &mut self.tables {
            if table.rows.len() > PRINT_LIMIT {
                limited = true;
                table.rows.truncate(PRINT_LIMIT);
            }
        }
        if limited {
            self.notes.push("Print shows up to 1,000 rows per table. Download CSV for the complete filtered rows.".into());
        }
        self
    }

    fn card(
        &mut self,
        label: &str,
        value: Value,
        format: Format,
        detail: &str,
        link: Option<Link>,
    ) {
        self.cards.push(Card {
            label: label.into(),
            value,
            format,
            detail: detail.into(),
            link,
        });
    }

    fn overview(&mut self, ledger: &Ledger) {
        let observation = &ledger.latest;
        let open = observation
            .workloads
            .iter()
            .filter(|row| has_gap(self.workload_status(row, observation)))
            .count();
        self.card(
            "Workloads with a protection gap",
            json!(self.workload_scope_current(observation).then_some(open)),
            Format::Number,
            "Overdue, missing or short of retained recovery points.",
            Some(Link::new(Kind::Coverage, "", "Open workload protection")),
        );
        self.card(
            "Workloads with unknown coverage",
            json!(
                (self.observed.is_some() && !observation.workloads.is_empty()).then(|| observation
                    .workloads
                    .iter()
                    .filter(|row| is_unknown(self.workload_status(row, observation)))
                    .count())
            ),
            Format::Number,
            "Review stale discovery and missing recovery evidence.",
            Some(Link::new(Kind::Coverage, "", "Open workload protection")),
        );
        let low_space = observation
            .repos
            .iter()
            .filter(|row| repo_status(row, self.generated) == "low_space")
            .count();
        self.card(
            "Volumes short of writable headroom",
            json!(
                (observation.storage_evidence && current_at(observation.at, self.generated))
                    .then_some(low_space)
            ),
            Format::Number,
            "Check available space and writers in Repository capacity.",
            Some(Link::new(
                Kind::Repositories,
                "",
                "Open repository capacity",
            )),
        );
        let forest_gap = observation
            .forests
            .iter()
            .filter(|row| self.forest_status(row, observation) == "backup_gap")
            .count();
        self.card(
            "Forests with backup gaps",
            json!(
                (current_at(observation.at, self.generated) && observation.forest_evidence)
                    .then_some(forest_gap)
            ),
            Format::Number,
            "Backup posture for mapped controllers.",
            Some(Link::new(Kind::Forests, "", "Open forest protection")),
        );
        self.card(
            "Forests with unknown protection",
            json!(observation.forest_evidence.then(|| {
                observation
                    .forests
                    .iter()
                    .filter(|row| {
                        matches!(
                            self.forest_status(row, observation),
                            "inventory_unknown" | "evidence_unknown"
                        )
                    })
                    .count()
            })),
            Format::Number,
            "Review discovery, identity mapping and controller backup evidence.",
            Some(Link::new(Kind::Forests, "", "Open forest protection")),
        );
        let replica_attention = observation
            .replicas
            .iter()
            .filter(|row| self.replica_status(row, observation) != "replica_unverified")
            .count();
        self.card(
            "Replica plans with observed gaps",
            json!(
                (observation.replica_evidence && current_at(observation.at, self.generated))
                    .then_some(replica_attention)
            ),
            Format::Number,
            "Review missing or aging copies, interrupted operations and unavailable catalogs.",
            Some(Link::new(Kind::Replicas, "", "Open replica evidence")),
        );
        if self.observed.is_some() && !observation.workload_evidence {
            self.notes
                .push("The workload source or repository evidence is incomplete.".into());
        }
        let mut issues: Vec<_> = observation
            .workloads
            .iter()
            .filter_map(|row| {
                self.matching_workload_status(row, observation)
                    .filter(|status| *status != "current")
                    .map(|status| (row, status))
            })
            .collect();
        issues.sort_by_key(|(row, status)| (!has_gap(status), row.name.to_lowercase()));
        let rows = issues
            .into_iter()
            .map(|(row, status)| {
                Row::new(json!([
                    row.name,
                    row.source,
                    status,
                    row.latest,
                    recommendation(row, status)
                ]))
                .with_link(Link::new(Kind::Coverage, &row.id, "Workload detail"))
            })
            .collect();
        self.tables.push(Table::new(
            "issues",
            "Protection follow-up",
            "Latest inventory. Select a workload to see policy, jobs and evidence.",
            &[
                ("Workload", Format::Text),
                ("Source", Format::Text),
                ("Status", Format::Status),
                ("Latest point", Format::Time),
                ("Next step", Format::Text),
            ],
            rows,
        ));
        let rows = self
            .sessions(ledger)
            .into_iter()
            .filter(|r| r.reported_outcome() != Outcome::Succeeded)
            .map(|r| {
                Row::new(json!([
                    r.job,
                    r.source,
                    r.began,
                    r.reported_outcome().name(),
                    r.missed,
                    r.pending
                ]))
                .with_link(Link::new(Kind::Jobs, &r.id, "Session detail"))
            })
            .collect();
        self.tables.push(Table::new("failures", "Sessions requiring follow-up",
            "Observed service, backup and copy records in the selected window. Different evidence sources can describe the same operation.",
            &[("Job", Format::Text), ("Evidence", Format::Text), ("Started", Format::Time), ("Outcome", Format::Status),
                ("Missed members", Format::Number), ("Pending offsite objects", Format::Number)], rows));
    }

    fn sessions<'a>(&self, ledger: &'a Ledger) -> Vec<&'a Session> {
        let mut sessions: Vec<_> = ledger
            .sessions
            .values()
            .filter(|r| {
                (self.from..=self.generated).contains(&r.began)
                    && self.filter.basis.matches(&r.source)
                    && self.filter.matches_outcome(r.reported_outcome())
                    && self.filter.matches_text(&[&r.job, &r.source])
                    && (self.filter.detail.is_empty()
                        || self.filter.detail == r.job_id
                        || self.filter.detail == r.id)
            })
            .collect();
        sessions.sort_by(|a, b| b.began.cmp(&a.began).then_with(|| a.id.cmp(&b.id)));
        sessions
    }

    fn jobs(&mut self, ledger: &Ledger) {
        let settings_current =
            current_at(ledger.latest.at, self.generated) && ledger.latest.job_evidence;
        if self.observed.is_some() && !ledger.latest.job_evidence {
            self.notes.push("The current job catalog could not be read. Session history may still be available.".into());
        }
        self.notes.push("Success rates use known outcomes within each evidence source. Partial sessions count as non-success. Observed skips are shown separately. Unobserved triggers cannot establish a missed session.".into());
        let sessions = self.sessions(ledger);
        let mut sums = BTreeMap::<(&str, &str), Metrics>::new();
        let mut weeks = BTreeMap::<(i64, &str), Metrics>::new();
        for row in &sessions {
            sums.entry((&row.job_id, &row.source))
                .or_default()
                .push(row);
            weeks
                .entry((monday(row.began), &row.source))
                .or_default()
                .push(row);
        }
        let mut rollups: Vec<_> = sums.into_iter().collect();
        rollups.sort_by(|a, b| {
            a.1.latest
                .map(|r| r.job.to_lowercase())
                .cmp(&b.1.latest.map(|r| r.job.to_lowercase()))
                .then_with(|| a.0.cmp(&b.0))
        });
        let rows = rollups
            .into_iter()
            .map(|((job, source), m)| {
                let label = m.latest.map(|row| row.job.as_str()).unwrap_or("Job");
                Row::new(json!([
                    label,
                    source,
                    m.good,
                    m.failed,
                    m.partial,
                    m.unknown,
                    m.rate(),
                    m.average(),
                    m.p95(),
                    m.bytes,
                    m.throughput(),
                    m.latest.map(|row| row.began),
                    m.skipped,
                    m.missed,
                ]))
                .with_link(Link::new(Kind::Jobs, job, "Job detail"))
            })
            .collect();
        self.tables.push(Table::new("job_metrics", "Observed performance by job",
            "Stored bytes means bytes recorded by the engine or uploaded by the selected offsite copy. Throughput uses only engine sessions with a recorded duration and complete read-byte evidence.",
            &[("Job", Format::Text), ("Evidence", Format::Text), ("Succeeded", Format::Number), ("Failed", Format::Number),
                ("Partial", Format::Number), ("Unknown", Format::Number), ("Success rate", Format::Percent),
                ("Mean duration", Format::Duration), ("95th percentile duration", Format::Duration),
                ("Stored or uploaded bytes", Format::Bytes), ("Measured read throughput", Format::Rate),
                ("Latest run", Format::Time), ("Skipped", Format::Number), ("Missed members", Format::Number)], rows));
        let catalog = ledger
            .latest
            .jobs
            .iter()
            .filter(|row| {
                (self.filter.detail.is_empty() || row.id == self.filter.detail)
                    && self.filter.matches_text(&[&row.name, &row.kind])
                    && self.filter.state == State::All
                    && self.filter.basis == Basis::All
            })
            .map(|row| {
                Row::new(json!([
                    row.name,
                    row.kind,
                    settings_current.then_some(row.enabled).flatten(),
                    settings_current.then_some(row.active).flatten(),
                    settings_current.then_some(row.running).flatten(),
                    settings_current.then_some(row.next.as_deref()).flatten(),
                    settings_current.then_some(row.members).flatten()
                ]))
                .with_link(Link::new(Kind::Jobs, &row.id, "Job detail"))
            })
            .collect();
        if self.filter.detail.is_empty() {
            self.tables.push(Table::new(
                "job_catalog",
                "Current job settings",
                "Timer and membership state from the latest inventory.",
                &[
                    ("Job", Format::Text),
                    ("Kind", Format::Text),
                    ("Timer enabled", Format::Bool),
                    ("Timer active", Format::Bool),
                    ("Running", Format::Bool),
                    ("Next trigger", Format::Text),
                    ("Assigned members", Format::Number),
                ],
                catalog,
            ));
        } else if let Some(job) = ledger
            .latest
            .jobs
            .iter()
            .find(|row| row.id == self.filter.detail)
        {
            self.title = format!("{} job detail", job.name);
            let current =
                current_at(ledger.latest.at, self.generated) && ledger.latest.job_evidence;
            self.card(
                "Next trigger",
                json!(current.then_some(job.next.as_deref()).flatten()),
                Format::Text,
                "From the latest Inventory collection.",
                None,
            );
            self.card(
                "Assigned members",
                json!(current.then_some(job.members).flatten()),
                Format::Number,
                "Effective membership when available.",
                None,
            );
            self.card(
                "Timer enabled",
                json!(current.then_some(job.enabled).flatten()),
                Format::Bool,
                "Current job configuration.",
                None,
            );
        }
        let evidence: BTreeSet<_> = sessions.iter().map(|row| row.source.as_str()).collect();
        if evidence.len() == 1 && weeks.len() > 1 {
            self.chart = Some(Chart {
                title: "Weekly observed success rate".into(),
                format: Format::Percent,
                ceiling: Some(100.0),
                points: weeks
                    .iter()
                    .map(|((at, _), row)| (*at, row.rate()))
                    .collect(),
            });
        }
        let trend = weeks
            .into_iter()
            .rev()
            .map(|((week, source), m)| {
                Row::new(json!([
                    week,
                    source,
                    m.good,
                    m.failed,
                    m.partial,
                    m.unknown,
                    m.rate(),
                    m.average(),
                    m.skipped,
                    m.missed,
                ]))
            })
            .collect();
        self.tables.push(Table::new(
            "job_trend",
            "Weekly job trends",
            "Weeks start Monday in UTC. The first and last weeks can be partial.",
            &[
                ("Week beginning", Format::Time),
                ("Evidence", Format::Text),
                ("Succeeded", Format::Number),
                ("Failed", Format::Number),
                ("Partial", Format::Number),
                ("Unknown", Format::Number),
                ("Success rate", Format::Percent),
                ("Mean duration", Format::Duration),
                ("Skipped", Format::Number),
                ("Missed members", Format::Number),
            ],
            trend,
        ));
        let rows = sessions
            .iter()
            .map(|r| {
                let rate = r
                    .read
                    .zip(r.duration.filter(|duration| *duration > 0.0))
                    .map(|(read, duration)| read as f64 / duration);
                Row::new(json!([
                    r.job,
                    r.source,
                    r.began,
                    r.reported_outcome().name(),
                    r.scheduled,
                    r.duration,
                    r.read,
                    r.stored,
                    rate,
                    r.missed,
                    r.unconfirmed,
                    r.pending,
                ]))
                .with_link(Link::new(Kind::Jobs, &r.id, "Session detail"))
            })
            .collect();
        self.tables.push(Table::new(
            "sessions",
            "Completed session records",
            "Select a session for its known workload results.",
            &[
                ("Job", Format::Text),
                ("Evidence", Format::Text),
                ("Started", Format::Time),
                ("Outcome", Format::Status),
                ("Scheduled", Format::Bool),
                ("Duration", Format::Duration),
                ("Read bytes", Format::Bytes),
                ("Stored or uploaded bytes", Format::Bytes),
                ("Measured read throughput", Format::Rate),
                ("Missed members", Format::Number),
                ("Unconfirmed members", Format::Number),
                ("Pending offsite objects", Format::Number),
            ],
            rows,
        ));
        if let Some(r) = sessions.iter().find(|row| row.id == self.filter.detail) {
            self.title = format!("{} session detail", r.job);
            let caption = if r.members_omitted > 0 {
                format!(
                    "{} additional workload results exceeded the per-session detail limit.",
                    r.members_omitted
                )
            } else {
                "Source-recorded member results when available.".into()
            };
            let member_rows = r
                .members
                .iter()
                .map(|m| Row::new(json!([m.name, m.outcome])))
                .collect();
            self.tables.insert(
                0,
                Table::new(
                    "members",
                    "Session members",
                    &caption,
                    &[("Workload", Format::Text), ("Outcome", Format::Status)],
                    member_rows,
                ),
            );
        }
    }

    fn workload_scope_current(&self, observed: &Observation) -> bool {
        observed.workload_evidence
            && current_at(observed.at, self.generated)
            && observed
                .inventory_at
                .is_some_and(|at| current_at(at, self.generated))
    }

    fn workload_status<'a>(&self, row: &'a Workload, observed: &Observation) -> &'a str {
        if !current_at(observed.at, self.generated)
            || observed
                .inventory_at
                .is_none_or(|at| !current_at(at, self.generated))
            || row
                .source_valid_until
                .is_some_and(|until| until < self.generated)
            || (row.platform == "cloud"
                && row.latest.is_some()
                && row
                    .provider_checked_at
                    .is_none_or(|at| !(0..=DAY).contains(&(self.generated - at))))
        {
            return "unknown";
        }
        if row.status == "current"
            && let Some((point, hours)) = row.latest.zip(row.max_age_hours)
            && self.generated.saturating_sub(point)
                > i64::try_from(hours)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(3_600)
        {
            return if self.workload_scope_current(observed) {
                "overdue"
            } else {
                "unknown"
            };
        }
        workload_display_status(row)
    }

    fn matching_workload_status<'a>(
        &self,
        row: &'a Workload,
        observed: &Observation,
    ) -> Option<&'a str> {
        let status = self.workload_status(row, observed);
        ((self.filter.detail.is_empty() || self.filter.detail == row.id)
            && self.filter.matches_status(status)
            && (self
                .filter
                .matches_text(&[&row.name, &row.source, &row.platform])
                || row.jobs.iter().any(|job| self.filter.matches_text(&[job]))))
        .then_some(status)
    }

    fn coverage(&mut self, ledger: &Ledger) {
        let samples = &ledger.coverage;
        let observation = &ledger.latest;
        if self.observed.is_some() && !self.workload_scope_current(observation) {
            self.notes.push(
                "Current workload coverage is incomplete or unavailable. Counts cover only matching rows."
                    .into(),
            );
        }
        let mut workloads: Vec<_> = observation
            .workloads
            .iter()
            .filter_map(|row| {
                self.matching_workload_status(row, observation)
                    .map(|status| (row, status))
            })
            .collect();
        workloads.sort_by_key(|(row, status)| {
            (
                !has_gap(status),
                !is_unknown(status),
                row.name.to_lowercase(),
            )
        });
        if let Some((workload, _)) = workloads.first().filter(|_| !self.filter.detail.is_empty()) {
            self.title = format!("{} protection detail", workload.name);
            let (age_label, retained_label, point_title, point_detail, latest_label) = if workload
                .configuration_only
            {
                (
                    "Configuration bundle age objective",
                    "Retained configuration bundles",
                    "Configuration bundle evidence",
                    "The bundle contains workload configuration and CSI snapshot references. Check the CSI provider for volume availability and retention.",
                    "Latest bundle",
                )
            } else {
                (
                    "Recovery point age objective",
                    "Retained qualifying points",
                    "Recovery evidence",
                    "Boot results describe the available point check. Application recovery requires its own exercise evidence.",
                    "Latest point",
                )
            };
            self.card(
                age_label,
                json!(workload.max_age_hours),
                Format::Number,
                "Hours permitted by the applicable workload policy.",
                None,
            );
            self.card(
                "Retention objective",
                json!(workload.retention_days),
                Format::Days,
                if workload.configuration_only {
                    "Volume history objective. The CSI provider retains the volume data."
                } else {
                    "Age of the oldest qualifying point, evaluated against the policy."
                },
                None,
            );
            self.card(
                retained_label,
                json!(workload.retained),
                Format::Number,
                "Count from the last collected recovery index.",
                None,
            );
            self.tables.push(Table::new(
                "point_evidence",
                point_title,
                point_detail,
                &[
                    (latest_label, Format::Time),
                    (
                        if workload.configuration_only {
                            "Bundle ID"
                        } else {
                            "Recovery point"
                        },
                        Format::Text,
                    ),
                    ("Boot check", Format::Status),
                    ("Retention met", Format::Bool),
                    ("Domain controller", Format::Bool),
                ],
                vec![Row::new(json!([
                    workload.latest,
                    workload.point,
                    workload.boot_check,
                    workload.retention_met,
                    workload.controller.then_some(true)
                ]))],
            ));
            self.tables
                .push(self.posture_changes(ledger, "workload_protection", &workload.id));
            if !workload.job_ids.is_empty() {
                let rows = observation
                    .jobs
                    .iter()
                    .filter(|job| workload.job_ids.contains(&job.id))
                    .map(|job| {
                        Row::new(json!([job.name, job.kind])).with_link(Link::new(
                            Kind::Jobs,
                            &job.id,
                            "Job detail",
                        ))
                    })
                    .collect();
                self.tables.push(Table::new(
                    "assigned_jobs",
                    "Assigned protection jobs",
                    "Effective membership observed for this workload identity.",
                    &[("Job", Format::Text), ("Kind", Format::Text)],
                    rows,
                ));
            }
        }
        let rows = workloads
            .iter()
            .map(|(row, status)| {
                Row::new(json!([
                    row.name,
                    row.source,
                    if row.configuration_only {
                        "Kubernetes projection"
                    } else {
                        &row.platform
                    },
                    status,
                    row.latest,
                    (!is_unknown(status)).then_some(row.retention_met).flatten(),
                    current_at(observation.at, self.generated).then_some(row.automatic),
                    row.jobs.join(", "),
                    recommendation(row, status)
                ]))
                .with_link(Link::new(Kind::Coverage, &row.id, "Workload detail"))
            })
            .collect();
        self.tables.push(Table::new("workloads", "Workloads and policy gaps",
            "Age and retention come from matching committed recovery evidence. Automatic job membership does not prove the last session ran.",
            &[("Workload", Format::Text), ("Source", Format::Text), ("Platform", Format::Text), ("Status", Format::Status),
                ("Latest point", Format::Time), ("Retention met", Format::Bool), ("Automatic job active", Format::Bool),
                ("Assigned jobs", Format::Text), ("Next step", Format::Text)], rows));
        if self.filter.detail.is_empty() {
            let counts_available = self.observed.is_some();
            let current = workloads
                .iter()
                .filter(|(_, status)| *status == "current")
                .count();
            let gaps = workloads
                .iter()
                .filter(|(_, status)| has_gap(status))
                .count();
            let unknown = workloads
                .iter()
                .filter(|(_, status)| is_unknown(status))
                .count();
            self.card(
                "Current",
                json!(counts_available.then_some(current)),
                Format::Number,
                "Matching workloads with current points and no known retention gap.",
                None,
            );
            self.card(
                "Known gaps",
                json!(counts_available.then_some(gaps)),
                Format::Number,
                "Review overdue, missing or insufficiently retained points.",
                None,
            );
            self.card(
                "Unknown",
                json!(counts_available.then_some(unknown)),
                Format::Number,
                "Check for stale inventory, missing policy or unverified evidence.",
                None,
            );
            let subset = self.filter.state != State::All || !self.filter.q.trim().is_empty();
            let caption = if subset {
                "Site-wide scope regardless of the workload filter. Unknown counts are shown separately. Days without a collection are absent."
            } else {
                "One observed snapshot per UTC day. Unknown counts are shown separately. Days without a collection are absent."
            };
            let eligible: Vec<_> = samples
                .values()
                .filter(|s| s.at >= self.from && s.at <= self.generated)
                .collect();
            let measured = eligible.iter().filter(|s| s.evidence).count();
            if eligible.len() > 1 {
                self.chart = Some(Chart {
                    title: "Observed recovery point age objective".into(),
                    format: Format::Percent,
                    ceiling: Some(100.0),
                    points: eligible.iter().map(|s| (s.at, age_objective(s))).collect(),
                });
            }
            let rows = eligible
                .into_iter()
                .rev()
                .map(|s| {
                    let c = &s.count;
                    let fraction = age_objective(s);
                    Row::new(json!([
                        s.at,
                        c.current,
                        c.overdue,
                        c.missing,
                        c.unknown,
                        c.retention_short,
                        s.evidence,
                        fraction
                    ]))
                })
                .collect();
            self.card(
                "Days with coverage evidence",
                json!(measured),
                Format::Number,
                "Days in the window with an available source and recovery index.",
                None,
            );
            self.tables.push(Table::new(
                "coverage_trend",
                "Daily recovery point age objective",
                caption,
                &[
                    ("Observed", Format::Time),
                    ("Current", Format::Number),
                    ("Overdue", Format::Number),
                    ("Missing", Format::Number),
                    ("Unknown", Format::Number),
                    ("Retention gaps", Format::Number),
                    ("Coverage evidence available", Format::Bool),
                    ("Age objective observed", Format::Percent),
                ],
                rows,
            ));
        }
    }

    fn repositories(&mut self, ledger: &Ledger) {
        if self.observed.is_some() && !ledger.latest.storage_evidence {
            self.notes.push("Current working repository information is incomplete. Older capacity samples may still be available.".into());
        }
        let repos: Vec<_> = ledger
            .latest
            .repos
            .iter()
            .filter(|row| {
                (self.filter.detail.is_empty() || self.filter.detail == row.id)
                    && self.filter.matches_text(&[&row.name, &row.kind, &row.role])
                    && self.filter.matches_status(repo_status(row, self.generated))
            })
            .collect();
        let rows = repos
            .iter()
            .map(|row| {
                let series = self.series(ledger, &row.id);
                let growth = growth(&series, self.generated);
                let sample = row.sample.as_ref();
                let used = sample.map(|s| s.used);
                let headroom = sample
                    .and_then(|s| s.free.zip(s.reserve))
                    .map(|(free, reserve)| free.saturating_sub(reserve));
                Row::new(json!([
                    row.name,
                    row.kind,
                    row.role,
                    row.quantity,
                    repo_status(row, self.generated),
                    sample.map(|s| s.at),
                    used,
                    sample.and_then(|s| s.total),
                    headroom,
                    growth.change,
                    growth.rate,
                    growth.days_to_reserve,
                    row.last_copy,
                    row.copy_ok
                ]))
                .with_link(Link::new(
                    Kind::Repositories,
                    &row.id,
                    "Repository detail",
                ))
            })
            .collect();
        self.tables.push(Table::new("repository_capacity", "Capacity and growth",
            "Each row is a separate measure. Filesystem usage includes other data and can overlap stored backup bytes. A missing total or forecast has no measured value.",
            &[("Repository", Format::Text), ("Kind", Format::Text), ("Role", Format::Text), ("Measurement", Format::Text),
                ("Status", Format::Status), ("Measured at", Format::Time), ("Used bytes", Format::Bytes),
                ("Capacity bytes", Format::Bytes), ("Free above reserve", Format::Bytes),
                ("Observed net growth", Format::Growth), ("Fitted growth per day", Format::PerDay),
                ("Estimated days to reserve", Format::Days), ("Last copy", Format::Time), ("Copy succeeded", Format::Bool)], rows));
        if let Some(repository) = repos.first().filter(|_| !self.filter.detail.is_empty()) {
            self.title = format!("{} detail", repository.name);
            let series = self.series(ledger, &repository.id);
            let estimate = growth(&series, self.generated);
            if series.len() > 1 {
                self.chart = Some(Chart {
                    title: "Measured repository use".into(),
                    format: Format::Bytes,
                    ceiling: series.last().and_then(|s| s.total).map(|n| n as f64),
                    points: series.iter().map(|s| (s.at, Some(s.used as f64))).collect(),
                });
            }
            self.card(
                "Measured days",
                json!(series.len()),
                Format::Number,
                "Actual sample dates in the selected period.",
                None,
            );
            self.card(
                "Days to write reserve",
                json!(estimate.days_to_reserve),
                Format::Days,
                "Linear estimate from recent stable capacity data when usage is increasing.",
                None,
            );
            self.card(
                "Forecast fit",
                json!(estimate.fit),
                Format::Percent,
                "R² for the growth fit. Forecasts require a fit of at least 60%.",
                None,
            );
            let rows = series
                .into_iter()
                .rev()
                .map(|s| Row::new(json!([s.at, s.used, s.total, s.free, s.reserve])))
                .collect();
            self.tables.push(Table::new("capacity_history", "Capacity samples",
                "Daily measurements from the selected repository. Accurate forecasting also requires positive growth, sufficient elapsed time and a known reserve.",
                &[("Measured at", Format::Time), ("Used bytes", Format::Bytes), ("Capacity bytes", Format::Bytes),
                    ("Free bytes", Format::Bytes), ("Write reserve", Format::Bytes)], rows));
        } else if !self.filter.detail.is_empty() {
            let rows = self
                .series(ledger, &self.filter.detail)
                .into_iter()
                .rev()
                .map(|s| Row::new(json!([s.at, s.used, s.total, s.free, s.reserve])))
                .collect();
            self.tables.push(Table::new(
                "capacity_history",
                "Retained capacity samples",
                "Current repository details are unavailable for this selection.",
                &[
                    ("Measured at", Format::Time),
                    ("Used bytes", Format::Bytes),
                    ("Capacity bytes", Format::Bytes),
                    ("Free bytes", Format::Bytes),
                    ("Write reserve", Format::Bytes),
                ],
                rows,
            ));
        }
        self.notes.push("Capacity forecasts use three or more measurements spanning at least seven days in the current capacity and reserve configuration. An estimate is shown only within the next 365 days.".into());
    }

    fn series<'a>(&self, ledger: &'a Ledger, repo: &str) -> Vec<&'a Capacity> {
        ledger
            .capacity
            .get(repo)
            .into_iter()
            .flat_map(BTreeMap::values)
            .filter(|sample| (self.from..=self.generated).contains(&sample.at))
            .collect()
    }

    fn forest_status<'a>(&self, forest: &'a Forest, observed: &Observation) -> &'a str {
        if !observed.forest_evidence
            || !forest.complete
            || !current_at(observed.at, self.generated)
            || forest
                .valid_until
                .is_some_and(|until| until < self.generated)
        {
            "inventory_unknown"
        } else if observed
            .inventory_at
            .is_none_or(|at| !current_at(at, self.generated))
        {
            "evidence_unknown"
        } else if forest.status == "compliant" {
            if forest
                .controllers
                .iter()
                .any(|dc| self.controller_status(dc, forest) == "unknown")
            {
                "evidence_unknown"
            } else if forest
                .controllers
                .iter()
                .any(|dc| self.controller_status(dc, forest) == "overdue")
            {
                "backup_gap"
            } else {
                &forest.status
            }
        } else {
            &forest.status
        }
    }

    fn controller_status<'a>(&self, controller: &'a Controller, forest: &Forest) -> &'a str {
        if controller
            .source_valid_until
            .is_some_and(|until| until < self.generated)
        {
            return "unknown";
        }
        if controller.status == "current"
            && controller
                .latest
                .zip(forest.max_age_hours)
                .is_some_and(|(point, hours)| {
                    self.generated.saturating_sub(point)
                        > i64::try_from(hours)
                            .unwrap_or(i64::MAX)
                            .saturating_mul(3_600)
                })
        {
            return "overdue";
        }
        &controller.status
    }

    fn forests(&mut self, ledger: &Ledger) {
        let observation = &ledger.latest;
        if self.observed.is_some() && !observation.forest_evidence {
            self.notes.push(
                "Forest configuration or discovery could not be collected completely.".into(),
            );
        }
        self.notes.push("Forest backup policy and signed directory replication reviews measure separate recovery requirements.".into());
        let forests: Vec<_> = observation
            .forests
            .iter()
            .filter(|row| {
                (self.filter.detail.is_empty() || row.id == self.filter.detail)
                    && self
                        .filter
                        .matches_text(&[&row.name, row.job.as_deref().unwrap_or("")])
                    && self
                        .filter
                        .matches_status(self.forest_status(row, observation))
            })
            .collect();
        let rows = forests
            .iter()
            .map(|row| {
                Row::new(json!([
                    row.name,
                    self.forest_status(row, observation),
                    row.seen,
                    (self.forest_status(row, observation) != "inventory_unknown")
                        .then_some(row.complete),
                    row.total,
                    row.mapped,
                    (self.forest_status(row, observation) == row.status).then_some(row.compliant),
                    row.job,
                    row.max_age_hours,
                    row.retention_days,
                    self.directory_review(row, observation)
                ]))
                .with_link(Link::new(Kind::Forests, &row.id, "Forest detail"))
            })
            .collect();
        self.tables.push(Table::new("forest_posture", "Forest backup posture",
            "A controller is compliant when its identity is mapped and its current point and retention evidence both meet policy.",
            &[("Forest", Format::Text), ("Status", Format::Status), ("Discovery time", Format::Time),
                ("Complete inventory", Format::Bool), ("Controllers", Format::Number), ("Mapped", Format::Number),
                ("Compliant", Format::Number), ("Assigned job", Format::Text),
                ("Age objective hours", Format::Number), ("Retention objective", Format::Days),
                ("Directory review", Format::Status)], rows));
        if let Some(row) = forests.first().filter(|_| !self.filter.detail.is_empty()) {
            self.title = format!("{} forest detail", row.name);
            if let Some(id) = row.job_id.as_deref()
                && let Some(job) = observation.jobs.iter().find(|job| job.id == id)
            {
                self.card(
                    "Assigned protection job",
                    json!(job.name),
                    Format::Text,
                    "Review membership, timer state and observed outcomes.",
                    Some(Link::new(Kind::Jobs, id, "Job detail")),
                );
            }
            if let Some(review) = &row.recovery {
                self.tables.push(Table::new(
                    "directory_review",
                    "Signed directory recovery review",
                    "Verifier readback for the selected recovery scope and exact forest topology.",
                    &[
                        ("Plan", Format::Text),
                        ("Status", Format::Status),
                        ("Verified domains", Format::Text),
                        ("Checked", Format::Time),
                        ("Plan expiry", Format::Time),
                    ],
                    vec![Row::new(json!([
                        review.plan,
                        self.directory_review(row, observation),
                        review.domains.join(", "),
                        review.checked_at,
                        review.plan_expires_at
                    ]))],
                ));
            }
            let live = current_at(observation.at, self.generated)
                && observation
                    .inventory_at
                    .is_some_and(|at| current_at(at, self.generated))
                && row.valid_until.is_none_or(|until| until >= self.generated);
            let rows = row
                .controllers
                .iter()
                .map(|dc| {
                    let status = if live {
                        self.controller_status(dc, row)
                    } else {
                        "unknown"
                    };
                    Row::new(json!([
                        dc.name,
                        dc.domain,
                        status,
                        dc.mapped,
                        dc.read_only,
                        dc.latest,
                        (!is_unknown(status)).then_some(dc.retention_met).flatten(),
                        dc.boot_check,
                        controller_next(dc, status),
                        live.then_some(dc.enrollment.as_deref()).flatten()
                    ]))
                })
                .collect();
            self.tables.push(Table::new(
                "controllers",
                "Domain controllers",
                "Uses the latest available forest discovery and matching backup evidence.",
                &[
                    ("Controller", Format::Text),
                    ("Domain", Format::Text),
                    ("Status", Format::Status),
                    ("Identity mapped", Format::Bool),
                    ("Read-only controller", Format::Bool),
                    ("Latest point", Format::Time),
                    ("Retention met", Format::Bool),
                    ("Boot check", Format::Status),
                    ("Next step", Format::Text),
                    ("Automatic enrollment", Format::Status),
                ],
                rows,
            ));
            self.tables
                .push(self.posture_changes(ledger, "forest", &row.id));
        }
    }

    fn directory_review<'a>(&self, forest: &'a Forest, observed: &Observation) -> &'a str {
        if self.forest_status(forest, observed) == "inventory_unknown" {
            return "unverified";
        }
        forest
            .recovery
            .as_ref()
            .filter(|review| {
                review
                    .checked_at
                    .is_some_and(|at| current_at(at, self.generated))
                    && review
                        .plan_expires_at
                        .is_some_and(|until| until > self.generated)
            })
            .map_or("unverified", |review| review.state.as_str())
    }

    fn replica_status(&self, row: &Replica, observed: &Observation) -> &'static str {
        if !current_at(observed.at, self.generated) || !observed.replica_evidence {
            return "inventory_unknown";
        }
        if row.interrupted {
            return "replica_interrupted";
        }
        if row.operation.is_some() {
            return "replica_pending";
        }
        if row
            .source_valid_until
            .is_none_or(|until| until < self.generated)
            || row
                .recovery_valid_until
                .is_none_or(|until| until < self.generated)
        {
            return "inventory_unknown";
        }
        if row.serving == "origin" {
            if row.point.is_none() || row.point_at.is_none() || row.prepared_at.is_none() {
                return "replica_missing";
            }
            if row
                .point_at
                .zip(row.max_age_hours)
                .is_some_and(|(at, hours)| {
                    self.generated.saturating_sub(at)
                        > i64::try_from(hours)
                            .unwrap_or(i64::MAX)
                            .saturating_mul(3_600)
                })
            {
                return "overdue";
            }
        }
        "replica_unverified"
    }

    fn replicas(&mut self, ledger: &Ledger) {
        let observed = &ledger.latest;
        if !observed.replica_evidence {
            self.notes
                .push("The replica catalog is unavailable or incomplete.".into());
        }
        let matches: Vec<_> = observed
            .replicas
            .iter()
            .filter(|row| {
                (self.filter.detail.is_empty() || self.filter.detail == row.id)
                    && self
                        .filter
                        .matches_text(&[&row.name, &row.origin, &row.recovery])
                    && self
                        .filter
                        .matches_status(self.replica_status(row, observed))
            })
            .collect();
        let rows = matches
            .iter()
            .map(|row| {
                let status = self.replica_status(row, observed);
                Row::new(json!([
                    row.name,
                    row.origin,
                    row.recovery,
                    row.serving,
                    status,
                    row.point_at,
                    row.prepared_at,
                    row.max_age_hours,
                    row.operation,
                ]))
                .with_link(Link::new(Kind::Replicas, &row.id, "Replica detail"))
            })
            .collect();
        self.tables.push(Table::new(
            "replicas", "Replica plans and recorded preparation",
            "Saved placement and catalog observations. Confirm live placement and isolation at the recovery provider.",
            &[("Replica plan", Format::Text), ("Origin", Format::Text), ("Recovery site", Format::Text),
                ("Serving side in plan", Format::Status), ("Evidence", Format::Status), ("Point captured", Format::Time),
                ("Copy recorded", Format::Time), ("Backup age objective hours", Format::Number), ("Pending operation", Format::Status)],
            rows,
        ));
        if let Some(row) = matches.first().filter(|_| !self.filter.detail.is_empty()) {
            self.title = format!("{} replica detail", row.name);
            if let Some(id) = row.workload.as_deref() {
                self.card(
                    "Backup workload",
                    json!(row.name),
                    Format::Text,
                    "Review backup evidence and assigned jobs.",
                    Some(Link::new(Kind::Coverage, id, "Workload detail")),
                );
            }
            self.tables.push(Table::new("replica_point", "Recorded recovery point",
                "Use the replica plan in Inventory to reconcile an interrupted operation or check placement.",
                &[("Point", Format::Text), ("Captured", Format::Time), ("Copy recorded", Format::Time)],
                vec![Row::new(json!([row.point, row.point_at, row.prepared_at]))],
            ));
        }
    }

    fn changes(&mut self, ledger: &Ledger) {
        let mut changes: Vec<_> = ledger
            .changes
            .values()
            .filter(|row| {
                (self.from..=self.generated).contains(&row.at)
                    && (self.filter.detail.is_empty() || row.id == self.filter.detail)
                    && self.filter.matches_text(&[
                        &row.subject,
                        &row.class,
                        &row.event,
                        row.actor.as_deref().unwrap_or(""),
                    ])
                    && self.filter.matches_status(
                        row.outcome
                            .as_deref()
                            .or(row.current.as_deref())
                            .unwrap_or("unknown"),
                    )
            })
            .collect();
        changes.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
        let rows = changes
            .into_iter()
            .map(|row| {
                Row::new(json!([
                    row.at,
                    row.class,
                    row.subject,
                    row.event,
                    row.actor.as_deref().unwrap_or("Observed by inventory"),
                    row.outcome,
                    row.previous,
                    row.current
                ]))
                .with_link(Link::new(Kind::Changes, &row.id, "Change detail"))
            })
            .collect();
        self.tables.push(Table::new("audit", "Observed changes and completed console actions",
            "Inventory differences show when a change was observed. The Console actor is present for actions recorded with an authenticated requester.",
            &[("Time", Format::Time), ("Category", Format::Text), ("Subject", Format::Text), ("Event", Format::Text),
                ("Recorded by", Format::Text), ("Outcome", Format::Status),
                ("Prior status", Format::Status), ("Observed status", Format::Status)], rows));
    }

    fn posture_changes(&self, ledger: &Ledger, class: &str, detail: &str) -> Table {
        let mut changes: Vec<_> = ledger
            .changes
            .values()
            .filter(|row| {
                row.class == class
                    && row.subject_key.as_deref() == Some(detail)
                    && (self.from..=self.generated).contains(&row.at)
            })
            .collect();
        changes.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
        Table::new(
            "posture_history",
            "Observed protection changes",
            "Inventory comparisons record when a change was seen.",
            &[
                ("Observed", Format::Time),
                ("Event", Format::Text),
                ("Prior status", Format::Status),
                ("Observed status", Format::Status),
            ],
            changes
                .into_iter()
                .map(|row| Row::new(json!([row.at, row.event, row.previous, row.current])))
                .collect(),
        )
    }

    pub(crate) fn csv(&self, section: &str) -> Res<String> {
        if !section.is_empty() && !self.tables.iter().any(|table| table.key == section) {
            return Err("Unknown report section.".into());
        }
        let tables: Vec<_> = self
            .tables
            .iter()
            .filter(|t| section.is_empty() || t.key == section)
            .collect();
        let mut columns = Vec::<&str>::new();
        for col in tables.iter().flat_map(|table| &table.columns) {
            if !columns.contains(&col.label.as_str()) {
                columns.push(&col.label);
            }
        }
        let mut out = String::new();
        write_csv_line(
            &mut out,
            ["Report", "Generated UTC", "Window start UTC", "Section"]
                .into_iter()
                .chain(columns.iter().copied())
                .map(|s| (s.to_owned(), true)),
        );
        let generated = crate::timefmt::iso(self.generated);
        let from = crate::timefmt::iso(self.from);
        for table in tables {
            let titles: BTreeMap<_, _> = table
                .columns
                .iter()
                .enumerate()
                .map(|(i, col)| (col.label.as_str(), i))
                .collect();
            for row in &table.rows {
                let cells = columns.iter().map(|name| {
                    let Some(i) = titles.get(name).copied() else {
                        return (String::new(), false);
                    };
                    csv_value(&row.cells[i], table.columns[i].format)
                });
                write_csv_line(
                    &mut out,
                    [self.title.as_str(), &generated, &from, &table.title]
                        .into_iter()
                        .map(|s| (s.to_owned(), true))
                        .chain(cells),
                );
            }
        }
        Ok(out)
    }
}

#[derive(Default)]
struct Metrics<'a> {
    good: u64,
    failed: u64,
    partial: u64,
    unknown: u64,
    skipped: u64,
    missed: Option<u64>,
    durations: Vec<f64>,
    bytes: Option<u64>,
    read: u64,
    reading_seconds: f64,
    latest: Option<&'a Session>,
}

impl<'a> Metrics<'a> {
    fn push(&mut self, r: &'a Session) {
        if self.latest.is_none_or(|v| v.began < r.began) {
            self.latest = Some(r);
        }
        match r.reported_outcome() {
            Outcome::Succeeded => self.good += 1,
            Outcome::Failed => self.failed += 1,
            Outcome::Partial => self.partial += 1,
            Outcome::Skipped => self.skipped += 1,
            Outcome::Unknown => self.unknown += 1,
        }
        if let Some(missed) = r.missed {
            self.missed = Some(self.missed.unwrap_or_default().saturating_add(missed));
        }
        if let Some(t) = r.duration {
            self.durations.push(t);
            if t > 0.0
                && let Some(read) = r.read
            {
                self.read = self.read.saturating_add(read);
                self.reading_seconds += t;
            }
        }
        if let Some(n) = r.stored {
            self.bytes = Some(self.bytes.unwrap_or_default().saturating_add(n));
        }
    }

    fn rate(&self) -> Option<f64> {
        let known = self.good + self.failed + self.partial;
        (known > 0).then(|| percent(self.good, known))
    }

    fn average(&self) -> Option<f64> {
        (!self.durations.is_empty())
            .then(|| self.durations.iter().sum::<f64>() / self.durations.len() as f64)
    }

    fn p95(&self) -> Option<f64> {
        if self.durations.is_empty() {
            return None;
        }
        let mut durations = self.durations.clone();
        durations.sort_by(f64::total_cmp);
        let rank = (95 * durations.len()).div_ceil(100) - 1;
        durations.get(rank).copied()
    }

    fn throughput(&self) -> Option<f64> {
        (self.reading_seconds > 0.0).then(|| self.read as f64 / self.reading_seconds)
    }
}

fn percent(n: u64, total: u64) -> f64 {
    n as f64 * 100.0 / total as f64
}

fn age_objective(sample: &CoverageSample) -> Option<f64> {
    let c = &sample.count;
    let assessed = c.current + c.missing + c.overdue;
    (sample.evidence && c.unknown == 0 && assessed > 0).then(|| percent(c.current, assessed))
}

fn monday(at: i64) -> i64 {
    let day = at.div_euclid(DAY);
    (day - (day + 3).rem_euclid(7)) * DAY
}

fn has_gap(status: &str) -> bool {
    matches!(status, "overdue" | "missing" | "retention_gap")
}

fn workload_display_status(row: &Workload) -> &str {
    if row.status == "current" && row.retention_met == Some(false) {
        "retention_gap"
    } else {
        &row.status
    }
}

fn is_unknown(status: &str) -> bool {
    matches!(status, "unknown" | "not_observed")
}

fn current_at(at: i64, now: i64) -> bool {
    at > 0 && (0..=crate::serve::api::INVENTORY_STALE_S).contains(&now.saturating_sub(at))
}

fn recommendation(row: &Workload, status: &str) -> &'static str {
    if row.configuration_only {
        return if has_gap(status) {
            "Register a fresh configuration bundle and check the original CSI snapshots."
        } else {
            "Check the configuration bundle and verify volume availability with the CSI provider."
        };
    }
    match status {
        "missing" if !row.automatic => {
            "Assign an automatic protection job and verify its first point."
        }
        "overdue" | "missing" => "Review the assigned job and verify a fresh recovery point.",
        "retention_gap" => "Review retention policy and the retained recovery chain.",
        "unknown" | "not_observed" => "Refresh the source and check the recovery index.",
        _ if !row.automatic => "Review automatic coverage before this point ages.",
        _ => "Review restore evidence during the next recovery exercise.",
    }
}

fn controller_next(dc: &Controller, status: &str) -> &'static str {
    if !dc.mapped {
        return "Resolve controller-to-workload identity mapping.";
    }
    match status {
        "overdue" | "missing" => "Verify a fresh controller recovery point.",
        "current" if dc.retention_met == Some(false) => {
            "Check the controller retention policy and retained points."
        }
        "current" => "Review forest recovery exercise evidence.",
        _ => "Refresh forest inventory and the recovery index.",
    }
}

fn repo_status(row: &Repository, now: i64) -> &'static str {
    if row.copy_ok == Some(false) || row.available == Some(false) {
        return "failed";
    }
    if let Some(s) = row
        .sample
        .as_ref()
        .filter(|s| (0..=FRESH).contains(&(now - s.at)))
    {
        if s.free.zip(s.reserve).is_some_and(|(free, floor)| {
            free <= floor || free - floor < row.write_pack.unwrap_or(0)
        }) {
            return "low_space";
        }
        return "available";
    }
    if row.quantity == "No capacity metric" && row.available == Some(true) {
        return "available";
    }
    "unknown"
}

#[derive(Default, Debug)]
struct Growth {
    change: Option<i64>,
    rate: Option<f64>,
    fit: Option<f64>,
    days_to_reserve: Option<u64>,
}

fn growth(series: &[&Capacity], t: i64) -> Growth {
    let Some(last) = series.last().copied() else {
        return Growth::default();
    };
    let current: Vec<_> = series
        .iter()
        .rev()
        .take_while(|s| s.total == last.total && s.reserve == last.reserve)
        .copied()
        .collect();
    let first = current.last().copied().unwrap_or(last);
    let change = (current.len() > 1)
        .then(|| i64::try_from(i128::from(last.used) - i128::from(first.used)).ok())
        .flatten();
    let mut out = Growth {
        change,
        ..Growth::default()
    };
    if current.len() < 3 || last.at - first.at < 7 * DAY || !(0..=FRESH).contains(&(t - last.at)) {
        return out;
    }
    let count = current.len() as f64;
    let pairs = || {
        current
            .iter()
            .map(|s| ((s.at - first.at) as f64 / DAY as f64, s.used as f64))
    };
    let (sum_x, sum_y) = pairs().fold((0.0, 0.0), |(sx, sy), (x, y)| (sx + x, sy + y));
    let (avg_x, avg_y) = (sum_x / count, sum_y / count);
    let (xx, xy, yy) = pairs().fold((0.0, 0.0, 0.0), |(xx, xy, yy), (x, y)| {
        let dx = x - avg_x;
        let dy = y - avg_y;
        (xx + dx * dx, xy + dx * dy, yy + dy * dy)
    });
    let slope = xy / xx;
    if !slope.is_finite() {
        return out;
    }
    out.rate = Some(slope);
    let r2 = if yy > 0.0 {
        (xy * xy / (xx * yy)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    out.fit = Some(100.0 * r2);
    if slope > 0.0
        && r2 >= 0.6
        && let Some((free, floor)) = last.free.zip(last.reserve)
    {
        let days = free.saturating_sub(floor) as f64 / slope;
        if (0.0..=365.0).contains(&days) {
            out.days_to_reserve = Some(days.round() as u64);
        }
    }
    out
}

fn csv_value(value: &Value, format: Format) -> (String, bool) {
    match value {
        Value::String(s) => (s.clone(), true),
        Value::Number(n) if matches!(format, Format::Time) => (
            n.as_i64().map(crate::timefmt::iso).unwrap_or_default(),
            false,
        ),
        Value::Number(n) => (n.to_string(), false),
        Value::Bool(b) => (b.to_string(), false),
        _ => (String::new(), false),
    }
}

fn write_csv_line(out: &mut String, fields: impl IntoIterator<Item = (String, bool)>) {
    for (index, (field, escape_formula)) in fields.into_iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        out.push('"');
        let first = field
            .trim_start_matches(|c: char| {
                c.is_whitespace()
                    || c.is_control()
                    || matches!(c, '\u{feff}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
            })
            .chars()
            .next();
        if escape_formula
            && (first
                .is_some_and(|c| matches!(c, '=' | '+' | '-' | '@' | '＝' | '＋' | '－' | '＠'))
                || field.starts_with(['\t', '\r', '\n']))
        {
            out.push('\'');
        }
        for c in field.chars() {
            match c {
                '"' => out.push_str("\"\""),
                '\r' | '\n' | '\t' => out.push(' '),
                c if !c.is_control() => {
                    let _ = out.write_char(c);
                }
                _ => {}
            }
        }
        out.push('"');
    }
    out.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    const COVERAGE_NOW: i64 = 1_800_000_000;

    fn coverage_workload(name: &str, status: &str) -> Workload {
        Workload {
            id: name.into(),
            name: name.into(),
            source: "Lab".into(),
            platform: "vmware".into(),
            status: status.into(),
            configuration_only: false,
            jobs: vec![],
            job_ids: vec![],
            automatic: false,
            max_age_hours: Some(24),
            retention_days: Some(7),
            retention_met: None,
            retained: None,
            latest: Some(COVERAGE_NOW - 60),
            point: None,
            boot_check: None,
            controller: false,
            source_valid_until: None,
            provider_checked_at: None,
        }
    }

    fn coverage_ledger(workloads: Vec<Workload>) -> Ledger {
        Ledger {
            latest: Observation {
                at: COVERAGE_NOW,
                inventory_at: Some(COVERAGE_NOW),
                workload_evidence: true,
                workloads,
                ..Observation::default()
            },
            ..Ledger::default()
        }
    }

    fn coverage_report(ledger: &Ledger, filter: Filter) -> Report {
        Report::build(
            ledger,
            Filter {
                kind: Kind::Coverage,
                ..filter
            },
            COVERAGE_NOW,
        )
    }

    fn coverage_table<'a>(report: &'a Report, key: &str) -> &'a Table {
        report.tables.iter().find(|table| table.key == key).unwrap()
    }

    fn coverage_counts(report: &Report) -> Vec<(&str, Option<u64>)> {
        report
            .cards
            .iter()
            .map(|card| (card.label.as_str(), card.value.as_u64()))
            .collect()
    }

    #[test]
    fn coverage_view_counts_effective_status_in_table_order() {
        let mut aged = coverage_workload("B aged", "current");
        aged.latest = Some(COVERAGE_NOW - 2 * DAY);
        let mut short = coverage_workload("C retention", "current");
        short.retention_met = Some(false);
        let mut expired = coverage_workload("A expired", "missing");
        expired.source_valid_until = Some(COVERAGE_NOW - 1);
        let mut cloud = coverage_workload("D cloud", "current");
        cloud.platform = "cloud".into();
        cloud.provider_checked_at = Some(COVERAGE_NOW - DAY - 1);
        let mut current = coverage_workload("E current", "current");
        current.jobs = vec!["Daily VMs".into()];
        short.jobs = current.jobs.clone();
        let ledger = coverage_ledger(vec![
            current,
            expired,
            short,
            aged,
            cloud,
            coverage_workload("F unobserved", "not_observed"),
        ]);

        let report = coverage_report(&ledger, Filter::default());
        let rows = &coverage_table(&report, "workloads").rows;
        let statuses: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.cells[0].as_str().unwrap(),
                    row.cells[3].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            statuses,
            [
                ("B aged", "overdue"),
                ("C retention", "retention_gap"),
                ("A expired", "unknown"),
                ("D cloud", "unknown"),
                ("F unobserved", "not_observed"),
                ("E current", "current"),
            ]
        );
        assert_eq!(
            coverage_counts(&report),
            [
                ("Current", Some(1)),
                ("Known gaps", Some(2)),
                ("Unknown", Some(3)),
                ("Days with coverage evidence", Some(0)),
            ]
        );

        let filtered = coverage_report(
            &ledger,
            Filter {
                q: "daily VMs".into(),
                state: State::Attention,
                ..Filter::default()
            },
        );
        assert_eq!(
            coverage_counts(&filtered)[..3],
            [
                ("Current", Some(0)),
                ("Known gaps", Some(1)),
                ("Unknown", Some(0)),
            ]
        );
        let rows = &coverage_table(&filtered, "workloads").rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cells[0], "C retention");
    }

    #[test]
    fn coverage_view_distinguishes_partial_scope_stale_inventory_and_no_collection() {
        let mut aged = coverage_workload("aged", "current");
        aged.latest = Some(COVERAGE_NOW - 2 * DAY);
        let mut ledger = coverage_ledger(vec![coverage_workload("verified", "current"), aged]);
        ledger.latest.workload_evidence = false;
        let partial = coverage_report(&ledger, Filter::default());
        assert!(
            partial
                .notes
                .iter()
                .any(|note| note.contains("Counts cover only matching rows"))
        );
        assert_eq!(
            coverage_counts(&partial)[..3],
            [
                ("Current", Some(1)),
                ("Known gaps", Some(0)),
                ("Unknown", Some(1)),
            ]
        );

        ledger.latest.inventory_at = Some(COVERAGE_NOW - DAY);
        let stale = coverage_report(
            &ledger,
            Filter {
                state: State::Unknown,
                ..Filter::default()
            },
        );
        assert_eq!(coverage_table(&stale, "workloads").total, 2);
        assert_eq!(
            coverage_counts(&stale)[..3],
            [
                ("Current", Some(0)),
                ("Known gaps", Some(0)),
                ("Unknown", Some(2)),
            ]
        );

        let empty = coverage_report(&Ledger::default(), Filter::default());
        assert_eq!(
            coverage_counts(&empty)[..3],
            [("Current", None), ("Known gaps", None), ("Unknown", None),]
        );
    }

    #[test]
    fn coverage_view_counts_all_matching_pages() {
        let ledger = coverage_ledger(
            (0..=PAGE_ROWS)
                .map(|number| coverage_workload(&number.to_string(), "current"))
                .collect(),
        );
        let report = coverage_report(&ledger, Filter::default()).window("workloads", 1);
        let table = coverage_table(&report, "workloads");
        assert_eq!(table.rows.len(), 1);
        assert_eq!(table.total, PAGE_ROWS + 1);
        assert_eq!(
            coverage_counts(&report)[0],
            ("Current", Some(table.total as u64))
        );
    }

    #[test]
    fn coverage_view_detail_only_claims_confirmed_controller_role() {
        let mut confirmed = coverage_workload("controller", "current");
        confirmed.controller = true;
        let ledger = coverage_ledger(vec![confirmed, coverage_workload("unassigned", "current")]);
        for (id, role) in [("controller", json!(true)), ("unassigned", Value::Null)] {
            let detail = coverage_report(
                &ledger,
                Filter {
                    detail: id.into(),
                    ..Filter::default()
                },
            );
            assert_eq!(detail.title, format!("{id} protection detail"));
            assert_eq!(detail.cards[0].label, "Recovery point age objective");
            assert!(!detail.cards.iter().any(|card| card.label == "Current"));
            assert_eq!(coverage_table(&detail, "workloads").total, 1);
            assert_eq!(
                coverage_table(&detail, "point_evidence").rows[0].cells[4],
                role
            );
        }
    }

    #[test]
    fn csv_escapes_active_cells_and_preserves_numeric_values() {
        let mut out = String::new();
        let fields = [
            "=SUM(1)",
            "\t+1",
            "  \u{feff}-2",
            "\u{2066}＠x",
            "word\"with,comma\nother",
        ];
        write_csv_line(
            &mut out,
            fields
                .into_iter()
                .map(|s| (s.to_owned(), true))
                .chain([("-900".to_owned(), false)]),
        );
        assert_eq!(
            out,
            "\"'=SUM(1)\",\"' +1\",\"'  \u{feff}-2\",\"'\u{2066}＠x\",\"word\"\"with,comma other\",\"-900\"\r\n"
        );
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn capacity_forecast_refuses_stale_flat_short_and_changed_series() {
        let base = 1_800_000_000;
        let mut rows: Vec<_> = (0..=10)
            .map(|n| Capacity {
                at: base + n * DAY,
                used: 100 + n as u64 * 10,
                total: Some(500),
                free: Some(400 - n as u64 * 10),
                reserve: Some(20),
            })
            .collect();
        let t = base + 10 * DAY;
        let get =
            |start: usize, end: usize, at| growth(&rows[start..end].iter().collect::<Vec<_>>(), at);
        let forecast = get(0, rows.len(), t);
        assert_eq!(forecast.change, Some(100));
        assert_eq!(forecast.rate, Some(10.0));
        assert_eq!(forecast.days_to_reserve, Some(28));
        assert_eq!(get(0, rows.len(), t + 3 * DAY).days_to_reserve, None);
        assert_eq!(get(6, rows.len(), t).days_to_reserve, None);
        assert_eq!(get(0, 1, t).rate, None);
        rows.last_mut().unwrap().total = Some(600);
        let refs: Vec<_> = rows.iter().collect();
        assert_eq!(growth(&refs, t).days_to_reserve, None);
        assert_eq!(growth(&refs, t).change, None);
        for row in &mut rows {
            row.total = None;
            row.reserve = None;
            row.free = None;
            row.used = 12;
        }
        let refs: Vec<_> = rows.iter().collect();
        assert_eq!(growth(&refs, t).rate, Some(0.0));
        assert_eq!(growth(&refs, t).days_to_reserve, None);
    }
}
