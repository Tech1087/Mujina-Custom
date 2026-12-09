//! peer-guard on the page (`GET /console/peer-guard`): what the ban guard in
//! `deploy/peer-guard` keeps on the three nodes, read from its own files
//! (`<state>/peer-guard/blacklist.json` and `goodpeers.json`), its systemd units
//! and its journal. Read only: bans are made and lifted with `peer-guard.py`
//! on the box (a page with no password shouldn't be able to unban anyone).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use super::now;

/// Active bans and history rows sent to the page at most.
const MAX_ACTIVE: usize = 400;
const MAX_RECENT: usize = 40;
const MAX_GOOD: usize = 12;
const MAX_ACTIVITY: usize = 60;
/// The page polls every 30 s; several viewers share one read.
const CACHE_S: f64 = 10.0;

static CACHE: Mutex<Option<(f64, Value)>> = Mutex::new(None);

/// Where peer-guard keeps its record: `MUJINA_PEER_GUARD_DIR`, else
/// `<MUJINA_STATE_DIR>/peer-guard` (what the installer sets up).
fn setup_dir() -> PathBuf {
    std::env::var_os("MUJINA_PEER_GUARD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::state_dir().join("peer-guard"))
}

fn state_file() -> PathBuf {
    std::env::var_os("PEER_GUARD_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| setup_dir().join("state.json"))
}

/// peer-guard is on this box (its unit or its record): the Peers tab shows.
pub fn installed() -> bool {
    Path::new("/etc/systemd/system/peer-guard.service").exists()
        || setup_dir().join("blacklist.json").exists()
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

fn mtime(p: &Path) -> Option<f64> {
    let m = std::fs::metadata(p).ok()?.modified().ok()?;
    m.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

/// "2026-11-27T18:44:11Z" (peer-guard's own format) to seconds since the epoch.
fn iso_ts(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, se) = (n(11..13)?, n(14..16)?, n(17..19)?);
    // days from 1970-01-01 (Howard Hinnant's days_from_civil)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

fn is_active(e: &Value, t: f64) -> bool {
    e["banned_until"].as_f64().unwrap_or(0.0) > t && !e["lifted"].as_bool().unwrap_or(false)
}

/// One ban as the page shows it.
fn slim(e: &Value, t: f64) -> Value {
    let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("");
    let status = if e["lifted"].as_bool().unwrap_or(false) {
        "lifted"
    } else if is_active(e, t) {
        "active"
    } else {
        "expired"
    };
    json!({
        "ip": s("ip"), "node": s("node"), "rule": s("rule"), "reason": s("reason"),
        "evidence": s("evidence").chars().take(300).collect::<String>(),
        "subver": s("subver").chars().take(80).collect::<String>(),
        "times": e["times"].as_u64().unwrap_or(1),
        "banned_at": iso_ts(s("banned_at")), "until": e["banned_until"].as_f64(),
        "first_seen": iso_ts(s("first_seen")),
        "imported": !s("imported").is_empty() || s("evidence").starts_with("imported from"),
        "manual": s("rule") == "manual",
        "status": status,
    })
}

/// The units: installed, timer on, the last run's result, when the next is.
async fn units() -> Value {
    let out = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::process::Command::new("systemctl")
            .args([
                "show",
                "--no-pager",
                "--timestamp=unix",
                "-p",
                "Id,LoadState,ActiveState,UnitFileState,Result,ExecMainExitTimestamp,NextElapseUSecRealtime,LastTriggerUSec",
                "peer-guard.service",
                "peer-guard.timer",
            ])
            .output(),
    )
    .await;
    let Ok(Ok(out)) = out else { return Value::Null };
    let mut m = serde_json::Map::new();
    for block in String::from_utf8_lossy(&out.stdout).trim().split("\n\n") {
        let d: BTreeMap<&str, &str> = block.lines().filter_map(|l| l.split_once('=')).collect();
        let Some(id) = d.get("Id").copied() else {
            continue;
        };
        let g = |k: &str| d.get(k).copied().filter(|v| !v.is_empty());
        // "@1795806255" with --timestamp=unix; a date string otherwise
        let ts = |k: &str| g(k).and_then(|v| v.trim_start_matches('@').parse::<f64>().ok());
        m.insert(
            id.trim_end_matches(".service")
                .trim_end_matches(".timer")
                .to_string()
                + if id.ends_with(".timer") { "_timer" } else { "" },
            json!({
                "loaded": g("LoadState") == Some("loaded"),
                "active": g("ActiveState"), "enabled": g("UnitFileState"), "result": g("Result"),
                "exited": ts("ExecMainExitTimestamp"), "next": ts("NextElapseUSecRealtime"),
                "last": ts("LastTriggerUSec"),
            }),
        );
    }
    Value::Object(m)
}

/// peer-guard's own lines from the journal (bans, redials, errors): newest last.
async fn activity() -> Vec<Value> {
    let out = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::process::Command::new("journalctl")
            .args([
                "-u",
                "peer-guard.service",
                "--no-pager",
                "-o",
                "short-unix",
                "--since",
                "-7d",
                "-n",
                "3000",
            ])
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await;
    let Ok(Ok(out)) = out else { return vec![] };
    let text = String::from_utf8_lossy(&out.stdout);
    const KEEP: &[&str] = &[
        "BAN ",
        "RE-BAN ",
        "DIAL ",
        "UNBAN",
        "LIFT",
        "ALLOW",
        "ERROR",
        "SKIP",
        "LIMIT",
        "RECONNECT",
        "DROP ",
        "KEEP ",
        "WARN",
        "CLEAR ",
        "CONCENTRATION",
    ];
    let mut v: Vec<Value> = text
        .lines()
        .filter_map(|l| {
            // "1795806255.123456 host python3[1234]: BAN btc 192.0.2.4 ..."
            let (ts, rest) = l.split_once(' ')?;
            let ts = ts.parse::<f64>().ok()?;
            let msg = rest.split_once(": ")?.1.trim();
            KEEP.iter()
                .any(|k| msg.starts_with(k))
                .then(|| json!({"t": ts, "msg": msg.chars().take(300).collect::<String>()}))
        })
        .collect();
    let skip = v.len().saturating_sub(MAX_ACTIVITY);
    v.drain(..skip);
    v
}

fn build(units: Value, activity: Vec<Value>) -> Value {
    let dir = setup_dir();
    let bl_path = dir.join("blacklist.json");
    let Some(bl) = read_json(&bl_path) else {
        return json!({
            "installed": units.get("peer-guard").is_some_and(|u| u["loaded"] == true),
            "record": false, "dir": dir, "units": units, "activity": activity,
        });
    };
    let t = now();
    let entries: Vec<&Value> = bl["entries"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let mut active: Vec<&Value> = entries
        .iter()
        .copied()
        .filter(|e| is_active(e, t))
        .collect();
    let at = |e: &Value| iso_ts(e["banned_at"].as_str().unwrap_or("")).unwrap_or(0);
    active.sort_by_key(|e| std::cmp::Reverse(at(e)));

    // counts: per node, per rule; new in the last day (imports and
    // re-applied bans keep their own time)
    let mut per_node: BTreeMap<String, u64> = BTreeMap::new();
    let mut per_rule: BTreeMap<String, u64> = BTreeMap::new();
    for e in &active {
        *per_node
            .entry(e["node"].as_str().unwrap_or("?").into())
            .or_default() += 1;
        *per_rule
            .entry(e["rule"].as_str().unwrap_or("?").into())
            .or_default() += 1;
    }
    let day = (t - 86_400.0) as i64;
    let new_day = entries.iter().filter(|e| at(e) >= day).count();
    let repeat = active
        .iter()
        .filter(|e| e["times"].as_u64().unwrap_or(1) > 1)
        .count();

    let mut recent: Vec<&Value> = entries.clone();
    recent.sort_by_key(|e| {
        std::cmp::Reverse(at(e).max(iso_ts(e["lifted_at"].as_str().unwrap_or("")).unwrap_or(0)))
    });

    let good = read_json(&dir.join("goodpeers.json")).unwrap_or(Value::Null);
    let good: serde_json::Map<String, Value> = ["btc", "bch"]
        .iter()
        .map(|k| {
            let list = good[*k].as_array().cloned().unwrap_or_default();
            let n = list.len();
            let top: Vec<Value> = list
                .into_iter()
                .take(MAX_GOOD)
                .map(|g| {
                    json!({
                        "addr": g["addr"], "score": g["score"], "subver": g["subver"],
                        "ping_ms": g["ping_ms"], "hours": g["hours_connected"], "kind": g["kind"],
                        "last_seen": g["last_seen_ts"], "last_block": g["last_block"].as_str().and_then(iso_ts),
                        "imported": g.get("imported").is_some(),
                    })
                })
                .collect();
            (k.to_string(), json!({"count": n, "top": top}))
        })
        .collect();

    json!({
        "installed": true, "record": true, "dir": dir,
        "units": units,
        "last_run": mtime(&state_file()),
        "rules": bl["rules"],
        "never_ban": bl["never_ban"],
        "watch_subnets": bl["watch_subnets"],
        "counts": {
            "active": active.len(), "per_node": per_node, "per_rule": per_rule,
            "new_day": new_day, "repeat": repeat, "on_record": entries.len(),
        },
        "active": active.iter().take(MAX_ACTIVE).map(|e| slim(e, t)).collect::<Vec<_>>(),
        "active_more": active.len().saturating_sub(MAX_ACTIVE),
        "recent": recent.iter().take(MAX_RECENT).map(|e| slim(e, t)).collect::<Vec<_>>(),
        "good": good,
        "activity": activity,
        // peer-guard's own report (every pass): bans per day and rule,
        // repeat offenders, worst networks and agents, concentration
        // warnings, stale outgoing peers dropped
        "report": read_json(&dir.join("peer-guard-report.json")),
        "now": t,
    })
}

/// Everything the Peers page shows (cached a few seconds).
pub async fn view() -> Value {
    let t = now();
    if let Some((at, v)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && t - at < CACHE_S
    {
        return v.clone();
    }
    let (u, a) = tokio::join!(units(), activity());
    let v = build(u, a);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((t, v.clone()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_times_match_peer_guard() {
        assert_eq!(iso_ts("1970-01-01T00:00:00Z"), Some(0));
        // banned_at / banned_until of one entry in a real record
        assert_eq!(iso_ts("2026-11-28T18:44:11Z"), Some(1_795_891_451));
        assert_eq!(iso_ts("2024-02-29T12:00:00Z"), Some(1_709_208_000));
        assert_eq!(iso_ts("nonsense"), None);
    }

    #[test]
    fn reads_a_record() {
        let dir = std::env::temp_dir().join(format!("pg-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = now() as i64;
        let rec = json!({"rules": {"silent": true}, "never_ban": [], "watch_subnets": [], "entries": [
            {"ip": "1.2.3.4", "node": "btc", "rule": "silent", "reason": "quiet", "banned_at": "2026-11-27T18:44:11Z",
             "banned_until": t + 3600, "times": 2, "lifted": false},
            {"ip": "5.6.7.8", "node": "bch", "rule": "wrong_chain", "banned_at": "2026-11-20T00:00:00Z",
             "banned_until": t - 10, "lifted": false},
            {"ip": "9.9.9.9", "node": "bch", "rule": "manual", "banned_at": "2026-11-26T00:00:00Z",
             "banned_until": t + 99, "lifted": true}]});
        std::fs::write(dir.join("blacklist.json"), rec.to_string()).unwrap();
        // SAFETY: tests in this module don't read the environment concurrently.
        unsafe { std::env::set_var("MUJINA_PEER_GUARD_DIR", &dir) };
        let v = build(Value::Null, vec![]);
        unsafe { std::env::remove_var("MUJINA_PEER_GUARD_DIR") };
        assert_eq!(v["counts"]["active"], 1);
        assert_eq!(v["counts"]["per_node"]["btc"], 1);
        assert_eq!(v["counts"]["repeat"], 1);
        assert_eq!(v["active"][0]["ip"], "1.2.3.4");
        let st: Vec<&str> = v["recent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["status"].as_str().unwrap())
            .collect();
        assert_eq!(st, ["active", "lifted", "expired"]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
