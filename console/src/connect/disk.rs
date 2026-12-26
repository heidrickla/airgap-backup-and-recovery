//! Disks in this server.
use super::{
    Context, Outcome, Remove, Res, UseDisk,
    registry::Mount,
    storage::{
        disk::{self, UseDisk as Request},
        flow::{self, Setup},
        host::Server,
        mount,
    },
};
use serde_json::{Value, json};

/// Each row also has `disk` and `confirm`, for `UseDisk`.
pub fn list(ctx: &mut Context) -> Res<Outcome> {
    // A setup that is running holds the lock, and needs nothing finished for it.
    if let Ok(lock) = mount::exclusive(&Server) {
        match flow::adopt(&Server, &lock) {
            Ok(Some(name)) => ctx.say(&format!("{name} from an earlier try is now in the list.")),
            Ok(None) => (),
            Err(error) => ctx.say(&error),
        }
    }
    let disks = disk::list(&Server)?
        .into_iter()
        .map(|disk| {
            let mut row = serde_json::to_value(&disk).map_err(|e| e.to_string())?;
            row["disk"] = json!(disk.device.trim_start_matches("/dev/"));
            row["confirm"] = json!(disk.can_format.then(|| disk::confirmation(&disk)));
            Ok(row)
        })
        .collect::<Res<Vec<Value>>>()?;
    Ok(Outcome::new(
        match disks.len() {
            1 => "Found 1 disk in this server.".into(),
            n => format!("Found {n} disks in this server."),
        },
        json!({ "disks": disks }),
    ))
}

pub fn connect(ctx: &mut Context, task: &UseDisk) -> Res<Outcome> {
    let setup = Setup::begin(&task.revision, &task.name)?;
    ctx.say(if task.format {
        "Checking that the disk is still empty, then formatting it."
    } else {
        "Checking the disk. Nothing on it is erased."
    });
    let mount = disk::use_disk(
        &setup.host,
        &setup.lock,
        &Request {
            id: &setup.id,
            name: &task.name,
            device: &format!("/dev/{}", task.disk),
            identity: &task.identity,
            format: task.format,
            confirm: &task.confirm,
            registered: &setup.registered,
        },
    )?;
    setup.finish(ctx, &mount, &[])
}

pub fn remove(ctx: &mut Context, task: &Remove, mount: &Mount) -> Res<Outcome> {
    flow::remove(ctx, task, mount)
}
