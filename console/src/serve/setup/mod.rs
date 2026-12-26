//! First run belongs to an administrator at the server. The network service
//! never accepts setup requests and has no default or emergency credentials.
mod address;
pub(crate) mod files;
pub(super) mod https;
mod prompt;
mod storage;
pub(crate) mod system;

use super::{SignIn, config, local, settings};
use crate::operation_lock::OperationLock;
use crate::{paths::*, site};
pub(super) use address::Address;
use files::Plan;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, IsTerminal},
    process::ExitCode,
};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, String>;

pub(crate) fn main(args: &[String]) -> ExitCode {
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Setup could not finish. {e}");
            ExitCode::FAILURE
        }
    }
}

fn exclusive() -> Result<OperationLock> {
    let lock =
        File::open(system::TEMPLATE).map_err(|_| "Install the current Airgap package first.")?;
    let lock = OperationLock::of(lock);
    lock.try_lock()
        .map_err(|_| "Another setup is running. Let it finish before starting again.")?;
    Ok(lock)
}

pub(crate) fn initialize_store() -> Result<String> {
    let _lock = exclusive()?;
    if files::pending()? {
        return Err("Run sudo airgap-console setup to recover the interrupted setup first.".into());
    }
    files::inspect(system::account()?)?;
    storage::setup(false)
}

fn run(args: &[String]) -> Result<()> {
    let action = match args {
        [] => "",
        [one] if matches!(one.as_str(), "--check" | "--reset-password" | "--storage") => one,
        _ => return Err("See airgap-console setup --help for the available choices.".into()),
    };
    // SAFETY: geteuid takes no arguments or pointers and has no error return.
    if unsafe { libc::geteuid() } != 0 {
        return Err("Run sudo airgap-console setup on the backup server.".into());
    }
    system::check_unit()?;
    let _lock = exclusive()?;
    let account = system::account()?;
    files::inspect(account)?;
    if action == "--check" {
        return check();
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("Use a terminal on the backup server or connect over SSH with a terminal. Use sudo airgap-console setup --check for a read-only check.".into());
    }
    if files::pending()? {
        println!(
            "A previous setup stopped before verification. Restore its saved Console settings first."
        );
        if prompt::confirm("Restore the previous settings now?")? {
            files::restore()?;
            println!("Restored. Run sudo airgap-console setup again to continue.");
            return Ok(());
        }
        return Err("Recovery is still pending. No changes made.".into());
    }
    if action == "--storage" {
        println!("{}", storage::setup(true)?);
        return Ok(());
    }
    let running = system::running()?;
    let enabled = system::enabled()?;
    let site_text = files::optional(site::SITE_DEFAULT)?;
    let old_login = files::optional(OIDC_ENV)?.map(Zeroizing::new);
    let reset = action == "--reset-password";
    let plan = if reset {
        reset_plan(site_text, old_login.as_deref().map(String::as_str))?
    } else {
        println!(
            "Airgap Console setup\nPress Enter to accept an item in brackets. Nothing changes until you confirm."
        );
        if old_login.as_ref().is_some_and(|s| !s.trim().is_empty()) {
            let local = old_login.as_ref().is_some_and(|s| is_local(s));
            println!(
                "Current sign-in setting: {}.",
                if local {
                    "Local administrator"
                } else {
                    "OpenID Connect (a separate sign-in service)"
                }
            );
            if !prompt::confirm(
                "Set up or change the Console? Choose no to check the current settings.",
            )? {
                return check();
            }
        }
        wizard(
            site_text.as_deref(),
            old_login.as_deref().map(String::as_str),
            running,
        )?
    };
    let addr = site_address(&plan.site)?;
    let certificate = https::inspect(&addr, &plan.cert, &plan.key)?;
    let packages = system::package_command()?;
    let first_inventory = !reset
        && parse_site(Some(&plan.site))?["console"]["inventory"] == "auto"
        && files::metadata(INVENTORY)?.is_none()
        && system::unused_inventory()?;
    println!("\nReview your settings");
    println!("  Open {}", addr.origin());
    println!(
        "  Sign in with {}",
        if is_local(&plan.login) {
            "a local administrator password"
        } else {
            "your OpenID Connect provider"
        }
    );
    certificate.describe();
    if let Some((pkg, args)) = packages.as_ref() {
        println!("  Install the missing tools for HTTPS, network and job access.");
        println!("  Your package manager may ask for confirmation.");
        println!("  {pkg} {}", args.join(" "));
    }
    if reset {
        println!(
            "  Replace the local password and restart the Console. Current sessions will end."
        );
    } else {
        println!("  Prepare the service account, folders, permissions and job access.");
        println!(
            "  Save previous files for recovery. {} the Console and start it at boot.",
            if running {
                "Restart and sign out of"
            } else {
                "Start"
            }
        );
    }
    if first_inventory {
        println!("  List available backups now and refresh this inventory every 15 minutes.");
    }
    println!("  Backup data, encryption keys and backup schedules stay as they are.");
    if !prompt::confirm("Apply these settings?")? {
        println!("Cancelled. No changes made.");
        return Ok(());
    }
    if let Some((program, args)) = packages {
        system::install(program, &args)?;
    }
    system::start_bus()?;
    system::reload()?;
    system::check_unit()?;
    let account = system::prepare_account()?;
    if system::running()? != running || system::enabled()? != enabled {
        return Err("The service changed during setup. Run setup again.".into());
    }
    let apply = || -> Result<()> {
        plan.apply(account, running, enabled, first_inventory)?;
        config()?;
        system::start()?;
        verify()?;
        if !enabled && !reset {
            system::enable()?;
        }
        if first_inventory {
            system::start_inventory()?;
            println!("Inventory is ready and will refresh every 15 minutes.");
        }
        if reset && !running {
            system::stop()?;
        }
        files::finish()
    };
    if let Err(e) = apply() {
        if files::pending()? {
            files::restore().map_err(|r|format!("{e}\nAutomatic recovery failed. {r} Run sudo airgap-console setup to resume recovery."))?;
            return Err(format!("{e}\nRestored the previous Console settings."));
        }
        return Err(e);
    }
    if reset && !running {
        println!("Password changed. The Console is stopped as before.");
        return Ok(());
    }
    println!("Open {} to finish signing in.", addr.origin());
    println!("Before signing in, open the browser's certificate details.");
    println!("Check that the server certificate's SHA-256 fingerprint matches the one above.");
    if !reset {
        println!("Then choose Back up in the menu. It asks what to back up and where to keep it.");
    }
    Ok(())
}

fn is_local(text: &str) -> bool {
    settings(text)
        .get("AIRGAP_SIGN_IN")
        .is_some_and(|v| v == "local")
}

fn parse_site(text: Option<&str>) -> Result<Value> {
    let Some(text) = text.filter(|s| !s.trim().is_empty()) else {
        return Ok(json!({"vms":[], "console":{"inventory":"auto"}}));
    };
    // Do not activate sample guests or copy a sample provider into a new site.
    let mut site: Value = serde_json::from_str(text).map_err(|e| {
        format!(
            "Check {} at line {}, column {}. Existing settings have been left alone.",
            site::SITE_DEFAULT,
            e.line(),
            e.column()
        )
    })?;
    if !site.is_object() || !(site["console"].is_null() || site["console"].is_object()) {
        return Err(
            "Expected a site settings object with a Console section. Left the existing file alone."
                .into(),
        );
    }
    if site["console"].is_null() {
        site["console"] = json!({})
    }
    Ok(site)
}

fn site_address(text: &str) -> Result<Address> {
    let site = parse_site(Some(text))?;
    Address::parse(
        site["console"]["url"]
            .as_str()
            .ok_or("The Console has no browser address. Run sudo airgap-console setup.")?,
    )
}

const EXAMPLE: &str = include_str!("../../../../etc/airgap/site.example.json");

// A common unfinished install has only changed the browser address and
// provider fields. Never infer sample systems from a single matching name.
fn remove_examples(site: &mut Value, sample: &Value) {
    fn clear_matches(value: &mut Value, sample: &Value, keys: &[&str]) {
        if let Some(fields) = value.as_object_mut() {
            for &key in keys {
                if fields.get(key) == sample.get(key) {
                    fields.remove(key);
                }
            }
        }
    }
    clear_matches(
        site,
        sample,
        &[
            "vcenter_fqdn",
            "backups_vm_address",
            "forge_url",
            "forge_owner",
            "confirm_fix_vms",
            "engine",
        ],
    );
    site["vms"] = json!([]);
    clear_matches(
        &mut site["console"],
        &sample["console"],
        &["alert_to", "ha_host"],
    );
    site["console"]["inventory"] = json!("auto");
}

fn sample_systems(site: &Value, sample: &Value) -> bool {
    site["vcenter_fqdn"] == sample["vcenter_fqdn"]
        && site["vms"] == sample["vms"]
        && site["console"]["inventory"].is_null()
}

fn wizard(text: Option<&str>, login: Option<&str>, running: bool) -> Result<Plan> {
    let mut site = parse_site(text)?;
    let sample = parse_site(Some(EXAMPLE))?;
    if site == sample {
        println!(
            "The unchanged example file contains sample systems. Setup will save a copy and start with an empty inventory."
        );
        site = parse_site(None)?;
    } else if sample_systems(&site, &sample)
        && files::metadata(INVENTORY)?.is_none()
        && system::unused_inventory()?
    {
        println!("This file still lists the example vCenter, app-a, app-b and secrets.");
        println!(
            "If you copied the example to get started, choose yes to discover your own systems."
        );
        println!("Setup will save the original file and keep your changes.");
        if prompt::confirm("Remove the unchanged example systems and use automatic inventory?")? {
            remove_examples(&mut site, &sample);
        }
    }
    let old = site["console"]["url"]
        .as_str()
        .and_then(|s| Address::parse(s).ok())
        .filter(|a| a.host != "backups.example.com");
    let current = config().ok();
    let listeners = current
        .as_ref()
        .filter(|_| running)
        .map_or(&[][..], |c| c.listen.as_slice());
    let addr = prompt::browser_address(old.as_ref(), listeners)?;
    let keep_login = match current.as_ref().map(|cfg| &cfg.sign_in) {
        Some(SignIn::Provider(provider)) if !super::auth::trust_available(&provider.ca_bundle) => {
            println!(
                "The trusted certificate file for the current sign-in service is missing, empty or unreadable. Choose local sign-in or set up the provider again."
            );
            false
        }
        Some(_) => old.as_ref() == Some(&addr),
        None => false,
    };
    site["console"]["url"] = json!(addr.origin());
    let (cert, key) = prompt::certificate(&addr)?;
    let login = prompt::login(&addr, &mut site, login, keep_login)?;
    let site = serde_json::to_string_pretty(&site).map_err(|e| e.to_string())? + "\n";
    Ok(Plan {
        site,
        cert,
        key,
        login,
    })
}

fn replace_hash(text: &str, hash: &str) -> String {
    let mut preserved = text
        .lines()
        .filter(|l| {
            !l.split_once('=')
                .is_some_and(|(k, _)| k.trim() == "AIRGAP_LOCAL_HASH")
        })
        .collect::<Vec<_>>();
    let line = format!("AIRGAP_LOCAL_HASH={hash}");
    preserved.push(&line);
    preserved.join("\n") + "\n"
}

fn reset_plan(site: Option<String>, login: Option<&str>) -> Result<Plan> {
    let old = login.filter(|s| is_local(s)).ok_or(
        "Password reset only applies to a local administrator. For a provider account use your organization's password reset.",
    )?;
    let user = settings(old)
        .remove("AIRGAP_LOCAL_USER")
        .filter(|u| local::valid_user(u))
        .ok_or("Run sudo airgap-console setup to choose an administrator.")?;
    let site = site.ok_or("Run sudo airgap-console setup to configure this server.")?;
    let cert = files::read(TLS_CERT)?;
    let key = Zeroizing::new(files::read(TLS_KEY)?);
    println!("Reset the local password for {user}.");
    let login = Zeroizing::new(replace_hash(old, &prompt::new_password()?));
    Ok(Plan {
        site,
        cert,
        key,
        login,
    })
}

fn check() -> Result<()> {
    if files::pending()? {
        return Err("Run sudo airgap-console setup to recover an interrupted change.".into());
    }
    verify().map_err(|e| {
        format!("{e}\nRun sudo airgap-console setup on this server for guided setup.")
    })?;
    if !system::enabled()? {
        println!("The Console is running but is not set to start at boot.");
    }
    Ok(())
}

fn verify() -> Result<()> {
    let account = system::account()?.ok_or("The Console service account has not been created.")?;
    let missing = files::missing(account)?;
    if !missing.is_empty() {
        return Err(format!(
            "Setup needs to prepare these paths or permissions: {}",
            missing.join(", ")
        ));
    }
    system::check_packages()?;
    let cfg = config()?;
    let text = files::read(site::SITE_DEFAULT)?;
    let addr = site_address(&text)?;
    let certificate = https::inspect(
        &addr,
        &files::read(TLS_CERT)?,
        &Zeroizing::new(files::read(TLS_KEY)?),
    )?;
    if !system::running()? {
        return Err("The Console is stopped. Check systemctl status airgap-console.".into());
    }
    let local = matches!(cfg.sign_in, SignIn::Local(_));
    https::check(&addr, &cfg.listen, local, &certificate.digest)?;
    println!(
        "Verified HTTPS and signed-out access protection at {}.",
        addr.origin()
    );
    if local {
        println!("The local sign-in page is ready.");
    } else {
        println!(
            "The provider answered and sign-in redirects correctly. Sign in with an allowed group to verify the return."
        );
    }
    certificate.describe();
    if let Some(missing) = without_govc(&parse_site(Some(&text))?, system::installed("govc")) {
        println!("{missing}");
    }
    Ok(())
}

/// What to do when the site file names a VMware system and nothing here can reach it. A system
/// that is added in the Console brings govc itself.
fn without_govc(site: &Value, installed: bool) -> Option<String> {
    let named = site["vcenter_fqdn"].as_str().is_some_and(|s| !s.is_empty());
    let connected = site["console"]["inventory_connections"]
        .as_object()
        .is_some_and(|all| {
            let vmware = |c: &Value| matches!(c["platform"].as_str(), Some("vcenter" | "esxi"));
            all.values().any(vmware)
        });
    ((named || connected) && !installed).then(|| crate::tools::lacking("govc"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_sites_have_no_sample_guests_and_existing_fields_survive() {
        assert_eq!(parse_site(None).unwrap()["vms"], json!([]));
        let mut site = parse_site(Some(
            r#"{"vms":["real"],"console":{"other":42},"extension":{"x":2}}"#,
        ))
        .unwrap();
        site["console"]["url"] = json!("https://new");
        assert_eq!(site["vms"], json!(["real"]));
        assert_eq!(site["console"]["other"], 42);
        assert_eq!(site["extension"]["x"], 2);
        for malformed in ["{", "null", "[]", r#"{"console":[]}"#] {
            assert!(parse_site(Some(malformed)).is_err());
        }
    }

    #[test]
    fn partially_configured_example_keeps_custom_fields() {
        let sample = parse_site(Some(EXAMPLE)).unwrap();
        let mut site = sample.clone();
        site["console"]["url"] = json!("https://server.example.org");
        site["console"]["alert_to"] = json!("ops@example.org");
        site["engine"]["extra"] = json!(42);
        site["extra"] = json!(1);
        assert!(sample_systems(&site, &sample));
        remove_examples(&mut site, &sample);
        assert_eq!(site["vms"], json!([]));
        assert!(site.get("vcenter_fqdn").is_none());
        assert!(site["console"].get("ha_host").is_none());
        assert_eq!(site["console"]["inventory"], "auto");
        assert_eq!(site["console"]["alert_to"], "ops@example.org");
        assert_eq!(site["console"]["url"], "https://server.example.org");
        assert_eq!(site["engine"]["extra"], 42);
        assert_eq!(site["extra"], 1);
        assert!(!sample_systems(&site, &sample));
    }

    #[test]
    fn setup_names_govc_when_the_site_file_has_vmware_and_govc_is_not_there() {
        let vcenter = json!({"vcenter_fqdn": "vc.example.org"});
        let esxi = json!({"console":{"inventory_connections":{"lab":{"platform":"esxi"}}}});
        for site in [&vcenter, &esxi] {
            let said = without_govc(site, false).unwrap();
            assert!(said.contains(crate::tools::GOVC_ADDRESS), "{said}");
            assert_eq!(without_govc(site, true), None);
        }
        let proxmox = json!({"console":{"inventory_connections":{"lab":{"platform":"proxmox"}}}});
        for site in [json!({}), json!({"vcenter_fqdn": ""}), proxmox] {
            assert_eq!(without_govc(&site, false), None);
        }
    }

    #[test]
    fn a_single_sample_value_does_not_identify_an_example_file() {
        let sample = parse_site(Some(EXAMPLE)).unwrap();
        for (key, value) in [
            ("vms", json!(["real"])),
            ("vcenter_fqdn", json!("vc.example.org")),
        ] {
            let mut site = sample.clone();
            site[key] = value;
            assert!(!sample_systems(&site, &sample));
        }
        let mut site = sample.clone();
        site["console"]["inventory"] = json!("auto");
        assert!(!sample_systems(&site, &sample));
    }

    #[test]
    fn reset_preserves_other_values_and_does_not_fall_back_from_oidc() {
        let input = "# settings\nAIRGAP_SIGN_IN=local\n AIRGAP_LOCAL_HASH =before\nAIRGAP_LISTEN=[::1]:443\nAIRGAP_LOCAL_HASH=duplicate\n";
        assert!(is_local(input));
        assert_eq!(
            replace_hash(input, "after"),
            "# settings\nAIRGAP_SIGN_IN=local\nAIRGAP_LISTEN=[::1]:443\nAIRGAP_LOCAL_HASH=after\n"
        );
        for text in ["", "AIRGAP_SIGN_IN=oidc", "AIRGAP_SIGN_IN=bad"] {
            assert!(reset_plan(None, Some(text)).is_err());
        }
    }
}
