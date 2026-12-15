//! Signed-in reads from the local reporting ledger and archives.
use super::{
    Shared,
    api::{blocking_read, guard},
};
use crate::{
    reports::{self, Filter, Report},
    timefmt::now,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;

pub(super) fn router() -> Router<Shared> {
    Router::new()
        .route("/api/reports/preview", get(preview))
        .route("/api/reports/preview/{table}/{page}", get(page))
        .route("/api/reports/export", get(export))
        .route("/api/reports/print", get(print))
        .route("/api/reports/schedules", get(schedules))
        .route("/api/reports/archive/{id}", get(archive))
        .route(
            "/api/reports/archive/{id}/{table}/{page}",
            get(archive_page),
        )
        .route("/api/reports/archive/{id}/export", get(archive_export))
        .route("/api/reports/archive/{id}/print", get(archive_print))
}

#[derive(Clone, Copy)]
enum Display {
    Preview,
    Print,
    Csv,
    Page,
}

fn present(report: Report, display: Display, table: &str, page: usize) -> Response {
    match display {
        Display::Preview | Display::Page => Json(report.window(table, page)).into_response(),
        Display::Print => Json(report.printable()).into_response(),
        Display::Csv => match report.csv("") {
            Ok(csv) => (
                [
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"airgap-report.csv\"",
                    ),
                ],
                csv,
            )
                .into_response(),
            Err(error) => failure(StatusCode::BAD_REQUEST, &error),
        },
    }
}

fn failure(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({"error":error}))).into_response()
}

struct RequestView {
    display: Display,
    table: String,
    page: usize,
}

impl RequestView {
    fn new(display: Display) -> Self {
        Self {
            display,
            table: String::new(),
            page: 0,
        }
    }

    fn paged(table: String, page: usize) -> Self {
        Self {
            display: Display::Page,
            table,
            page,
        }
    }
}

async fn live_response(
    state: Shared,
    headers: HeaderMap,
    filter: Filter,
    view: RequestView,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    if let Err(error) = filter.validate() {
        return failure(StatusCode::BAD_REQUEST, &error);
    }
    match blocking_read(move || reports::report(filter, now())).await {
        Ok(report) => present(report, view.display, &view.table, view.page),
        Err(error) => failure(StatusCode::SERVICE_UNAVAILABLE, &error),
    }
}

async fn preview(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(filter): Query<Filter>,
) -> Response {
    live_response(state, headers, filter, RequestView::new(Display::Preview)).await
}

async fn page(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(filter): Query<Filter>,
    Path((table, page)): Path<(String, usize)>,
) -> Response {
    live_response(state, headers, filter, RequestView::paged(table, page)).await
}

async fn export(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(filter): Query<Filter>,
) -> Response {
    live_response(state, headers, filter, RequestView::new(Display::Csv)).await
}

async fn print(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(filter): Query<Filter>,
) -> Response {
    live_response(state, headers, filter, RequestView::new(Display::Print)).await
}

async fn schedules(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    match blocking_read(reports::schedule_state).await {
        Ok(state) => Json(state).into_response(),
        Err(error) => failure(StatusCode::SERVICE_UNAVAILABLE, &error),
    }
}

async fn archive_response(
    state: Shared,
    headers: HeaderMap,
    id: String,
    view: RequestView,
) -> Response {
    if let Err(r) = guard(&state, &headers) {
        return *r;
    }
    match blocking_read(move || reports::archive(&id)).await {
        Ok(Some(mut archive)) => match view.display {
            Display::Preview | Display::Page => {
                archive.report = archive.report.window(&view.table, view.page);
                Json(archive).into_response()
            }
            _ => present(archive.report, view.display, &view.table, view.page),
        },
        Ok(None) => failure(
            StatusCode::NOT_FOUND,
            "This report archive is unavailable or has expired.",
        ),
        Err(error) => failure(StatusCode::SERVICE_UNAVAILABLE, &error),
    }
}

async fn archive(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    archive_response(state, headers, id, RequestView::new(Display::Preview)).await
}

async fn archive_page(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path((id, table, page)): Path<(String, String, usize)>,
) -> Response {
    archive_response(state, headers, id, RequestView::paged(table, page)).await
}

async fn archive_export(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    archive_response(state, headers, id, RequestView::new(Display::Csv)).await
}

async fn archive_print(
    State(state): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    archive_response(state, headers, id, RequestView::new(Display::Print)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::{AppState, Config, auth::Session};
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    #[tokio::test]
    async fn reporting_routes_require_a_console_session_and_validate_filters() {
        let state = Arc::new(AppState {
            cfg: Config {
                client_id: String::new(),
                client_secret: None,
                issuer: String::new(),
                allowed_groups: vec![],
                listen: vec![],
                callbacks: vec![],
                ca_bundle: String::new(),
            },
            sessions: Mutex::new(
                [(
                    "test-session".into(),
                    Session {
                        user: "reports test".into(),
                        actor: "test-actor".into(),
                        expires: now() + 300,
                    },
                )]
                .into(),
            ),
            pending: Mutex::new(Default::default()),
            discovery: Mutex::new(None),
        });
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router().with_state(state))
                .await
                .unwrap();
        });
        let request = |path: &'static str, auth: &'static str| async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut stream = TcpStream::connect(address).await.unwrap();
                let req = format!(
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}\r\n"
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut bytes = Vec::new();
                stream.read_to_end(&mut bytes).await.unwrap();
                String::from_utf8(bytes).unwrap()
            })
            .await
            .unwrap()
        };
        for path in [
            "/api/reports/preview",
            "/api/reports/preview/jobs/1",
            "/api/reports/export",
            "/api/reports/print",
            "/api/reports/schedules",
            "/api/reports/archive/example",
            "/api/reports/archive/example/jobs/1",
            "/api/reports/archive/example/export",
            "/api/reports/archive/example/print",
        ] {
            let response = request(path, "Authorization: Bearer generic-status-token\r\n").await;
            assert!(response.starts_with("HTTP/1.1 401"), "{path}: {response}");
        }
        let authenticated = request(
            "/api/reports/preview?days=13",
            "Cookie: airgap_session=test-session\r\n",
        )
        .await;
        assert!(authenticated.starts_with("HTTP/1.1 400"), "{authenticated}");
        assert!(authenticated.contains("Invalid report filter."));
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}
