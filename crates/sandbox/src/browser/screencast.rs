//! One screencast per watched tab, shared by everyone watching it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::debug;

use super::cdp::{Cdp, CdpError, Event};

const JPEG_QUALITY: u32 = 70;
/// The longest side sent, for a page the agent sized past any viewer's screen.
const MAX_SIDE: u32 = 1920;

/// How long a frame's acknowledgement is held. Chromium keeps two frames in
/// flight, so this caps a moving page at about 30 a second.
const ACK_AFTER: Duration = Duration::from_millis(66);

/// Never fills: no domain is enabled, so a session's events are its frames, and
/// Chromium has two in flight at most.
const EVENT_BUFFER: usize = 16;

/// How long a page is still before its picture is taken once more.
///
/// Chromium drops a frame drawn while two are unacknowledged and never sends
/// it again, so without this a page that moves and stops can leave viewers on
/// a picture from before it stopped.
const SETTLE_AFTER: Duration = Duration::from_millis(200);

/// How far behind the newest frame one counts as late. Further than that, the
/// clock was set back.
const LATE_WITHIN: f64 = 5.0;

/// A picture of a tab.
#[derive(Clone, Debug)]
pub(crate) struct Frame {
    pub(crate) jpeg: Bytes,
    /// The page's viewport in CSS pixels.
    pub(crate) viewport: (u32, u32),
}

/// The screencasts that run, by tab.
#[derive(Clone)]
pub(super) struct Screencasts {
    cdp: Arc<Cdp>,
    routes: Arc<Mutex<Routes>>,
}

#[derive(Default)]
struct Routes {
    frames: HashMap<String, watch::Sender<Option<Frame>>>,
    /// Where each target session's events go.
    sessions: HashMap<String, mpsc::Sender<Event>>,
}

impl Screencasts {
    pub(super) fn new(cdp: Arc<Cdp>) -> Self {
        Self {
            cdp,
            routes: Arc::default(),
        }
    }

    fn routes(&self) -> MutexGuard<'_, Routes> {
        self.routes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Join the tab's screencast, starting it for its first viewer.
    pub(super) fn watch(&self, tab_id: &str) -> watch::Receiver<Option<Frame>> {
        let mut routes = self.routes();
        if let Some(frames) = routes.frames.get(tab_id) {
            let mut receiver = frames.subscribe();
            // A still page sends nothing more, so the newest frame has to count
            // as new to someone who just joined.
            receiver.mark_changed();
            return receiver;
        }
        let (frames, receiver) = watch::channel(None);
        routes.frames.insert(tab_id.to_string(), frames.clone());
        tokio::spawn(self.clone().run(tab_id.to_string(), frames));
        receiver
    }

    /// Hand `event` to the screencast it is for, or back when it is for none.
    pub(super) fn route(&self, event: Event) -> Option<Event> {
        let mut routes = self.routes();
        if event.method == "Target.detachedFromTarget" {
            // Dropping the sender is what ends the screencast.
            if let Some(session) = event.params["sessionId"].as_str() {
                routes.sessions.remove(session);
            }
            return None;
        }
        let Some(session) = &event.session else {
            return Some(event);
        };
        if let Some(screencast) = routes.sessions.get(session) {
            let _ = screencast.try_send(event);
        }
        None
    }

    /// End every screencast, once the browser no longer sends their events.
    pub(super) fn end_all(&self) {
        self.routes().sessions.clear();
    }

    async fn run(self, tab_id: String, frames: watch::Sender<Option<Frame>>) {
        let attached = self
            .cdp
            .request(
                None,
                "Target.attachToTarget",
                json!({ "targetId": tab_id, "flatten": true }),
            )
            .await;
        let session = attached
            .ok()
            .and_then(|result| result["sessionId"].as_str().map(str::to_string));
        if let Some(session) = &session {
            let (sender, events) = mpsc::channel(EVENT_BUFFER);
            self.routes().sessions.insert(session.clone(), sender);
            if let Err(error) = self.stream(&tab_id, session, events, &frames).await {
                debug!(%error, tab_id, "Screencast ended");
            }
            self.routes().sessions.remove(session);
            let params = json!({ "sessionId": session });
            let _ = self
                .cdp
                .request(None, "Target.detachFromTarget", params)
                .await;
        }
        // Ended by the browser, not by the last viewer: free the tab's place,
        // and let `frames` drop, which is how its viewers learn.
        let mut routes = self.routes();
        if routes
            .frames
            .get(&tab_id)
            .is_some_and(|current| current.same_channel(&frames))
        {
            routes.frames.remove(&tab_id);
        }
    }

    /// Send the tab's frames until it closes or nobody watches.
    async fn stream(
        &self,
        tab_id: &str,
        session: &str,
        mut events: mpsc::Receiver<Event>,
        frames: &watch::Sender<Option<Frame>>,
    ) -> Result<(), CdpError> {
        let mut unacknowledged = VecDeque::<(Instant, u64)>::new();
        let mut settles_at = None::<Instant>;
        let mut last_frame = None::<Instant>;
        let mut newest = f64::MIN;
        self.start(session).await?;
        loop {
            let ack_at = unacknowledged.front().map(|(at, _)| *at);
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else { return Ok(()) };
                    let Some((id, taken_at, frame)) = read_frame(&event) else { continue };
                    let now = Instant::now();
                    unacknowledged.push_back((now + ACK_AFTER, id));
                    // Only frames this close together can have lost one between
                    // them. The settling frame itself arrives alone, so it does
                    // not start another round.
                    settles_at = last_frame
                        .is_some_and(|last| now - last < ACK_AFTER * 2)
                        .then(|| now + SETTLE_AFTER);
                    last_frame = Some(now);
                    // Chromium encodes frames in parallel, so one can arrive
                    // after a newer one and would turn the page back.
                    if !(taken_at < newest && newest - taken_at < LATE_WITHIN) {
                        newest = taken_at;
                        frames.send_replace(Some(frame));
                    }
                }
                () = sleep_until(ack_at) => {
                    if let Some((_, id)) = unacknowledged.pop_front() {
                        self.cdp.notify(session, "Page.screencastFrameAck", &json!({ "sessionId": id })).await;
                    }
                }
                () = sleep_until(settles_at) => {
                    settles_at = None;
                    unacknowledged.clear();
                    self.cdp.request(Some(session), "Page.stopScreencast", json!({})).await?;
                    self.start(session).await?;
                }
                () = frames.closed() => {
                    // Under the lock `watch` joins with, so no viewer can join
                    // between the check and the removal.
                    let mut routes = self.routes();
                    if frames.receiver_count() == 0 {
                        routes.frames.remove(tab_id);
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Start the screencast, which sends one frame at once.
    async fn start(&self, session: &str) -> Result<(), CdpError> {
        let params = json!({
            "format": "jpeg",
            "quality": JPEG_QUALITY,
            "maxWidth": MAX_SIDE,
            "maxHeight": MAX_SIDE,
        });
        self.cdp
            .request(Some(session), "Page.startScreencast", params)
            .await
            .map(drop)
    }
}

/// Wait until `at`, or forever when there is nothing to wait for.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The frame in `event`, with the number that acknowledges it and when it was
/// taken, in seconds.
fn read_frame(event: &Event) -> Option<(u64, f64, Frame)> {
    if event.method != "Page.screencastFrame" {
        return None;
    }
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(event.params["data"].as_str()?)
        .ok()?;
    let side = |name: &str| {
        let pixels = event.params["metadata"][name].as_f64().unwrap_or_default();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a page's side in pixels; the cast saturates"
        )]
        let pixels = pixels.round() as u32;
        pixels
    };
    let frame = Frame {
        jpeg: jpeg.into(),
        viewport: (side("deviceWidth"), side("deviceHeight")),
    };
    // Optional in the protocol; a frame without one is never late.
    let taken_at = event.params["metadata"]["timestamp"]
        .as_f64()
        .unwrap_or(f64::MAX);
    Some((event.params["sessionId"].as_u64()?, taken_at, frame))
}
