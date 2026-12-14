//! Encrypt a known set of Airgap settings and prepare an inactive recovery tree.
mod crypto;
mod settings;
#[cfg(test)]
mod tests;

use crate::{cloud, destinations, jobs, media, paths, repository, site, sources, timers};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
};

pub(crate) use crypto::{KEY_FILE_LEN, MAX_ARCHIVE};
pub(crate) type Res<T> = Result<T, String>;
const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
const FORMAT: u8 = 1;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    schema: u8,
    site: settings::Site,
    console: Option<settings::Console>,
    jobs: Option<jobs::Jobs>,
    sources: Option<sources::Catalog>,
    destinations: Option<cloud::Registry>,
    primary: Option<repository::Selection>,
    schedules: timers::portable::Settings,
}

#[derive(Serialize)]
pub(crate) struct Preview {
    pub id: String,
    schema: u8,
    files: Vec<String>,
    jobs: Vec<String>,
    sources: usize,
    destinations: usize,
    schedules: BTreeMap<String, SchedulePreview>,
}

#[derive(Serialize)]
struct SchedulePreview {
    calendar: Option<String>,
    enabled_at_source: bool,
}

pub(crate) struct Verified {
    pub preview: Preview,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

fn rooted(root: &Path, absolute: &str) -> PathBuf {
    root.join(absolute.trim_start_matches('/'))
}

fn read_file(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return Err(io::Error::other(
            "expected a regular file within the size limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::other("file exceeds the size limit"));
    }
    Ok(bytes)
}

fn read_settings<T: DeserializeOwned>(path: &Path, label: &str) -> Res<Option<T>> {
    let bytes = match read_file(path, MAX_PAYLOAD) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(format!("Cannot read the {label} settings.")),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| format!("The {label} settings contain invalid or unsupported fields."))
}

impl Bundle {
    fn capture(root: &Path, site_file: &Path) -> Res<Self> {
        let site = read_settings(site_file, "site")?.ok_or("The site configuration is missing.")?;
        let console = read_settings(&rooted(root, paths::CONSOLE_CONFIG), "console")?;
        let jobs = read_settings(&rooted(root, jobs::FILE), "job")?;
        let sources = read_settings(&rooted(root, sources::CATALOG), "inventory source")?;
        let destinations = read_settings(&rooted(root, cloud::CONFIG), "destination")?;
        let primary = read_settings(
            &rooted(root, repository::SELECTION_PATH),
            "primary repository",
        )?;
        let ids = timers::portable::ids(
            jobs.as_ref().unwrap_or(&jobs::Jobs::new()),
            destinations.as_ref(),
        );
        Ok(Self {
            schema: FORMAT,
            site,
            console,
            jobs,
            sources,
            destinations,
            primary,
            schedules: timers::portable::capture(root, &ids)?,
        })
    }

    fn prepare(&mut self, id: String) -> Res<Verified> {
        if self.schema != FORMAT {
            return Err("Unsupported configuration schema.".into());
        }
        self.site.validate()?;
        if let Some(console) = &self.console {
            console.validate()?;
        }
        let default_jobs = jobs::Jobs::new();
        let jobs = self.jobs.as_ref().unwrap_or(&default_jobs);
        jobs::validate_portable(jobs)?;
        let sources = self
            .sources
            .as_mut()
            .map(sources::portable::prepare)
            .transpose()?
            .unwrap_or(0);
        let destinations = match &self.destinations {
            Some(registry) => {
                validate_destinations(registry)?;
                registry.profiles.len()
            }
            None => 0,
        };
        if let Some(primary) = &self.primary {
            repository::validate_selection(primary)?;
        }
        let ids = timers::portable::ids(jobs, self.destinations.as_ref());
        let mut files = BTreeMap::new();
        let mut schedules = BTreeMap::new();
        for (id, setting) in &self.schedules {
            if !ids.contains(id) || (setting.schedule.is_none() && !setting.enabled_at_source) {
                return Err("The archive refers to a schedule without a supported job.".into());
            }
            if let Some((path, text)) = timers::portable::render(id, setting)? {
                files.insert(path, text.into_bytes());
            }
            schedules.insert(
                id.clone(),
                SchedulePreview {
                    calendar: setting
                        .schedule
                        .as_ref()
                        .map(timers::calendar)
                        .transpose()?,
                    enabled_at_source: setting.enabled_at_source,
                },
            );
        }
        add_config(&mut files, site::SITE_DEFAULT, Some(&self.site))?;
        add_config(&mut files, paths::CONSOLE_CONFIG, self.console.as_ref())?;
        add_config(&mut files, jobs::FILE, self.jobs.as_ref())?;
        add_config(&mut files, sources::CATALOG, self.sources.as_ref())?;
        add_config(&mut files, cloud::CONFIG, self.destinations.as_ref())?;
        add_config(
            &mut files,
            repository::SELECTION_PATH,
            self.primary.as_ref(),
        )?;
        let preview = Preview {
            schema: FORMAT,
            id,
            files: files
                .keys()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            jobs: jobs.keys().cloned().collect(),
            sources,
            destinations,
            schedules,
        };
        add_config(&mut files, "recovery.json", Some(&preview))?;
        Ok(Verified { preview, files })
    }
}

fn validate_destinations(registry: &cloud::Registry) -> Res<()> {
    if registry.profiles.len() > destinations::MAX_PROFILES
        || registry
            .primary
            .as_ref()
            .is_some_and(|id| !registry.profiles.get(id).is_some_and(cloud::Profile::is_b2))
        || registry.profiles.iter().any(|(id, p)| {
            !destinations::profile_id(id)
                || !destinations::valid_prefix(&p.prefix)
                || !destinations::connection_id(&p.connection)
                || !destinations::valid_connection(&p.binding)
                || p.name.trim().is_empty()
                || p.name.len() > 80
                || p.name.chars().any(char::is_control)
        })
    {
        return Err("Invalid saved archive destination settings.".into());
    }
    Ok(())
}

fn add_config<T: Serialize>(
    files: &mut BTreeMap<PathBuf, Vec<u8>>,
    path: &str,
    value: Option<&T>,
) -> Res<()> {
    if let Some(value) = value {
        let bytes =
            serde_json::to_vec_pretty(value).map_err(|_| "Cannot encode recovery settings.")?;
        files.insert(PathBuf::from(path.trim_start_matches('/')), bytes);
    }
    Ok(())
}

pub(crate) fn export(key_file: &[u8]) -> Res<Vec<u8>> {
    export_from(Path::new("/"), Path::new(&site::path()), key_file)
}

fn export_from(root: &Path, site_file: &Path, key_file: &[u8]) -> Res<Vec<u8>> {
    let key = crypto::key(key_file)?;
    let capture = || -> Res<Vec<u8>> {
        let mut bundle = Bundle::capture(root, site_file)?;
        bundle.prepare(String::new())?;
        serde_json::to_vec(&bundle).map_err(|_| "Cannot encode configuration archive.".into())
    };
    let bytes = capture()?;
    if bytes != capture()? {
        return Err("The configuration changed during export. Try again once edits finish.".into());
    }
    crypto::seal(bytes, key)
}

pub(crate) fn verify(mut archive: Vec<u8>, key_file: &[u8]) -> Res<Verified> {
    let id = repository::checksum(&archive);
    let plaintext = crypto::open(&mut archive, crypto::key(key_file)?)?;
    let mut bundle: Bundle = serde_json::from_slice(plaintext)
        .map_err(|_| "The authenticated archive contains invalid or unsupported settings.")?;
    bundle.prepare(id)
}

fn new_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

fn parent(path: &Path) -> Res<&Path> {
    path.parent()
        .map(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        })
        .ok_or_else(|| "Choose a new path inside an existing directory.".into())
}

struct Pending(PathBuf);

impl Pending {
    fn new(parent: &Path) -> Res<Self> {
        let token = crypto::random::<16>()?
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let path = parent.join(format!(".airgap-recovery-{token}"));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| "Cannot create a private recovery directory.")?;
        Ok(Self(path))
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn publish(source: &Path, target: &Path) -> Res<()> {
    media::rename_new(source, target).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            "The output already exists. Choose an unused path.".into()
        } else {
            format!("Cannot publish the new output: {e}")
        }
    })?;
    File::open(parent(target)?)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| "The output was created but its directory could not be synced.".into())
}

impl Verified {
    pub(crate) fn prepare_at(&self, target: &Path) -> Res<()> {
        let pending = Pending::new(parent(target)?)?;
        let mut dirs = BTreeSet::new();
        for (relative, bytes) in &self.files {
            let path = pending.0.join(relative);
            let dir = parent(&path)?;
            fs::create_dir_all(dir)
                .and_then(|()| new_file(&path, bytes))
                .map_err(|_| "Cannot write the recovery tree.")?;
            dirs.extend(
                dir.ancestors()
                    .take_while(|p| p.starts_with(&pending.0))
                    .map(Path::to_path_buf),
            );
        }
        for dir in dirs.iter().rev() {
            File::open(dir)
                .and_then(|f| f.sync_all())
                .map_err(|_| "Cannot sync the recovery tree.")?;
        }
        publish(&pending.0, target)
    }
}

fn save(path: &Path, bytes: &[u8]) -> Res<()> {
    let pending = Pending::new(parent(path)?)?;
    let file = pending.0.join("output");
    new_file(&file, bytes).map_err(|_| "Cannot write the output file.")?;
    publish(&file, path)
}

fn run(args: &[String]) -> Res<()> {
    match args {
        [op, file] if op == "keygen" => save(Path::new(file), &crypto::key_file()?),
        [op, file, key] | [op, file, key, _] if op == "export" => {
            let root = args.get(3).map(Path::new).unwrap_or(Path::new("/"));
            let site_file = if args.len() == 3 { PathBuf::from(site::path()) } else { rooted(root, site::SITE_DEFAULT) };
            let key = read_file(Path::new(key), KEY_FILE_LEN).map_err(|_| "Cannot read recovery key file.")?;
            save(Path::new(file), &export_from(root, &site_file, &key)?)
        }
        [op, file, key] | [op, file, key, _] if (op == "preview" && args.len() == 3) || (op == "prepare" && args.len() == 4) => {
            let key = read_file(Path::new(key), KEY_FILE_LEN).map_err(|_| "Cannot read recovery key file.")?;
            let archive = read_file(Path::new(file), MAX_ARCHIVE).map_err(|_| "Cannot read configuration archive.")?;
            let verified = verify(archive, &key)?;
            if let Some(target) = args.get(3) {
                verified.prepare_at(Path::new(target))?;
            }
            let json = serde_json::to_string_pretty(&verified.preview).map_err(|_| "Cannot render the archive preview.")?;
            writeln!(io::stdout().lock(), "{json}").map_err(|_| "Cannot write the archive preview.".into())
        }
        _ => Err("Usage: airgap-console portable keygen KEY | export ARCHIVE KEY [SOURCE_ROOT] | preview ARCHIVE KEY | prepare ARCHIVE KEY NEW_DIRECTORY".into()),
    }
}

pub fn command(args: &[String]) -> ExitCode {
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("portable: {error}");
            ExitCode::FAILURE
        }
    }
}
