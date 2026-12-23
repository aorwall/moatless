//! The one Chromium a sandbox shares: the agent's `playwright-cli` drives it
//! and people watch it through the gRPC streams.
//!
//! Each CLI session gets a browser context of its own, so sessions share the
//! process and neither cookies nor tabs. A shared pod has one browser, owned
//! by the Member that started it; every other Member's CLI launches its own.

mod agent_socket;
mod cdp;
mod grpc;
mod lifecycle;
mod process;
mod screencast;
mod tabs;

pub(crate) use agent_socket::spawn as spawn_agent_socket;
pub(crate) use grpc::{FrameStream, TabListStream};
pub(crate) use lifecycle::SharedBrowser;
