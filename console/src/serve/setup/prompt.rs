//! Interactive choices stay on the controlling terminal. No password is
//! accepted on the command line, in the environment or in a response file.
use super::{Address, Result, address, files, https};
use crate::{
    paths::{TLS_CERT, TLS_KEY},
    serve::local,
};
use serde_json::{Value, json};
use std::io::{self, Write};
use zeroize::Zeroizing;

fn ask(question: &str, default: &str) -> Result<String> {
    loop {
        print!("{question}");
        if !default.is_empty() {
            print!(" [{default}]");
        }
        print!(": ");
        io::stdout().flush().map_err(|e| e.to_string())?;
        let mut answer = String::new();
        if io::stdin()
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?
            == 0
        {
            return Err("Input ended before confirmation. Setup cancelled.".into());
        }
        let answer = answer.trim();
        if answer.len() > 2048 || answer.chars().any(char::is_control) {
            println!("Please enter one short line.");
        } else if answer.is_empty() && !default.is_empty() {
            return Ok(default.into());
        } else if !answer.is_empty() {
            return Ok(answer.into());
        }
    }
}

pub(super) fn confirm(text: &str) -> Result<bool> {
    loop {
        match ask(text, "y/N")?.to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" | "y/n" => return Ok(false),
            _ => println!("Enter yes or no."),
        }
    }
}

fn choice(question: &str, default: &str, options: &[&str]) -> Result<String> {
    loop {
        let entry = ask(question, default)?;
        if options.contains(&entry.as_str()) {
            return Ok(entry);
        }
        println!("Choose {}.", options.join(" or "));
    }
}

fn secret(prompt: &str) -> Result<Zeroizing<String>> {
    rpassword::prompt_password(prompt)
        .map(Zeroizing::new)
        .map_err(|_| "Cannot read hidden input. Run setup in a terminal.".into())
}

pub(super) fn new_password() -> Result<String> {
    println!("Use a unique passphrase of at least 15 characters. It stays hidden while you type.");
    loop {
        let password = secret("New password: ")?;
        let hash = match local::hash(&password) {
            Ok(h) => h,
            Err(e) => {
                println!("{e}");
                continue;
            }
        };
        if password == secret("Repeat password: ")? {
            return Ok(hash);
        }
        println!("The passwords did not match. Try again.");
    }
}

pub(super) fn browser_address(current: Option<&Address>, listeners: &[String]) -> Result<Address> {
    println!("\n1. Where will you open Airgap?");
    println!("Use the address you will type in your browser to reach this server.");
    println!("Examples: 192.0.2.40 or backups.example.com. Use your own address.");
    println!("For a different port, add it to the end, as in backups.example.com:8443.");
    println!("Use localhost only if your browser runs on this server.");
    let ports: Vec<_> = listeners
        .iter()
        .filter_map(|s| s.parse::<std::net::SocketAddr>().ok())
        .collect();
    let installed = ports
        .iter()
        .find(|addr| !addr.ip().is_unspecified())
        .map(|a| a.to_string());
    let mut suggested = current
        .map(Address::authority)
        .or(installed)
        .unwrap_or_else(address::suggested_host);
    if ports.is_empty()
        && current.is_none()
        && let Ok(mut a) = Address::from_prompt(&suggested)
        && a.check_free().is_err()
    {
        a.port = 8443;
        suggested = a.authority();
        println!("Port 443 is busy. Try port 8443 instead.");
    }
    loop {
        let answer = ask("Server name or IP address", &suggested)?;
        let addr = match Address::from_prompt(&answer) {
            Ok(a) => a,
            Err(e) => {
                println!("{e}");
                continue;
            }
        };
        if !ports.iter().any(|old| old.port() == addr.port)
            && let Err(e) = addr.check_free()
        {
            println!("{e}");
            continue;
        }
        return Ok(addr);
    }
}

pub(super) fn certificate(addr: &Address) -> Result<(String, Zeroizing<String>)> {
    println!("\n2. Secure the browser connection");
    let mut existing =
        files::optional(TLS_CERT)?.zip(files::optional(TLS_KEY)?.map(Zeroizing::new));
    if let Some((cert, key)) = &existing
        && let Err(e) = https::inspect(addr, cert, key)
    {
        println!("Cannot reuse the installed certificate. {e}");
        existing = None;
    }
    println!("A certificate identifies the server and lets the browser connect securely.");
    println!("1  Create one here. The browser may warn you until you trust it.");
    println!("2  Use a certificate and private key you already have on this server.");
    if existing.is_some() {
        println!("3  Keep this server's matching certificate.");
    }
    loop {
        let answer = if existing.is_some() {
            choice("Certificate", "3", &["1", "2", "3"])?
        } else {
            choice("Certificate", "1", &["1", "2"])?
        };
        match answer.as_str() {
            "3" => return existing.ok_or("No existing certificate.".into()),
            "1" => return https::generate(addr),
            _ => {
                println!("Enter file paths on this server. Keep the file contents private.");
                println!("The certificate file starts with the server certificate (PEM format).");
                println!("Example: /etc/ssl/airgap/fullchain.pem");
                let cert = ask("Certificate file", "")?;
                println!(
                    "Use the matching unencrypted PEM key. Example: /etc/ssl/airgap/privkey.pem"
                );
                let key = ask("Private key file", "")?;
                let result = files::read(&cert).and_then(|c| {
                    let k = Zeroizing::new(files::read(&key)?);
                    https::inspect(addr, &c, &k)?;
                    Ok((c, k))
                });
                match result {
                    Ok(pair) => return Ok(pair),
                    Err(e) => println!("{e}"),
                }
            }
        }
    }
}

pub(super) fn login(
    addr: &Address,
    site: &mut Value,
    previous: Option<&str>,
    keep_login: bool,
) -> Result<Zeroizing<String>> {
    println!("\n3. Who can sign in?");
    println!("1  Local administrator. Create a login just for Airgap.");
    println!("   Choose this if you have no separate sign-in service.");
    println!("2  OpenID Connect. Use your organization's sign-in service and groups.");
    let method = if let Some(old) = previous.filter(|_| keep_login) {
        let label = if super::is_local(old) {
            "local administrator"
        } else {
            "OpenID Connect"
        };
        println!("3  Keep the current {label} settings and listening addresses.");
        let selected = choice("Sign-in method", "3", &["1", "2", "3"])?;
        if selected == "3" {
            return Ok(Zeroizing::new(old.to_owned()));
        }
        selected
    } else {
        let default = if previous.is_some() { "" } else { "1" };
        choice("Sign-in method", default, &["1", "2"])?
    };
    let mut text = Zeroizing::new(format!("AIRGAP_LISTEN={}\n", addr.listen()));
    if method == "1" {
        let previous = previous.and_then(|s| super::settings(s).remove("AIRGAP_LOCAL_USER"));
        let user = loop {
            let name = ask(
                "Administrator username",
                previous
                    .as_deref()
                    .filter(|n| local::valid_user(n))
                    .unwrap_or("admin"),
            )?;
            if local::valid_user(&name) {
                break name;
            }
            println!("Use 1 to 64 letters, numbers or . _ - @.");
        };
        let hash = new_password()?;
        text.push_str(&format!(
            "AIRGAP_SIGN_IN=local\nAIRGAP_LOCAL_USER={user}\nAIRGAP_LOCAL_HASH={hash}\n"
        ));
    } else {
        text.push_str("AIRGAP_SIGN_IN=oidc\n");
        provider(addr, site, &mut text)?;
    }
    Ok(text)
}

fn provider(addr: &Address, site: &mut Value, text: &mut String) -> Result<()> {
    let callback = format!("{}/auth/callback", addr.origin());
    println!("In your sign-in service, register Airgap as a web application.");
    println!("Choose Authorization Code with PKCE (a one-time proof for each login).");
    println!("Have the service include group names in the ID token's groups field.");
    println!("Copy this exact address into the provider's Redirect URI field.");
    println!("This is where the browser returns after sign-in.\n  {callback}");
    println!("Copy the issuer from the provider's OpenID settings, including any");
    println!("path or final slash. Example: https://login.example.com/realms/team");
    let issuer = loop {
        let input = ask("Issuer URL", "")?;
        match address::issuer_url(&input) {
            Ok(()) => break input,
            Err(e) => println!("{e}"),
        }
    };
    println!(
        "Enter the application identifier your provider assigned, for example airgap-console."
    );
    let id = ask("Client ID", "")?;
    println!("Use the secret from the application registration. Input stays hidden.");
    println!("Leave this blank only if you registered a public client without a secret.");
    let secret = secret("Client secret: ")?;
    if secret.trim() != *secret || secret.chars().any(char::is_control) {
        return Err("The client secret cannot have surrounding spaces or line breaks.".into());
    }
    println!("Enter the group names exactly as the provider sends them.");
    println!("Members of any listed group can administer Airgap.");
    println!("Example: backup-admins,operations");
    let groups = loop {
        let value = ask(
            "Groups allowed to administer Airgap, separated by commas",
            "",
        )?;
        if !crate::serve::list(&value).is_empty() {
            break value;
        }
    };
    println!("Press Enter to use this server's trusted certificates.");
    println!("If your provider uses a private certificate authority, give the path");
    println!("to its trusted certificate bundle. Example: /etc/ssl/certs/company-ca.pem");
    let ca = loop {
        let value = ask(
            "File of trusted certificates for the provider",
            "/etc/ssl/certs/ca-certificates.crt",
        )?;
        if value == "/etc/ssl/certs/ca-certificates.crt"
            || (value.starts_with('/') && super::super::auth::trust_available(&value))
        {
            break value;
        }
        println!("Enter the full path to a readable certificate file.");
    };
    text.push_str(&format!(
        "AIRGAP_OIDC_ISSUER={issuer}\nAIRGAP_OIDC_CLIENT_ID={id}\nAIRGAP_ALLOWED_GROUPS={groups}\n"
    ));
    if !secret.is_empty() {
        text.push_str("AIRGAP_OIDC_CLIENT_SECRET=");
        text.push_str(&secret);
        text.push('\n');
    }
    let settings = &mut site["console"];
    settings["ca_bundle"] = json!(ca);
    if !settings["callbacks"].is_null() && !settings["callbacks"].is_object() {
        return Err(
            "The existing console callbacks have an unexpected format. No changes made.".into(),
        );
    }
    settings["callbacks"][addr.authority()] = json!(callback);
    Ok(())
}
