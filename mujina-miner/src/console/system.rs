//! The machine: CPU, temperatures, memory, disks (and the node folders),
//! network, the systemd services and the two daemons' processes. Linux only
//! (`/proc`, `/sys`, `systemctl`); elsewhere the fields come back empty.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::now;

fn read(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

fn read_int(p: impl AsRef<Path>) -> Option<i64> {
    read(p)?.trim().parse().ok()
}

fn list(dir: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|r| {
            r.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Units the System page and the debug bundle show.
pub const UNITS: &[&str] = &[
    "bitcoind.service",
    "bchn.service",
    "mujina.service",
    "mujina-watchdog.timer",
    "peer-guard.timer",
    "cpu-performance.service",
];

#[derive(Default)]
pub struct SystemPoller {
    cpu_prev: BTreeMap<String, (u64, u64)>,
    net_prev: Option<(String, f64, u64, u64)>,
    proc_prev: BTreeMap<String, (i64, f64, u64)>,
    disk_at: f64,
    dirs: Value,
    svc_at: f64,
    services: Vec<Value>,
    static_info: Value,
}

impl SystemPoller {
    pub fn new() -> Self {
        let model = read("/proc/cpuinfo").and_then(|t| {
            t.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
        });
        let os = read("/etc/os-release").and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_string())
        });
        let host = read("/proc/sys/kernel/hostname").map(|s| s.trim().to_string());
        let kernel = read("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string());
        Self {
            static_info: json!({
                "hostname": host, "cpu_model": model,
                "cores": std::thread::available_parallelism().map(|n| n.get()).ok(),
                "os": os, "kernel": kernel, "arch": std::env::consts::ARCH,
            }),
            dirs: json!({}),
            ..Default::default()
        }
    }

    pub async fn poll(&mut self, node_dirs: &NodeDirs) -> Value {
        let t = now();
        let mut out = self.static_info.clone();
        out["ip"] = json!(lan_ip());
        out["uptime_s"] = json!(
            read("/proc/uptime").and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        );
        out["load"] = json!(
            read("/proc/loadavg")
                .map(|s| s
                    .split_whitespace()
                    .take(3)
                    .filter_map(|x| x.parse::<f64>().ok())
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
        out["cpu"] = self.cpu();
        out["freq"] = freq();
        out["temps"] = temps();
        out["memory"] = mem();
        out["disks"] = self.disks(t, node_dirs).await;
        out["net"] = self.net(t);
        if t - self.svc_at >= 5.0 {
            self.svc_at = t;
            self.services = services().await;
        }
        out["services"] = json!(self.services);
        let main = [
            ("bitcoin-node", "bitcoind.service"),
            ("mujina-minerd", "mujina.service"),
            ("bchn", "bchn.service"),
        ];
        let mut pids: BTreeMap<String, i64> = BTreeMap::new();
        for (k, unit) in main {
            if let Some(pid) = self
                .services
                .iter()
                .find(|u| u["unit"] == unit)
                .and_then(|u| u["pid"].as_i64())
            {
                pids.insert(k.to_string(), pid);
            }
        }
        out["processes"] = self.procs(t, pids);
        out
    }

    fn cpu(&mut self) -> Value {
        let mut rows: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for line in read("/proc/stat").unwrap_or_default().lines() {
            if !line.starts_with("cpu") {
                continue;
            }
            let mut p = line.split_whitespace();
            let name = p.next().unwrap_or("").to_string();
            let vals: Vec<u64> = p.filter_map(|x| x.parse().ok()).collect();
            let idle = vals.get(3).copied().unwrap_or(0) + vals.get(4).copied().unwrap_or(0);
            rows.insert(name, (vals.iter().sum(), idle));
        }
        let mut out = json!({"total": null, "per_core": []});
        if !self.cpu_prev.is_empty() {
            let pct = |k: &str| -> Option<f64> {
                let (a, b) = (self.cpu_prev.get(k)?, rows.get(k)?);
                let dt = b.0.saturating_sub(a.0) as f64;
                let di = b.1.saturating_sub(a.1) as f64;
                Some(if dt > 0.0 {
                    (100.0 * (dt - di) / dt).clamp(0.0, 100.0)
                } else {
                    0.0
                })
            };
            out["total"] = json!(pct("cpu"));
            let mut cores: Vec<&String> = rows.keys().filter(|k| *k != "cpu").collect();
            cores.sort_by_key(|k| k[3..].parse::<u32>().unwrap_or(0));
            out["per_core"] = json!(cores.iter().map(|k| pct(k)).collect::<Vec<_>>());
        }
        self.cpu_prev = rows;
        out
    }

    async fn disks(&mut self, t: f64, nd: &NodeDirs) -> Value {
        let mounts: BTreeMap<String, (String, String)> = read("/proc/mounts")
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let p: Vec<&str> = l.split_whitespace().collect();
                (p.len() >= 3).then(|| (p[1].to_string(), (p[0].to_string(), p[2].to_string())))
            })
            .collect();
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        let mut paths = vec![PathBuf::from("/"), PathBuf::from(home)];
        paths.extend(nd.core.iter().cloned());
        paths.extend(nd.bch.iter().cloned());
        let mut out = vec![];
        let mut seen = std::collections::BTreeSet::new();
        for path in paths {
            let mut mp = path.clone();
            while !mounts.contains_key(mp.to_string_lossy().as_ref()) {
                match mp.parent() {
                    Some(p) => mp = p.to_path_buf(),
                    None => break,
                }
            }
            let key = mp.to_string_lossy().into_owned();
            if !seen.insert(key.clone()) || !mp.exists() {
                continue;
            }
            if let Ok(s) = nix::sys::statvfs::statvfs(&mp) {
                let fr = s.fragment_size();
                let (dev, fs) = mounts.get(&key).cloned().unwrap_or_default();
                out.push(json!({
                    "mount": key, "device": dev, "fs": fs,
                    "total": s.blocks() * fr, "free": s.blocks_available() * fr,
                    "used": (s.blocks() - s.blocks_free()) * fr,
                }));
            }
        }
        if t - self.disk_at >= 60.0 {
            self.disk_at = t;
            let nd = nd.clone();
            self.dirs = tokio::task::spawn_blocking(move || {
                let sizes = |base: &Option<PathBuf>, names: &[&str]| -> Value {
                    let Some(base) = base else { return json!({}) };
                    names
                        .iter()
                        .filter(|n| base.join(n).exists())
                        .map(|n| {
                            let p = base.join(n);
                            let size = if p.is_dir() {
                                dir_size(&p)
                            } else {
                                p.metadata().map(|m| m.len()).unwrap_or(0)
                            };
                            (n.to_string(), json!(size))
                        })
                        .collect::<serde_json::Map<_, _>>()
                        .into()
                };
                json!({
                    "bitcoin": sizes(&nd.core_net, &["blocks", "chainstate", "indexes", "mempool.dat"]),
                    "bch": sizes(&nd.bch, &["blocks", "chainstate"]),
                })
            })
            .await
            .unwrap_or_else(|_| json!({}));
        }
        let nvme: Vec<Value> = list("/sys/class/nvme")
            .into_iter()
            .map(|d| {
                let base = format!("/sys/class/nvme/{d}");
                json!({"name": d,
                       "model": read(format!("{base}/model")).unwrap_or_default().trim(),
                       "firmware": read(format!("{base}/firmware_rev")).unwrap_or_default().trim()})
            })
            .collect();
        json!({"mounts": out, "bitcoin": self.dirs["bitcoin"], "bch": self.dirs["bch"], "nvme": nvme})
    }

    fn net(&mut self, t: f64) -> Value {
        let mut dev: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for line in read("/proc/net/dev").unwrap_or_default().lines().skip(2) {
            let Some((name, rest)) = line.split_once(':') else {
                continue;
            };
            let p: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            if p.len() >= 9 {
                dev.insert(name.trim().to_string(), (p[0], p[8]));
            }
        }
        let mut iface = read("/proc/net/route").and_then(|t| {
            t.lines().skip(1).find_map(|l| {
                let p: Vec<&str> = l.split_whitespace().collect();
                (p.len() > 2 && p[1] == "00000000").then(|| p[0].to_string())
            })
        });
        if !iface.as_ref().is_some_and(|i| dev.contains_key(i)) {
            iface = dev
                .iter()
                .filter(|(k, _)| *k != "lo")
                .max_by_key(|(_, v)| v.0 + v.1)
                .map(|(k, _)| k.clone());
        }
        let Some(iface) = iface else {
            return Value::Null;
        };
        let (rx, tx) = dev[&iface];
        let mut out = json!({"iface": iface, "rx_bytes": rx, "tx_bytes": tx, "rx_bps": null, "tx_bps": null,
                             "speed_mbps": read_int(format!("/sys/class/net/{iface}/speed"))});
        if let Some((pi, pt, prx, ptx)) = &self.net_prev
            && *pi == iface
            && t > *pt
        {
            let dt = t - pt;
            out["rx_bps"] = json!((rx.saturating_sub(*prx)) as f64 / dt);
            out["tx_bps"] = json!((tx.saturating_sub(*ptx)) as f64 / dt);
        }
        self.net_prev = Some((iface, t, rx, tx));
        out
    }

    /// CPU, memory and nice of the daemons: systemd's main PID when there is
    /// one, else found by name.
    fn procs(&mut self, t: f64, mut found: BTreeMap<String, i64>) -> Value {
        for pid in list("/proc")
            .into_iter()
            .filter(|p| p.chars().all(|c| c.is_ascii_digit()))
        {
            let comm = read(format!("/proc/{pid}/comm")).unwrap_or_default();
            let comm = comm.trim();
            if (comm == "bitcoin-node" || comm == "mujina-minerd") && !found.contains_key(comm) {
                found.insert(comm.to_string(), pid.parse().unwrap_or(0));
            }
        }
        // SAFETY: sysconf reads a constant; no memory is touched.
        let hz = match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
            n if n > 0 => n as f64,
            _ => 100.0,
        };
        let mut out = serde_json::Map::new();
        for (name, pid) in found {
            let Some(stat) = read(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some((_, rest)) = stat.rsplit_once(')') else {
                continue;
            };
            let f: Vec<&str> = rest.split_whitespace().collect();
            let num = |i: usize| f.get(i).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
            let ticks = (num(11) + num(12)) as u64;
            let cpu = self
                .proc_prev
                .get(&name)
                .filter(|p| p.0 == pid && t > p.1)
                .map(|p| 100.0 * (ticks.saturating_sub(p.2)) as f64 / hz / (t - p.1));
            self.proc_prev.insert(name.clone(), (pid, t, ticks));
            let rss = read(format!("/proc/{pid}/status")).and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("VmRSS:"))
                    .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                    .map(|kb| kb * 1024)
            });
            out.insert(
                name,
                json!({"pid": pid, "cpu_pct": cpu, "rss": rss, "nice": num(16), "threads": num(17),
                       "oom_adj": read_int(format!("/proc/{pid}/oom_score_adj"))}),
            );
        }
        out.into()
    }
}

/// The node folders whose disk use the System page shows.
#[derive(Clone, Default)]
pub struct NodeDirs {
    pub core: Option<PathBuf>,
    pub core_net: Option<PathBuf>,
    pub bch: Option<PathBuf>,
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&p) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

/// The LAN address (no packet is sent).
fn lan_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

fn freq() -> Value {
    let base = "/sys/devices/system/cpu";
    let mut cpus: Vec<String> = list(base)
        .into_iter()
        .filter(|d| {
            d.len() > 3 && d.starts_with("cpu") && d[3..].chars().all(|c| c.is_ascii_digit())
        })
        .collect();
    cpus.sort_by_key(|c| c[3..].parse::<u32>().unwrap_or(0));
    let mhz: Vec<Option<f64>> = cpus
        .iter()
        .map(|c| {
            read_int(format!("{base}/{c}/cpufreq/scaling_cur_freq")).map(|v| v as f64 / 1000.0)
        })
        .collect();
    let s = |f: &str| {
        read(format!("{base}/cpu0/cpufreq/{f}"))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    json!({"mhz": mhz,
           "max_mhz": read_int(format!("{base}/cpu0/cpufreq/cpuinfo_max_freq")).map(|v| v as f64 / 1000.0),
           "governor": s("scaling_governor"), "epp": s("energy_performance_preference"),
           "driver": s("scaling_driver")})
}

fn temps() -> Value {
    let mut out = vec![];
    for h in list("/sys/class/hwmon") {
        let d = format!("/sys/class/hwmon/{h}");
        let chip = read(format!("{d}/name"))
            .map(|s| s.trim().to_string())
            .unwrap_or(h.clone());
        for f in list(&d)
            .into_iter()
            .filter(|f| f.starts_with("temp") && f.ends_with("_input"))
        {
            let Some(v) = read_int(format!("{d}/{f}")) else {
                continue;
            };
            let label = read(format!("{d}/{}", f.replace("_input", "_label")))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| f.split('_').next().unwrap_or("").to_string());
            let crit = read_int(format!("{d}/{}", f.replace("_input", "_crit")));
            out.push(json!({"chip": chip, "label": label, "c": v as f64 / 1000.0,
                            "crit": crit.map(|c| c as f64 / 1000.0)}));
        }
    }
    if out.is_empty() {
        for z in list("/sys/class/thermal")
            .into_iter()
            .filter(|z| z.starts_with("thermal_zone"))
        {
            if let Some(v) = read_int(format!("/sys/class/thermal/{z}/temp")) {
                let ty = read(format!("/sys/class/thermal/{z}/type")).unwrap_or(z.clone());
                out.push(
                    json!({"chip": ty.trim(), "label": z, "c": v as f64 / 1000.0, "crit": null}),
                );
            }
        }
    }
    json!(out)
}

fn mem() -> Value {
    let mut m: BTreeMap<String, u64> = BTreeMap::new();
    for line in read("/proc/meminfo").unwrap_or_default().lines() {
        if let Some((k, v)) = line.split_once(':')
            && let Some(n) = v
                .split_whitespace()
                .next()
                .and_then(|x| x.parse::<u64>().ok())
        {
            m.insert(k.to_string(), n * 1024);
        }
    }
    json!({"total": m.get("MemTotal"), "available": m.get("MemAvailable"),
           "cached": m.get("Cached").unwrap_or(&0) + m.get("Buffers").unwrap_or(&0),
           "swap_total": m.get("SwapTotal"), "swap_free": m.get("SwapFree"), "dirty": m.get("Dirty")})
}

async fn services() -> Vec<Value> {
    const PROPS: &str = "Id,LoadState,ActiveState,SubState,MainPID,Nice,OOMScoreAdjust,IOSchedulingClass,IOSchedulingPriority,NRestarts,ActiveEnterTimestamp,MemoryCurrent,UnitFileState,Result,NextElapseUSecRealtime,LastTriggerUSec";
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new("systemctl")
            .args(["show", "--no-pager", "-p", PROPS])
            .args(UNITS)
            .output(),
    )
    .await;
    let Ok(Ok(out)) = out else { return vec![] };
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .split("\n\n")
        .filter_map(|block| {
            let d: BTreeMap<&str, &str> = block.lines().filter_map(|l| l.split_once('=')).collect();
            let id = *d.get("Id")?;
            if id.is_empty() || d.get("LoadState") == Some(&"not-found") {
                return None;
            }
            let g = |k: &str| d.get(k).copied().filter(|v| !v.is_empty());
            Some(json!({
                "unit": id, "active": g("ActiveState"), "sub": g("SubState"),
                "enabled": g("UnitFileState"),
                "pid": g("MainPID").and_then(|p| p.parse::<i64>().ok()).filter(|p| *p > 0),
                "nice": g("Nice"), "oom": g("OOMScoreAdjust"),
                "io": format!("{}/{}", g("IOSchedulingClass").unwrap_or(""), g("IOSchedulingPriority").unwrap_or("")),
                "restarts": g("NRestarts"), "since": g("ActiveEnterTimestamp"),
                "memory": g("MemoryCurrent").and_then(|m| m.parse::<u64>().ok()),
                "result": g("Result"), "next": g("NextElapseUSecRealtime"), "last": g("LastTriggerUSec"),
            }))
        })
        .collect()
}
