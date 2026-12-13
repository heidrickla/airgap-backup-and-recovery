use super::{Blob, Tier, Transport, now};
use crate::util::Res;
use std::{io::Read, sync::Arc, time::Duration};
use ureq::{Agent, Body, SendBody, http::Response};

const VERSION: &str = "2023-11-03";

pub(super) struct Azure {
    base: String,
    sas: String,
    agent: Agent,
}

impl Azure {
    pub(super) fn new(account: &str, container: &str, sas: String) -> Res<Self> {
        let sas = sas.strip_prefix('?').unwrap_or(&sas);
        validate_sas(sas)?;
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .build();
        let agent = ureq::config::Config::builder()
            .https_only(true)
            .max_redirects(0)
            .proxy(None)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_per_read(Some(Duration::from_secs(120)))
            .timeout_per_write(Some(Duration::from_secs(120)))
            .timeout_global(Some(Duration::from_secs(3600)))
            .tls_config(tls)
            .build()
            .into();
        Ok(Self {
            base: format!("https://{account}.blob.core.windows.net/{container}"),
            sas: sas.to_owned(),
            agent,
        })
    }

    fn url(&self, key: &str, query: &str) -> String {
        if key.is_empty() {
            format!("{}?{}{}", self.base, self.sas, query)
        } else {
            format!("{}/{}?{}{}", self.base, key, self.sas, query)
        }
    }
}

fn validate_sas(sas: &str) -> Res<()> {
    const FIELDS: &[&str] = &[
        "sv", "sr", "sp", "st", "se", "spr", "sip", "sig", "skoid", "sktid", "skt", "ske", "sks",
        "skv", "saoid", "suoid", "scid", "sdd", "ses",
    ];
    let bad = || "expected a scoped HTTPS Azure Blob container SAS without delete permissions";
    if sas.len() > 8192 || !sas.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(bad().into());
    }
    let mut fields = std::collections::BTreeMap::new();
    for field in sas.split('&') {
        let (name, value) = field.split_once('=').ok_or_else(bad)?;
        if !FIELDS.contains(&name)
            || value.is_empty()
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"%+:/=._-".contains(&b))
            || value.as_bytes().iter().enumerate().any(|(i, &b)| {
                b == b'%'
                    && !value
                        .as_bytes()
                        .get(i + 1..i + 3)
                        .is_some_and(|p| p.iter().all(u8::is_ascii_hexdigit))
            })
            || fields.insert(name, value).is_some()
        {
            return Err(bad().into());
        }
    }
    if fields.get("sr") != Some(&"c")
        || fields.get("spr") != Some(&"https")
        || !fields.contains_key("sv")
        || !fields.contains_key("se")
        || !fields.contains_key("sig")
        || !fields
            .get("sp")
            .is_some_and(|p| p.contains('r') && p.bytes().all(|b| b"rcwl".contains(&b)))
    {
        return Err(bad().into());
    }
    Ok(())
}

fn response(r: Result<Response<Body>, ureq::Error>, want: &[u16]) -> Res<Response<Body>> {
    let r = r.map_err(|_| "Azure HTTPS request failed or could not be confirmed")?;
    if !want.contains(&r.status().as_u16()) {
        return Err(format!(
            "Azure Blob request returned HTTP {}",
            r.status().as_u16()
        ));
    }
    Ok(r)
}

fn header<'a>(r: &'a Response<Body>, name: &str) -> Option<&'a str> {
    r.headers().get(name).and_then(|v| v.to_str().ok())
}

fn encode_query(input: &str) -> String {
    let mut value = String::new();
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            value.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(&mut value, "%{byte:02X}");
        }
    }
    value
}

fn version_query(version: Option<&str>) -> String {
    version
        .map(|v| format!("&versionid={}", encode_query(v)))
        .unwrap_or_default()
}

impl Transport for Azure {
    fn list(&mut self, prefix: &str, limit: usize) -> Res<(Vec<String>, bool)> {
        let query = format!(
            "&restype=container&comp=list&prefix={}&maxresults={limit}",
            encode_query(prefix)
        );
        let url = self.url("", &query);
        let r = response(
            self.agent.get(&url).header("x-ms-version", VERSION).call(),
            &[200],
        )?;
        let bytes = super::read_small(r.into_body().into_reader(), 4 * 1024 * 1024)?;
        let doc = std::str::from_utf8(&bytes).map_err(|_| "invalid Azure List Blobs encoding")?;
        parse_list(doc, prefix, limit)
    }

    fn put(&mut self, key: &str, bytes: u64, body: &mut dyn Read) -> Res<(String, Option<String>)> {
        let url = self.url(key, "");
        let r = response(
            self.agent
                .put(&url)
                .header("x-ms-version", VERSION)
                .header("x-ms-blob-type", "BlockBlob")
                .header("x-ms-access-tier", "Hot")
                .header("if-none-match", "*")
                .header("content-length", bytes.to_string())
                .send(SendBody::from_reader(body)),
            &[201],
        )?;
        Ok((
            header(&r, "etag")
                .filter(|s| super::etag_ok(s))
                .ok_or("Azure upload lacks a usable ETag")?
                .to_owned(),
            header(&r, "x-ms-version-id").map(str::to_owned),
        ))
    }

    fn head(&mut self, key: &str, version: Option<&str>) -> Res<Option<Blob>> {
        let url = self.url(key, &version_query(version));
        let r = response(
            self.agent.head(&url).header("x-ms-version", VERSION).call(),
            &[200, 404],
        )?;
        if r.status().as_u16() == 404 {
            return Ok(None);
        }
        if let Some(version) = version
            && header(&r, "x-ms-version-id") != Some(version)
        {
            return Err("Azure returned a different blob version".into());
        }
        let tier = match (
            header(&r, "x-ms-access-tier"),
            header(&r, "x-ms-archive-status"),
        ) {
            (
                Some("Archive"),
                Some(
                    "rehydrate-pending-to-hot"
                    | "rehydrate-pending-to-cool"
                    | "rehydrate-pending-to-cold",
                ),
            ) => Tier::Rehydrating,
            (Some("Archive"), None) => Tier::Archive,
            (Some("Hot" | "Cool" | "Cold" | "Smart"), None) => Tier::Online,
            _ => Tier::Unknown,
        };
        let locked = header(&r, "x-ms-immutability-policy-mode")
            .is_some_and(|s| s.eq_ignore_ascii_case("locked"))
            && header(&r, "x-ms-immutability-policy-until-date")
                .and_then(|date| httpdate::parse_http_date(date).ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_secs() > now());
        Ok(Some(Blob {
            bytes: header(&r, "content-length")
                .and_then(|v| v.parse().ok())
                .ok_or("Azure blob lacks its length")?,
            etag: header(&r, "etag")
                .filter(|s| super::etag_ok(s))
                .ok_or("Azure blob lacks a usable ETag")?
                .to_owned(),
            version: header(&r, "x-ms-version-id").map(str::to_owned),
            locked,
            tier,
        }))
    }

    fn get(&mut self, key: &str, version: Option<&str>, etag: &str) -> Res<Box<dyn Read>> {
        let url = self.url(key, &version_query(version));
        let r = response(
            self.agent
                .get(&url)
                .header("x-ms-version", VERSION)
                .header("if-match", etag)
                .header("accept-encoding", "identity")
                .call(),
            &[200],
        )?;
        if header(&r, "etag") != Some(etag)
            || version.is_some_and(|v| header(&r, "x-ms-version-id") != Some(v))
        {
            return Err("Azure read returned a different blob identity".into());
        }
        Ok(Box::new(r.into_body().into_reader()))
    }

    fn tier(&mut self, key: &str, version: Option<&str>, etag: &str, tier: &str) -> Res<()> {
        let query = format!("&comp=tier{}", version_query(version));
        let url = self.url(key, &query);
        response(
            self.agent
                .put(&url)
                .header("x-ms-version", VERSION)
                .header("if-match", etag)
                .header("x-ms-access-tier", tier)
                .send_empty(),
            &[200, 202],
        )?;
        Ok(())
    }
}

fn xml_value<'a>(doc: &'a str, tag: &str) -> Option<&'a str> {
    let (_, tail) = doc.split_once(&format!("<{tag}>"))?;
    tail.split_once(&format!("</{tag}>"))
        .map(|(value, _)| value)
}

fn parse_list(doc: &str, prefix: &str, limit: usize) -> Res<(Vec<String>, bool)> {
    let page = match xml_value(doc, "Blobs") {
        Some(page) => page,
        None if doc.contains("<Blobs/>") || doc.contains("<Blobs />") => "",
        None => return Err("Azure result lacks its blob list".into()),
    };
    let mut names = Vec::new();
    let mut rest = page.trim();
    while !rest.is_empty() {
        let blob = rest
            .strip_prefix("<Blob>")
            .ok_or("invalid Azure blob row")?;
        let (blob, tail) = blob.split_once("</Blob>").ok_or("invalid Azure blob row")?;
        let name = xml_value(blob, "Name")
            .filter(|name| {
                name.starts_with(prefix)
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/-._".contains(&b))
            })
            .ok_or("invalid Azure archive catalog name")?;
        names.push(name.to_owned());
        if names.len() > limit {
            return Err("Azure blob list exceeds its requested limit".into());
        }
        rest = tail.trim();
    }
    let truncated = match xml_value(doc, "NextMarker") {
        Some(marker) => !marker.is_empty(),
        None if doc.contains("<NextMarker/>") || doc.contains("<NextMarker />") => false,
        None => return Err("Azure list page lacks its completion marker".into()),
    };
    Ok((names, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_cannot_add_request_queries_or_broader_access() {
        let sas = "sv=2023-11-03&sr=c&sp=rcwl&spr=https&se=2028-01-01T00%3A00%3A00Z&sig=synthetic%2Bvalue%3D";
        assert!(validate_sas(sas).is_ok());
        for bad in [
            sas.replace("rcwl", "rcwdl"),
            sas.replace("sr=c", "sr=b"),
            sas.replace("spr=https", "spr=https,http"),
            format!("{sas}&comp=list"),
            format!("{sas}&sr=c"),
            sas.replace("%2B", "%zz"),
        ] {
            assert!(validate_sas(&bad).is_err());
        }
    }

    #[test]
    fn list_checks_prefix_and_capped_opaque_continuation() {
        let page = "<EnumerationResults><Blobs><Blob><Name>safe/catalog/abc.json</Name><Properties/></Blob></Blobs><NextMarker>opaque&amp;more</NextMarker></EnumerationResults>";
        assert_eq!(
            parse_list(page, "safe/catalog/", 1),
            Ok((vec!["safe/catalog/abc.json".into()], true))
        );
        assert!(parse_list(page, "other/", 1).is_err());
        assert!(parse_list(page, "safe/catalog/", 0).is_err());
    }
}
