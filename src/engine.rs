//! The concurrent traceroute engine.
//!
//! ## Strategy
//! Classic traceroute walks TTL 1..N *sequentially*, waiting for each hop
//! before firing the next — that's why it feels slow. pathview instead fires
//! **every probe up front** and drains replies asynchronously, so a full path
//! resolves in roughly one round-trip instead of N.
//!
//! ## One socket per TTL (for sending), one socket for receiving
//! We use a dedicated ICMP socket for each TTL, set its TTL **once**, then send
//! that hop's probes on it. This side-steps a nasty portability trap: a single
//! shared socket with `set_ttl` called in a loop does **not** work on macOS —
//! the kernel reads the socket's TTL at *transmit* time, so every buffered
//! probe inherits the last value set (verified empirically). Per-socket TTL is
//! immutable after send, so there's no race.
//!
//! Receiving is the opposite story: macOS fans every inbound ICMP message out
//! to **all** datagram-ICMP sockets on the host (also verified empirically), so
//! a single dedicated receive socket sees the whole conversation — every Time
//! Exceeded *and* the destination's Echo Replies. Draining one socket keeps
//! each packet processed exactly once and promptly, so RTTs stay accurate.
//!
//! ## Privilege model
//!   * **macOS:** unprivileged datagram ICMP (`SOCK_DGRAM`/`IPPROTO_ICMP`).
//!     Time Exceeded messages are delivered via a normal `recv`, prefixed with
//!     the full outer IPv4 header — which is exactly where the responding
//!     router's address lives.
//!   * **Linux:** a raw ICMP socket (`SOCK_RAW`) gives the same
//!     recv-with-IP-header behavior and needs `CAP_NET_RAW`/root. Linux's
//!     unprivileged ping sockets deliver ICMP errors through the socket error
//!     queue (`IP_RECVERR`/`MSG_ERRQUEUE`) instead — supported as a follow-up;
//!     until then, run Linux with `sudo` or `setcap cap_net_raw+ep`.
//!
//! ## Reply matching
//! `(ttl, probe_index)` is encoded into the ICMP **sequence number**, which is
//! preserved in Echo Replies and in the quoted header inside Time Exceeded
//! messages (RFC 792 guarantees the first 8 bytes of the original datagram are
//! echoed back). The ICMP *identifier* is unreliable (macOS rewrites it on
//! datagram sockets), so we never depend on it.

use std::io;
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Instant as TokioInstant};

use crate::model::{Event, ProbeResult};

/// Tunables for a single trace run.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub max_hops: u8,
    pub probes_per_hop: u8,
    pub probe_timeout: Duration,
    pub overall_timeout: Duration,
    pub payload_size: usize,
}

/// Sequence-number codec: pack the per-hop probe index into the low bits so a
/// single u16 identifies exactly which probe a reply belongs to.
const PROBE_BASE: u16 = 32; // up to 31 probes/hop, 2047 max TTL.

fn encode_seq(ttl: u8, probe: u8) -> u16 {
    (ttl as u16) * PROBE_BASE + probe as u16
}
fn decode_seq(seq: u16) -> (u8, u8) {
    ((seq / PROBE_BASE) as u8, (seq % PROBE_BASE) as u8)
}

/// Payload magic so we can ignore unrelated ICMP echo traffic on the host.
const MAGIC: [u8; 4] = *b"PVW1";

/// Run a full trace against `target`, emitting [`Event`]s as they happen.
///
/// Returns once probing stops (destination reached + grace, or timeout). IPv4
/// only in this build; IPv6 is a mechanical extension (ICMPv6, `Domain::IPV6`).
pub async fn run(
    target: IpAddr,
    cfg: EngineConfig,
    tx: mpsc::Sender<Event>,
) -> anyhow::Result<()> {
    let target_v4 = match target {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(_) => {
            let _ = tx.send(Event::Notice("IPv6 targets are not supported yet".into())).await;
            let _ = tx.send(Event::Finished).await;
            return Ok(());
        }
    };
    let dest = SockAddr::from(SocketAddr::new(IpAddr::V4(target_v4), 0));
    let id = std::process::id() as u16;
    let probes = cfg.probes_per_hop as usize;
    let debug = std::env::var("PATHVIEW_DEBUG").is_ok();

    // Dedicated receive socket, opened first so it never misses an early reply.
    let recv_afd = AsyncFd::new(build_socket()?)?;

    // Global send-time table: send_times[ttl][probe]. `matched` guards against
    // duplicate deliveries counting twice.
    let mut send_times: Vec<Vec<Option<Instant>>> =
        vec![vec![None; probes]; cfg.max_hops as usize + 1];
    let mut matched: Vec<Vec<bool>> = vec![vec![false; probes]; cfg.max_hops as usize + 1];

    // ---- Fan out sends: one socket per TTL, TTL set once (no race) ----------
    // Sockets are kept alive in `_senders` for the duration of the trace.
    let mut _senders: Vec<Socket> = Vec::with_capacity(cfg.max_hops as usize);
    for ttl in 1..=cfg.max_hops {
        let sock = build_socket()?;
        sock.set_ttl(ttl as u32)?;
        for probe in 0..cfg.probes_per_hop {
            let seq = encode_seq(ttl, probe);
            let packet = build_echo_request(id, seq, cfg.payload_size);
            let now = Instant::now();
            match sock.send_to(&packet, &dest) {
                Ok(_) => {
                    send_times[ttl as usize][probe as usize] = Some(now);
                    let _ = tx.send(Event::Sent { ttl }).await;
                }
                Err(e) => {
                    let _ = tx.send(Event::Notice(format!("send(ttl {ttl}): {e}"))).await;
                }
            }
        }
        _senders.push(sock);
    }

    // ---- Drain: one loop over the shared receive socket --------------------
    let hard_deadline = TokioInstant::now() + cfg.overall_timeout;
    let grace = cfg.probe_timeout.min(Duration::from_millis(400));
    let mut grace_deadline: Option<TokioInstant> = None;
    // Quiet-period exit: once we've heard *anything*, stop if the path goes
    // silent for a full probe timeout. This is what makes non-responsive
    // destinations (e.g. anycast that ignores echo) finish in ~1.5s instead of
    // stalling until the hard cap.
    let mut quiet_deadline: Option<TokioInstant> = None;
    let mut buf = [MaybeUninit::<u8>::uninit(); 1500];

    loop {
        let deadline = [grace_deadline, quiet_deadline, Some(hard_deadline)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(hard_deadline);
        tokio::select! {
            _ = sleep_until(deadline) => break,
            ready = recv_afd.readable() => {
                let mut guard = match ready {
                    Ok(g) => g,
                    Err(e) => { let _ = tx.send(Event::Notice(format!("poll error: {e}"))).await; break; }
                };
                match guard.try_io(|inner| inner.get_ref().recv_from(&mut buf)) {
                    Ok(Ok((n, from))) => {
                        let bytes = unsafe { assume_init(&buf[..n]) };
                        let fallback = sockaddr_ip(&from);
                        if let Some((decoded, responder)) = parse_packet(bytes, fallback) {
                            let (t, p) = (decoded.ttl as usize, decoded.probe as usize);
                            if debug {
                                eprintln!("RX n={n} responder={responder} ttl={} probe={} dest={}",
                                    decoded.ttl, decoded.probe, decoded.is_dest);
                            }
                            if t < send_times.len() && p < probes {
                                if let (Some(sent_at), false) = (send_times[t][p], matched[t][p]) {
                                    matched[t][p] = true;
                                    quiet_deadline = Some(TokioInstant::now() + cfg.probe_timeout);
                                    let rtt = sent_at.elapsed();
                                    let _ = tx.send(Event::Reply(ProbeResult {
                                        ttl: decoded.ttl,
                                        from: responder,
                                        rtt,
                                        is_dest: decoded.is_dest,
                                    })).await;
                                    if decoded.is_dest && grace_deadline.is_none() {
                                        // Destination answered — linger briefly for stragglers, then stop.
                                        grace_deadline = Some(TokioInstant::now() + grace);
                                    }
                                }
                            }
                        }
                    }
                    Ok(Err(e)) => { let _ = tx.send(Event::Notice(format!("recv error: {e}"))).await; break; }
                    Err(_would_block) => continue,
                }
            }
        }
    }

    let _ = tx.send(Event::Finished).await;
    Ok(())
}

/// A parsed, TTL-decoded reply.
struct DecodedReply {
    ttl: u8,
    probe: u8,
    is_dest: bool,
}

// ---------------------------------------------------------------------------
// Socket setup
// ---------------------------------------------------------------------------

fn build_socket() -> anyhow::Result<Socket> {
    // macOS: unprivileged datagram ICMP. Linux: raw ICMP (needs CAP_NET_RAW).
    #[cfg(target_os = "macos")]
    let sock_type = Type::DGRAM;
    #[cfg(not(target_os = "macos"))]
    let sock_type = Type::RAW;

    let socket = Socket::new(Domain::IPV4, sock_type, Some(Protocol::ICMPV4))
        .map_err(privilege_hint)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Turn the inevitable `EACCES`/`EPERM` into an actionable message.
fn privilege_hint(e: io::Error) -> anyhow::Error {
    match e.raw_os_error() {
        Some(1) | Some(13) => anyhow::anyhow!(
            "cannot open ICMP socket: {e}\n\n\
             On Linux, pathview needs raw-socket capability:\n\
             \n    sudo setcap cap_net_raw+ep $(command -v pathview)\n\
             \n  ...or run it with sudo. On macOS this should work unprivileged."
        ),
        _ => anyhow::anyhow!("cannot open ICMP socket: {e}"),
    }
}

// ---------------------------------------------------------------------------
// ICMP packet construction & parsing
// ---------------------------------------------------------------------------

/// Build an ICMP Echo Request: [type=8, code=0, csum, id, seq, magic, pad...].
fn build_echo_request(id: u16, seq: u16, payload_size: usize) -> Vec<u8> {
    let mut pkt = vec![0u8; 8 + payload_size];
    pkt[0] = 8; // Echo Request
    pkt[4..6].copy_from_slice(&id.to_be_bytes());
    pkt[6..8].copy_from_slice(&seq.to_be_bytes());
    if payload_size >= MAGIC.len() {
        pkt[8..8 + MAGIC.len()].copy_from_slice(&MAGIC);
        for (i, b) in pkt[8 + MAGIC.len()..].iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(0x40);
        }
    }
    let csum = checksum(&pkt);
    pkt[2..4].copy_from_slice(&csum.to_be_bytes());
    pkt
}

/// Standard RFC 1071 internet checksum.
fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let [last] = chunks.remainder() {
        sum += (*last as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Parse an inbound ICMP packet into `(decoded, responder_ip)`.
///
/// Handles both delivery styles: a leading outer IPv4 header (macOS datagram
/// sockets and Linux raw sockets) or a bare ICMP message (Linux ping sockets).
/// When an outer header is present its *source* address is the true responder
/// — more reliable than the `recvfrom` sockaddr, which macOS mangles for ICMP
/// error messages.
fn parse_packet(data: &[u8], fallback_from: Option<IpAddr>) -> Option<(DecodedReply, IpAddr)> {
    let mut icmp = data;
    let mut responder = fallback_from;

    // Strip + mine an outer IPv4 header if present.
    if data.first().map(|b| b >> 4 == 4).unwrap_or(false) {
        let ihl = ((data[0] & 0x0f) as usize) * 4;
        if data.len() <= ihl {
            return None;
        }
        if data.len() >= 16 {
            responder = Some(IpAddr::V4(Ipv4Addr::new(data[12], data[13], data[14], data[15])));
        }
        icmp = &data[ihl..];
    }

    let responder = responder?;
    let decoded = decode_icmp(icmp)?;
    Some((decoded, responder))
}

/// Decode an ICMP message (no outer IP header) into a [`DecodedReply`].
fn decode_icmp(icmp: &[u8]) -> Option<DecodedReply> {
    match *icmp.first()? {
        // Echo Reply from the destination.
        0 => {
            if icmp.len() < 8 + MAGIC.len() || icmp[8..8 + MAGIC.len()] != MAGIC {
                return None; // foreign echo reply
            }
            let seq = u16::from_be_bytes([icmp[6], icmp[7]]);
            let (ttl, probe) = decode_seq(seq);
            Some(DecodedReply { ttl, probe, is_dest: true })
        }
        // Time Exceeded (11) / Destination Unreachable (3): the quoted packet
        // holds our original IP + ICMP headers. First 8 bytes of our datagram
        // (the ICMP header, incl. seq) are guaranteed present.
        icmp_type @ (11 | 3) => {
            let inner = icmp.get(8..)?;
            let inner_ihl = ((inner.first()? & 0x0f) as usize) * 4;
            let quoted = inner.get(inner_ihl..)?;
            if quoted.len() < 8 || quoted[0] != 8 {
                return None; // not our echo request
            }
            let seq = u16::from_be_bytes([quoted[6], quoted[7]]);
            let (ttl, probe) = decode_seq(seq);
            // Unreachable ~ we arrived at the host (e.g. port/proto unreachable).
            Some(DecodedReply { ttl, probe, is_dest: icmp_type == 3 })
        }
        _ => None,
    }
    .filter(|r| r.ttl > 0 && (r.probe as u16) < PROBE_BASE)
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn sockaddr_ip(sa: &SockAddr) -> Option<IpAddr> {
    sa.as_socket().map(|s| s.ip())
}

/// SAFETY: caller guarantees `buf` was fully initialized by `recv_from`.
unsafe fn assume_init(buf: &[MaybeUninit<u8>]) -> &[u8] {
    &*(buf as *const [MaybeUninit<u8>] as *const [u8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_roundtrip() {
        for ttl in 1..=40u8 {
            for probe in 0..8u8 {
                assert_eq!(decode_seq(encode_seq(ttl, probe)), (ttl, probe));
            }
        }
    }

    #[test]
    fn checksum_is_stable() {
        let pkt = build_echo_request(0x1234, encode_seq(5, 1), 32);
        // A correct ICMP packet checksums to zero when verified.
        assert_eq!(checksum(&pkt), 0);
    }

    #[test]
    fn parses_echo_reply_with_outer_header() {
        // Fake IPv4 header (20B) + our echo reply.
        let mut pkt = vec![0u8; 20];
        pkt[0] = 0x45;
        pkt[12..16].copy_from_slice(&[1, 1, 1, 1]); // src = responder
        let mut echo = build_echo_request(1, encode_seq(7, 2), 32);
        echo[0] = 0; // turn into Echo Reply
        pkt.extend_from_slice(&echo);
        let (d, who) = parse_packet(&pkt, None).expect("parse");
        assert_eq!((d.ttl, d.probe, d.is_dest), (7, 2, true));
        assert_eq!(who, IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)));
    }
}
