//! Path memory & drift detection.
//!
//! Every finished trace is recorded per-target under the user data dir. On
//! the next trace to the same target, the fresh path is compared against a
//! **pinned baseline** (`--pin`) or, absent one, the previous run — and a
//! single banner appears *only when something meaningful changed*:
//!
//!   * route divergence — a hop's responder changed, or the path length
//!     changed between two traces that both reached the destination;
//!   * end-to-end latency regression ≥ 15 ms *and* ≥ 25 %.
//!
//! Silent otherwise (zero-noise), automatic always (zero-friction). Messages
//! use each hop's best-known name, so with NetBox active a drift reads
//! "was dc1-spine-02, now dc1-spine-03" rather than two bare IPs.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cache::unix_now;
use crate::state::TraceState;

const MAX_HISTORY: usize = 20;
const LAT_ABS_MS: f64 = 15.0;
const LAT_REL: f64 = 0.25;
const HOP_DELTA_MS: f64 = 10.0;

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HopRecord {
    pub ttl: u8,
    pub ip: Option<String>,
    pub name: Option<String>,
    pub avg_ms: Option<f64>,
    pub loss: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathRecord {
    pub at: u64,
    pub target_ip: String,
    pub reached: bool,
    pub e2e_ms: Option<f64>,
    pub hops: Vec<HopRecord>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TargetFile {
    baseline: Option<PathRecord>,
    #[serde(default)]
    history: Vec<PathRecord>,
}

// ---------------------------------------------------------------------------
// Drift report
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DriftReport {
    /// "baseline" or "previous trace".
    pub vs: &'static str,
    pub ago_secs: u64,
    pub route_changed: bool,
    /// First divergence: (ttl, was, now).
    pub diverge: Option<(u8, String, String)>,
    /// (previous e2e ms, current e2e ms) when the regression threshold hit.
    pub e2e: Option<(f64, f64)>,
    /// Per-hop latency deltas ≥ 10 ms on same-responder hops (for the drawer).
    pub hop_deltas: Vec<(u8, f64)>,
}

impl DriftReport {
    pub fn banner(&self) -> String {
        let when = format!("{} ({})", self.vs, ago(self.ago_secs));
        let mut parts = Vec::new();
        if let Some((ttl, was, now)) = &self.diverge {
            parts.push(format!("path changed vs {when}: hop {ttl} was {was}, now {now}"));
        } else if self.route_changed {
            parts.push(format!("path length changed vs {when}"));
        }
        if let Some((a, b)) = self.e2e {
            let head = if parts.is_empty() {
                format!("latency drift vs {when}: ")
            } else {
                "; ".to_string()
            };
            parts.push(format!("{head}end-to-end {a:.0}ms → {b:.0}ms (+{:.0}ms)", b - a));
        }
        format!("⚠ {}", parts.join(""))
    }
}

fn ago(secs: u64) -> String {
    match secs {
        0..=89 => "just now".into(),
        90..=5399 => format!("{}m ago", secs / 60),
        5400..=129_599 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

// ---------------------------------------------------------------------------
// Diff engine (pure — unit-tested)
// ---------------------------------------------------------------------------

pub fn diff(prev: &PathRecord, cur: &PathRecord, vs: &'static str) -> Option<DriftReport> {
    let mut route_changed = false;
    let mut diverge = None;

    for i in 0..prev.hops.len().max(cur.hops.len()) {
        if let (Some(p), Some(c)) = (prev.hops.get(i), cur.hops.get(i)) {
            // Only a responder-vs-responder mismatch counts; a hop going
            // silent (None) is flake, not drift.
            if let (Some(pi), Some(ci)) = (&p.ip, &c.ip) {
                if pi != ci {
                    route_changed = true;
                    diverge.get_or_insert((c.ttl, label(p), label(c)));
                }
            }
        }
    }
    if prev.reached && cur.reached && prev.hops.len() != cur.hops.len() {
        route_changed = true;
    }

    let e2e = match (prev.e2e_ms, cur.e2e_ms) {
        (Some(a), Some(b)) if b - a >= LAT_ABS_MS && b - a >= LAT_REL * a => Some((a, b)),
        _ => None,
    };

    if !route_changed && e2e.is_none() {
        return None;
    }

    let hop_deltas = prev
        .hops
        .iter()
        .zip(cur.hops.iter())
        .filter(|(p, c)| p.ip.is_some() && p.ip == c.ip)
        .filter_map(|(p, c)| match (p.avg_ms, c.avg_ms) {
            (Some(a), Some(b)) if (b - a).abs() >= HOP_DELTA_MS => Some((c.ttl, b - a)),
            _ => None,
        })
        .collect();

    Some(DriftReport {
        vs,
        ago_secs: unix_now().saturating_sub(prev.at),
        route_changed,
        diverge,
        e2e,
        hop_deltas,
    })
}

fn label(h: &HopRecord) -> String {
    h.name.clone().or_else(|| h.ip.clone()).unwrap_or_else(|| "*".into())
}

// ---------------------------------------------------------------------------
// Persistence & the finish hook
// ---------------------------------------------------------------------------

fn record_from(state: &TraceState) -> PathRecord {
    let e2e_ms = state
        .hops
        .iter()
        .find(|h| h.addr == Some(state.target_ip))
        .and_then(|h| h.avg())
        .map(|d| d.as_secs_f64() * 1000.0);
    PathRecord {
        at: unix_now(),
        target_ip: state.target_ip.to_string(),
        reached: state.reached,
        e2e_ms,
        hops: state
            .hops
            .iter()
            .map(|h| HopRecord {
                ttl: h.ttl,
                ip: h.addr.map(|a| a.to_string()),
                name: h.addr.is_some().then(|| h.primary_name()),
                avg_ms: h.avg().map(|d| d.as_secs_f64() * 1000.0),
                loss: h.loss_pct(),
            })
            .collect(),
    }
}

fn file_for(target: &str) -> Option<PathBuf> {
    let name: String = target
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect();
    dirs::data_local_dir().map(|d| d.join("pathview").join("paths").join(format!("{name}.json")))
}

/// Called exactly once, when the engine reports `Finished`. Computes drift
/// into `state.drift`, appends this trace to history, and honors `--pin`.
/// Every failure path is silent — drift is a bonus, never a blocker.
pub fn on_finished(state: &mut TraceState) {
    if !state.hops.iter().any(|h| h.addr.is_some()) {
        return; // nothing but stars — not worth recording or comparing
    }
    let Some(path) = file_for(&state.target) else { return };
    let mut tf: TargetFile = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();

    let cur = record_from(state);

    state.drift = match (&tf.baseline, tf.history.last()) {
        (Some(base), _) => diff(base, &cur, "baseline"),
        (None, Some(prev)) => diff(prev, &cur, "previous trace"),
        _ => None,
    };

    tf.history.push(cur.clone());
    if tf.history.len() > MAX_HISTORY {
        let drop = tf.history.len() - MAX_HISTORY;
        tf.history.drain(..drop);
    }
    if state.pin {
        tf.baseline = Some(cur);
        state.pinned = true;
    }

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(b) = serde_json::to_vec(&tf) {
        let _ = std::fs::write(&path, b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hop(ttl: u8, ip: &str, name: Option<&str>, avg: f64) -> HopRecord {
        HopRecord {
            ttl,
            ip: Some(ip.into()),
            name: name.map(Into::into),
            avg_ms: Some(avg),
            loss: 0.0,
        }
    }

    fn rec(hops: Vec<HopRecord>, e2e: Option<f64>) -> PathRecord {
        PathRecord { at: unix_now() - 3600, target_ip: "1.1.1.1".into(), reached: true, e2e_ms: e2e, hops }
    }

    #[test]
    fn identical_paths_are_silent() {
        let a = rec(vec![hop(1, "10.0.0.1", None, 5.0), hop(2, "1.1.1.1", None, 40.0)], Some(40.0));
        assert!(diff(&a, &a.clone(), "baseline").is_none());
    }

    #[test]
    fn responder_change_reports_divergence_with_names() {
        let a = rec(vec![hop(1, "10.0.0.1", None, 5.0), hop(2, "10.9.0.1", Some("dc1-spine-02"), 8.0)], Some(40.0));
        let b = rec(vec![hop(1, "10.0.0.1", None, 5.0), hop(2, "10.9.0.5", Some("dc1-spine-03"), 8.0)], Some(41.0));
        let d = diff(&a, &b, "baseline").expect("drift");
        assert!(d.route_changed);
        let (ttl, was, now) = d.diverge.as_ref().expect("divergence");
        assert_eq!(*ttl, 2);
        assert_eq!(was, "dc1-spine-02");
        assert_eq!(now, "dc1-spine-03");
        assert!(d.banner().contains("dc1-spine-03"));
    }

    #[test]
    fn silent_hop_is_flake_not_drift() {
        let a = rec(vec![hop(1, "10.0.0.1", None, 5.0), hop(2, "9.9.9.9", None, 8.0)], Some(40.0));
        let mut b = a.clone();
        b.hops[1].ip = None; // went silent this run
        b.hops.push(hop(3, "1.1.1.1", None, 40.0)); // and length varies…
        b.reached = true;
        // …but length change *does* count when both traces reached.
        assert!(diff(&a, &b, "baseline").is_some());

        let mut c = a.clone();
        c.hops[1].ip = None;
        c.reached = false; // incomplete trace → length not comparable
        c.e2e_ms = None;
        assert!(diff(&a, &c, "baseline").is_none());
    }

    #[test]
    fn latency_regression_needs_both_thresholds() {
        let base = rec(vec![hop(1, "1.1.1.1", None, 40.0)], Some(40.0));
        // +12ms is ≥25% but under 15ms absolute → silent.
        let small = rec(vec![hop(1, "1.1.1.1", None, 52.0)], Some(52.0));
        assert!(diff(&base, &small, "baseline").is_none());
        // +45ms trips both → flagged, with hop deltas.
        let big = rec(vec![hop(1, "1.1.1.1", None, 85.0)], Some(85.0));
        let d = diff(&base, &big, "baseline").expect("drift");
        assert_eq!(d.e2e, Some((40.0, 85.0)));
        assert_eq!(d.hop_deltas, vec![(1, 45.0)]);
        assert!(d.banner().contains("+45ms"));
    }

    #[test]
    fn improvement_is_silent() {
        let base = rec(vec![hop(1, "1.1.1.1", None, 90.0)], Some(90.0));
        let faster = rec(vec![hop(1, "1.1.1.1", None, 30.0)], Some(30.0));
        assert!(diff(&base, &faster, "baseline").is_none());
    }
}
