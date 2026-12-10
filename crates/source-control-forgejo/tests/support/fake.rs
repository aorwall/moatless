//! A Forgejo over HTTPS, holding the repository `scripts/forgejo-test-instance.sh`
//! seeds, in the shapes Forgejo 15 answers with.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

pub const TOKEN: &str = "fake-forgejo-token";
/// Signs in as [`BOT`], who may push.
pub const BOT_TOKEN: &str = "fake-forgejo-bot-token";
pub const BOT: &str = "moatless-bot";
/// Signs [`BOT`] in to the web UI.
pub const BOT_PASSWORD: &str = "fake-forgejo-bot-password";
/// The session cookie sign-in number `n` sets; only the latest one is valid.
fn session_cookie(n: u64) -> String {
    format!("i_like_gitea=fake-session-{n}")
}
/// What the job log at attempt 1 of every job holds.
pub const JOB_LOG: &str = "2026-12-10T08:48:40Z Error: config invalid\n";
/// Reads the repository but may not push to it.
pub const READER_TOKEN: &str = "fake-forgejo-reader-token";
/// The reader's, scoped to `read:repository` alone.
pub const REPOSITORY_TOKEN: &str = "fake-forgejo-repository-token";
pub const OWNER: &str = "moatless-e2e";
pub const REPO: &str = "skills";
/// The account [`TOKEN`] signs in as.
const USER: &str = "moatless-admin";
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
    /// Every pull request opened, numbered from 1 by position.
    pulls: Arc<Mutex<Vec<Value>>>,
    /// How many web sign-ins there have been; a session older than the latest
    /// is signed out.
    sessions: Arc<std::sync::atomic::AtomicU64>,
}

pub struct FakeForgejo {
    pub host: String,
    pub ca_pem: String,
    sessions: Arc<std::sync::atomic::AtomicU64>,
}

impl FakeForgejo {
    /// Signs every web session out, as Forgejo does when one expires.
    pub fn expire_sessions(&self) {
        self.sessions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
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
        pulls: Arc::default(),
        sessions: Arc::default(),
    };
    let sessions = fake.sessions.clone();
    let app = Router::new()
        .route("/api/v1/version", get(version_of))
        .route("/api/forgejo/v1/version", get(forgejo_version))
        .route("/api/v1/user", get(user))
        .route("/api/v1/repos/search", get(search))
        .route("/api/v1/orgs/{org}/repos", get(org_repos))
        .route("/api/v1/users/{user}/repos", get(user_repos))
        .route("/api/v1/repos/{owner}/{repo}", get(repository))
        .route("/api/v1/repos/{owner}/{repo}/branches", get(branches))
        .route(
            "/api/v1/repos/{owner}/{repo}/branches/{*branch}",
            get(branch),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/pulls",
            get(list_pulls).post(create_pull),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/pulls/{number}",
            get(read_pull).patch(edit_pull),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/pulls/{number}/merge",
            post(merge_pull),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/issues/{number}/comments",
            post(comment),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/contents/{*path}",
            get(contents),
        )
        .route("/api/v1/repos/{owner}/{repo}/raw/{*path}", get(raw))
        .route(
            "/api/v1/repos/{owner}/{repo}/actions/tasks",
            get(action_tasks),
        )
        .route("/user/login", post(sign_in))
        .route(
            "/{owner}/{repo}/actions/runs/{run}/jobs/{job}",
            get(job_page),
        )
        .route(
            "/{owner}/{repo}/actions/runs/{run}/jobs/{job}/attempt/{attempt}/logs",
            get(job_log),
        )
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
        sessions,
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
    Some(
        [TOKEN, BOT_TOKEN, READER_TOKEN, REPOSITORY_TOKEN]
            .contains(&value.trim_start_matches("token ")),
    )
}

/// The known token `headers` presents.
fn signed_in_as(headers: &HeaderMap) -> Option<&'static str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    [TOKEN, BOT_TOKEN, READER_TOKEN, REPOSITORY_TOKEN]
        .into_iter()
        .find(|token| value == format!("token {token}"))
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
    match signed_in_as(&headers) {
        Some(BOT_TOKEN) => axum::Json(json!({"id": 2, "login": BOT})).into_response(),
        Some(READER_TOKEN) => {
            axum::Json(json!({"id": 3, "login": "moatless-reader"})).into_response()
        }
        Some(_) => axum::Json(json!({"id": 1, "login": USER})).into_response(),
        None => unauthorized(),
    }
}

/// One page holding [`REPO`] for a known token, then an empty one.
async fn search(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Query(page): Query<Listing>,
) -> Response {
    let data = match signed_in(&headers) {
        Some(false) => return unauthorized(),
        Some(true) if page.page.unwrap_or(1) == 1 => json!([listed_repository(&fake.base)]),
        _ => json!([]),
    };
    axum::Json(json!({"ok": true, "data": data})).into_response()
}

/// Forgejo's refusal of a token lacking the route's scope category.
fn missing_scope(scope: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({
            "message": format!("token does not have at least one of required scope(s): [{scope}]"),
        })),
    )
        .into_response()
}

async fn repository(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    let push = signed_in_as(&headers) != Some(READER_TOKEN);
    let mut body = listed_repository(&fake.base);
    body["default_delete_branch_after_merge"] = json!(true);
    body["permissions"] = json!({"admin": false, "push": push, "pull": true});
    axum::Json(body).into_response()
}

fn listed_repository(base: &str) -> Value {
    json!({
        "id": 1, "name": REPO, "full_name": format!("{OWNER}/{REPO}"),
        "html_url": format!("{base}/{OWNER}/{REPO}"),
        "owner": {"id": 4, "login": OWNER},
        "private": true, "archived": false, "default_branch": "main", "description": "",
    })
}

/// [`OWNER`] is an organization holding [`REPO`]; any other name is not one.
async fn org_repos(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Response {
    if signed_in_as(&headers) == Some(REPOSITORY_TOKEN) {
        return missing_scope("read:organization");
    }
    match signed_in(&headers) {
        Some(false) => unauthorized(),
        _ if org != OWNER => not_found(),
        Some(true) => axum::Json(json!([listed_repository(&fake.base)])).into_response(),
        None => axum::Json(json!([])).into_response(),
    }
}

/// [`USER`] owns no repository; any other name is no account.
async fn user_repos(headers: HeaderMap, Path(user): Path<String>) -> Response {
    if signed_in_as(&headers) == Some(REPOSITORY_TOKEN) {
        return missing_scope("read:user");
    }
    match signed_in(&headers) {
        Some(false) => unauthorized(),
        _ if user != USER => not_found(),
        _ => axum::Json(json!([])).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct Listing {
    limit: Option<usize>,
    page: Option<usize>,
    poster: Option<String>,
}

/// `main` then `feature-1..=60`, paged as Forgejo pages them: clamped to
/// `MAX_RESPONSE_ITEMS`, with `rel` links and `X-Total-Count`.
async fn branches(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Query(page): Query<Listing>,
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

/// The sha each seeded branch points at.
pub fn head_of(branch: &str) -> Option<String> {
    let seeded = branch == "main"
        || branch
            .strip_prefix("feature-")
            .and_then(|n| n.parse::<usize>().ok())
            .is_some_and(|n| (1..BRANCHES).contains(&n));
    seeded.then(|| if branch == "main" { "a" } else { "b" }.repeat(40))
}

async fn branch(
    headers: HeaderMap,
    Path((owner, repo, branch)): Path<(String, String, String)>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    match head_of(&branch) {
        Some(id) => axum::Json(json!({"name": branch, "commit": {"id": id}})).into_response(),
        None => not_found(),
    }
}

fn conflict(message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        axum::Json(json!({"message": message})),
    )
        .into_response()
}

async fn create_pull(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    let field = |key: &str| body[key].as_str().unwrap_or_default().to_string();
    let (head, base) = (field("head"), field("base"));
    if head_of(&head).is_none() || head_of(&base).is_none() || head == base {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({"message": "Invalid head or base"})),
        )
            .into_response();
    }
    let mut pulls = fake.pulls.lock().unwrap();
    if pulls
        .iter()
        .any(|pr| pr["head"]["ref"] == head.as_str() && pr["state"] == "open")
    {
        return conflict("pull request already exists for these targets");
    }
    let number = pulls.len() + 1;
    let pr = json!({
        "number": number, "title": field("title"), "body": field("body"),
        "state": "open", "merged": false, "draft": false,
        "html_url": format!("{}/{OWNER}/{REPO}/pulls/{number}", fake.base),
        "head": {"ref": head, "repo": {"full_name": format!("{OWNER}/{REPO}")}},
        "base": {"ref": base, "repo": {"full_name": format!("{OWNER}/{REPO}")}},
        "user": {"login": USER},
    });
    pulls.push(pr.clone());
    (StatusCode::CREATED, axum::Json(pr)).into_response()
}

/// Open pull requests, newest first, paged as Forgejo pages them. A `poster`
/// naming no account is answered 400, as Forgejo answers it.
async fn list_pulls(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo)): Path<(String, String)>,
    Query(page): Query<Listing>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    if page.poster.as_deref().is_some_and(|poster| poster != USER) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"message": "user does not exist"})),
        )
            .into_response();
    }
    let limit = page
        .limit
        .unwrap_or(MAX_RESPONSE_ITEMS)
        .min(MAX_RESPONSE_ITEMS);
    let pulls = fake.pulls.lock().unwrap();
    let open: Vec<&Value> = pulls
        .iter()
        .rev()
        .filter(|pr| pr["state"] == "open")
        .skip((page.page.unwrap_or(1).max(1) - 1) * limit)
        .take(limit)
        .collect();
    axum::Json(open).into_response()
}

/// Merges, then fails the branch deletion the body asks for, as a protected
/// head branch does.
async fn merge_pull(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, usize)>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    let mut pulls = fake.pulls.lock().unwrap();
    let Some(pr) = number.checked_sub(1).and_then(|i| pulls.get_mut(i)) else {
        return not_found();
    };
    pr["state"] = json!("closed");
    pr["merged"] = json!(true);
    if body["delete_branch_after_merge"] == true {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"message": "branch is protected"})),
        )
            .into_response();
    }
    StatusCode::OK.into_response()
}

async fn read_pull(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, usize)>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    let pulls = fake.pulls.lock().unwrap();
    match number.checked_sub(1).and_then(|i| pulls.get(i)) {
        Some(pr) => axum::Json(pr.clone()).into_response(),
        None => not_found(),
    }
}

async fn edit_pull(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, usize)>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    let mut pulls = fake.pulls.lock().unwrap();
    let Some(pr) = number.checked_sub(1).and_then(|i| pulls.get_mut(i)) else {
        return not_found();
    };
    for key in ["title", "body"] {
        if let Some(value) = body.get(key) {
            pr[key] = value.clone();
        }
    }
    if let Some(base) = body.get("base") {
        pr["base"]["ref"] = base.clone();
    }
    (StatusCode::CREATED, axum::Json(pr.clone())).into_response()
}

async fn comment(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, usize)>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    if number == 0 || number > fake.pulls.lock().unwrap().len() || body["body"].as_str().is_none() {
        return not_found();
    }
    let id = 1000 + number;
    (
        StatusCode::CREATED,
        axum::Json(json!({
            "id": id,
            "html_url": format!("{}/{OWNER}/{REPO}/pulls/{number}#issuecomment-{id}", fake.base),
            "body": body["body"],
        })),
    )
        .into_response()
}

/// The Actions tasks of a repository the token reads; none are listed.
async fn action_tasks(headers: HeaderMap, Path((owner, repo)): Path<(String, String)>) -> Response {
    if let Some(refused) = gate(&headers, &owner, &repo) {
        return refused;
    }
    axum::Json(json!({"total_count": 0, "workflow_runs": []})).into_response()
}

#[derive(serde::Deserialize)]
struct SignIn {
    user_name: String,
    password: String,
}

/// Forgejo's sign-in form: a redirect setting the session on the bot's
/// password, the form again on any other.
async fn sign_in(State(fake): State<Fake>, axum::Form(form): axum::Form<SignIn>) -> Response {
    if form.user_name != BOT || form.password != BOT_PASSWORD {
        return (
            StatusCode::OK,
            "<form>Username or password is incorrect.</form>",
        )
            .into_response();
    }
    let mut headers = HeaderMap::new();
    headers.insert(header::LOCATION, "/".parse().unwrap());
    // Appended: an array of pairs keeps only the last `Set-Cookie`.
    for cookie in [
        format!(
            "{}; Path=/; HttpOnly",
            session_cookie(
                fake.sessions
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1
            )
        ),
        "_csrf=; Path=/; Max-Age=0".to_string(),
    ] {
        headers.append(header::SET_COOKIE, cookie.parse().unwrap());
    }
    (StatusCode::SEE_OTHER, headers).into_response()
}

/// A web page's answer to a request without the session: the sign-in page.
fn web_session(fake: &Fake, headers: &HeaderMap) -> Option<Response> {
    let current = session_cookie(fake.sessions.load(std::sync::atomic::Ordering::SeqCst));
    let signed_in = headers
        .get(header::COOKIE)
        .and_then(|c| c.to_str().ok())
        .is_some_and(|c| c.split("; ").any(|pair| pair == current));
    (!signed_in)
        .then(|| (StatusCode::SEE_OTHER, [(header::LOCATION, "/user/login")]).into_response())
}

/// A job's page redirects to its latest attempt.
async fn job_page(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((owner, repo, run, job)): Path<(String, String, u64, u64)>,
) -> Response {
    if let Some(sign_in) = web_session(&fake, &headers) {
        return sign_in;
    }
    let to = format!("/{owner}/{repo}/actions/runs/{run}/jobs/{job}/attempt/1");
    (StatusCode::SEE_OTHER, [(header::LOCATION, to)]).into_response()
}

async fn job_log(
    State(fake): State<Fake>,
    headers: HeaderMap,
    Path((_, _, _, _, attempt)): Path<(String, String, u64, u64, u64)>,
) -> Response {
    if let Some(sign_in) = web_session(&fake, &headers) {
        return sign_in;
    }
    if attempt != 1 {
        return (StatusCode::NOT_FOUND, "job is not started").into_response();
    }
    ([(header::CONTENT_TYPE, "text/plain")], JOB_LOG).into_response()
}
