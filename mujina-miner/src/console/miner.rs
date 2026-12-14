//! The miner, as the web UI shows it: hashrate history (1 m, 10 m, 1 h,
//! 1 d windows and charts), per-board and per-chip detail with the
//! NerdQAxePlus firmware's chip health check, share rate, records (best
//! share, found blocks, shares all time) kept across restarts, and solo odds.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde_json::{Value, json};

use super::now;
use super::records::Records;

/// Chip health, as the firmware judges it (`hashrate_monitor_task`): each
/// chip's 10-minute mean divided by what its own clock should give, against
/// the other chips' mean of the same; and a z-score of its nonce count
/// against the split each chip's clock-time should earn. Only shortfalls
/// are flagged. The firmware also flags a chip whose 0x4C error share
/// passes 2%; the tuner calls >1% marginal.
pub const HEALTH: Health = Health {
    window_s: 600.0,
    min_span_s: 300.0,
    hr_warn_pct: -3.0,
    hr_crit_pct: -5.0,
    z_warn: -3.5,
    z_crit: -5.0,
    min_expected: 50.0,
    err_warn_pct: 1.0,
    err_crit_pct: 2.0,
};

#[derive(Clone, Copy, serde::Serialize)]
pub struct Health {
    pub window_s: f64,
    pub min_span_s: f64,
    pub hr_warn_pct: f64,
    pub hr_crit_pct: f64,
    pub z_warn: f64,
    pub z_crit: f64,
    pub min_expected: f64,
    pub err_warn_pct: f64,
    pub err_crit_pct: f64,
}

const STATUS: [&str; 3] = ["ok", "drift", "check"];
const FINE_KEEP: usize = 300; // 10 minutes of 2 s samples
const COARSE_KEEP: usize = 1440; // 24 hours of 1-minute points

#[derive(Clone, Default)]
struct Sample {
    t: f64,
    fleet: Option<f64>,
    boards: BTreeMap<String, f64>,
    chips: BTreeMap<String, BTreeMap<String, f64>>,
}

/// Per-chip samples for the health check: (t, GH/s, C, GH/s / expected).
type ChipHist = BTreeMap<i64, VecDeque<(f64, f64, Option<f64>, Option<f64>)>>;

#[derive(Default)]
struct Fsec {
    t: f64,
    nonces: f64,
    f: BTreeMap<i64, f64>,
}

/// Shares per minute from a running counter (10-minute window; a counter
/// that goes backwards, a restart, starts over).
#[derive(Default)]
struct RateTrack(VecDeque<(f64, f64)>);

impl RateTrack {
    fn push(&mut self, t: f64, count: Option<f64>) {
        let Some(c) = count else { return };
        if self.0.back().is_some_and(|s| c < s.1) {
            self.0.clear();
        }
        self.0.push_back((t, c));
        while self.0.front().is_some_and(|s| t - s.0 > 600.0) {
            self.0.pop_front();
        }
    }

    fn per_min(&self) -> Option<f64> {
        let (a, b) = (self.0.front()?, self.0.back()?);
        (b.0 - a.0 >= 60.0).then(|| (b.1 - a.1) * 60.0 / (b.0 - a.0))
    }
}

/// One chain's accepted-share counter: the rate and when the last one came.
#[derive(Default)]
struct ShareTrack {
    rate: RateTrack,
    last: Option<f64>,
    last_at: Option<f64>,
}

impl ShareTrack {
    fn push(&mut self, t: f64, acc: f64) {
        self.rate.push(t, Some(acc));
        if self.last.is_some_and(|l| acc > l) {
            self.last_at = Some(t);
        }
        self.last = Some(acc);
    }
}

/// Add this session's new accepted shares to an all-time count in the
/// records. `sess_key` remembers the session start and what was counted,
/// so a restart (a new start) counts from zero again.
fn count_all_time(records: &Records, all_key: &str, sess_key: &str, acc: f64, start: f64) {
    records.update(|p| {
        let sess = p[sess_key].clone();
        let counted = f(&sess["counted"]).unwrap_or(0.0);
        let same = f(&sess["start"]).is_some_and(|s| (s - start).abs() < 90.0) && acc >= counted;
        let delta = if same { acc - counted } else { acc };
        let all = f(&p[all_key]).unwrap_or(0.0) + delta.max(0.0);
        p[all_key] = json!(all);
        p[sess_key] =
            json!({"start": if same { f(&sess["start"]) } else { Some(start) }, "counted": acc});
    });
}

/// Share-rate targets from mujina.env, with the job sources' defaults.
#[derive(Clone, Copy, Debug)]
pub struct ShareTargets {
    pub btc: f64,
    pub bch: f64,
}

pub struct MinerPoller {
    btc_shares: ShareTrack,
    bch_shares: ShareTrack,
    pool_rate: RateTrack,
    fine: VecDeque<Sample>,
    coarse: VecDeque<Value>,
    minute_acc: Vec<Sample>,
    minute_t: Option<i64>,
    chip_hist: HashMap<String, ChipHist>,
    chip_fsec: HashMap<String, Fsec>,
}

fn f(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// Solo odds at `difficulty` for blocks every `spacing_s` seconds.
pub fn odds(hashrate_hs: f64, difficulty: Option<f64>, spacing_s: f64) -> Value {
    let Some(diff) = difficulty.filter(|d| *d > 0.0) else {
        return Value::Null;
    };
    if hashrate_hs <= 0.0 {
        return Value::Null;
    }
    let work = diff * 2f64.powi(32);
    let p = (hashrate_hs * spacing_s / work).min(1.0);
    let per_day = 86400.0 / spacing_s;
    let chance = |n: f64| 1.0 - (1.0 - p).powf(n);
    json!({
        "network_hashrate_hs": work / spacing_s, "share": hashrate_hs / (work / spacing_s),
        "per_block": p, "per_day": chance(per_day), "per_month": chance(per_day * 30.4),
        "per_year": chance(per_day * 365.0), "expected_days": work / hashrate_hs / 86400.0,
        "spacing_s": spacing_s,
    })
}

impl MinerPoller {
    pub fn new(records: &Records) -> Self {
        let coarse: VecDeque<Value> = records
            .get("coarse")
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .rev()
            .take(COARSE_KEEP)
            .rev()
            .collect();
        Self {
            btc_shares: ShareTrack::default(),
            bch_shares: ShareTrack::default(),
            pool_rate: RateTrack::default(),
            fine: VecDeque::new(),
            coarse,
            minute_acc: vec![],
            minute_t: None,
            chip_hist: HashMap::new(),
            chip_fsec: HashMap::new(),
        }
    }

    /// The hourly series, for saving with the records.
    pub fn coarse(&self) -> Value {
        json!(self.coarse)
    }

    /// One poll: `miner` is `GET /miner`, `tuners` the tuner status per
    /// board, `nodes` `GET /nodes`, `settings` `GET /settings`.
    pub fn poll(
        &mut self,
        miner: &Value,
        tuners: &Value,
        nodes: &Value,
        settings: &Value,
        records: &Records,
        targets: ShareTargets,
    ) -> Value {
        let t = now();
        let fleet_hs = f(&miner["hashrate"]).unwrap_or(0.0);
        let raw_boards = miner["boards"].as_array().cloned().unwrap_or_default();
        let boards: Vec<Value> = raw_boards
            .iter()
            .map(|b| {
                self.board(
                    b,
                    &raw_boards,
                    fleet_hs,
                    &tuners[b["name"].as_str().unwrap_or("")],
                )
            })
            .collect();
        self.record(t, Some(fleet_hs), &boards);
        let node = &nodes["btc"];
        let bch = &nodes["bch"];
        let start = t - f(&miner["uptime_secs"]).unwrap_or(0.0);
        if let Some(acc) = f(&node["shares_accepted"]) {
            self.btc_shares.push(t, acc);
            count_all_time(records, "shares_all_time", "share_session", acc, start);
        }
        if let Some(acc) = f(&bch["shares_accepted"]) {
            self.bch_shares.push(t, acc);
            count_all_time(
                records,
                "bch_shares_all_time",
                "bch_share_session",
                acc,
                start,
            );
        }
        let pool = &nodes["pool"];
        self.pool_rate.push(t, f(&pool["accepted"]));
        self.persist(node, miner, records);

        let win = self.windows(None);
        // odds from the 10-minute average when there is one: steadier
        let odds_hs = f(&win["10m"]["hs"])
            .filter(|v| *v > 0.0)
            .unwrap_or(fleet_hs);
        // With BCH on, each board mines one chain: each chain's odds use only
        // the hashrate on it now.
        // Each board mines one lane (pool, btc or bch); with a single lane
        // running, the boards carry no route and mine that one.
        let lanes = crate::sources::status().running;
        let only = if lanes.len() == 1 {
            lanes[0].clone()
        } else {
            "btc".into()
        };
        let mut per_chain: BTreeMap<String, f64> = BTreeMap::new();
        for b in &boards {
            for x in b["threads"].as_array().into_iter().flatten() {
                let chain = x["chain"].as_str().unwrap_or(&only).to_string();
                *per_chain.entry(chain).or_default() += f(&x["hs"]).unwrap_or(0.0);
            }
        }
        let live: f64 = per_chain.values().sum();
        let scaled = |chain: &str| {
            if live > 0.0 {
                odds_hs * per_chain.get(chain).copied().unwrap_or(0.0) / live
            } else {
                0.0
            }
        };
        let (btc_hs, bch_hs) = (scaled("btc"), scaled("bch"));
        let expected: f64 = boards
            .iter()
            .filter_map(|b| f(&b["expected_ghs"]))
            .sum::<f64>()
            * 1e9;
        let core_w: Vec<f64> = boards
            .iter()
            .filter_map(|b| f(&b["power"]["core_w"]))
            .collect();
        let in_w: Vec<f64> = boards
            .iter()
            .filter_map(|b| f(&b["power"]["input_w"]))
            .collect();
        let total_w = if !in_w.is_empty() {
            Some(in_w.iter().sum::<f64>())
        } else if !core_w.is_empty() {
            Some(core_w.iter().sum::<f64>())
        } else {
            None
        };
        let hottest = boards
            .iter()
            .filter_map(|b| f(&b["asic_c"]))
            .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
        json!({
            "up": true, "name": miner["name"], "uptime_s": miner["uptime_secs"],
            "paused": miner["paused"], "hashrate_hs": fleet_hs, "windows": win,
            "expected_hs": if expected > 0.0 { Some(expected) } else { None },
            "shares_submitted": miner["shares_submitted"], "best_share": miner["best_share"],
            "share_path": miner["share_path"],
            "boards": boards, "power_w": total_w,
            "core_power_w": if core_w.is_empty() { None } else { Some(core_w.iter().sum::<f64>()) },
            "efficiency_jth": total_w.filter(|_| fleet_hs > 0.0).map(|w| w / (fleet_hs / 1e12)),
            "hottest_c": hottest,
            "source": miner["sources"].get(0).cloned().unwrap_or(Value::Null),
            "sources": miner["sources"], "settings": settings,
            "node": self.node(node, btc_hs, records, targets.btc),
            "bch": self.bch(bch, bch_hs, records, targets.bch),
            "pool": self.pool(pool, fleet_hs),
            // "pool" when the pool is the only lane (the page then leads
            // with the pool); "node" otherwise. `lanes` says exactly.
            "mode": if lanes == ["pool"] { "pool" } else { "node" },
            "lanes": lanes,
            "chain_hashrate_hs": json!(per_chain),
            "chip_health": health_summary(&boards),
            "series_10m": self.fine_series(None),
            "series_hour": self.series(None, 60, 1),
            "series_day": self.series(None, 1440, 5),
        })
    }

    /// Mujina's API is not answering (only while it starts).
    pub fn down(&mut self, err: &str) -> Value {
        self.record(now(), None, &[]);
        json!({"up": false, "error": err})
    }

    fn board(&mut self, b: &Value, all: &[Value], miner_hs: f64, tuner: &Value) -> Value {
        let name = b["name"].as_str().unwrap_or("").to_string();
        let threads = b["threads"].as_array().cloned().unwrap_or_default();
        let hs = if !threads.is_empty() {
            Some(
                threads
                    .iter()
                    .filter_map(|x| f(&x["hashrate"]))
                    .sum::<f64>(),
            )
        } else {
            let hashing: Vec<&Value> = all
                .iter()
                .filter(|x| x["thread_count"].as_u64().unwrap_or(0) > 0)
                .collect();
            if all.len() == 1 || (hashing.len() == 1 && hashing[0]["name"] == b["name"]) {
                Some(miner_hs)
            } else if hashing.len() == 1 {
                Some(0.0)
            } else {
                None
            }
        };
        let asics = b["asics"].as_array().cloned().unwrap_or_default();
        let chips: Vec<Value> = if !asics.is_empty() {
            asics
                .iter()
                .map(|a| json!({"index": a["index"], "hs": f(&a["hashrate_ghs"]).unwrap_or(0.0) * 1e9}))
                .collect()
        } else {
            threads
                .iter()
                .flat_map(|x| x["chips"].as_array().cloned().unwrap_or_default())
                .map(|c| json!({"index": c["index"], "hs": c["hashrate"]}))
                .collect()
        };
        let good: f64 = threads.iter().filter_map(|x| f(&x["nonces"])).sum();
        let bad: f64 = threads.iter().filter_map(|x| f(&x["hw_errors"])).sum();
        let mut temps: BTreeMap<String, Value> = BTreeMap::new();
        for s in b["temperatures"].as_array().into_iter().flatten() {
            if let Some(n) = s["name"].as_str() {
                temps.insert(n.to_string(), s["temperature_c"].clone());
            }
        }
        let powers = b["powers"].as_array().cloned().unwrap_or_default();
        let pw = |n: &str| {
            powers
                .iter()
                .find(|p| p["name"] == n)
                .cloned()
                .unwrap_or(Value::Null)
        };
        let (core, inp) = (pw("core"), pw("input"));
        let mut freq = f(&b["frequency_mhz"]);
        let cores = match b["chip_model"].as_str() {
            Some("BM1370") => Some(2040.0),
            Some("BM1368") => Some(1276.0),
            Some("BM1366") => Some(894.0),
            Some("BM1397") => Some(672.0),
            _ => None,
        };
        let chip_count = f(&b["chip_count"]).unwrap_or(0.0);
        let mut expected = freq.zip(cores).map(|(fq, c)| fq * c * chip_count / 1000.0);
        if !asics.is_empty() && asics.iter().all(|a| f(&a["expected_ghs"]).is_some()) {
            // per chip: the tuner runs chips at different clocks
            expected = Some(asics.iter().filter_map(|a| f(&a["expected_ghs"])).sum());
        }
        if tuner["enabled"] == true
            && let Some(base) = f(&tuner["base_mhz"])
        {
            freq = Some(base);
        }
        let chip_temps: Vec<f64> = asics
            .iter()
            .filter_map(|a| f(&a["temperature_c"]))
            .collect();
        if !chip_temps.is_empty() {
            temps.insert(
                "asic".into(),
                json!(chip_temps.iter().cloned().fold(f64::MIN, f64::max)),
            );
        }
        self.chip_samples(&name, &asics);
        let fans: Vec<Value> = b["fans"].as_array().cloned().unwrap_or_default();
        let thread_rows: Vec<Value> = threads
            .iter()
            .map(|x| {
                json!({"name": x["name"], "hs": x["hashrate"], "active": x["is_active"],
                       "nonces": x["nonces"], "hw_errors": x["hw_errors"],
                       "chain": x["chain"], "home_chain": x["home_chain"]})
            })
            .collect();
        let chain = threads
            .iter()
            .find_map(|x| x["chain"].as_str().map(str::to_string));
        let home_chain = threads
            .iter()
            .find_map(|x| x["home_chain"].as_str().map(str::to_string));
        json!({
            "name": name, "model": b["model"], "serial": b["serial"],
            "chip_model": b["chip_model"], "chip_count": b["chip_count"],
            "freq_mhz": freq, "hashrate_hs": hs, "expected_ghs": expected,
            "chip_expected_ghs": freq.zip(cores).map(|(fq, c)| fq * c / 1000.0),
            "chips": chips, "nonces": good, "hw_errors": bad,
            "hw_error_pct": if good + bad > 0.0 { Some(100.0 * bad / (good + bad)) } else { None },
            "asic_c": temps.get("asic").cloned().unwrap_or(Value::Null),
            "vr_c": temps.get("vr").cloned().unwrap_or(Value::Null),
            "temps": temps.iter().map(|(k, v)| json!({"name": k, "c": v})).collect::<Vec<_>>(),
            "power": {
                "core_v": core["voltage_v"], "core_a": core["current_a"], "core_w": core["power_w"],
                "input_v": inp["voltage_v"], "input_a": inp["current_a"], "input_w": inp["power_w"],
                "all": powers.iter().map(|p| json!({"name": p["name"], "v": p["voltage_v"], "a": p["current_a"], "w": p["power_w"]})).collect::<Vec<_>>(),
            },
            "core_voltage_set_mv": b["core_setpoint_mv"],
            "core_voltage_smoothed_v": b["core_voltage_smoothed_v"],
            "regulator": b["regulator"],
            "fans": fans, "threads": thread_rows, "chain": chain, "home_chain": home_chain,
            "thread_count": b["thread_count"],
            "tuner": tuner,
            "asics": self.asic_health(&name, &asics, tuner),
            "chip_temp_series": self.chip_temp_series(&name),
            "windows": self.windows(Some(&name)),
            "chip_windows": self.chip_windows(&name),
            "chip_series": self.chip_series(&name),
            "series_10m": self.fine_series(Some(&name)),
            "series_hour": self.series(Some(&name), 60, 1),
            "series_day": self.series(Some(&name), 1440, 5),
        })
    }

    // -- history ----------------------------------------------------------

    fn record(&mut self, t: f64, fleet: Option<f64>, boards: &[Value]) {
        let mut s = Sample {
            t,
            fleet,
            ..Default::default()
        };
        for b in boards {
            let name = b["name"].as_str().unwrap_or("").to_string();
            if let Some(hs) = f(&b["hashrate_hs"]) {
                s.boards.insert(name.clone(), hs);
            }
            let chips: BTreeMap<String, f64> = b["chips"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| Some((c["index"].as_i64()?.to_string(), f(&c["hs"])?)))
                .collect();
            if !chips.is_empty() {
                s.chips.insert(name, chips);
            }
        }
        self.fine.push_back(s.clone());
        while self.fine.len() > FINE_KEEP {
            self.fine.pop_front();
        }
        let minute = (t / 60.0) as i64;
        let cur = *self.minute_t.get_or_insert(minute);
        if minute != cur {
            if !self.minute_acc.is_empty() {
                let fl: Vec<f64> = self
                    .minute_acc
                    .iter()
                    .filter_map(|s| Self::val(s, None))
                    .collect();
                let mut bs: BTreeMap<String, Vec<f64>> = BTreeMap::new();
                for s in &self.minute_acc {
                    for (n, v) in &s.boards {
                        bs.entry(n.clone()).or_default().push(*v);
                    }
                }
                let b: BTreeMap<String, f64> = bs
                    .into_iter()
                    .map(|(n, v)| (n, v.iter().sum::<f64>() / v.len() as f64))
                    .collect();
                self.coarse.push_back(json!({
                    "t": cur * 60 + 30,
                    "f": if fl.is_empty() { None } else { Some(fl.iter().sum::<f64>() / fl.len() as f64) },
                    "b": b,
                }));
                while self.coarse.len() > COARSE_KEEP {
                    self.coarse.pop_front();
                }
            }
            self.minute_acc.clear();
            self.minute_t = Some(minute);
        }
        self.minute_acc.push(s);
    }

    // A fleet reading taken while no board was up (Mujina starting, a board
    // re-enumerating, a mode switch) is not a hashrate: leave it out, the same
    // way a board's own history only holds the minutes that board was up.
    // Otherwise the dashboard's 1-day average sinks below every board's.
    fn val(s: &Sample, board: Option<&str>) -> Option<f64> {
        match board {
            None if s.boards.is_empty() => None,
            None => s.fleet,
            Some(b) => s.boards.get(b).copied(),
        }
    }

    fn cval(c: &Value, board: Option<&str>) -> Option<f64> {
        match board {
            None if c["b"].as_object().is_none_or(|m| m.is_empty()) => None,
            None => f(&c["f"]),
            Some(b) => f(&c["b"][b]),
        }
    }

    pub fn windows(&self, board: Option<&str>) -> Value {
        let t = now();
        let avg = |v: Vec<f64>| {
            if v.is_empty() {
                None
            } else {
                Some(v.iter().sum::<f64>() / v.len() as f64)
            }
        };
        let mut out = serde_json::Map::new();
        for (key, secs) in [("1m", 60.0), ("10m", 600.0)] {
            let sel: Vec<&Sample> = self.fine.iter().filter(|s| t - s.t <= secs).collect();
            let span = sel.first().map(|s| t - s.t).unwrap_or(0.0);
            let v = avg(sel.iter().filter_map(|s| Self::val(s, board)).collect());
            out.insert(key.into(), json!({"hs": v, "span_s": span.min(secs)}));
        }
        for (key, secs) in [("1h", 3600.0), ("1d", 86400.0)] {
            let sel: Vec<&Value> = self
                .coarse
                .iter()
                .filter(|c| f(&c["t"]).is_some_and(|ct| t - ct <= secs))
                .collect();
            let mut v = avg(sel.iter().filter_map(|c| Self::cval(c, board)).collect());
            let span = if v.is_none() {
                // under a minute of history: use what there is
                v = avg(self
                    .fine
                    .iter()
                    .filter_map(|s| Self::val(s, board))
                    .collect());
                self.fine.front().map(|s| t - s.t).unwrap_or(0.0)
            } else {
                t - f(&sel[0]["t"]).unwrap_or(t) + 30.0
            };
            out.insert(key.into(), json!({"hs": v, "span_s": span.min(secs)}));
        }
        out.into()
    }

    fn chip_windows(&self, board: &str) -> Value {
        let t = now();
        let sel: Vec<&BTreeMap<String, f64>> = self
            .fine
            .iter()
            .filter(|s| t - s.t <= 600.0)
            .filter_map(|s| s.chips.get(board))
            .collect();
        let mut sums: BTreeMap<String, f64> = BTreeMap::new();
        for s in &sel {
            for (k, v) in *s {
                *sums.entry(k.clone()).or_default() += v;
            }
        }
        sums.into_iter()
            .map(|(k, v)| (k, json!(v / sel.len() as f64)))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// Each chip's hashrate over the last 10 minutes: `{index: [[t, H/s]]}`,
    /// at most 90 points.
    fn chip_series(&self, board: &str) -> Value {
        let fine: Vec<(f64, &BTreeMap<String, f64>)> = self
            .fine
            .iter()
            .filter_map(|s| Some((s.t, s.chips.get(board)?)))
            .collect();
        let step = fine.len().div_ceil(90).max(1);
        let pts: Vec<&(f64, &BTreeMap<String, f64>)> = fine.iter().step_by(step).collect();
        let mut keys: Vec<String> = pts.iter().flat_map(|(_, m)| m.keys().cloned()).collect();
        keys.sort_by_key(|k| k.parse::<i64>().unwrap_or(0));
        keys.dedup();
        keys.into_iter()
            .map(|k| {
                let v: Vec<Value> = pts
                    .iter()
                    .map(|(t, m)| json!([t.round() as i64, m.get(&k)]))
                    .collect();
                (k, json!(v))
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// The last 10 minutes of 2 s samples, `[[t, H/s]]` (at most 150 points):
    /// the chart until there is an hour of minutes.
    fn fine_series(&self, board: Option<&str>) -> Value {
        let step = self.fine.len().div_ceil(150).max(1);
        json!(
            self.fine
                .iter()
                .step_by(step)
                .map(|s| json!([s.t.round() as i64, Self::val(s, board)]))
                .collect::<Vec<_>>()
        )
    }

    fn series(&self, board: Option<&str>, minutes: u32, step: usize) -> Value {
        let t = now();
        let sel: Vec<&Value> = self
            .coarse
            .iter()
            .filter(|c| f(&c["t"]).is_some_and(|ct| t - ct <= minutes as f64 * 60.0))
            .collect();
        let pts: Vec<Value> = sel
            .chunks(step)
            .map(|chunk| {
                let vals: Vec<f64> = chunk.iter().filter_map(|c| Self::cval(c, board)).collect();
                let last_t = f(&chunk[chunk.len() - 1]["t"]).unwrap_or(0.0) as i64;
                json!([
                    last_t,
                    if vals.is_empty() {
                        None
                    } else {
                        Some(vals.iter().sum::<f64>() / vals.len() as f64)
                    }
                ])
            })
            .collect();
        json!(pts)
    }

    // -- shares, best, found blocks ----------------------------------------

    fn persist(&self, node: &Value, miner: &Value, records: &Records) {
        let best = [f(&node["best_share_difficulty"]), f(&miner["best_share"])]
            .into_iter()
            .flatten()
            .fold(0.0, f64::max);
        let found = node["blocks"].as_array().cloned().unwrap_or_default();
        records.update(|p| {
            if best > f(&p["best_share_all_time"]).unwrap_or(0.0) {
                p["best_share_all_time"] = json!(best);
            }
            merge_found(p, "found_blocks", "found_count", &found, |_| true);
        });
    }

    fn node(&self, node: &Value, hs: f64, records: &Records, target: f64) -> Value {
        if node.is_null() {
            return Value::Null;
        }
        let depth = node["template_merkle_depth"].as_u64();
        let last_t = f(&node["last_template_at"]);
        let p = records.snapshot();
        let mut out = node.clone();
        out["tx_range"] = match depth {
            None => Value::Null,
            Some(0) => json!([1, 1]),
            Some(d) => json!([(1u64 << (d - 1)) + 1, 1u64 << d]),
        };
        out["template_age_s"] = json!(last_t.map(|l| (now() - l).max(0.0) as i64));
        out["shares_per_min"] = json!(self.btc_shares.rate.per_min());
        out["last_share_at"] = json!(self.btc_shares.last_at);
        out["shares_per_min_target"] = json!(target);
        out["best_share_all_time"] = p["best_share_all_time"].clone();
        out["shares_all_time"] = p["shares_all_time"].clone();
        out["found_all_time"] = p["found_blocks"].clone();
        out["found_count"] = json!(
            f(&p["found_count"])
                .unwrap_or(0.0)
                .max(f(&node["blocks_found"]).unwrap_or(0.0))
        );
        out["odds"] = odds(hs, f(&node["network_difficulty"]), 600.0);
        out["hashrate_hs"] = json!(hs);
        out
    }

    /// The pool connection, with shares per minute and how much of this
    /// miner's hashrate the pool credits.
    fn pool(&self, pool: &Value, hs: f64) -> Value {
        if pool.is_null() {
            return Value::Null;
        }
        let derive = |p: &Value| {
            let mut out = p.clone();
            let (acc, rej) = (
                f(&p["accepted"]).unwrap_or(0.0),
                f(&p["rejected"]).unwrap_or(0.0),
            );
            out["reject_pct"] = json!((acc + rej > 0.0).then(|| rej / (acc + rej) * 100.0));
            out["job_age_s"] = json!(f(&p["last_job_at"]).map(|l| (now() - l).max(0.0) as i64));
            out["connected_s"] =
                json!(f(&p["connected_since"]).map(|l| (now() - l).max(0.0) as i64));
            out
        };
        let mut out = derive(pool);
        out["shares_per_min"] = json!(self.pool_rate.per_min());
        out["hashrate_hs"] = json!(hs);
        if !pool["backup"].is_null() {
            out["backup"] = derive(&pool["backup"]);
            out["backup"]["hashrate_hs"] = json!(hs);
        }
        out
    }

    fn bch(&self, bch: &Value, hs: f64, records: &Records, target: f64) -> Value {
        if bch.is_null() {
            return Value::Null;
        }
        let blocks = bch["blocks"].as_array().cloned().unwrap_or_default();
        let p = records.update(|p| {
            if f(&bch["best_share_difficulty"]).unwrap_or(0.0)
                > f(&p["bch_best_share"]).unwrap_or(0.0)
            {
                p["bch_best_share"] = bch["best_share_difficulty"].clone();
            }
            merge_found(p, "bch_found", "bch_found_count", &blocks, |_| true);
        });
        let mut out = bch.clone();
        out["hashrate_hs"] = json!(hs);
        out["best_share_all_time"] = p["bch_best_share"].clone();
        out["found_all_time"] = p["bch_found"].clone();
        out["found_count"] = json!(
            f(&p["bch_found_count"])
                .unwrap_or(0.0)
                .max(f(&bch["blocks_found"]).unwrap_or(0.0))
        );
        out["template_age_s"] =
            json!(f(&bch["last_template_at"]).map(|l| (now() - l).max(0.0) as i64));
        out["shares_per_min"] = json!(self.bch_shares.rate.per_min());
        out["shares_per_min_target"] = json!(target);
        out["last_share_at"] = json!(self.bch_shares.last_at);
        out["shares_all_time"] = p["bch_shares_all_time"].clone();
        out["odds"] = odds(hs, f(&bch["network_difficulty"]), 600.0);
        out
    }

    // -- per-chip health (firmware rules) ------------------------------------

    fn chip_samples(&mut self, board: &str, asics: &[Value]) {
        let t = now();
        let hist = self.chip_hist.entry(board.to_string()).or_default();
        for a in asics {
            let Some(hs) = f(&a["hashrate_ghs"]) else {
                continue;
            };
            let exp = f(&a["expected_ghs"]).unwrap_or(0.0);
            let d = hist.entry(a["index"].as_i64().unwrap_or(-1)).or_default();
            d.push_back((t, hs, f(&a["temperature_c"]), (exp > 0.0).then(|| hs / exp)));
            while d.front().is_some_and(|x| t - x.0 > HEALTH.window_s) {
                d.pop_front();
            }
        }
        // Clock-seconds per chip (the firmware's m_fsec): the share split
        // each chip should earn while the tuner runs chips at different
        // clocks. Restarts with Mujina's counters.
        let total: f64 = asics.iter().filter_map(|a| f(&a["nonces"])).sum();
        let fs = self.chip_fsec.entry(board.to_string()).or_default();
        if fs.t == 0.0 || total < fs.nonces {
            *fs = Fsec {
                t,
                nonces: total,
                f: BTreeMap::new(),
            };
        }
        let dt = (t - fs.t).clamp(0.0, 30.0);
        for a in asics {
            let i = a["index"].as_i64().unwrap_or(-1);
            *fs.f.entry(i).or_default() += f(&a["frequency_mhz"]).unwrap_or(0.0) * dt;
        }
        fs.t = t;
        fs.nonces = total;
    }

    fn chip_temp_series(&self, board: &str) -> Value {
        let Some(hist) = self.chip_hist.get(board) else {
            return json!({});
        };
        hist.iter()
            .map(|(i, d)| {
                let pts: Vec<(f64, f64)> = d.iter().filter_map(|x| Some((x.0, x.2?))).collect();
                let step = (pts.len() / 90).max(1);
                let v: Vec<Value> = pts
                    .iter()
                    .step_by(step)
                    .map(|(t, c)| json!([t.round() as i64, (c * 100.0).round() / 100.0]))
                    .collect();
                (i.to_string(), json!(v))
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// Per-chip health with the firmware rules (`HashrateMonitor::updateHealth`),
    /// plus each chip's 0x4C error share, best share and what the tuner made
    /// of it in its last window.
    fn asic_health(&self, board: &str, asics: &[Value], tuner: &Value) -> Value {
        if asics.is_empty() {
            return json!([]);
        }
        let t = now();
        let empty = ChipHist::new();
        let hist = self.chip_hist.get(board).unwrap_or(&empty);
        let mut avg: BTreeMap<i64, Option<f64>> = BTreeMap::new();
        let mut norm: BTreeMap<i64, Option<f64>> = BTreeMap::new();
        let mut span: BTreeMap<i64, f64> = BTreeMap::new();
        let mean = |v: Vec<f64>| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
        for a in asics {
            let i = a["index"].as_i64().unwrap_or(-1);
            let d = hist.get(&i);
            avg.insert(
                i,
                mean(
                    d.map(|d| d.iter().map(|x| x.1).collect())
                        .unwrap_or_default(),
                ),
            );
            norm.insert(
                i,
                mean(
                    d.map(|d| d.iter().filter_map(|x| x.3).collect())
                        .unwrap_or_default(),
                ),
            );
            span.insert(i, d.and_then(|d| d.front()).map(|x| t - x.0).unwrap_or(0.0));
        }
        let n = asics.len() as f64;
        let total: f64 = asics.iter().filter_map(|a| f(&a["nonces"])).sum();
        let empty_f = BTreeMap::new();
        let fsec = self.chip_fsec.get(board).map(|x| &x.f).unwrap_or(&empty_f);
        let fsum: f64 = fsec.values().sum();
        let tchips: BTreeMap<i64, &Value> = tuner["chips"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| Some((c["index"].as_i64()?, c)))
            .collect();
        let rows: Vec<Value> = asics
            .iter()
            .map(|a| {
                let i = a["index"].as_i64().unwrap_or(-1);
                let r = norm[&i];
                let others: Vec<f64> = norm
                    .iter()
                    .filter(|(k, v)| **k != i && v.is_some_and(|x| x != 0.0))
                    .filter_map(|(_, v)| *v)
                    .collect();
                let reference = mean(others);
                let vs_peers = r.zip(reference).filter(|(r, x)| *r != 0.0 && *x != 0.0).map(|(r, x)| (r / x - 1.0) * 100.0);
                let vs_exp = r.filter(|r| *r != 0.0).map(|r| (r - 1.0) * 100.0);
                let p = if fsum > 0.0 {
                    fsec.get(&i).copied().unwrap_or(0.0) / fsum
                } else if n > 0.0 {
                    1.0 / n
                } else {
                    0.0
                };
                let e = total * p;
                let sd = (total * p * (1.0 - p)).sqrt();
                let nonces = f(&a["nonces"]).unwrap_or(0.0);
                let z = (e >= HEALTH.min_expected && sd > 0.0).then(|| (nonces - e) / sd);
                let sp = span[&i];
                let hr_lvl = match vs_peers {
                    Some(v) if sp >= HEALTH.min_span_s => {
                        if v <= HEALTH.hr_crit_pct {
                            2
                        } else if v <= HEALTH.hr_warn_pct {
                            1
                        } else {
                            0
                        }
                    }
                    _ => 0,
                };
                let z_lvl = match z {
                    Some(z) if z <= HEALTH.z_crit => 2,
                    Some(z) if z <= HEALTH.z_warn => 1,
                    _ => 0,
                };
                let level = hr_lvl.max(z_lvl);
                let okg = f(&a["hashrate_ghs"]);
                let errg = f(&a["error_ghs"]);
                let err_pct = okg
                    .zip(errg)
                    .filter(|(o, e)| o + e > 0.0)
                    .map(|(o, e)| e / (o + e) * 100.0);
                let err_level = match err_pct {
                    Some(p) if p > HEALTH.err_crit_pct => 2,
                    Some(p) if p > HEALTH.err_warn_pct => 1,
                    _ => 0,
                };
                let tc = tchips.get(&i);
                json!({
                    "index": i, "address": a["address"], "freq_mhz": a["frequency_mhz"],
                    "temp_c": a["temperature_c"], "hs_now": okg.map(|g| g * 1e9),
                    "avg10m_hs": avg[&i].filter(|v| *v != 0.0).map(|v| v * 1e9),
                    "expected_hs": f(&a["expected_ghs"]).map(|g| g * 1e9),
                    "vs_peers_pct": vs_peers, "vs_expected_pct": vs_exp, "span_s": sp,
                    "nonces": a["nonces"], "hw_errors": a["hw_errors"],
                    "nonce_share": if total > 0.0 { Some(nonces / total) } else { None },
                    "share_exp_pct": p * 100.0, "z": z,
                    "error_hs": errg.map(|g| g * 1e9), "err_pct": err_pct, "err_level": err_level,
                    "best_difficulty": a["best_difficulty"],
                    "version_rolling_hz": a["version_rolling_hz"],
                    "level": level, "status": STATUS[level],
                    "reason": if level == 0 { Value::Null } else if hr_lvl >= z_lvl { json!("hashrate") } else { json!("shares") },
                    "tuner": tc.map(|c| json!({"trim_mhz": c["trim_mhz"], "ratio": c["ratio"], "err_pct": c["err_pct"], "status": c["status"], "vr_hz": c["vr_hz"]})),
                })
            })
            .collect();
        json!(rows)
    }
}

/// Merge newly reported found blocks into the records (newest 50 kept).
fn merge_found(
    p: &mut Value,
    list_key: &str,
    count_key: &str,
    blocks: &[Value],
    keep: impl Fn(&Value) -> bool,
) {
    let mut known: BTreeMap<String, Value> = p[list_key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| Some((b["hash"].as_str()?.to_string(), b.clone())))
        .collect();
    let mut count = f(&p[count_key]).unwrap_or(known.len() as f64);
    for b in blocks.iter().filter(|b| keep(b)) {
        let Some(h) = b["hash"].as_str() else {
            continue;
        };
        let entry = known.entry(h.to_string()).or_insert_with(|| {
            count += 1.0;
            json!({})
        });
        if let (Some(e), Some(n)) = (entry.as_object_mut(), b.as_object()) {
            for (k, v) in n {
                e.insert(k.clone(), v.clone());
            }
        }
    }
    let mut list: Vec<Value> = known.into_values().collect();
    list.sort_by(|a, b| {
        f(&b["found_at"])
            .unwrap_or(0.0)
            .total_cmp(&f(&a["found_at"]).unwrap_or(0.0))
    });
    list.truncate(50);
    p[list_key] = json!(list);
    p[count_key] = json!(count);
}

pub fn health_summary(boards: &[Value]) -> Value {
    let chips: Vec<&Value> = boards
        .iter()
        .flat_map(|b| b["asics"].as_array().into_iter().flatten())
        .collect();
    let count = |pred: &dyn Fn(&Value) -> bool| chips.iter().filter(|c| pred(c)).count();
    json!({
        "chips": chips.len(),
        "drift": count(&|c| c["level"] == 1),
        "errors": count(&|c| c["level"] == 0 && c["err_level"] == 2),
        "check": count(&|c| c["level"] == 2),
        "measuring": count(&|c| f(&c["span_s"]).unwrap_or(0.0) < HEALTH.min_span_s),
        "rules": HEALTH,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solo_odds() {
        // 1% of the network: 1% per block
        let o = odds(1e18, Some(1e18 * 600.0 / 2f64.powi(32) / 0.01 / 1e0), 600.0);
        assert!((o["per_block"].as_f64().unwrap() - 0.01).abs() < 1e-9);
        assert!(odds(0.0, Some(1.0), 600.0).is_null());
        assert!(odds(1.0, None, 600.0).is_null());
    }

    #[test]
    fn found_blocks_merge_and_count() {
        let mut p = json!({});
        let b1 = json!({"hash": "a", "found_at": 1});
        merge_found(&mut p, "l", "c", std::slice::from_ref(&b1), |_| true);
        merge_found(
            &mut p,
            "l",
            "c",
            &[b1, json!({"hash": "b", "found_at": 2})],
            |_| true,
        );
        assert_eq!(p["c"], 2.0);
        assert_eq!(p["l"][0]["hash"], "b");
    }

    fn asic(i: i64, ghs: f64, exp: f64, nonces: f64, mhz: f64) -> Value {
        json!({"index": i, "hashrate_ghs": ghs, "expected_ghs": exp, "nonces": nonces,
               "frequency_mhz": mhz, "error_ghs": 0.0, "temperature_c": 55.0})
    }

    #[test]
    fn weak_chip_is_flagged_on_shares() {
        let mut m = MinerPoller::new(&Records::in_memory());
        let asics = vec![
            asic(0, 1500.0, 1500.0, 10_000.0, 777.0),
            asic(1, 1500.0, 1500.0, 10_000.0, 777.0),
            asic(2, 1500.0, 1500.0, 10_000.0, 777.0),
            asic(3, 1500.0, 1500.0, 8_000.0, 777.0),
        ];
        m.chip_samples("b", &asics);
        let rows = m.asic_health("b", &asics, &Value::Null);
        assert_eq!(rows[3]["status"], "check");
        assert_eq!(rows[3]["reason"], "shares");
        assert_eq!(rows[0]["status"], "ok");
    }

    #[test]
    fn fleet_day_average_skips_minutes_with_no_board() {
        let mut m = MinerPoller::new(&Records::in_memory());
        let t0 = now() - 12.0 * 3600.0;
        let board = json!([{"name": "b", "hashrate_hs": 7.0e12}]);
        // 6 h with Mujina up and no board, then 6 h hashing at 7 TH/s
        for i in 0..(12 * 60) {
            let t = t0 + i as f64 * 60.0;
            if i < 6 * 60 {
                m.record(t, Some(0.0), &[]);
            } else {
                m.record(t, Some(7.0e12), board.as_array().unwrap());
            }
        }
        let fleet = m.windows(None)["1d"]["hs"].as_f64().unwrap();
        let one = m.windows(Some("b"))["1d"]["hs"].as_f64().unwrap();
        assert!((fleet - 7.0e12).abs() < 1.0, "fleet 1d {fleet}");
        assert!((fleet - one).abs() < 1.0);
    }
}
