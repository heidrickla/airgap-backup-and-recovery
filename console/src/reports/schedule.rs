use super::{DAY, Filter, Ledger, Report, Res, source, store::Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_SCHEDULES: usize = 24;
const RETAIN_DAYS: i64 = 90;
const ARCHIVE_COUNT: usize = 512;
const ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Recurrence {
    Daily,
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Recurrence {
    fn weekday(self) -> Option<i64> {
        match self {
            Self::Daily => None,
            Self::Monday => Some(0),
            Self::Tuesday => Some(1),
            Self::Wednesday => Some(2),
            Self::Thursday => Some(3),
            Self::Friday => Some(4),
            Self::Saturday => Some(5),
            Self::Sunday => Some(6),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScheduleSpec {
    name: String,
    filter: Filter,
    recurrence: Recurrence,
    hour: u8,
    minute: u8,
    enabled: bool,
    notify: bool,
}

impl ScheduleSpec {
    fn validate(&self) -> Res<()> {
        if self.name.trim().is_empty()
            || self.name.len() > 96
            || self.name.trim() != self.name
            || self.name.chars().any(char::is_control)
            || self.hour > 23
            || self.minute > 59
        {
            return Err("Enter a report name of up to 96 bytes and a valid UTC time.".into());
        }
        self.filter.validate_schedule()
    }

    fn slot(&self, now: i64) -> i64 {
        let day = now.div_euclid(DAY);
        let minute = i64::from(self.hour) * 3_600 + i64::from(self.minute) * 60;
        let last_day = if now.rem_euclid(DAY) < minute {
            day - 1
        } else {
            day
        };
        let back = self
            .recurrence
            .weekday()
            .map_or(0, |weekday| (last_day + 3 - weekday).rem_euclid(7));
        (last_day - back) * DAY + minute
    }

    fn next(&self, now: i64) -> i64 {
        self.slot(now)
            + if self.recurrence == Recurrence::Daily {
                DAY
            } else {
                7 * DAY
            }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", deny_unknown_fields, rename_all = "snake_case")]
pub(crate) enum ScheduleTask {
    Save {
        id: Option<String>,
        revision: Option<String>,
        schedule: ScheduleSpec,
    },
    Remove {
        id: String,
        revision: String,
    },
}

impl ScheduleTask {
    pub(crate) fn validate(&self) -> Res<()> {
        match self {
            Self::Save {
                id,
                revision,
                schedule,
            } => {
                match (id, revision) {
                    (None, None) => {}
                    (Some(id), Some(revision))
                        if source::key_ok(id) && source::key_ok(revision) => {}
                    _ => return Err("Select a known schedule and its current revision.".into()),
                }
                schedule.validate()?;
                if schedule.notify && !mail_enabled() {
                    return Err("The site has not enabled report notices.".into());
                }
                Ok(())
            }
            Self::Remove { id, revision } if source::key_ok(id) && source::key_ok(revision) => {
                Ok(())
            }
            Self::Remove { .. } => Err("Select a known schedule and its current revision.".into()),
        }
    }

    pub(crate) fn summary(&self) -> &'static str {
        match self {
            Self::Save { id: None, .. } => "Create a recurring report",
            Self::Save { .. } => "Update a recurring report",
            Self::Remove { .. } => "Remove a recurring report schedule",
        }
    }

    pub(crate) fn execute(&self, request: &str, actor: &str) -> Res<String> {
        self.validate()?;
        self.apply(&Store::system(), request, actor, crate::timefmt::now())
    }

    fn apply(&self, store: &Store, request: &str, actor: &str, t: i64) -> Res<String> {
        if actor.trim().is_empty() || actor.len() > 256 || actor.chars().any(char::is_control) {
            return Err("Recurring reports require an identified Console administrator.".into());
        }
        let _lock = store.lock()?;
        let mut settings = store.schedules()?;
        let status = match self {
            Self::Save {
                id,
                revision,
                schedule,
            } => {
                let current = if let Some(id) = id {
                    let current = settings
                        .rows
                        .get(id)
                        .ok_or("Schedule is missing. Refresh Reports.")?;
                    if Some(&current.revision) != revision.as_ref() {
                        return Err("Schedule changed. Refresh Reports before saving.".into());
                    }
                    Some(current)
                } else {
                    if settings.rows.len() >= MAX_SCHEDULES {
                        return Err("The maximum number of recurring report schedules is already configured.".into());
                    }
                    None
                };
                let id = id
                    .clone()
                    .unwrap_or_else(|| source::key(&["report-schedule", request]));
                if current.is_none() && settings.rows.contains_key(&id) {
                    return Err("This schedule has already been created. Refresh Reports.".into());
                }
                let row = Schedule {
                    id: id.clone(),
                    revision: source::key(&["report-schedule-revision", request]),
                    spec: schedule.clone(),
                    updated_at: t,
                    updated_by: actor.into(),
                    last_generated_slot: current.and_then(|row| row.last_generated_slot),
                    last_generated: current.and_then(|row| row.last_generated),
                    last_error: None,
                };
                settings.rows.insert(id, row);
                "Saved the recurring report schedule."
            }
            Self::Remove { id, revision } => {
                if settings
                    .rows
                    .get(id)
                    .is_none_or(|row| row.revision != *revision)
                {
                    return Err("Schedule changed. Refresh Reports before removing.".into());
                }
                settings.rows.remove(id);
                "Removed the recurring report schedule. Generated reports follow archive retention."
            }
        };
        store.save_schedules(&settings)?;
        Ok(status.into())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Schedule {
    id: String,
    revision: String,
    spec: ScheduleSpec,
    updated_at: i64,
    updated_by: String,
    last_generated_slot: Option<i64>,
    last_generated: Option<i64>,
    last_error: Option<i64>,
}

impl Schedule {
    fn due(&self, t: i64) -> Option<i64> {
        let slot = self.spec.slot(t);
        (self.spec.enabled
            && slot >= self.updated_at
            && self.last_generated_slot.is_none_or(|done| slot > done))
        .then_some(slot)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct ScheduleFile {
    version: u32,
    rows: BTreeMap<String, Schedule>,
}

impl Default for ScheduleFile {
    fn default() -> Self {
        Self {
            version: 1,
            rows: BTreeMap::new(),
        }
    }
}

impl ScheduleFile {
    pub(super) fn validate_stored(&self) -> Res<()> {
        if self.version != 1 || self.rows.len() > MAX_SCHEDULES {
            return Err("Invalid recurring report settings version or size.".into());
        }
        for (id, row) in &self.rows {
            if id != &row.id || !source::key_ok(id) || !source::key_ok(&row.revision) {
                return Err("Invalid recurring report settings identity.".into());
            }
            row.spec.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    LocalOnly,
    SiteDisabled,
    Pending,
    Attempted,
    Accepted,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ArchiveMeta {
    pub(super) version: u32,
    pub(super) id: String,
    schedule_name: String,
    schedule_id: String,
    slot: i64,
    generated: i64,
    delivery: Delivery,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Archive {
    pub(crate) meta: ArchiveMeta,
    pub(crate) report: Report,
}

#[derive(Serialize)]
pub(crate) struct ScheduleState {
    recipients_enabled: bool,
    retention_days: i64,
    schedules: Vec<ScheduleView>,
    archives: Vec<ArchiveMeta>,
    total_archives: usize,
}

#[derive(Serialize)]
struct ScheduleView {
    #[serde(flatten)]
    schedule: Schedule,
    next_utc: Option<i64>,
}

pub(super) fn archive_id_ok(id: &str) -> bool {
    id.split_once('-').is_some_and(|(schedule, slot)| {
        source::key_ok(schedule)
            && (1..=11).contains(&slot.len())
            && slot.bytes().all(|b| b.is_ascii_digit())
            && !slot.starts_with('0')
    })
}

fn mail_enabled() -> bool {
    crate::site::value("console.reports")
        .ok()
        .and_then(|settings| serde_json::from_value::<super::ReportSettings>(settings).ok())
        .is_some_and(|settings| settings.email_notifications)
}

pub(super) fn state(store: &Store, t: i64) -> Res<ScheduleState> {
    let mut schedules: Vec<_> = store
        .schedules()?
        .rows
        .into_values()
        .map(|row| ScheduleView {
            next_utc: row.spec.enabled.then(|| row.spec.next(t)),
            schedule: row,
        })
        .collect();
    schedules.sort_by(|a, b| {
        a.schedule
            .spec
            .name
            .to_lowercase()
            .cmp(&b.schedule.spec.name.to_lowercase())
    });
    let files = store.archives()?;
    let mut archives = Vec::new();
    for row in &files {
        if let Some(meta) = store.archive_meta(&row.id)? {
            archives.push(meta);
        }
    }
    Ok(ScheduleState {
        recipients_enabled: mail_enabled(),
        retention_days: RETAIN_DAYS,
        schedules,
        total_archives: archives.len(),
        archives,
    })
}

fn retain(store: &Store, t: i64) -> Res<()> {
    let mut size = 0u64;
    let mut kept = 0;
    for file in store.archives()? {
        if file.slot >= t - RETAIN_DAYS * DAY
            && kept < ARCHIVE_COUNT
            && size.saturating_add(file.size) <= ARCHIVE_BYTES
        {
            size += file.size;
            kept += 1;
        } else {
            store.remove_archive(&file.id)?;
        }
    }
    Ok(())
}

pub(super) fn generate(store: &Store, t: i64) -> Res<()> {
    if !store
        .schedules()?
        .rows
        .values()
        .any(|row| row.due(t).is_some())
    {
        return retain(store, t);
    }
    let ledger = store.ledger()?;
    if ledger.latest.at > t {
        return Ok(());
    }
    generate_with(
        store,
        &ledger,
        t,
        mail_enabled(),
        crate::alertmail::report_notice,
    )
}

fn generate_with(
    store: &Store,
    ledger: &Ledger,
    t: i64,
    notify_enabled: bool,
    mut send: impl FnMut() -> Res<()>,
) -> Res<()> {
    let mut schedules = store.schedules()?;
    let ids: Vec<_> = schedules.rows.keys().cloned().collect();
    let mut failed = false;
    for id in ids {
        let row = &schedules.rows[&id];
        let Some(slot) = row.due(t) else { continue };
        let mut updated = row.clone();
        match generate_one(store, ledger, row, slot, t, notify_enabled, &mut send) {
            Ok(()) => {
                updated.last_generated_slot = Some(slot);
                updated.last_generated = Some(t);
                updated.last_error = None;
            }
            Err(e) => {
                eprintln!("reports: {e}");
                updated.last_error = Some(t);
                failed = true;
            }
        }
        schedules.rows.insert(id, updated);
        store.save_schedules(&schedules)?;
        retain(store, t)?;
    }
    retain(store, t)?;
    if failed {
        return Err("One or more recurring reports could not be archived.".into());
    }
    Ok(())
}

fn generate_one(
    store: &Store,
    ledger: &Ledger,
    row: &Schedule,
    slot: i64,
    t: i64,
    notify_enabled: bool,
    send: &mut impl FnMut() -> Res<()>,
) -> Res<()> {
    let id = format!("{}-{slot}", row.id);
    let mut meta = match store.archive_meta(&id)? {
        Some(meta) => meta,
        None => {
            let meta = if let Some(archive) = store.archive(&id)? {
                archive.meta
            } else {
                let created = ArchiveMeta {
                    version: 1,
                    id,
                    schedule_name: row.spec.name.clone(),
                    schedule_id: row.id.clone(),
                    slot,
                    generated: t,
                    delivery: if !row.spec.notify {
                        Delivery::LocalOnly
                    } else if !notify_enabled {
                        Delivery::SiteDisabled
                    } else {
                        Delivery::Pending
                    },
                };
                let report = Report::build(ledger, row.spec.filter.clone(), t);
                store.save_archive(&Archive {
                    meta: created.clone(),
                    report,
                })?;
                created
            };
            store.save_archive_meta(&meta)?;
            meta
        }
    };
    if meta.delivery == Delivery::Pending {
        if !notify_enabled || !row.spec.notify {
            meta.delivery = Delivery::SiteDisabled;
        } else {
            meta.delivery = Delivery::Attempted;
            store.save_archive_meta(&meta)?;
            meta.delivery = if send().is_ok() {
                Delivery::Accepted
            } else {
                Delivery::Failed
            };
        }
        store.save_archive_meta(&meta)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(day: u32, hour: u32, minute: u32) -> i64 {
        crate::timefmt::epoch(2026, 12, day, hour, minute, 0).unwrap()
    }

    fn spec(notify: bool) -> ScheduleSpec {
        ScheduleSpec {
            name: "Morning backup report".into(),
            filter: Filter::default(),
            recurrence: Recurrence::Daily,
            hour: 8,
            minute: 15,
            enabled: true,
            notify,
        }
    }

    fn add(store: &Store, request: &str, t: i64, notify: bool) -> String {
        ScheduleTask::Save {
            id: None,
            revision: None,
            schedule: spec(notify),
        }
        .apply(store, request, "reports administrator", t)
        .unwrap();
        source::key(&["report-schedule", request])
    }

    #[test]
    fn utc_daily_weekly_slots_and_schedule_validation() {
        let mut s = spec(false);
        assert_eq!(s.slot(time(15, 8, 14)), time(14, 8, 15));
        assert_eq!(s.slot(time(15, 8, 15)), time(15, 8, 15));
        s.recurrence = Recurrence::Monday;
        assert_eq!(s.slot(time(14, 8, 14)), time(7, 8, 15));
        assert_eq!(s.next(time(14, 8, 15)), time(21, 8, 15));
        assert_eq!(s.slot(time(15, 8, 15)), time(14, 8, 15));
        s.hour = 24;
        assert!(s.validate().is_err());
        let mut task = ScheduleTask::Save {
            id: None,
            revision: None,
            schedule: spec(true),
        };
        {
            let _site = crate::site::TestSite::new(Some(
                r#"{"console":{"reports":{"email_notifications":false}}}"#,
            ));
            assert!(task.validate().is_err());
        }
        {
            let _site = crate::site::TestSite::new(Some(
                r#"{"console":{"reports":{"email_notifications":true}}}"#,
            ));
            assert!(task.validate().is_ok());
            if let ScheduleTask::Save { schedule, .. } = &mut task {
                schedule.filter =
                    serde_json::from_str(r#"{"kind":"coverage","q":"a workload name"}"#).unwrap();
            }
            assert!(task.validate().is_err());
        }
    }

    #[test]
    fn archived_report_is_durable_idempotent_private_and_expires() {
        let tmp = crate::testdir::TempDir::new("report-schedule");
        let store = Store::test(&tmp.join("reports"));
        let start = time(15, 8, 10);
        let id = add(&store, "daily", start, true);
        let slot = time(15, 8, 15);
        let archive_id = format!("{id}-{slot}");
        let ledger = Ledger::default();
        let _lock = store.lock().unwrap();
        generate_with(&store, &ledger, start, true, || panic!("Not due yet")).unwrap();
        assert!(store.archives().unwrap().is_empty());
        let t = slot + 2;
        let mut notices = 0;
        generate_with(&store, &ledger, t, true, || {
            notices += 1;
            assert_eq!(
                store.archive_meta(&archive_id).unwrap().unwrap().delivery,
                Delivery::Attempted
            );
            let archive = store.archive(&archive_id).unwrap().unwrap();
            assert_eq!(archive.report.generated, t);
            assert!(archive.report.csv("").unwrap().contains("Section"));
            Ok(())
        })
        .unwrap();
        assert_eq!(notices, 1);
        let doc = store.archive_meta(&archive_id).unwrap().unwrap();
        assert_eq!(doc.delivery, Delivery::Accepted);
        assert_eq!(doc.slot, slot);
        generate_with(&store, &ledger, t + 600, true, || {
            panic!("Duplicate notice")
        })
        .unwrap();
        assert_eq!(store.archives().unwrap().len(), 1);
        drop(_lock);
        let settings = store.schedules().unwrap();
        let revision = settings.rows[&id].revision.clone();
        let stale = ScheduleTask::Remove {
            id: id.clone(),
            revision: source::key(&["stale"]),
        };
        assert!(
            stale
                .apply(&store, "stale", "reports administrator", t)
                .is_err()
        );
        let remove = ScheduleTask::Remove { id, revision };
        remove
            .apply(&store, "remove", "reports administrator", t)
            .unwrap();
        assert!(store.archive(&archive_id).unwrap().is_some());
        let _lock = store.lock().unwrap();
        retain(&store, t + (RETAIN_DAYS + 1) * DAY).unwrap();
        assert!(store.archive(&archive_id).unwrap().is_none());
    }

    #[test]
    fn delivery_requires_both_opt_ins_and_an_uncertain_attempt_is_not_sent_again() {
        let tmp = crate::testdir::TempDir::new("report-notice");
        let store = Store::test(&tmp.join("reports"));
        let before = time(15, 8, 10);
        let local = add(&store, "local", before, false);
        let mail = add(&store, "mail", before, true);
        let slot = time(15, 8, 15);
        let _lock = store.lock().unwrap();
        let ledger = Ledger::default();
        generate_with(&store, &ledger, slot, false, || {
            panic!("Site mail is disabled")
        })
        .unwrap();
        assert_eq!(
            store
                .archive_meta(&format!("{mail}-{slot}"))
                .unwrap()
                .unwrap()
                .delivery,
            Delivery::SiteDisabled
        );
        assert_eq!(
            store
                .archive_meta(&format!("{local}-{slot}"))
                .unwrap()
                .unwrap()
                .delivery,
            Delivery::LocalOnly
        );
        generate_with(&store, &ledger, slot + 10, true, || {
            panic!("Past slot is already archived")
        })
        .unwrap();
        generate_with(&store, &ledger, slot + DAY, true, || {
            Err("simulated relay rejection".into())
        })
        .unwrap();
        assert_eq!(
            store
                .archive_meta(&format!("{mail}-{}", slot + DAY))
                .unwrap()
                .unwrap()
                .delivery,
            Delivery::Failed
        );
        let mut config = store.schedules().unwrap();
        let row = config.rows.get_mut(&mail).unwrap();
        row.last_generated_slot = Some(slot);
        store.save_schedules(&config).unwrap();
        let mut meta = store
            .archive_meta(&format!("{mail}-{}", slot + DAY))
            .unwrap()
            .unwrap();
        meta.delivery = Delivery::Attempted;
        store.save_archive_meta(&meta).unwrap();
        generate_with(&store, &ledger, slot + DAY + 10, true, || {
            panic!("An attempted notice has an uncertain outcome")
        })
        .unwrap();
        assert_eq!(store.archives().unwrap().len(), 4);
    }
}
