//! The single source of truth for a trace, plus the event-application logic.
//!
//! ## Concurrency model
//! Exactly **one** task owns a `TraceState` (the UI loop). The engine and the
//! enrichment tasks are pure producers — they only push [`Event`]s onto an
//! mpsc channel. The owner drains the channel and folds each event into the
//! state via [`TraceState::apply`]. No `Mutex` around the UI state, no lock
//! contention on the render path, and a trivially testable reducer.

use std::net::IpAddr;
use std::time::Instant;

use crate::classify;
use crate::model::{Event, Hop};

pub struct TraceState {
    pub target: String,
    pub target_ip: IpAddr,
    pub hops: Vec<Hop>,
    pub start: Instant,
    pub finished: bool,
    /// When probing stopped — used to freeze the elapsed clock in the UI.
    pub finished_at: Option<Instant>,
    pub notices: Vec<String>,
    /// True once we've seen a reply from the destination IP.
    pub reached: bool,
    /// Set when `--pin` was requested: this trace becomes the drift baseline.
    pub pin: bool,
    /// True once the baseline was actually saved (drives the confirmation UI).
    pub pinned: bool,
    /// Drift vs baseline/previous trace, computed once at `Finished`.
    pub drift: Option<crate::history::DriftReport>,
}

/// What changed after applying an event — lets the caller trigger side effects
/// (like kicking off enrichment) without re-scanning the whole path.
#[derive(Debug, Default)]
pub struct ApplyOutcome {
    /// A brand-new hop address we haven't enriched yet.
    pub new_ip: Option<IpAddr>,
    pub finished: bool,
}

impl TraceState {
    pub fn new(target: String, target_ip: IpAddr, max_hops: u8) -> Self {
        let hops = (1..=max_hops).map(Hop::new).collect();
        TraceState {
            target,
            target_ip,
            hops,
            start: Instant::now(),
            finished: false,
            finished_at: None,
            notices: Vec::new(),
            reached: false,
            pin: false,
            pinned: false,
            drift: None,
        }
    }

    /// Any enrichment (geo / PTR / NetBox) still in flight?
    pub fn any_pending(&self) -> bool {
        self.hops.iter().any(|h| h.pending())
    }

    /// Wall-clock duration of the trace: live-updating while running, frozen
    /// once finished.
    pub fn elapsed(&self) -> std::time::Duration {
        match self.finished_at {
            Some(end) => end.saturating_duration_since(self.start),
            None => self.start.elapsed(),
        }
    }

    fn hop_mut(&mut self, ttl: u8) -> Option<&mut Hop> {
        if ttl == 0 {
            return None;
        }
        self.hops.get_mut(ttl as usize - 1)
    }

    /// Fold one event into the state. Returns hints for the caller.
    pub fn apply(&mut self, ev: Event) -> ApplyOutcome {
        let mut outcome = ApplyOutcome::default();
        match ev {
            Event::Sent { ttl } => {
                if let Some(hop) = self.hop_mut(ttl) {
                    hop.sent += 1;
                }
            }

            Event::Reply(r) => {
                let target_ip = self.target_ip;
                if let Some(hop) = self.hop_mut(r.ttl) {
                    // First responder for this TTL claims the address. (ECMP can
                    // mean multiple; we keep the first for a stable narrative.)
                    let is_new_addr = hop.addr.is_none();
                    if is_new_addr {
                        hop.addr = Some(r.from);
                    }
                    if hop.addr == Some(r.from) {
                        hop.recv += 1;
                        hop.rtts.push(r.rtt);
                    }
                    if is_new_addr {
                        outcome.new_ip = Some(r.from);
                    }
                }
                if r.from == target_ip || r.is_dest {
                    self.reached = true;
                }
                self.reclassify();
            }

            Event::Geo { ip, geo } => {
                for hop in self.hops.iter_mut() {
                    if hop.addr == Some(ip) {
                        hop.geo = geo.clone();
                        hop.geo_pending = false;
                    }
                }
                self.reclassify();
            }

            Event::Ptr { ip, hostname } => {
                for hop in self.hops.iter_mut() {
                    if hop.addr == Some(ip) {
                        hop.ptr_pending = false;
                        if let Some(h) = &hostname {
                            hop.hostname = Some(h.clone());
                        }
                    }
                }
                // No reclassify: PTR names don't change a hop's role.
            }

            Event::Net { ip, net } => {
                for hop in self.hops.iter_mut() {
                    if hop.addr == Some(ip) {
                        hop.net_pending = false;
                        if let Some(n) = &net {
                            hop.net = Some(n.clone());
                        }
                    }
                }
                // NetBox membership *does* change classification (Managed).
                self.reclassify();
            }

            Event::Finished => {
                self.finished = true;
                self.finished_at = Some(Instant::now());
                outcome.finished = true;
                self.trim_tail();
                self.reclassify();
            }

            Event::Notice(msg) => {
                self.notices.push(msg);
            }
        }
        outcome
    }

    fn reclassify(&mut self) {
        let target_ip = self.target_ip;
        classify::classify(&mut self.hops, target_ip);
    }

    /// Tighten the display once probing ends: cut at the destination (so we
    /// don't print a wall of duplicate target rows for every TTL past it), or
    /// failing that, drop the trailing run of silent `* * *` hops.
    fn trim_tail(&mut self) {
        let target_ip = self.target_ip;
        let cut = self
            .hops
            .iter()
            .position(|h| h.addr == Some(target_ip))
            .map(|i| i + 1)
            .or_else(|| self.hops.iter().rposition(|h| h.addr.is_some()).map(|i| i + 1))
            .unwrap_or(self.hops.len());
        self.hops.truncate(cut.max(1));
    }

    /// Hops that carry usable map coordinates, in path order.
    pub fn geo_path(&self) -> Vec<&Hop> {
        self.hops.iter().filter(|h| h.geo.has_coords()).collect()
    }
}
