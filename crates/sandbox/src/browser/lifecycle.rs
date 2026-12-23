//! The shared browser's life: started on first use, followed while it runs,
//! stopped once nobody uses it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::cdp::{self, Cdp, CdpError};
use super::process;
use super::screencast::{Frame, Screencasts};
use super::tabs::{self, Tab};

/// How long an unused browser stays up. Longer than the CLI takes to connect
/// after it is handed the endpoint, which is the one time a browser in use
/// looks unused.
const IDLE_AFTER: Duration = Duration::from_mins(1);
const IDLE_CHECK_EVERY: Duration = Duration::from_secs(15);
const READ_TITLES_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub(crate) enum BrowserError {
    #[error("this image has no shared browser")]
    NotInstalled,
    #[error("another task in this sandbox is using the shared browser")]
    InUse,
    #[error("the shared browser did not start: {0}")]
    Start(String),
    #[error("the tab is not open")]
    TabNotFound,
    #[error(transparent)]
    Cdp(#[from] CdpError),
}

/// The open tabs and the Member they belong to.
#[derive(Clone, Default, Debug, PartialEq)]
struct OpenTabs {
    owner: String,
    tabs: Vec<Tab>,
}

/// Handle to the sandbox's shared browser, which starts on first use.
#[derive(Clone)]
pub(crate) struct SharedBrowser {
    pub(super) inner: Arc<Inner>,
}

pub(super) struct Inner {
    executable: Option<PathBuf>,
    port: u16,
    idle_after: Duration,
    pub(super) cancel: CancellationToken,
    running: Mutex<Option<Running>>,
    open_tabs: watch::Sender<OpenTabs>,
}

struct Running {
    owner: String,
    cdp: Arc<Cdp>,
    screencasts: Screencasts,
    last_request: Instant,
    /// Ends the browser when dropped.
    process: process::BrowserProcess,
}

impl SharedBrowser {
    pub(crate) fn new(executable: Option<PathBuf>, port: u16, cancel: CancellationToken) -> Self {
        Self::with_idle_after(executable, port, IDLE_AFTER, cancel)
    }

    fn with_idle_after(
        executable: Option<PathBuf>,
        port: u16,
        idle_after: Duration,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                executable,
                port,
                idle_after,
                cancel,
                running: Mutex::default(),
                open_tabs: watch::Sender::default(),
            }),
        }
    }

    /// The endpoint `task_id`'s CLI connects to, starting the browser if none
    /// runs.
    pub(crate) async fn endpoint(&self, task_id: &str) -> Result<String, BrowserError> {
        let mut running = self.inner.running.lock().await;
        if let Some(mut browser) = running.take_if(|r| r.cdp.is_closed()) {
            browser.process.stop().await;
        }
        if let Some(browser) = running.as_mut() {
            if browser.owner != task_id {
                return Err(BrowserError::InUse);
            }
            browser.last_request = Instant::now();
            return Ok(self.http_endpoint());
        }
        *running = Some(self.start(task_id).await?);
        Ok(self.http_endpoint())
    }

    fn http_endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.inner.port)
    }

    async fn start(&self, task_id: &str) -> Result<Running, BrowserError> {
        let executable = self
            .inner
            .executable
            .as_deref()
            .ok_or(BrowserError::NotInstalled)?;
        let process = process::BrowserProcess::launch(executable, self.inner.port, task_id).await?;
        let (cdp, events) = Cdp::connect(process.websocket_url()).await?;
        let cdp = Arc::new(cdp);
        let screencasts = Screencasts::new(Arc::clone(&cdp));
        tabs::close_startup_page(&cdp).await?;

        let started = OpenTabs {
            owner: task_id.to_string(),
            tabs: Vec::new(),
        };
        self.inner.open_tabs.send_replace(started);
        tokio::spawn(follow(
            Arc::downgrade(&self.inner),
            Arc::clone(&cdp),
            events,
            screencasts.clone(),
        ));
        tokio::spawn(follow_titles(Arc::downgrade(&self.inner), Arc::clone(&cdp)));
        tabs::discover(&cdp).await?;
        info!(task_id, "Shared browser started");
        Ok(Running {
            owner: task_id.to_string(),
            cdp,
            screencasts,
            last_request: Instant::now(),
            process,
        })
    }

    /// `task_id`'s open tabs now and after every change, empty while no
    /// browser of its runs.
    pub(crate) fn watch_tabs(
        &self,
        task_id: String,
    ) -> impl futures::Stream<Item = Vec<Tab>> + Send + use<> {
        let changes = self.inner.open_tabs.subscribe();
        let first = (changes, None::<Vec<Tab>>);
        futures::stream::unfold(first, move |(mut changes, last)| {
            let task_id = task_id.clone();
            async move {
                loop {
                    let tabs = {
                        let open = changes.borrow_and_update();
                        if open.owner == task_id {
                            open.tabs.clone()
                        } else {
                            Vec::new()
                        }
                    };
                    if last.as_ref() != Some(&tabs) {
                        return Some((tabs.clone(), (changes, Some(tabs))));
                    }
                    changes.changed().await.ok()?;
                }
            }
        })
    }

    /// The tab's newest frame, `None` until the first. The channel closes when
    /// the tab does, and dropping the last receiver stops the screencast.
    pub(crate) async fn watch_tab(
        &self,
        task_id: &str,
        tab_id: &str,
    ) -> Result<watch::Receiver<Option<Frame>>, BrowserError> {
        let screencasts = {
            let running = self.inner.running.lock().await;
            let browser = running
                .as_ref()
                .filter(|r| r.owner == task_id && !r.cdp.is_closed())
                .ok_or(BrowserError::TabNotFound)?;
            browser.screencasts.clone()
        };
        let is_open = {
            let open = self.inner.open_tabs.borrow();
            open.tabs.iter().any(|tab| tab.id == tab_id)
        };
        if !is_open {
            return Err(BrowserError::TabNotFound);
        }
        Ok(screencasts.watch(tab_id))
    }
}

/// Read the tabs' titles while somebody follows the tab list, because Chromium
/// sends no event when a page sets its own. A task apart from [`follow`], which
/// would hold up every frame while it waited for the answer.
async fn follow_titles(inner: std::sync::Weak<Inner>, cdp: Arc<Cdp>) {
    while !cdp.is_closed() {
        tokio::time::sleep(READ_TITLES_EVERY).await;
        let Some(inner) = inner.upgrade() else { return };
        if inner.open_tabs.receiver_count() == 0 || inner.open_tabs.borrow().tabs.is_empty() {
            continue;
        }
        let Ok(pages) = tabs::list(&cdp).await else {
            continue;
        };
        inner
            .open_tabs
            .send_if_modified(|open| tabs::apply_titles(&mut open.tabs, pages));
    }
}

/// Keep the tab list and the screencasts fed from `cdp`'s events until the
/// browser ends, stopping it once nobody uses it.
async fn follow(
    inner: std::sync::Weak<Inner>,
    cdp: Arc<Cdp>,
    mut events: tokio::sync::mpsc::Receiver<cdp::Event>,
    screencasts: Screencasts,
) {
    let Some(cancel) = inner.upgrade().map(|inner| inner.cancel.clone()) else {
        return;
    };
    let first_check = Instant::now() + IDLE_CHECK_EVERY;
    let mut idle_check = tokio::time::interval_at(first_check, IDLE_CHECK_EVERY);
    loop {
        tokio::select! {
            event = events.recv() => {
                let (Some(event), Some(inner)) = (event, inner.upgrade()) else { break };
                if let Some(event) = screencasts.route(event) {
                    inner.open_tabs.send_if_modified(|open| tabs::apply(&mut open.tabs, &event));
                }
            }
            _ = idle_check.tick() => {
                let Some(inner) = inner.upgrade() else { break };
                if stop_if_idle(&inner, &cdp).await { break }
            }
            () = cancel.cancelled() => break,
        }
    }
    cdp.close();
    screencasts.end_all();
    let Some(inner) = inner.upgrade() else { return };
    let mut running = inner.running.lock().await;
    // A replacement may already be up: `endpoint` drops a closed browser itself.
    if running.as_ref().is_some_and(|r| Arc::ptr_eq(&r.cdp, &cdp)) {
        if let Some(mut browser) = running.take() {
            browser.process.stop().await;
        }
        inner.open_tabs.send_replace(OpenTabs::default());
        info!("Shared browser stopped");
    }
}

/// Whether the browser had no session and no tab for `idle_after`, in which
/// case it is stopped before the lock that would hand it out is released.
async fn stop_if_idle(inner: &Inner, cdp: &Arc<Cdp>) -> bool {
    let Ok(mut running) = inner.running.try_lock() else {
        return false;
    };
    let Some(browser) = running.as_ref().filter(|r| Arc::ptr_eq(&r.cdp, cdp)) else {
        return false;
    };
    if browser.last_request.elapsed() < inner.idle_after
        || !inner.open_tabs.borrow().tabs.is_empty()
    {
        return false;
    }
    match tabs::session_count(cdp).await {
        Ok(0) => {}
        Ok(_) => return false,
        Err(error) => {
            warn!(%error, "Could not ask the shared browser for its sessions");
            return false;
        }
    }
    if let Some(mut browser) = running.take() {
        browser.process.stop().await;
    }
    inner.open_tabs.send_replace(OpenTabs::default());
    info!("Shared browser stopped after no use");
    true
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
