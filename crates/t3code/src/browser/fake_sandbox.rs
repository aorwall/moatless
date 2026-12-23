//! A Sandbox that serves only the two browser streams, for the tests here.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::Request;
use futures::{Stream, StreamExt};
use moatless_ports::sandbox::SandboxError;
use sandbox_proto::client::{SandboxClient, SandboxConnector};
use sandbox_proto::{
    AttachBrowserTabRequest, BrowserFrame, BrowserTab, BrowserTabList, WatchBrowserTabsRequest,
};
use tokio::sync::watch;
use tonic::Status;
use tonic::body::Body;
use tower::service_fn;

type Answer<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// The browser of the Task it is asked about, as a test sets it.
pub(crate) struct FakeSandbox {
    pub(crate) tabs: watch::Sender<Vec<BrowserTab>>,
    /// The frames of tab `"tab"`; one attached stream reads the newest.
    pub(crate) frames: watch::Sender<Option<BrowserFrame>>,
    /// Every gRPC method called, in order.
    pub(crate) calls: Mutex<Vec<String>>,
    url: String,
}

pub(crate) fn tab(tab_id: &str, url: &str, title: &str) -> BrowserTab {
    BrowserTab {
        tab_id: tab_id.to_string(),
        url: url.to_string(),
        title: title.to_string(),
    }
}

pub(crate) fn frame(jpeg: impl Into<String>) -> BrowserFrame {
    BrowserFrame {
        jpeg: jpeg.into().into_bytes().into(),
        viewport_width: 1280,
        viewport_height: 720,
    }
}

/// What `receiver` holds now, then each newer value.
fn values<T: Clone + Send + Sync + 'static>(
    mut receiver: watch::Receiver<T>,
) -> impl Stream<Item = T> + Send {
    receiver.mark_changed();
    futures::stream::unfold(receiver, |mut receiver| async move {
        receiver.changed().await.ok()?;
        let value = receiver.borrow_and_update().clone();
        Some((value, receiver))
    })
}

impl FakeSandbox {
    pub(crate) async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sandbox = Arc::new(Self {
            tabs: watch::Sender::new(Vec::new()),
            frames: watch::Sender::new(None),
            calls: Mutex::default(),
            url: format!("http://{}", listener.local_addr().unwrap()),
        });
        let served = sandbox.clone();
        let router = Router::new().fallback(move |request: Request| served.clone().answer(request));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        sandbox
    }

    pub(crate) fn attaches(&self) -> usize {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|call| *call == "AttachBrowserTab")
            .count()
    }

    async fn answer(
        self: Arc<Self>,
        request: Request,
    ) -> Result<axum::http::Response<Body>, Infallible> {
        let method = request.uri().path().rsplit('/').next().unwrap().to_string();
        self.calls.lock().unwrap().push(method.clone());
        Ok(match method.as_str() {
            "WatchBrowserTabs" => {
                let tabs = self.tabs.subscribe();
                let lists = service_fn(move |_: tonic::Request<WatchBrowserTabsRequest>| {
                    let lists = values(tabs.clone()).map(|tabs| Ok(BrowserTabList { tabs }));
                    std::future::ready(Ok::<_, Status>(tonic::Response::new(
                        Box::pin(lists) as Answer<BrowserTabList>
                    )))
                });
                tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                    .server_streaming(lists, request)
                    .await
            }
            "AttachBrowserTab" => {
                let frames = self.frames.subscribe();
                let attach = service_fn(move |request: tonic::Request<AttachBrowserTabRequest>| {
                    let frames = values(frames.clone())
                        .filter_map(|frame| std::future::ready(frame.map(Ok)));
                    std::future::ready(if request.get_ref().tab_id == "tab" {
                        Ok(tonic::Response::new(
                            Box::pin(frames) as Answer<BrowserFrame>
                        ))
                    } else {
                        Err(Status::not_found("no such tab"))
                    })
                });
                tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                    .server_streaming(attach, request)
                    .await
            }
            _ => Status::unimplemented(method).into_http(),
        })
    }
}

#[async_trait]
impl SandboxConnector for FakeSandbox {
    async fn sandbox_client(&self, _task_id: &str) -> Result<SandboxClient, SandboxError> {
        SandboxClient::connect(&self.url).map_err(|e| SandboxError::GrpcClient(e.to_string()))
    }
}
