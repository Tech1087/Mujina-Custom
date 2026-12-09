//! JSON-RPC to the local nodes (Bitcoin Core, Bitcoin Cash Node),
//! batched, with cookie or rpcuser/rpcpassword login.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

/// One call's answer: the result, or the node's error.
pub type Reply = Result<Value, RpcError>;

#[derive(Clone, Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

/// Why a whole batch failed.
#[derive(Debug)]
pub enum BatchError {
    /// Could not reach or log in to the node.
    Connect(String),
    /// The node refused the whole batch (e.g. -28 while starting).
    Rpc(RpcError),
}

impl std::fmt::Display for BatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BatchError::Connect(s) => f.write_str(s),
            BatchError::Rpc(e) => write!(f, "{e}"),
        }
    }
}

impl BatchError {
    /// The node is up but still loading (block index, wallet, ...).
    pub fn starting(&self) -> bool {
        matches!(self, BatchError::Rpc(e) if e.code == -28)
    }
}

/// Where a node answers and how to log in.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub url: String,
    pub auth: Auth,
}

#[derive(Clone, Debug)]
pub enum Auth {
    /// `user:password` read from this file at every call.
    Cookie(PathBuf),
    UserPass(String, String),
}

impl Endpoint {
    fn credentials(&self) -> Result<(String, String), BatchError> {
        match &self.auth {
            Auth::UserPass(u, p) => Ok((u.clone(), p.clone())),
            Auth::Cookie(path) => {
                let read = std::fs::read_to_string(path);
                if let Err(e) = &read
                    && e.kind() == std::io::ErrorKind::PermissionDenied
                {
                    return Err(BatchError::Connect(format!(
                        "no RPC cookie: this user may not read {}",
                        path.display()
                    )));
                }
                let text = read.unwrap_or_default();
                let text = text.trim();
                match text.split_once(':') {
                    Some((u, p)) if !text.is_empty() => Ok((u.to_string(), p.to_string())),
                    _ => Err(BatchError::Connect(format!(
                        "no RPC cookie at {} (is the node running?)",
                        path.display()
                    ))),
                }
            }
        }
    }

    /// `[(method, params)]` in, one reply per call out, in order.
    pub async fn batch(
        &self,
        client: &reqwest::Client,
        calls: &[(&str, Value)],
        timeout: Duration,
    ) -> Result<Vec<Reply>, BatchError> {
        let (user, pass) = self.credentials()?;
        let body: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(i, (m, p))| json!({"jsonrpc": "1.0", "id": i, "method": m, "params": p}))
            .collect();
        let resp = client
            .post(&self.url)
            .basic_auth(user, Some(pass))
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| BatchError::Connect(short_err(&e)))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(BatchError::Connect(
                "RPC login refused (cookie changed? retrying)".into(),
            ));
        }
        let replies: Value = resp
            .json()
            .await
            .map_err(|_| BatchError::Connect(format!("RPC HTTP {status}")))?;
        if let Some(obj) = replies.as_object() {
            // the whole batch refused
            let err = obj.get("error").cloned().unwrap_or(Value::Null);
            return Err(BatchError::Rpc(rpc_error(&err)));
        }
        let mut out: Vec<Reply> = calls
            .iter()
            .map(|_| {
                Err(RpcError {
                    code: 0,
                    message: "no reply".into(),
                })
            })
            .collect();
        for rep in replies.as_array().into_iter().flatten() {
            let Some(i) = rep.get("id").and_then(Value::as_u64).map(|i| i as usize) else {
                continue;
            };
            if i >= out.len() {
                continue;
            }
            out[i] = match rep.get("error") {
                Some(e) if !e.is_null() => Err(rpc_error(e)),
                _ => Ok(rep.get("result").cloned().unwrap_or(Value::Null)),
            };
        }
        Ok(out)
    }

    /// One call.
    pub async fn call(
        &self,
        client: &reqwest::Client,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        match self.batch(client, &[(method, params)], timeout).await {
            Ok(mut v) => v.remove(0).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn rpc_error(e: &Value) -> RpcError {
    RpcError {
        code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
        message: e
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("RPC error")
            .to_string(),
    }
}

/// A reqwest error without the URL repeated three times.
pub fn short_err(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "connection refused (is the node running?)".into()
    } else {
        let mut s = e.to_string();
        if let Some(src) = std::error::Error::source(e) {
            s = format!("{s}: {src}");
        }
        s
    }
}

/// The answer, or `Null` for an error.
pub fn ok(r: &Reply) -> Value {
    r.as_ref().cloned().unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
//  bitcoin.conf
// ---------------------------------------------------------------------------

const SECRET: &[&str] = &["rpcpassword", "rpcauth", "rpcuser"];

/// Where Bitcoin Core lives and how to log in, from its `bitcoin.conf`.
#[derive(Clone, Debug)]
pub struct CoreConf {
    pub datadir: PathBuf,
    pub conf_path: PathBuf,
    pub chain: String,
    pub netdir: PathBuf,
    pub values: BTreeMap<String, String>,
    pub endpoint: Endpoint,
    pub debug_log: PathBuf,
}

fn net_dir(chain: &str) -> &'static str {
    match chain {
        "test" => "testnet3",
        "testnet4" => "testnet4",
        "signet" => "signet",
        "regtest" => "regtest",
        _ => "",
    }
}

fn net_port(chain: &str) -> u16 {
    match chain {
        "test" => 18332,
        "testnet4" => 48332,
        "signet" => 38332,
        "regtest" => 18443,
        _ => 8332,
    }
}

/// `key=value` lines of a node config, with `[section]`s: (top, sections).
pub fn parse_conf(
    text: &str,
) -> (
    BTreeMap<String, String>,
    BTreeMap<String, BTreeMap<String, String>>,
) {
    let mut top = BTreeMap::new();
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut section: Option<String> = None;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim().to_string();
            sections.entry(name.clone()).or_default();
            section = Some(name);
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim().to_string(), v.trim().to_string());
        match &section {
            Some(s) => {
                sections.entry(s.clone()).or_default().insert(k, v);
            }
            None => {
                top.insert(k, v);
            }
        }
    }
    (top, sections)
}

/// A node config without its passwords.
pub fn public_conf(values: &BTreeMap<String, String>) -> Value {
    values
        .iter()
        .filter(|(k, _)| !SECRET.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

impl CoreConf {
    /// Bitcoin Core as linked in Settings → Mining source: its config file
    /// (`MUJINA_BTC_CONF`) or data folder (`MUJINA_BTC_DATADIR`), and its
    /// RPC (`MUJINA_BTC_RPC_URL` with `MUJINA_BTC_COOKIE` or
    /// `MUJINA_BTC_RPC_USER` / `_PASSWORD`). `None` when no Core is linked.
    pub fn load() -> Option<Self> {
        Self::from_settings(&crate::config::Settings::now())
    }

    pub fn from_settings(settings: &crate::config::Settings) -> Option<Self> {
        let get = |k: &str| settings.get(k);
        let conf_path = get("MUJINA_BTC_CONF").map(PathBuf::from);
        let datadir = get("MUJINA_BTC_DATADIR").map(PathBuf::from).or_else(|| {
            conf_path
                .as_ref()
                .and_then(|c| c.parent().map(PathBuf::from))
        });
        let rpc_url = get("MUJINA_BTC_RPC_URL");
        if datadir.is_none() && rpc_url.is_none() {
            return None;
        }
        let datadir = datadir.unwrap_or_default();
        let conf_path = conf_path.unwrap_or_else(|| datadir.join("bitcoin.conf"));
        let (top, sections) = parse_conf(&std::fs::read_to_string(&conf_path).unwrap_or_default());
        let flag = |k: &str| top.get(k).is_some_and(|v| v == "1");
        let chain = top.get("chain").cloned().unwrap_or_else(|| {
            if flag("regtest") {
                "regtest"
            } else if flag("testnet4") {
                "testnet4"
            } else if flag("testnet") {
                "test"
            } else if flag("signet") {
                "signet"
            } else {
                "main"
            }
            .to_string()
        });
        let mut values = top.clone();
        if let Some(s) = sections.get(&chain) {
            values.extend(s.clone());
        }
        let netdir = match net_dir(&chain) {
            "" => datadir.clone(),
            d => datadir.join(d),
        };
        let url = rpc_url
            .map(|u| format!("{}/", u.trim_end_matches('/')))
            .unwrap_or_else(|| {
                let port: u16 = values
                    .get("rpcport")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(net_port(&chain));
                format!("http://127.0.0.1:{port}/")
            });
        let auth =
            match (get("MUJINA_BTC_RPC_USER"), get("MUJINA_BTC_RPC_PASSWORD")) {
                (Some(u), Some(p)) => Auth::UserPass(u, p),
                _ => Auth::Cookie(get("MUJINA_BTC_COOKIE").map(PathBuf::from).unwrap_or_else(
                    || {
                        values
                            .get("rpccookiefile")
                            .map(|c| rel(&netdir, c))
                            .unwrap_or_else(|| netdir.join(".cookie"))
                    },
                )),
            };
        let debug_log = values
            .get("debuglogfile")
            .map(|p| rel(&netdir, p))
            .unwrap_or_else(|| netdir.join("debug.log"));
        Some(Self {
            datadir,
            conf_path,
            chain,
            netdir,
            values,
            endpoint: Endpoint { url, auth },
            debug_log,
        })
    }

    pub fn cookie_hint(&self) -> String {
        match &self.endpoint.auth {
            Auth::Cookie(p) => p.display().to_string(),
            Auth::UserPass(..) => "rpcuser".into(),
        }
    }
}

fn rel(base: &Path, p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    if p.is_absolute() { p } else { base.join(p) }
}

/// A side node (BCHN) from its `MUJINA_*_URL` and cookie or login.
pub fn side_endpoint(url: &str, auth: Auth) -> Endpoint {
    Endpoint {
        url: format!("{}/", url.trim_end_matches('/')),
        auth,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf_sections_override_top() {
        let (top, s) = parse_conf("chain=test # c\nrpcport=1\n[test]\nrpcport=2\n[main]\nx=y\n");
        assert_eq!(top["chain"], "test");
        assert_eq!(top["rpcport"], "1");
        assert_eq!(s["test"]["rpcport"], "2");
        assert_eq!(s["main"]["x"], "y");
    }

    #[test]
    fn public_conf_hides_secrets() {
        let mut m = BTreeMap::new();
        m.insert("rpcpassword".to_string(), "x".to_string());
        m.insert("dbcache".to_string(), "4000".to_string());
        assert_eq!(public_conf(&m), json!({"dbcache": "4000"}));
    }
}
