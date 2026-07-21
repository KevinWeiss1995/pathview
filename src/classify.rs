//! Turns a raw hop list into a human narrative.
//!
//! The heuristics here are intentionally simple and explainable — they lean on
//! three signals that are cheap and reliable: address privacy (RFC1918/CGNAT),
//! ASN continuity (does this hop share the destination's AS?), and owner-name
//! keywords (does the org look like an exchange?).
//!
//! `classify` runs over the whole snapshot each time it's called, so tags stay
//! coherent as enrichment fills in progressively.

use std::net::{IpAddr, Ipv4Addr};

use crate::model::{Hop, HopTag};

/// Assign a [`HopTag`] to every hop given full context.
pub fn classify(hops: &mut [Hop], target_ip: IpAddr) {
    // The destination's ASN anchors the "target infrastructure" region: any
    // trailing run of hops in the same AS belongs to the target, not transit.
    let dest_asn = hops
        .iter()
        .rev()
        .find_map(|h| h.geo.asn.clone().filter(|_| h.addr == Some(target_ip)))
        .or_else(|| hops.iter().rev().find_map(|h| h.geo.asn.clone()));

    // First TTL at which we saw a public address — the ISP edge.
    let first_public_ttl = hops
        .iter()
        .find(|h| h.addr.map(|a| !is_private(a)).unwrap_or(false))
        .map(|h| h.ttl);

    for hop in hops.iter_mut() {
        hop.tag = classify_one(hop, target_ip, dest_asn.as_deref(), first_public_ttl);
    }
}

fn classify_one(
    hop: &Hop,
    target_ip: IpAddr,
    dest_asn: Option<&str>,
    first_public_ttl: Option<u8>,
) -> HopTag {
    let Some(addr) = hop.addr else {
        return HopTag::Unknown; // silent hop
    };

    if addr == target_ip {
        return HopTag::Destination;
    }

    if is_private(addr) {
        // The very first private hop is "home"; deeper private hops are CGNAT
        // or double-NAT territory.
        return if hop.ttl == 1 { HopTag::Home } else { HopTag::Private };
    }

    // Exchanges advertise themselves in their org names surprisingly often.
    if let Some(owner) = hop.geo.owner_label() {
        if looks_like_exchange(&owner) {
            return HopTag::Exchange;
        }
    }

    // Same AS as the destination => we've arrived at the target's network.
    if let (Some(dest), Some(hop_asn)) = (dest_asn, hop.geo.asn.as_deref()) {
        if hop_asn.eq_ignore_ascii_case(dest) {
            return HopTag::Target;
        }
    }

    // First public router belongs to your access ISP.
    if Some(hop.ttl) == first_public_ttl {
        return HopTag::LocalIsp;
    }

    HopTag::Backbone
}

fn looks_like_exchange(owner: &str) -> bool {
    let o = owner.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "internet exchange",
        "ix ",
        "-ix",
        "ixp",
        "peering",
        "de-cix",
        "linx",
        "ams-ix",
        "equinix",
        "any2",
        "seattleix",
        "france-ix",
    ];
    NEEDLES.iter().any(|n| o.contains(n))
}

/// RFC1918 + CGNAT (100.64/10) + loopback + link-local + unique-local v6.
pub fn is_private(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || is_cgnat(v4)
                || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                // unique-local fc00::/7
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                // link-local fe80::/10
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// 100.64.0.0/10 — carrier-grade NAT space.
fn is_cgnat(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}
