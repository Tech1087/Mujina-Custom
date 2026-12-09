//! What the pool connection is doing, for the web UI's pool page (the
//! pool lane). Kept by whichever Stratum source runs
//! (V1 or V2) and read by the API (`GET /api/v0/pool`).
//!
//! Besides the counters it keeps short histories (shares with the pool's
//! answer, jobs, difficulty changes, events) and decodes each job's
//! coinbase: the block height, the pool's tag, and every payout with its
//! address, so you can see who the block would pay.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use utoipa::ToSchema;

/// Window for the hashrate the pool sees (accepted difficulty per second).
const HASHRATE_WINDOW: Duration = Duration::from_secs(600);
/// Submits older than this without an answer are marked unanswered.
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);
const KEEP_SHARES: usize = 50;
const KEEP_JOBS: usize = 25;
const KEEP_DIFFS: usize = 20;
const KEEP_EVENTS: usize = 50;

#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct PoolStats {
    /// "Stratum V1" or "Stratum V2".
    pub protocol: String,
    pub url: String,
    /// Worker / user identity sent to the pool.
    pub worker: String,
    /// Coin the pool mines, as configured (`MUJINA_STRATUM_COIN`): "btc" or "bch".
    pub coin: String,
    pub connected: bool,
    /// One line: "waiting for boards", "connecting", "mining", "disconnected: ...".
    pub status: String,
    /// Unix time of the current connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_since: Option<u64>,
    /// Connections made since Mujina started.
    pub connects: u64,
    pub disconnects: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_disconnect: Option<String>,
    /// Share difficulty the pool set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extranonce1: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extranonce2_size: Option<usize>,
    /// Version-rolling mask the pool allows (hex), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_mask: Option<String>,
    pub jobs: u64,
    /// Jobs that told the miner to drop older work (a new block, usually).
    pub clean_jobs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_job_at: Option<u64>,
    /// Block height the pool's work builds, read from the coinbase (BIP34).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_height: Option<u64>,
    pub submitted: u64,
    pub accepted: u64,
    pub rejected: u64,
    /// Submits the pool never answered (within 60 s).
    pub unanswered: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_accepted_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reject_at: Option<u64>,
    /// Submit to the pool's answer, last and average (EWMA 1/8), ms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submit_rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submit_rtt_avg_ms: Option<f64>,
    /// Hashrate the pool credits: accepted difficulty over the last 10
    /// minutes (H/s). Noisy at high pool difficulty.
    pub accepted_hashrate: f64,
    /// Sum of the difficulty of accepted shares since Mujina started.
    pub accepted_difficulty: f64,
    /// The work being mined now, coinbase decoded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_job: Option<JobInfo>,
    /// Whether the current job pays the address in your pool user (only
    /// when the user starts with an address).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pays_you: Option<bool>,
    /// Newest first.
    pub recent_shares: Vec<ShareRecord>,
    pub recent_jobs: Vec<JobInfo>,
    pub difficulty_changes: Vec<DiffRecord>,
    /// Connections, drops, the pool's messages and reconnect requests.
    pub events: Vec<EventRecord>,
}

#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct JobInfo {
    pub at: u64,
    pub job_id: String,
    pub clean: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_hash: Option<String>,
    /// Block version (hex).
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nbits: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_difficulty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ntime: Option<u32>,
    /// Merkle branches: the block holds up to 2^n transactions.
    pub merkle_branches: usize,
    /// Readable text in the coinbase (the pool's tag).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Sum of the coinbase outputs: subsidy plus fees, in sats.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coinbase_value: Option<u64>,
    /// Kept on the current job only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<CoinbaseOutput>,
}

#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct CoinbaseOutput {
    pub sats: u64,
    /// Address, when the script is a standard one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// "p2wpkh", "p2pkh", "op_return", ...
    pub kind: String,
}

#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct ShareRecord {
    pub at: u64,
    pub job_id: String,
    /// Hex.
    pub nonce: String,
    /// "pending", "accepted", "rejected", "unanswered".
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    /// Pool difficulty when it was sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct DiffRecord {
    pub at: u64,
    pub difficulty: f64,
}

#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct EventRecord {
    pub at: u64,
    pub text: String,
}

/// A job as the source received it.
pub struct JobDetail<'a> {
    pub job_id: String,
    pub clean: bool,
    pub prev_hash: Option<String>,
    pub version: u32,
    pub nbits: Option<u32>,
    pub ntime: Option<u32>,
    pub merkle_branches: usize,
    /// Coinbase up to the extranonce, and after it.
    pub coinbase1: &'a [u8],
    pub coinbase2: &'a [u8],
}

#[derive(Default)]
struct State {
    stats: PoolStats,
    /// Accepted shares in the hashrate window: (when, difficulty).
    window: VecDeque<(Instant, f64)>,
    /// Shares, newest last, with when each was sent (for the round trip).
    shares: VecDeque<(Instant, ShareRecord)>,
    jobs: VecDeque<JobInfo>,
    diffs: VecDeque<DiffRecord>,
    events: VecDeque<EventRecord>,
    extranonce_len: usize,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn push<T>(q: &mut VecDeque<T>, item: T, keep: usize) {
    q.push_back(item);
    while q.len() > keep {
        q.pop_front();
    }
}

impl State {
    fn event(&mut self, text: String) {
        push(
            &mut self.events,
            EventRecord {
                at: unix_now(),
                text,
            },
            KEEP_EVENTS,
        );
    }

    fn rtt(&mut self, sent: Instant) {
        let ms = sent.elapsed().as_secs_f64() * 1000.0;
        self.stats.submit_rtt_ms = Some(ms);
        self.stats.submit_rtt_avg_ms = Some(match self.stats.submit_rtt_avg_ms {
            Some(avg) => avg + (ms - avg) / 8.0,
            None => ms,
        });
    }

    /// The pending share an answer is for: the one named, else the oldest.
    fn answer(&mut self, job_id: Option<&str>, nonce: Option<u32>) -> Option<usize> {
        let nonce = nonce.map(|n| format!("{n:08x}"));
        let named = self.shares.iter().position(|(_, r)| {
            r.result == "pending"
                && job_id.is_none_or(|j| r.job_id == j)
                && nonce.as_ref().is_none_or(|n| &r.nonce == n)
        });
        named.or_else(|| self.shares.iter().position(|(_, r)| r.result == "pending"))
    }
}

/// Start (or restart) the record for a pool source.
pub fn init(protocol: &str, url: &str, worker: &str) {
    let coin = std::env::var("MUJINA_STRATUM_COIN")
        .ok()
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "btc".into());
    let mut s = state();
    s.stats.protocol = protocol.into();
    s.stats.url = url.into();
    s.stats.worker = worker.into();
    s.stats.coin = coin;
    s.stats.status = "waiting for boards".into();
}

/// Which coin the pool mines (for the dashboard).
pub fn set_coin(coin: &str) {
    state().stats.coin = coin.to_ascii_lowercase();
}

/// Forget the pool record (pool mining was turned off).
pub fn clear() {
    *state() = State::default();
}

pub fn set_status(status: &str) {
    state().stats.status = status.into();
}

/// Something worth listing on the Pool page (a message from the pool, a
/// reconnect request, ...).
pub fn event(text: &str) {
    state().event(text.into());
}

pub fn connected() {
    let mut s = state();
    s.stats.connected = true;
    s.stats.connects += 1;
    s.stats.connected_since = Some(unix_now());
    s.stats.status = "connected, waiting for work".into();
    let url = s.stats.url.clone();
    s.event(format!("connected to {url}"));
}

pub fn disconnected(why: &str) {
    let mut s = state();
    if s.stats.connected {
        s.stats.disconnects += 1;
    }
    s.stats.connected = false;
    s.stats.connected_since = None;
    s.stats.last_disconnect = Some(why.into());
    s.stats.status = format!("disconnected: {why}");
    for (_, r) in s.shares.iter_mut().filter(|(_, r)| r.result == "pending") {
        r.result = "unanswered".into();
        r.reason = Some("connection closed".into());
    }
    s.event(format!("disconnected: {why}"));
}

pub fn subscribed(extranonce1: &[u8], extranonce2_size: usize) {
    let mut s = state();
    s.stats.extranonce1 = Some(hex::encode(extranonce1));
    s.stats.extranonce2_size = Some(extranonce2_size);
    s.extranonce_len = extranonce1.len() + extranonce2_size;
    s.event(format!(
        "subscribed: extranonce {} + {extranonce2_size} bytes",
        hex::encode(extranonce1)
    ));
}

pub fn version_mask(mask: Option<u32>) {
    let mut s = state();
    let text = mask.map(|m| format!("{m:#010x}"));
    if s.stats.version_mask != text {
        let line = match &text {
            Some(m) => format!("version rolling allowed: mask {m}"),
            None => "no version rolling".into(),
        };
        s.event(line);
    }
    s.stats.version_mask = text;
}

pub fn difficulty(diff: f64) {
    let mut s = state();
    if s.stats.difficulty != Some(diff) {
        push(
            &mut s.diffs,
            DiffRecord {
                at: unix_now(),
                difficulty: diff,
            },
            KEEP_DIFFS,
        );
    }
    s.stats.difficulty = Some(diff);
}

/// A job from the pool.
pub fn job(d: JobDetail<'_>) {
    let mut s = state();
    s.stats.jobs += 1;
    if d.clean {
        s.stats.clean_jobs += 1;
    }
    s.stats.last_job_at = Some(unix_now());
    if s.stats.connected {
        s.stats.status = "mining".into();
    }
    let coin = s.stats.coin.clone();
    let cb = decode_coinbase(d.coinbase1, d.coinbase2, s.extranonce_len, &coin);
    let height = bip34_height(d.coinbase1);
    let new_height = height.is_some() && height != s.stats.block_height;
    if let Some(h) = height {
        s.stats.block_height = Some(h);
    }
    let info = JobInfo {
        at: unix_now(),
        job_id: d.job_id,
        clean: d.clean,
        height,
        prev_hash: d.prev_hash,
        version: format!("{:08x}", d.version),
        nbits: d.nbits.map(|n| format!("{n:08x}")),
        network_difficulty: d.nbits.map(|n| {
            bitcoin::Target::from_compact(bitcoin::CompactTarget::from_consensus(n))
                .difficulty_float()
        }),
        ntime: d.ntime,
        merkle_branches: d.merkle_branches,
        tag: cb.as_ref().and_then(|c| c.tag.clone()),
        coinbase_value: cb.as_ref().map(|c| c.outputs.iter().map(|o| o.sats).sum()),
        outputs: cb.map(|c| c.outputs).unwrap_or_default(),
    };
    if let Some(you) = payout_of(&s.stats.worker) {
        let paid = info.outputs.iter().any(|o| {
            o.address
                .as_deref()
                .is_some_and(|a| strip(a).eq_ignore_ascii_case(strip(&you)))
        });
        s.stats.pays_you = (!info.outputs.is_empty()).then_some(paid);
    }
    if new_height && let Some(h) = height {
        s.event(format!("new block: the pool now builds {h}"));
    }
    let mut kept = info.clone();
    kept.outputs.clear();
    push(&mut s.jobs, kept, KEEP_JOBS);
    s.stats.current_job = Some(info);
}

/// The pool's block height from a new prev hash (V2 names it there).
pub fn block_height(height: u64) {
    state().stats.block_height = Some(height);
}

pub fn submitted(job_id: &str, nonce: u32) {
    let mut s = state();
    s.stats.submitted += 1;
    let now = Instant::now();
    let mut lost = 0;
    for (at, r) in s.shares.iter_mut() {
        if r.result == "pending" && now.duration_since(*at) > SUBMIT_TIMEOUT {
            r.result = "unanswered".into();
            lost += 1;
        }
    }
    s.stats.unanswered += lost;
    let difficulty = s.stats.difficulty;
    push(
        &mut s.shares,
        (
            now,
            ShareRecord {
                at: unix_now(),
                job_id: job_id.into(),
                nonce: format!("{nonce:08x}"),
                result: "pending".into(),
                reason: None,
                rtt_ms: None,
                difficulty,
            },
        ),
        KEEP_SHARES,
    );
}

/// `count` shares accepted (V2 acknowledges several at once); `key` when
/// the answer names the submit.
pub fn accepted(count: u64, key: Option<(&str, u32)>) {
    let mut s = state();
    for _ in 0..count.max(1).min(KEEP_SHARES as u64) {
        let Some(i) = s.answer(key.map(|k| k.0), key.map(|k| k.1)) else {
            break;
        };
        let sent = s.shares[i].0;
        s.rtt(sent);
        let ms = s.stats.submit_rtt_ms;
        let r = &mut s.shares[i].1;
        r.result = "accepted".into();
        r.rtt_ms = ms;
    }
    let diff = s.stats.difficulty.unwrap_or(0.0);
    let now = Instant::now();
    s.stats.accepted += count;
    s.stats.accepted_difficulty += diff * count as f64;
    s.stats.last_accepted_at = Some(unix_now());
    s.window.push_back((now, diff * count as f64));
}

/// A rejected share; `job_id` / `nonce` when the answer names them.
pub fn rejected(reason: &str, job_id: Option<&str>, nonce: Option<u32>) {
    let mut s = state();
    if let Some(i) = s.answer(job_id, nonce) {
        let sent = s.shares[i].0;
        s.rtt(sent);
        let ms = s.stats.submit_rtt_ms;
        let r = &mut s.shares[i].1;
        r.result = "rejected".into();
        r.reason = Some(reason.into());
        r.rtt_ms = ms;
    }
    s.stats.rejected += 1;
    s.stats.last_reject = Some(reason.into());
    s.stats.last_reject_at = Some(unix_now());
}

/// `None` unless a pool source runs.
pub fn snapshot() -> Option<PoolStats> {
    let mut s = state();
    if s.stats.protocol.is_empty() {
        return None;
    }
    let now = Instant::now();
    while s
        .window
        .front()
        .is_some_and(|(at, _)| now.duration_since(*at) > HASHRATE_WINDOW)
    {
        s.window.pop_front();
    }
    let sum: f64 = s.window.iter().map(|(_, d)| d).sum();
    s.stats.accepted_hashrate = sum * 4_294_967_296.0 / HASHRATE_WINDOW.as_secs_f64();
    let mut out = s.stats.clone();
    out.recent_shares = s.shares.iter().rev().map(|(_, r)| r.clone()).collect();
    out.recent_jobs = s.jobs.iter().rev().cloned().collect();
    out.difficulty_changes = s.diffs.iter().rev().cloned().collect();
    out.events = s.events.iter().rev().cloned().collect();
    Some(out)
}

/// Block height from a coinbase's first part (BIP34: the scriptSig starts
/// with the height). Version (4), input count (1), prevout (36), script
/// length (varint), then a push of 1-8 bytes, little endian.
pub fn bip34_height(coinbase1: &[u8]) -> Option<u64> {
    let (_, n) = varint(coinbase1, 41)?;
    let i = 41 + n;
    let push = *coinbase1.get(i)? as usize;
    if !(1..=8).contains(&push) {
        return None;
    }
    let bytes = coinbase1.get(i + 1..i + 1 + push)?;
    Some(
        bytes
            .iter()
            .rev()
            .fold(0u64, |acc, b| (acc << 8) | *b as u64),
    )
}

/// A varint at `at`: (value, bytes it took).
fn varint(b: &[u8], at: usize) -> Option<(u64, usize)> {
    let first = *b.get(at)?;
    let le = |n: usize| -> Option<u64> {
        let bytes = b.get(at + 1..at + 1 + n)?;
        Some(
            bytes
                .iter()
                .rev()
                .fold(0u64, |acc, x| (acc << 8) | *x as u64),
        )
    };
    Some(match first {
        0xfd => (le(2)?, 3),
        0xfe => (le(4)?, 5),
        0xff => (le(8)?, 9),
        v => (v as u64, 1),
    })
}

struct Coinbase {
    tag: Option<String>,
    outputs: Vec<CoinbaseOutput>,
}

/// The coinbase around the extranonce (`en_len` bytes): its tag and outputs.
/// Stratum sends the coinbase without witness data, so the input's script
/// runs from coinbase1 through the extranonce into coinbase2.
fn decode_coinbase(cb1: &[u8], cb2: &[u8], en_len: usize, coin: &str) -> Option<Coinbase> {
    let (script_len, n) = varint(cb1, 41)?;
    let script_start = 41 + n;
    let in_cb1 = cb1.len().checked_sub(script_start)?;
    let rest = (script_len as usize).checked_sub(in_cb1 + en_len)?;
    let mut script = cb1[script_start..].to_vec();
    script.extend_from_slice(cb2.get(..rest)?);
    // skip the height push, then keep readable runs
    let skip = script
        .first()
        .map_or(0, |p| *p as usize + 1)
        .min(script.len());
    let tag = readable(&script[skip..]);

    let mut i = rest + 4; // sequence
    let (count, n) = varint(cb2, i)?;
    i += n;
    let mut outputs = vec![];
    for _ in 0..count.min(64) {
        let value = u64::from_le_bytes(cb2.get(i..i + 8)?.try_into().ok()?);
        i += 8;
        let (len, n) = varint(cb2, i)?;
        i += n;
        let spk = cb2.get(i..i + len as usize)?;
        i += len as usize;
        let (kind, address) = describe(spk, coin);
        outputs.push(CoinbaseOutput {
            sats: value,
            address,
            kind,
        });
    }
    Some(Coinbase { tag, outputs })
}

/// Printable runs of 3+ characters, joined.
fn readable(b: &[u8]) -> Option<String> {
    let mut parts = vec![];
    let mut cur = String::new();
    for &c in b {
        if (0x20..0x7f).contains(&c) {
            cur.push(c as char);
        } else {
            if cur.trim().len() >= 3 {
                parts.push(cur.trim().to_string());
            }
            cur.clear();
        }
    }
    if cur.trim().len() >= 3 {
        parts.push(cur.trim().to_string());
    }
    let s: String = parts.join(" ").chars().take(100).collect();
    (!s.is_empty()).then_some(s)
}

/// The output script's kind and, when standard, its address.
fn describe(spk: &[u8], coin: &str) -> (String, Option<String>) {
    use bitcoin::{Address, Network, Script};
    let script = Script::from_bytes(spk);
    let kind = if script.is_op_return() {
        "op_return"
    } else if script.is_p2wpkh() {
        "p2wpkh"
    } else if script.is_p2wsh() {
        "p2wsh"
    } else if script.is_p2tr() {
        "p2tr"
    } else if script.is_p2pkh() {
        "p2pkh"
    } else if script.is_p2sh() {
        "p2sh"
    } else {
        "other"
    };
    let address = if coin == "bch" {
        match kind {
            "p2pkh" => spk.get(3..23).map(|h| cashaddr(0, h)),
            "p2sh" => spk.get(2..22).map(|h| cashaddr(8, h)),
            _ => None,
        }
    } else {
        Address::from_script(script, Network::Bitcoin)
            .ok()
            .map(|a| a.to_string())
    };
    (kind.into(), address)
}

/// A Bitcoin Cash CashAddr for a 20-byte hash (`kind` 0 = P2PKH, 8 = P2SH).
fn cashaddr(kind: u8, hash: &[u8]) -> String {
    const CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    let mut payload8 = vec![kind];
    payload8.extend_from_slice(hash);
    let mut payload5 = vec![];
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in payload8 {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            payload5.push(((acc >> bits) & 31) as u8);
        }
    }
    if bits > 0 {
        payload5.push(((acc << (5 - bits)) & 31) as u8);
    }
    let prefix = "bitcoincash";
    let mut data: Vec<u8> = prefix.bytes().map(|c| c & 31).collect();
    data.push(0);
    data.extend_from_slice(&payload5);
    data.extend_from_slice(&[0; 8]);
    let pm = polymod(&data);
    let mut out = format!("{prefix}:");
    for &d in &payload5 {
        out.push(CHARSET[d as usize] as char);
    }
    for i in 0..8 {
        out.push(CHARSET[((pm >> (5 * (7 - i))) & 31) as usize] as char);
    }
    out
}

fn polymod(v: &[u8]) -> u64 {
    let mut c: u64 = 1;
    for &d in v {
        let c0 = (c >> 35) as u8;
        c = ((c & 0x07_ffff_ffff) << 5) ^ d as u64;
        for (bit, g) in [
            (1, 0x98_f2bc_8e61u64),
            (2, 0x79_b76d_99e2),
            (4, 0xf3_3e5f_b3c4),
            (8, 0xae_2eab_e2a8),
            (16, 0x1e_4f43_e470),
        ] {
            if c0 & bit != 0 {
                c ^= g;
            }
        }
    }
    c ^ 1
}

/// The address at the front of a pool user ("bc1q….rig" → "bc1q…"), if
/// it looks like one.
fn payout_of(user: &str) -> Option<String> {
    let a = user.split(['.', '+']).next()?.trim();
    (strip(a).len() >= 26).then(|| a.to_string())
}

fn strip(a: &str) -> &str {
    a.strip_prefix("bitcoincash:").unwrap_or(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A coinbase split the way a pool sends it: 4 bytes of extranonce
    /// between the parts.
    fn split_coinbase(height: u32, tag: &str, outputs: &[(u64, Vec<u8>)]) -> (Vec<u8>, Vec<u8>) {
        let h = height.to_le_bytes();
        let mut script = vec![3, h[0], h[1], h[2]];
        script.extend_from_slice(tag.as_bytes());
        let en = 4;
        let mut cb1 = hex::decode("01000000").unwrap();
        cb1.push(1);
        cb1.extend([0u8; 32]);
        cb1.extend([0xff; 4]);
        cb1.push((script.len() + en + 2) as u8);
        cb1.extend(&script);
        let mut cb2 = vec![0xaa, 0xbb]; // rest of the script after the extranonce
        cb2.extend([0xff; 4]);
        cb2.push(outputs.len() as u8);
        for (v, spk) in outputs {
            cb2.extend(v.to_le_bytes());
            cb2.push(spk.len() as u8);
            cb2.extend(spk);
        }
        cb2.extend([0; 4]);
        (cb1, cb2)
    }

    #[test]
    fn height_from_a_coinbase1() {
        let (cb1, _) = split_coinbase(975_575, "/x/", &[]);
        assert_eq!(bip34_height(&cb1), Some(975_575));
        assert_eq!(bip34_height(&cb1[..44]), None);
    }

    #[test]
    fn decodes_tag_payouts_and_who_gets_paid() {
        let p2wpkh = {
            let mut s = vec![0x00, 0x14];
            s.extend([0x11; 20]);
            s
        };
        let op_return = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
        let (cb1, cb2) = split_coinbase(
            975_600,
            "/solo.ckpool.org/",
            &[(312_512_345, p2wpkh.clone()), (0, op_return)],
        );
        let cb = decode_coinbase(&cb1, &cb2, 4, "btc").unwrap();
        assert_eq!(cb.tag.as_deref(), Some("/solo.ckpool.org/"));
        assert_eq!(cb.outputs.len(), 2);
        assert_eq!(cb.outputs[0].sats, 312_512_345);
        assert_eq!(cb.outputs[0].kind, "p2wpkh");
        let addr = cb.outputs[0].address.clone().unwrap();
        assert!(addr.starts_with("bc1q"), "{addr}");
        assert_eq!(cb.outputs[1].kind, "op_return");
        // wrong extranonce length: no garbage, just nothing
        assert!(decode_coinbase(&cb1, &cb2, 40, "btc").is_none());
        // the user names that address: paid
        assert_eq!(
            payout_of(&format!("{addr}.rig")).as_deref(),
            Some(addr.as_str())
        );
        assert_eq!(payout_of("jimmy.rig"), None);
    }

    #[test]
    fn cashaddr_matches_the_spec_example() {
        // 1BpEi6DfDAUFd7GtittLSdBeYJvcoaVggu in CashAddr
        let h = hex::decode("76a04053bda0a88bda5177b86a15c3b29f559873").unwrap();
        assert_eq!(
            cashaddr(0, &h),
            "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a"
        );
        let mut spk = vec![0x76, 0xa9, 0x14];
        spk.extend(&h);
        spk.extend([0x88, 0xac]);
        assert_eq!(
            describe(&spk, "bch").1.as_deref(),
            Some("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a")
        );
    }
}
