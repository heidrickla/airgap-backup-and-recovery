//! Hyper-V exports carry an identity-bound file inventory and per-file SHA-256.
use super::{
    Res, Target,
    wire::{self, Subject},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

const HEADER_LIMIT: u64 = 1 << 20;
const FILE_LIMIT: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::sources) struct Settings {
    #[serde(default)]
    pub(super) restore: bool,
}

pub(in crate::sources) fn guid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
        && value != "00000000-0000-0000-0000-000000000000"
        && value != "ffffffff-ffff-ffff-ffff-ffffffffffff"
}

pub(super) fn valid_destination(value: &str, original: &str) -> bool {
    crate::validate::name_ok(value, 64) && !value.eq_ignore_ascii_case(original)
}

fn connection(target: &Target) -> Res<(&str, Subject)> {
    let settings = target
        .profile
        .native
        .as_ref()
        .ok_or("No Hyper-V native connection")?;
    let alias = settings
        .ssh
        .as_deref()
        .ok_or("No Hyper-V native SSH alias")?;
    if target.instance.as_deref().is_none_or(|host| !guid(host))
        || !guid(&target.identity)
        || target.object != target.identity
    {
        return Err("Hyper-V host or VM identity is unavailable. Rescan the source.".into());
    }
    Ok((alias, Subject::new(target, None)))
}

pub(super) fn preflight(target: &Target) -> Res<()> {
    let (alias, subject) = connection(target)?;
    wire::check(alias, subject)
}

pub(super) fn capture(target: &Target, output: &Path) -> Res<()> {
    let (alias, subject) = connection(target)?;
    wire::capture(alias, Subject::new(target, None), output)?;
    verify_file(output, &subject)
}

pub(super) fn restore(target: &Target, input: &Path, destination: &str) -> Res<String> {
    let (alias, subject) = connection(target)?;
    if !valid_destination(destination, &target.name) {
        return Err("Choose a distinct Hyper-V copy name".into());
    }
    verify_file(input, &subject)?;
    let id = wire::restore(alias, subject, input, destination, None)?;
    if !guid(&id) || id == target.identity {
        return Err("Hyper-V did not confirm a distinct virtual machine ID".into());
    }
    Ok(format!(
        "Restored {destination} as {id}. The VM is off with all network adapters disconnected."
    ))
}

fn verify_file(path: &Path, subject: &Subject) -> Res<()> {
    let file = File::open(path).map_err(|_| "Cannot open the Hyper-V export bundle")?;
    verify(&mut BufReader::new(file), subject)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    host: String,
    vm: String,
    configuration: String,
    disks: Vec<String>,
    files: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    bytes: u64,
}

fn secure_path(path: &str) -> bool {
    let mut parts = path.split('/');
    let root = parts.next();
    matches!(
        root,
        Some("Virtual Machines" | "Virtual Hard Disks" | "Snapshots")
    ) && path.len() <= 1024
        && parts.clone().count() > 0
        && parts.all(|part| {
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            let reserved_port = stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|n| {
                    matches!(
                        n,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                });
            !part.is_empty()
                && !part.starts_with(' ')
                && !part.ends_with(['.', ' '])
                && !part
                    .chars()
                    .any(|c| c.is_control() || "<>:\"\\|?*".contains(c))
                && !matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                )
                && !reserved_port
        })
}

fn is_disk(path: &str) -> bool {
    path.starts_with("Virtual Hard Disks/")
        && path.rsplit_once('.').is_some_and(|(_, ext)| {
            ["vhdx", "vhd", "avhdx", "avhd"]
                .iter()
                .any(|x| ext.eq_ignore_ascii_case(x))
        })
}

impl Manifest {
    fn validate(&self, subject: &Subject) -> Res<()> {
        let expected_config = format!("Virtual Machines/{}.vmcx", self.vm);
        if self.version != 1
            || !guid(&self.host)
            || !guid(&self.vm)
            || self.vm != subject.identity
            || self.vm != subject.object
            || Some(self.host.as_str()) != subject.instance.as_deref()
            || !self.configuration.eq_ignore_ascii_case(&expected_config)
            || self.files.is_empty()
            || self.files.len() > FILE_LIMIT
        {
            return Err("The Hyper-V export does not identify the selected host and VM".into());
        }
        let mut exact = BTreeSet::new();
        let mut folded = BTreeSet::new();
        for file in &self.files {
            if !secure_path(&file.path)
                || file.bytes == 0
                || file.bytes > i64::MAX as u64
                || !folded.insert(file.path.to_uppercase())
            {
                return Err("Invalid or duplicate file in the Hyper-V export".into());
            }
            exact.insert(file.path.as_str());
        }
        if folded.iter().any(|path| {
            path.match_indices('/')
                .any(|(n, _)| folded.contains(&path[..n]))
        }) {
            return Err("A Hyper-V export file conflicts with a directory".into());
        }
        let disks: BTreeSet<_> = self.disks.iter().map(String::as_str).collect();
        if !exact.contains(self.configuration.as_str())
            || disks.len() != self.disks.len()
            || disks
                .iter()
                .any(|path| !is_disk(path) || !exact.contains(path))
        {
            return Err(
                "The Hyper-V export is missing its VM configuration or one of its virtual disks"
                    .into(),
            );
        }
        Ok(())
    }
}

fn verify(input: &mut dyn BufRead, subject: &Subject) -> Res<()> {
    let mut header = Vec::new();
    input
        .take(HEADER_LIMIT)
        .read_until(b'\n', &mut header)
        .map_err(|_| "Cannot read the Hyper-V export manifest")?;
    if header.last() != Some(&b'\n') {
        return Err("The Hyper-V export manifest is incomplete".into());
    }
    let manifest: Manifest =
        serde_json::from_slice(&header).map_err(|_| "Invalid Hyper-V export manifest")?;
    manifest.validate(subject)?;
    let mut buffer = vec![0u8; 1 << 20];
    for file in manifest.files {
        let mut body = input.take(file.bytes);
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        while body.limit() != 0 {
            let n = body
                .read(&mut buffer)
                .map_err(|_| "Cannot read the Hyper-V export file")?;
            if n == 0 {
                return Err("The Hyper-V export ended inside a file".into());
            }
            hash.update(&buffer[..n]);
        }
        let mut recorded = [0u8; 32];
        input
            .read_exact(&mut recorded)
            .map_err(|_| "The Hyper-V export is missing a file digest")?;
        if hash.finish().as_ref() != recorded {
            return Err("The Hyper-V export failed file verification".into());
        }
    }
    wire::no_extra(input)
}

#[cfg(test)]
mod tests;
