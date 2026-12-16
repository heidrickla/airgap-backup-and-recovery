mod model;
mod operations;
mod replication;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

use model::{Blob, Method, Plan, PointFormat, Result};
use operations::Review;
use ring::digest;
use serde::Serialize;
use std::env;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("airgap-directory: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<()> {
    match args {
        [flag] if flag == "--version" => {
            println!("airgap-directory {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [flag] if flag == "--help" => {
            println!(
                "airgap-directory preview PLAN SIGNATURE PUBLIC_KEY\n\
                      airgap-directory stage PLAN SIGNATURE PUBLIC_KEY TARGET ARTIFACT\n\
                      airgap-directory verify-scope PLAN SIGNATURE PUBLIC_KEY REVIEW REVIEW_SIGNATURE"
            );
            #[cfg(windows)]
            println!(
                "airgap-directory windows STEP PLAN SIGNATURE TARGET CONFIRM_TARGET RECEIPT [REVIEW REVIEW_SIGNATURE]\n\
                 Steps: promote, bare-metal, verify, source (read-only on the selected source controller)\n\
                 airgap-directory windows readiness PLAN SIGNATURE TARGET CONFIRM_TARGET [REVIEW REVIEW_SIGNATURE] (read-only on the destination)"
            );
            Ok(())
        }
        [command, plan, sig, public] if command == "preview" => {
            let (plan, hash) = plan_from(plan, sig, public)?;
            print(
                &serde_json::json!({"schema":1,"plan":plan,"plan_sha256":hash,"domains":plan.selected_domains()?}),
            )
        }
        [command, plan, sig, public, review, review_sig] if command == "verify-scope" => {
            let (plan, hash) = plan_from(plan, sig, public)?;
            let review = review_from(review, review_sig, public)?;
            print(&replication::summary(&plan, &hash, &review, now())?)
        }
        [command, plan, sig, public, target, output] if command == "stage" => {
            let (plan, hash) = plan_from(plan, sig, public)?;
            let target = plan.target(target)?;
            let Method::Seed { point } = &target.method else {
                return Err("Only a selected first-controller point can be staged".into());
            };
            let artifact = Path::new(output);
            stage(&point.format, artifact)?;
            print(
                &serde_json::json!({"schema":1,"plan_sha256":hash,"target":target.id,"artifact_verified":true,"isolation":plan.isolation.id}),
            )
        }
        [command, step, plan, sig, target, confirm, args @ ..] if command == "windows" => {
            windows_run(step, plan, sig, target, confirm, args)
        }
        _ => Err("Run airgap-directory --help for command syntax".into()),
    }
}

fn plan_from(plan: &str, sig: &str, key: &str) -> Result<(Plan, String)> {
    let data = bounded(Path::new(plan), model::MAX_DOCUMENT)?;
    let signed = text(Path::new(sig), 256)?;
    let public = text(Path::new(key), 128)?;
    let plan: Plan = model::authenticate(&data, &signed, &public)?;
    plan.validate(now())?;
    Ok((plan, model::sha256(&data)))
}

fn review_from(review: &str, signature: &str, key: &str) -> Result<Review> {
    model::authenticate(
        &bounded(Path::new(review), model::MAX_DOCUMENT)?,
        &text(Path::new(signature), 256)?,
        &text(Path::new(key), 128)?,
    )
}

fn stage(point: &PointFormat, output: &Path) -> Result<()> {
    let expected = match point {
        PointFormat::AirgapNative {
            snapshot,
            lineage_identity,
            bundle,
        } => {
            ensure_new(output)?;
            let value = engine(
                Command::new("/usr/bin/airgap-engine")
                    .args(["native-read", snapshot])
                    .arg(output),
            );
            match value {
                Ok(meta)
                    if meta["snapshot"] == *snapshot
                        && meta["workload"]["lineage"]["identity"] == *lineage_identity
                        && meta["bytes"].as_u64() == Some(bundle.bytes) => {}
                _ => {
                    return Err(
                        "Airgap native readback did not match the signed recovery lineage".into(),
                    );
                }
            }
            bundle
        }
        PointFormat::AirgapArchive {
            stage,
            snapshot,
            index,
            bundle,
        } => {
            ensure_new(output)?;
            let verify = engine(
                Command::new("/usr/bin/airgap-engine")
                    .args(["recovery", "verify", stage, snapshot]),
            )?;
            if verify["snapshot"] != *snapshot || verify["verified"] != true {
                return Err("Airgap archive did not verify the selected snapshot".into());
            }
            engine(
                Command::new("/usr/bin/airgap-engine")
                    .args(["recovery", "restore", stage, snapshot, &index.to_string()])
                    .arg(output),
            )?;
            bundle
        }
        PointFormat::VmImage { bundle, .. } => bundle,
        PointFormat::BareMetal { files, .. } => {
            verify_inventory(output, files.keys().cloned().collect())?;
            for (index, (name, expected)) in files.iter().enumerate() {
                eprintln!(
                    "Checking recovery file {} of {} ({} bytes)",
                    index + 1,
                    files.len(),
                    expected.bytes
                );
                verify_blob(&safe_join(output, name)?, expected)?;
            }
            verify_inventory(output, files.keys().cloned().collect())?;
            return Ok(());
        }
    };
    verify_blob(output, expected)
}

fn ensure_new(path: &Path) -> Result<()> {
    if path.is_absolute()
        && matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        Ok(())
    } else {
        Err("Recovery output must be a new absolute path".into())
    }
}

fn engine(cmd: &mut Command) -> Result<serde_json::Value> {
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("Cannot invoke the fixed local Airgap engine: {e}"))?;
    if !out.status.success() {
        return Err(
            "Airgap engine could not verify or export the requested recovery artifact".into(),
        );
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|_| "Airgap engine did not return a recovery receipt".into())
}

fn verify_blob(path: &Path, expected: &Blob) -> Result<()> {
    let mut file = File::open(path).map_err(|e| format!("Cannot open recovery artifact: {e}"))?;
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("Cannot inspect recovery artifact: {e}"))?;
    if !meta.is_file() || reparse(&meta) || meta.len() != expected.bytes {
        return Err("Recovery artifact type or size differs from the signed point".into());
    }
    let mut total = 0u64;
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut bytes = [0u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut bytes)
            .map_err(|e| format!("Cannot verify recovery artifact: {e}"))?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > expected.bytes {
            return Err("Recovery artifact grew during verification".into());
        }
        hash.update(&bytes[..count]);
        if total >> 30 != (total - count as u64) >> 30 {
            eprintln!("SHA-256 read {total} of {} bytes", expected.bytes);
        }
    }
    if total != expected.bytes || model::hex_digest(hash.finish()) != expected.sha256 {
        return Err("Recovery artifact does not match the signed SHA-256".into());
    }
    Ok(())
}

fn reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
    if !root.is_absolute() || !model::relative(relative) {
        return Err("Expected an absolute point root and a safe artifact path".into());
    }
    let metadata = fs::symlink_metadata(root)
        .map_err(|_| "Cannot inspect the original recovery point root")?;
    if !metadata.is_dir() || reparse(&metadata) {
        return Err("Recovery point root must be a local directory".into());
    }
    let mut path = root.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
        let meta =
            fs::symlink_metadata(&path).map_err(|_| "An approved recovery file is unavailable")?;
        if reparse(&meta) {
            return Err("Recovery point contains a redirected file or directory".into());
        }
    }
    Ok(path)
}

fn verify_inventory(root: &Path, names: std::collections::BTreeSet<String>) -> Result<()> {
    let start = safe_join(root, "WindowsImageBackup")?;
    let mut work = vec![start];
    let mut found = std::collections::BTreeSet::new();
    let mut visited = 0;
    while let Some(dir) = work.pop() {
        for entry in
            fs::read_dir(dir).map_err(|_| "Cannot enumerate the reviewed Windows backup")?
        {
            let entry = entry.map_err(|_| "Cannot enumerate the reviewed Windows backup file")?;
            let path = entry.path();
            let metadata =
                fs::symlink_metadata(&path).map_err(|_| "Cannot inspect a Windows backup file")?;
            visited += 1;
            if reparse(&metadata) || visited > 4096 {
                return Err(
                    "Windows backup tree was redirected or exceeded its review limit".into(),
                );
            }
            if metadata.is_dir() {
                work.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or("Windows backup file path is invalid")?
                .replace('\\', "/");
            if !metadata.is_file() || !names.contains(&relative) {
                return Err("Windows backup has an unreviewed file".into());
            }
            found.insert(relative);
        }
    }
    if found != names {
        return Err("Windows backup files changed during review".into());
    }
    Ok(())
}

fn bounded(path: &Path, size: u64) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|e| format!("Cannot read recovery document: {e}"))?;
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("Cannot inspect recovery document: {e}"))?;
    if !meta.is_file() || reparse(&meta) {
        return Err("Recovery documents must be ordinary files".into());
    }
    let mut bytes = Vec::new();
    file.take(size + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Cannot read recovery document")?;
    if bytes.len() as u64 > size {
        return Err("Recovery document exceeds its size limit".into());
    }
    Ok(bytes)
}

fn text(path: &Path, size: u64) -> Result<String> {
    String::from_utf8(bounded(path, size)?).map_err(|_| "Invalid recovery document text".into())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn print(data: &impl Serialize) -> Result<()> {
    let value = serde_json::to_string(data).map_err(|_| "Cannot encode recovery result")?;
    println!("{value}");
    Ok(())
}

#[cfg(windows)]
fn windows_run(
    step: &str,
    plan: &str,
    signature: &str,
    target: &str,
    confirm: &str,
    args: &[String],
) -> Result<()> {
    use operations::{Outcome, Request, Step};
    if confirm != target {
        return Err("Confirm the exact signed destination identifier".into());
    }
    let home = windows::protected_home()?;
    let key_path = home.join("operator.pub");
    let key = key_path
        .to_str()
        .ok_or("Invalid local operator trust path")?;
    let (plan, hash) = plan_from(plan, signature, key)?;
    let target = plan.target(target)?;
    let readiness = step == "readiness";
    let (output, review) = if readiness {
        (None, args)
    } else {
        let (path, rest) = args.split_first().ok_or("Missing receipt path")?;
        let output = Path::new(path);
        ensure_new(output)?;
        (Some(output), rest)
    };
    if step == "source" {
        if !review.is_empty() || !matches!(target.method, Method::Replica { .. }) {
            return Err("Source evidence needs one signed replica target, without a review".into());
        }
        let output = output.ok_or("Missing source receipt path")?;
        let proof = windows::Windows::new(&home)?.source(&plan, target)?;
        let check = replication::SourceCheck {
            plan_sha256: hash.clone(),
            target: target.id.clone(),
            observed_at: now(),
            proof,
        };
        replication::check_source(&plan, &hash, target, &check, now())?;
        create_json(output, &check)?;
        return print(&check);
    }
    let review = match review {
        [] => None,
        [body, sig] => Some(review_from(body, sig, key)?),
        _ => return Err("Supply both review and detached review signature".into()),
    };
    let step = match step {
        "promote" => Step::Promote,
        "bare-metal" => Step::BareMetal,
        "verify" | "readiness" => Step::Verify,
        _ => return Err("Unknown Windows recovery step".into()),
    };
    let mut adapter = windows::Windows::new(&home)?;
    let request = || Request {
        plan: &plan,
        target,
        plan_sha256: &hash,
        step,
        review: review.as_ref(),
        now: now(),
    };
    if readiness {
        operations::readiness(&request(), &mut adapter)?;
        return print(
            &serde_json::json!({"target": target.id, "ready": true, "plan_sha256": hash}),
        );
    }
    let output = output.ok_or("Missing destination receipt path")?;
    if let (Step::BareMetal, Method::Seed { point }) = (step, &target.method)
        && let format @ PointFormat::BareMetal { volume, .. } = &point.format
    {
        adapter.check_media(&plan, target)?;
        stage(format, Path::new(&format!(r"{volume}\")))?;
    }
    let receipt = operations::execute(&request(), &mut adapter, || {
        let path = home.join(format!("attempt-{hash}-{}.json", target.id));
        create_json(
            &path,
            &serde_json::json!({"target":target.id,"step":step,"started_at":now()}),
        )
        .map_err(|_| {
            "This target already has an attempt for the signed plan; check its recovery state"
                .into()
        })
    })?;
    create_json(output, &receipt)?;
    print(&receipt)?;
    if matches!(
        receipt.outcome,
        Outcome::Contained | Outcome::ContainmentRequired
    ) {
        return Err(
            "Directory recovery did not pass. Keep the selected destination isolated".into(),
        );
    }
    Ok(())
}

#[cfg(not(windows))]
fn windows_run(_: &str, _: &str, _: &str, _: &str, _: &str, _: &[String]) -> Result<()> {
    Err("This recovery step runs on the selected isolated Windows destination".into())
}

#[cfg(windows)]
fn create_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("Cannot create recovery record: {e}"))?;
    serde_json::to_writer(&file, data).map_err(|_| "Cannot write recovery record")?;
    file.sync_all()
        .map_err(|e| format!("Cannot sync recovery record: {e}"))
}
