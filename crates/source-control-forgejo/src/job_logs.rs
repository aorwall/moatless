//! Forgejo Actions job logs, which Forgejo serves only on a web page.
//!
//! Neither Forgejo's REST API nor a token reaches a job log: its web routes
//! accept a session cookie alone. So the instance bot signs in with its
//! password and its session reads the log, after the caller's own token has
//! shown it may read the repository's Actions.

use moatless_ports::source_control::SourceControlError;
use moatless_source_control::rest::http_client_builder;
use moatless_types::http::HttpTimeouts;
use moatless_types::source_control::SourceControlRepo;
use reqwest::{Client, StatusCode, Url, header, redirect};
use tokio::sync::Mutex;

use crate::client::{ForgejoClient, base_url, repo_api};

/// The most of a log's end kept: a failure is at the end, and the whole log of
/// a long job would flood the agent reading it.
pub const LOG_TAIL_BYTES: usize = 128 * 1024;

/// The bot's web credentials: its token names the login, its password signs in.
pub struct WebSignIn {
    pub token: String,
    pub password: String,
}

impl std::fmt::Debug for WebSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebSignIn(..)")
    }
}

/// One host's job log reader, holding the bot's web session between reads.
pub struct ForgejoJobLogs {
    api: ForgejoClient,
    /// Follows no redirect: a sign-in, an expired session and the latest
    /// attempt all answer with one this code reads.
    web: Client,
    sign_in: WebSignIn,
    /// The `Cookie` header of the current session, `None` before the first
    /// sign-in.
    session: Mutex<Option<String>>,
}

/// A job named by a check's URL: `/{owner}/{repo}/actions/runs/{run}/jobs/{job}`
/// with an optional `/attempt/{n}`.
#[derive(Debug, PartialEq, Eq)]
struct JobRef {
    run: u64,
    job: u64,
    attempt: Option<u64>,
}

impl ForgejoJobLogs {
    pub fn new(
        api: ForgejoClient,
        timeouts: HttpTimeouts,
        ca_bundle_pem: Option<&str>,
        sign_in: WebSignIn,
    ) -> Result<Self, reqwest::Error> {
        let web = http_client_builder(timeouts, moatless_core::USER_AGENT, ca_bundle_pem)?
            .redirect(redirect::Policy::none())
            .build()?;
        Ok(Self {
            api,
            web,
            sign_in,
            session: Mutex::new(None),
        })
    }

    /// The last [`LOG_TAIL_BYTES`] of the job `url` names, read as the bot once
    /// `token` has read `repo`'s Actions. Refuses a URL outside `repo`, since a
    /// commit status's target is whatever its poster wrote.
    pub async fn tail(
        &self,
        repo: &SourceControlRepo,
        url: &str,
        token: &str,
    ) -> Result<String, SourceControlError> {
        let job = job_ref(repo, url).ok_or_else(|| SourceControlError::Rejected {
            label: "Forgejo",
            message: format!("{url} is not a Forgejo Actions job of {repo}"),
        })?;
        self.api
            .rest()
            .get_json::<serde_json::Value>(
                &format!("{}/actions/tasks?limit=1", repo_api(repo)),
                "application/json",
                Some(token),
            )
            .await?
            .ok_or_else(|| SourceControlError::RepositoryForbidden {
                host: repo.host().to_string(),
                owner: repo.owner().to_string(),
                repo: repo.name().to_string(),
            })?;
        let page = format!(
            "{}/{}/{}/actions/runs/{}/jobs/{}",
            base_url(repo.host()),
            repo.owner(),
            repo.name(),
            job.run,
            job.job
        );
        match self.read(&page, job.attempt, false).await {
            Err(Read::SignedOut) => match self.read(&page, job.attempt, true).await {
                Err(Read::SignedOut) => {
                    Err(rejected("the bot's new session was signed out at once"))
                }
                other => other.map_err(Read::into_error),
            },
            other => other.map_err(Read::into_error),
        }
    }

    /// Reads one job's log with the current session, signing in first when
    /// there is none or `fresh` asks for a new one.
    async fn read(&self, page: &str, attempt: Option<u64>, fresh: bool) -> Result<String, Read> {
        let cookie = self.session(fresh).await?;
        let attempt_page = match attempt {
            Some(n) => format!("{page}/attempt/{n}"),
            None => self.latest_attempt(page, &cookie).await?,
        };
        let response = self.get(&format!("{attempt_page}/logs"), &cookie).await?;
        if !response.status().is_success() {
            return Err(Read::Failed(status(response).await));
        }
        Ok(tail_of(response).await?)
    }

    /// Where `page` redirects: its newest attempt.
    async fn latest_attempt(&self, page: &str, cookie: &str) -> Result<String, Read> {
        let response = self.get(page, cookie).await?;
        if !response.status().is_redirection() {
            return Err(Read::Failed(status(response).await));
        }
        let location =
            location(&response).ok_or_else(|| rejected("the job page redirected nowhere"))?;
        Ok(Url::parse(page)
            .and_then(|base| base.join(&location))
            .map(String::from)
            .map_err(|_| rejected("the job page redirected to an unreadable URL"))?)
    }

    /// One web GET as the session; [`Read::SignedOut`] when Forgejo sends it to
    /// its sign-in page instead.
    async fn get(&self, url: &str, cookie: &str) -> Result<reqwest::Response, Read> {
        let response = self
            .web
            .get(url)
            .header(header::COOKIE, cookie)
            .send()
            .await
            .map_err(transport)?;
        if response.status().is_redirection()
            && location(&response).is_some_and(|to| to.contains("/user/login"))
        {
            return Err(Read::SignedOut);
        }
        Ok(response)
    }

    /// The session's `Cookie` header, signing in when there is none or
    /// `fresh` asks for a new one. Holds the lock across a sign-in so
    /// concurrent reads share it.
    async fn session(&self, fresh: bool) -> Result<String, SourceControlError> {
        let mut session = self.session.lock().await;
        if let Some(cookie) = session.as_ref().filter(|_| !fresh) {
            return Ok(cookie.clone());
        }
        let cookie = self.sign_in().await?;
        *session = Some(cookie.clone());
        Ok(cookie)
    }

    /// Signs the bot in. Forgejo 15 checks a form post's origin rather than a
    /// CSRF token, and lets a request with no `Origin` through.
    async fn sign_in(&self) -> Result<String, SourceControlError> {
        let login = self
            .api
            .user(&self.sign_in.token)
            .await?
            .ok_or_else(|| rejected("the bot's token may not read its own account"))?
            .login;
        let response = self
            .web
            .post(format!("{}/user/login", base_url(self.api.host())))
            .form(&[
                ("user_name", login.as_str()),
                ("password", self.sign_in.password.as_str()),
            ])
            .send()
            .await
            .map_err(transport)?;
        let landed = location(&response).unwrap_or_default();
        if !response.status().is_redirection() || landed.contains("/user/") {
            // 200 re-renders the form on a wrong password; `/user/two_factor`
            // or `/user/settings/…` asks for a step a backend cannot take.
            return Err(rejected(&format!(
                "the bot {login} could not sign in to the web UI (answered {}{}); \
                 check its password, and that it has no two-factor authentication",
                response.status().as_u16(),
                if landed.is_empty() {
                    String::new()
                } else {
                    format!(", to {landed}")
                },
            )));
        }
        let cookie = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok()?.split(';').next())
            .filter(|pair| pair.contains('=') && !pair.ends_with('='))
            .collect::<Vec<_>>()
            .join("; ");
        if cookie.is_empty() {
            return Err(rejected("signing the bot in set no session cookie"));
        }
        Ok(cookie)
    }
}

/// Why one read failed: a signed-out session is retried once with a new one.
enum Read {
    SignedOut,
    Failed(SourceControlError),
}

impl Read {
    fn into_error(self) -> SourceControlError {
        match self {
            Self::SignedOut => rejected("the bot's session was signed out"),
            Self::Failed(e) => e,
        }
    }
}

impl From<SourceControlError> for Read {
    fn from(e: SourceControlError) -> Self {
        Self::Failed(e)
    }
}

fn job_ref(repo: &SourceControlRepo, url: &str) -> Option<JobRef> {
    let url = Url::parse(url).ok()?;
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str()?),
        None => url.host_str()?.to_string(),
    };
    if url.scheme() != "https" || !host.eq_ignore_ascii_case(repo.host()) {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let number = |s: &str| s.parse::<u64>().ok();
    match segments.as_slice() {
        [owner, name, "actions", "runs", run, "jobs", job, rest @ ..]
            if owner.eq_ignore_ascii_case(repo.owner())
                && name.eq_ignore_ascii_case(repo.name()) =>
        {
            let attempt = match rest {
                [] => None,
                ["attempt", n] | ["attempt", n, "logs"] => Some(number(n)?),
                _ => return None,
            };
            Some(JobRef {
                run: number(run)?,
                job: number(job)?,
                attempt,
            })
        }
        _ => None,
    }
}

fn location(response: &reqwest::Response) -> Option<String> {
    Some(
        response
            .headers()
            .get(header::LOCATION)?
            .to_str()
            .ok()?
            .to_string(),
    )
}

/// The body's last [`LOG_TAIL_BYTES`], read as it streams so a long log is
/// never held whole, cut forward to a line start.
async fn tail_of(mut response: reqwest::Response) -> Result<String, SourceControlError> {
    let mut kept: Vec<u8> = Vec::new();
    let mut cut = false;
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        kept.extend_from_slice(&chunk);
        if kept.len() > 2 * LOG_TAIL_BYTES {
            kept.drain(..kept.len() - LOG_TAIL_BYTES);
            cut = true;
        }
    }
    if kept.len() > LOG_TAIL_BYTES {
        kept.drain(..kept.len() - LOG_TAIL_BYTES);
        cut = true;
    }
    if cut && let Some(newline) = kept.iter().position(|b| *b == b'\n') {
        kept.drain(..=newline);
    }
    let text = String::from_utf8_lossy(&kept).into_owned();
    Ok(if cut {
        format!("[… earlier lines cut; the last {LOG_TAIL_BYTES} bytes follow]\n{text}")
    } else {
        text
    })
}

async fn status(response: reqwest::Response) -> SourceControlError {
    let code = response.status();
    let body = moatless_source_control::rest::read_body_prefix(
        response,
        moatless_source_control::rest::MAX_ERROR_BODY_BYTES,
    )
    .await;
    match code {
        StatusCode::NOT_FOUND => SourceControlError::Rejected {
            label: "Forgejo",
            message: format!(
                "Forgejo has no log for this job: {}",
                body.trim().lines().next().unwrap_or("not found")
            ),
        },
        _ => SourceControlError::Status {
            label: "Forgejo",
            status: code.as_u16(),
            body,
        },
    }
}

fn transport(e: reqwest::Error) -> SourceControlError {
    SourceControlError::Transport {
        label: "Forgejo",
        source: Box::new(e),
    }
}

fn rejected(message: &str) -> SourceControlError {
    SourceControlError::Rejected {
        label: "Forgejo",
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use moatless_types::source_control::SourceControlProviderKind;

    use super::*;

    fn repo() -> SourceControlRepo {
        SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            "git.acme.dev",
            "config-dev",
            "config-aab",
        )
    }

    #[test]
    fn a_job_url_names_its_run_job_and_attempt() {
        let base = "https://git.acme.dev/config-dev/config-aab/actions/runs/100/jobs/0";
        assert_eq!(
            job_ref(&repo(), base),
            Some(JobRef {
                run: 100,
                job: 0,
                attempt: None
            })
        );
        assert_eq!(
            job_ref(&repo(), &format!("{base}/attempt/2/logs")).map(|j| j.attempt),
            Some(Some(2))
        );
    }

    #[test]
    fn a_url_outside_the_repository_is_no_job_of_it() {
        for url in [
            "https://git.acme.dev/config-dev/other/actions/runs/1/jobs/0",
            "https://evil.example/config-dev/config-aab/actions/runs/1/jobs/0",
            "http://git.acme.dev/config-dev/config-aab/actions/runs/1/jobs/0",
            "https://git.acme.dev/config-dev/config-aab/actions/runs/1",
            "https://git.acme.dev/config-dev/config-aab/actions/runs/1/jobs/0/rerun",
            "https://git.acme.dev/config-dev/config-aab/actions/runs/x/jobs/0",
        ] {
            assert_eq!(job_ref(&repo(), url), None, "{url}");
        }
    }
}
