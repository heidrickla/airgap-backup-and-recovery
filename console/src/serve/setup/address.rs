use super::{Result, system};
use axum::http::Uri;
use rustls_pki_types::ServerName;
use std::net::{IpAddr, Ipv4Addr, TcpListener};

#[derive(Debug, PartialEq)]
pub(in crate::serve) struct Address {
    pub(super) host: String,
    pub(super) port: u16,
}

impl Address {
    pub(in crate::serve) fn parse(text: &str) -> Result<Self> {
        let (host, port) = split_url(text, false)?;
        Ok(Self { host, port })
    }

    pub(super) fn from_prompt(input: &str) -> Result<Self> {
        if input.contains("://") {
            Self::parse(input)
        } else {
            Self::parse(&format!("https://{input}"))
        }
    }

    pub(super) fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 443 {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    pub(in crate::serve) fn origin(&self) -> String {
        format!("https://{}", self.authority())
    }

    pub(super) fn listen(&self) -> String {
        let ip = self.host.parse::<IpAddr>().unwrap_or_else(|_| {
            if self.host == "localhost" {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::UNSPECIFIED.into()
            }
        });
        std::net::SocketAddr::new(ip, self.port).to_string()
    }

    pub(super) fn check_free(&self) -> Result<()> {
        TcpListener::bind(self.listen()).map(drop).map_err(|e| {
            format!(
                "Cannot listen on {} ({e}). Choose a local address and an unused port.",
                self.listen()
            )
        })
    }
}

pub(super) fn suggested_host() -> String {
    let ip = system::command("ip")
        .args(["-j", "-4", "addr", "show", "up", "scope", "global"])
        .output()
        .ok();
    let rows: Vec<serde_json::Value> = ip
        .and_then(|r| serde_json::from_slice(&r.stdout).ok())
        .unwrap_or_default();
    rows.iter()
        .flat_map(|row| row["addr_info"].as_array().into_iter().flatten())
        .filter_map(|a| a["local"].as_str()?.parse::<Ipv4Addr>().ok())
        .next()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|| "localhost".into())
}

pub(super) fn issuer_url(text: &str) -> Result<()> {
    split_url(text, true).map(drop)
}

fn split_url(text: &str, path_allowed: bool) -> Result<(String, u16)> {
    let error = if path_allowed {
        "Use the full https:// issuer address from the sign-in provider. Keep any final slash."
    } else {
        "Enter a server name or IP address, optionally followed by a port, for example backups.example.com:8443."
    };
    if !text.starts_with("https://")
        || text.len() > 1024
        || text
            .bytes()
            .any(|c| !c.is_ascii_graphic() || b"@?#\\".contains(&c))
    {
        return Err(error.into());
    }
    let uri = text.parse::<Uri>().map_err(|_| error)?;
    if !path_allowed && uri.path() != "/" {
        return Err(error.into());
    }
    let authority = uri.authority().ok_or(error)?;
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    ServerName::try_from(host.as_str()).map_err(|_| error)?;
    let raw_port = authority
        .as_str()
        .strip_prefix(authority.host())
        .ok_or(error)?;
    let port = if raw_port.is_empty() {
        443
    } else {
        raw_port
            .strip_prefix(':')
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|p| *p != 0)
            .ok_or(error)?
    };
    if host.ends_with('.')
        || host.contains('_')
        || host.len() > 253
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified() || ip.is_multicast())
        || (host.parse::<IpAddr>().is_err()
            && host
                .rsplit('.')
                .next()
                .is_some_and(|s| s.parse::<u64>().is_ok()))
    {
        return Err(error.into());
    }
    let host = host
        .parse::<IpAddr>()
        .map(|addr| addr.to_string())
        .unwrap_or(host);
    Ok((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_and_listener_share_one_address() {
        for (value, origin, listen) in [
            ("BACKUPS.local:443", "https://backups.local", "0.0.0.0:443"),
            (
                "192.0.2.10:9443",
                "https://192.0.2.10:9443",
                "192.0.2.10:9443",
            ),
            ("https://localhost/", "https://localhost", "127.0.0.1:443"),
            ("[::1]:8443", "https://[::1]:8443", "[::1]:8443"),
        ] {
            let a = Address::from_prompt(value).unwrap();
            assert_eq!(a.origin(), origin);
            assert_eq!(a.listen(), listen);
            assert_eq!(Address::parse(origin).unwrap(), a);
        }
        for value in [
            "",
            "https://",
            "http://name",
            "0.0.0.0",
            "user@host",
            "name:",
            "name:0",
            "name:65536",
            "name:hello",
            "server/path",
            "foo#bar",
            "name?x",
            "foo bar",
            "https://foo\nkey=value",
            "127.1",
            "bad..host",
            "255.2.2.999",
        ] {
            assert!(Address::from_prompt(value).is_err(), "{value:?}");
        }
        assert!(issuer_url("https://sso.example.org/tenant/test/").is_ok());
        assert!(issuer_url("https://sso.example.org/a?b").is_err());
    }
}
