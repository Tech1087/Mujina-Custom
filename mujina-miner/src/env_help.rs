//! Registry of environment variables that control the daemon, plus the
//! help text shown by `mujina-minerd --help`.
//!
//! Each variable is read in its own module; this registry is the single
//! place that documents them for users. Keep it in sync when adding or
//! changing a control variable.

use std::fmt::Write;

/// Render the grouped environment-variable reference for `--help`.
pub fn help_text() -> String {
    let mut out = String::from("Configuration is read from environment variables:\n");

    for group in GROUPS {
        write!(out, "\n{}:\n", group.title).unwrap();
        for var in group.vars {
            writeln!(out, "  {}", var.name).unwrap();
            out.push_str(&wrap(var.summary, INDENT, WIDTH));
            if let Some(default) = var.default {
                writeln!(out, "{INDENT}default: {default}").unwrap();
            }
            if let Some(example) = var.example {
                writeln!(out, "{INDENT}example: {example}").unwrap();
            }
        }
    }

    out
}

/// Hanging indent applied to every line under a variable name.
const INDENT: &str = "      ";

/// Maximum rendered line width before wrapping.
const WIDTH: usize = 79;

/// Wrap `text` into `indent`-prefixed lines no wider than `width`,
/// breaking on spaces. Words longer than the available width are kept
/// whole rather than split.
fn wrap(text: &str, indent: &str, width: usize) -> String {
    let avail = width.saturating_sub(indent.len());
    let mut out = String::new();
    let mut line = String::new();

    for word in text.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + word.len() > avail {
            writeln!(out, "{indent}{line}").unwrap();
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        writeln!(out, "{indent}{line}").unwrap();
    }

    out
}

/// A titled group of related variables.
struct EnvGroup {
    title: &'static str,
    vars: &'static [EnvVar],
}

/// A single environment variable users can set to control the daemon.
struct EnvVar {
    /// Variable name, e.g. `MUJINA_POOL_URL`.
    name: &'static str,

    /// One-line explanation of what the variable does.
    summary: &'static str,

    /// Behavior when the variable is unset, when there is a meaningful
    /// fallback worth naming.
    default: Option<&'static str>,

    /// Example value, when one clarifies the expected format.
    example: Option<&'static str>,
}

const GROUPS: &[EnvGroup] = &[
    EnvGroup {
        title: "Mining source (Settings, Mining source in the web page writes these)",
        vars: &[
            EnvVar {
                name: "MUJINA_LANES",
                summary: "Lanes that run: pool, btc, bch, comma separated.",
                default: Some("every lane that is set up"),
                example: Some("pool,btc"),
            },
            EnvVar {
                name: "MUJINA_DEFAULT_LANE",
                summary: "Lane for boards with no rule in MUJINA_BOARD_CHAINS.",
                default: Some("boards spread over the running lanes"),
                example: Some("pool"),
            },
            EnvVar {
                name: "MUJINA_BOARD_CHAINS",
                summary: "Which board mines which lane, by any part of its name.",
                default: None,
                example: Some("nerdqx-1a2b=btc,nerdqaxe-3c4d=pool"),
            },
            EnvVar {
                name: "MUJINA_CHAIN_FAILOVER_SECS",
                summary: "A board whose lane has had no work this long mines the next source in the fallback chain (backup pool, another lane in use, then the lanes not in use) until its lane has work again; 0 = never.",
                default: Some("120"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_STRATUM_URL",
                summary: "The pool: Stratum V1 (stratum+tcp://host:port) or V2 (stratum2+tcp://host:port/authority_key). No TLS.",
                default: None,
                example: Some("stratum+tcp://pool.example:3333"),
            },
            EnvVar {
                name: "MUJINA_STRATUM_USER",
                summary: "Pool user or payout address, optionally .worker.",
                default: None,
                example: Some("bc1q....rig"),
            },
            EnvVar {
                name: "MUJINA_STRATUM_PASS",
                summary: "Pool password.",
                default: Some("x"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_STRATUM_COIN",
                summary: "What the pool mines (btc or bch), for the dashboard.",
                default: Some("btc"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_STRATUM2_URL",
                summary: "The backup pool (pool 2), mined while the pool has no work: Stratum V1 or V2, like MUJINA_STRATUM_URL. Started only when needed.",
                default: None,
                example: Some("stratum+tcp://backup.example.com:3333"),
            },
            EnvVar {
                name: "MUJINA_STRATUM2_USER",
                summary: "The backup pool's user or payout address.",
                default: None,
                example: None,
            },
            EnvVar {
                name: "MUJINA_STRATUM2_PASS",
                summary: "The backup pool's password.",
                default: Some("x"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_STRATUM2_COIN",
                summary: "What the backup pool mines (btc or bch).",
                default: Some("the pool's coin"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_FALLBACK",
                summary: "off: never mine to lanes that are set up but not in use (your nodes when mining to a pool, the pools when mining to your nodes). The backup pool is used either way.",
                default: Some("on"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_BTC_LINK",
                summary: "How Mujina reaches Bitcoin Core: ipc, rpc, or both (IPC first, RPC standing by).",
                default: Some("what is set below"),
                example: Some("both"),
            },
            EnvVar {
                name: "MUJINA_BTC_IPC_SOCKET",
                summary: "Bitcoin Core's IPC socket (ipcbind=unix; Core 30 or newer).",
                default: None,
                example: Some("/var/lib/bitcoind/node.sock"),
            },
            EnvVar {
                name: "MUJINA_BTC_RPC_URL",
                summary: "Bitcoin Core's RPC.",
                default: None,
                example: Some("http://127.0.0.1:8332"),
            },
            EnvVar {
                name: "MUJINA_BTC_COOKIE",
                summary: "Bitcoin Core's RPC cookie file; or MUJINA_BTC_RPC_USER and MUJINA_BTC_RPC_PASSWORD.",
                default: None,
                example: Some("/var/lib/bitcoind/.cookie"),
            },
            EnvVar {
                name: "MUJINA_BTC_ADDRESS",
                summary: "Your Bitcoin address; 100% of each block goes to it. No default: without a valid mainnet address the BTC lane does not start.",
                default: None,
                example: None,
            },
            EnvVar {
                name: "MUJINA_BCH_URL",
                summary: "Bitcoin Cash Node's RPC (this machine or another).",
                default: None,
                example: Some("bch+http://127.0.0.1:8432"),
            },
            EnvVar {
                name: "MUJINA_BCH_COOKIE",
                summary: "Bitcoin Cash Node's RPC cookie file; or MUJINA_BCH_RPC_USER and MUJINA_BCH_RPC_PASSWORD.",
                default: None,
                example: Some("/var/lib/bchn/.cookie"),
            },
            EnvVar {
                name: "MUJINA_BCH_ADDRESS",
                summary: "Your Bitcoin Cash address (CashAddr or legacy). No default: without a valid address the BCH lane does not start.",
                default: None,
                example: None,
            },
            EnvVar {
                name: "MUJINA_COINBASE_TAG",
                summary: "Text in the coinbase of blocks found on your own nodes (Sv2/<tag>//).",
                default: Some("none"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_WORKER_NAME",
                summary: "Worker name in the node lanes.",
                default: Some("this machine's name"),
                example: None,
            },
        ],
    },
    EnvGroup {
        title: "Pool (job source)",
        vars: &[
            EnvVar {
                name: "MUJINA_POOL_URL",
                summary: "Stratum v1 pool URL. Used only until a pool is saved \
                          through the API, after which mujina-settings.json in \
                          the state directory wins. When neither is set, the \
                          daemon runs a built-in dummy job source instead.",
                default: None,
                example: Some("stratum+tcp://pool.example.com:3333"),
            },
            EnvVar {
                name: "MUJINA_POOL_USER",
                summary: "Account the pool authorizes. The miner's name, if \
                          set, is appended to this as the worker suffix.",
                default: Some("mujina-testing"),
                example: Some("myworker.1"),
            },
            EnvVar {
                name: "MUJINA_POOL_PASS",
                summary: "Worker password sent to the pool.",
                default: Some("x"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_POOL_FORCED_RATE",
                summary: "Override the share target so the source receives \
                          roughly this many shares per minute regardless of \
                          pool difficulty, for testing share submission at low \
                          hashrate. Requires MUJINA_POOL_URL.",
                default: Some("18 when set to an invalid value"),
                example: None,
            },
        ],
    },
    EnvGroup {
        title: "State",
        vars: &[EnvVar {
            name: "MUJINA_STATE_DIR",
            summary: "Directory holding the daemon's persistent files: saved \
                      miner settings (mujina-settings.json) and per-board \
                      tuner state (mujina-tuner.json).",
            default: Some("the current working directory"),
            example: None,
        }],
    },
    EnvGroup {
        title: "Tuners (each board model runs its own)",
        vars: &[
            EnvVar {
                name: "MUJINA_TUNER_MODE",
                summary: "NerdQX boards only. Mode of the NerdQX tuner (the \
                          NerdQX firmware tuner: shared base clock plus per-chip \
                          trims, judged on each chip's valid and hardware-error \
                          counters) for a board it hasn't seen. 'hashrate' climbs \
                          until a temperature, fan, power or range limit stops it, \
                          'efficiency' holds the clock and walks voltage down, \
                          'off' starts boards on their manual point. Once a \
                          board's settings are saved from the web UI \
                          (mujina-tuner.json) those win.",
                default: Some("hashrate"),
                example: Some("hashrate"),
            },
            EnvVar {
                name: "MUJINA_THERMAL_TUNE",
                summary: "NerdQAxe++ boards only. Mode of the NerdQAxe++ tuner \
                          (holds a chip temperature) for a board it hasn't seen: \
                          'performance' walks the clock up to the heat limit, \
                          'efficiency' walks it down; unset or 'off' starts \
                          boards on their manual point. A board's own settings \
                          (mujina-thermal-tune.json) win once saved.",
                default: Some("off"),
                example: Some("performance"),
            },
            EnvVar {
                name: "MUJINA_THERMAL_TARGET_C",
                summary: "NerdQAxe++ boards only. The chip temperature the \
                          NerdQAxe++ tuner holds, in C (45-66).",
                default: Some("65"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_FAN_TARGET_C",
                summary: "Default temperature the firmware fan PID holds, in C \
                          (40-75), on the hotter of the hottest chip and the \
                          VR.",
                default: Some("58 (NerdQX), 55 (NerdQAxe++)"),
                example: None,
            },
        ],
    },
    EnvGroup {
        title: "API server",
        vars: &[EnvVar {
            name: "MUJINA_API_LISTEN",
            summary: "Address the REST API listens on. A bare host or IP gets the \
                      default port :7785 appended.",
            default: Some("127.0.0.1:7785"),
            example: Some("0.0.0.0:7785"),
        }],
    },
    EnvGroup {
        title: "Web UI",
        vars: &[
            EnvVar {
                name: "MUJINA_UI_LISTEN",
                summary: "Address the web UI listens on (the page, its data and the \
                          REST API). Viewing is open to your LAN; every change needs \
                          the admin password. A bare host gets :8088. 'off' turns \
                          the web UI off.",
                default: Some("0.0.0.0:8088"),
                example: Some("off"),
            },
            EnvVar {
                name: "MUJINA_UI_TLS_CERT",
                summary: "Certificate (PEM) for HTTPS; with MUJINA_UI_TLS_KEY. Unset = \
                          plain HTTP. `mujinactl https on` makes a self-signed one.",
                default: None,
                example: Some("/etc/mujina/tls/cert.pem"),
            },
            EnvVar {
                name: "MUJINA_UI_TLS_KEY",
                summary: "Private key (PEM) for MUJINA_UI_TLS_CERT.",
                default: None,
                example: Some("/etc/mujina/tls/key.pem"),
            },
            EnvVar {
                name: "MUJINA_UI_VIEW_NEEDS_LOGIN",
                summary: "1 = viewing the page needs the password too.",
                default: Some("0"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_UI_ALLOW_PUBLIC",
                summary: "1 = answer addresses outside your LAN (loopback, private, \
                          link-local and CGNAT ranges). Leave it off unless the page \
                          is behind your own proxy.",
                default: Some("0"),
                example: None,
            },
            EnvVar {
                name: "MUJINA_ENV_FILE",
                summary: "The settings file Mujina reads its mining settings from, \
                          again on every change made in the web page, and that the \
                          page's Settings edit (the service sets it).",
                default: None,
                example: Some("/etc/mujina/mujina.env"),
            },
            EnvVar {
                name: "MUJINA_UI_PRICE",
                summary: "0 = no BTC price lookup (mempool.space) until it is turned \
                          on in Settings.",
                default: Some("1"),
                example: None,
            },
        ],
    },
    EnvGroup {
        title: "Hardware",
        vars: &[EnvVar {
            name: "MUJINA_USB_DISABLE",
            summary: "Set to any value to skip USB board discovery (a run with \
                      the simulated board of a --features sim build).",
            default: Some("unset enables USB discovery"),
            example: None,
        }],
    },
    EnvGroup {
        title: "Logging",
        vars: &[
            EnvVar {
                name: "MUJINA_LOG",
                summary: "Log filter for Mujina's own modules, overriding \
                          RUST_LOG. Module names are written as the log output \
                          shows them, without a crate prefix. A bare level like \
                          'debug' applies to all of Mujina.",
                default: None,
                example: Some("asic::bm13xx=trace"),
            },
            EnvVar {
                name: "RUST_LOG",
                summary: "Log filter in tracing-subscriber EnvFilter syntax. \
                          A directive that names a crate adds to the built-in \
                          defaults; a bare level like 'debug' replaces them, \
                          as in any Rust program.",
                default: Some("warn,mujina_miner=info"),
                example: Some("nusb=debug"),
            },
        ],
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_text_wraps_within_width() {
        for line in help_text().lines() {
            assert!(
                line.len() <= WIDTH,
                "line exceeds {WIDTH} columns ({}): {line:?}",
                line.len()
            );
        }
    }

    #[test]
    fn help_text_lists_every_registered_variable() {
        let text = help_text();
        for group in GROUPS {
            assert!(
                text.contains(group.title),
                "missing group title: {}",
                group.title
            );
            for var in group.vars {
                assert!(text.contains(var.name), "missing variable: {}", var.name);
                if let Some(example) = var.example {
                    assert!(text.contains(example), "missing example for: {}", var.name);
                }
            }
        }
    }
}
