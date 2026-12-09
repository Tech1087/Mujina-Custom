//! The nodes this machine mines to: Bitcoin Core, and when it is on,
//! Bitcoin Cash Node. Each is
//! polled over its own RPC: sync progress and an ETA, traffic, peers,
//! mempool, fee estimates, recent blocks with who mined them, the retarget
//! epoch, the halving and (Core) the next-block template.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::now;
use super::rpc::{BatchError, CoreConf, Endpoint, ok, public_conf, side_endpoint};

const T: Duration = Duration::from_secs(20);

/// Tags pools write into their coinbase. First match wins, so specific tags
/// come before ones that could appear inside other tags.
const POOL_TAGS: &[(&str, &str)] = &[
    ("foundry usa", "Foundry USA"),
    ("mined by antpool", "AntPool"),
    ("antpool", "AntPool"),
    ("f2pool", "F2Pool"),
    ("七彩神仙鱼", "F2Pool"),
    ("viabtc", "ViaBTC"),
    ("spiderpool", "SpiderPool"),
    ("mara made in usa", "MARA Pool"),
    ("marapool", "MARA Pool"),
    ("mara pool", "MARA Pool"),
    ("binance", "Binance Pool"),
    ("/slush/", "Braiins Pool"),
    ("braiins", "Braiins Pool"),
    ("luxor", "Luxor"),
    ("secpool", "SECPOOL"),
    ("sbicrypto", "SBI Crypto"),
    ("sbi crypto", "SBI Crypto"),
    ("btc.com", "BTC.com"),
    ("poolin", "Poolin"),
    ("whitepool", "WhitePool"),
    ("ultimuspool", "ULTIMUSPOOL"),
    ("emcd", "EMCD"),
    ("bitfufu", "BitFuFu"),
    ("nicehash", "NiceHash"),
    ("kucoin", "KuCoin Pool"),
    ("miningsquared", "Mining Squared"),
    ("bsquared", "Mining Squared"),
    ("innopolis", "Innopolis Tech"),
    ("1thash", "1THash"),
    ("pega", "Pega Pool"),
    ("lubian", "Lubian.com"),
    ("bitdeer", "Bitdeer"),
    ("huobi", "Huobi Pool"),
    ("okex", "OKX"),
    ("okpool", "OKX"),
    ("rawpool", "Rawpool"),
    ("ckpool", "Solo CK"),
    ("public-pool", "Public Pool"),
    ("parasite", "Parasite"),
    ("datum", "DATUM"),
    ("ocean.xyz", "OCEAN"),
    ("ocean", "OCEAN"),
    ("carbon", "Carbon Negative"),
    ("gdpool", "GDPool"),
    ("est3lar", "Est3lar"),
    ("neopool", "NeoPool"),
    ("solo.ckpool", "Solo CK"),
];

/// The readable words of a coinbase scriptSig.
pub fn coinbase_tag_text(hex_script: &str) -> String {
    let Ok(raw) = hex::decode(hex_script) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&raw);
    let re = Regex::new(r"[\w\s./:\-@#&+!|七彩神仙鱼]{4,}").expect("valid regex");
    re.find_iter(&text)
        .map(|m| m.as_str())
        .filter(|r| r.chars().filter(|c| c.is_alphabetic()).count() >= 3)
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Who mined a block, from its coinbase words. `own_tag` is this miner's.
pub fn identify_pool(tag_text: &str, own_tag: &str) -> String {
    let low = tag_text.to_lowercase();
    let own: String = own_tag
        .chars()
        .filter(|c| c.is_alphanumeric() || "_-./ ".contains(*c))
        .collect::<String>()
        .trim()
        .to_lowercase();
    if own.chars().count() >= 4 && low.contains(&own) {
        return "You".into();
    }
    for (needle, name) in POOL_TAGS {
        if low.contains(needle) {
            return (*name).into();
        }
    }
    let words = tag_text.trim();
    if words.chars().count() > 19 {
        format!("{}…", words.chars().take(18).collect::<String>())
    } else if words.is_empty() {
        "Unknown".into()
    } else {
        words.into()
    }
}

const BTC_STATS: &[&str] = &[
    "avgfeerate",
    "feerate_percentiles",
    "maxfeerate",
    "minfeerate",
    "subsidy",
    "totalfee",
    "txs",
    "total_weight",
    "total_size",
    "time",
    "height",
    "medianfee",
];
/// Bitcoin Cash Node knows no weight or fee-rate percentiles.
const BCH_STATS: &[&str] = &[
    "avgfeerate",
    "maxfeerate",
    "minfeerate",
    "subsidy",
    "totalfee",
    "txs",
    "total_size",
    "time",
    "height",
    "medianfee",
];

/// One recent block for the Blocks strip: who mined it, size, fees.
async fn block_summary(
    client: &reqwest::Client,
    ep: &Endpoint,
    hash: &str,
    height: u64,
    own_tag: &str,
    fields: &[&str],
) -> Value {
    let res = ep
        .batch(
            client,
            &[
                ("getblockheader", json!([hash])),
                ("getblockstats", json!([hash, fields])),
                ("getblock", json!([hash, 1])),
            ],
            T,
        )
        .await
        .unwrap_or_default();
    let get = |i: usize| res.get(i).map(ok).unwrap_or(Value::Null);
    let (hdr, stats, blk) = (get(0), get(1), get(2));
    let mut tag = String::new();
    let mut pool = "Unknown".to_string();
    let mut payout = Value::Null;
    if let Some(cb_txid) = blk["tx"].get(0).and_then(Value::as_str) {
        let cb = ep
            .call(client, "getrawtransaction", json!([cb_txid, 1, hash]), T)
            .await
            .unwrap_or(Value::Null);
        tag = coinbase_tag_text(cb["vin"][0]["coinbase"].as_str().unwrap_or(""));
        pool = identify_pool(&tag, own_tag);
        for o in cb["vout"].as_array().into_iter().flatten() {
            let spk = &o["scriptPubKey"];
            let addr = spk["address"]
                .as_str()
                .or_else(|| spk["addresses"][0].as_str());
            if let Some(a) = addr
                && o["value"].as_f64().unwrap_or(0.0) > 0.0
            {
                payout = json!(a);
                break;
            }
        }
    }
    let pct = stats["feerate_percentiles"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let or = |a: &Value, b: &Value| if a.is_null() { b.clone() } else { a.clone() };
    json!({
        "hash": hash, "height": height,
        "time": or(&hdr["time"], &stats["time"]),
        "txs": or(&stats["txs"], &hdr["nTx"]),
        "pool": pool, "tag": tag.chars().take(80).collect::<String>(), "payout": payout,
        "weight": or(&stats["total_weight"], &blk["weight"]),
        "size": or(&stats["total_size"], &blk["size"]),
        "fees_sat": stats["totalfee"], "subsidy_sat": stats["subsidy"],
        "fee_lo": pct.first().cloned().unwrap_or_else(|| stats["minfeerate"].clone()),
        "fee_hi": pct.last().cloned().unwrap_or_else(|| stats["maxfeerate"].clone()),
        "fee_median": pct.get(2).cloned().unwrap_or_else(|| stats["medianfee"].clone()),
        "fee_avg": stats["avgfeerate"], "difficulty": hdr["difficulty"],
        "version": hdr["version"],
        "pruned": stats.is_null(),
    })
}

/// Sync speed and ETA from the last 15 minutes of progress.
#[derive(Default)]
struct SyncTrack {
    points: VecDeque<(f64, f64, f64)>,
}

impl SyncTrack {
    fn update(&mut self, t: f64, bc: &Value) -> Value {
        let blocks = bc["blocks"].as_f64().unwrap_or(0.0);
        let progress = bc["verificationprogress"].as_f64().unwrap_or(0.0);
        self.points.push_back((t, blocks, progress));
        while self.points.front().is_some_and(|p| t - p.0 > 900.0) {
            self.points.pop_front();
        }
        let mut out = json!({"ibd": bc["initialblockdownload"], "blocks_per_s": null, "eta_s": null, "progress_per_h": null});
        if self.points.len() >= 3 {
            let (t0, b0, p0) = self.points[0];
            let span = t - t0;
            if span >= 30.0 {
                out["blocks_per_s"] = json!((blocks - b0) / span);
                let dp = progress - p0;
                if dp > 0.0 {
                    out["progress_per_h"] = json!(dp / span * 3600.0);
                    out["eta_s"] = json!((1.0 - progress) / (dp / span));
                }
            }
        }
        out
    }
}

/// Shortest span a traffic rate is taken over, seconds.
const TRAFFIC_WINDOW_S: f64 = 30.0;

/// Traffic rates from `getnettotals`.
#[derive(Default)]
struct Traffic {
    prev: Option<(f64, f64, f64)>,
    rates: (Option<f64>, Option<f64>),
}

impl Traffic {
    fn update(&mut self, t: f64, nt: &Value) -> Value {
        let cur = (
            nt["timemillis"].as_f64().map(|m| m / 1000.0).unwrap_or(t),
            nt["totalbytesrecv"].as_f64().unwrap_or(0.0),
            nt["totalbytessent"].as_f64().unwrap_or(0.0),
        );
        // Rates over at least 30 s: a quiet node (BCH) moves only a few
        // packets between two polls, and a 5 s rate reads 0 most of the time.
        match self.prev {
            Some(p) if cur.0 - p.0 >= TRAFFIC_WINDOW_S => {
                let dt = cur.0 - p.0;
                self.rates = (
                    Some(((cur.1 - p.1) / dt).max(0.0)),
                    Some(((cur.2 - p.2) / dt).max(0.0)),
                );
                self.prev = Some(cur);
            }
            // a restarted node's counters start over
            Some(p) if cur.1 < p.1 || cur.2 < p.2 || cur.0 < p.0 => self.prev = Some(cur),
            Some(_) => {}
            None => self.prev = Some(cur),
        }
        let mut v = nt.clone();
        v["recv_bps"] = json!(self.rates.0);
        v["sent_bps"] = json!(self.rates.1);
        v
    }
}

fn pick(v: &Value, keys: &[&str]) -> Value {
    keys.iter()
        .map(|k| (k.to_string(), v.get(*k).cloned().unwrap_or(Value::Null)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn down(ep_url: &str, e: &BatchError) -> Value {
    json!({"up": false, "starting": e.starting(), "error": e.to_string(), "rpc": ep_url})
}

// ---------------------------------------------------------------------------
//  Bitcoin Core
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct CorePoller {
    sync: SyncTrack,
    traffic: Traffic,
    blocks_cache: HashMap<String, Value>,
    recent: Vec<Value>,
    recent_tip: Option<String>,
    recent_at: f64,
    epoch: Value,
    tpl: Value,
    tpl_at: f64,
    fees: Value,
    fees_at: f64,
    slow_at: f64,
    peers_at: f64,
    peers: Value,
    banned: Value,
    chaintips: Value,
    indexes: Value,
    deployments: Value,
    deploy_tip: Option<String>,
    pub conf: Option<CoreConf>,
}

pub fn halving(height: u64, interval: u64) -> Value {
    halving_with(height, interval, 50 * 100_000_000, 600)
}

/// The next halving for a chain that starts at `initial_sat` per block and
/// halves every `interval` blocks, blocks `spacing_s` apart.
pub fn halving_with(height: u64, interval: u64, initial_sat: u64, spacing_s: u64) -> Value {
    let next = ((height + 1) / interval + 1) * interval;
    let era = (height + 1) / interval;
    let sub: u64 = if era < 64 { initial_sat >> era } else { 0 };
    json!({"next_height": next, "blocks_left": next - height, "eta_s": (next - height) * spacing_s,
           "subsidy_sat": sub, "next_subsidy_sat": sub >> 1, "epoch": era, "interval": interval})
}

/// Average block time over the last `n` blocks (and the target), from the
/// tip's time and the header `n` blocks back.
async fn block_time(
    client: &reqwest::Client,
    ep: &Endpoint,
    height: u64,
    tip_time: Option<f64>,
    difficulty: Option<f64>,
    n: u64,
    target_s: u64,
) -> Value {
    let n = n.min(height);
    let mut out = json!({"blocks": n, "target_s": target_s});
    if n > 0
        && let Some(tip_time) = tip_time
        && let Ok(bh) = ep
            .call(client, "getblockhash", json!([height - n]), T)
            .await
        && let Ok(hdr) = ep.call(client, "getblockheader", json!([bh]), T).await
        && let Some(t0) = hdr["time"].as_f64()
        && tip_time > t0
    {
        out["avg_s"] = json!((tip_time - t0) / n as f64);
        // BCH retargets every block (ASERT): the change over the same span
        if let (Some(now), Some(then)) = (difficulty, hdr["difficulty"].as_f64())
            && then > 0.0
        {
            out["difficulty_change_pct"] = json!((now / then - 1.0) * 100.0);
        }
    }
    out
}

impl CorePoller {
    pub async fn poll(&mut self, client: &reqwest::Client, own_tag: &str) -> Value {
        let Some(conf) = CoreConf::load() else {
            self.conf = None;
            return json!({"up": false, "linked": false, "error": "no Bitcoin Core linked (Settings → Mining source)"});
        };
        let ep = conf.endpoint.clone();
        let t = now();
        let res = match ep
            .batch(
                client,
                &[
                    ("getblockchaininfo", json!([])),
                    ("getnetworkinfo", json!([])),
                    ("getmempoolinfo", json!([])),
                    ("getmininginfo", json!([])),
                    ("getnettotals", json!([])),
                    ("uptime", json!([])),
                ],
                T,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let mut v = down(&ep.url, &e);
                v["chain"] = json!(conf.chain);
                v["cookie"] = json!(conf.cookie_hint());
                self.conf = Some(conf);
                return v;
            }
        };
        let r = |i: usize| ok(&res[i]);
        let bc = r(0);
        if bc.is_null() {
            self.conf = Some(conf);
            return json!({"up": false, "error": "getblockchaininfo failed", "chain": "?"});
        }
        let mut core = json!({
            "up": true, "chain": bc["chain"], "rpc": ep.url, "polled_at": t,
            "blockchain": bc, "network": r(1), "mempool": r(2), "mining": r(3),
            "uptime_s": r(5), "datadir": conf.datadir, "conf_path": conf.conf_path,
            "conf": public_conf(&conf.values),
        });
        core["sync"] = self.sync.update(t, &bc);
        if !r(4).is_null() {
            core["traffic"] = self.traffic.update(t, &r(4));
        }

        // Peers every 10 s.
        if t - self.peers_at >= 10.0 || self.peers.is_null() {
            if let Ok(res) = ep
                .batch(
                    client,
                    &[("getpeerinfo", json!([])), ("listbanned", json!([]))],
                    T,
                )
                .await
            {
                const KEEP: &[&str] = &[
                    "id",
                    "addr",
                    "network",
                    "connection_type",
                    "subver",
                    "version",
                    "inbound",
                    "pingtime",
                    "minping",
                    "synced_blocks",
                    "synced_headers",
                    "startingheight",
                    "bytessent",
                    "bytesrecv",
                    "conntime",
                    "servicesnames",
                    "transport_protocol_type",
                    "relaytxes",
                    "bip152_hb_to",
                    "bip152_hb_from",
                    "last_block",
                    "last_transaction",
                    "presynced_headers",
                ];
                self.peers = ok(&res[0])
                    .as_array()
                    .map(|a| a.iter().map(|p| pick(p, KEEP)).collect::<Vec<_>>())
                    .map(Value::from)
                    .unwrap_or(json!([]));
                self.banned = json!(ok(&res[1]).as_array().map(Vec::len));
            }
            self.peers_at = t;
        }
        core["peers"] = self.peers.clone();
        core["banned"] = self.banned.clone();

        let ibd = bc["initialblockdownload"].as_bool().unwrap_or(false);
        let height = bc["blocks"].as_u64().unwrap_or(0);
        let tip = bc["bestblockhash"].as_str().map(str::to_string);

        // Fee estimates every 30 s (none during sync).
        if t - self.fees_at >= 30.0 {
            self.fees_at = t;
            self.fees = Value::Null;
            if !ibd {
                let targets = [1, 3, 6, 144];
                let calls: Vec<(&str, Value)> = targets
                    .iter()
                    .map(|n| ("estimatesmartfee", json!([n])))
                    .collect();
                if let Ok(res) = ep.batch(client, &calls, T).await {
                    let mut fees = serde_json::Map::new();
                    for (n, r) in targets.iter().zip(res.iter()) {
                        fees.insert(
                            n.to_string(),
                            json!(ok(r)["feerate"].as_f64().map(|f| f * 1e5)),
                        );
                    }
                    self.fees = fees.into();
                }
            }
        }
        core["fees"] = self.fees.clone();

        // Recent blocks and the retarget epoch, on a new tip (at most once a
        // minute while syncing).
        if tip != self.recent_tip && (!ibd || t - self.recent_at >= 60.0) {
            self.recent_tip = tip.clone();
            self.recent_at = t;
            self.recent = recent_blocks(
                client,
                &ep,
                height,
                8,
                &mut self.blocks_cache,
                own_tag,
                BTC_STATS,
            )
            .await;
            self.epoch = epoch(client, &ep, height, bc["time"].as_f64()).await;
        }
        core["recent_blocks"] = json!(self.recent);
        core["epoch"] = self.epoch.clone();
        let interval = if bc["chain"] == "regtest" {
            150
        } else {
            210_000
        };
        core["halving"] = halving(height, interval);

        // Next-block template every 30 s once synced.
        let stale_tpl = self.tpl["height"].as_u64() != Some(height + 1);
        if !ibd && (t - self.tpl_at >= 30.0 || stale_tpl) {
            self.tpl_at = t;
            self.tpl = template(client, &ep).await;
        }
        if ibd {
            self.tpl = Value::Null;
        }
        core["template"] = self.tpl.clone();

        // Slow things every minute; deployments on a new tip.
        if t - self.slow_at >= 60.0 {
            self.slow_at = t;
            if let Ok(res) = ep
                .batch(
                    client,
                    &[
                        ("getchaintips", json!([])),
                        ("getindexinfo", json!([])),
                        ("getrpcinfo", json!([])),
                    ],
                    T,
                )
                .await
            {
                self.chaintips = ok(&res[0]);
                self.indexes = ok(&res[1]);
            }
        }
        if tip != self.deploy_tip
            && let Ok(dep) = ep.call(client, "getdeploymentinfo", json!([]), T).await
        {
            self.deployments = dep["deployments"].clone();
            self.deploy_tip = tip;
        }
        let tips = self.chaintips.as_array().cloned().unwrap_or_default();
        let forks: Vec<Value> = tips
            .iter()
            .filter(|x| x["status"] != "active")
            .take(6)
            .cloned()
            .collect();
        core["chaintips"] = json!({"total": tips.len(), "forks": forks});
        core["indexes"] = self.indexes.clone();
        core["deployments"] = self.deployments.clone();
        self.conf = Some(conf);
        core
    }
}

async fn recent_blocks(
    client: &reqwest::Client,
    ep: &Endpoint,
    height: u64,
    count: u64,
    cache: &mut HashMap<String, Value>,
    own_tag: &str,
    fields: &[&str],
) -> Vec<Value> {
    let heights: Vec<u64> = (height.saturating_sub(count - 1)..=height).rev().collect();
    let calls: Vec<(&str, Value)> = heights
        .iter()
        .map(|h| ("getblockhash", json!([h])))
        .collect();
    let Ok(hashes) = ep.batch(client, &calls, T).await else {
        return vec![];
    };
    let mut out = vec![];
    for (h, bh) in heights.iter().zip(hashes.iter()) {
        let Some(bh) = ok(bh).as_str().map(str::to_string) else {
            continue;
        };
        if !cache.contains_key(&bh) {
            let s = block_summary(client, ep, &bh, *h, own_tag, fields).await;
            cache.insert(bh.clone(), s);
        }
        out.push(cache[&bh].clone());
    }
    let keep: std::collections::HashSet<String> = out
        .iter()
        .filter_map(|b| b["hash"].as_str().map(str::to_string))
        .collect();
    cache.retain(|k, _| keep.contains(k));
    out
}

async fn epoch(
    client: &reqwest::Client,
    ep: &Endpoint,
    height: u64,
    tip_time: Option<f64>,
) -> Value {
    let start = height - height % 2016;
    let done = height - start;
    let mut out = json!({"start_height": start, "blocks_done": done, "blocks_left": 2016 - done,
                         "next_height": start + 2016});
    if done > 0
        && let Some(tip_time) = tip_time
        && let Ok(bh) = ep.call(client, "getblockhash", json!([start]), T).await
        && let Ok(hdr) = ep.call(client, "getblockheader", json!([bh]), T).await
        && let Some(t0) = hdr["time"].as_f64()
    {
        let span = tip_time - t0;
        if span > 0.0 {
            let avg = span / done as f64;
            out["avg_block_s"] = json!(avg);
            out["change_pct"] = json!(((600.0 / avg - 1.0) * 100.0).clamp(-75.0, 300.0));
            out["eta_s"] = json!((2016 - done) as f64 * avg);
        }
    }
    out
}

async fn template(client: &reqwest::Client, ep: &Endpoint) -> Value {
    let tpl = match ep
        .call(
            client,
            "getblocktemplate",
            json!([{"rules": ["segwit"]}]),
            Duration::from_secs(30),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => return json!({"error": e}),
    };
    let txs = tpl["transactions"].as_array().cloned().unwrap_or_default();
    let (mut weight, mut fees, mut sigops) = (0u64, 0u64, 0u64);
    let mut rates: Vec<f64> = vec![];
    for tx in &txs {
        let w = tx["weight"].as_u64().unwrap_or(0);
        let f = tx["fee"].as_u64().unwrap_or(0);
        weight += w;
        fees += f;
        sigops += tx["sigops"].as_u64().unwrap_or(0);
        if w > 0 {
            rates.push(f as f64 / (w as f64 / 4.0));
        }
    }
    rates.sort_by(|a, b| a.total_cmp(b));
    json!({
        "height": tpl["height"], "txs": txs.len(), "weight": weight + 4000,
        "fees_sat": fees, "coinbase_sat": tpl["coinbasevalue"],
        "fee_min": rates.first(), "fee_median": rates.get(rates.len() / 2),
        "fee_max": rates.last(), "sigops": sigops, "at": now(),
    })
}

// ---------------------------------------------------------------------------
//  Bitcoin Cash Node
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Bch,
}

/// A side node from `mujina.env`: (endpoint, its datadir, payout address).
pub fn side_config(
    side: Side,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<(Endpoint, PathBuf, String)> {
    let get = |k: &str| env.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    let (url, auth, datadir, addr) = match side {
        Side::Bch => {
            let url = get("MUJINA_BCH_URL");
            let rest = url.strip_prefix("bch+http://")?;
            let cookie = Some(get("MUJINA_BCH_COOKIE")).filter(|c| !c.is_empty());
            let user = Some(get("MUJINA_BCH_RPC_USER")).filter(|c| !c.is_empty());
            let auth = match (user, cookie.clone()) {
                (Some(u), _) => super::rpc::Auth::UserPass(u, get("MUJINA_BCH_RPC_PASSWORD")),
                (None, Some(c)) => super::rpc::Auth::Cookie(PathBuf::from(c)),
                (None, None) => return None,
            };
            // The data folder: as linked, else where the cookie is.
            let datadir = Some(get("MUJINA_BCH_DATADIR"))
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .or_else(|| cookie.and_then(|c| PathBuf::from(c).parent().map(PathBuf::from)))
                .unwrap_or_default();
            (
                format!("http://{rest}"),
                auth,
                datadir,
                get("MUJINA_BCH_ADDRESS"),
            )
        }
    };
    Some((side_endpoint(&url, auth), datadir, addr))
}

pub struct SidePoller {
    pub side: Side,
    slow_at: f64,
    chaintips: Value,
    fees_at: f64,
    fees: Value,
    block_time: Value,
    sync: SyncTrack,
    traffic: Traffic,
    cache: HashMap<String, Value>,
    recent: Vec<Value>,
    recent_tip: Option<String>,
    recent_at: f64,
    /// The tip's header time, for nodes whose getblockchaininfo has no
    /// `time` (Bitcoin Cash Node): (tip hash, time).
    tip_time: Option<(String, f64)>,
    pub datadir: Option<PathBuf>,
}

impl SidePoller {
    pub fn new(side: Side) -> Self {
        Self {
            side,
            slow_at: 0.0,
            chaintips: Value::Null,
            fees_at: 0.0,
            fees: Value::Null,
            block_time: Value::Null,
            sync: SyncTrack::default(),
            traffic: Traffic::default(),
            cache: HashMap::new(),
            recent: vec![],
            recent_tip: None,
            recent_at: 0.0,
            tip_time: None,
            datadir: None,
        }
    }

    pub fn debug_log(&self) -> Option<PathBuf> {
        self.datadir.as_ref().map(|d| d.join("debug.log"))
    }

    /// `None` when this chain is off in `mujina.env`.
    pub async fn poll(
        &mut self,
        client: &reqwest::Client,
        env: &std::collections::BTreeMap<String, String>,
    ) -> Option<Value> {
        let (ep, datadir, own_addr) = side_config(self.side, env)?;
        self.datadir = Some(datadir.clone());
        let conf = {
            let (top, _) = super::rpc::parse_conf(
                &std::fs::read_to_string(datadir.join("bitcoin.conf")).unwrap_or_default(),
            );
            public_conf(&top)
        };
        let t = now();
        let res = match ep
            .batch(
                client,
                &[
                    ("getblockchaininfo", json!([])),
                    ("getnetworkinfo", json!([])),
                    ("getmempoolinfo", json!([])),
                    ("getmininginfo", json!([])),
                    ("uptime", json!([])),
                    ("getnettotals", json!([])),
                    ("getpeerinfo", json!([])),
                    ("listbanned", json!([])),
                ],
                T,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return Some(down(&ep.url, &e)),
        };
        let r = |i: usize| ok(&res[i]);
        let mut bc = r(0);
        if bc.is_null() {
            return Some(json!({"up": false, "error": "getblockchaininfo failed", "rpc": ep.url}));
        }
        // Bitcoin Cash Node's getblockchaininfo has no tip time: read it from
        // the tip's header, once per tip.
        if bc["time"].is_null()
            && let Some(hash) = bc["bestblockhash"].as_str()
        {
            if self.tip_time.as_ref().is_none_or(|(h, _)| h != hash)
                && let Ok(hdr) = ep.call(client, "getblockheader", json!([hash]), T).await
                && let Some(time) = hdr["time"].as_f64()
            {
                self.tip_time = Some((hash.to_string(), time));
            }
            if let Some((h, time)) = &self.tip_time
                && h == hash
            {
                bc["time"] = json!(time);
            }
        }
        const KEEP: &[&str] = &[
            "id",
            "addr",
            "subver",
            "pingtime",
            "minping",
            "synced_blocks",
            "synced_headers",
            "bytesrecv",
            "bytessent",
            "conntime",
            "inbound",
            "connection_type",
            "network",
        ];
        let peers: Vec<Value> = r(6)
            .as_array()
            .into_iter()
            .flatten()
            .take(64)
            .map(|p| pick(p, KEEP))
            .collect();
        let mut node = json!({
            "up": true, "rpc": ep.url, "blockchain": bc, "network": r(1), "mempool": r(2),
            "mining": r(3), "uptime_s": r(4), "datadir": datadir, "polled_at": t,
            "conf": conf, "payout_address": own_addr, "peers": peers,
            "banned": r(7).as_array().map(Vec::len),
        });
        node["sync"] = self.sync.update(t, &bc);
        if !r(5).is_null() {
            node["traffic"] = self.traffic.update(t, &r(5));
        }
        let tip = bc["bestblockhash"].as_str().map(str::to_string);
        let ibd = bc["initialblockdownload"].as_bool().unwrap_or(false);
        let height = bc["blocks"].as_u64().unwrap_or(0);
        let regtest = bc["chain"] == "regtest";
        // BCH's schedule is Bitcoin's (50, every 210,000 blocks, 10 min).
        let (interval, initial, spacing, avg_over) = match self.side {
            Side::Bch => (210_000, 50 * 100_000_000, 600, 144),
        };
        node["halving"] = halving_with(
            height,
            if regtest { 150 } else { interval },
            initial,
            spacing,
        );

        // Fee estimates every 30 s once synced: Bitcoin Cash Node's
        // estimatefee (sat/B).
        if t - self.fees_at >= 30.0 {
            self.fees_at = t;
            self.fees = Value::Null;
            if !ibd {
                self.fees = match self.side {
                    Side::Bch => match ep.call(client, "estimatefee", json!([]), T).await {
                        Ok(v) => json!({"1": v.as_f64().filter(|f| *f > 0.0).map(|f| f * 1e5)}),
                        Err(_) => Value::Null,
                    },
                };
            }
        }
        node["fees"] = self.fees.clone();

        // Chain tips every minute.
        if t - self.slow_at >= 60.0 {
            self.slow_at = t;
            if let Ok(v) = ep.call(client, "getchaintips", json!([]), T).await {
                self.chaintips = v;
            }
        }
        let tips = self.chaintips.as_array().cloned().unwrap_or_default();
        let forks: Vec<Value> = tips
            .iter()
            .filter(|x| x["status"] != "active")
            .take(6)
            .cloned()
            .collect();
        node["chaintips"] = json!({"total": tips.len(), "forks": forks});

        if tip != self.recent_tip && (!ibd || t - self.recent_at >= 60.0) {
            self.block_time = block_time(
                client,
                &ep,
                height,
                bc["time"].as_f64(),
                bc["difficulty"].as_f64(),
                avg_over,
                spacing,
            )
            .await;
            self.recent_tip = tip;
            self.recent_at = t;
            let own_tag = match self.side {
                Side::Bch => env
                    .get("MUJINA_BCH_COINBASE_TAG")
                    .filter(|v| !v.is_empty())
                    .or_else(|| env.get("MUJINA_COINBASE_TAG"))
                    .cloned()
                    .unwrap_or_default(),
            };
            let fields = if self.side == Side::Bch {
                BCH_STATS
            } else {
                BTC_STATS
            };
            let mut blocks = recent_blocks(
                client,
                &ep,
                bc["blocks"].as_u64().unwrap_or(0),
                9,
                &mut self.cache,
                &own_tag,
                fields,
            )
            .await;
            for b in &mut blocks {
                let payout = b["payout"].as_str().unwrap_or("").to_string();
                match self.side {
                    Side::Bch => {
                        let tail = |s: &str| s.rsplit(':').next().unwrap_or("").to_string();
                        if !own_addr.is_empty()
                            && !payout.is_empty()
                            && tail(&payout) == tail(&own_addr)
                        {
                            b["pool"] = json!("You");
                        }
                    }
                }
            }
            self.recent = blocks;
        }
        node["recent_blocks"] = json!(self.recent);
        node["block_time"] = self.block_time.clone();
        Some(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pools_from_coinbase_words() {
        assert_eq!(identify_pool("Mined by AntPool 123", ""), "AntPool");
        assert_eq!(
            identify_pool("Foundry USA Pool #dropgold", ""),
            "Foundry USA"
        );
        assert_eq!(identify_pool("Sv2/My-Example-Tag", "My-Example-Tag"), "You");
        assert_eq!(identify_pool("", ""), "Unknown");
        assert_eq!(
            identify_pool("a very long unknown coinbase text", ""),
            "a very long unknow…"
        );
    }

    #[test]
    fn coinbase_words_skip_binary() {
        // height push, then "/ViaBTC/Mined by x/"
        let hex = hex::encode(b"\x03\x9a\x0d\x0d/ViaBTC/Mined by x/\x00\x01");
        assert_eq!(coinbase_tag_text(&hex), "/ViaBTC/Mined by x/");
    }

    #[test]
    fn bch_halving() {
        // BCH: Bitcoin's schedule (3.125 at 977,065)
        assert_eq!(halving(977_065, 210_000)["subsidy_sat"], 312_500_000u64);
    }

    #[test]
    fn halving_math() {
        let h = halving(840_000, 210_000);
        assert_eq!(h["next_height"], 1_050_000);
        assert_eq!(h["subsidy_sat"], 312_500_000u64);
        assert_eq!(h["epoch"], 4);
    }

    #[test]
    fn side_endpoints_from_env() {
        let mut env = std::collections::BTreeMap::new();
        assert!(side_config(Side::Bch, &env).is_none());
        env.insert("MUJINA_BCH_URL".into(), "bch+http://127.0.0.1:18443".into());
        env.insert("MUJINA_BCH_COOKIE".into(), "/x/y/.cookie".into());
        let (ep, dir, _) = side_config(Side::Bch, &env).unwrap();
        assert_eq!(ep.url, "http://127.0.0.1:18443/");
        assert_eq!(dir, PathBuf::from("/x/y"));
    }
}
