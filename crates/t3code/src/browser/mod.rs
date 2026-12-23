//! Watching a Task's agent browser: its tabs in the preview listing
//! ([`tabs`]) and one tab's frames on a socket ([`stream_handlers`]).
//!
//! View only, enforced here: no message a viewer sends reaches the browser.

mod frame_window;
pub(crate) mod stream_handlers;
pub(crate) mod tabs;

#[cfg(test)]
mod fake_sandbox;
