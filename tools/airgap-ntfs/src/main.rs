#[cfg(windows)]
fn run() -> anyhow::Result<()> {
    use airgap_ntfs::{stage, windows::Shadow};
    use std::path::Path;

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let text = |i: usize| {
        args[i]
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid Unicode"))
    };
    let previous = match args.len() {
        3 => None,
        5 => Some((Path::new(&args[3]), text(4)?)),
        _ => anyhow::bail!("usage: airgap-ntfs DEVICE SUBTREE NEW_STAGE [PRIOR_MANIFEST SHA256]"),
    };
    let shadow = Shadow::new(text(0)?, text(1)?)?;
    let result = stage(&shadow, Path::new(&args[2]), previous)?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

#[cfg(not(windows))]
fn run() -> anyhow::Result<()> {
    anyhow::bail!("airgap-ntfs requires a Windows VSS shadow copy")
}

fn main() -> anyhow::Result<()> {
    run()
}
