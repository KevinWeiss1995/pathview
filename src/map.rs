//! Opt-in interactive route map (`--map`).
//!
//! Two responsibilities:
//!   1. **Render** a standalone, dependency-free HTML file with a Leaflet map
//!      of the geolocated hops (markers + a polyline in path order).
//!   2. **Deliver it correctly for the environment.** On a local desktop we
//!      launch the browser; over SSH / headless we must *never* try to spawn a
//!      GUI — we write the file and print a copy-pasteable hint instead.
//!
//! The SSH/headless detection is the interesting part and is unit-testable via
//! [`detect_environment`].

use std::path::Path;

use serde::Serialize;

use crate::cli::{Cli, MapMode};
use crate::state::TraceState;

/// Where we believe this process is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Environment {
    /// A local machine with a usable display — safe to open a browser.
    LocalDesktop,
    /// An SSH session or otherwise headless box — write, don't open.
    RemoteHeadless,
}

/// Detect the environment from a set of env vars. Pure function of its inputs
/// so tests can pin behavior without touching the real process environment.
fn detect_environment(
    ssh_connection: Option<&str>,
    ssh_client: Option<&str>,
    ssh_tty: Option<&str>,
    display: Option<&str>,
    wayland: Option<&str>,
    is_macos: bool,
) -> Environment {
    // Any SSH marker is decisive: we're on someone else's terminal.
    let ssh = ssh_connection.is_some() || ssh_client.is_some() || ssh_tty.is_some();
    if ssh {
        return Environment::RemoteHeadless;
    }

    // macOS always has a window server for a logged-in user; absent SSH we
    // treat it as local. (Xvfb-style headless macOS CI is rare.)
    if is_macos {
        return Environment::LocalDesktop;
    }

    // On Linux/BSD a GUI needs X11 or Wayland. No display => headless.
    let has_display = display.map(|d| !d.is_empty()).unwrap_or(false)
        || wayland.map(|d| !d.is_empty()).unwrap_or(false);

    if has_display {
        Environment::LocalDesktop
    } else {
        Environment::RemoteHeadless
    }
}

/// Read the live process environment.
pub fn current_environment() -> Environment {
    let get = |k: &str| std::env::var(k).ok();
    detect_environment(
        get("SSH_CONNECTION").as_deref(),
        get("SSH_CLIENT").as_deref(),
        get("SSH_TTY").as_deref(),
        get("DISPLAY").as_deref(),
        get("WAYLAND_DISPLAY").as_deref(),
        cfg!(target_os = "macos"),
    )
}

/// Entry point invoked after a trace completes when `--map` is set.
pub fn handle(state: &TraceState, cli: &Cli) -> anyhow::Result<()> {
    let path = state.geo_path();
    if path.is_empty() {
        println!(
            "\n🗺  --map: no hops had geolocation data (private-only path or enrichment disabled); nothing to plot."
        );
        return Ok(());
    }

    let html = render_html(state);
    let out = Path::new(&cli.map_out);
    std::fs::write(out, &html)?;
    let abs = std::fs::canonicalize(out).unwrap_or_else(|_| out.to_path_buf());

    // Resolve intended behavior: explicit override or environment detection.
    let env = match cli.map_mode {
        MapMode::Open => Environment::LocalDesktop,
        MapMode::Save => Environment::RemoteHeadless,
        MapMode::Auto => current_environment(),
    };

    match env {
        Environment::LocalDesktop => match open::that(&abs) {
            Ok(_) => println!("\n🗺  Opened interactive route map in your browser ({}).", abs.display()),
            Err(e) => {
                // Never leave the user empty-handed if the launch fails.
                println!(
                    "\n🗺  Map saved to {} (couldn't auto-open a browser: {e})",
                    abs.display()
                );
            }
        },
        Environment::RemoteHeadless => {
            print_remote_banner(&abs.display().to_string());
        }
    }

    Ok(())
}

fn print_remote_banner(path: &str) {
    // High-visibility, unmistakable, and copy-pasteable.
    let line = "─".repeat(64);
    println!("\n\x1b[1;36m{line}\x1b[0m");
    println!("  👉 \x1b[1mRemote SSH session detected.\x1b[0m No browser will be opened.");
    println!("     Interactive map generated at:");
    println!("        \x1b[1;32m{path}\x1b[0m");
    println!("     Download it to view the route, e.g.:");
    println!("        \x1b[2mscp <this-host>:{path} .\x1b[0m");
    println!("\x1b[1;36m{line}\x1b[0m");
}

// ---------------------------------------------------------------------------
// HTML rendering — inject JSON into the professional Leaflet template.
// ---------------------------------------------------------------------------

/// The full standalone map UI. `__HOPS__` / `__META__` are replaced with JSON.
const MAP_TEMPLATE: &str = include_str!("map_template.html");

/// One hop, shaped for the map's JS (field names match the template contract).
#[derive(Serialize)]
struct HopPoint {
    ttl: u8,
    ip: String,
    host: String,
    lat: Option<f64>,
    lon: Option<f64>,
    role: &'static str,
    tag: String,
    emoji: &'static str,
    org: String,
    isp: String,
    location: String,
    asn: String,
    country: String,
    #[serde(rename = "rttAvg")]
    rtt_avg: Option<f64>,
    #[serde(rename = "rttMin")]
    rtt_min: Option<f64>,
    #[serde(rename = "rttMax")]
    rtt_max: Option<f64>,
    loss: f64,
    #[serde(rename = "isDest")]
    is_dest: bool,
    // ---- NetBox micro-context (empty strings when unmanaged) -------------
    device: String,
    #[serde(rename = "nbRole")]
    nb_role: String,
    site: String,
    rack: String,
    #[serde(rename = "rackU")]
    rack_u: Option<u16>,
    iface: String,
    #[serde(rename = "deviceType")]
    device_type: String,
    #[serde(rename = "nbUrl")]
    nb_url: String,
}

#[derive(Serialize)]
struct MapMeta {
    target: String,
    #[serde(rename = "targetIp")]
    target_ip: String,
    hops: usize,
    #[serde(rename = "geoHops")]
    geo_hops: usize,
    #[serde(rename = "totalMs")]
    total_ms: Option<f64>,
    generated: String,
}

fn ms(d: Option<std::time::Duration>) -> Option<f64> {
    d.map(|d| (d.as_secs_f64() * 10_000.0).round() / 10.0)
}

fn render_html(state: &TraceState) -> String {
    let target_ip = state.target_ip;

    // Every hop (including private/silent) feeds the sidebar; those without
    // coordinates simply aren't placed on the map.
    let points: Vec<HopPoint> = state
        .hops
        .iter()
        .map(|h| {
            let net = h.net.clone().unwrap_or_default();
            HopPoint {
                ttl: h.ttl,
                ip: h.addr.map(|a| a.to_string()).unwrap_or_default(),
                host: h.primary_name(),
                // Private DC hops have no GeoIP — NetBox *site* coordinates
                // put them on the map anyway, so the path starts in your
                // datacenter instead of at the first public hop.
                lat: h.geo.lat.or(net.site_lat),
                lon: h.geo.lon.or(net.site_lon),
                role: h.tag.role_key(),
                tag: h.tag.label().to_string(),
                emoji: h.tag.emoji(),
                org: h.geo.owner_label().unwrap_or_default(),
                isp: h.geo.isp.clone().unwrap_or_default(),
                location: h
                    .geo
                    .location_label()
                    .or_else(|| net.site.clone())
                    .unwrap_or_default(),
                asn: h.geo.asn.clone().unwrap_or_default(),
                country: h.geo.country.clone().unwrap_or_default(),
                rtt_avg: ms(h.avg()),
                rtt_min: ms(h.min()),
                rtt_max: ms(h.max()),
                loss: (h.loss_pct() * 10.0).round() / 10.0,
                is_dest: h.addr == Some(target_ip),
                device: net.device.clone().unwrap_or_default(),
                nb_role: net.role.clone().or(net.prefix_role.clone()).unwrap_or_default(),
                site: net.site.clone().unwrap_or_default(),
                rack: net.rack.clone().unwrap_or_default(),
                rack_u: net.position,
                iface: net.interface.clone().unwrap_or_default(),
                device_type: net.device_type.clone().unwrap_or_default(),
                nb_url: net.url.clone().unwrap_or_default(),
            }
        })
        .collect();

    let geo_hops = points.iter().filter(|p| p.lat.is_some() && p.lon.is_some()).count();

    // End-to-end latency: the destination hop's avg, else the last hop we heard.
    let total_ms = state
        .hops
        .iter()
        .find(|h| h.addr == Some(target_ip))
        .and_then(|h| ms(h.avg()))
        .or_else(|| state.hops.iter().rev().find_map(|h| ms(h.avg())));

    let meta = MapMeta {
        target: state.target.clone(),
        target_ip: target_ip.to_string(),
        hops: state.hops.len(),
        geo_hops,
        total_ms,
        generated: utc_now_string(),
    };

    let hops_json = serde_json::to_string(&points).unwrap_or_else(|_| "[]".into());
    let meta_json = serde_json::to_string(&meta).unwrap_or_else(|_| "{}".into());

    MAP_TEMPLATE
        .replacen("__HOPS__", &hops_json, 1)
        .replacen("__META__", &meta_json, 1)
}

/// Dependency-free UTC timestamp: "YYYY-MM-DD HH:MM UTC" (Howard Hinnant's
/// civil-from-days algorithm).
fn utc_now_string() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (h, mi) = (tod / 3600, (tod % 3600) / 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let mut y = yoe + era * 400;
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02} UTC")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_forces_headless_even_with_display() {
        let env = detect_environment(
            Some("10.0.0.1 22 10.0.0.2 51000"),
            None,
            None,
            Some(":0"), // display present but SSH wins
            None,
            false,
        );
        assert_eq!(env, Environment::RemoteHeadless);
    }

    #[test]
    fn linux_no_display_is_headless() {
        let env = detect_environment(None, None, None, None, None, false);
        assert_eq!(env, Environment::RemoteHeadless);
    }

    #[test]
    fn linux_with_display_is_local() {
        let env = detect_environment(None, None, None, Some(":0"), None, false);
        assert_eq!(env, Environment::LocalDesktop);
    }

    #[test]
    fn macos_without_ssh_is_local() {
        let env = detect_environment(None, None, None, None, None, true);
        assert_eq!(env, Environment::LocalDesktop);
    }
}
