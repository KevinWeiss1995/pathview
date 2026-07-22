//! Tiny TTL'd, disk-persisted lookup cache shared by the PTR and NetBox layers.
//!
//! Design: values are stored as `Option<V>` so a **negative** result (lookup
//! completed, nothing found) is cached too — with a shorter TTL than positive
//! hits. This is the anti-throttling backbone: repeat traces (and repeat hops
//! within a trace) never re-query an enterprise DNS or NetBox endpoint until
//! the entry is genuinely stale.

use std::collections::HashMap;
use std::hash::Hash;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Entry<V> {
    pub v: V,
    pub at: u64,
}

pub struct TtlCache<K: Eq + Hash, V> {
    map: HashMap<K, Entry<Option<V>>>,
    path: Option<PathBuf>,
    pos_ttl: u64,
    neg_ttl: u64,
}

impl<K, V> TtlCache<K, V>
where
    K: Eq + Hash + Clone + Serialize + DeserializeOwned,
    V: Clone + Serialize + DeserializeOwned,
{
    /// Disk-backed cache under `~/.cache/pathview/<file>`.
    pub fn load(file: &str, pos_ttl: u64, neg_ttl: u64) -> Self {
        let path = dirs::cache_dir().map(|d| d.join("pathview").join(file));
        let map = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        TtlCache { map, path, pos_ttl, neg_ttl }
    }

    /// Ephemeral cache for tests — no disk backing.
    #[cfg(test)]
    pub fn in_memory(pos_ttl: u64, neg_ttl: u64) -> Self {
        TtlCache { map: HashMap::new(), path: None, pos_ttl, neg_ttl }
    }

    /// `Some(hit)` when a fresh entry exists (hit itself may be a cached
    /// negative, i.e. `None`); outer `None` means "miss or stale — go look".
    pub fn fresh(&self, k: &K) -> Option<Option<V>> {
        let e = self.map.get(k)?;
        let ttl = if e.v.is_some() { self.pos_ttl } else { self.neg_ttl };
        if unix_now().saturating_sub(e.at) <= ttl {
            Some(e.v.clone())
        } else {
            None
        }
    }

    pub fn put(&mut self, k: K, v: Option<V>) {
        self.map.insert(k, Entry { v, at: unix_now() });
    }

    #[cfg(test)]
    pub fn put_at(&mut self, k: K, v: Option<V>, at: u64) {
        self.map.insert(k, Entry { v, at });
    }

    pub fn save(&self) {
        let Some(p) = &self.path else { return };
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(b) = serde_json::to_vec(&self.map) {
            let _ = std::fs::write(p, b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_and_negative_ttls_are_independent() {
        let mut c: TtlCache<u32, String> = TtlCache::in_memory(100, 10);
        let now = unix_now();
        c.put_at(1, Some("hit".into()), now - 50); // within pos_ttl
        c.put_at(2, Some("old".into()), now - 500); // past pos_ttl
        c.put_at(3, None, now - 5); // fresh negative
        c.put_at(4, None, now - 50); // stale negative

        assert_eq!(c.fresh(&1), Some(Some("hit".to_string())));
        assert_eq!(c.fresh(&2), None, "stale positive must re-fetch");
        assert_eq!(c.fresh(&3), Some(None), "fresh negative suppresses lookup");
        assert_eq!(c.fresh(&4), None, "stale negative re-fetches");
        assert_eq!(c.fresh(&9), None, "unknown key is a miss");
    }
}
