//! `airgap-console serve`, as user airgap: HTTPS, local or OpenID Connect sign-in, the page,
//! the read API and action requests. It holds no backup credential; root units do the work.

pub mod api;
mod auth;
mod directory;
mod local;
mod portable;
mod protection;
mod reporting;
mod secret;
pub(crate) mod setup;
mod tls;
pub(crate) use auth::random_hex;

use crate::paths::*;
use axum::Router;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use std::collections::HashMap;
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

pub const PAGE: &str = include_str!("../../assets/index.html");
/// The page script, the card layout, the Protect and Restore pages and the Backblaze and
/// recovery points pages, served together as `/app.js`.
pub const SCRIPT: &str = concat!(
    include_str!("../../assets/app.js"),
    "\n",
    include_str!("../../assets/guest-files.js"),
    "\n",
    include_str!("../../assets/application-recovery.js"),
    "\n",
    include_str!("../../assets/directory-recovery.js"),
    "\n",
    include_str!("../../assets/cleanroom.js"),
    "\n",
    include_str!("../../assets/layout.js"),
    "\n",
    include_str!("../../assets/inventory.js"),
    "\n",
    include_str!("../../assets/inventory-backups.js"),
    "\n",
    include_str!("../../assets/service-links.js"),
    "\n",
    include_str!("../../assets/operations.js"),
    "\n",
    include_str!("../../assets/jobs.js"),
    "\n",
    include_str!("../../assets/job-rules.js"),
    "\n",
    include_str!("../../assets/storage.js"),
    "\n",
    include_str!("../../assets/menus.js"),
    "\n",
    include_str!("../../assets/metrics.js"),
    "\n",
    include_str!("../../assets/archive.js"),
    "\n",
    include_str!("../../assets/cleanup.js"),
    "\n",
    include_str!("../../assets/dashboard.js"),
    "\n",
    include_str!("../../assets/repo-setup.js"),
    "\n",
    include_str!("../../assets/portable.js"),
    "\n",
    include_str!("../../assets/reports.js"),
    "\n",
    include_str!("../../assets/start.js"),
    "\n",
    include_str!("../../assets/workspace.js")
);

pub struct Config {
    listen: Vec<String>,
    sign_in: SignIn,
}

enum SignIn {
    Provider(Provider),
    Local(local::Administrator),
}

struct Provider {
    client_id: String,
    /// None for a public client (PKCE only), which is how the console is registered.
    client_secret: Option<String>,
    issuer: String,
    allowed_groups: Vec<String>,
    /// The redirect URIs registered with the identity provider, by the Host each serves
    /// (`console.callbacks` in the site file).
    callbacks: Vec<(String, String)>,
    /// The CA bundle the identity provider's certificate is checked against
    /// (`console.ca_bundle` in the site file).
    ca_bundle: String,
}

pub struct AppState {
    cfg: Config,
    sessions: Mutex<HashMap<String, auth::Session>>,
    pending: Mutex<HashMap<String, auth::Pending>>,
    discovery: Mutex<Option<auth::Endpoints>>,
}

pub type Shared = Arc<AppState>;

impl AppState {
    fn new(cfg: Config) -> Shared {
        Arc::new(Self {
            cfg,
            sessions: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            discovery: Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn fixture(id: &str, user: &str, actor: &str) -> Shared {
        let state = Self::new(Config {
            listen: vec![],
            sign_in: SignIn::Provider(Provider {
                client_id: String::new(),
                client_secret: None,
                issuer: String::new(),
                allowed_groups: vec![],
                callbacks: vec![],
                ca_bundle: String::new(),
            }),
        });
        state.sessions.lock().unwrap().insert(
            id.into(),
            auth::Session {
                user: user.into(),
                actor: actor.into(),
                expires: crate::timefmt::now() + 300,
            },
        );
        state
    }
}

fn config() -> Result<Config, String> {
    let text = std::fs::read_to_string(OIDC_ENV).map_err(|e| format!("{OIDC_ENV}: {e}"))?;
    config_from(&settings(&text))
}

fn settings(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn config_from(env: &HashMap<String, String>) -> Result<Config, String> {
    let get = |k: &str| {
        env.get(k)
            .cloned()
            .filter(|v| !v.is_empty())
            .ok_or(format!("{k} missing from {OIDC_ENV}"))
    };
    let listen = list(
        env.get("AIRGAP_LISTEN")
            .map_or("0.0.0.0:443,0.0.0.0:8443", String::as_str),
    );
    if listen.is_empty() {
        return Err(format!(
            "AIRGAP_LISTEN needs at least one address in {OIDC_ENV}"
        ));
    }
    // A missing mode means a pre-wizard OIDC installation. A provider failure
    // can never select another way to sign in.
    let sign_in = match env.get("AIRGAP_SIGN_IN").map(String::as_str) {
        Some("local") => SignIn::Local(local::Administrator::load(
            get("AIRGAP_LOCAL_USER")?,
            get("AIRGAP_LOCAL_HASH")?,
            crate::site::string("console.url")?,
        )?),
        None | Some("oidc") => {
            let allowed_groups = list(&get("AIRGAP_ALLOWED_GROUPS")?);
            if allowed_groups.is_empty() {
                return Err(
                    "Supply at least one administrator group in AIRGAP_ALLOWED_GROUPS".into(),
                );
            }
            SignIn::Provider(Provider {
                client_id: get("AIRGAP_OIDC_CLIENT_ID")?,
                client_secret: get("AIRGAP_OIDC_CLIENT_SECRET").ok(),
                issuer: get("AIRGAP_OIDC_ISSUER")?,
                allowed_groups,
                callbacks: crate::site::string_map("console.callbacks")?,
                ca_bundle: crate::site::string("console.ca_bundle")?,
            })
        }
        Some(_) => return Err(format!("Unknown AIRGAP_SIGN_IN in {OIDC_ENV}")),
    };
    Ok(Config { listen, sign_in })
}

fn write_overview(mut out: impl Write, data: &serde_json::Value) -> io::Result<()> {
    // A pipeline reader can finish early, for example when using head.
    match writeln!(out, "{data}").and_then(|()| out.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// `airgap-console overview`: the page's data as JSON on stdout, for checking from a shell.
pub fn print_overview() -> ExitCode {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|rt| {
            let data = rt.block_on(api::build_overview("shell"));
            write_overview(io::stdout().lock(), &data)
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "overview: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The same collected facts feed inventory alerts and durable reports.
pub(crate) fn inventory_view(
    record_reports: bool,
) -> Result<(api::Gathered, Vec<crate::reports::Change>), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(rt.block_on(api::gather_inventory(record_reports)))
}

pub fn main() -> ExitCode {
    let cfg = match config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "serve: {e}\nRun sudo airgap-console setup on the server to finish setup or check the current settings."
            );
            return ExitCode::from(78);
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("serve: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tls = match tls::installed() {
        Ok(tls) => tls,
        Err(e) => {
            eprintln!(
                "serve: {e}\nRun sudo airgap-console setup to check your certificate and key."
            );
            return ExitCode::from(78);
        }
    };
    match rt.block_on(serve(cfg, tls)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("serve: {e}");
            ExitCode::FAILURE
        }
    }
}

fn router(state: Shared) -> Router {
    let sign_in = match state.cfg.sign_in {
        SignIn::Local(_) => local::router(),
        SignIn::Provider(_) => Router::new()
            .route("/auth/login", get(auth::login))
            .route("/auth/callback", get(auth::callback)),
    };
    sign_in
        .route("/", get(api::page))
        .route("/app.js", get(script))
        .route(
            "/jobs.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../assets/jobs.css"),
                )
            }),
        )
        .route(
            "/storage.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    concat!(
                        include_str!("../../assets/storage.css"),
                        "\n",
                        include_str!("../../assets/menus.css"),
                        "\n",
                        include_str!("../../assets/archive.css"),
                        "\n",
                        include_str!("../../assets/cleanup.css"),
                        "\n",
                        include_str!("../../assets/shell.css"),
                        "\n",
                        include_str!("../../assets/points.css"),
                        "\n",
                        include_str!("../../assets/inventory.css"),
                        "\n",
                        include_str!("../../assets/operations.css"),
                        "\n",
                        include_str!("../../assets/portable.css"),
                        "\n",
                        include_str!("../../assets/application-recovery.css"),
                        "\n",
                        include_str!("../../assets/reports.css"),
                        "\n",
                        include_str!("../../assets/start.css")
                    ),
                )
            }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route("/auth/logout", get(auth::logout))
        .route("/api/overview", get(api::overview))
        .route("/api/status", get(api::status))
        .route("/api/start", get(api::start))
        .route("/api/plan", get(api::plan))
        .merge(reporting::router())
        .route(
            "/api/jobs/membership-preview",
            post(api::membership_preview),
        )
        .route("/api/cleanup", get(api::cleanup))
        .route("/api/cleanup/review", post(api::cleanup_review))
        .route("/api/actions", get(api::actions).post(api::create_action))
        .route("/api/approvals", get(api::approvals))
        .route("/api/cleanrooms", get(api::cleanrooms))
        .route("/api/directory-recovery/{id}", get(directory::preview))
        .route("/api/actions/{id}", get(api::action_result))
        .route("/api/actions/{id}/log", get(api::action_log))
        .route("/api/actions/{id}/secret", post(secret::submit))
        .route("/api/download/{id}", get(api::download))
        .route("/api/ha/history", get(api::ha_history))
        .route("/api/ha/files", get(api::ha_files))
        .route("/api/refresh", post(api::refresh))
        .route("/api/portable/{operation}", post(portable::run))
        .route("/api/portable/prepare/{id}", post(portable::prepare))
        .layer(axum::middleware::map_response(security_headers))
        .with_state(state)
}

async fn serve(cfg: Config, tls: tokio_rustls::TlsAcceptor) -> Result<(), String> {
    let listen = cfg.listen.clone();
    let app = router(AppState::new(cfg));
    let mut servers = tokio::task::JoinSet::new();
    for addr in &listen {
        let listener = tls::TlsListener::bind(addr, tls.clone()).await?;
        println!("airgap-console serving https on {addr}");
        let app = app.clone();
        servers.spawn(async move { axum::serve(listener, app).await });
    }
    // The last run of this server may have ended with a power cut. The inventory, which runs as
    // root, removes what that left and reads the storage again. During setup there is no last run:
    // setup makes the first inventory itself, enables the timer last, and stops at a second one.
    if api::unit_enabled("airgap-inventory.timer").await
        && let Err(e) = api::start_unit("airgap-inventory.service").await
    {
        eprintln!("airgap-console: the inventory did not start: {e}");
    }
    // Every listener runs until the process ends; the first to stop takes the service down
    // so systemd restarts it whole.
    match servers.join_next().await {
        Some(Ok(Ok(()))) | None => Err("a listener stopped".into()),
        Some(Ok(Err(e))) => Err(e.to_string()),
        Some(Err(e)) => Err(e.to_string()),
    }
}

async fn script() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        SCRIPT,
    )
        .into_response()
}

async fn security_headers(mut r: Response) -> Response {
    let h: &mut HeaderMap = r.headers_mut();
    let set = |h: &mut HeaderMap, k: &'static str, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(
        h,
        "content-security-policy",
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
    );
    set(h, "x-content-type-options", "nosniff");
    h.entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    set(h, "x-frame-options", "DENY");
    set(h, "cache-control", "no-store");
    r
}

#[cfg(test)]
mod tests {
    use super::{HashMap, PAGE, SCRIPT, config_from, write_overview};

    #[test]
    fn overview_preserves_one_json_line_and_reports_short_writes() {
        let data = serde_json::json!({"jobs": 13});
        let mut buf = Vec::new();
        write_overview(&mut buf, &data).unwrap();
        assert_eq!(buf, b"{\"jobs\":13}\n");
        let mut short = [0u8; 3];
        let err = write_overview(&mut short[..], &data).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
    }

    #[cfg(unix)]
    #[test]
    fn overview_allows_the_reader_to_close_early() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(reader);
        write_overview(writer, &serde_json::json!({"jobs": 13})).unwrap();
    }

    /// Sign-in is not set up without the site file's callbacks and CA bundle: `serve` stops
    /// naming the file and the key, rather than guessing a redirect URI.
    #[test]
    fn sign_in_setup_needs_the_site_file() {
        let env: HashMap<String, String> = [
            ("AIRGAP_OIDC_CLIENT_ID", "c"),
            ("AIRGAP_OIDC_ISSUER", "https://idp.example.com/"),
            ("AIRGAP_ALLOWED_GROUPS", "admins"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let site = crate::site::TestSite::new(None);
        let e = config_from(&env).err().unwrap();
        assert!(
            e.contains("console.callbacks") && e.contains("absent.json"),
            "{e}"
        );
        drop(site);
        let _site = crate::site::TestSite::new(Some(
            r#"{"console": {"callbacks": {"backups.example.com": "https://backups.example.com/auth/callback"}}}"#,
        ));
        let e = config_from(&env).err().unwrap();
        assert!(e.contains("console.ca_bundle"), "{e}");
    }

    /// Every element the script looks up by id is on the page: a box moved or removed (the
    /// action log's old bottom box) fails here, not silently in the browser.
    #[test]
    fn every_id_the_script_reads_is_on_the_page() {
        let mut missing = Vec::new();
        for part in SCRIPT.split("$(\"").skip(1) {
            let Some(id) = part.split('"').next() else {
                continue;
            };
            if !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                && !PAGE.contains(&format!("id=\"{id}\""))
                && !SCRIPT.contains(&format!("id=\"{id}\""))
                && !["irField", "buField"]
                    .iter()
                    .any(|make| SCRIPT.contains(&format!("{make}(\"{id}\",")))
            {
                missing.push(id.to_string());
            }
        }
        missing.sort();
        missing.dedup();
        assert!(missing.is_empty(), "{missing:?}");
    }

    /// The run history and action log open their detail box under the clicked row: the rows
    /// carry their key, the box is a row of its own, and no box sits at the bottom any more.
    #[test]
    fn detail_boxes_open_under_their_row() {
        for needle in [
            "data-open=\"${esc(key)}\"",
            "data-open=\"act:${esc(a.id)}\"",
            "data-open=\"run:${esc(r.run)}\"",
            "detailRow(8, jobDetail(",
            "detailRow(9, runDetail(",
            "toggleOpen(\"act:\" + t.dataset.log)",
        ] {
            assert!(SCRIPT.contains(needle), "{needle}");
        }
        assert!(!PAGE.contains("id=\"logbox\""));
        assert!(!SCRIPT.contains("logbox"));
    }

    /// A card that is not ready offers Make ready, which opens both routes under it: a live fix
    /// (when the VM has a guest login) whose dialog asks for the typed name the row names (the
    /// a listed VM's), and a conversion mark. The card shows the state the view computed.
    #[test]
    fn make_ready_offers_both_routes_and_the_typed_confirmation() {
        for needle in [
            "data-mkready=\"${esc(r.vm)}\"",
            "OPEN.has(\"rdy:\" + r.vm) ? readyBox(d, r)",
            "data-fix=\"${esc(r.vm)}\"",
            "data-mark=\"${esc(r.vm)}\" data-v=\"convert\"",
            "data-mark=\"${esc(r.vm)}\" data-v=\"none\"",
            "act({ kind: \"engine-ready-fix\", vm: r.vm }",
            "r.confirm || null",
            "act({ kind: \"engine-ready-mark\", vm: t.dataset.mark, mark: t.dataset.v }",
            "const live = !r.live_fix_login",
            "${esc(r.state)}",
            "\"Make ready\"",
            ">Inspect again</button>`;",
            "data-inspect=\"${esc(r.vm)}\">Inspect again</button>",
        ] {
            assert!(SCRIPT.contains(needle), "{needle}");
        }
        // The removed sentence about manual fixes is gone from the card.
        assert!(!SCRIPT.contains("Every fix works while the VM is still on VMware"));
        // Route b says what restore-kvm will do, and no longer that it only marks.
        for needle in [
            "<code>airgap-engine restore-kvm</code> then writes its disks as raw images with a libvirt XML and runs virt-v2v-in-place on them before any boot.",
            "The images take their final name only after a clean conversion; a failed one is kept under a .failed name with an alert, and the backup is never touched.",
            "Importing into Proxmox (qm importdisk) is a manual step.",
            "No guest login is configured for ${esc(r.vm)}",
            "guest login needs ${esc(r.login_keys.join(\" and \"))} in creds.env, from the vault delivery",
            "first checks that its guest login can act as root",
        ] {
            assert!(SCRIPT.contains(needle), "{needle}");
        }
        assert!(!SCRIPT.contains("records the mark only"));
        assert!(!SCRIPT.contains("r.login_key)"));
    }

    /// Push to forge is on exactly when the overview gives no reason, asks for the repository's
    /// name, and both pages reach the same function.
    #[test]
    fn push_to_forge_follows_the_token_and_asks_for_the_name() {
        for needle in [
            "$(\"repo-push\").disabled = !!d.forge_push_disabled;",
            "$(\"repo-push\").onclick = () => pushForge($(\"repo-pick\").value);",
            "if (a === \"push\") return pushForge(r.path);",
            "act({ kind: \"push-forge\", mirror }, \"Push to forge\"",
            ", target);",
        ] {
            assert!(SCRIPT.contains(needle), "{needle}");
        }
    }

    /// Pressing and holding a scrollbar inside a card scrolls and never picks the card up: while a scrollbar is dragged no pointermove reaches the page, so the
    /// hold timer must not start on a scrollbar, and any scroll during a press cancels it.
    #[test]
    fn a_scrollbar_press_never_starts_a_card_move() {
        for needle in [
            "if (!card || e.target.closest(NO_DRAG) || onScrollbar(e, card)) return;",
            "(x >= el.clientWidth || y >= el.clientHeight)",
            "document.addEventListener(\"scroll\", cancelPress, { capture: true, passive: true });",
        ] {
            assert!(SCRIPT.contains(needle), "{needle}");
        }
    }
}
