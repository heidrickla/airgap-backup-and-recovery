//! `POST /api/actions/{id}/secret`: passes a typed login from the browser to the root action that
//! waits for it. The bytes are not parsed, logged or repeated here, and are wiped once sent.
use super::{Shared, api::guard_write, auth};
use crate::{
    connect::secret::{LIMIT, Refusal, forward},
    paths::REQUESTS,
    validate::{self, Action},
};
use axum::{
    Json,
    body::to_bytes,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::path::Path as FilePath;
use zeroize::Zeroizing;

const NOT_WAITING: &str = "This step is no longer waiting for a login. Start it again.";

fn refused(status: StatusCode, message: impl Into<String>) -> Response {
    let body = json!({"accepted": false, "error": message.into()});
    (status, Json(body)).into_response()
}

/// Only the person who started the action may answer it. The request file, which this process
/// wrote, is there for as long as the action runs.
fn started_by(requests: &FilePath, id: &str, actor: &str) -> bool {
    std::fs::read(requests.join(format!("{id}.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<validate::Request>(&bytes).ok())
        .is_some_and(|r| {
            r.id == id
                && match r.action {
                    Action::Connect { .. } => true,
                    Action::Cleanup { ref task } => crate::cleanup::asks_for_key(task),
                    _ => false,
                }
                && !actor.is_empty()
                && r.actor.as_deref() == Some(actor)
        })
}

pub(super) async fn submit(
    State(state): State<Shared>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    submit_to(state, FilePath::new(REQUESTS), id, request, forward).await
}

async fn submit_to(
    state: Shared,
    requests: &FilePath,
    id: String,
    request: Request,
    send: impl FnOnce(&str, &[u8]) -> Result<(), Refusal> + Send + 'static,
) -> Response {
    let headers = request.headers();
    if let Err(response) = guard_write(&state, headers) {
        return *response;
    }
    // `guard_write` compares an Origin that is present. Every browser sends one with a POST.
    if !headers.contains_key(header::ORIGIN) {
        return refused(StatusCode::FORBIDDEN, "missing request origin");
    }
    if headers
        .get(header::CONTENT_TYPE)
        .is_none_or(|v| v != "application/json")
    {
        return refused(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Send the login as JSON.",
        );
    }
    let Some(session) = auth::session(&state, headers) else {
        return refused(StatusCode::UNAUTHORIZED, "sign in at /auth/login");
    };
    if !validate::id_ok(&id) || !started_by(requests, &id, &session.actor) {
        return refused(
            StatusCode::FORBIDDEN,
            "Only the person who started this step can enter its login.",
        );
    }
    let Ok(body) = to_bytes(request.into_body(), LIMIT).await else {
        return refused(StatusCode::PAYLOAD_TOO_LARGE, "The login is too long.");
    };
    let body = Zeroizing::new(Vec::from(body));
    match tokio::task::spawn_blocking(move || send(&id, &body)).await {
        Ok(Ok(())) => Json(json!({"accepted": true})).into_response(),
        Ok(Err(Refusal::Refused(why))) => refused(StatusCode::BAD_REQUEST, why),
        Ok(Err(Refusal::NotWaiting)) => refused(StatusCode::CONFLICT, NOT_WAITING),
        Err(_) => refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The login could not be passed on. Start again.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{serve::AppState, testdir::TempDir};
    use axum::body::Body;
    use std::sync::{Arc, Mutex};

    const ID: &str = "20261225T010203-abcdef";
    const ORIGIN: &str = "https://airgap.example.com";

    fn actor() -> String {
        "a".repeat(64)
    }

    fn requests(actor: Option<&str>, action: serde_json::Value) -> TempDir {
        let d = TempDir::new("secret-route");
        let request = json!({
            "id": ID, "requested_by": "operator", "requested_at": 1,
            "actor": actor, "action": action,
        });
        std::fs::write(d.join(format!("{ID}.json")), request.to_string()).unwrap();
        d
    }

    fn connect() -> serde_json::Value {
        json!({"kind": "connect", "task": {"op": "list-disks"}})
    }

    struct Sent {
        id: &'static str,
        cookie: bool,
        page: bool,
        origin: Option<&'static str>,
        kind: &'static str,
        body: Vec<u8>,
        answer: Result<(), Refusal>,
    }

    fn sent() -> Sent {
        Sent {
            id: ID,
            cookie: true,
            page: true,
            origin: Some(ORIGIN),
            kind: "application/json",
            body: br#"{"fields":{"password":"MARKER-2b"}}"#.to_vec(),
            answer: Ok(()),
        }
    }

    /// The status and body of the answer, and what reached the action.
    async fn submit(d: &TempDir, sent: Sent) -> (StatusCode, String, Option<Vec<u8>>) {
        let mut request = Request::builder()
            .method("POST")
            .header(header::HOST, "airgap.example.com")
            .header(header::CONTENT_TYPE, sent.kind);
        if sent.cookie {
            request = request.header(header::COOKIE, "airgap_session=fixture");
        }
        if sent.page {
            request = request.header("x-airgap-request", "1");
        }
        if let Some(origin) = sent.origin {
            request = request.header(header::ORIGIN, origin);
        }
        let reached: Arc<Mutex<Option<Vec<u8>>>> = Arc::default();
        let seen = reached.clone();
        let response = submit_to(
            AppState::fixture("fixture", "operator", &actor()),
            d,
            sent.id.into(),
            request.body(Body::from(sent.body)).unwrap(),
            move |id, body| {
                assert_eq!(id, ID);
                *seen.lock().unwrap() = Some(body.to_vec());
                sent.answer
            },
        )
        .await;
        let status = response.status();
        let text = to_bytes(response.into_body(), 4096).await.unwrap();
        let reached = reached.lock().unwrap().take();
        (status, String::from_utf8(text.to_vec()).unwrap(), reached)
    }

    #[tokio::test]
    async fn the_requester_s_login_reaches_the_action_and_is_not_repeated() {
        let d = requests(Some(&actor()), connect());
        let (status, text, reached) = submit(&d, sent()).await;
        assert_eq!(
            (status, text.as_str()),
            (StatusCode::OK, r#"{"accepted":true}"#)
        );
        assert_eq!(reached.unwrap(), sent().body);
        for (answer, expected) in [
            (Refusal::NotWaiting, StatusCode::CONFLICT),
            (Refusal::Refused("no".into()), StatusCode::BAD_REQUEST),
        ] {
            let (status, text, _) = submit(
                &d,
                Sent {
                    answer: Err(answer),
                    ..sent()
                },
            )
            .await;
            assert_eq!(status, expected);
            assert!(text.contains(r#""accepted":false"#) && !text.contains("MARKER"));
        }
        // Nothing was written beside the request.
        assert_eq!(std::fs::read_dir(&*d).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_login_from_anywhere_but_the_page_goes_nowhere() {
        let d = requests(Some(&actor()), connect());
        for (sent, expected) in [
            (
                Sent {
                    cookie: false,
                    ..sent()
                },
                StatusCode::UNAUTHORIZED,
            ),
            (
                Sent {
                    page: false,
                    ..sent()
                },
                StatusCode::FORBIDDEN,
            ),
            (
                Sent {
                    origin: None,
                    ..sent()
                },
                StatusCode::FORBIDDEN,
            ),
            (
                Sent {
                    origin: Some("https://other.example.com"),
                    ..sent()
                },
                StatusCode::FORBIDDEN,
            ),
            (
                Sent {
                    kind: "text/plain",
                    ..sent()
                },
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                Sent {
                    body: vec![b' '; LIMIT + 1],
                    ..sent()
                },
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                Sent {
                    id: "../x",
                    ..sent()
                },
                StatusCode::FORBIDDEN,
            ),
            (
                Sent {
                    id: "20261225T010203-000000",
                    ..sent()
                },
                StatusCode::FORBIDDEN,
            ),
        ] {
            let (status, text, reached) = submit(&d, sent).await;
            assert_eq!(status, expected, "{text}");
            assert!(reached.is_none());
            assert!(!text.contains("MARKER"));
        }
    }

    #[tokio::test]
    async fn a_clean_up_takes_its_delete_key_the_same_way() {
        let task = |t: serde_json::Value| json!({"kind": "cleanup", "task": t});
        let due = || task(json!({"do": "due"}));
        let (status, _, reached) = submit(&requests(Some(&actor()), due()), sent()).await;
        assert!(status == StatusCode::OK && reached.is_some());
        for d in [
            requests(Some(&"b".repeat(64)), due()),
            requests(Some(&actor()), task(json!({"do": "scan"}))),
        ] {
            let (status, _, reached) = submit(&d, sent()).await;
            assert!(status == StatusCode::FORBIDDEN && reached.is_none());
        }
    }

    #[tokio::test]
    async fn only_the_person_who_started_a_connect_action_may_answer_it() {
        let other = "b".repeat(64);
        for d in [
            requests(Some(&other), connect()),
            requests(None, connect()),
            requests(Some(&actor()), json!({"kind": "run", "job": "heartbeat"})),
        ] {
            let (status, _, reached) = submit(&d, sent()).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(reached.is_none());
        }
    }
}
