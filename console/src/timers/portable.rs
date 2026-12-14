use super::*;
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Setting {
    pub schedule: Option<Schedule>,
    pub enabled_at_source: bool,
}

pub(crate) type Settings = BTreeMap<String, Setting>;

pub(crate) fn ids(
    jobs: &crate::jobs::Jobs,
    registry: Option<&crate::cloud::Registry>,
) -> BTreeSet<String> {
    let mut ids: BTreeSet<_> = crate::jobs::EXISTING
        .iter()
        .map(|(id, _)| (*id).into())
        .collect();
    ids.extend(jobs.keys().cloned());
    if let Some(registry) = registry {
        ids.extend(
            registry
                .profiles
                .keys()
                .map(|id| format!("airgap-archive@{id}")),
        );
    }
    ids
}

pub(crate) fn capture(root: &Path, ids: &BTreeSet<String>) -> Result<Settings, String> {
    let mut result = Settings::new();
    for id in ids {
        let mut timer = Timer::new(id)?;
        timer.path = root.join(timer.path.strip_prefix("/").expect("absolute timer path"));
        let schedule = match timer.file()? {
            Some(bytes) => {
                let text =
                    std::str::from_utf8(&bytes).map_err(|_| "Invalid managed backup schedule.")?;
                let schedule = text
                    .lines()
                    .filter_map(|line| line.strip_prefix("OnCalendar="))
                    .find_map(parse_calendar)
                    .ok_or("Invalid managed backup schedule.")?;
                if timer.contents(&calendar(&schedule)?) != text {
                    return Err(format!(
                        "Schedule {id} includes unsupported local systemd directives."
                    ));
                }
                Some(schedule)
            }
            None => None,
        };
        let link = root
            .join("etc/systemd/system/timers.target.wants")
            .join(&timer.unit);
        let enabled_at_source =
            fs::read_link(link).is_ok_and(|target| target.file_name() == Some(timer.unit.as_ref()));
        if schedule.is_some() || enabled_at_source {
            result.insert(
                id.clone(),
                Setting {
                    schedule,
                    enabled_at_source,
                },
            );
        }
    }
    Ok(result)
}

pub(crate) fn render(id: &str, setting: &Setting) -> Result<Option<(PathBuf, String)>, String> {
    let timer = Timer::new(id)?;
    setting
        .schedule
        .as_ref()
        .map(|schedule| {
            let text = timer.contents(&calendar(schedule)?);
            Ok((
                timer
                    .path
                    .strip_prefix("/")
                    .expect("absolute timer path")
                    .to_path_buf(),
                text,
            ))
        })
        .transpose()
}
