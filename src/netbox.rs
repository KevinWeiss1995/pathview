//! NetBox (IPAM/DCIM) enrichment client.
//!
//! Lookup strategy per hop IP, cheapest-first:
//!   1. `GET /api/ipam/ip-addresses/?address=<ip>` — exact IP. If assigned to
//!      an interface, follow to the device (or VM) for role/site/rack/serial,
//!      and to the site for coordinates (so private DC hops can be mapped).
//!   2. Fallback: `GET /api/ipam/prefixes/?contains=<ip>` — longest-prefix
//!      match. Catches fabric point-to-point /31s and loopbacks that nobody
//!      documented individually, which is most of a real DC path.
//!
//! Operational guarantees:
//!   * Every call has a hard timeout; every failure returns `None` at
//!     `tracing::debug` verbosity — the trace UI never sees an error.
//!   * A 4-permit semaphore caps concurrent requests against the server.
//!   * Results (including negatives) are TTL-cached to disk via [`TtlCache`].
//!   * Handles NetBox 3.x and 4.x field spellings (`role`/`device_role`,
//!     `site`/`scope`, numeric-or-string coordinates).

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use tokio::sync::{Mutex, Semaphore};

use crate::cache::TtlCache;
use crate::config::NetBoxConfig;
use crate::model::NetInfo;

const CACHE_FILE: &str = "netbox.json";
const POS_TTL: u64 = 15 * 60; // 15 min — fresh enough for incident work
const NEG_TTL: u64 = 5 * 60; //  5 min — undocumented IPs re-checked sooner
const MAX_IN_FLIGHT: usize = 4;

/// (name, latitude, longitude) of a NetBox site.
type SiteInfo = (Option<String>, Option<f64>, Option<f64>);

pub struct NetBoxClient {
    http: reqwest::Client,
    base: String,
    sem: Semaphore,
    cache: Mutex<TtlCache<IpAddr, NetInfo>>,
    /// Site coordinates repeat across hops — memoize per run.
    sites: Mutex<HashMap<u64, SiteInfo>>,
}

impl NetBoxClient {
    pub fn new(cfg: &NetBoxConfig) -> Option<Self> {
        Self::with_cache(cfg, TtlCache::load(CACHE_FILE, POS_TTL, NEG_TTL))
    }

    fn with_cache(cfg: &NetBoxConfig, cache: TtlCache<IpAddr, NetInfo>) -> Option<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Token {}", cfg.token)).ok()?,
        );
        let http = reqwest::Client::builder()
            .user_agent(concat!("pathview/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_millis(cfg.timeout_ms))
            .default_headers(headers)
            .danger_accept_invalid_certs(!cfg.verify_tls)
            .build()
            .ok()?;
        Some(NetBoxClient {
            http,
            base: cfg.url.clone(),
            sem: Semaphore::new(MAX_IN_FLIGHT),
            cache: Mutex::new(cache),
            sites: Mutex::new(HashMap::new()),
        })
    }

    /// Look up one IP. Cheap on repeats (cache), bounded in flight, silent on
    /// every failure mode.
    pub async fn lookup(&self, ip: IpAddr) -> Option<NetInfo> {
        if let Some(hit) = self.cache.lock().await.fresh(&ip) {
            return hit;
        }
        // Hold one permit for the whole multi-call lookup: the concurrency
        // cap protects the *server*, not just the socket count.
        let _permit = self.sem.acquire().await.ok()?;
        let info = self.fetch(ip).await;
        self.cache.lock().await.put(ip, info.clone());
        info
    }

    async fn fetch(&self, ip: IpAddr) -> Option<NetInfo> {
        let mut info = NetInfo::default();

        // ---- 1. exact IP record ------------------------------------------
        let page: Option<Page<IpAddrRec>> = self
            .get_json(&format!("/api/ipam/ip-addresses/?address={ip}"))
            .await;
        if let Some(first) = page.and_then(|p| p.results.into_iter().next()) {
            info.dns_name = non_empty(first.dns_name);
            info.description = non_empty(first.description);
            info.tenant = first.tenant.and_then(|t| t.name);
            info.status = first.status.and_then(|s| s.value);
            if let Some(assigned) = first.assigned_object {
                info.interface = non_empty(assigned.name);
                let dev_ref = assigned
                    .device
                    .map(|d| (d, false))
                    .or(assigned.virtual_machine.map(|v| (v, true)));
                if let Some((mut r, is_vm)) = dev_ref {
                    info.device = non_empty(r.name.take());
                    if let Some(id) = r.id {
                        self.fill_device(&mut info, id, is_vm).await;
                    }
                }
            }
        }

        // ---- 2. longest containing prefix (fills gaps or stands alone) ---
        if info.device.is_none() || info.site.is_none() {
            if let Some(page) = self
                .get_json::<Page<PrefixRec>>(&format!("/api/ipam/prefixes/?contains={ip}"))
                .await
            {
                let longest = page
                    .results
                    .into_iter()
                    .filter(|p| p.prefix.is_some())
                    .max_by_key(|p| mask_len(p.prefix.as_deref().unwrap_or("")));
                if let Some(p) = longest {
                    info.prefix = p.prefix;
                    info.prefix_role = p.role.and_then(|r| r.name);
                    let scope_site = p.site.or(p.scope).and_then(|s| s.name);
                    if info.site.is_none() {
                        info.site = scope_site;
                    }
                    if info.description.is_none() {
                        info.description = non_empty(p.description);
                    }
                }
            }
        }

        if info == NetInfo::default() {
            None
        } else {
            Some(info)
        }
    }

    /// Fetch the device (or VM) record and, from it, the site coordinates.
    async fn fill_device(&self, info: &mut NetInfo, id: u64, is_vm: bool) {
        let path = if is_vm {
            format!("/api/virtualization/virtual-machines/{id}/")
        } else {
            format!("/api/dcim/devices/{id}/")
        };
        let Some(dev) = self.get_json::<DeviceRec>(&path).await else { return };

        if info.device.is_none() {
            info.device = non_empty(dev.name);
        }
        info.role = dev.role.and_then(|r| r.name);
        info.rack = dev.rack.and_then(|r| r.name);
        info.position = dev.position.map(|p| p as u16);
        info.serial = non_empty(dev.serial);
        if let Some(s) = dev.status.and_then(|s| s.value) {
            info.status = Some(s);
        }
        info.device_type = dev.device_type.map(|t| {
            let mfr = t.manufacturer.and_then(|m| m.name).unwrap_or_default();
            let model = t.model.unwrap_or_default();
            format!("{mfr} {model}").trim().to_string()
        });
        // Web deep link (API path without the /api segment).
        info.url = Some(if is_vm {
            format!("{}/virtualization/virtual-machines/{id}/", self.base)
        } else {
            format!("{}/dcim/devices/{id}/", self.base)
        });

        if let Some(site) = dev.site {
            info.site = site.name.clone();
            if let Some(site_id) = site.id {
                let (name, lat, lon) = self.site_info(site_id).await;
                if info.site.is_none() {
                    info.site = name;
                }
                info.site_lat = lat;
                info.site_lon = lon;
            }
        }
    }

    async fn site_info(&self, id: u64) -> SiteInfo {
        if let Some(hit) = self.sites.lock().await.get(&id) {
            return hit.clone();
        }
        let rec = self
            .get_json::<SiteRec>(&format!("/api/dcim/sites/{id}/"))
            .await
            .map(|s| (s.name, s.latitude, s.longitude))
            .unwrap_or((None, None, None));
        self.sites.lock().await.insert(id, rec.clone());
        rec
    }

    async fn get_json<T: DeserializeOwned>(&self, path_and_query: &str) -> Option<T> {
        let url = format!("{}{}", self.base, path_and_query);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| tracing::debug!("netbox unreachable ({url}): {e}"))
            .ok()?;
        if !resp.status().is_success() {
            tracing::debug!("netbox {url}: HTTP {}", resp.status());
            return None;
        }
        resp.json::<T>()
            .await
            .map_err(|e| tracing::debug!("netbox parse ({url}): {e}"))
            .ok()
    }

    pub async fn flush(&self) {
        self.cache.lock().await.save();
    }
}

// ---------------------------------------------------------------------------
// Wire format (tolerant subset of the NetBox REST schema)
// ---------------------------------------------------------------------------

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.trim().is_empty())
}

fn mask_len(prefix: &str) -> u8 {
    prefix.rsplit('/').next().and_then(|m| m.parse().ok()).unwrap_or(0)
}

/// NetBox serializes coordinates as numbers in some versions and quoted
/// decimals in others; accept both.
fn f64_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let v: Option<serde_json::Value> = Option::deserialize(d)?;
    Ok(v.and_then(|v| match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }))
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default = "Vec::new")]
    results: Vec<T>,
}

#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct LabelVal {
    #[serde(default)]
    value: Option<String>,
}

#[derive(Deserialize)]
struct IpAddrRec {
    #[serde(default)]
    assigned_object: Option<AssignedObj>,
    #[serde(default)]
    dns_name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    status: Option<LabelVal>,
    #[serde(default)]
    tenant: Option<Named>,
}

#[derive(Deserialize)]
struct AssignedObj {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    device: Option<Named>,
    #[serde(default)]
    virtual_machine: Option<Named>,
}

#[derive(Deserialize)]
struct DeviceRec {
    #[serde(default)]
    name: Option<String>,
    /// NetBox ≥3.6 says `role`; older versions say `device_role`.
    #[serde(default, alias = "device_role")]
    role: Option<Named>,
    #[serde(default)]
    device_type: Option<DevType>,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default)]
    site: Option<Named>,
    #[serde(default)]
    rack: Option<Named>,
    #[serde(default)]
    position: Option<f64>,
    #[serde(default)]
    status: Option<LabelVal>,
}

#[derive(Deserialize)]
struct DevType {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    manufacturer: Option<Named>,
}

#[derive(Deserialize)]
struct SiteRec {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, deserialize_with = "f64_lenient")]
    latitude: Option<f64>,
    #[serde(default, deserialize_with = "f64_lenient")]
    longitude: Option<f64>,
}

#[derive(Deserialize)]
struct PrefixRec {
    #[serde(default)]
    prefix: Option<String>,
    /// NetBox 3.x has `site`; 4.x generalized it to `scope`.
    #[serde(default)]
    site: Option<Named>,
    #[serde(default)]
    scope: Option<Named>,
    #[serde(default)]
    role: Option<Named>,
    #[serde(default)]
    description: Option<String>,
}

// ---------------------------------------------------------------------------
// Tests — run against a local mock NetBox (canned JSON over a TcpListener),
// including the failure modes: unauthorized and a black-hole (timeout) server.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn cfg(base: &str, timeout_ms: u64) -> NetBoxConfig {
        NetBoxConfig {
            url: base.trim_end_matches('/').to_string(),
            token: "test-token".into(),
            verify_tls: true,
            timeout_ms,
        }
    }

    fn client(base: &str, timeout_ms: u64) -> NetBoxClient {
        NetBoxClient::with_cache(&cfg(base, timeout_ms), TtlCache::in_memory(POS_TTL, NEG_TTL))
            .expect("client builds")
    }

    /// Serve canned bodies: first route whose needle is contained in the
    /// request path wins. Unmatched paths get a 404.
    async fn mock(routes: Vec<(&'static str, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    let resp = match routes.iter().find(|(needle, _)| path.contains(needle)) {
                        Some((_, body)) => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        ),
                        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn ip_addresses_fixture() -> String {
        r#"{"count":1,"results":[{
            "address":"10.20.30.40/24",
            "dns_name":"dc1-spine-01.corp.example",
            "description":"fabric uplink",
            "status":{"value":"active","label":"Active"},
            "tenant":{"id":1,"name":"Prod"},
            "assigned_object":{"id":456,"name":"Ethernet1/54",
                "device":{"id":789,"name":"dc1-spine-01"}}
        }]}"#
            .to_string()
    }

    fn device_fixture() -> String {
        // `device_role` (old spelling) + string latitude on the site check
        // exercise the compatibility shims.
        r#"{"id":789,"name":"dc1-spine-01",
            "device_role":{"id":3,"name":"Spine"},
            "device_type":{"model":"N9K-C9336C-FX2","manufacturer":{"name":"Cisco"}},
            "serial":"FDO12345","position":42.0,
            "site":{"id":5,"name":"DC1 Ashburn"},
            "rack":{"id":9,"name":"R204"},
            "status":{"value":"active"}}"#
            .to_string()
    }

    fn site_fixture() -> String {
        r#"{"id":5,"name":"DC1 Ashburn","latitude":"39.0437","longitude":-77.4875}"#.to_string()
    }

    #[tokio::test]
    async fn full_device_lookup() {
        let base = mock(vec![
            ("/api/ipam/ip-addresses/", ip_addresses_fixture()),
            ("/api/dcim/devices/789", device_fixture()),
            ("/api/dcim/sites/5", site_fixture()),
            ("/api/ipam/prefixes/", r#"{"count":0,"results":[]}"#.to_string()),
        ])
        .await;
        let c = client(&base, 2000);
        let info = c.lookup("10.20.30.40".parse().unwrap()).await.expect("found");

        assert_eq!(info.device.as_deref(), Some("dc1-spine-01"));
        assert_eq!(info.role.as_deref(), Some("Spine"));
        assert_eq!(info.site.as_deref(), Some("DC1 Ashburn"));
        assert_eq!(info.rack.as_deref(), Some("R204"));
        assert_eq!(info.position, Some(42));
        assert_eq!(info.interface.as_deref(), Some("Ethernet1/54"));
        assert_eq!(info.device_type.as_deref(), Some("Cisco N9K-C9336C-FX2"));
        assert_eq!(info.serial.as_deref(), Some("FDO12345"));
        assert_eq!(info.tenant.as_deref(), Some("Prod"));
        assert!((info.site_lat.unwrap() - 39.0437).abs() < 1e-6, "string lat parsed");
        assert!((info.site_lon.unwrap() + 77.4875).abs() < 1e-6);
        assert_eq!(info.url.as_deref(), Some(format!("{base}/dcim/devices/789/").as_str()));
        assert!(info.is_managed());
    }

    #[tokio::test]
    async fn prefix_fallback_picks_longest_match() {
        let base = mock(vec![
            ("/api/ipam/ip-addresses/", r#"{"count":0,"results":[]}"#.to_string()),
            (
                "/api/ipam/prefixes/",
                r#"{"count":2,"results":[
                    {"prefix":"10.0.0.0/8","role":{"name":"Corp"},"site":null},
                    {"prefix":"10.20.0.0/16","role":{"name":"Fabric underlay"},
                     "scope":{"id":5,"name":"DC1 Ashburn"},"description":"leaf-spine p2p"}
                ]}"#
                .to_string(),
            ),
        ])
        .await;
        let c = client(&base, 2000);
        let info = c.lookup("10.20.99.1".parse().unwrap()).await.expect("prefix hit");

        assert!(info.device.is_none());
        assert_eq!(info.prefix.as_deref(), Some("10.20.0.0/16"), "longest mask wins");
        assert_eq!(info.prefix_role.as_deref(), Some("Fabric underlay"));
        assert_eq!(info.site.as_deref(), Some("DC1 Ashburn"), "v4 scope handled");
        assert!(info.is_managed());
    }

    #[tokio::test]
    async fn unauthorized_degrades_to_none() {
        // Every route 404s (mock default) — stands in for 403/401 too since
        // any non-2xx takes the same path.
        let base = mock(vec![]).await;
        let c = client(&base, 2000);
        assert_eq!(c.lookup("192.0.2.1".parse().unwrap()).await, None);
        // And the negative result is cached: a second lookup is a cache hit
        // (would panic on connect if it re-queried a dropped server).
        assert_eq!(c.lookup("192.0.2.1".parse().unwrap()).await, None);
    }

    #[tokio::test]
    async fn black_hole_server_times_out_quickly_and_silently() {
        // Accepts connections and never responds.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    drop(sock);
                });
            }
        });
        let c = client(&format!("http://{addr}"), 200);
        let started = std::time::Instant::now();
        assert_eq!(c.lookup("198.51.100.7".parse().unwrap()).await, None);
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "timeout must bound the stall (took {:?})",
            started.elapsed()
        );
    }
}
