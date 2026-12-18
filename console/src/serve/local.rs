//! Single local administrator, available only when selected at the server.
use super::{Shared, SignIn, auth};
use argon2::{Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{
    Form, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

const FORM: &str = include_str!("../../assets/sign-in.html");
const WINDOW: Duration = Duration::from_secs(30);
const ATTEMPTS: usize = 8;

pub(super) struct Administrator {
    user: String,
    hash: PasswordHash,
    origin: String,
    attempts: Arc<Mutex<VecDeque<Instant>>>,
}

pub(super) fn valid_user(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
}

pub(super) fn hash(password: &str) -> Result<String, String> {
    if password.trim().chars().count() < 15
        || password.len() > 512
        || password.chars().any(char::is_control)
    {
        return Err("Use a passphrase of at least 15 characters and at most 512 bytes.".into());
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|_| "Could not protect the password.".into())
}

impl Administrator {
    pub(super) fn load(user: String, encoded: String, url: String) -> Result<Self, String> {
        if !valid_user(&user) {
            return Err("Choose a local administrator name in sudo airgap-console setup.".into());
        }
        let invalid = "Local sign-in settings are incomplete. Run sudo airgap-console setup --reset-password.";
        let hash = PasswordHash::new(&encoded).map_err(|_| invalid)?;
        // Accept the profile written by setup. Never allocate based on an unchecked cost.
        if hash.algorithm != argon2::ARGON2ID_IDENT
            || hash.version != Some(19)
            || hash.salt.is_none()
            || hash.hash.as_ref().map(|h| h.len()) != Some(32)
            || Params::try_from(&hash.params).ok() != Some(Params::default())
        {
            return Err(invalid.into());
        }
        let origin = setup_origin(&url)?;
        Ok(Self {
            user,
            hash,
            origin,
            attempts: Arc::default(),
        })
    }
}

fn setup_origin(url: &str) -> Result<String, String> {
    super::setup::Address::parse(url).map(|a| a.origin())
}

pub(super) fn router() -> Router<Shared> {
    Router::new()
        .route("/auth/login", get(page).post(sign_in))
        .layer(DefaultBodyLimit::max(4096))
}

fn form(status: StatusCode, message: &str) -> Response {
    // Only static messages enter the page. Entered credentials never return to the browser.
    // Native form posts need the same-origin policy to carry a verifiable Origin.
    (
        status,
        [(header::REFERRER_POLICY, "same-origin")],
        Html(FORM.replace("<!--message-->", message)),
    )
        .into_response()
}

async fn page(State(state): State<Shared>, headers: HeaderMap) -> Response {
    let SignIn::Local(account) = &state.cfg.sign_in else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !account.matches_host(&headers) {
        return (
            StatusCode::BAD_REQUEST,
            "Use the Console address shown by sudo airgap-console setup --check on this server.",
        )
            .into_response();
    }
    form(StatusCode::OK, "")
}

impl Administrator {
    fn matches_host(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|h| {
                self.origin
                    .strip_prefix("https://")
                    .is_some_and(|host| host.eq_ignore_ascii_case(h))
            })
    }
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
}

fn busy() -> Response {
    let mut r = form(
        StatusCode::TOO_MANY_REQUESTS,
        "Please wait 30 seconds before trying again.",
    );
    r.headers_mut()
        .insert(header::RETRY_AFTER, "30".parse().unwrap());
    r
}

async fn sign_in(
    State(state): State<Shared>,
    headers: HeaderMap,
    Form(input): Form<Credentials>,
) -> Response {
    let password = Zeroizing::new(input.password);
    let SignIn::Local(account) = &state.cfg.sign_in else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !account.matches_host(&headers)
        || headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(&account.origin)
    {
        return form(
            StatusCode::FORBIDDEN,
            "Open the configured Console address in a new tab and sign in there.",
        );
    }

    // This is one account, so its attempt budget spans all clients. The lock follows
    // the hash work onto the blocking pool even if the browser disconnects.
    let Ok(mut attempts) = account.attempts.clone().try_lock_owned() else {
        return busy();
    };
    attempts.retain(|t| t.elapsed() < WINDOW);
    if attempts.len() >= ATTEMPTS {
        return busy();
    }
    attempts.push_back(Instant::now());
    let hash = account.hash.clone();
    let user_matches = input.username == account.user;
    let verified = tokio::task::spawn_blocking(move || {
        let valid = password.len() <= 512
            && Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
            && user_matches;
        if valid {
            attempts.clear();
        }
        valid
    })
    .await;
    match verified {
        Ok(true) => auth::signed_in(
            &state,
            account.user.clone(),
            "airgap:local",
            "administrator",
        ),
        Ok(false) => form(
            StatusCode::UNAUTHORIZED,
            "The username or password is incorrect. Try again.",
        ),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AppState, Config};
    use super::*;

    const ORIGIN: &str = "https://backup.example.org:8443";
    const PASSPHRASE: &str = "snow & rain = water";

    fn load(encoded: String) -> Result<Administrator, String> {
        Administrator::load("admin".into(), encoded, ORIGIN.into())
    }

    fn fixture() -> Shared {
        AppState::new(Config {
            listen: vec![],
            sign_in: SignIn::Local(load(hash(PASSPHRASE).unwrap()).unwrap()),
        })
    }

    fn headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "backup.example.org:8443".parse().unwrap());
        headers.insert(header::ORIGIN, ORIGIN.parse().unwrap());
        headers
    }

    fn login(name: &str, password: &str) -> Form<Credentials> {
        Form(Credentials {
            username: name.into(),
            password: password.into(),
        })
    }

    #[test]
    fn only_accept_setup_passwords_and_hash_costs() {
        for weak in ["short", "              short", &"x".repeat(513)] {
            assert!(hash(weak).is_err());
        }
        let encoded = hash(PASSPHRASE).unwrap();
        assert_ne!(encoded, hash(PASSPHRASE).unwrap());
        assert!(load(encoded.replace("argon2id", "argon2i")).is_err());
        let cost = format!("m={}", Params::default().m_cost());
        assert!(load(encoded.replace(&cost, "m=8")).is_err());
        assert!(load(encoded.replace(&cost, "m=999999999")).is_err());
        assert!(load(PASSPHRASE.to_string()).is_err());
    }

    #[tokio::test]
    async fn local_sign_in_verifies_browser_and_password_then_revokes_on_logout() {
        let state = fixture();
        let mut request = headers();
        request.remove(header::ORIGIN);
        let attempt = |h| sign_in(State(state.clone()), h, login("admin", PASSPHRASE));
        assert_eq!(attempt(request).await.status(), StatusCode::FORBIDDEN);
        let mut other = headers();
        other.insert(header::HOST, "other.example.org:8443".parse().unwrap());
        assert_eq!(attempt(other).await.status(), StatusCode::FORBIDDEN);
        for input in [login("admin", "incorrect"), login("other", PASSPHRASE)] {
            let response = sign_in(State(state.clone()), headers(), input).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
        assert!(state.sessions.lock().unwrap().is_empty());

        let response = attempt(headers()).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        for attribute in ["HttpOnly", "Secure", "SameSite=Lax"] {
            assert!(cookie.split("; ").any(|part| part == attribute));
        }
        let mut signed_in = headers();
        signed_in.insert(
            header::COOKIE,
            cookie.split_once(';').unwrap().0.parse().unwrap(),
        );
        let session = auth::session(&state, &signed_in).unwrap();
        assert_eq!(session.user, "admin");
        assert_eq!(
            session.actor,
            crate::repository::checksum(br#"["airgap:local","administrator"]"#)
        );
        let response = auth::logout(State(state.clone()), signed_in.clone()).await;
        assert_eq!(response.headers()[header::LOCATION], "/");
        assert!(auth::session(&state, &signed_in).is_none());
    }

    #[tokio::test]
    async fn caps_concurrent_and_repeated_attempts_without_provider_fallback() {
        let state = fixture();
        let SignIn::Local(account) = &state.cfg.sign_in else {
            unreachable!()
        };
        let attempt = || sign_in(State(state.clone()), headers(), login("admin", PASSPHRASE));
        {
            let mut attempts = account.attempts.lock().await;
            assert_eq!(attempt().await.status(), StatusCode::TOO_MANY_REQUESTS);
            attempts.resize(ATTEMPTS, Instant::now());
        }
        let response = attempt().await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "30");
        assert!(state.sessions.lock().unwrap().is_empty());
        account
            .attempts
            .lock()
            .await
            .make_contiguous()
            .fill(Instant::now() - WINDOW);
        assert_eq!(attempt().await.status(), StatusCode::SEE_OTHER);
        assert!(account.attempts.lock().await.is_empty());

        let provider = AppState::fixture("test", "user", "test-user");
        let r = sign_in(State(provider), headers(), login("admin", PASSPHRASE)).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
}
