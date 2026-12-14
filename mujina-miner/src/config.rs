//! Persisted miner settings: the miner's name and its pool credentials.
//!
//! These are the settings a user edits from the dashboard rather than from
//! the launch script, so they must outlive the process. They live in
//! `mujina-settings.json` beside the auto-tune state file, in the directory
//! named by `MUJINA_STATE_DIR`.
//!
//! Precedence is **file over environment**. The environment variables
//! (`MUJINA_POOL_URL` and friends) remain the way to configure a daemon that
//! has never been given settings through the API; once the file exists it is
//! authoritative, because otherwise a launch script exporting the old pool
//! would silently undo what the user just saved.
//!
//! A change saved through the API is applied live (see [`crate::sources`]):
//! the pool is swapped without a restart, boards keeping the old pool's
//! work until the new one sends some.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::tracing::prelude::*;

/// Directory holding the daemon's persistent state files.
///
/// Next to the daemon by default; overridable for tests and deployments.
pub fn state_dir() -> PathBuf {
    std::env::var_os("MUJINA_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A setting from the process environment: trimmed, `None` when unset or
/// empty.
pub fn process_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The env file systemd loads Mujina's settings from (`MUJINA_ENV_FILE`,
/// set in the service unit), if any.
pub fn env_file_path() -> Option<PathBuf> {
    process_env("MUJINA_ENV_FILE").map(PathBuf::from)
}

/// Mujina's settings as they are now: read from the env file when there is
/// one (so a change saved from the web page applies without a restart; a
/// `MUJINA_*` key removed from the file counts as unset), else from the
/// process environment.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    file: Option<std::collections::BTreeMap<String, String>>,
}

impl Settings {
    pub fn now() -> Self {
        let file = env_file_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|text| crate::console::envfile::parse(&text));
        Self { file }
    }

    /// From explicit values (tests).
    pub fn from_map(map: std::collections::BTreeMap<String, String>) -> Self {
        Self { file: Some(map) }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        match &self.file {
            Some(map) if key.starts_with("MUJINA_") && key != "MUJINA_ENV_FILE" => map
                .get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    // Settings systemd doesn't take from the file.
                    matches!(
                        key,
                        "MUJINA_STATE_DIR" | "MUJINA_SIM" | "MUJINA_USB_DISABLE"
                    )
                    .then(|| process_env(key))
                    .flatten()
                }),
            _ => process_env(key),
        }
    }
}

fn settings_path() -> PathBuf {
    state_dir().join("mujina-settings.json")
}

/// Check that a pool URL is one the daemon will actually be able to dial.
///
/// Worth doing at the point of saving rather than at connect time: the
/// setting is only read at startup, so a URL that turns out to be
/// unparseable is discovered after a restart, with the miner already down
/// and no longer able to say why. Mirrors `stratum_v1::Connection::connect`
/// -- optional `stratum+tcp://` or `tcp://` scheme, then `host:port`.
pub fn validate_pool_url(url: &str) -> Result<(), &'static str> {
    // Bitcoin Core IPC (no pool): ipc:///path/to/node.sock
    if crate::job_source::bitcoin_ipc::is_ipc_url(url) {
        return crate::job_source::bitcoin_ipc::parse_ipc_url(url).map(|_| ());
    }
    // Stratum V2: stratum2+tcp://host:port/<authority_public_key>
    if crate::stratum_v2::is_sv2_url(url) {
        return crate::stratum_v2::Sv2PoolUrl::parse(url).map(|_| ());
    }
    let authority = url
        .strip_prefix("stratum+tcp://")
        .or_else(|| url.strip_prefix("tcp://"))
        .unwrap_or(url);
    // rsplit_once, not split_once: an IPv6 literal is full of colons and
    // only the last one separates the port.
    let Some((host, port)) = authority.rsplit_once(':') else {
        return Err("pool URL needs a port, e.g. stratum+tcp://pool.example.com:3333");
    };
    if port.parse::<u16>().is_err() {
        return Err("pool URL port must be a number from 0 to 65535");
    }
    check_pool_host(host)
}

/// A pool host must be a host name or an IP address. Only digits (`3333`)
/// is almost always the port typed into the host field, and digits with
/// dots must make a whole IPv4 address (`192.0.2.10`): a pool or a node on
/// another machine of the LAN can be given by its address.
pub fn check_pool_host(host: &str) -> Result<(), &'static str> {
    let host = host.trim();
    if host.is_empty() {
        return Err("pool URL has no host");
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner
            .parse::<std::net::Ipv6Addr>()
            .map(|_| ())
            .map_err(|_| "not a valid IPv6 address");
    }
    if host.contains(':') {
        return host
            .parse::<std::net::Ipv6Addr>()
            .map(|_| ())
            .map_err(|_| "not a valid host: an IPv6 address goes in [brackets]");
    }
    if host.bytes().all(|b| b.is_ascii_digit()) {
        return Err("enter the pool's host name or IP address, not the port");
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host
            .parse::<std::net::Ipv4Addr>()
            .map(|_| ())
            .map_err(|_| "not a valid IP address: four numbers from 0 to 255, e.g. 192.0.2.10");
    }
    if host.len() > 253 {
        return Err("the host name is too long");
    }
    let labels: Vec<&str> = host.trim_end_matches('.').split('.').collect();
    let label_ok = |l: &&str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !labels.iter().all(label_ok) {
        return Err("not a valid host name: letters, digits, - and dots, e.g. pool.example.com");
    }
    // The last part of a name is never only digits (that would be an
    // address with a typo, like 192.0.2.10.5).
    if labels
        .last()
        .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("not a valid IP address: four numbers from 0 to 255, e.g. 192.0.2.10");
    }
    Ok(())
}

/// Pool connection settings.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PoolSettings {
    /// Pool URL: Stratum v1 `stratum+tcp://pool.example.com:3333`,
    /// Stratum V2 `stratum2+tcp://host:port/<authority_public_key>`, or
    /// no pool at all: Bitcoin Core IPC `ipc:///path/to/node.sock`.
    pub url: String,

    /// Account or address the pool authorizes. The miner's name is appended
    /// to this to form the worker string actually sent -- see
    /// [`MinerSettings::worker_username`].
    pub user: String,

    /// Worker password. Most pools ignore it and take any value.
    pub password: String,
}

/// The full set of user-editable miner settings.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MinerSettings {
    /// Friendly name for this miner. Shown in the dashboard and appended to
    /// the pool user as the worker name, so the pool's own dashboard
    /// distinguishes this rig from others on the same account.
    ///
    /// `None` means unnamed: the pool user is sent verbatim, which is what
    /// every existing deployment already does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Pool to mine to. `None` runs the built-in dummy job source, matching
    /// the behavior of leaving `MUJINA_POOL_URL` unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<PoolSettings>,
}

impl MinerSettings {
    /// Load settings, preferring the saved file and falling back to the
    /// environment for anything it does not define.
    ///
    /// A missing file is normal (first run). An unreadable or corrupt one is
    /// reported and then ignored in favor of the environment, rather than
    /// failing startup or being silently overwritten.
    pub fn load() -> Self {
        let path = settings_path();
        let mut settings = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(settings) => settings,
                Err(e) => {
                    warn!(error = %e, path = %path.display(),
                          "Ignoring unreadable miner settings file");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        };

        if settings.pool.is_none() {
            settings.pool = Self::pool_from_env();
        }
        settings
    }

    /// Pool settings from the environment, or `None` when no pool URL is set.
    fn pool_from_env() -> Option<PoolSettings> {
        // No default user: Mujina never mines for an account nobody set.
        let url = process_env("MUJINA_POOL_URL")?;
        Some(PoolSettings {
            url,
            user: process_env("MUJINA_POOL_USER")?,
            password: process_env("MUJINA_POOL_PASS").unwrap_or_else(|| "x".to_string()),
        })
    }

    /// Persist these settings, replacing whatever was saved before.
    ///
    /// Written to a temp file and renamed over the real one so a crash
    /// mid-write cannot leave a truncated file behind.
    pub fn save(&self) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        let path = settings_path();
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// The worker string to send to the pool: the pool user with the miner's
    /// name appended as a worker suffix.
    ///
    /// An unnamed miner sends the user verbatim. This is what makes naming a
    /// miner visible on the pool side rather than only in the dashboard.
    pub fn worker_username(&self) -> Option<String> {
        let user = &self.pool.as_ref()?.user;
        Some(match self.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => format!("{user}.{name}"),
            _ => user.clone(),
        })
    }
}

/// Whether a URL names a pool Mujina can mine to (Stratum V1 or V2).
pub fn is_pool_url(url: &str) -> bool {
    ["stratum+tcp://", "stratum2+tcp://"]
        .iter()
        .any(|p| url.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(user: &str) -> Option<PoolSettings> {
        Some(PoolSettings {
            url: "stratum+tcp://pool.example.com:3333".into(),
            user: user.into(),
            password: "x".into(),
        })
    }

    #[test]
    fn unnamed_miner_sends_the_pool_user_verbatim() {
        let settings = MinerSettings {
            name: None,
            pool: pool("bc1qexample"),
        };
        assert_eq!(settings.worker_username().unwrap(), "bc1qexample");
    }

    #[test]
    fn name_is_appended_as_the_worker_suffix() {
        let settings = MinerSettings {
            name: Some("garage-rig".into()),
            pool: pool("bc1qexample"),
        };
        assert_eq!(
            settings.worker_username().unwrap(),
            "bc1qexample.garage-rig"
        );
    }

    #[test]
    fn a_blank_name_is_not_a_worker_suffix() {
        // The dashboard sends "" for a cleared field; that must behave as
        // unnamed, not append a trailing dot the pool would read as a worker
        // called "".
        let settings = MinerSettings {
            name: Some("   ".into()),
            pool: pool("bc1qexample"),
        };
        assert_eq!(settings.worker_username().unwrap(), "bc1qexample");
    }

    #[test]
    fn accepts_pool_urls_the_daemon_can_dial() {
        assert!(validate_pool_url("stratum+tcp://pool.example.com:3333").is_ok());
        assert!(validate_pool_url("tcp://pool.example.com:3333").is_ok());
        // Scheme is optional, matching Connection::connect.
        assert!(validate_pool_url("pool.example.com:3333").is_ok());
        // An IPv6 literal is all colons; only the last one is the port.
        assert!(validate_pool_url("stratum+tcp://[::1]:3333").is_ok());
    }

    #[test]
    fn rejects_pool_urls_that_would_fail_at_startup() {
        assert!(validate_pool_url("stratum+tcp://pool.example.com").is_err());
        assert!(validate_pool_url("pool.example.com:notaport").is_err());
        assert!(validate_pool_url("stratum+tcp://:3333").is_err());
        assert!(validate_pool_url("").is_err());
    }

    #[test]
    fn pool_hosts_are_names_or_addresses_never_a_port() {
        for ok in [
            "pool.example.com",
            "solo.ckpool.org",
            "poolbox",
            "192.0.2.10",
            "198.51.100.200",
            "[2001:db8::7]",
            "2001:db8::7",
            "my-pool.example",
        ] {
            assert!(check_pool_host(ok).is_ok(), "{ok}");
        }
        let err = |h: &str| check_pool_host(h).unwrap_err();
        assert!(err("3336").contains("not the port"));
        assert!(err("192.0.2.10.8").contains("four numbers"));
        assert!(err("192.0.2").contains("four numbers"));
        assert!(err("192.0.2.300").contains("four numbers"));
        assert!(err("pool..example").contains("host name"));
        assert!(err("-pool.example").contains("host name"));
        assert!(err("pool_example.com").contains("host name"));
        assert!(err("[::zz]").contains("IPv6"));
        assert!(err("").contains("no host"));
        assert!(validate_pool_url("stratum+tcp://3336:3333").is_err());
        assert!(validate_pool_url("stratum+tcp://192.0.2.18:3333").is_ok());
    }

    #[test]
    fn sv2_pool_urls() {
        let key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";
        assert!(validate_pool_url(&format!("stratum2+tcp://192.0.2.10:43333/{key}")).is_ok());
        // An SV2 URL without the authority key is refused, not treated as v1.
        assert!(validate_pool_url("stratum2+tcp://192.0.2.10:43333").is_err());
        // Above u16.
        assert!(validate_pool_url("pool.example.com:99999").is_err());
    }

    #[test]
    fn bitcoin_core_ipc_urls() {
        assert!(validate_pool_url("ipc:///var/lib/bitcoind/node.sock").is_ok());
        assert!(validate_pool_url("ipc://relative/node.sock").is_err());
        assert!(validate_pool_url("ipc://").is_err());
    }

    #[test]
    fn no_pool_means_no_worker_string() {
        let settings = MinerSettings {
            name: Some("garage-rig".into()),
            pool: None,
        };
        assert_eq!(settings.worker_username(), None);
    }
}
