//! pathview — a modern, fast, beautiful traceroute replacement.
//!
//! ```text
//!   ┌──────────┐   Event(mpsc)   ┌───────────────┐
//!   │  engine  │ ──────────────▶ │   UI loop     │  ← sole owner of TraceState
//!   │ (tokio)  │                 │ (tui | plain) │
//!   └──────────┘                 └──────┬────────┘
//!        ▲                               │ new IP
//!        │ probes                        ▼
//!   the network                    ┌───────────┐
//!                                  │ enrichment│ ──▶ Event(mpsc) ──▶ UI loop
//!                                  │  (tokio)  │
//!                                  └───────────┘
//! ```
//!
//! The engine and enrichment are pure producers; the UI loop is the single
//! consumer/owner of state. This keeps the render path lock-free and the data
//! flow easy to reason about.

mod cache;
mod classify;
mod cli;
mod config;
mod engine;
mod enrich;
mod history;
mod map;
mod model;
mod netbox;
mod ptr;
mod state;
mod ui;

use std::net::IpAddr;

use clap::Parser;
use tokio::sync::mpsc;

use cli::Cli;
use enrich::Enrichment;
use state::TraceState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let cli = Cli::parse();

    // `--completions <shell>` prints a completion script and exits (no trace).
    if let Some(shell) = cli.completions {
        use clap::CommandFactory;
        clap_complete::generate(shell, &mut Cli::command(), "pathview", &mut std::io::stdout());
        return Ok(());
    }

    // `--init-config` writes the commented template and exits.
    if cli.init_config {
        let (path, created) = config::write_template()?;
        if created {
            println!("✔ Wrote {}", path.display());
            println!("  Edit it to add your NetBox URL + token; enrichment activates automatically.");
        } else {
            println!("Config already exists at {} — left untouched.", path.display());
        }
        return Ok(());
    }

    let target = cli
        .target
        .clone()
        .ok_or_else(|| anyhow::anyhow!("a TARGET is required (see --help)"))?;

    // Resolve the target to an IP up front so the whole run has a fixed anchor.
    let target_ip = resolve_target(&target).await?;

    // The single event bus. Generous buffer so a burst of probes/enrichment
    // never stalls the network task on a slow render.
    let (tx, rx) = mpsc::channel::<model::Event>(1024);

    // Spawn the engine. It borrows nothing from us and only speaks Events.
    let engine_cfg = cli.engine_config();
    let engine_tx = tx.clone();
    tokio::spawn(async move {
        if let Err(e) = engine::run(target_ip, engine_cfg, engine_tx.clone()).await {
            let _ = engine_tx.send(model::Event::Notice(format!("engine error: {e}"))).await;
            let _ = engine_tx.send(model::Event::Finished).await;
        }
    });

    // Layered config (file ← env) feeds the enrichment stack: GeoIP + PTR by
    // default, NetBox the moment credentials are discoverable.
    let cfg = config::load();
    // Clear feedback when --netbox is requested but not configured — the flag
    // should never silently do nothing.
    if cli.netbox && !cli.no_enrich && cfg.netbox.is_none() {
        eprintln!(
            "⚠  --netbox: no credentials found. Set NETBOX_URL + NETBOX_TOKEN, or run \
             `pathview --init-config`. Continuing without NetBox."
        );
    }
    let enrichment = Enrichment::build(&cli, &cfg);

    let mut state = TraceState::new(target.clone(), target_ip, cli.max_hops);
    state.pin = cli.pin;

    // The UI loop keeps `tx` to spawn enrichment, so it drives its own exit
    // off the engine's `Event::Finished` rather than channel closure.
    let use_tui = ui::should_use_tui(cli.plain);
    let final_state: TraceState = if use_tui {
        ui::run_tui(state, rx, tx, enrichment.clone()).await?
    } else {
        ui::run_plain(state, rx, tx, enrichment.clone()).await?
    };

    enrichment.flush().await;

    // Post-run: interactive map, environment-aware.
    if cli.map {
        if let Err(e) = map::handle(&final_state, &cli) {
            eprintln!("⚠  map generation failed: {e}");
        }
    }

    Ok(())
}

/// Resolve a hostname or literal IP to a single `IpAddr` (IPv4-preferred for
/// this build's ICMP engine).
async fn resolve_target(target: &str) -> anyhow::Result<IpAddr> {
    if let Ok(ip) = target.parse::<IpAddr>() {
        return Ok(ip);
    }
    // `lookup_host` wants a host:port; port is irrelevant for ICMP.
    let mut addrs = tokio::net::lookup_host((target, 0))
        .await
        .map_err(|e| anyhow::anyhow!("could not resolve '{target}': {e}"))?;

    // Prefer IPv4 since the engine is v4 today; fall back to whatever we got.
    let mut first = None;
    let mut v4 = None;
    for a in addrs.by_ref() {
        first.get_or_insert(a.ip());
        if a.is_ipv4() {
            v4 = Some(a.ip());
            break;
        }
    }
    v4.or(first)
        .ok_or_else(|| anyhow::anyhow!("no addresses found for '{target}'"))
}

/// Logs go to stderr (never stdout), gated behind `RUST_LOG`, so they never
/// corrupt the TUI or a piped plain-mode table.
fn init_logging() {
    use tracing_subscriber::{fmt, EnvFilter};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
