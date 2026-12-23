//! The browser's gRPC streams, one per viewer.

use std::pin::Pin;

use futures::{Stream, StreamExt};
use sandbox_proto::{BrowserFrame, BrowserTab, BrowserTabList};
use tonic::Status;

use super::lifecycle::{BrowserError, SharedBrowser};

pub(crate) type TabListStream =
    Pin<Box<dyn Stream<Item = Result<BrowserTabList, Status>> + Send + 'static>>;
pub(crate) type FrameStream =
    Pin<Box<dyn Stream<Item = Result<BrowserFrame, Status>> + Send + 'static>>;

impl SharedBrowser {
    pub(crate) fn tab_list_stream(&self, task_id: String) -> TabListStream {
        let lists = self.watch_tabs(task_id).map(|tabs| {
            let tabs = tabs
                .into_iter()
                .map(|tab| BrowserTab {
                    tab_id: tab.id,
                    url: tab.url,
                    title: tab.title,
                })
                .collect();
            Ok(BrowserTabList { tabs })
        });
        Box::pin(lists.take_until(self.inner.cancel.clone().cancelled_owned()))
    }

    /// The tab's frames, each read only once the transport has room for it, so
    /// a slow viewer skips frames and holds up nobody else.
    pub(crate) async fn frame_stream(
        &self,
        task_id: &str,
        tab_id: &str,
    ) -> Result<FrameStream, Status> {
        let frames = self.watch_tab(task_id, tab_id).await?;
        Ok(Box::pin(futures::stream::unfold(
            frames,
            |mut frames| async move {
                loop {
                    frames.changed().await.ok()?;
                    let frame = frames.borrow_and_update().clone();
                    if let Some(frame) = frame {
                        let message = BrowserFrame {
                            jpeg: frame.jpeg,
                            viewport_width: frame.viewport.0,
                            viewport_height: frame.viewport.1,
                        };
                        return Some((Ok(message), frames));
                    }
                }
            },
        )))
    }
}

impl From<BrowserError> for Status {
    fn from(error: BrowserError) -> Self {
        match error {
            BrowserError::TabNotFound => Status::not_found(error.to_string()),
            BrowserError::NotInstalled | BrowserError::InUse => {
                Status::failed_precondition(error.to_string())
            }
            BrowserError::Start(_) | BrowserError::Cdp(_) => Status::unavailable(error.to_string()),
        }
    }
}
