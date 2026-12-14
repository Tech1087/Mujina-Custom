//! Linking nodes and pools from Settings → Mining source.
//!
//! - **Finder** (`GET /console/nodes/scan`): runs the node helper's
//!   read-only scan (as root through sudo when installed, else as Mujina's
//!   own user, which sees less) and lists every node it found.
//! - **Test** (`POST /console/nodes/test`): the checklist for one node and
//!   link, run as Mujina's user, so "can Mujina read the cookie" is answered
//!   by trying. Every failing line says how to fix it.
//! - **Link** (`POST /console/nodes/link`): test, then write the settings
//!   and apply them live. Refused while a blocking line fails.
//! - **Fixes** (`POST /console/nodes/fix/plan`, `.../fix/apply`): the
//!   helper shows the exact change (a diff, a command), and makes it only
//!   when the page sends back the plan's token, with the password asked
//!   again (see [`super::auth`]).
//! - **Pool** (`POST /console/pool/test`, `/console/pool/save`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::rpc::{Auth, Endpoint};
use crate::job_source::gbt::{Coin, NodePayout};
use crate::tracing::prelude::*;

const T: Duration = Duration::from_secs(15);
/// Bitcoin Core's first version with the IPC mining interface.
const CORE_IPC_MIN: u64 = 300_000;

/// Where the helper is: installed, else the copy in the source tree.
pub fn helper_path(repo: &Path) -> Option<PathBuf> {
    let installed = PathBuf::from("/usr/local/libexec/mujina/mujina-node-helper");
    if installed.exists() {
        return Some(installed);
    }
    let dev = repo.join("deploy/helper/mujina-node-helper");
    dev.exists().then_some(dev)
}

/// Run the helper: through `sudo -n` when it is installed (and sudo lets
/// Mujina's user run it), else directly (scan only works then).
pub async fn helper(repo: &Path, verb: &str, req: &Value) -> Result<Value, String> {
    let path = helper_path(repo).ok_or("the node helper is not installed")?;
    let installed = path.starts_with("/usr/local/libexec");
    let mut cmd = if installed && !verb.ends_with("_unprivileged") {
        let mut c = tokio::process::Command::new("sudo");
        c.arg("-n").arg(&path);
        c
    } else {
        tokio::process::Command::new(&path)
    };
    let verb = verb.trim_end_matches("_unprivileged");
    cmd.arg(verb)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not run the helper: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(req.to_string().as_bytes()).await;
    }
    // A node restart can take minutes.
    let out = tokio::time::timeout(Duration::from_secs(900), child.wait_with_output())
        .await
        .map_err(|_| "the helper took too long".to_string())?
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|_| {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.contains("password is required") || err.contains("a terminal is required") {
            "sudo does not let Mujina run the helper (installer's sudoers rule missing)".to_string()
        } else {
            format!("the helper failed: {err}")
        }
    })?;
    Ok(v)
}

/// The finder: what the helper found, marked with what is linked now.
pub async fn scan(repo: &Path) -> Value {
    let mut v = match helper(repo, "scan", &json!({})).await {
        Ok(v) => v,
        Err(e) => match helper(repo, "scan_unprivileged", &json!({})).await {
            Ok(mut v) => {
                v["limited"] = json!(e);
                v
            }
            Err(e2) => json!({"ok": false, "error": e2, "nodes": []}),
        },
    };
    let s = crate::config::Settings::now();
    let linked_btc = s
        .get("MUJINA_BTC_CONF")
        .or_else(|| s.get("MUJINA_BTC_DATADIR"));
    let linked_bch = s.get("MUJINA_BCH_DATADIR");
    if let Some(nodes) = v["nodes"].as_array_mut() {
        for n in nodes {
            let dir = n["datadir"].as_str().unwrap_or("").to_string();
            let conf = n["conf"].as_str().unwrap_or("").to_string();
            let is = |x: &Option<String>| x.as_deref().is_some_and(|x| x == dir || x == conf);
            n["linked"] = json!(if is(&linked_btc) {
                "btc"
            } else if is(&linked_bch) {
                "bch"
            } else {
                ""
            });
        }
    }
    v
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

/// A node to test or link: from the finder or typed in.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct NodeRequest {
    /// "btc" or "bch".
    pub lane: String,
    /// BTC: "ipc", "rpc" or "both".
    #[serde(default)]
    pub link: String,
    /// The finder's id, when the node was found here (enables fixes).
    #[serde(default)]
    pub node: String,
    /// `http://host:port`.
    #[serde(default)]
    pub rpc_url: String,
    #[serde(default)]
    pub cookie: String,
    #[serde(default)]
    pub rpc_user: String,
    #[serde(default)]
    pub rpc_password: String,
    /// BTC IPC socket path.
    #[serde(default)]
    pub ipc_socket: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub coinbase_tag: String,
    /// The node's data folder and config (for the node's page).
    #[serde(default)]
    pub datadir: String,
    #[serde(default)]
    pub conf: String,
    /// Test networks are allowed (for testing Mujina itself).
    #[serde(default)]
    pub allow_test_chain: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct Line {
    id: &'static str,
    label: &'static str,
    /// "ok", "fail", "warn" or "skip".
    state: &'static str,
    detail: String,
    /// Saving is refused while this fails.
    blocking: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<Value>,
}

impl Line {
    fn new(id: &'static str, label: &'static str) -> Self {
        Self {
            id,
            label,
            state: "skip",
            blocking: true,
            ..Default::default()
        }
    }
    fn ok(mut self, d: impl Into<String>) -> Self {
        self.state = "ok";
        self.detail = d.into();
        self
    }
    fn fail(mut self, d: impl Into<String>, fix: Value) -> Self {
        self.state = "fail";
        self.detail = d.into();
        self.fix = Some(fix);
        self
    }
    fn warn(mut self, d: impl Into<String>, fix: Value) -> Self {
        self.state = "warn";
        self.blocking = false;
        self.detail = d.into();
        self.fix = Some(fix);
        self
    }
    fn skip(mut self, d: impl Into<String>) -> Self {
        self.state = "skip";
        self.detail = d.into();
        self
    }
}

fn manual(text: impl Into<String>) -> Value {
    json!({"text": text.into()})
}

/// A node's numeric version as people write it. Bitcoin Core counts
/// major * 10000 + minor * 100 (32.1 = 320100); Bitcoin Cash Node major *
/// 1000000 + minor * 10000 + patch * 100 (29.2.0 = 29020000).
fn version_text(coin: Coin, v: u64) -> String {
    match coin {
        Coin::Btc => format!("{}.{}", v / 10_000, v / 100 % 100),
        Coin::Bch => format!("{}.{}.{}", v / 1_000_000, v / 10_000 % 100, v / 100 % 100),
    }
}

/// Whether this process can see a path: a folder on the way it may not
/// enter hides the file, which is not the same as the file not existing.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Yes,
    No,
    Hidden,
}

fn seen(path: &str) -> Seen {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Seen::Yes,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Seen::Hidden,
        Err(_) => Seen::No,
    }
}

fn helper_fix(id: &str, node: &str, text: impl Into<String>) -> Value {
    if node.is_empty() {
        json!({"text": text.into()})
    } else {
        json!({"text": text.into(), "id": id, "node": node})
    }
}

fn endpoint(r: &NodeRequest) -> Result<Endpoint, String> {
    let url = crate::job_source::gbt::parse_http_url(&r.rpc_url)
        .map_err(|e| format!("RPC address {e}"))?;
    let auth = if !r.rpc_user.trim().is_empty() {
        Auth::UserPass(r.rpc_user.trim().into(), r.rpc_password.clone())
    } else if !r.cookie.trim().is_empty() {
        Auth::Cookie(PathBuf::from(r.cookie.trim()))
    } else {
        return Err("no cookie file or user and password given".into());
    };
    Ok(Endpoint {
        url: format!("{url}/"),
        auth,
    })
}

fn is_local(url: &str) -> bool {
    let host = url
        .trim_start_matches("http://")
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or("");
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Run the checklist.
pub async fn test(r: &NodeRequest) -> Value {
    let coin = match r.lane.as_str() {
        "btc" => Coin::Btc,
        "bch" => Coin::Bch,
        _ => return json!({"ok": false, "error": "lane must be btc or bch"}),
    };
    let link = if coin == Coin::Bch {
        "rpc".to_string()
    } else {
        match r.link.as_str() {
            "ipc" | "rpc" | "both" => r.link.clone(),
            _ => return json!({"ok": false, "error": "link must be ipc, rpc or both"}),
        }
    };
    let uses_rpc = link != "ipc";
    let uses_ipc = link != "rpc";
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_default();
    let node = r.node.as_str();
    let mut lines: Vec<Line> = Vec::new();
    let mut info = json!({});

    // 1. Reachable (over RPC; for IPC only, RPC is still used to check the
    // node when it was given).
    let ep = (!r.rpc_url.trim().is_empty()).then(|| endpoint(r));
    let mut answered = false;
    let reach = Line::new("reachable", "Node answers");
    let reach = match &ep {
        None if uses_rpc => reach.fail(
            "no RPC address given",
            manual("Enter the node's RPC address, e.g. http://127.0.0.1:8332, or pick it from the finder."),
        ),
        None => reach.skip("IPC only: the node's RPC was not given, so the lines that need it are skipped"),
        Some(Err(e)) => reach.fail(e.clone(), manual("Give the cookie file (local node) or an RPC user and password (rpcauth).")),
        Some(Ok(ep)) => match ep
            .batch(
                &client,
                &[
                    ("getnetworkinfo", json!([])),
                    ("getblockchaininfo", json!([])),
                ],
                T,
            )
            .await
        {
            Ok(rep) => {
                answered = true;
                info["network"] = rep[0].clone().unwrap_or(Value::Null);
                info["chain"] = rep[1].clone().unwrap_or(Value::Null);
                reach.ok(format!("{} answers", ep.url.trim_end_matches('/')))
            }
            Err(e) => {
                let msg = e.to_string();
                let local = is_local(&r.rpc_url);
                let cookie_missing = !r.cookie.trim().is_empty() && seen(r.cookie.trim()) == Seen::No;
                let fix = if msg.contains("no RPC cookie") && cookie_missing {
                    manual("The node has written no cookie: start it (it writes the cookie when it starts), or check the cookie path.")
                } else if msg.contains("no RPC cookie") {
                    if local {
                        helper_fix(
                            "rpcauth",
                            node,
                            "Mujina's user can't read the node's cookie. Fix: give Mujina its own RPC login \
                             (an rpcauth line for user mujina in bitcoin.conf), then restart the node.",
                        )
                    } else {
                        manual("A node on another machine needs an RPC user and password (rpcauth), not a cookie.")
                    }
                } else if msg.contains("login refused") {
                    manual("The node refused the login: check the RPC user and password (or that the cookie is the node's current one).")
                } else if local {
                    helper_fix(
                        "server",
                        node,
                        "Nothing answers there: check the port (the finder reads it from bitcoin.conf) and that the node runs with server=1.",
                    )
                } else {
                    manual(format!(
                        "Nothing answers at {}: on the node's machine set rpcbind=<its LAN address> and \
                         rpcallowip=<this machine's address>, open the port in its firewall, and restart it.",
                        r.rpc_url
                    ))
                };
                reach.fail(msg, fix)
            }
        },
    };
    lines.push(reach);

    // 2. The right software.
    let agent = info["network"]["subversion"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let version = info["network"]["version"].as_u64().unwrap_or(0);
    let sw = Line::new(
        "software",
        if coin == Coin::Btc {
            "It is Bitcoin Core"
        } else {
            "It is Bitcoin Cash Node"
        },
    );
    lines.push(if !answered {
        sw.skip("needs the node to answer")
    } else if coin.agent_matches(&agent) {
        sw.ok(agent.trim_matches('/').to_string())
    } else {
        sw.fail(
            format!("the node says it is '{}'", agent.trim_matches('/')),
            manual(format!(
                "This is not {}. Link it as the other chain, or pick another node.",
                coin.node_name()
            )),
        )
    });

    // 3. Mainnet.
    let chain = info["chain"]["chain"].as_str().unwrap_or("").to_string();
    let net = Line::new("mainnet", "On mainnet");
    lines.push(if !answered {
        net.skip("needs the node to answer")
    } else if chain == "main" {
        net.ok("main")
    } else if r.allow_test_chain {
        net.warn(format!("on {chain} (allowed for testing)"), manual("Mine mainnet for real blocks."))
    } else {
        net.fail(
            format!("the node is on {chain}"),
            manual("Mujina mines mainnet. Point it at a mainnet node, or tick 'test network' to test Mujina itself."),
        )
    });

    // 4. Synced.
    let ibd = info["chain"]["initialblockdownload"]
        .as_bool()
        .unwrap_or(false);
    let synced = Line::new("synced", "Synced");
    lines.push(if !answered {
        synced.skip("needs the node to answer")
    } else if !ibd {
        synced.ok(format!(
            "at block {}",
            info["chain"]["blocks"].as_u64().unwrap_or(0)
        ))
    } else {
        synced.warn(
            format!(
                "syncing: {:.1}% ({} of {} blocks)",
                info["chain"]["verificationprogress"].as_f64().unwrap_or(0.0) * 100.0,
                info["chain"]["blocks"].as_u64().unwrap_or(0),
                info["chain"]["headers"].as_u64().unwrap_or(0)
            ),
            manual("Nothing to do: Mujina waits and starts mining when the node has caught up. Boards keep mining what they have meanwhile."),
        )
    });

    // 5. Version.
    let ver = Line::new(
        "version",
        if uses_ipc {
            "Version has IPC mining (Core 30+)"
        } else {
            "Version new enough"
        },
    );
    lines.push(if !answered {
        if uses_ipc {
            ver.skip("checked when Mujina connects over IPC (it refuses a schema it doesn't have)")
        } else {
            ver.skip("needs the node to answer")
        }
    } else if uses_ipc && version < CORE_IPC_MIN {
        ver.fail(
            format!("Bitcoin Core {}.{}", version / 10_000, version / 100 % 100),
            manual("IPC needs Bitcoin Core 30 or newer: update the node (mujinactl install-nodes), or link it over RPC."),
        )
    } else {
        ver.ok(version_text(coin, version))
    });

    // 6. IPC socket.
    if uses_ipc {
        let ipc = Line::new("ipc", "IPC socket (ipcbind=unix) usable");
        let path = r.ipc_socket.trim();
        lines.push(if path.is_empty() {
            ipc.fail(
                "no socket path",
                helper_fix(
                    "ipcbind",
                    node,
                    "Add ipcbind=unix to the node's bitcoin.conf and restart it; the socket is <datadir>/node.sock.",
                ),
            )
        } else if seen(path) == Seen::Hidden {
            ipc.fail(
                format!("Mujina's user can't reach {path}"),
                helper_fix(
                    "socket_group",
                    node,
                    "Let Mujina's user into the node's group, let the group through the data folder, and make the socket group-usable now and after each node start.",
                ),
            )
        } else if seen(path) == Seen::No {
            ipc.fail(
                format!("{path} does not exist"),
                helper_fix(
                    "ipcbind",
                    node,
                    "The node has no IPC socket: add ipcbind=unix to its bitcoin.conf and restart it (Core 30+, run as bitcoin-node or bitcoind -ipcbind=unix).",
                ),
            )
        } else {
            match tokio::time::timeout(Duration::from_secs(5), tokio::net::UnixStream::connect(path)).await {
                Ok(Ok(_)) => ipc.ok(path.to_string()),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => ipc.fail(
                    format!("Mujina's user may not use {path}"),
                    helper_fix(
                        "socket_group",
                        node,
                        "Let Mujina's user into the node's group, let the group through the data folder, and make the socket group-usable now and after each node start.",
                    ),
                ),
                Ok(Err(e)) => ipc.fail(format!("{path}: {e}"), manual("The socket is there but nothing listens: restart the node.")),
                Err(_) => ipc.fail("the socket did not answer", manual("Restart the node.")),
            }
        });
    }

    // 7. A block template comes back.
    let tpl = Line::new("template", "A block template comes back");
    lines.push(match (&ep, answered) {
        (Some(Ok(ep)), true) => {
            let params = if coin == Coin::Btc {
                json!([{"rules": ["segwit"]}])
            } else {
                json!([])
            };
            match ep.batch(&client, &[("getblocktemplate", params)], T).await {
                Ok(mut rep) => match rep.remove(0) {
                    Ok(t) => tpl.ok(format!(
                        "height {}, {} transactions",
                        t["height"].as_u64().unwrap_or(0),
                        t["transactions"].as_array().map_or(0, Vec::len)
                    )),
                    Err(e) if e.code == -10 => tpl.warn(
                        "the node is still downloading blocks",
                        manual("Wait for the sync; Mujina starts on its own."),
                    ),
                    Err(e) if e.code == -9 => tpl.warn(
                        "the node has no peers yet",
                        manual(
                            "Give it a minute; a node with listen=0 still needs outgoing peers.",
                        ),
                    ),
                    Err(e) => tpl.fail(e.to_string(), manual("Check the node's log (debug.log).")),
                },
                Err(e) => tpl.fail(e.to_string(), manual("Check the node's log (debug.log).")),
            }
        }
        _ if !uses_rpc => tpl
            .skip("IPC only: checked when Mujina connects (Core sends a template within a second)"),
        _ => tpl.skip("needs the node to answer"),
    });

    // 8. Payout address.
    let pay = Line::new("address", "Payout address is valid for this chain");
    lines.push(match NodePayout::parse(coin, &r.address) {
        Err(e) => pay.fail(e, manual(format!("Enter your own {} address. There is no default: Mujina mines nothing to a node without one.", coin.ticker()))),
        Ok(p) if !chain.is_empty() => match p.check_chain(&chain) {
            Ok(()) => pay.ok(format!("{} on {chain}", p.address)),
            Err(e) => pay.fail(e, manual("Use an address for the node's network.")),
        },
        Ok(p) => {
            if p.check_chain("main").is_ok() || r.allow_test_chain {
                pay.ok(format!("{} (the chain is checked again when Mujina connects)", p.address))
            } else {
                pay.fail("not a mainnet address", manual("Use a mainnet address."))
            }
        }
    });

    // 9. Cookie readable by Mujina's user.
    let ck = Line::new("cookie", "Mujina's user can read the cookie");
    lines.push(if !r.rpc_user.trim().is_empty() {
        ck.skip("logs in with a user and password")
    } else if r.cookie.trim().is_empty() {
        if uses_rpc {
            ck.fail("no cookie file given", manual("Pick the node from the finder, or give its .cookie path, or an RPC user and password."))
        } else {
            ck.skip("IPC needs no cookie")
        }
    } else {
        match std::fs::read_to_string(r.cookie.trim()) {
            Ok(t) if t.contains(':') => ck.ok(r.cookie.trim().to_string()),
            Ok(_) => ck.fail("the file is not a cookie", manual("Give the node's .cookie file.")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ck.fail(
                format!("{} does not exist (is the node running?)", r.cookie.trim()),
                manual("Start the node: it writes the cookie when it starts."),
            ),
            Err(_) => ck.fail(
                format!("Mujina's user may not read {}", r.cookie.trim()),
                if coin == Coin::Btc && version >= 280_000 {
                    helper_fix(
                        "cookie_group",
                        node,
                        "Share the cookie with Mujina: rpccookieperms=group in bitcoin.conf, Mujina's user into the node's group, then restart the node. (Or give Mujina its own RPC login.)",
                    )
                } else {
                    helper_fix(
                        "rpcauth",
                        node,
                        "Give Mujina its own RPC login: an rpcauth line for user mujina in bitcoin.conf, then restart the node.",
                    )
                },
            ),
        }
    });

    let ok = !lines.iter().any(|l| l.blocking && l.state == "fail");
    json!({
        "ok": ok,
        "lane": r.lane,
        "link": link,
        "lines": lines,
        "node": {
            "agent": agent.trim_matches('/'),
            "chain": chain,
            "blocks": info["chain"]["blocks"],
            "headers": info["chain"]["headers"],
            "pruned": info["chain"]["pruned"],
        },
    })
}

/// The settings a link writes.
pub fn link_settings(r: &NodeRequest, lanes_now: &[String]) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let mut lanes: Vec<String> = lanes_now.to_vec();
    if !lanes.contains(&r.lane) {
        lanes.push(r.lane.clone());
    }
    m.insert("MUJINA_LANES".into(), lanes.join(","));
    let pre = if r.lane == "btc" {
        "MUJINA_BTC"
    } else {
        "MUJINA_BCH"
    };
    let put = |m: &mut BTreeMap<String, String>, k: &str, v: &str| {
        m.insert(k.to_string(), v.trim().to_string());
    };
    if r.lane == "btc" {
        put(&mut m, "MUJINA_BTC_LINK", &r.link);
        put(
            &mut m,
            "MUJINA_BTC_IPC_SOCKET",
            if r.link == "rpc" { "" } else { &r.ipc_socket },
        );
        put(&mut m, "MUJINA_BTC_RPC_URL", &r.rpc_url);
        put(&mut m, "MUJINA_BTC_CONF", &r.conf);
        put(&mut m, "MUJINA_BTC_DATADIR", &r.datadir);
    } else {
        let url = r.rpc_url.trim().trim_start_matches("http://");
        put(&mut m, "MUJINA_BCH_URL", &format!("bch+http://{url}"));
        put(&mut m, "MUJINA_BCH_DATADIR", &r.datadir);
    }
    put(
        &mut m,
        &format!("{pre}_COOKIE"),
        if r.rpc_user.trim().is_empty() {
            &r.cookie
        } else {
            ""
        },
    );
    put(&mut m, &format!("{pre}_RPC_USER"), &r.rpc_user);
    put(
        &mut m,
        &format!("{pre}_RPC_PASSWORD"),
        if r.rpc_user.trim().is_empty() {
            ""
        } else {
            &r.rpc_password
        },
    );
    put(&mut m, &format!("{pre}_ADDRESS"), &r.address);
    put(&mut m, &format!("{pre}_COINBASE_TAG"), &r.coinbase_tag);
    m
}

/// The lanes the settings run now (MUJINA_LANES, else every lane set up).
pub fn lanes_now() -> Vec<String> {
    let s = crate::config::Settings::now();
    if let Some(v) = s.get("MUJINA_LANES") {
        return v
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
    }
    crate::sources::status().running
}

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PoolRequest {
    /// `stratum+tcp://host:port` or `stratum2+tcp://host:port/key`.
    pub url: String,
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub coin: String,
    /// 1 = the pool, 2 = the backup pool.
    #[serde(default)]
    pub slot: u8,
    /// Pool 1: mine to it now (add it to the lanes in use), or keep it as
    /// a fallback for when the nodes have no work.
    #[serde(default = "yes")]
    pub use_now: bool,
}

fn yes() -> bool {
    true
}

/// Can the pool be reached, and does a V1 pool answer `mining.subscribe`?
pub async fn test_pool(r: &PoolRequest) -> Value {
    let mut lines = vec![];
    let url = r.url.trim();
    let syntax = crate::config::validate_pool_url(url).and_then(|_| {
        if crate::stratum_v2::is_sv2_url(url) {
            crate::stratum_v2::url::Sv2PoolUrl::parse(url)
                .map(|_| ())
                .map_err(|_| "not a usable Stratum V2 URL (host:port/authority_key)")
        } else {
            Ok(())
        }
    });
    lines.push(match syntax {
        Ok(()) => json!({"id": "url", "label": "Pool address", "state": "ok", "detail": url}),
        Err(e) => json!({"id": "url", "label": "Pool address", "state": "fail", "detail": e, "blocking": true}),
    });
    lines.push(if r.user.trim().is_empty() {
        json!({"id": "user", "label": "User / payout address", "state": "fail", "blocking": true,
               "detail": "the pool needs your account or payout address", "fix": {"text": "Enter your pool user, or for solo pools your own address."}})
    } else {
        json!({"id": "user", "label": "User / payout address", "state": "ok", "detail": r.user.trim()})
    });
    if syntax.is_ok() {
        let hostport = url
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        let started = std::time::Instant::now();
        match tokio::time::timeout(Duration::from_secs(8), tokio::net::TcpStream::connect(&hostport)).await {
            Ok(Ok(mut s)) => {
                let ms = started.elapsed().as_millis();
                lines.push(json!({"id": "reach", "label": "Pool reachable", "state": "ok", "detail": format!("{hostport} in {ms} ms")}));
                if !crate::stratum_v2::is_sv2_url(url) {
                    let req = "{\"id\":1,\"method\":\"mining.subscribe\",\"params\":[\"mujina-test\"]}\n";
                    let mut buf = vec![0u8; 2048];
                    let got = async {
                        s.write_all(req.as_bytes()).await?;
                        s.read(&mut buf).await
                    };
                    lines.push(match tokio::time::timeout(Duration::from_secs(8), got).await {
                        Ok(Ok(n)) if n > 0 && String::from_utf8_lossy(&buf[..n]).contains("\"result\"") =>
                            json!({"id": "stratum", "label": "Speaks Stratum V1", "state": "ok", "detail": "answered mining.subscribe"}),
                        _ => json!({"id": "stratum", "label": "Speaks Stratum V1", "state": "fail", "blocking": true,
                                    "detail": "no Stratum answer", "fix": {"text": "Check the port (and whether the pool wants Stratum V2)."}}),
                    });
                }
            }
            Ok(Err(e)) => lines.push(json!({"id": "reach", "label": "Pool reachable", "state": "fail", "blocking": true,
                                             "detail": e.to_string(), "fix": {"text": "Check the host and port, and this machine's internet connection."}})),
            Err(_) => lines.push(json!({"id": "reach", "label": "Pool reachable", "state": "fail", "blocking": true,
                                        "detail": "no answer in 8 s", "fix": {"text": "Check the host and port, and this machine's internet connection."}})),
        }
    }
    let ok = !lines
        .iter()
        .any(|l| l["state"] == "fail" && l["blocking"].as_bool().unwrap_or(false));
    json!({"ok": ok, "lines": lines})
}

// ---------------------------------------------------------------------------
// Fix jobs (a node restart takes minutes)
// ---------------------------------------------------------------------------

static JOBS: Mutex<BTreeMap<String, Value>> = Mutex::new(BTreeMap::new());

pub fn job(id: &str) -> Option<Value> {
    JOBS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
}

/// Start a confirmed fix in the background; poll it with [`job`].
pub fn start_fix(
    repo: PathBuf,
    req: Value,
    restart: std::sync::Arc<tokio::sync::Notify>,
) -> String {
    let id = format!("{:x}", rand_u64());
    JOBS.lock().unwrap_or_else(|e| e.into_inner()).insert(
        id.clone(),
        json!({"state": "running", "started": super::now()}),
    );
    let jid = id.clone();
    tokio::spawn(async move {
        let fix = req["fix"].as_str().unwrap_or("").to_string();
        warn!(fix = %fix, node = %req["node"], "Applying a node fix (confirmed in the web UI)");
        let res = helper(&repo, "apply", &req).await;
        let v = match res {
            Ok(v) => {
                // An rpcauth fix gives Mujina its new login: store it.
                if v["ok"] == true
                    && let (Some(user), Some(pass)) =
                        (v["rpc_user"].as_str(), v["rpc_password"].as_str())
                    && let Some(lane) = req["lane"].as_str().filter(|l| *l == "btc" || *l == "bch")
                {
                    let pre = if lane == "btc" {
                        "MUJINA_BTC"
                    } else {
                        "MUJINA_BCH"
                    };
                    let mut m = BTreeMap::new();
                    m.insert(format!("{pre}_RPC_USER"), user.to_string());
                    m.insert(format!("{pre}_RPC_PASSWORD"), pass.to_string());
                    m.insert(format!("{pre}_COOKIE"), String::new());
                    if let Some(path) = crate::config::env_file_path() {
                        let _ = super::envfile::EnvFile::new(path).write_link(&m);
                    }
                }
                let mut v = v;
                if let Some(o) = v.as_object_mut() {
                    o.remove("rpc_password");
                }
                info!(fix = %fix, ok = %v["ok"], "Node fix finished");
                // Mujina's user joined the node's group: that reaches this
                // process only when it starts again (systemd brings it back).
                if v["restart_mujina"] == true && super::under_systemd() {
                    warn!("Restarting Mujina to pick up its new group (node fix)");
                    let restart = restart.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        restart.notify_one();
                    });
                }
                json!({"state": if v["ok"] == true { "done" } else { "failed" }, "result": v, "ended": super::now()})
            }
            Err(e) => {
                json!({"state": "failed", "result": {"ok": false, "error": e}, "ended": super::now()})
            }
        };
        JOBS.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(jid, v);
    });
    id
}

fn rand_u64() -> u64 {
    let mut b = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    u64::from_le_bytes(b)
}

/// A random password for an rpcauth fix (letters and digits).
pub fn random_secret() -> String {
    const A: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut b = [0u8; 32];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    b.iter().map(|x| A[*x as usize % A.len()] as char).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checklist_without_a_node_says_what_to_do() {
        let r = NodeRequest {
            lane: "btc".into(),
            link: "rpc".into(),
            rpc_url: "http://127.0.0.1:1".into(),
            cookie: "/nonexistent/.cookie".into(),
            address: "".into(),
            ..Default::default()
        };
        let v = test(&r).await;
        assert_eq!(v["ok"], false);
        let lines = v["lines"].as_array().unwrap();
        let by = |id: &str| lines.iter().find(|l| l["id"] == id).unwrap().clone();
        assert_eq!(by("reachable")["state"], "fail");
        assert!(by("reachable")["fix"]["text"].is_string());
        assert_eq!(by("address")["state"], "fail");
        assert!(
            by("address")["detail"]
                .as_str()
                .unwrap()
                .contains("no BTC payout address")
        );
        assert_eq!(by("cookie")["state"], "fail");
    }

    #[test]
    fn link_settings_for_each_lane() {
        let r = NodeRequest {
            lane: "bch".into(),
            rpc_url: "http://198.51.100.20:8432".into(),
            rpc_user: "miner".into(),
            rpc_password: "pw".into(),
            address: "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a".into(),
            ..Default::default()
        };
        let m = link_settings(&r, &["pool".into()]);
        assert_eq!(m["MUJINA_LANES"], "pool,bch");
        assert_eq!(m["MUJINA_BCH_URL"], "bch+http://198.51.100.20:8432");
        assert_eq!(m["MUJINA_BCH_COOKIE"], "");
        assert_eq!(m["MUJINA_BCH_RPC_PASSWORD"], "pw");
        let r = NodeRequest {
            lane: "btc".into(),
            link: "ipc".into(),
            ipc_socket: "/var/lib/bitcoind/node.sock".into(),
            rpc_url: "http://127.0.0.1:8332".into(),
            cookie: "/var/lib/bitcoind/.cookie".into(),
            address: "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into(),
            ..Default::default()
        };
        let m = link_settings(&r, &[]);
        assert_eq!(m["MUJINA_BTC_LINK"], "ipc");
        assert_eq!(m["MUJINA_BTC_IPC_SOCKET"], "/var/lib/bitcoind/node.sock");
        assert_eq!(m["MUJINA_BTC_COOKIE"], "/var/lib/bitcoind/.cookie");
        // The links' settings all pass the env file's link-key check.
        assert!(
            m.keys()
                .all(|k| super::super::envfile::LINK_KEYS.contains(&k.as_str()))
        );
    }

    #[test]
    fn node_versions_read_as_written() {
        assert_eq!(version_text(Coin::Btc, 320_100), "32.1");
        assert_eq!(version_text(Coin::Bch, 29_020_000), "29.2.0");
    }
}
