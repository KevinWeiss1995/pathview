//! Asynchronous GeoIP / ASN / ISP enrichment with a disk-backed cache.
//!
//! Design goals:
//!   * **Never block the trace.** Enrichment is fire-and-forget: the engine
//!     surfaces a new IP, we spawn a lookup, and the answer flows back through
//!     the same [`Event`] channel the UI already drains.
//!   * **Be a good API citizen.** Results are memoized in-process and persisted
//!     to `~/.cache/pathview/geo.json`, so repeat traces (and repeat hops
//!     within a trace) hit the network at most once per IP.
//!   * **Degrade gracefully.** Any failure just yields an empty [`GeoInfo`];
//!     the path still renders.
//!
//! Provider: `ip-api.com` free JSON endpoint (no key). Swap `PROVIDER_URL` /
//! `parse_provider` to move to ipinfo, MaxMind-local, etc.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use tokio::sync::{mpsc, Mutex};

use crate::classify::is_private;
use crate::model::{Event, GeoInfo};

const PROVIDER_URL: &str = "http://ip-api.com/json";
const CACHE_FILE: &str = "geo.json";

/// Shared, cloneable enrichment context: HTTP client + memo cache.
#[derive(Clone)]
pub struct Enricher {
    client: reqwest::Client,
    cache: Arc<Mutex<HashMap<IpAddr, GeoInfo>>>,
    cache_path: Option<PathBuf>,
}

impl Enricher {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("pathview/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(4))
            .build()
            .unwrap_or_default();

        let cache_path = dirs::cache_dir().map(|d| d.join("pathview").join(CACHE_FILE));
        let cache = cache_path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<HashMap<IpAddr, GeoInfo>>(&b).ok())
            .unwrap_or_default();

        Enricher {
            client,
            cache: Arc::new(Mutex::new(cache)),
            cache_path,
        }
    }

    /// Look up `ip` and emit an [`Event::Geo`]. Cheap and idempotent: private
    /// IPs short-circuit, cached IPs never touch the network.
    pub async fn enrich(&self, ip: IpAddr, tx: mpsc::Sender<Event>) {
        // Private/reserved space has no meaningful geo; label it locally.
        if is_private(ip) {
            let geo = GeoInfo {
                org: Some("Private network".into()),
                ..Default::default()
            };
            let _ = tx.send(Event::Geo { ip, geo, hostname: None }).await;
            return;
        }

        if let Some(geo) = self.cache.lock().await.get(&ip).cloned() {
            let _ = tx.send(Event::Geo { ip, geo, hostname: None }).await;
            return;
        }

        let geo = self.fetch(ip).await.unwrap_or_default();
        {
            let mut cache = self.cache.lock().await;
            cache.insert(ip, geo.clone());
        }
        // Reverse DNS is best-effort and parallel-friendly.
        let hostname = reverse_dns(ip).await;
        let _ = tx.send(Event::Geo { ip, geo, hostname }).await;
    }

    async fn fetch(&self, ip: IpAddr) -> Option<GeoInfo> {
        let url = format!(
            "{PROVIDER_URL}/{ip}?fields=status,message,country,countryCode,regionName,city,lat,lon,isp,org,as"
        );
        let resp = self.client.get(url).send().await.ok()?;
        let raw: ProviderResp = resp.json().await.ok()?;
        if raw.status.as_deref() != Some("success") {
            return None;
        }
        Some(raw.into_geo())
    }

    /// Persist the memo cache to disk. Call once at shutdown.
    pub async fn flush(&self) {
        let Some(path) = &self.cache_path else { return };
        let snapshot = self.cache.lock().await.clone();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&snapshot) {
            let _ = std::fs::write(path, bytes);
        }
    }
}

impl Default for Enricher {
    fn default() -> Self {
        Self::new()
    }
}

/// Best-effort reverse DNS via the system resolver (runs on a blocking pool).
async fn reverse_dns(ip: IpAddr) -> Option<String> {
    tokio::task::spawn_blocking(move || {
        // `lookup_addr` isn't in std; use a tiny getnameinfo shim via ToSocketAddrs
        // is not reverse. Keep it dependency-free by returning None here and
        // letting callers rely on IP display. Hook a `hickory-resolver` here
        // for production-grade PTR lookups.
        let _ = ip;
        Option::<String>::None
    })
    .await
    .ok()
    .flatten()
}

// ---- Provider wire format -------------------------------------------------

#[derive(Deserialize)]
struct ProviderResp {
    status: Option<String>,
    #[allow(dead_code)]
    message: Option<String>,
    country: Option<String>,
    #[serde(rename = "countryCode")]
    country_code: Option<String>,
    #[serde(rename = "regionName")]
    region_name: Option<String>,
    city: Option<String>,
    lat: Option<f64>,
    lon: Option<f64>,
    isp: Option<String>,
    org: Option<String>,
    /// e.g. "AS15169 Google LLC"
    #[serde(rename = "as")]
    as_field: Option<String>,
}

impl ProviderResp {
    fn into_geo(self) -> GeoInfo {
        // Split "AS15169 Google LLC" into ("AS15169", "Google LLC").
        let (asn, as_org) = match &self.as_field {
            Some(s) if s.starts_with("AS") => {
                let mut parts = s.splitn(2, ' ');
                let asn = parts.next().map(str::to_string);
                let org = parts.next().map(str::to_string);
                (asn, org)
            }
            _ => (None, None),
        };

        GeoInfo {
            asn,
            org: self.org.or(as_org),
            isp: self.isp,
            city: self.city,
            region: self.region_name,
            country: self.country_code.or(self.country),
            lat: self.lat,
            lon: self.lon,
        }
    }
}
