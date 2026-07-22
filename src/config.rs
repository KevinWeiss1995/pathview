//! Layered configuration: defaults ← `~/.config/pathview/config.toml` ← env.
//!
//! The frictionless contract: pathview never *requires* configuration. PTR
//! lookups are on by default (system resolver); NetBox activates only when
//! both a URL and a token are discoverable. Env vars follow the conventions
//! the ecosystem already uses (`NETBOX_URL`/`NETBOX_API`, `NETBOX_TOKEN`), so
//! an engineer whose shell is already set up for pynetbox/Ansible gets
//! enrichment with zero additional steps.

use std::path::PathBuf;

use serde::Deserialize;

// ---- File format ----------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct FileConfig {
    netbox: NetBoxSection,
    dns: DnsSection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct NetBoxSection {
    url: Option<String>,
    token: Option<String>,
    verify_tls: bool,
    timeout_ms: u64,
}

impl Default for NetBoxSection {
    fn default() -> Self {
        NetBoxSection { url: None, token: None, verify_tls: true, timeout_ms: 3000 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct DnsSection {
    enabled: bool,
    timeout_ms: u64,
}

impl Default for DnsSection {
    fn default() -> Self {
        DnsSection { enabled: true, timeout_ms: 1500 }
    }
}

// ---- Resolved config ------------------------------------------------------

#[derive(Debug, Clone)]
pub struct NetBoxConfig {
    /// Base URL with any trailing `/` or `/api` normalized away.
    pub url: String,
    pub token: String,
    pub verify_tls: bool,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub netbox: Option<NetBoxConfig>,
    pub ptr_enabled: bool,
    pub ptr_timeout_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config { netbox: None, ptr_enabled: true, ptr_timeout_ms: 1500 }
    }
}

/// `~/.config/pathview/config.toml` on every platform — the XDG-style path
/// CLI tools (git, gh, …) have trained engineers to expect — honoring
/// `$XDG_CONFIG_HOME` when set. (On macOS `dirs::config_dir()` would point at
/// `~/Library/Application Support`, which nobody looks for a CLI config in.)
pub fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")));
    base.map(|d| d.join("pathview").join("config.toml"))
}

/// Load from disk + live environment.
pub fn load() -> Config {
    let file = config_path().and_then(|p| std::fs::read_to_string(p).ok());
    resolve(file.as_deref(), &|k| std::env::var(k).ok())
}

/// Pure resolution from inputs — unit-testable without touching the process
/// environment. A malformed config file is *ignored with a warning*, never
/// fatal: enrichment is an enhancement, not a prerequisite for tracing.
pub fn resolve(file_toml: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Config {
    let fc: FileConfig = file_toml
        .and_then(|s| {
            toml::from_str(s)
                .map_err(|e| tracing::warn!("config.toml ignored (parse error): {e}"))
                .ok()
        })
        .unwrap_or_default();

    let url = env("NETBOX_URL").or_else(|| env("NETBOX_API")).or(fc.netbox.url);
    let token = env("NETBOX_TOKEN").or(fc.netbox.token);
    let verify_tls = match env("NETBOX_INSECURE").as_deref() {
        Some("1") | Some("true") | Some("yes") => false,
        _ => fc.netbox.verify_tls,
    };

    let netbox = match (url, token) {
        (Some(u), Some(t)) if !u.trim().is_empty() && !t.trim().is_empty() => {
            Some(NetBoxConfig {
                url: normalize_base(&u),
                token: t,
                verify_tls,
                timeout_ms: fc.netbox.timeout_ms,
            })
        }
        _ => None,
    };

    Config {
        netbox,
        ptr_enabled: fc.dns.enabled,
        ptr_timeout_ms: fc.dns.timeout_ms,
    }
}

/// "https://nb/", "https://nb/api", "https://nb/api/" → "https://nb"
fn normalize_base(u: &str) -> String {
    let u = u.trim().trim_end_matches('/');
    let u = u.strip_suffix("/api").unwrap_or(u);
    u.trim_end_matches('/').to_string()
}

// ---- --init-config --------------------------------------------------------

const TEMPLATE: &str = r#"# pathview configuration
# NetBox enrichment activates automatically once url + token are set here
# (or via the NETBOX_URL / NETBOX_TOKEN environment variables, which win).

[netbox]
# url = "https://netbox.example.com"
# token = "0123456789abcdef0123456789abcdef01234567"
# verify_tls = true      # set false for internal CAs / self-signed certs
# timeout_ms = 3000

[dns]
# Reverse-DNS (PTR) lookups use the SYSTEM resolver, so /etc/hosts, corp DNS
# and VPN split-DNS all just work. Disable here if desired.
# enabled = true
# timeout_ms = 1500
"#;

/// Write the commented template (never overwrites). Returns (path, created).
pub fn write_template() -> anyhow::Result<(PathBuf, bool)> {
    let path = config_path().ok_or_else(|| anyhow::anyhow!("no config directory on this system"))?;
    if path.exists() {
        return Ok((path, false));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, TEMPLATE)?;
    Ok((path, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn defaults_without_file_or_env() {
        let cfg = resolve(None, &|_| None);
        assert!(cfg.netbox.is_none());
        assert!(cfg.ptr_enabled);
        assert_eq!(cfg.ptr_timeout_ms, 1500);
    }

    #[test]
    fn file_config_parses_and_normalizes_url() {
        let toml = r#"
            [netbox]
            url = "https://nb.corp.example/api/"
            token = "tok"
            verify_tls = false
            timeout_ms = 1234
            [dns]
            enabled = false
        "#;
        let cfg = resolve(Some(toml), &|_| None);
        let nb = cfg.netbox.expect("netbox configured");
        assert_eq!(nb.url, "https://nb.corp.example");
        assert_eq!(nb.token, "tok");
        assert!(!nb.verify_tls);
        assert_eq!(nb.timeout_ms, 1234);
        assert!(!cfg.ptr_enabled);
    }

    #[test]
    fn env_overrides_file() {
        let toml = r#"[netbox]
            url = "https://file.example"
            token = "filetok""#;
        let env = env_of(&[("NETBOX_URL", "https://env.example/"), ("NETBOX_TOKEN", "envtok")]);
        let cfg = resolve(Some(toml), &|k| env.get(k).cloned());
        let nb = cfg.netbox.unwrap();
        assert_eq!(nb.url, "https://env.example");
        assert_eq!(nb.token, "envtok");
    }

    #[test]
    fn env_alone_activates_netbox() {
        let env = env_of(&[("NETBOX_API", "https://nb"), ("NETBOX_TOKEN", "t"), ("NETBOX_INSECURE", "1")]);
        let cfg = resolve(None, &|k| env.get(k).cloned());
        let nb = cfg.netbox.unwrap();
        assert!(!nb.verify_tls);
    }

    #[test]
    fn url_without_token_stays_disabled() {
        let env = env_of(&[("NETBOX_URL", "https://nb")]);
        assert!(resolve(None, &|k| env.get(k).cloned()).netbox.is_none());
    }

    #[test]
    fn malformed_file_is_ignored_not_fatal() {
        let cfg = resolve(Some("this is [ not toml"), &|_| None);
        assert!(cfg.netbox.is_none());
        assert!(cfg.ptr_enabled);
    }
}
