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
and a clean static summary is left behind in your scrollback. Use **↑/↓** to
select a hop and **`d`** to open its detail drawer. Piped or non-TTY output
automatically falls back to the plain streaming renderer.

## Enrichment: what is on by default, and what is not

Everything below is asynchronous — probes are never delayed, raw IPs render
instantly, names and metadata fade in as lookups return, and every failure
degrades silently to a plain trace. What differs is **what runs without you
asking**:

| Source | Default | How to control |
|--------|---------|----------------|
| GeoIP / ASN / ISP | **ON** | `--no-enrich` turns off all enrichment |
| Reverse DNS (PTR) | **ON** | `--no-ptr` to disable |
| **NetBox (IPAM/DCIM)** | **OFF** | **`--netbox` to enable** (also needs credentials) |

### Reverse DNS (on by default)

PTR lookups use the **system resolver** (`getnameinfo`), so `/etc/hosts`,
corporate DNS, and — critically — **VPN split-DNS on macOS** all just work.
Router names like `be-4112-pe12.ashburn.va.ibone.comcast.net` appear inline.
Disable with `--no-ptr`.

### NetBox (off by default — opt in with `--netbox`)

NetBox enrichment does **nothing** unless you pass **`--netbox`** *and* provide
credentials. There is no auto-activation. Two steps, once:

```bash
# 1. Give pathview your NetBox URL + token (either method):
export NETBOX_URL=https://netbox.corp.example
export NETBOX_TOKEN=xxxxxxxx
#    …or persist them in a file:  pathview --init-config
#      then edit ~/.config/pathview/config.toml

# 2. Ask for NetBox enrichment on a trace, with the flag:
pathview --netbox app-db01.dc2.corp
```

Without `--netbox`, pathview behaves exactly like a normal trace — NetBox is
never contacted. With `--netbox` but no credentials, it prints one line saying
so and continues without it.

When active, hops documented in NetBox become **🏭 Your Infrastructure**: the
primary view shows the *device name* and a `Role · Site` badge (micro-context),
while WAN hops keep ASN/org/geo (macro-context). Heavy metadata — rack/RU,
interface, model, serial, prefix, tenant, a NetBox deep link — stays behind
progressive disclosure: the TUI detail drawer (`d`) and map popups. On the
`--map` view, private DC hops with no GeoIP are plotted at their NetBox site
coordinates, so the path starts in your datacenter.

Protection built in: per-source TTL disk caches (positive *and* negative), a
4-request concurrency cap toward NetBox, hard per-call timeouts, and zero UI
noise on any failure.

**Opt-out summary:** `--no-ptr` (reverse DNS off), `--netbox` (NetBox on),
`--no-enrich` (everything off — fully offline, zero outbound calls).

## Path memory & drift detection

Every finished trace is recorded per target. The next trace auto-compares
against your **pinned baseline** (`--pin`) or the previous run, and shows one
amber line *only when something changed*:

```
⚠ path changed vs baseline (2d ago): hop 5 was dc1-spine-02, now dc1-spine-03
⚠ latency drift vs previous trace (1h ago): end-to-end 30ms → 137ms (+108ms)
```

Route changes and e2e regressions (≥15 ms and ≥25 %) are flagged; flaky silent
hops and improvements stay quiet. With NetBox active, drift messages speak in
device names. Per-hop deltas appear in the detail drawer. History lives in
`~/.local/share/pathview/paths/`.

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
| `enrich.rs` | GeoIP lookups + the enrichment orchestrator (geo/PTR/NetBox fan-out) |
| `ptr.rs` | Reverse-DNS via the system resolver (timeout-wrapped, TTL-cached) |
| `netbox.rs` | NetBox IPAM/DCIM client: device/site/prefix lookups, semaphore + cache |
| `history.rs` | Path memory & drift detection (baselines, route/latency diff) |
| `config.rs` | Layered config: defaults ← config.toml ← environment |
| `cache.rs` | Shared TTL'd disk cache with negative caching |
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
