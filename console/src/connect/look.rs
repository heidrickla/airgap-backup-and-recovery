//! What answers at an address, before anyone signs in.
use super::{Context, Look, Outcome, Res, hypervisor, server};
use serde_json::{Value, json};

/// Each looks for its own kind of system and returns `{kind, fingerprint}` if one answers. The
/// first answer counts: a hypervisor also answers SSH like any Linux server.
const KINDS: &[fn(&mut Context, &str) -> Option<Value>] = &[hypervisor::look, server::look];

/// The kinds of system that answer and the fingerprint the person has to accept.
pub fn look(ctx: &mut Context, task: &Look) -> Res<Outcome> {
    let found = KINDS.iter().find_map(|kind| kind(ctx, &task.address));
    let found: Vec<_> = found.into_iter().collect();
    let message = match found.len() {
        0 => format!(
            "Nothing at {} answers in a way Airgap knows. Check the address, and that the system is on.",
            task.address
        ),
        _ => format!("Found a system at {}.", task.address),
    };
    Ok(Outcome::new(
        message,
        json!({"address":task.address,"found":found}),
    ))
}
