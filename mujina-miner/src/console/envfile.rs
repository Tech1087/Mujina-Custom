//! `mujina.env`: read it the way systemd does, and change single keys in
//! place (comments and order kept, the previous file kept as `.bak`).
//!
//! Only the keys in [`EDITABLE`] can be changed from the web UI; each takes
//! effect when Mujina restarts (the watchdog's at its next run).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use regex::Regex;
use serde_json::{Value, json};

/// What a key accepts.
pub enum Kind {
    Int {
        min: i64,
        max: i64,
    },
    Choice(&'static [&'static str]),
    Text {
        pattern: &'static str,
        hint: &'static str,
    },
}

pub struct Spec {
    pub key: &'static str,
    pub kind: Kind,
    /// Shown only when this other key is set (a feature that is on).
    pub only_with: Option<&'static str>,
    /// What an unset key means.
    pub default: &'static str,
}

/// The settings the page may change.
pub const EDITABLE: &[Spec] = &[
    // Which lanes run (Settings -> Mining source): any of pool, btc, bch.
    Spec {
        key: "MUJINA_LANES",
        kind: Kind::Text {
            pattern: r"^$|^(pool|btc|bch)(,(pool|btc|bch))*$",
            hint: "pool, btc and/or bch, comma separated; empty = every lane set up",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_DEFAULT_LANE",
        kind: Kind::Choice(&["", "pool", "btc", "bch"]),
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_COINBASE_TAG",
        kind: Kind::Text {
            pattern: r#"^[^"'\\\n]{0,60}$"#,
            hint: "up to 60 characters, no quotes; empty = none",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_WORKER_NAME",
        kind: Kind::Text {
            pattern: r"^$|^[A-Za-z0-9._-]{1,40}$",
            hint: "letters, digits, . _ -; empty = this machine's name",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_STRATUM_URL",
        kind: Kind::Text {
            pattern: r"^$|^stratum2?\+tcp://[A-Za-z0-9.\-]+:[0-9]{1,5}(/[1-9A-HJ-NP-Za-km-z]+)?$",
            hint: "stratum+tcp://host:port (V1) or stratum2+tcp://host:port/authority_key (V2)",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_STRATUM_USER",
        kind: Kind::Text {
            pattern: r#"^[^\s"'#\\]{0,200}$"#,
            hint: "your pool user or payout address, optionally .worker; no spaces",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_STRATUM_PASS",
        kind: Kind::Text {
            pattern: r#"^[^\s"'#\\]{0,200}$"#,
            hint: "no spaces or quotes (most pools take x)",
        },
        only_with: None,
        default: "x",
    },
    Spec {
        key: "MUJINA_STRATUM_COIN",
        kind: Kind::Choice(&["btc", "bch"]),
        only_with: None,
        default: "btc",
    },
    // The backup pool (pool 2), set in Settings -> Mining source.
    Spec {
        key: "MUJINA_STRATUM2_URL",
        kind: Kind::Text {
            pattern: r"^$|^stratum2?\+tcp://[A-Za-z0-9.\-]+:[0-9]{1,5}(/[1-9A-HJ-NP-Za-km-z]+)?$",
            hint: "backup pool: stratum+tcp://host:port or stratum2+tcp://host:port/authority_key; empty = none",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_STRATUM2_USER",
        kind: Kind::Text {
            pattern: r#"^[^\s"'#\\]{0,200}$"#,
            hint: "the backup pool's user or payout address; no spaces",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_STRATUM2_PASS",
        kind: Kind::Text {
            pattern: r#"^[^\s"'#\\]{0,200}$"#,
            hint: "no spaces or quotes (most pools take x)",
        },
        only_with: None,
        default: "x",
    },
    Spec {
        key: "MUJINA_STRATUM2_COIN",
        kind: Kind::Choice(&["", "btc", "bch"]),
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_FALLBACK",
        kind: Kind::Choice(&["", "on", "off"]),
        only_with: None,
        default: "on",
    },
    Spec {
        key: "MUJINA_TUNER_MODE",
        kind: Kind::Choice(&["", "hashrate", "efficiency", "off"]),
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_THERMAL_TUNE",
        kind: Kind::Choice(&["", "performance", "efficiency", "off"]),
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_THERMAL_TARGET_C",
        kind: Kind::Text {
            pattern: r"^$|^(4[5-9]|5[0-9]|6[0-6])$",
            hint: "45-66, empty = 65",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_FAN_TARGET_C",
        kind: Kind::Text {
            pattern: r"^$|^(4[0-9]|5[0-9]|6[0-9]|7[0-5])$",
            hint: "40-75, empty = per board",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_IPC_SHARES_PER_MINUTE",
        kind: Kind::Int { min: 1, max: 120 },
        only_with: None,
        default: "18",
    },
    Spec {
        key: "MUJINA_IPC_FEE_THRESHOLD",
        kind: Kind::Int {
            min: 0,
            max: 100_000_000,
        },
        only_with: None,
        default: "100",
    },
    Spec {
        key: "MUJINA_IPC_MIN_INTERVAL",
        kind: Kind::Int { min: 1, max: 600 },
        only_with: None,
        default: "5",
    },
    Spec {
        key: "MUJINA_LOG",
        kind: Kind::Choice(&["info", "debug", "warn", "error", "trace"]),
        only_with: None,
        default: "info",
    },
    Spec {
        key: "MUJINA_WATCHDOG_BOARDS",
        kind: Kind::Int { min: 0, max: 32 },
        only_with: None,
        default: "0",
    },
    Spec {
        key: "MUJINA_WATCHDOG_STALL_MIN",
        kind: Kind::Int { min: 2, max: 240 },
        only_with: None,
        default: "10",
    },
    Spec {
        key: "MUJINA_BOARD_CHAINS",
        kind: Kind::Text {
            pattern: r"^$|^[A-Za-z0-9._ -]+=(pool|btc|bch)(,\s*[A-Za-z0-9._ -]+=(pool|btc|bch))*$",
            hint: "board=lane pairs (pool, btc, bch), e.g. nerdqx-1a2b3c4d=btc,nerdqaxe-5e6f7a8b=pool",
        },
        only_with: None,
        default: "",
    },
    Spec {
        key: "MUJINA_CHAIN_FAILOVER_SECS",
        kind: Kind::Int { min: 0, max: 3600 },
        only_with: None,
        default: "120",
    },
    Spec {
        key: "MUJINA_BCH_SHARES_PER_MINUTE",
        kind: Kind::Int { min: 1, max: 120 },
        only_with: Some("MUJINA_BCH_URL"),
        default: "18",
    },
];

/// Shown read-only on the Settings page.
pub const SHOWN: &[&str] = &[
    "MUJINA_BTC_LINK",
    "MUJINA_BTC_IPC_SOCKET",
    "MUJINA_BTC_RPC_URL",
    "MUJINA_BTC_COOKIE",
    "MUJINA_BTC_ADDRESS",
    "MUJINA_BTC_CONF",
    "MUJINA_BITCOIN_CORE_VERSION",
    "MUJINA_BCH_URL",
    "MUJINA_BCH_ADDRESS",
    "MUJINA_BCH_COINBASE_TAG",
    "MUJINA_BCH_COOKIE",
    "MUJINA_BCH_DATADIR",
    "MUJINA_STATE_DIR",
    "MUJINA_API_LISTEN",
    "MUJINA_UI_LISTEN",
    "MUJINA_UI_TLS_CERT",
    "MUJINA_UI_TLS_KEY",
];

pub struct EnvFile {
    pub path: PathBuf,
    lock: Mutex<()>,
}

fn line_re() -> Regex {
    Regex::new(r"^\s*([A-Z0-9_]+)\s*=\s*(.*?)\s*$").expect("valid regex")
}

fn unquote(v: &str) -> String {
    let b = v.as_bytes();
    if b.len() >= 2 && b[0] == b[b.len() - 1] && (b[0] == b'"' || b[0] == b'\'') {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// Quote a value with whitespace so systemd and `. mujina.env` read it whole.
fn quote(v: &str) -> String {
    if v.chars().any(char::is_whitespace) {
        format!("\"{v}\"")
    } else {
        v.to_string()
    }
}

pub fn spec(key: &str) -> Option<&'static Spec> {
    EDITABLE.iter().find(|s| s.key == key)
}

/// Parse env-file text: last assignment wins, as with systemd.
pub fn parse(text: &str) -> BTreeMap<String, String> {
    let re = line_re();
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(c) = re.captures(line) {
            out.insert(c[1].to_string(), unquote(&c[2]));
        }
    }
    out
}

/// Check and normalise requested changes.
pub fn validate(updates: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, String> {
    let mut clean = BTreeMap::new();
    for (k, v) in updates {
        let s = spec(k).ok_or_else(|| format!("{k} can't be changed from the web UI"))?;
        let v = v.trim();
        let v = match &s.kind {
            Kind::Int { min, max } => {
                let n: i64 = v
                    .parse()
                    .map_err(|_| format!("{k} must be a whole number"))?;
                if !(*min..=*max).contains(&n) {
                    return Err(format!("{k} must be between {min} and {max}"));
                }
                n.to_string()
            }
            Kind::Text { pattern, hint } => {
                if !Regex::new(pattern).expect("valid regex").is_match(v) {
                    return Err(format!("{k} must look like: {hint}"));
                }
                v.to_string()
            }
            Kind::Choice(choices) => {
                if !choices.contains(&v) {
                    let list: Vec<&str> = choices
                        .iter()
                        .map(|c| if c.is_empty() { "(unset)" } else { c })
                        .collect();
                    return Err(format!("{k} must be one of: {}", list.join(", ")));
                }
                v.to_string()
            }
        };
        clean.insert(k.clone(), v);
    }
    Ok(clean)
}

/// Apply changes to env-file text: keys set in place (an empty value comments
/// the line out), missing keys appended.
pub fn apply(text: &str, updates: &BTreeMap<String, String>) -> String {
    let re = line_re();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut done = std::collections::BTreeSet::new();
    for line in lines.iter_mut() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let Some(c) = re.captures(line) else { continue };
        let key = c[1].to_string();
        if let Some(v) = updates.get(&key) {
            *line = if v.is_empty() {
                format!("#{key}=")
            } else {
                format!("{key}={}", quote(v))
            };
            done.insert(key);
        }
    }
    let missing: Vec<_> = updates
        .iter()
        .filter(|(k, v)| !done.contains(*k) && !v.is_empty())
        .collect();
    if !missing.is_empty() {
        lines.push(String::new());
        lines.push("# Set from the web UI".into());
        for (k, v) in missing {
            lines.push(format!("{k}={}", quote(v)));
        }
    }
    lines.join("\n") + "\n"
}

impl EnvFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn read(&self) -> BTreeMap<String, String> {
        parse(&std::fs::read_to_string(&self.path).unwrap_or_default())
    }

    /// A key's value, or what an unset key means.
    pub fn value(env: &BTreeMap<String, String>, key: &str) -> String {
        match env.get(key).filter(|v| !v.is_empty()) {
            Some(v) => v.clone(),
            None => spec(key).map(|s| s.default).unwrap_or("").to_string(),
        }
    }

    /// Change keys in place. The previous file is kept as `mujina.env.bak`.
    pub fn write(
        &self,
        updates: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, String> {
        let updates = validate(updates)?;
        if updates.is_empty() {
            return Ok(updates);
        }
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let text = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        let out = apply(&text, &updates);
        // Never write settings Mujina would refuse to start with (that
        // would also take this page down). A lane that can't run is fine:
        // it is reported, the others run.
        check_startable(&out)?;
        write_keep_mode(&self.path, &text, &out).map_err(|e| e.to_string())?;
        Ok(updates)
    }

    /// Write the keys a node link or pool set-up from the page decided,
    /// after its own checks. Only [`LINK_KEYS`] may be written this way.
    pub fn write_link(&self, updates: &BTreeMap<String, String>) -> Result<(), String> {
        if let Some(k) = updates.keys().find(|k| !LINK_KEYS.contains(&k.as_str())) {
            return Err(format!("{k} is not a mining-source setting"));
        }
        if let Some((k, _)) = updates.iter().find(|(_, v)| v.contains(['\n', '\r', '"'])) {
            return Err(format!("{k}: no line breaks or double quotes"));
        }
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let out = apply(&text, updates);
        check_startable(&out)?;
        write_keep_mode(&self.path, &text, &out).map_err(|e| e.to_string())
    }

    pub fn view(&self) -> Value {
        let env = self.read();
        let mut editable = serde_json::Map::new();
        let mut specs = serde_json::Map::new();
        for s in EDITABLE {
            if s.only_with
                .is_some_and(|k| env.get(k).is_none_or(|v| v.is_empty()))
            {
                continue;
            }
            editable.insert(s.key.into(), json!(Self::value(&env, s.key)));
            specs.insert(
                s.key.into(),
                match &s.kind {
                    Kind::Int { min, max } => json!({"kind": "int", "min": min, "max": max}),
                    Kind::Choice(c) => json!({"kind": "choice", "choices": c}),
                    Kind::Text { hint, .. } => json!({"kind": "text", "hint": hint}),
                },
            );
        }
        let shown: serde_json::Map<String, Value> = SHOWN
            .iter()
            .filter_map(|k| env.get(*k).map(|v| (k.to_string(), json!(v))))
            .collect();
        json!({
            "order": EDITABLE.iter().map(|s| s.key).collect::<Vec<_>>(),
            "path": self.path,
            "found": self.path.exists(),
            "editable": editable,
            "specs": specs,
            "shown": shown,
        })
    }
}

/// Keys only the mining-source set-up (finder, manual entry, pool form)
/// writes, each checked there as a whole.
pub const LINK_KEYS: &[&str] = &[
    "MUJINA_LANES",
    "MUJINA_DEFAULT_LANE",
    "MUJINA_BOARD_CHAINS",
    "MUJINA_COINBASE_TAG",
    "MUJINA_STRATUM_URL",
    "MUJINA_STRATUM_USER",
    "MUJINA_STRATUM_PASS",
    "MUJINA_STRATUM_COIN",
    "MUJINA_STRATUM2_URL",
    "MUJINA_STRATUM2_USER",
    "MUJINA_STRATUM2_PASS",
    "MUJINA_STRATUM2_COIN",
    "MUJINA_FALLBACK",
    "MUJINA_BTC_LINK",
    "MUJINA_BTC_IPC_SOCKET",
    "MUJINA_BTC_RPC_URL",
    "MUJINA_BTC_COOKIE",
    "MUJINA_BTC_RPC_USER",
    "MUJINA_BTC_RPC_PASSWORD",
    "MUJINA_BTC_ADDRESS",
    "MUJINA_BTC_COINBASE_TAG",
    "MUJINA_BTC_CONF",
    "MUJINA_BTC_DATADIR",
    "MUJINA_BITCOIN_CORE_VERSION",
    "MUJINA_BCH_URL",
    "MUJINA_BCH_COOKIE",
    "MUJINA_BCH_RPC_USER",
    "MUJINA_BCH_RPC_PASSWORD",
    "MUJINA_BCH_ADDRESS",
    "MUJINA_BCH_COINBASE_TAG",
    "MUJINA_BCH_DATADIR",
];

/// Settings Mujina could start with (the routing parses).
fn check_startable(text: &str) -> Result<(), String> {
    let settings = crate::config::Settings::from_map(parse(text));
    crate::sources::SourcesSpec::read(&settings, &crate::config::MinerSettings::default())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Replace `path` with `new`, keeping `old` as `<path>.bak` and the mode bits.
fn write_keep_mode(path: &Path, old: &str, new: &str) -> std::io::Result<()> {
    let mut bak = path.as_os_str().to_owned();
    bak.push(".bak");
    std::fs::write(&bak, old)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, new)?;
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = std::fs::set_permissions(&tmp, meta.permissions());
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn parses_like_systemd() {
        let env = parse("# c\nA=1\nB=\"two words\"\n#C=3\nA=4\n  D = x \n");
        assert_eq!(env["A"], "4");
        assert_eq!(env["B"], "two words");
        assert_eq!(env["D"], "x");
        assert!(!env.contains_key("C"));
    }

    #[test]
    fn validates_ranges_choices_and_patterns() {
        assert!(validate(&map(&[("MUJINA_IPC_MIN_INTERVAL", "0")])).is_err());
        assert_eq!(
            validate(&map(&[("MUJINA_IPC_MIN_INTERVAL", " 7 ")])).unwrap()["MUJINA_IPC_MIN_INTERVAL"],
            "7"
        );
        assert!(validate(&map(&[("MUJINA_TUNER_MODE", "turbo")])).is_err());
        assert!(validate(&map(&[("MUJINA_TUNER_MODE", "")])).is_ok());
        assert!(validate(&map(&[("MUJINA_FAN_TARGET_C", "80")])).is_err());
        assert!(validate(&map(&[("MUJINA_FAN_TARGET_C", "58")])).is_ok());
        assert!(
            validate(&map(&[(
                "MUJINA_BOARD_CHAINS",
                "nerdqx-1=btc,nerdqx-2=bch"
            )]))
            .is_ok()
        );
        assert!(validate(&map(&[("MUJINA_BOARD_CHAINS", "nerdqx-1=ltc")])).is_err());
        assert!(validate(&map(&[("MUJINA_POOL_USER", "x")])).is_err());
    }

    #[test]
    fn edits_in_place_and_appends() {
        let text = "# head\nMUJINA_LOG=info\nMUJINA_TUNER_MODE=hashrate\n";
        let out = apply(
            text,
            &map(&[
                ("MUJINA_LOG", "debug"),
                ("MUJINA_TUNER_MODE", ""),
                ("MUJINA_FAN_TARGET_C", "60"),
            ]),
        );
        assert_eq!(
            out,
            "# head\nMUJINA_LOG=debug\n#MUJINA_TUNER_MODE=\n\n# Set from the web UI\nMUJINA_FAN_TARGET_C=60\n"
        );
    }

    #[test]
    fn link_keys_are_written_and_bad_routing_is_refused() {
        let dir = std::env::temp_dir().join(format!("mujina-envfile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mujina.env");
        std::fs::write(&path, "MUJINA_LOG=info\n").unwrap();
        let f = EnvFile::new(path.clone());
        // a malformed URL never gets saved from the generic form
        assert!(
            f.write(&map(&[("MUJINA_STRATUM_URL", "http://pool:3333")]))
                .is_err()
        );
        // an unknown lane in the routing: refused, file untouched
        assert!(f.write(&map(&[("MUJINA_BOARD_CHAINS", "x=doge")])).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "MUJINA_LOG=info\n");
        // the link writer takes only mining-source keys
        assert!(f.write_link(&map(&[("MUJINA_LOG", "debug")])).is_err());
        assert!(
            f.write_link(&map(&[("MUJINA_BTC_ADDRESS", "a\"b")]))
                .is_err()
        );
        f.write_link(&map(&[
            ("MUJINA_STRATUM_URL", "stratum+tcp://pool.example:3333"),
            ("MUJINA_STRATUM_USER", "someone"),
            ("MUJINA_LANES", "pool"),
        ]))
        .unwrap();
        let env = f.read();
        assert_eq!(env["MUJINA_LANES"], "pool");
        assert_eq!(env["MUJINA_LOG"], "info");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
