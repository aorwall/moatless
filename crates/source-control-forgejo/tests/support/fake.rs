//! A Forgejo over HTTPS, holding the repository `scripts/forgejo-test-instance.sh`
//! seeds, in the shapes Forgejo 15 answers with.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

pub const TOKEN: &str = "fake-forgejo-token";
pub const OWNER: &str = "moatless-e2e";
pub const REPO: &str = "skills";
pub const BRANCHES: usize = 61;
/// Forgejo's default `MAX_RESPONSE_ITEMS`.
const MAX_RESPONSE_ITEMS: usize = 50;
const SKILL: &str = "---\nname: review\ndescription: Review a change\n---\nRead the diff.\n";

/// What `/api/v1/version` answers.
#[derive(Clone)]
pub enum Version {
    Reports(&'static str),
    /// Gitea, which serves no `/api/forgejo/v1/version`.
    Gitea(&'static str),
    /// An instance with `REQUIRE_SIGNIN_VIEW` set.
    SignInRequired,
}

#[derive(Clone)]
struct Fake {
    base: String,
    version: Version,
}

pub struct FakeForgejo {
    pub host: String,
    pub ca_pem: String,
}

/// Serves a fake on `localhost` with a certificate from
/// `testdata/`, whose CA [`FakeForgejo::ca_pem`] holds.
pub async fn start(version: Version) -> FakeForgejo {
    let testdata = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata");
    let certs = CertificateDer::pem_file_iter(format!("{testdata}/localhost.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        std::fs::read(format!("{testdata}/localhost.key.der")).unwrap(),
    ));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();

    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("localhost:{}", tcp.local_addr().unwrap().port());
    let fake = Fake {
        base: format!("https://{host}"),
        version,
    };
    let app = Router::new()
        .route("/api/v1/version", get(version_of))
        .route("/api/forgejo/v1/version", get(forgejo_version))
        .route("/api/v1/user", get(user))
        .route("/api/v1/repos/search", get(search))
        .route("/api/v1/repos/{owner}/{repo}", get(repository))
        .route("/api/v1/repos/{owner}/{repo}/branches", get(branches))
        .route(
            "/api/v1/repos/{owner}/{repo}/contents/{*path}",
            get(contents),
        )
        .route("/api/v1/repos/{owner}/{repo}/raw/{*path}", get(raw))
        .route(
            "/api/v1/repos/{owner}/{repo}/archive/{archive}",
            get(archive),
        )
        .with_state(fake);
    let listener = Tls {
        tcp,
        acceptor: TlsAcceptor::from(Arc::new(config)),
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    FakeForgejo {
        host,
        ca_pem: std::fs::read_to_string(format!("{testdata}/ca.pem")).unwrap(),
    }
}

struct Tls {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
}

impl axum::serve::Listener for Tls {
    type Io = TlsStream<TcpStream>;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let Ok((stream, addr)) = self.tcp.accept().await else {
                continue;
            };
            if let Ok(tls) = self.acceptor.accept(stream).await {
                return (tls, addr);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.tcp.local_addr()
    }
}

/// `Some(true)` for the seeded token, `Some(false)` for another, `None` for
/// none.
fn signed_in(headers: &HeaderMap) -> Option<bool> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    Some(value == format!("token {TOKEN}"))
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"message": "The target couldn't be found.", "errors": []})),
    )
        .into_response()
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({"message": "user does not exist [uid: 0, name: ]"})),
    )
        .into_response()
}

/// The private repository is visible only to the seeded token; another token
/// is refused outright, as Forgejo refuses an unknown token on every route.
fn gate(headers: &HeaderMap, owner: &str, repo: &str) -> Option<Response> {
    match signed_in(headers) {
        Some(false) => Some(unauthorized()),
        None => Some(not_found()),
        Some(true) if owner != OWNER || repo != REPO => Some(not_found()),
        Some(true) => None,
    }
}

async fn version_of(State(fake): State<Fake>) -> Response {
    match fake.version {
        Version::Reports(v) | Version::Gitea(v) => {
            axum::Json(json!({"version": v})).into_response()
        }
        Version::SignInRequired => unauthorized(),
    }
}

async fn forgejo_version(State(fake): State<Fake>) -> Response {
    match fake.version {
        Version::Reports(v) => axum::Json(json!({"version": v})).into_response(),
        Version::Gitea(_) => not_found(),
        Version::SignInRequired => unauthorized(),
    }
}

async fn user(headers: HeaderMap) -> Response {
    match signed_in(&headers) {
        Some(true) => axum::Json(json!({"id": 1, "login": "moatless-admin"})).into_response(),
        _ => unauthorized(),
    }
}

async fn search(headers: HeaderMap) -> Response {
    match signed_in(&headers) {
        Some(false) => unauthorized(),
        _ => axum::Json(json!({"ok": true, "data": []})).into_response(),
    }
}

async fn repository(headers: HeaderMap, Path((owner, repo)): Path<(String, String)>) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    axum::Json(json!({
        "id": 1, "name": REPO, "full_name": format!("{OWNER}/{REPO}"),
        "private": true, "default_branch": "main",
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct Page {
    limit: Option<usize>,
    page: Option<usize>,
}

/// `main` then `feature-1..=60`, paged as Forgejo pages them: clamped to
/// `MAX_RESPONSE_ITEMS`, with `rel` links and `X-Total-Count`.
async fn branches(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Query(page): Query<Page>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    let limit = page
        .limit
        .unwrap_or(MAX_RESPONSE_ITEMS)
        .min(MAX_RESPONSE_ITEMS);
    let number = page.page.unwrap_or(1).max(1);
    let names: Vec<String> = std::iter::once("main".to_string())
        .chain((1..BRANCHES).map(|i| format!("feature-{i}")))
        .collect();
    let items: Vec<Value> = names
        .iter()
        .skip((number - 1) * limit)
        .take(limit)
        .map(|name| json!({"name": name, "protected": false}))
        .collect();
    let last = BRANCHES.div_ceil(limit);
    let url = |n: usize| {
        format!(
            "<{}/api/v1/repos/{OWNER}/{REPO}/branches?limit={limit}&page={n}>",
            fake.base
        )
    };
    let mut links = Vec::new();
    if number < last {
        links.push(format!("{}; rel=\"next\"", url(number + 1)));
        links.push(format!("{}; rel=\"last\"", url(last)));
    }
    if number > 1 {
        links.push(format!("{}; rel=\"first\"", url(1)));
        links.push(format!("{}; rel=\"prev\"", url(number - 1)));
    }
    (
        [
            (header::LINK, links.join(",")),
            (
                header::HeaderName::from_static("x-total-count"),
                BRANCHES.to_string(),
            ),
        ],
        axum::Json(items),
    )
        .into_response()
}

fn entry(path: &str, kind: &str, target: Option<&str>) -> Value {
    json!({
        "name": path.rsplit('/').next(),
        "path": path,
        "type": kind,
        "target": target,
        "content": null,
        "encoding": null,
    })
}

async fn contents(
    headers: HeaderMap,
    Path((owner, repo, path)): Path<(String, String, String)>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    let link = ".agents/skills/review";
    let body = match path.trim_end_matches('/') {
        ".agents/skills" => json!([entry(link, "symlink", Some("../../.claude/skills/review"))]),
        p if p == link => entry(link, "symlink", Some("../../.claude/skills/review")),
        ".claude/skills" => json!([entry(".claude/skills/review", "dir", None)]),
        ".claude/skills/review" => json!([entry(".claude/skills/review/SKILL.md", "file", None)]),
        _ => return not_found(),
    };
    axum::Json(body).into_response()
}

async fn raw(
    headers: HeaderMap,
    Path((owner, repo, path)): Path<(String, String, String)>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    match path.as_str() {
        ".claude/skills/review/SKILL.md" => SKILL.into_response(),
        ".moatless/workspaces.yaml" => "workspaces: []\n".into_response(),
        _ => not_found(),
    }
}

async fn archive(
    headers: HeaderMap,
    Path((owner, repo, archive)): Path<(String, String, String)>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    match archive.strip_suffix(".tar.gz") {
        // A gzip header and a few bytes: only the length and magic are read.
        Some("main") => vec![0x1f_u8, 0x8b, 0x08, 0, 0, 0, 0, 0, 0, 3].into_response(),
        _ => not_found(),
    }
}
