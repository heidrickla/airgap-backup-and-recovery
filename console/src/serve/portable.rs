use super::{Shared, api::guard_write};
use crate::{paths::REQUESTS, portable};
use axum::{
    Json,
    body::{Bytes, to_bytes},
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::path::PathBuf;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

async fn body(state: Shared, request: Request, limit: usize) -> Result<Bytes, Box<Response>> {
    guard_write(&state, request.headers())?;
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_none_or(|v| v != "application/octet-stream")
    {
        return Err(Box::new(error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Upload Airgap files as binary data.",
        )));
    }
    to_bytes(request.into_body(), limit).await.map_err(|_| {
        Box::new(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The upload could not be read within the size limit.",
        ))
    })
}

async fn task(f: impl FnOnce() -> portable::Res<Response> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(response)) => response,
        Ok(Err(message)) => error(StatusCode::BAD_REQUEST, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The portability operation could not finish.",
        ),
    }
}

fn verified(bytes: &[u8]) -> portable::Res<portable::Verified> {
    let (key, archive) = bytes
        .split_at_checked(portable::KEY_FILE_LEN)
        .ok_or("Supply both the archive and its recovery key file.")?;
    portable::verify(archive.to_vec(), key)
}

pub(super) async fn run(
    State(state): State<Shared>,
    Path(op): Path<String>,
    request: Request,
) -> Response {
    let limit = match op.as_str() {
        "export" => portable::KEY_FILE_LEN,
        "preview" => portable::KEY_FILE_LEN + portable::MAX_ARCHIVE,
        _ => return error(StatusCode::NOT_FOUND, "Unknown portability operation."),
    };
    let bytes = match body(state, request, limit).await {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    task(move || {
        if op == "export" {
            let archive = portable::export(&bytes)?;
            return Ok((
                [
                    (header::CONTENT_TYPE, "application/octet-stream"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=airgap-configuration.airgap",
                    ),
                ],
                archive,
            )
                .into_response());
        }
        Ok(Json(verified(&bytes)?.preview).into_response())
    })
    .await
}

pub(super) async fn prepare(
    State(state): State<Shared>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let bytes = match body(
        state,
        request,
        portable::KEY_FILE_LEN + portable::MAX_ARCHIVE,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    task(move || {
        let verified = verified(&bytes)?;
        if verified.preview.id != id {
            return Err("The archive changed. Preview its recovery plan again.".into());
        }
        let directory = PathBuf::from(REQUESTS).join(format!("portable-{id}"));
        verified.prepare_at(&directory)?;
        Ok(Json(json!({"directory": directory})).into_response())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        serve::{AppState, Config, auth::Session},
        timefmt::now,
    };
    use axum::body::Body;
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    fn state() -> Shared {
        Arc::new(AppState {
            cfg: Config {
                client_id: String::new(),
                client_secret: None,
                issuer: String::new(),
                allowed_groups: vec![],
                listen: vec![],
                callbacks: vec![],
                ca_bundle: String::new(),
            },
            sessions: Mutex::new(HashMap::from([(
                "fixture".into(),
                Session {
                    user: "operator".into(),
                    actor: "a".repeat(64),
                    expires: now() + 100,
                },
            )])),
            pending: Mutex::new(HashMap::new()),
            discovery: Mutex::new(None),
        })
    }

    fn request(cookie: bool, browser_header: bool, origin: &str, contents: Body) -> Request {
        let mut request = Request::builder()
            .method("POST")
            .header(header::HOST, "airgap.example.com")
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "application/octet-stream");
        if cookie {
            request = request.header(header::COOKIE, "airgap_session=fixture");
        }
        if browser_header {
            request = request.header("x-airgap-request", "1");
        }
        request.body(contents).unwrap()
    }

    #[tokio::test]
    async fn portable_requests_require_authentication_same_origin_and_bounded_binary_input() {
        let origin = "https://airgap.example.com";
        for (cookie, browser, actual_origin, expected) in [
            (false, true, origin, StatusCode::UNAUTHORIZED),
            (true, false, origin, StatusCode::FORBIDDEN),
            (
                true,
                true,
                "https://other.example.com",
                StatusCode::FORBIDDEN,
            ),
        ] {
            let response = run(
                State(state()),
                Path("export".into()),
                request(cookie, browser, actual_origin, Body::empty()),
            )
            .await;
            assert_eq!(response.status(), expected);
        }
        let too_large = Body::from(vec![0; portable::KEY_FILE_LEN + 1]);
        let response = run(
            State(state()),
            Path("export".into()),
            request(true, true, origin, too_large),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let response = prepare(
            State(state()),
            Path("fixture".into()),
            request(true, true, origin, Body::empty()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let contents = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(
            std::str::from_utf8(&contents)
                .unwrap()
                .contains("Supply both the archive and its recovery key file")
        );
    }
}
