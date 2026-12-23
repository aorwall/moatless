//! How many frames one viewer may have unacknowledged: T3 Code's
//! `apps/server/src/preview/PreviewFrameWindow.ts`, constants included.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_FRAMES_IN_FLIGHT: usize = 6;
const STALE_AFTER: Duration = Duration::from_secs(2);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const FRAMES_TO_SWITCH: u8 = 2;

/// One viewer's link. It is fast when it carries a frame in less time than
/// frames arrive, so several can be unacknowledged without one waiting behind
/// another; any other link gets one at a time.
///
/// A probe, an empty message sent ahead of a frame on an idle link, returns in
/// the link's latency; what the frame takes beyond that is its transfer time.
#[derive(Debug, Default)]
pub(super) struct FrameWindow {
    in_flight: VecDeque<Sent>,
    last_ack: Option<Instant>,
    latency: Option<Duration>,
    fast: bool,
    contrary: u8,
}

#[derive(Debug)]
struct Sent {
    at: Instant,
    probe: bool,
}

impl FrameWindow {
    pub(super) fn idle(&self) -> bool {
        self.in_flight.is_empty()
    }

    pub(super) fn can_send(&mut self, now: Instant) -> bool {
        self.forget_stale(now);
        let frames = self.in_flight.iter().filter(|sent| !sent.probe).count();
        self.idle() || (self.fast && frames < MAX_FRAMES_IN_FLIGHT)
    }

    pub(super) fn probed(&mut self, now: Instant) {
        self.in_flight.push_back(Sent {
            at: now,
            probe: true,
        });
    }

    pub(super) fn sent(&mut self, now: Instant) {
        self.in_flight.push_back(Sent {
            at: now,
            probe: false,
        });
    }

    /// The viewer acknowledged its oldest message; an ack nothing was sent for
    /// is ignored.
    pub(super) fn acked(&mut self, now: Instant) {
        let Some(sent) = self.in_flight.pop_front() else {
            return;
        };
        self.forget_stale(now);
        self.last_ack = Some(now);
        let round_trip = now.duration_since(sent.at);
        if sent.probe {
            self.latency = Some(round_trip);
            return;
        }
        let Some(latency) = self.latency else {
            return;
        };
        // One frame does not decide: a late ack is not a slow link, and a probe
        // whose ack was held up until its image arrived makes a slow one look
        // fast.
        if (round_trip.saturating_sub(latency) <= FRAME_INTERVAL) == self.fast {
            self.contrary = 0;
            return;
        }
        self.contrary += 1;
        if self.contrary >= FRAMES_TO_SWITCH {
            self.fast = !self.fast;
            self.contrary = 0;
        }
    }

    fn forget_stale(&mut self, now: Instant) {
        if self
            .last_ack
            .is_some_and(|at| now.duration_since(at) <= STALE_AFTER)
        {
            return;
        }
        self.latency = None;
        self.fast = false;
        self.contrary = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Link {
        window: FrameWindow,
        now: Instant,
    }

    impl Link {
        fn new() -> Self {
            Self {
                window: FrameWindow::default(),
                now: Instant::now(),
            }
        }

        /// Probe and frame on an idle link, acknowledged after `latency` and
        /// `transfer` more.
        fn round(&mut self, latency: u64, transfer: u64) {
            assert!(self.window.idle());
            assert!(self.window.can_send(self.now));
            self.window.probed(self.now);
            self.window.sent(self.now);
            self.now += Duration::from_millis(latency);
            self.window.acked(self.now);
            self.now += Duration::from_millis(transfer);
            self.window.acked(self.now);
        }

        /// The frames it takes before the window closes.
        fn room(&mut self) -> usize {
            let mut sent = 0;
            while self.window.can_send(self.now) {
                self.window.sent(self.now);
                sent += 1;
            }
            sent
        }
    }

    #[test]
    fn a_new_viewer_gets_one_frame_at_a_time() {
        assert_eq!(Link::new().room(), 1);
    }

    #[test]
    fn two_quick_transfers_open_the_window_whatever_the_latency() {
        let mut link = Link::new();
        link.round(200, 5);
        link.round(200, 5);
        assert_eq!(link.room(), MAX_FRAMES_IN_FLIGHT);
    }

    #[test]
    fn a_link_slower_than_the_frames_keeps_one_waiting() {
        let mut link = Link::new();
        for _ in 0..5 {
            link.round(20, 120);
        }
        assert_eq!(link.room(), 1);
    }

    #[test]
    fn two_slow_transfers_close_an_open_window() {
        let mut link = Link::new();
        link.round(20, 5);
        link.round(20, 5);
        link.round(20, 120);
        link.round(20, 120);
        assert_eq!(link.room(), 1);
    }

    #[test]
    fn a_quiet_link_is_measured_again() {
        let mut link = Link::new();
        link.round(20, 5);
        link.round(20, 5);
        link.now += STALE_AFTER + Duration::from_millis(1);
        assert_eq!(link.room(), 1);
    }

    #[test]
    fn acks_nothing_was_sent_for_open_nothing() {
        let mut link = Link::new();
        for _ in 0..20 {
            link.window.acked(link.now);
        }
        assert_eq!(link.room(), 1);
    }
}
