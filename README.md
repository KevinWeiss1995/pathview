# pathview

A modern, fast, beautiful traceroute replacement. Concurrent by default, readable
for humans, dense for engineers, and SSH/headless-safe out of the box — with an
opt-in interactive route map that behaves intelligently whether you're local or
on a remote box.

```
 1  🏠 Home Network         10.0.0.1                     5.4ms
 2  🔒 Private / LAN        100.93.73.131                42.1ms
 3  🏢 Local ISP Edge       68.87.137.185    AS7922      41.3ms
 …
12  🎯 Destination          1.1.1.1          AS13335     44.4ms

🏠 Home Network → 🔒 Private/LAN → 🏢 Local ISP Edge → 🛰 Internet Backbone → 🏢 Target Infra → 🎯 Destination
```

A 20-hop path resolves in well under a second.

## Why it's fast

Classic traceroute walks TTL `1..N` **sequentially**, waiting for each hop before
firing the next. pathview fires **every probe up front** and drains the replies
asynchronously, so the whole path resolves in roughly one round-trip instead of
`N`. See [Architecture](#architecture).

## Install

```bash
# Homebrew (macOS / Linux) — after the tap is published
brew install pathview

# Fedora / RHEL — after the COPR is enabled
sudo dnf install pathview

# Debian / Ubuntu — after the apt repo is added
sudo apt install pathview

# From source, any platform
cargo install --git https://github.com/KevinWeiss1995/pathview
```

The package-manager one-liners resolve names against **repositories**, so each
needs a one-time repo-enable step (a Homebrew tap, a Fedora COPR, or an apt repo)
until pathview lands in the official repos. Full, tested instructions —
including how to publish those repos — are in **[PACKAGING.md](PACKAGING.md)**.

### Build from source

```bash
cargo build --release
./target/release/pathview 1.1.1.1
# or install to a prefix with the bundled man page + licenses:
sudo make install PREFIX=/usr/local
```

Requires a recent stable Rust (1.75+).

## Usage

```bash
pathview <target> [options]

  -m, --max-hops <N>          Max TTL to probe            [default: 30]
  -q, --probes <N>            Probes per hop (jitter/loss) [default: 3]
  -w, --probe-timeout-ms <N>  Per-probe wait              [default: 1500]
      --overall-timeout-ms    Hard cap on the whole trace [default: 8000]
      --plain                 Stream plain lines, no TUI (auto if not a TTY)
      --no-enrich             No GeoIP/ASN lookups (fully offline)
      --map                   Generate an interactive Leaflet map on completion
      --map-mode <auto|open|save>   Force map delivery     [default: auto]
      --map-out <FILE>        Map output path             [default: pathview_map.html]
```

Examples:

```bash
pathview google.com                 # live TUI with the human "journey" ribbon
pathview 1.1.1.1 --plain            # streaming lines, great over SSH or in pipes
pathview 8.8.8.8 --map              # trace + interactive map (auto local/remote)
pathview example.com --no-enrich    # zero outbound calls, path only
```

The live TUI **holds the final view** when the trace completes (like `mtr`/`htop`)
so a fast trace doesn't just flash past — press **`q`** (or Esc / Ctrl-C) to quit,
and a clean static summary is left behind in your scrollback. Piped or non-TTY
output automatically falls back to the plain streaming renderer.

## Privileges

pathview prefers **unprivileged** sockets and only needs elevation where the OS
requires it for raw access.

| Platform | Socket | Privilege |
|----------|--------|-----------|
| **macOS** | datagram ICMP (`SOCK_DGRAM`/`IPPROTO_ICMP`) | none — works as any user |
| **Linux** | raw ICMP (`SOCK_RAW`) | `CAP_NET_RAW` or root |

On Linux, grant the capability once so you never need `sudo`:

```bash
sudo setcap cap_net_raw+ep ./target/release/pathview
```

> **Linux unprivileged path (roadmap).** Linux also has unprivileged ICMP "ping"
> sockets, but they deliver the intermediate-hop *Time Exceeded* messages through
> the socket **error queue** (`IP_RECVERR` / `MSG_ERRQUEUE`) rather than a normal
> `recv`. Wiring that up is the planned way to make Linux fully sudo-free; until
> then, use the raw socket + capability above. macOS needs no such thing — it
> delivers ICMP errors (with the full IP header) over a plain datagram socket.

## The `--map` flag

With `--map`, after the trace pathview writes a **standalone, professional**
interactive Leaflet map (`src/map_template.html`, hydrated with the route's JSON):

- Numbered, role-colored markers with a subtle glow; a **pulsing destination**.
- Co-located hops (very common — many hops in one city) are grouped into a single
  marker instead of stacking; the popup lists each.
- Smooth **curved arcs** between hops with an animated "ant-path" flow.
- A collapsible **hop sidebar** with per-hop latency bars, ASN/org/location, and
  fly-to-on-click.
- Top-bar stats (hops, hops mapped, end-to-end latency), a role legend, and a
  **light/dark toggle**. Injected text is escaped; robust to missing coords/fields.

Then it decides how to deliver it:

- **Local desktop** → opens the file in your default browser (`open` crate).
- **SSH / headless** → never launches a GUI. It saves the file and prints a
  high-visibility, copy-pasteable hint:

  ```
  👉 Remote SSH session detected. No browser will be opened.
     Interactive map generated at:
        /home/you/pathview_map.html
     Download it to view the route, e.g.:
        scp <this-host>:/home/you/pathview_map.html .
  ```

Detection (see `src/map.rs::detect_environment`, fully unit-tested):

1. Any of `SSH_CONNECTION` / `SSH_CLIENT` / `SSH_TTY` set → **remote** (decisive).
2. Else on macOS → **local** (there's always a window server for a logged-in user).
3. Else (Linux/BSD) require `DISPLAY` or `WAYLAND_DISPLAY` → **local**, otherwise
   **remote**.

Override anytime with `--map-mode open|save`.

## Architecture

```
   ┌──────────┐   Event (mpsc)   ┌───────────────┐
   │  engine  │ ───────────────▶ │   UI loop     │  ← sole owner of TraceState
   │ (tokio)  │                  │ (tui | plain) │
   └──────────┘                  └──────┬────────┘
        ▲                                │ new IP
        │ probes                         ▼
   the network                     ┌───────────┐
                                   │ enrichment│ ─▶ Event (mpsc) ─▶ UI loop
                                   │  (tokio)  │
                                   └───────────┘
```

**State management is deliberately lock-free.** The engine and the enrichment
tasks are pure *producers*: they never touch UI state, they only push `Event`s
onto an `mpsc` channel. Exactly one task — the UI loop — owns the `TraceState`
and folds every event into it via a single reducer (`TraceState::apply`). No
mutex on the render path, and the reducer is trivially testable.

Modules:

| File | Responsibility |
|------|----------------|
| `engine.rs` | Concurrent ICMP engine: build/parse packets, fire probes, match replies |
| `enrich.rs` | Async GeoIP/ASN/ISP lookups with an on-disk memo cache |
| `classify.rs` | Turns raw hops into the human story (Home → ISP → IX → Target) |
| `state.rs` | The single source of truth + the event reducer |
| `ui.rs` | Live `ratatui` dashboard **and** the headless-safe plain renderer |
| `map.rs` | Environment-aware map generation & browser launching (hydrates `map_template.html`) |
| `map_template.html` | The standalone, professional Leaflet map UI (data injected as JSON) |
| `model.rs` | Shared data types and the `Event` bus enum |
| `cli.rs` | `clap` surface, lowered into typed configs |

### How the engine actually works (the interesting bits)

Getting a *concurrent* unprivileged traceroute right involved two
platform-specific traps, both discovered empirically and documented in
`engine.rs`:

1. **One socket per TTL for sending.** A single shared socket with `set_ttl`
   called in a loop does **not** work on macOS — the kernel reads the socket's
   TTL at *transmit* time, so every buffered probe inherits the *last* value set
   (every hop comes back as the destination). Neither does an `IP_TTL` `sendmsg`
   control message (macOS silently ignores it). The reliable, portable answer is
   a dedicated socket per TTL whose TTL is set **once** before send.

2. **One socket for receiving.** macOS fans every inbound ICMP message out to
   *all* datagram-ICMP sockets on the host. So a single dedicated receive socket
   sees the entire conversation — every Time Exceeded *and* the destination's
   Echo Replies — and each packet is processed exactly once and promptly (which
   keeps RTTs accurate; draining N sockets in parallel inflated them badly).

Replies are matched to probes by encoding `(ttl, probe_index)` into the ICMP
**sequence number**, which survives in both Echo Replies and the quoted header
inside Time Exceeded messages. The ICMP *identifier* is never trusted (macOS
rewrites it on datagram sockets). The true responder address is read from the
outer IPv4 header the kernel provides, not the unreliable `recvfrom` sockaddr.

Speed: once the destination answers, a short grace window catches stragglers and
the trace stops. If the destination never answers (e.g. anycast that ignores
echo), a quiet-period timer ends the run ~1.5s after the last reply instead of
stalling to the hard cap.

## Enrichment

GeoIP/ASN/ISP data comes from the free [ip-api.com](https://ip-api.com) JSON
endpoint (no key). Results are memoized in-process and persisted to
`~/.cache/pathview/geo.json`, so repeat hops and repeat traces hit the network at
most once per IP. Private/reserved addresses short-circuit locally. Swap the
provider (ipinfo, a local MaxMind DB, …) in `enrich.rs` by editing
`PROVIDER_URL` / `ProviderResp`.

## Known limitations / extension points

- **IPv4 only.** IPv6 is a mechanical extension (ICMPv6 types 3/129,
  `Domain::IPV6`); the packet/parse layer is structured for it.
- **Reverse DNS is stubbed** on the hot path to stay dependency-light — drop a
  `hickory-resolver` call into `enrich::reverse_dns` for PTR names.
- **Linux unprivileged ICMP** needs the error-queue receive path (see the
  privileges note above).

## Testing

```bash
cargo test        # packet codec round-trips, checksum, parse, env detection
```

## License

MIT OR Apache-2.0
