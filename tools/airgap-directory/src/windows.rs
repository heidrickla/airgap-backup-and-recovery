use crate::model::{Plan, Result, Target};
use crate::operations::{Adapter, Observation, Step};
use ring::rand::{SecureRandom, SystemRandom};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const ADAPTER: &str = include_str!("../windows-recovery.ps1");
const CHECK_TRUST: &str = r#"
$ErrorActionPreference = 'Stop'
$admin = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (!$admin.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { exit 1 }
$allowed = @('S-1-5-18', 'S-1-5-32-544')
foreach ($path in @((Split-Path -Parent $env:AIRGAP_DIRECTORY_HOME), $env:AIRGAP_DIRECTORY_HOME, (Join-Path $env:AIRGAP_DIRECTORY_HOME 'operator.pub'))) {
  $item = Get-Item -LiteralPath $path -Force
  if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { exit 1 }
  $acl = Get-Acl -LiteralPath $path
  if ($allowed -notcontains $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value) { exit 1 }
  $write = [Security.AccessControl.FileSystemRights]'Write, Delete, DeleteSubdirectoriesAndFiles, ChangePermissions, TakeOwnership'
  foreach ($ace in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
    if ($ace.AccessControlType -eq 'Allow' -and ($ace.FileSystemRights -band $write) -and ($allowed -notcontains $ace.IdentityReference.Value)) { exit 1 }
  }
}
"#;

pub(crate) fn protected_home() -> Result<PathBuf> {
    let root = env::var_os("ProgramData").ok_or("Windows ProgramData is unavailable")?;
    let home = PathBuf::from(root).join("Airgap").join("DirectoryRecovery");
    if !home.is_absolute() {
        return Err("Windows ProgramData is not an absolute local path".into());
    }
    let checked = powershell()?
        .env("AIRGAP_DIRECTORY_HOME", &home)
        .args(["-NonInteractive", "-Command", CHECK_TRUST])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Cannot check the local recovery trust directory: {e}"))?;
    if !checked.success() {
        return Err("The Windows recovery trust directory and operator key must be protected by Administrators or SYSTEM".into());
    }
    Ok(home)
}

pub(crate) struct Windows {
    scratch: PathBuf,
    media: Option<String>,
}

impl Windows {
    pub(crate) fn new(home: &Path) -> Result<Self> {
        let mut nonce = [0u8; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "Cannot allocate a recovery operation nonce")?;
        let scratch = home.join(format!("run-{}", crate::model::sha256(&nonce)));
        fs::create_dir(&scratch)
            .map_err(|e| format!("Cannot create protected recovery scratch directory: {e}"))?;
        let session = Self {
            scratch,
            media: None,
        };
        fs::write(session.scratch.join("adapter.ps1"), ADAPTER)
            .map_err(|e| format!("Cannot stage the fixed Windows recovery adapter: {e}"))?;
        Ok(session)
    }

    pub(crate) fn check_media(&mut self, plan: &Plan, target: &Target) -> Result<()> {
        let file = self.run("CheckMedia", plan, target, Step::BareMetal)?;
        self.media = Some(
            serde_json::from_slice(&crate::bounded(&file, 128)?)
                .map_err(|_| "Missing recovery media identifier")?,
        );
        Ok(())
    }

    pub(crate) fn source(
        &self,
        plan: &Plan,
        target: &Target,
    ) -> Result<crate::operations::Replication> {
        let file = self.run("Source", plan, target, Step::Verify)?;
        serde_json::from_slice(&crate::bounded(&file, crate::model::MAX_DOCUMENT)?)
            .map_err(|_| "Invalid local source replication evidence".into())
    }

    fn run(&self, action: &str, plan: &Plan, target: &Target, step: Step) -> Result<PathBuf> {
        let input = self.scratch.join(format!("{action}.json"));
        let output = self.scratch.join(format!("{action}-receipt.json"));
        crate::create_json(
            &input,
            &serde_json::json!({"isolation":plan.isolation,"forest":plan.forest,"issued_at":plan.issued_at,"targets":plan.targets,"target":target,"step":step,"media":self.media}),
        )?;
        let result = powershell()?
            .arg("-File")
            .arg(self.scratch.join("adapter.ps1"))
            .args(["-Action", action, "-RequestPath"])
            .arg(input)
            .arg("-ResultPath")
            .arg(&output)
            .status()
            .map_err(|e| format!("Cannot start the native Windows recovery adapter: {e}"))?;
        if !result.success() {
            return Err("The native Windows recovery adapter refused the operation".into());
        }
        Ok(output)
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

impl Adapter for Windows {
    fn now(&self) -> u64 {
        crate::now()
    }

    fn inspect(&mut self, plan: &Plan, target: &Target, step: Step) -> Result<Observation> {
        let file = self.run("Observe", plan, target, step)?;
        serde_json::from_slice(&crate::bounded(&file, crate::model::MAX_DOCUMENT)?)
            .map_err(|_| "Invalid native Windows recovery observation".into())
    }

    fn apply(&mut self, plan: &Plan, target: &Target, step: Step) -> Result<()> {
        self.run("Apply", plan, target, step).map(|_| ())
    }

    fn contain(&mut self, plan: &Plan, target: &Target) -> Result<()> {
        let step = if self.media.is_some() {
            Step::BareMetal
        } else {
            Step::Verify
        };
        self.run("Contain", plan, target, step).map(|_| ())
    }
}

fn powershell() -> Result<Command> {
    let root = env::var_os("SystemRoot").ok_or("Cannot resolve Windows SystemRoot")?;
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err("Windows SystemRoot is not an absolute path".into());
    }
    let mut cmd = Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    cmd.args(["-NoLogo", "-NoProfile"]);
    Ok(cmd)
}
