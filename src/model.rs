//! Core data types shared across the engine, enrichment, state, and UI layers.
//!
//! Everything here is deliberately dependency-light and `Clone`-able so it can
//! move freely across `tokio` task boundaries and be snapshotted for rendering.

use std::net::IpAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A single probe reply matched back to the TTL that produced it.
///
/// Emitted by the engine the moment an ICMP `Time Exceeded` (intermediate hop)
/// or `Echo Reply` (final destination) is parsed off the wire.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub ttl: u8,
    /// The router / host that answered.
    pub from: IpAddr,
    /// Round-trip time from send to receive.
    pub rtt: Duration,
    /// True when the answer came from the target itself (Echo Reply).
    pub is_dest: bool,
}

/// Geo / ownership enrichment for a single IP. Every field is optional because
/// APIs fail, private IPs have no geo, and we render progressively.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GeoInfo {
    pub asn: Option<String>,     // "AS15169"
    pub org: Option<String>,     // "Google LLC" (AS org / ISP)
    pub isp: Option<String>,     // carrier as reported
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>, // ISO code, e.g. "US"
    pub lat: Option<f64>,
    pub lon: Option<f64>,
}

impl GeoInfo {
    pub fn has_coords(&self) -> bool {
        self.lat.is_some() && self.lon.is_some()
    }

    /// Best human-readable owner label we can produce.
    pub fn owner_label(&self) -> Option<String> {
        self.org.clone().or_else(|| self.isp.clone())
    }

    /// "City, CC" when available.
    pub fn location_label(&self) -> Option<String> {
        match (&self.city, &self.country) {
            (Some(c), Some(cc)) => Some(format!("{c}, {cc}")),
            (Some(c), None) => Some(c.clone()),
            (None, Some(cc)) => Some(cc.clone()),
            (None, None) => None,
        }
    }
}

/// IPAM/DCIM (NetBox) enrichment for a single IP. Everything optional: this
/// fills in progressively and degrades to nothing when NetBox is absent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NetInfo {
    pub device: Option<String>,      // "dc1-spine-01"
    pub role: Option<String>,        // "Spine Switch"
    pub site: Option<String>,        // "DC1 Ashburn"
    pub rack: Option<String>,        // "R204"
    pub position: Option<u16>,       // rack unit
    pub interface: Option<String>,   // "Ethernet1/54"
    pub device_type: Option<String>, // "Juniper MX204"
    pub serial: Option<String>,
    pub status: Option<String>,      // "active", "planned", ...
    pub tenant: Option<String>,
    pub dns_name: Option<String>,    // NetBox-recorded DNS name for the IP
    pub description: Option<String>,
    pub prefix: Option<String>,      // longest containing prefix, e.g. "10.20.0.0/16"
    pub prefix_role: Option<String>, // that prefix's role, e.g. "Fabric underlay"
    pub site_lat: Option<f64>,       // site coordinates (lets private DC hops map)
    pub site_lon: Option<f64>,
    pub url: Option<String>,         // deep link into the NetBox web UI
}

impl NetInfo {
    /// "Managed" = provably yours: a documented device, or inside a
    /// documented prefix. This is the DC-vs-WAN boundary — NetBox membership
    /// itself, no extra configuration.
    pub fn is_managed(&self) -> bool {
        self.device.is_some() || self.prefix.is_some()
    }

    /// Primary-view badge: "Role · Site" with sensible fallbacks.
    pub fn role_site_label(&self) -> Option<String> {
        let role = self.role.clone().or_else(|| self.prefix_role.clone());
        let parts: Vec<String> = [role, self.site.clone()].into_iter().flatten().collect();
        if !parts.is_empty() {
            Some(parts.join(" · "))
        } else {
            self.prefix.clone()
        }
    }
}

/// Human-facing classification of a hop's role in the path. This is the
/// "for normies" translation layer — dense IPs become a story.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HopTag {
    #[default]
    Unknown,
    /// Your machine / LAN gateway (RFC1918, first hop).
    Home,
    /// Private hop that isn't the very first (double-NAT, CGNAT edge).
    Private,
    /// Documented in the org's IPAM/DCIM (NetBox) — your own infrastructure.
    Managed,
    /// First public router — your ISP's edge.
    LocalIsp,
    /// Long-haul transit between networks.
    Backbone,
    /// An internet exchange / peering fabric.
    Exchange,
    /// Inside the destination's autonomous system.
    Target,
    /// The destination host itself.
    Destination,
}

impl HopTag {
    pub fn emoji(self) -> &'static str {
        match self {
            HopTag::Unknown => "❓",
            HopTag::Home => "🏠",
            HopTag::Private => "🔒",
            HopTag::Managed => "🏭",
            HopTag::LocalIsp => "🏢",
            HopTag::Backbone => "🛰",
            HopTag::Exchange => "🌐",
            HopTag::Target => "🏢",
            HopTag::Destination => "🎯",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            HopTag::Unknown => "Unknown",
            HopTag::Home => "Home Network",
            HopTag::Private => "Private / LAN",
            HopTag::Managed => "Your Infrastructure",
            HopTag::LocalIsp => "Local ISP Edge",
            HopTag::Backbone => "Internet Backbone",
            HopTag::Exchange => "Internet Exchange",
            HopTag::Target => "Target Infrastructure",
            HopTag::Destination => "Destination",
        }
    }

    /// "🏠 Home Network"
    pub fn badge(self) -> String {
        format!("{} {}", self.emoji(), self.label())
    }

    /// Stable machine key for styling (used by the map's role → color palette).
    pub fn role_key(self) -> &'static str {
        match self {
            HopTag::Unknown => "unknown",
            HopTag::Home => "home",
            HopTag::Private => "private",
            HopTag::Managed => "managed",
            HopTag::LocalIsp => "local_isp",
            HopTag::Backbone => "backbone",
            HopTag::Exchange => "exchange",
            HopTag::Target => "target",
            HopTag::Destination => "destination",
        }
    }
}

/// Aggregated per-TTL hop: accumulates every probe reply plus enrichment.
///
/// One `Hop` per TTL. A silent hop (`* * *`) still exists with `addr == None`.
#[derive(Debug, Clone, Default)]
pub struct Hop {
    pub ttl: u8,
    pub addr: Option<IpAddr>,
    pub hostname: Option<String>,
    /// Successful RTT samples, in arrival order (jitter is order-sensitive).
    pub rtts: Vec<Duration>,
    /// Probes fired for this TTL.
    pub sent: u32,
    /// Probes answered.
    pub recv: u32,
    pub geo: GeoInfo,
    /// IPAM/DCIM enrichment (NetBox), when the org has it configured.
    pub net: Option<NetInfo>,
    /// Per-source in-flight flags: lets the UI show progress and lets plain
    /// mode know when the summary is as enriched as it's going to get.
    pub geo_pending: bool,
    pub ptr_pending: bool,
    pub net_pending: bool,
    pub tag: HopTag,
}

impl Hop {
    pub fn new(ttl: u8) -> Self {
        Hop { ttl, ..Default::default() }
    }

    pub fn loss_pct(&self) -> f64 {
        if self.sent == 0 {
            return 0.0;
        }
        let lost = self.sent.saturating_sub(self.recv);
        (lost as f64 / self.sent as f64) * 100.0
    }

    pub fn last(&self) -> Option<Duration> {
        self.rtts.last().copied()
    }

    pub fn min(&self) -> Option<Duration> {
        self.rtts.iter().min().copied()
    }

    pub fn max(&self) -> Option<Duration> {
        self.rtts.iter().max().copied()
    }

    pub fn avg(&self) -> Option<Duration> {
        if self.rtts.is_empty() {
            return None;
        }
        let sum: Duration = self.rtts.iter().sum();
        Some(sum / self.rtts.len() as u32)
    }

    /// Mean absolute difference between consecutive samples (RFC 3550 flavor).
    pub fn jitter(&self) -> Option<Duration> {
        if self.rtts.len() < 2 {
            return None;
        }
        let mut total = 0i128;
        for pair in self.rtts.windows(2) {
            let a = pair[0].as_micros() as i128;
            let b = pair[1].as_micros() as i128;
            total += (b - a).abs();
        }
        let mean = total / (self.rtts.len() as i128 - 1);
        Some(Duration::from_micros(mean as u64))
    }

    /// Display name: hostname if resolved, else IP, else the classic `* * *`.
    pub fn display_host(&self) -> String {
        if let Some(h) = &self.hostname {
            h.clone()
        } else if let Some(a) = &self.addr {
            a.to_string()
        } else {
            "* * *".to_string()
        }
    }

    /// The best human name we have, canonical-first: NetBox device name
    /// (the org's source of truth) → PTR hostname → IP → `* * *`.
    pub fn primary_name(&self) -> String {
        if let Some(d) = self.net.as_ref().and_then(|n| n.device.clone()) {
            return d;
        }
        self.display_host()
    }

    /// Any enrichment still in flight for this hop?
    pub fn pending(&self) -> bool {
        self.geo_pending || self.ptr_pending || self.net_pending
    }
}

/// Messages flowing from the async workers into the single UI/state owner.
///
/// This channel is the backbone of the concurrency model: the network engine
/// and the enrichment tasks never touch shared UI state directly — they only
/// emit events, and the state loop applies them in one place, lock-free.
#[derive(Debug, Clone)]
pub enum Event {
    /// A probe was put on the wire (used to compute packet loss honestly).
    Sent { ttl: u8 },
    /// A reply came back.
    Reply(ProbeResult),
    /// GeoIP/ASN enrichment finished for an IP.
    Geo { ip: IpAddr, geo: GeoInfo },
    /// Reverse-DNS finished for an IP (`None` = no PTR record).
    Ptr { ip: IpAddr, hostname: Option<String> },
    /// NetBox lookup finished for an IP (`None` = not documented there).
    Net { ip: IpAddr, net: Option<NetInfo> },
    /// The engine has stopped probing (destination reached or timed out).
    Finished,
    /// Non-fatal problem worth surfacing.
    Notice(String),
}
