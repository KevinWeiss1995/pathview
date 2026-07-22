//! Command-line surface. Thin `clap` derive layer that lowers into the
//! strongly-typed configs the rest of the app consumes.

use std::time::Duration;

use clap::Parser;

use crate::engine::EngineConfig;

/// pathview — a modern, fast, beautiful traceroute.
#[derive(Parser, Debug, Clone)]
#[command(name = "pathview", version, about, long_about = None)]
pub struct Cli {
    /// Hostname or IP address to trace (e.g. `1.1.1.1` or `example.com`).
    ///
    /// Optional only so `--completions` can run without a target.
    pub target: Option<String>,

    /// Print shell completions for the given shell to stdout and exit.
    #[arg(long, value_name = "SHELL")]
    pub completions: Option<clap_complete::Shell>,

    /// Maximum number of hops (TTL) to probe.
    #[arg(short = 'm', long, default_value_t = 30, value_parser = clap::value_parser!(u8).range(1..=64))]
    pub max_hops: u8,

    /// Probes fired per hop (used for jitter & loss statistics).
    #[arg(short = 'q', long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=16))]
    pub probes: u8,

    /// Per-probe wait, in milliseconds, before considering it lost.
    #[arg(short = 'w', long, default_value_t = 1500)]
    pub probe_timeout_ms: u64,

    /// Hard ceiling on total trace duration, in milliseconds.
    #[arg(long, default_value_t = 8000)]
    pub overall_timeout_ms: u64,

    /// Disable the live TUI and stream plain lines instead (great for pipes,
    /// dumb terminals, or CI logs). Auto-enabled when stdout is not a TTY.
    #[arg(long)]
    pub plain: bool,

    /// Skip ALL enrichment — GeoIP/ASN, reverse DNS, and NetBox
    /// (fully offline, no outbound calls of any kind).
    #[arg(long)]
    pub no_enrich: bool,

    /// Skip reverse-DNS (PTR) lookups only.
    #[arg(long)]
    pub no_ptr: bool,

    /// Enable NetBox IPAM/DCIM enrichment (device / role / site per hop).
    /// OFF by default. Requires credentials via NETBOX_URL + NETBOX_TOKEN
    /// (environment) or ~/.config/pathview/config.toml.
    #[arg(long)]
    pub netbox: bool,

    /// Pin this trace as the drift baseline for the target: future traces
    /// report route/latency changes against it.
    #[arg(long)]
    pub pin: bool,

    /// Write a commented config template to ~/.config/pathview/config.toml
    /// (for NetBox credentials and DNS options), then exit.
    #[arg(long)]
    pub init_config: bool,

    /// Generate an interactive Leaflet map of the route on completion.
    ///
    /// Locally this opens your browser; over SSH it writes an HTML file and
    /// prints a download hint instead of trying to launch a GUI.
    #[arg(long)]
    pub map: bool,

    /// Force map behavior instead of auto-detecting SSH/headless.
    ///
    /// `open`  — always try to launch a browser.
    /// `save`  — always just write the file.
    /// `auto`  — detect environment (default).
    #[arg(long, value_enum, default_value_t = MapMode::Auto)]
    pub map_mode: MapMode,

    /// Where to write the generated map.
    #[arg(long, default_value = "pathview_map.html")]
    pub map_out: String,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapMode {
    Auto,
    Open,
    Save,
}

impl Cli {
    pub fn engine_config(&self) -> EngineConfig {
        EngineConfig {
            max_hops: self.max_hops,
            probes_per_hop: self.probes,
            probe_timeout: Duration::from_millis(self.probe_timeout_ms),
            overall_timeout: Duration::from_millis(self.overall_timeout_ms),
            payload_size: 32,
        }
    }
}
