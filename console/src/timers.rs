//! Read and edit the backup server's systemd timers.

use crate::{parse, sys};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(crate) mod portable;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const UNITS: &str = "/etc/systemd/system";
const OWNER: &str = "# Managed by Airgap Console\n";
const WEEK: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const PERIODS: [u8; 8] = [0, 1, 2, 3, 4, 6, 8, 12];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub days: Vec<u8>,
    pub time: String,
    pub zone: String,
    pub every_hours: u8,
}

fn valid_zone(zone: &str) -> bool {
    if matches!(zone, "local" | "UTC") {
        return true;
    }
    if zone.len() > 100
        || !zone.split('/').all(|part| {
            !part.is_empty()
                && part.as_bytes()[0].is_ascii_alphabetic()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        })
    {
        return false;
    }
    let root = Path::new("/usr/share/zoneinfo");
    root.join(zone).canonicalize().is_ok_and(|path| {
        path.starts_with(root) && fs::read(path).is_ok_and(|bytes| bytes.starts_with(b"TZif"))
    })
}

pub fn validate(s: &Schedule) -> Result<(), String> {
    let days: BTreeSet<_> = s.days.iter().copied().collect();
    if days.is_empty() || days.len() != s.days.len() || !days.iter().all(|d| (1..=7).contains(d)) {
        return Err("Choose one or more distinct weekdays.".into());
    }
    fn number(text: &str) -> Option<u8> {
        (text.len() == 2 && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    }
    let Some((hour, minute)) = s.time.split_once(':') else {
        return Err("Use a 24-hour time in HH:MM format.".into());
    };
    if number(hour).is_none_or(|n| n > 23) || number(minute).is_none_or(|n| n > 59) {
        return Err("Use a 24-hour time in HH:MM format.".into());
    }
    if !PERIODS.contains(&s.every_hours) {
        return Err("Choose a supported hourly interval.".into());
    }
    if !valid_zone(&s.zone) {
        return Err("Choose local time, UTC, or an installed IANA time zone.".into());
    }
    Ok(())
}

pub fn calendar(s: &Schedule) -> Result<String, String> {
    validate(s)?;
    let mut out = String::new();
    if s.days.len() != WEEK.len() {
        let days: BTreeSet<_> = s.days.iter().copied().collect();
        let names: Vec<_> = days.iter().map(|&n| WEEK[usize::from(n - 1)]).collect();
        out.push_str(&names.join(","));
        out.push(' ');
    }
    out.push_str("*-*-* ");
    let (hour, minute) = s.time.split_once(':').expect("validated time");
    out.push_str(hour);
    if s.every_hours != 0 {
        out.push_str(&format!("/{}", s.every_hours));
    }
    out.push_str(&format!(":{minute}:00"));
    if s.zone != "local" {
        out.push(' ');
        out.push_str(&s.zone);
    }
    Ok(out)
}

fn weekday(name: &str) -> Option<u8> {
    WEEK.iter().position(|d| *d == name).map(|i| i as u8 + 1)
}

fn parse_calendar(text: &str) -> Option<Schedule> {
    let mut words = text.split_whitespace().peekable();
    let mut days = BTreeSet::new();
    if words.peek() == Some(&"*-*-*") {
        days.extend(1..=7);
    } else {
        for part in words.next()?.split(',') {
            if let Some((a, b)) = part.split_once("..") {
                let (first, last) = (weekday(a)?, weekday(b)?);
                if first > last {
                    return None;
                }
                days.extend(first..=last);
            } else {
                days.insert(weekday(part)?);
            }
        }
    }
    if words.next()? != "*-*-*" {
        return None;
    }
    let mut time = words.next()?.split(':');
    let hours = time.next()?;
    let minute = time.next()?;
    if time.next()? != "00" || time.next().is_some() {
        return None;
    }
    let (hour, every_hours) = match hours {
        "*" => ("00", 1),
        _ => match hours.split_once('/') {
            Some((start, period)) => {
                let every = period.parse().ok()?;
                if every == 0 {
                    return None;
                }
                (start, every)
            }
            None => (hours, 0),
        },
    };
    let zone = words.next().unwrap_or("local").to_string();
    if words.next().is_some() {
        return None;
    }
    let schedule = Schedule {
        days: days.into_iter().collect(),
        time: format!("{hour}:{minute}"),
        zone,
        every_hours,
    };
    validate(&schedule).ok()?;
    Some(schedule)
}

struct Timer {
    unit: String,
    path: PathBuf,
    owned: bool,
}

pub(crate) fn is_job_id(id: &str) -> bool {
    has_instance(id, "airgap-job@")
}

fn has_instance(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|token| {
        token.len() == 16
            && token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl Timer {
    fn new(id: &str) -> Result<Self, String> {
        let owned = is_job_id(id) || has_instance(id, "airgap-archive@");
        let known = !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && (crate::jobs::existing_timer(id) || id == "airgap-updates");
        if !owned && !known {
            return Err("Unknown backup timer.".into());
        }
        let unit = format!("{id}.timer");
        let path = if owned {
            Path::new(UNITS).join(&unit)
        } else {
            Path::new(UNITS).join(format!("{unit}.d/90-airgap-console.conf"))
        };
        Ok(Self { unit, path, owned })
    }

    fn show(&self) -> Result<State, String> {
        let result = systemctl(&[
            "show",
            "--no-pager",
            "--property=LoadState,UnitFileState,ActiveState,FragmentPath,TimersCalendar,TimersMonotonic,NextElapseUSecRealtime,LastTriggerUSec,RandomizedDelayUSec",
            &self.unit,
        ])?;
        State::parse(&result)
    }

    fn contents(&self, expression: &str) -> String {
        if self.owned {
            let id = self.unit.trim_end_matches(".timer");
            format!(
                "{OWNER}[Unit]\nDescription=Airgap backup schedule {id}\n\n[Timer]\nUnit={id}.service\nOnCalendar={expression}\n\n[Install]\nWantedBy=timers.target\n"
            )
        } else {
            format!("{OWNER}[Timer]\nOnCalendar=\nOnCalendar={expression}\n")
        }
    }

    fn file(&self) -> Result<Option<Vec<u8>>, String> {
        if self.path.parent().is_some_and(|dir| dir.is_symlink()) {
            return Err("The timer configuration directory is a symlink.".into());
        }
        match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.file_type().is_file() && meta.len() <= 16_384 => {
                let bytes = fs::read(&self.path).map_err(|e| e.to_string())?;
                if !bytes.starts_with(OWNER.as_bytes()) {
                    return Err("The timer configuration belongs to another administrator.".into());
                }
                Ok(Some(bytes))
            }
            Ok(_) => Err("The timer configuration is not an Airgap file.".into()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set_file(&self, bytes: Option<&[u8]>) -> Result<(), String> {
        if let Some(bytes) = bytes {
            fs::create_dir_all(self.path.parent().expect("systemd unit directory"))
                .map_err(|e| e.to_string())?;
            sys::write_atomic(
                self.path.to_str().expect("ASCII systemd unit path"),
                bytes,
                0o644,
                None,
            )?;
        } else if let Err(e) = fs::remove_file(&self.path)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(e.to_string());
        }
        Ok(())
    }

    fn set_active(&self, state: &State, active: bool) -> Result<(), String> {
        if state.active() != active {
            systemctl(&[if active { "start" } else { "stop" }, &self.unit])?;
        }
        Ok(())
    }

    fn set_enabled(&self, state: &State, desired: &str) -> Result<(), String> {
        if state.file_state == desired {
            return Ok(());
        }
        if state.installed() && has_install_also(&systemctl(&["cat", &self.unit])?) {
            return Err(
                "This timer also installs another unit. Its boot setting cannot be changed here."
                    .into(),
            );
        }
        if state.enabled() {
            let scope = (state.file_state == "enabled-runtime").then_some("--runtime");
            self.enable_command("disable", scope)?;
        }
        if matches!(desired, "enabled" | "enabled-runtime") {
            self.enable_command(
                "enable",
                (desired == "enabled-runtime").then_some("--runtime"),
            )?;
        }
        Ok(())
    }

    fn enable_command(&self, verb: &str, scope: Option<&str>) -> Result<(), String> {
        let mut args = vec![verb];
        args.extend(scope);
        args.extend(["--no-reload", &self.unit]);
        systemctl(&args).map(|_| ())
    }

    fn check_owned(&self, state: &State, original: Option<&[u8]>) -> Result<(), String> {
        if self.owned
            && state.installed()
            && (original.is_none() || Path::new(&state.fragment) != self.path.as_path())
        {
            return Err("The installed timer is not managed by Airgap Console.".into());
        }
        Ok(())
    }
}

fn has_install_also(text: &str) -> bool {
    let mut install = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            // systemctl cat starts each file with its name. Each file has its own sections.
            if line.starts_with("# /") {
                install = false;
            }
        } else if line.starts_with('[') {
            install = line == "[Install]";
        } else if install
            && line
                .split_once('=')
                .is_some_and(|(key, value)| key.trim() == "Also" && !value.trim().is_empty())
        {
            return true;
        }
    }
    false
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    sys::output(sys::cmd("systemctl")?.args(args))
}

#[derive(Default)]
struct State {
    load: String,
    active_state: String,
    file_state: String,
    fragment: String,
    calendar: Vec<String>,
    monotonic: Vec<String>,
    next: String,
    last: String,
    jitter: String,
}

impl State {
    fn parse(text: &str) -> Result<Self, String> {
        let props = parse::systemctl_show(text)
            .into_iter()
            .next()
            .ok_or("No timer status returned by systemd.")?;
        let get = |key| props.get(key).map(String::as_str).unwrap_or_default();
        if get("LoadState").is_empty() {
            return Err("Systemd did not report the timer's load state.".into());
        }
        Ok(Self {
            load: get("LoadState").into(),
            active_state: get("ActiveState").into(),
            file_state: get("UnitFileState").into(),
            fragment: get("FragmentPath").into(),
            calendar: parse::calendars(get("TimersCalendar")),
            monotonic: parse::monotonic(get("TimersMonotonic")),
            next: get("NextElapseUSecRealtime").into(),
            last: get("LastTriggerUSec").into(),
            jitter: get("RandomizedDelayUSec").into(),
        })
    }

    fn installed(&self) -> bool {
        !matches!(self.load.as_str(), "" | "not-found")
    }

    fn enabled(&self) -> bool {
        matches!(self.file_state.as_str(), "enabled" | "enabled-runtime")
    }

    fn active(&self) -> bool {
        matches!(
            self.active_state.as_str(),
            "active" | "activating" | "reloading" | "refreshing"
        )
    }

    fn schedule(&self) -> Option<Schedule> {
        match self.calendar.as_slice() {
            [one] if self.monotonic.is_empty() => parse_calendar(one),
            _ => None,
        }
    }

    fn json(&self, error: Option<&str>) -> Value {
        let mut data = json!({
            "installed": self.installed(), "enabled": self.enabled(), "active": self.active(),
            "calendar": self.calendar, "schedule": self.schedule(), "next": self.next,
            "last": self.last, "jitter": self.jitter, "monotonic": self.monotonic,
        });
        if let Some(error) = error {
            data["error"] = json!(error);
        }
        data
    }

    fn configurable_state(&self) -> Result<(), String> {
        if self.load != "loaded"
            || !matches!(
                self.file_state.as_str(),
                "disabled" | "enabled" | "enabled-runtime"
            )
        {
            return Err("The timer is not loaded as an enabled or disabled unit.".into());
        }
        if !matches!(self.active_state.as_str(), "active" | "inactive" | "failed") {
            return Err("The timer is changing state. Try again once systemd settles.".into());
        }
        Ok(())
    }
}

pub fn view(id: &str) -> Value {
    match Timer::new(id).and_then(|timer| timer.show()) {
        Ok(state) => {
            let error = if state.installed() && state.load != "loaded" {
                Some("Systemd cannot load this timer.")
            } else if state.installed() && !state.monotonic.is_empty() {
                Some("This timer uses elapsed-time triggers. Pause and resume are available.")
            } else if state.installed() && state.schedule().is_none() {
                Some("The current calendar cannot be represented by the schedule editor.")
            } else {
                None
            };
            state.json(error)
        }
        Err(e) => State::default().json(Some(&e)),
    }
}

pub fn apply(id: &str, schedule: Option<&Schedule>, enabled: bool) -> Result<(), String> {
    let expression = schedule.map(calendar).transpose()?;
    let timer = Timer::new(id)?;
    let before = timer.show()?;
    let original = timer.file()?;
    timer.check_owned(&before, original.as_deref())?;
    if before.installed() {
        before.configurable_state()?;
        if schedule.is_some() && (before.calendar.is_empty() || !before.monotonic.is_empty()) {
            return Err("Only a calendar-only timer can be edited here.".into());
        }
    } else if !timer.owned || expression.is_none() {
        return Err("The backup timer is not installed.".into());
    }
    let desired = if enabled && before.file_state == "enabled-runtime" {
        "enabled-runtime"
    } else if enabled {
        "enabled"
    } else {
        "disabled"
    };
    let body = expression.as_deref().map(|expr| timer.contents(expr));
    let update_file = body
        .as_deref()
        .is_some_and(|text| Some(text.as_bytes()) != original.as_deref());
    transact(&timer, &before, original.as_deref(), update_file, || {
        if !enabled {
            timer.set_active(&before, false)?;
        }
        if update_file {
            timer.set_file(body.as_deref().map(str::as_bytes))?;
        }
        if update_file || !before.installed() {
            systemctl(&["daemon-reload"])?;
        }
        let loaded = timer.show()?;
        loaded.configurable_state()?;
        if let Some(expression) = &expression {
            let effective = loaded.schedule().as_ref().and_then(|s| calendar(s).ok());
            if effective.as_ref() != Some(expression) {
                return Err("Systemd did not load the requested calendar.".into());
            }
        }
        timer.set_enabled(&loaded, desired)?;
        if loaded.file_state != desired {
            systemctl(&["daemon-reload"])?;
        }
        let loaded = timer.show()?;
        timer.set_active(&loaded, enabled)?;
        let after = timer.show()?;
        if after.enabled() != enabled || after.active() != enabled {
            return Err("Systemd did not apply the requested timer state.".into());
        }
        if enabled && expression.is_some() && matches!(after.next.as_str(), "" | "n/a") {
            return Err("Systemd did not schedule a next firing.".into());
        }
        Ok(())
    })
}

/// Turns a timer that the package brings switched off on or off, and leaves it alone when it
/// already is as wanted.
pub(crate) fn switch(unit: &str, on: bool) -> Result<(), String> {
    let now = systemctl(&[
        "show",
        "--property=UnitFileState,ActiveState",
        "--value",
        unit,
    ])?;
    if now.lines().any(|l| l == "active") != on {
        systemctl(&[if on { "enable" } else { "disable" }, "--now", unit])?;
    }
    Ok(())
}

pub fn remove(id: &str) -> Result<(), String> {
    let timer = Timer::new(id)?;
    if !timer.owned {
        return Err("Only a timer created by Airgap Console can be removed.".into());
    }
    let before = timer.show()?;
    let original = timer.file()?;
    timer.check_owned(&before, original.as_deref())?;
    if !before.installed() && original.is_none() {
        return Ok(());
    }
    if before.installed() {
        before.configurable_state()?;
    }
    transact(&timer, &before, original.as_deref(), true, || {
        timer.set_active(&before, false)?;
        timer.set_enabled(&before, "disabled")?;
        timer.set_file(None)?;
        systemctl(&["daemon-reload"])?;
        if timer.show()?.installed() {
            return Err("Systemd still reports an installed timer.".into());
        }
        Ok(())
    })
}

fn transact(
    timer: &Timer,
    before: &State,
    original: Option<&[u8]>,
    changes_file: bool,
    apply: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let Err(error) = apply() else {
        return Ok(());
    };
    let restore = (|| {
        if !before.installed() {
            let loaded = timer.show()?;
            timer.set_active(&loaded, false)?;
            timer.set_enabled(&loaded, "disabled")?;
        }
        if changes_file {
            timer.set_file(original)?;
            systemctl(&["daemon-reload"])?;
        }
        if before.installed() {
            let loaded = timer.show()?;
            timer.set_enabled(&loaded, &before.file_state)?;
            if loaded.file_state != before.file_state {
                systemctl(&["daemon-reload"])?;
            }
            timer.set_active(&timer.show()?, before.active())?;
        }
        let restored = timer.show()?;
        if restored.installed() != before.installed()
            || restored.active() != before.active()
            || (before.installed()
                && (restored.file_state != before.file_state
                    || restored.calendar != before.calendar
                    || restored.monotonic != before.monotonic))
        {
            return Err("Systemd did not restore the prior timer state.".into());
        }
        Ok::<(), String>(())
    })();
    match restore {
        Ok(()) => Err(error),
        Err(rollback) => Err(format!("{error} Rollback failed. {rollback}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_calendar_shapes() {
        for text in [
            "*-*-* 01:00:00 America/Chicago",
            "Sun *-*-* 05:00:00 America/Chicago",
            "*-*-* 00/6:20:00",
            "Mon,Wed,Sat *-*-* 05:00:00 UTC",
        ] {
            let schedule = parse_calendar(text).unwrap();
            assert_eq!(calendar(&schedule).unwrap(), text);
        }
        assert_eq!(
            parse_calendar("Mon..Fri *-*-* *:10:00").unwrap().days,
            vec![1, 2, 3, 4, 5]
        );
        assert!(parse_calendar("*-*-01 00:00:00").is_none());
        assert!(parse_calendar("*-*-* *:00/15:00").is_none());
        assert!(parse_calendar("*-*-* 00:00:27 UTC").is_none());
        assert!(parse_calendar("*-*-* 00:00:00 ../etc").is_none());
        assert!(parse_calendar("*-*-* 00:00:00 zone.tab").is_none());
    }

    #[test]
    fn calendar_round_trips_every_day_set_and_interval() {
        for mask in 1..128 {
            for every_hours in PERIODS {
                let schedule = Schedule {
                    days: (1..=7).filter(|day| mask & (1 << (day - 1)) != 0).collect(),
                    time: "00:27".into(),
                    zone: "UTC".into(),
                    every_hours,
                };
                assert_eq!(
                    parse_calendar(&calendar(&schedule).unwrap()),
                    Some(schedule)
                );
            }
        }
    }

    #[test]
    fn mixed_schedule_retains_observed_state() {
        let state = State::parse("LoadState=loaded\nUnitFileState=enabled\nActiveState=active\nTimersCalendar={ OnCalendar=*-*-* 00/6:20:00 ; next_elapse=... }\nTimersMonotonic={ OnBootUSec=2min ; next_elapse=... }\nNextElapseUSecRealtime=next time\nLastTriggerUSec=previous time\nRandomizedDelayUSec=5min\n").unwrap();
        let data = state.json(None);
        assert_eq!(data["schedule"], Value::Null);
        assert_eq!(data["calendar"], json!(["*-*-* 00/6:20:00"]));
        assert_eq!(data["enabled"], true);
        assert_eq!(data["active"], true);
        assert_eq!(data["next"], "next time");
        assert_eq!(data["last"], "previous time");
        assert_eq!(data["jitter"], "5min");
    }

    #[test]
    fn new_timer_targets_only_its_matching_service() {
        let id = "airgap-job@0123456789abcdef";
        let timer = Timer::new(id).unwrap();
        assert_eq!(timer.path, Path::new(UNITS).join(format!("{id}.timer")));
        assert!(timer.contents("*-*-* 02:00:00").contains(&format!(
            "[Timer]\nUnit={id}.service\nOnCalendar=*-*-* 02:00:00"
        )));
        assert!(
            timer
                .contents("*-*-* 02:00:00")
                .ends_with("[Install]\nWantedBy=timers.target\n")
        );
        for invalid in [
            "../../x",
            "airgap-job@0123456789ABCDEF",
            "airgap-job@0123456789abcdef.timer",
            "airgap-job@0123456789abcde",
            "dbus",
        ] {
            assert!(Timer::new(invalid).is_err());
        }
    }

    #[test]
    fn existing_timer_drop_in_only_replaces_calendar() {
        let timer = Timer {
            unit: "backup.timer".into(),
            path: PathBuf::new(),
            owned: false,
        };
        assert_eq!(
            timer.contents("*-*-* 05:00:00 UTC"),
            format!("{OWNER}[Timer]\nOnCalendar=\nOnCalendar=*-*-* 05:00:00 UTC\n")
        );
    }

    #[test]
    fn install_dependencies_cannot_change_other_units() {
        assert!(has_install_also(
            "# /etc/systemd/system/x.timer\n[Install]\n Also = companion.service\n"
        ));
        assert!(!has_install_also(
            "[Timer]\nUnit=companion.service\n[Install]\nWantedBy=timers.target\n"
        ));
    }
}
