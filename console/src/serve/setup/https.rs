//! Generate a certificate for the chosen address, or verify an existing PEM pair
//! before changing the live service. Probe the local listener without using a proxy.
use super::{Address, Result, system};
use crate::{paths::TLS_CERT, repository::checksum, serve::tls};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use rustls::{client::verify_server_name, server::ParsedCertificate};
use rustls_pki_types::{CertificateDer, ServerName, pem::PemObject};
use std::net::SocketAddr;
use time::{Duration, OffsetDateTime};
use zeroize::Zeroizing;

pub(in crate::serve) fn generate(address: &Address) -> Result<(String, Zeroizing<String>)> {
    let create = || -> std::result::Result<_, rcgen::Error> {
        let mut params = CertificateParams::new(vec![address.host.clone()])?;
        let now = OffsetDateTime::now_utc();
        params.not_before = now - Duration::minutes(5);
        params.not_after = now + Duration::days(365);
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "Airgap Console");
        params.key_usages.push(KeyUsagePurpose::DigitalSignature);
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ServerAuth);
        params.use_authority_key_identifier_extension = true;
        // Some HTTPS clients require an issuer even for an explicitly trusted
        // certificate. This key signs one server certificate and is never saved.
        let mut ca = CertificateParams::default();
        ca.not_before = params.not_before;
        ca.not_after = params.not_after;
        ca.distinguished_name = DistinguishedName::new();
        ca.distinguished_name
            .push(DnType::CommonName, "Airgap Console setup");
        ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        ca.key_usages.push(KeyUsagePurpose::KeyCertSign);
        let signing = KeyPair::generate()?;
        let issuer = ca.self_signed(&signing)?;
        let key = KeyPair::generate()?;
        let cert = params.signed_by(&key, &Issuer::new(ca, signing))?;
        Ok((
            cert.pem() + &issuer.pem(),
            Zeroizing::new(key.serialize_pem()),
        ))
    };
    create().map_err(|e| format!("Could not create an HTTPS certificate: {e}"))
}

pub(super) struct Certificate {
    pub digest: String,
    pub expires: OffsetDateTime,
}

impl Certificate {
    pub fn describe(&self) {
        println!("  Certificate SHA-256  {}", self.digest);
        println!("  Certificate expires {} UTC.", self.expires.date());
        if self.expires < OffsetDateTime::now_utc() + Duration::days(30) {
            println!("  Less than 30 days remain. Run sudo airgap-console setup to renew.");
        }
    }
}

fn expiry(leaf: &[u8], now: OffsetDateTime) -> Result<OffsetDateTime> {
    let (_, parsed) = x509_parser::parse_x509_certificate(leaf)
        .map_err(|_| "Cannot read the HTTPS certificate dates.")?;
    let start = parsed.validity().not_before.to_datetime();
    let end = parsed.validity().not_after.to_datetime();
    if now < start {
        return Err(format!(
            "This certificate starts {} UTC. Check the clock or choose a different certificate.",
            start.date()
        ));
    }
    if now >= end {
        return Err(format!(
            "This certificate expired {} UTC. Choose a new certificate.",
            end.date()
        ));
    }
    Ok(end)
}

pub(super) fn inspect(address: &Address, cert: &str, key: &str) -> Result<Certificate> {
    let (_, leaf) = tls::load(cert.as_bytes(), key.as_bytes())?;
    let parsed =
        ParsedCertificate::try_from(&leaf).map_err(|_| "The HTTPS certificate is unreadable.")?;
    let name =
        ServerName::try_from(address.host.as_str()).map_err(|_| "Invalid HTTPS server name.")?;
    verify_server_name(&parsed, &name)
        .map_err(|_| format!("The HTTPS certificate does not cover {}.", address.host))?;
    Ok(Certificate {
        digest: checksum(&leaf),
        expires: expiry(&leaf, OffsetDateTime::now_utc())?,
    })
}

fn status(address: &Address, listen: &[String], path: &str, digest: &str) -> Result<String> {
    let dest = listen
        .iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .find(|a| a.port() == address.port)
        .ok_or("The Console address does not match a listening port.")?;
    let ip = match dest.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        ip => ip.to_string(),
    };
    let mut cmd = system::command("curl");
    cmd.arg("--disable");
    // systemd may report the service active just before the listener binds.
    if path == "/healthz" {
        cmd.args([
            "--retry",
            "2",
            "--retry-connrefused",
            "--retry-delay",
            "1",
            "--retry-max-time",
            "4",
        ]);
    }
    let result = cmd
        .args([
            "--noproxy",
            "*",
            "--proto",
            "=https",
            "--connect-timeout",
            "2",
            "--max-time",
            "20",
            "--silent",
            "--cacert",
            TLS_CERT,
            "--connect-to",
            &format!("::{ip}:{}", address.port),
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}\n%{certs}",
            &format!("{}{path}", address.origin()),
        ])
        .output()
        .map_err(|e| format!("Cannot check HTTPS. Install curl on this server ({e})."))?;
    match result.status.code() {
        Some(0) => {
            let text = String::from_utf8_lossy(&result.stdout);
            let (status, chain) = text.split_once('\n').ok_or("Missing HTTPS response.")?;
            let leaf = CertificateDer::from_pem_slice(chain.as_bytes())
                .map_err(|_| "Cannot read the live certificate. Use curl 7.88 or newer with certificate reporting.")?;
            if checksum(&leaf) != digest {
                return Err("The server is presenting a different certificate. Check which service is listening at this address.".into());
            }
            Ok(status.to_string())
        }
        Some(60) => Err("The browser address and certificate did not verify. Check the server clock, certificate dates, name and chain.".into()),
        _ => Err(format!("The Console did not answer on {}. Check systemctl status airgap-console.",address.origin())),
    }
}

pub(super) fn check(address: &Address, listen: &[String], local: bool, digest: &str) -> Result<()> {
    if status(address, listen, "/healthz", digest)? != "200"
        || status(address, listen, "/api/overview", digest)? != "401"
    {
        return Err(
            "Could not confirm HTTPS health and that the overview requires sign-in.".into(),
        );
    }
    let code = status(address, listen, "/auth/login", digest)?;
    match (local, code.as_str()) {
        (true, "200") | (false, "303") => Ok(()),
        (true, _) => Err(format!(
            "The administrator sign-in page returned HTTP {code}."
        )),
        (false, _) => Err(format!(
            "Single sign-on did not start (HTTP {code}). Check the provider address, its certificate and the return address. If you have no provider, run sudo airgap-console setup and choose Local administrator."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_certificate_matches_only_its_server_and_key() {
        let dns = Address::from_prompt("backups.example.com").unwrap();
        let ip = Address::from_prompt("192.0.2.40:8443").unwrap();
        let (cert, key) = generate(&dns).unwrap();
        let (other, other_key) = generate(&ip).unwrap();
        let info = inspect(&dns, &cert, &key).unwrap();
        assert_eq!(info.digest.len(), 64);
        let leaf = CertificateDer::from_pem_slice(cert.as_bytes()).unwrap();
        assert!(expiry(&leaf, info.expires).unwrap_err().contains("expired"));
        assert!(
            expiry(&leaf, info.expires - Duration::days(366))
                .unwrap_err()
                .contains("starts")
        );
        assert!(inspect(&ip, &other, &other_key).is_ok());
        assert!(inspect(&ip, &cert, &key).is_err());
        assert!(inspect(&dns, &cert, &other_key).is_err());
    }
}
