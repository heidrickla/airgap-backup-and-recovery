use super::{Api, Res, Source};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    io::Read,
    sync::Arc,
    time::{Duration, Instant},
};
use ureq::{Agent, Body, SendBody, http::Response};

const MAX_JSON: u64 = 2 << 20;

pub(super) struct Client<'a> {
    source: &'a Source,
    agent: Agent,
    credential_id: String,
    credential_secret: String,
    auth: RefCell<(Instant, String)>,
}

fn read_json(response: &mut Response<Body>) -> Res<Value> {
    let mut output = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_JSON + 1)
        .read_to_end(&mut output)
        .map_err(|_| "Could not read the OpenStack response.")?;
    if output.len() as u64 > MAX_JSON {
        return Err("OpenStack response exceeds the allowed size.".into());
    }
    if output.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&output).map_err(|_| "Invalid OpenStack JSON response.".into())
}

fn checked(
    result: Result<Response<Body>, ureq::Error>,
    allowed: &[u16],
    operation: &str,
) -> Res<Response<Body>> {
    let response = result.map_err(|_| {
        format!(
            "{operation} could not be confirmed. Inspect provider state before retrying a write."
        )
    })?;
    if !allowed.contains(&response.status().as_u16()) {
        return Err(format!(
            "{operation} returned HTTP {}.",
            response.status().as_u16()
        ));
    }
    Ok(response)
}

fn catalog_contains(value: &Value, kinds: &[&str], urls: &[String]) -> bool {
    value["token"]["catalog"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|entry| {
            entry["type"]
                .as_str()
                .is_some_and(|kind| kinds.contains(&kind))
                && entry["endpoints"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|endpoint| {
                        endpoint["interface"] == "public"
                            && endpoint["url"].as_str().is_some_and(|url| {
                                let url = url.trim_end_matches('/');
                                urls.iter().any(|allowed| allowed == url)
                            })
                    })
        })
}

fn verify_scope(source: &Source, body: &Value) -> Res<()> {
    if body["token"]["project"]["id"] != source.project {
        return Err("Keystone did not issue a token for the registered project.".into());
    }
    let cinder = format!("{}/v3", source.cinder);
    if !catalog_contains(
        body,
        &["volumev3", "block-storage"],
        &[format!("{cinder}/{}", source.project), cinder],
    ) {
        return Err("Keystone did not advertise the registered Cinder endpoint.".into());
    }
    if let Some(glance) = &source.glance
        && !catalog_contains(body, &["image"], &[glance.clone(), format!("{glance}/v2")])
    {
        return Err("Keystone did not advertise the registered Glance endpoint.".into());
    }
    if let Some(native) = &source.native {
        let nova = format!("{}/v2.1", native.nova);
        if !catalog_contains(
            body,
            &["compute"],
            &[format!("{nova}/{}", source.project), nova],
        ) {
            return Err("Keystone did not advertise the registered Nova endpoint.".into());
        }
    }
    Ok(())
}

impl<'a> Client<'a> {
    pub(super) fn source(&self) -> &Source {
        self.source
    }

    pub(super) fn authenticate(source: &'a Source) -> Res<Self> {
        let stored = crate::credentials::Store::system().load();
        let env = |key: String| {
            std::env::var(&key)
                .ok()
                .filter(|value| !value.is_empty())
                .or_else(|| stored.get(&key).ok().flatten().map(Into::into))
                .filter(|value| !value.is_empty() && value.len() < 8192)
                .ok_or("OpenStack application credentials are unavailable.")
        };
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
            .timeout_per_read(Some(Duration::from_secs(60)))
            .timeout_per_write(Some(Duration::from_secs(120)))
            .timeout_global(Some(Duration::from_secs(3 * 3600)))
            .tls_config(tls)
            .build()
            .into();
        let [id, secret] = source.credential_keys();
        let client = Self {
            source,
            agent,
            credential_id: env(id)?,
            credential_secret: env(secret)?,
            auth: RefCell::new((Instant::now(), String::new())),
        };
        client.token(true)?;
        Ok(client)
    }

    fn token(&self, force: bool) -> Res<String> {
        let mut auth = self.auth.borrow_mut();
        if !force && !auth.1.is_empty() && auth.0.elapsed() < Duration::from_secs(20 * 60) {
            return Ok(auth.1.clone());
        }
        let endpoint = format!("{}/v3/auth/tokens", self.source.keystone);
        let body = json!({"auth":{"identity":{"methods":["application_credential"],
            "application_credential":{"id":self.credential_id,"secret":self.credential_secret}}}});
        let data =
            serde_json::to_vec(&body).map_err(|_| "Cannot encode Keystone authentication.")?;
        let mut response = checked(
            self.agent
                .post(&endpoint)
                .header("content-type", "application/json")
                .send(data.as_slice()),
            &[201],
            "Keystone authentication",
        )?;
        let token = response
            .headers()
            .get("x-subject-token")
            .and_then(|value| value.to_str().ok())
            .filter(|s| !s.is_empty() && s.len() < 8192)
            .ok_or("Keystone did not issue a token.")?
            .to_owned();
        verify_scope(self.source, &read_json(&mut response)?)?;
        *auth = (Instant::now(), token.clone());
        Ok(token)
    }

    fn json(
        &self,
        method: &str,
        endpoint: &str,
        body: Option<&Value>,
        version: Option<&str>,
    ) -> Res<Value> {
        let allowed = if method == "GET" {
            &[200][..]
        } else if version == Some("compute 2.53") {
            &[200, 202][..]
        } else {
            &[201, 202][..]
        };
        let operation = match version {
            Some("compute 2.53") => "Nova request",
            Some(_) => "Cinder request",
            None => "Glance request",
        };
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|_| "Cannot encode OpenStack request.")?;
        let send = |token: &str| match (method, body.as_deref()) {
            ("GET", None) => {
                let mut request = self.agent.get(endpoint).header("x-auth-token", token);
                if let Some(version) = version {
                    request = request.header("openstack-api-version", version);
                }
                request.call()
            }
            ("POST", Some(data)) => {
                let mut request = self
                    .agent
                    .post(endpoint)
                    .header("x-auth-token", token)
                    .header("content-type", "application/json");
                if let Some(version) = version {
                    request = request.header("openstack-api-version", version);
                }
                request.send(data)
            }
            _ => unreachable!("OpenStack adapter has fixed request verbs"),
        };
        let mut response = send(&self.token(false)?);
        if method == "GET"
            && response
                .as_ref()
                .is_ok_and(|response| response.status() == 401)
        {
            response = send(&self.token(true)?);
        }
        read_json(&mut checked(response, allowed, operation)?)
    }

    pub(super) fn glance(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
        let origin = self
            .source
            .glance
            .as_deref()
            .ok_or("Glance is not registered.")?;
        self.json(method, &format!("{origin}/v2/{path}"), body, None)
    }

    pub(super) fn nova(&self, body: Option<&Value>) -> Res<Value> {
        let native = self
            .source
            .native
            .as_ref()
            .ok_or("Nova is not registered.")?;
        let endpoint = format!(
            "{}/v2.1/{}/servers/{}",
            native.nova, self.source.project, native.server
        );
        self.json(
            if body.is_some() { "POST" } else { "GET" },
            &if body.is_some() {
                format!("{endpoint}/action")
            } else {
                endpoint
            },
            body,
            Some("compute 2.53"),
        )
    }

    pub(super) fn upload_image(&self, image: &str, mut file: impl Read, size: u64) -> Res<()> {
        let origin = self
            .source
            .glance
            .as_deref()
            .ok_or("Glance is not registered.")?;
        let endpoint = format!("{origin}/v2/images/{image}/file");
        checked(
            self.agent
                .put(&endpoint)
                .header("x-auth-token", self.token(false)?)
                .header("content-type", "application/octet-stream")
                .header("content-length", size.to_string())
                .send(SendBody::from_reader(&mut file)),
            &[204],
            "Glance image upload",
        )
        .map(|_| ())
    }

    pub(super) fn download_image(&self, image: &str) -> Res<Body> {
        let origin = self
            .source
            .glance
            .as_deref()
            .ok_or("Glance is not registered.")?;
        let url = format!("{origin}/v2/images/{image}/file");
        checked(
            self.agent
                .get(&url)
                .header("x-auth-token", self.token(false)?)
                .call(),
            &[200],
            "Glance readback download",
        )
        .map(Response::into_body)
    }
}

impl Api for Client<'_> {
    fn cinder(&self, method: &str, path: &str, body: Option<&Value>) -> Res<Value> {
        self.json(
            method,
            &format!("{}/v3/{}/{path}", self.source.cinder, self.source.project),
            body,
            Some("volume 3.18"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openstack::{
        Driver,
        tests::{PROJECT, source},
    };

    #[test]
    fn keystone_must_advertise_exact_project_and_https_origins() {
        let source = source(Driver::RhosoRbd);
        let good = json!({"token":{"project":{"id":PROJECT},"catalog":[
            {"type":"volumev3","endpoints":[{"interface":"public","url":format!("{}/v3/{PROJECT}",source.cinder)}]},
            {"type":"image","endpoints":[{"interface":"public","url":source.glance}]}
        ]}});
        verify_scope(&source, &good).unwrap();
        for (path, replacement) in [
            ("/token/project/id", json!("12345")),
            (
                "/token/catalog/0/endpoints/0/url",
                json!(format!("{}/v3/123", source.cinder)),
            ),
            ("/token/catalog/0/endpoints/0/interface", json!("admin")),
            (
                "/token/catalog/1/endpoints/0/url",
                json!("https://images.example.test.attacker.test"),
            ),
            (
                "/token/catalog/1/endpoints/0/url",
                json!("http://images.example.test"),
            ),
        ] {
            let mut invalid = good.clone();
            *invalid.pointer_mut(path).unwrap() = replacement;
            assert!(verify_scope(&source, &invalid).is_err(), "{path}");
        }
    }
}
