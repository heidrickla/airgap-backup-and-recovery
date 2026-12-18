//! OpenID Connect authorization code flow with PKCE, as a public
//! client (no client secret). The code is exchanged at the token endpoint over TLS checked against
//! the CA bundle the site file names (`console.ca_bundle`); the ID token's RS256 signature is checked against the issuer's JWKS, with
//! its issuer, audience, nonce and expiry; the groups come from the userinfo endpoint.

use super::{Provider, Shared, SignIn};
use crate::timefmt::now;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

pub const SESSION_COOKIE: &str = "airgap_session";
const STATE_COOKIE: &str = "airgap_state";
const SESSION_S: i64 = 12 * 3600;
const PENDING_S: i64 = 600;

#[derive(Clone, Debug)]
pub struct Session {
    pub user: String,
    pub actor: String,
    pub expires: i64,
}

pub struct Pending {
    verifier: String,
    redirect_uri: String,
    nonce: String,
    expires: i64,
}

#[derive(Clone, Deserialize)]
pub struct Endpoints {
    issuer: String,
    jwks_uri: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: String,
    end_session_endpoint: Option<String>,
}

pub fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    // ring's SystemRandom reads the kernel's getrandom.
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b)
        .expect("system randomness unavailable");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Unpadded base64url, as JWTs use it; padding is tolerated.
fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn b64url(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..c.len() + 1 {
            out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

pub fn pkce_challenge(verifier: &str) -> String {
    b64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref())
}

pub fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
}

/// The redirect URI registered for the request's Host (`console.callbacks` in the site file:
/// Host to URI). A Host that is not registered gets none, so the URI never comes from the request.
pub fn callback_for<'a>(callbacks: &'a [(String, String)], headers: &HeaderMap) -> Option<&'a str> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    callbacks
        .iter()
        .find(|(h, _)| h == host)
        .map(|(_, u)| u.as_str())
}

/// The signed-in user for this request, if any.
pub fn user(state: &Shared, headers: &HeaderMap) -> Option<String> {
    session(state, headers).map(|session| session.user)
}

pub(super) fn session(state: &Shared, headers: &HeaderMap) -> Option<Session> {
    let id = cookie(headers, SESSION_COOKIE)?;
    let mut s = state.sessions.lock().ok()?;
    let t = now();
    s.retain(|_, v| v.expires > t);
    s.get(&id).cloned()
}

pub(super) fn trust_available(ca: &str) -> bool {
    std::fs::metadata(ca).is_ok_and(|m| m.is_file() && m.len() > 0)
        && std::fs::File::open(ca).is_ok()
}

/// curl to the identity provider, its certificate checked against the CA bundle `ca`.
async fn curl(ca: &str, args: &[&str], stdin: &str) -> Result<String, String> {
    if !trust_available(ca) {
        return Err("Airgap cannot read the trusted certificates for your sign-in service. Ask the server administrator to run sudo airgap-console setup. If you have no provider, choose Local administrator.".into());
    }
    let mut child = crate::sys::tokio_cmd("curl")?
        .args([
            "--disable",
            "--proto",
            "=https",
            "-sS",
            "--fail-with-body",
            "--max-time",
            "15",
            "--cacert",
            ca,
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    if let Some(mut i) = child.stdin.take() {
        i.write_all(stdin.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().await.map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let code = out.status.code().unwrap_or(-1);
        let reason = match code {
            2 => {
                "The sign-in request could not start. Check the provider address and curl installation."
            }
            6 => "The sign-in server name could not be resolved.",
            7 | 28 => "The sign-in server is unreachable.",
            60 | 77 => "Check the trusted certificates for the sign-in server.",
            _ => "The organization sign-in request failed.",
        };
        Err(format!("{reason} (curl exit {code})"))
    }
}

// Normalize only the path join. The discovery response and ID token must
// still match the configured issuer exactly, including any trailing slash.
fn discovery_url(issuer: &str) -> String {
    format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    )
}

async fn endpoints(state: &Shared, cfg: &Provider) -> Result<Endpoints, String> {
    if let Some(e) = state.discovery.lock().map_err(|e| e.to_string())?.clone() {
        return Ok(e);
    }
    let url = discovery_url(&cfg.issuer);
    let text = curl(&cfg.ca_bundle, &[&url], "").await?;
    let e: Endpoints = serde_json::from_str(&text).map_err(|e| format!("discovery: {e}"))?;
    if e.issuer != cfg.issuer {
        return Err("discovery names a different issuer".into());
    }
    *state.discovery.lock().map_err(|e| e.to_string())? = Some(e.clone());
    Ok(e)
}

fn fail(code: StatusCode, msg: &str) -> Response {
    (
        code,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("Airgap Console: {msg}\n"),
    )
        .into_response()
}

pub async fn login(State(state): State<Shared>, headers: HeaderMap) -> Response {
    let SignIn::Provider(cfg) = &state.cfg.sign_in else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let ep = match endpoints(&state, cfg).await {
        Ok(e) => e,
        Err(e) => return fail(StatusCode::BAD_GATEWAY, &e),
    };
    let st = random_hex(16);
    let verifier = random_hex(32);
    let nonce = random_hex(16);
    let Some(redirect_uri) = callback_for(&cfg.callbacks, &headers).map(String::from) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "this address is not a registered sign-in address of the console",
        );
    };
    if let Ok(mut p) = state.pending.lock() {
        let t = now();
        p.retain(|_, v| v.expires > t);
        p.insert(
            st.clone(),
            Pending {
                verifier: verifier.clone(),
                redirect_uri: redirect_uri.clone(),
                nonce: nonce.clone(),
                expires: t + PENDING_S,
            },
        );
    }
    let url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
        ep.authorization_endpoint,
        urlencode(&cfg.client_id),
        urlencode(&redirect_uri),
        urlencode("openid profile email"),
        st,
        nonce,
        pkce_challenge(&verifier)
    );
    (
        [(header::SET_COOKIE, format!("{STATE_COOKIE}={st}; Path=/auth; Max-Age={PENDING_S}; HttpOnly; Secure; SameSite=Lax"))],
        Redirect::to(&url),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    id_token: String,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: Option<String>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Debug, Deserialize)]
pub struct IdClaims {
    iss: String,
    aud: serde_json::Value,
    azp: Option<String>,
    exp: i64,
    nonce: Option<String>,
    pub sub: String,
}

/// Leeway for clock differences between the VM and authentik.
const SKEW_S: i64 = 60;

/// Checks an ID token: RS256 signature by a key in `jwks`, issuer, audience (and azp when there
/// are several audiences), nonce and expiry. Anything else is refused, `alg: none` included.
pub fn verify_id_token(
    jwt: &str,
    jwks: &str,
    issuer: &str,
    client_id: &str,
    nonce: &str,
    now: i64,
) -> Result<IdClaims, String> {
    let mut parts = jwt.split('.');
    let (Some(h), Some(c), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("ID token is not a signed JWT".into());
    };
    let header: JwtHeader = b64url_decode(h)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("ID token header unreadable")?;
    if header.alg != "RS256" {
        return Err(format!(
            "ID token algorithm {} refused",
            header.alg.chars().take(10).collect::<String>()
        ));
    }
    let keys: Jwks = serde_json::from_str(jwks).map_err(|_| "JWKS unreadable")?;
    let key = keys
        .keys
        .iter()
        .filter(|k| k.kty == "RSA")
        .find(|k| header.kid.is_none() || k.kid == header.kid)
        .ok_or("no JWKS key matches the ID token")?;
    let n = key
        .n
        .as_deref()
        .and_then(b64url_decode)
        .ok_or("JWKS key unreadable")?;
    let e = key
        .e
        .as_deref()
        .and_then(b64url_decode)
        .ok_or("JWKS key unreadable")?;
    let sig = b64url_decode(sig).ok_or("ID token signature unreadable")?;
    ring::signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            &jwt.as_bytes()[..h.len() + 1 + c.len()],
            &sig,
        )
        .map_err(|_| "ID token signature does not verify")?;
    let claims: IdClaims = b64url_decode(c)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or("ID token claims unreadable")?;
    if claims.iss != issuer {
        return Err("ID token issuer does not match".into());
    }
    let auds: Vec<&str> = match &claims.aud {
        serde_json::Value::String(a) => vec![a.as_str()],
        serde_json::Value::Array(v) => v.iter().filter_map(|x| x.as_str()).collect(),
        _ => vec![],
    };
    if !auds.contains(&client_id) || (auds.len() > 1 && claims.azp.as_deref() != Some(client_id)) {
        return Err("ID token audience does not match".into());
    }
    if claims.nonce.as_deref() != Some(nonce) {
        return Err("ID token nonce does not match".into());
    }
    if claims.exp + SKEW_S <= now {
        return Err("ID token expired".into());
    }
    Ok(claims)
}

/// The token request body: a public client sends no secret, only the PKCE verifier.
fn token_body(
    code: &str,
    redirect_uri: &str,
    client_id: &str,
    client_secret: Option<&str>,
    verifier: &str,
) -> String {
    let mut body = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
        urlencode(code),
        urlencode(redirect_uri),
        urlencode(client_id),
        urlencode(verifier)
    );
    if let Some(sec) = client_secret {
        body.push_str("&client_secret=");
        body.push_str(&urlencode(sec));
    }
    body
}

/// Exchanges the code and checks the ID token; returns the access token for userinfo and the
/// ID token's subject, which userinfo's must match (OIDC Core 5.3.2).
async fn exchange(
    ca: &str,
    ep: &Endpoints,
    client_id: &str,
    client_secret: Option<&str>,
    code: &str,
    p: &Pending,
) -> Result<(String, String), String> {
    let body = token_body(code, &p.redirect_uri, client_id, client_secret, &p.verifier);
    let token: Token = curl(
        ca,
        &[
            "-X",
            "POST",
            "-H",
            "Content-Type: application/x-www-form-urlencoded",
            "--data-binary",
            "@-",
            &ep.token_endpoint,
        ],
        &body,
    )
    .await
    .and_then(|t| serde_json::from_str(&t).map_err(|_| "token answer unreadable".to_string()))?;
    let jwks = curl(ca, &[&ep.jwks_uri], "").await?;
    let claims = verify_id_token(
        &token.id_token,
        &jwks,
        &ep.issuer,
        client_id,
        &p.nonce,
        now(),
    )?;
    Ok((token.access_token, claims.sub))
}

#[derive(Deserialize)]
struct UserInfo {
    sub: Option<String>,
    preferred_username: Option<String>,
    email: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
}

pub async fn callback(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let SignIn::Provider(cfg) = &state.cfg.sign_in else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(e) = q.error {
        return fail(
            StatusCode::FORBIDDEN,
            &format!(
                "sign-in refused: {}",
                e.chars()
                    .filter(|c| c.is_ascii_graphic())
                    .take(80)
                    .collect::<String>()
            ),
        );
    }
    let (Some(code), Some(st)) = (q.code, q.state) else {
        return fail(StatusCode::BAD_REQUEST, "missing code or state");
    };
    if cookie(&headers, STATE_COOKIE).as_deref() != Some(st.as_str()) {
        return fail(
            StatusCode::BAD_REQUEST,
            "sign-in state does not match this browser; start again at /",
        );
    }
    let pending = state.pending.lock().ok().and_then(|mut p| p.remove(&st));
    let Some(p) = pending.filter(|p| p.expires > now()) else {
        return fail(StatusCode::BAD_REQUEST, "sign-in expired; start again at /");
    };
    let ep = match endpoints(&state, cfg).await {
        Ok(e) => e,
        Err(e) => return fail(StatusCode::BAD_GATEWAY, &e),
    };
    let (access_token, sub) = match exchange(
        &cfg.ca_bundle,
        &ep,
        &cfg.client_id,
        cfg.client_secret.as_deref(),
        &code,
        &p,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            return fail(StatusCode::BAD_GATEWAY, &format!("sign-in failed: {e}"));
        }
    };
    let info = match curl(
        &cfg.ca_bundle,
        &["-H", "@-", &ep.userinfo_endpoint],
        &format!("Authorization: Bearer {access_token}\n"),
    )
    .await
    .and_then(|t| {
        serde_json::from_str::<UserInfo>(&t).map_err(|_| "userinfo unreadable".to_string())
    }) {
        Ok(i) => i,
        Err(e) => return fail(StatusCode::BAD_GATEWAY, &format!("userinfo failed: {e}")),
    };
    if info.sub.as_deref() != Some(sub.as_str()) {
        return fail(
            StatusCode::BAD_GATEWAY,
            "userinfo names a different subject than the ID token",
        );
    }
    if !info.groups.iter().any(|g| cfg.allowed_groups.contains(g)) {
        return fail(
            StatusCode::FORBIDDEN,
            "your account is not in a group allowed to use this console",
        );
    }
    let user = info
        .preferred_username
        .or(info.email)
        .map(|name| {
            name.chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect::<String>()
        })
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "unknown".into());
    signed_in(&state, user, &cfg.issuer, &sub)
}

/// Both sign-in methods issue a fresh session. Approvals use the stable principal,
/// never the changeable display name or password.
pub(super) fn signed_in(state: &Shared, user: String, issuer: &str, subject: &str) -> Response {
    let sid = random_hex(32);
    let actor = crate::repository::checksum(
        &serde_json::to_vec(&(issuer, subject)).expect("issuer and subject serialize"),
    );
    let Ok(mut sessions) = state.sessions.lock() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let t = now();
    sessions.retain(|_, s| s.expires > t);
    println!("sign-in: {user}");
    sessions.insert(
        sid.clone(),
        Session {
            user,
            actor,
            expires: t + SESSION_S,
        },
    );
    let mut h = HeaderMap::new();
    for c in [
        format!(
            "{SESSION_COOKIE}={sid}; Path=/; Max-Age={SESSION_S}; HttpOnly; Secure; SameSite=Lax"
        ),
        format!("{STATE_COOKIE}=; Path=/auth; Max-Age=0; HttpOnly; Secure; SameSite=Lax"),
    ] {
        if let Ok(v) = c.parse() {
            h.append(header::SET_COOKIE, v);
        }
    }
    (h, Redirect::to("/")).into_response()
}

pub async fn logout(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let (Some(id), Ok(mut s)) = (cookie(&headers, SESSION_COOKIE), state.sessions.lock()) {
        s.remove(&id);
    }
    let target = match &state.cfg.sign_in {
        SignIn::Local(_) => None,
        SignIn::Provider(cfg) => endpoints(&state, cfg)
            .await
            .ok()
            .and_then(|e| e.end_session_endpoint),
    }
    .unwrap_or_else(|| "/".into());
    (
        [(
            header::SET_COOKIE,
            format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Lax"),
        )],
        Redirect::to(&target),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A throwaway RSA key made for these tests only (openssl genpkey, PKCS#1 DER).
    const TEST_KEY: &[u8] = include_bytes!("../../tests/samples/idtoken-test-key.der");
    const ISS: &str = "https://sso.test/application/o/airgap-console/";
    const CLIENT: &str = "airgap-test-client";
    const VERIFIER: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn discovery_joins_the_path_with_one_slash() {
        for base in [
            "https://sso.test",
            "https://sso.test/application/o/airgap-console",
        ] {
            let expected = format!("{base}/.well-known/openid-configuration");
            assert_eq!(discovery_url(base), expected);
            assert_eq!(discovery_url(&format!("{base}/")), expected);
        }
    }

    fn sign_with(header: serde_json::Value, claims: serde_json::Value) -> String {
        let kp = ring::signature::RsaKeyPair::from_der(TEST_KEY).unwrap();
        let input = format!(
            "{}.{}",
            b64url(header.to_string().as_bytes()),
            b64url(claims.to_string().as_bytes())
        );
        let mut sig = vec![0; kp.public().modulus_len()];
        kp.sign(
            &ring::signature::RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            input.as_bytes(),
            &mut sig,
        )
        .unwrap();
        format!("{input}.{}", b64url(&sig))
    }

    fn sign(claims: serde_json::Value) -> String {
        sign_with(json!({"alg": "RS256", "kid": "k1"}), claims)
    }

    fn jwks() -> String {
        let kp = ring::signature::RsaKeyPair::from_der(TEST_KEY).unwrap();
        let c: ring::rsa::PublicKeyComponents<Vec<u8>> = kp.public().into();
        json!({"keys": [{"kty": "RSA", "kid": "k1", "alg": "RS256", "use": "sig",
            "n": b64url(&c.n), "e": b64url(&c.e)}]})
        .to_string()
    }

    fn claims(nonce: &str, exp: i64) -> serde_json::Value {
        json!({"iss": ISS, "aud": CLIENT, "sub": "u1", "exp": exp, "iat": exp - 300, "nonce": nonce})
    }

    #[test]
    fn id_token_checks() {
        let t = 1_800_000_000;
        let ok = |jwt: &str| verify_id_token(jwt, &jwks(), ISS, CLIENT, "n0nce", t);
        assert_eq!(ok(&sign(claims("n0nce", t + 300))).unwrap().sub, "u1");
        let mut c = claims("n0nce", t + 300);
        c["iss"] = json!("https://evil.test/");
        assert!(ok(&sign(c)).unwrap_err().contains("issuer"));
        let mut c = claims("n0nce", t + 300);
        c["aud"] = json!("someone-else");
        assert!(ok(&sign(c)).unwrap_err().contains("audience"));
        let mut c = claims("n0nce", t + 300);
        c["aud"] = json!([CLIENT, "other"]);
        assert!(ok(&sign(c)).unwrap_err().contains("audience"));
        assert!(
            ok(&sign(claims("replayed", t + 300)))
                .unwrap_err()
                .contains("nonce")
        );
        assert!(
            ok(&sign(claims("n0nce", t - SKEW_S)))
                .unwrap_err()
                .contains("expired")
        );
        // A payload changed after signing, and an unsigned token, are refused.
        let good = sign(claims("n0nce", t + 300));
        let parts: Vec<&str> = good.split('.').collect();
        let forged = b64url(claims("n0nce", t + 3000).to_string().as_bytes());
        assert!(
            ok(&format!("{}.{forged}.{}", parts[0], parts[2]))
                .unwrap_err()
                .contains("signature")
        );
        let none = sign_with(json!({"alg": "none"}), claims("n0nce", t + 300));
        assert!(ok(&none).unwrap_err().contains("algorithm"));
    }

    #[test]
    fn public_client_sends_no_secret() {
        let b = token_body("c", "https://x/cb", CLIENT, None, VERIFIER);
        assert!(!b.contains("client_secret"));
        assert!(b.contains(&format!("code_verifier={VERIFIER}")));
    }

    /// The token exchange against a stand-in token endpoint that, like authentik for a public
    /// client, refuses any request carrying a client_secret and requires the PKCE verifier.
    #[tokio::test]
    async fn missing_provider_trust_explains_how_to_finish_setup() {
        let reason = curl("/etc/ssl/certs/airgap-test-no-such-ca.pem", &[], "")
            .await
            .unwrap_err();
        assert!(reason.contains("sudo airgap-console setup"));
        assert!(reason.contains("Local administrator"));
        assert!(!reason.contains("curl exit"));
    }

    #[tokio::test]
    async fn token_exchange_as_public_client() {
        let address = super::super::setup::Address::parse("https://127.0.0.1").unwrap();
        let (cert, key) = super::super::setup::https::generate(&address).unwrap();
        let (tls, _) = super::super::tls::load(cert.as_bytes(), key.as_bytes()).unwrap();
        let d = crate::testdir::TempDir::new("ca");
        let ca = d.join("ca.pem");
        std::fs::write(&ca, cert).unwrap();
        let ca = ca.to_str().unwrap();
        use axum::Router;
        use axum::routing::{get, post};
        let app = Router::new()
            .route(
                "/token",
                post(|body: String| async move {
                    let f: std::collections::HashMap<&str, &str> = body
                        .split('&')
                        .filter_map(|kv| kv.split_once('='))
                        .collect();
                    if f.contains_key("client_secret") {
                        return (
                            StatusCode::UNAUTHORIZED,
                            "client_secret refused".to_string(),
                        );
                    }
                    if f.get("code_verifier") != Some(&VERIFIER)
                        || f.get("code") != Some(&"c0de")
                        || f.get("client_id") != Some(&CLIENT)
                        || f.get("grant_type") != Some(&"authorization_code")
                    {
                        return (StatusCode::BAD_REQUEST, "invalid_grant".to_string());
                    }
                    let id = sign(claims("n0nce", now() + 300));
                    let t = json!({"access_token": "at-1", "token_type": "Bearer", "id_token": id});
                    (StatusCode::OK, t.to_string())
                }),
            )
            .route("/jwks", get(|| async { jwks() }));
        let l = super::super::tls::TlsListener::bind("127.0.0.1:0", tls)
            .await
            .unwrap();
        let addr = axum::serve::Listener::local_addr(&l).unwrap();
        let server = tokio::spawn(async move { axum::serve(l, app).await });
        let ep = Endpoints {
            issuer: ISS.into(),
            jwks_uri: format!("https://{addr}/jwks"),
            authorization_endpoint: String::new(),
            token_endpoint: format!("https://{addr}/token"),
            userinfo_endpoint: String::new(),
            end_session_endpoint: None,
        };
        let pending = |verifier: &str, nonce: &str| Pending {
            verifier: verifier.into(),
            redirect_uri: "https://192.0.2.10:8443/auth/callback".into(),
            nonce: nonce.into(),
            expires: 0,
        };
        let p = pending(VERIFIER, "n0nce");
        assert_eq!(
            exchange(ca, &ep, CLIENT, None, "c0de", &p).await,
            Ok(("at-1".into(), "u1".into()))
        );
        // The stand-in refuses a secret, so a configured one would fail sign-in loudly.
        assert!(
            exchange(ca, &ep, CLIENT, Some("s3cret"), "c0de", &p)
                .await
                .is_err()
        );
        let wrong = pending("not-the-verifier", "n0nce");
        assert!(
            exchange(ca, &ep, CLIENT, None, "c0de", &wrong)
                .await
                .is_err()
        );
        let replay = pending(VERIFIER, "another-nonce");
        let e = exchange(ca, &ep, CLIENT, None, "c0de", &replay)
            .await
            .unwrap_err();
        assert!(e.contains("nonce"), "{e}");
        server.abort();
    }

    #[test]
    fn pkce_matches_rfc7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn encoding_and_cookies() {
        assert_eq!(
            urlencode("https://a/b?c=d e"),
            "https%3A%2F%2Fa%2Fb%3Fc%3Dd%20e"
        );
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            "x=1; airgap_session=abc; y=2".parse().unwrap(),
        );
        assert_eq!(cookie(&h, SESSION_COOKIE).as_deref(), Some("abc"));
        assert_eq!(cookie(&h, "z"), None);
        let callbacks = [
            (
                "backups.example.com",
                "https://backups.example.com/auth/callback",
            ),
            ("192.0.2.10:8443", "https://192.0.2.10:8443/auth/callback"),
        ]
        .map(|(h, u)| (h.to_string(), u.to_string()));
        // No Host, no callback.
        assert_eq!(callback_for(&callbacks, &h), None);
        h.insert(header::HOST, "backups.example.com".parse().unwrap());
        assert_eq!(
            callback_for(&callbacks, &h),
            Some("https://backups.example.com/auth/callback")
        );
        h.insert(header::HOST, "192.0.2.10:8443".parse().unwrap());
        assert_eq!(
            callback_for(&callbacks, &h),
            Some("https://192.0.2.10:8443/auth/callback")
        );
        // An unknown Host gets no callback, never one built from the request.
        h.insert(header::HOST, "evil.example".parse().unwrap());
        assert_eq!(callback_for(&callbacks, &h), None);
    }
}
