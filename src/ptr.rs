//! Reverse-DNS (PTR) resolution via the **system resolver**.
//!
//! Deliberate choice: `getnameinfo` (through the `dns-lookup` crate) instead
//! of a userspace DNS client. The system path honors `/etc/hosts`, nsswitch,
//! mDNS, and — critically for enterprise laptops — **VPN split-DNS**, which on
//! macOS never appears in `/etc/resolv.conf` and would be invisible to any
//! resolver library. Corp PTR zones therefore just work.
//!
//! The syscall has no timeout knob, so each lookup runs on the blocking pool
//! wrapped in a `tokio::time::timeout`; an abandoned thread costs nothing and
//! is bounded by hop count. Results (including misses) are TTL-cached on disk
//! so repeat traces never hammer the resolver.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::cache::TtlCache;

const CACHE_FILE: &str = "ptr.json";
const POS_TTL: u64 = 6 * 3600; // 6 h
const NEG_TTL: u64 = 30 * 60; // 30 min

#[derive(Clone)]
pub struct PtrResolver {
    cache: Arc<Mutex<TtlCache<IpAddr, String>>>,
    timeout: Duration,
}

impl PtrResolver {
    pub fn new(timeout_ms: u64) -> Self {
        PtrResolver {
            cache: Arc::new(Mutex::new(TtlCache::load(CACHE_FILE, POS_TTL, NEG_TTL))),
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    /// Resolve `ip` to a PTR name. Never errors — a miss is just `None`.
    pub async fn lookup(&self, ip: IpAddr) -> Option<String> {
        if let Some(hit) = self.cache.lock().await.fresh(&ip) {
            return hit;
        }

        let looked = tokio::time::timeout(
            self.timeout,
            tokio::task::spawn_blocking(move || dns_lookup::lookup_addr(&ip).ok()),
        )
        .await
        .ok() // timeout elapsed → None (the blocking thread is abandoned)
        .and_then(|join| join.ok())
        .flatten()
        // getnameinfo may return the numeric address when no PTR exists.
        .filter(|name| !name.is_empty() && name != &ip.to_string());

        self.cache.lock().await.put(ip, looked.clone());
        looked
    }

    pub async fn flush(&self) {
        self.cache.lock().await.save();
    }
}
