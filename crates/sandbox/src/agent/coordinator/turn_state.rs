//! What a [`super::CoordinatorService`] owes the current turn.
//!
//! Whether a turn is opening or running is not here: [`super::Coordinator`]
//! derives it from the signals it handles, and a copy would drift from it.

use std::collections::VecDeque;

use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::agent::handle::{RunAck, StopOutcome};
use crate::agent::types::{StopSource, TurnRequest};

/// Exactly one of these holds at a time.
pub(super) enum TurnState {
    /// Nothing is owed.
    Clear,
    /// A failed turn waits for its retry.
    Backoff(Backoff),
    /// A Stop waits for the harness to end what it is running.
    Stopping(Stopping),
}

/// A turn that failed transiently and re-drives under its own Run.
pub(super) struct Backoff {
    pub(super) at: Instant,
    pub(super) run_id: String,
    pub(super) request: TurnRequest,
    /// Sends that arrived meanwhile, submitted right after the retry so they
    /// join its turn: one that ran first would take its place. Dropping one
    /// drops its ack, which leaves the row pending for the next send.
    pub(super) held: VecDeque<HeldSend>,
}

/// A Send waiting for the retry ahead of it.
pub(super) struct HeldSend {
    pub(super) request: TurnRequest,
    pub(super) ack: oneshot::Sender<RunAck>,
}

/// A Stop whose single `stopped` event is still to be published.
pub(super) struct Stopping {
    /// Echoed on the `stopped` event.
    pub(super) source: StopSource,
    /// Resolved once that event is enqueued; `None` when nobody waits for it.
    pub(super) ack: Option<oneshot::Sender<StopOutcome>>,
    /// The backoff the Stop arrived in, dropped when the Stop settles. A turn
    /// that beats [`StopSource::TimeLimit`] gets it back.
    pub(super) backoff: Option<Backoff>,
}

impl TurnState {
    pub(super) fn is_stopping(&self) -> bool {
        matches!(self, Self::Stopping(_))
    }

    /// The failed turn waiting for its retry, a Stop on top of it or not.
    pub(super) fn backoff(&self) -> Option<&Backoff> {
        match self {
            Self::Clear => None,
            Self::Backoff(backoff) => Some(backoff),
            Self::Stopping(stopping) => stopping.backoff.as_ref(),
        }
    }

    pub(super) fn backoff_mut(&mut self) -> Option<&mut Backoff> {
        match self {
            Self::Clear => None,
            Self::Backoff(backoff) => Some(backoff),
            Self::Stopping(stopping) => stopping.backoff.as_mut(),
        }
    }

    /// Take the waiting turn out, leaving a Stop on top of it in place.
    pub(super) fn take_backoff(&mut self) -> Option<Backoff> {
        match std::mem::replace(self, Self::Clear) {
            Self::Clear => None,
            Self::Backoff(backoff) => Some(backoff),
            Self::Stopping(mut stopping) => {
                let backoff = stopping.backoff.take();
                *self = Self::Stopping(stopping);
                backoff
            }
        }
    }

    /// Begin a Stop on top of whatever is owed.
    pub(super) fn stop(&mut self, source: StopSource, ack: Option<oneshot::Sender<StopOutcome>>) {
        let backoff = self.take_backoff();
        *self = Self::Stopping(Stopping {
            source,
            ack,
            backoff,
        });
    }

    /// End the Stop in progress, dropping the turn that was waiting behind it.
    pub(super) fn take_stop(&mut self) -> Option<Stopping> {
        match std::mem::replace(self, Self::Clear) {
            Self::Stopping(stopping) => Some(stopping),
            other => {
                *self = other;
                None
            }
        }
    }
}
