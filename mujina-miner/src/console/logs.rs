//! Logs for the Logs page (Mujina's journal, the nodes' debug.log files) and
//! the debug bundle: every log, the configs (passwords hidden), chip health
//! and status in one text file.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;

/// Follows `journalctl -u <unit>` into a ring buffer (line-number offsets).
pub struct JournalTail {
    pub unit: String,
    inner: Arc<Mutex<(u64, VecDeque<String>)>>,
}

const KEEP: usize = 3000;

impl JournalTail {
    pub fn spawn(unit: String) -> Self {
        let inner = Arc::new(Mutex::new((0u64, VecDeque::new())));
        let (u, buf) = (unit.clone(), inner.clone());
        tokio::spawn(async move {
            loop {
                let child = tokio::process::Command::new("journalctl")
                    .args(["-u", &u, "-f", "-n", "300", "-o", "json", "--no-pager"])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn();
                if let Ok(mut child) = child
                    && let Some(out) = child.stdout.take()
                {
                    let mut lines = tokio::io::BufReader::new(out).lines();
                    while let Ok(Some(raw)) = lines.next_line().await {
                        let Some(line) = journal_line(&raw, true, false) else {
                            continue;
                        };
                        let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
                        g.1.push_back(line);
                        while g.1.len() > KEEP {
                            g.1.pop_front();
                            g.0 += 1;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        Self { unit, inner }
    }

    /// (new offset, lines after `offset`); offset 0 = the last 200 lines.
    pub fn read(&self, offset: u64) -> (u64, Vec<String>) {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let first = g.0;
        let end = first + g.1.len() as u64;
        let start = if offset == 0 || offset > end {
            end.saturating_sub(200).max(first)
        } else {
            offset.max(first)
        };
        (
            end,
            g.1.iter().skip((start - first) as usize).cloned().collect(),
        )
    }
}

/// (new offset, lines) from a growing text file, byte offsets.
pub fn tail_file(path: Option<&Path>, offset: u64) -> (u64, Vec<String>) {
    let Some(path) = path.filter(|p| p.exists()) else {
        return (
            0,
            if offset == 0 {
                vec![format!(
                    "(no log file at {})",
                    path.map(|p| p.display().to_string()).unwrap_or_default()
                )]
            } else {
                vec![]
            },
        );
    };
    let Ok(mut f) = std::fs::File::open(path) else {
        return (0, vec![format!("(cannot open {})", path.display())]);
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::new();
    if offset == 0 || offset > size {
        let start = size.saturating_sub(30_000);
        let _ = f.seek(SeekFrom::Start(start));
        let _ = f.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0);
        }
        let n = lines.len();
        return (size, lines.split_off(n.saturating_sub(300)));
    }
    let _ = f.seek(SeekFrom::Start(offset));
    let _ = f.read_to_end(&mut buf);
    (
        size,
        String::from_utf8_lossy(&buf)
            .lines()
            .map(str::to_string)
            .collect(),
    )
}

// ---------------------------------------------------------------------------
//  Debug bundle
// ---------------------------------------------------------------------------

pub const BUNDLE_HOURS: &[u64] = &[1, 6, 24, 72];

fn ansi() -> Regex {
    Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("valid regex")
}

/// Run a command, its output (stderr too on failure), never failing.
pub async fn cmd(args: &[&str], timeout_s: u64) -> String {
    let run = tokio::process::Command::new(args[0])
        .args(&args[1..])
        .stdin(std::process::Stdio::null())
        .output();
    match tokio::time::timeout(Duration::from_secs(timeout_s), run).await {
        Err(_) => format!("({} took longer than {timeout_s} s)\n", args.join(" ")),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("({} is not installed)\n", args[0])
        }
        Ok(Err(e)) => format!("({} failed: {e})\n", args.join(" ")),
        Ok(Ok(out)) => {
            let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.status.success() {
                s.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            let s = ansi().replace_all(&s, "").into_owned();
            if s.is_empty() {
                "(no output)\n".into()
            } else {
                s
            }
        }
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let head = if lines.len() > n {
        format!("... {} earlier lines left out ...\n", lines.len() - n)
    } else {
        String::new()
    };
    if lines.is_empty() {
        return "(empty)\n".into();
    }
    head + &lines[lines.len().saturating_sub(n)..].join("\n") + "\n"
}

/// Hide passwords, tokens and RPC logins in config text.
pub fn hide_secrets(text: &str) -> String {
    let line_re = Regex::new(r"^(\s*#?\s*)([A-Za-z0-9_.-]+)(\s*=\s*)(.*)$").expect("valid regex");
    let secret = Regex::new(r"(?i)pass|secret|token|rpcauth|rpcuser").expect("valid regex");
    text.lines()
        .map(|line| match line_re.captures(line) {
            Some(c) if secret.is_match(&c[2]) && !c[4].trim().is_empty() => {
                format!("{}{}{}<hidden>", &c[1], &c[2], &c[3])
            }
            _ => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// Lines of a timestamped log (debug.log) from `cutoff` on; undated lines
/// follow the line before them. A log with no dates gives its last lines.
fn file_since(path: &Path, cutoff: f64, max_lines: usize) -> String {
    const MAX_BYTES: u64 = 24 << 20;
    let Ok(mut f) = std::fs::File::open(path) else {
        return format!("(no file at {})\n", path.display());
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(size.saturating_sub(MAX_BYTES)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = ansi()
        .replace_all(&String::from_utf8_lossy(&buf), "")
        .into_owned();
    let mut lines: Vec<&str> = text.lines().collect();
    if size > MAX_BYTES && !lines.is_empty() {
        lines.remove(0);
    }
    let ts = Regex::new(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)").expect("valid regex");
    let dated = lines
        .iter()
        .take(200)
        .chain(lines.iter().rev().take(200))
        .any(|l| ts.is_match(l));
    let mb = size as f64 / 1e6;
    if !dated {
        return format!(
            "({}, {mb:.1} MB; no dates in it, so its last lines)\n",
            path.display()
        ) + &last_lines(&lines.join("\n"), max_lines);
    }
    let cut = time::OffsetDateTime::from_unix_timestamp(cutoff as i64)
        .map(|t| {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                t.year(),
                t.month() as u8,
                t.day(),
                t.hour(),
                t.minute(),
                t.second()
            )
        })
        .unwrap_or_default();
    let mut keep = vec![];
    let mut on = false;
    for l in &lines {
        if let Some(c) = ts.captures(l) {
            on = c[1] >= *cut.as_str();
        }
        if on {
            keep.push(*l);
        }
    }
    format!("({}, {mb:.1} MB; lines from {cut}Z on)\n", path.display())
        + &if keep.is_empty() {
            "(nothing in this window)\n".to_string()
        } else {
            last_lines(&keep.join("\n"), max_lines)
        }
}

async fn journal(unit: &str, cutoff: f64, max_lines: usize) -> String {
    journal_at(unit, cutoff, max_lines, None).await
}

/// The journal of `unit` since `cutoff`, the newest `max_lines` lines, at
/// `priority` and above when given (journalctl `-p`; Mujina's tracing
/// levels map ERROR 3, WARN 4, INFO 5, DEBUG 6, TRACE 7).
async fn journal_at(unit: &str, cutoff: f64, max_lines: usize, priority: Option<u8>) -> String {
    let since = format!("@{}", cutoff as i64);
    let n = max_lines.to_string();
    let mut args = vec![
        "journalctl",
        "-u",
        unit,
        "--since",
        &since,
        "-n",
        &n,
        "-o",
        "json",
        "--no-pager",
        "-q",
    ];
    let p = priority.map(|p| p.to_string());
    if let Some(p) = &p {
        args.extend(["-p", p.as_str()]);
    }
    let raw = cmd(&args, 90).await;
    // Mujina logs through tracing-journald: its levels and fields are
    // journal fields, not part of the message.
    let tracing = unit.starts_with("mujina");
    let lines: Vec<String> = raw
        .lines()
        .map(|l| journal_line(l, tracing, true).unwrap_or_else(|| l.to_string()))
        .collect();
    last_lines(&lines.join("\n"), max_lines)
}

/// One `journalctl -o json` record as a log line: time, level, message and
/// the event's fields (`key=value`). `tracing`: the unit logs through
/// tracing-journald (ERROR 3, WARN 4, INFO 5, DEBUG 6, TRACE 7) rather than
/// syslog priorities.
pub fn journal_line(json: &str, tracing: bool, with_date: bool) -> Option<String> {
    const SKIP: &[&str] = &[
        "MESSAGE",
        "PRIORITY",
        "SYSLOG_IDENTIFIER",
        "SYSLOG_FACILITY",
        "SYSLOG_PID",
        "SYSLOG_TIMESTAMP",
        "SYSLOG_RAW",
        "CODE_FILE",
        "CODE_LINE",
        "CODE_FUNC",
        "TARGET",
        "INVOCATION_ID",
        "MESSAGE_ID",
        "TID",
        "UNIT",
        "USER_UNIT",
        "OBJECT_PID",
    ];
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let o = v.as_object()?;
    let text = |x: &serde_json::Value| -> String {
        match x {
            serde_json::Value::String(s) => s.clone(),
            // journald gives non-UTF-8 values as byte arrays
            serde_json::Value::Array(a) => String::from_utf8_lossy(
                &a.iter()
                    .filter_map(|b| b.as_u64().map(|b| b as u8))
                    .collect::<Vec<_>>(),
            )
            .into_owned(),
            other => other.to_string(),
        }
    };
    let msg = o.get("MESSAGE").map(text).unwrap_or_default();
    let prio: u8 = o
        .get("PRIORITY")
        .map(text)
        .and_then(|p| p.parse().ok())
        .unwrap_or(6);
    let level = match (tracing, prio) {
        (_, 0..=3) => "ERROR",
        (_, 4) => "WARN ",
        (true, 5) | (false, 5..=6) => "INFO ",
        (true, 6) => "DEBUG",
        _ => {
            if tracing {
                "TRACE"
            } else {
                "DEBUG"
            }
        }
    };
    let ts = o
        .get("__REALTIME_TIMESTAMP")
        .map(text)
        .and_then(|t| t.parse::<i64>().ok())
        .and_then(|us| time::OffsetDateTime::from_unix_timestamp(us / 1_000_000).ok())
        .map(|t| {
            if with_date {
                format!(
                    "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                    t.year(),
                    t.month() as u8,
                    t.day(),
                    t.hour(),
                    t.minute(),
                    t.second()
                )
            } else {
                format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
            }
        })
        .unwrap_or_default();
    let mut fields: Vec<String> = o
        .iter()
        .filter(|(k, _)| !k.starts_with('_') && !SKIP.contains(&k.as_str()))
        .filter(|(k, _)| !(k.starts_with("SPAN_") && k.ends_with("_NAME")))
        .map(|(k, x)| {
            let val = text(x);
            let val = if val.contains(' ') {
                format!("{val:?}")
            } else {
                val
            };
            format!("{}={val}", k.to_lowercase())
        })
        .collect();
    fields.sort();
    let mut line = format!("{ts} {level} {msg}");
    if !fields.is_empty() {
        line.push_str("  ");
        line.push_str(&fields.join(" "));
    }
    Some(line)
}

/// The data without the long chart series.
fn slim(v: &Value) -> Value {
    match v {
        Value::Object(m) => m
            .iter()
            .filter(|(k, _)| {
                !(k.starts_with("series") || *k == "chip_series" || *k == "chip_temp_series")
            })
            .map(|(k, v)| (k.clone(), slim(v)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(a) => a.iter().map(slim).collect::<Vec<_>>().into(),
        _ => v.clone(),
    }
}

/// Everything the bundle needs to know about this machine.
pub struct BundleContext {
    pub data: Value,
    pub summary: String,
    pub env_path: PathBuf,
    pub core_conf: Option<PathBuf>,
    pub core_datadir: Option<PathBuf>,
    pub core_debug_log: Option<PathBuf>,
    pub bch_dir: Option<PathBuf>,
    pub journal_unit: Option<String>,
    pub repo: PathBuf,
}

pub async fn build_bundle(hours: u64, ctx: BundleContext) -> (String, String) {
    let hours = if BUNDLE_HOURS.contains(&hours) {
        hours
    } else {
        24
    };
    let t = super::now();
    let cutoff = t - hours as f64 * 3600.0;
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "host".into());
    let mut parts = vec![];
    let mut sec = |title: &str, body: String| {
        let body = if body.ends_with('\n') {
            body
        } else {
            body + "\n"
        };
        parts.push(format!(
            "\n{}\n {title}\n{}\n{body}",
            "=".repeat(78),
            "=".repeat(78)
        ));
    };
    let stamp = cmd(&["date", "+%Y-%m-%d %H:%M:%S %Z"], 5).await;
    let head = format!(
        "Mining debug bundle\n  host       {host}\n  made       {}  window     the last {hours} h of logs\n  mujina     v{}\nPasswords and RPC credentials are hidden. Payout addresses and peer IP addresses are not.\nSections: summary (nodes, boards, every chip), services, configuration,\nmachine, logs (Mujina, watchdog, Bitcoin Core, BCHN, kernel), then the web UI's data.\n",
        stamp,
        env!("CARGO_PKG_VERSION")
    );
    let ctl = PathBuf::from("/usr/local/bin/mujinactl");
    if ctl.exists() {
        sec(
            "Health check (mujinactl check)",
            cmd(&[&ctl.to_string_lossy(), "check", "--no-color"], 120).await,
        );
    }
    sec("Summary", ctx.summary.clone());
    let units = [
        "bitcoind",
        "bchn",
        "mujina",
        "mujina-watchdog.timer",
        "mujina-watchdog.service",
        "peer-guard.timer",
        "peer-guard.service",
        "ufw",
    ];
    let mut a = vec!["systemctl", "status", "--no-pager", "-n", "0", "-l"];
    a.extend(units);
    sec("Services (systemctl status)", cmd(&a, 30).await);
    let mut a = vec!["systemctl", "cat", "--no-pager"];
    a.extend(units);
    sec(
        "Service files (systemctl cat, with drop-ins)",
        hide_secrets(&cmd(&a, 30).await),
    );
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_else(|_| "(missing)".into());
    sec(
        &format!("mujina.env ({})", ctx.env_path.display()),
        hide_secrets(&read(&ctx.env_path)),
    );
    if let Some(c) = &ctx.core_conf {
        sec(
            &format!("Bitcoin Core bitcoin.conf ({})", c.display()),
            hide_secrets(&read(c)),
        );
    }
    for (label, dir) in [("BCHN", &ctx.bch_dir)] {
        if let Some(d) = dir {
            let c = d.join("bitcoin.conf");
            if c.exists() {
                sec(
                    &format!("{label} bitcoin.conf ({})", c.display()),
                    hide_secrets(&read(&c)),
                );
            }
        }
    }
    let exe = std::env::current_exe().ok();
    let mut versions = format!(
        "Mujina folder  {}\nMujina binary  {} (v{})\n",
        ctx.repo.display(),
        exe.as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        env!("CARGO_PKG_VERSION")
    );
    versions.push_str(&format!(
        "Core schemas   {}\n",
        crate::job_source::bitcoin_ipc::supported_core_versions()
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    ));
    let bch_bin = std::fs::read_to_string("/etc/systemd/system/bchn.service")
        .ok()
        .and_then(|u| {
            u.lines()
                .find_map(|l| l.strip_prefix("ExecStart="))
                .and_then(|l| l.split_whitespace().next().map(str::to_string))
        });
    if let Some(b) = bch_bin.filter(|b| Path::new(b).exists()) {
        let v = cmd(&[&b, "-version"], 10).await;
        versions.push_str(&format!(
            "BCHN           {}\n",
            v.lines().next().unwrap_or("")
        ));
    }
    versions.push_str(&cmd(&["uname", "-a"], 5).await);
    sec("Versions", versions);

    let mut df = vec!["df".to_string(), "-h".into(), "/".into()];
    for d in [&ctx.core_datadir, &ctx.bch_dir].into_iter().flatten() {
        if d.is_dir() {
            df.push(d.display().to_string());
        }
    }
    let df: Vec<&str> = df.iter().map(String::as_str).collect();
    sec(
        "Machine",
        [
            "$ uptime\n".to_string(),
            cmd(&["uptime"], 5).await,
            "\n$ free -m\n".into(),
            cmd(&["free", "-m"], 5).await,
            "\n$ df -h / and the node folders\n".into(),
            cmd(&df, 10).await,
            "\n$ lsusb (c0de:caf2 NerdQX on nerdqx-raw, c0de:caf1 NerdQAxe++ on nerdqaxe-raw, 303a:1001 ESP32-S3 on stock firmware or in its bootloader)\n".into(),
            cmd(&["lsusb"], 10).await,
            "\n$ ls -l /dev/ttyACM* /dev/serial/by-id\n".into(),
            cmd(&["bash", "-c", "ls -l /dev/ttyACM* /dev/serial/by-id/ 2>&1"], 5).await,
            "\n$ cpu governor / energy preference\n".into(),
            cmd(
                &["bash", "-c", "grep -H . /sys/devices/system/cpu/cpu*/cpufreq/{scaling_governor,energy_performance_preference} 2>&1"],
                5,
            )
            .await,
        ]
        .concat(),
    );
    let since = format!("@{}", cutoff as i64);
    let kern = cmd(
        &[
            "journalctl",
            "-k",
            "--since",
            &since,
            "-o",
            "short-iso",
            "--no-pager",
            "-q",
        ],
        60,
    )
    .await;
    let re =
        Regex::new(r"(?i)usb|ttyACM|cdc_acm|oom|out of memory|thermal|throttl|nvme|i/o error|ext4")
            .expect("valid regex");
    let kern: Vec<&str> = kern.lines().filter(|l| re.is_match(l)).collect();
    sec(
        &format!("Kernel: USB, memory, thermal and disk messages (last {hours} h)"),
        if kern.is_empty() {
            "(none)\n".into()
        } else {
            last_lines(&kern.join("\n"), 2000)
        },
    );
    match &ctx.journal_unit {
        Some(u) => {
            // At debug level the full log fills its cap in under an hour,
            // so the whole window's info, warnings and errors (board
            // reconnects among them) come first, on their own.
            sec(
                &format!("Mujina log, info and above (journal, last {hours} h)"),
                journal_at(u, cutoff, 20000, Some(5)).await,
            );
            sec(
                &format!("Mujina log, every level (journal, last {hours} h, newest 40000 lines)"),
                journal(u, cutoff, 40000).await,
            );
        }
        None => sec(
            "Mujina log",
            "(not under systemd; see the terminal it runs in)\n".into(),
        ),
    }
    sec(
        &format!("Watchdog log (journal, last {hours} h)"),
        journal("mujina-watchdog.service", cutoff, 3000).await,
    );
    if let Some(l) = &ctx.core_debug_log {
        sec(
            &format!("Bitcoin Core debug.log (last {hours} h)"),
            file_since(l, cutoff, 20000),
        );
    }
    sec(
        &format!("bitcoind.service journal (starts, stops, crashes; last {hours} h)"),
        journal("bitcoind.service", cutoff, 2000).await,
    );
    if let Some(d) = &ctx.bch_dir {
        sec(
            &format!("BCHN debug.log (last {hours} h)"),
            file_since(&d.join("debug.log"), cutoff, 20000),
        );
        sec(
            &format!("bchn.service journal (last {hours} h)"),
            journal("bchn.service", cutoff, 2000).await,
        );
    }
    sec(
        "Web UI data (without chart series)",
        serde_json::to_string_pretty(&slim(&ctx.data)).unwrap_or_default(),
    );
    let date = cmd(&["date", "+%Y%m%d-%H%M"], 5).await;
    let name = format!("mining-debug-{host}-{}-{hours}h.txt", date.trim());
    (name, head + &parts.concat())
}

/// The readable summary at the top of the bundle.
pub fn summary(d: &Value) -> String {
    let mut out: Vec<String> = vec![];
    let hrs = |v: &Value| {
        v.as_f64()
            .map(|h| format!("{:.2} TH/s", h / 1e12))
            .unwrap_or("-".into())
    };
    let s = |v: &Value| match v {
        Value::Null => "-".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.fract() == 0.0 || f.abs() >= 1e6 {
                format!("{f}")
            } else {
                format!("{:.3}", f)
                    .trim_end_matches('0')
                    .trim_end_matches('.')
                    .to_string()
            }
        }
        v => v.to_string(),
    };
    let node_line = |label: &str, n: &Value, out: &mut Vec<String>| {
        out.push(label.into());
        if n["up"] != true && n["linked"] == false {
            out.push("  not linked (Settings → Mining source)".into());
            return;
        } else if n["up"] != true {
            out.push(format!("  NOT ANSWERING: {}", s(&n["error"])));
            return;
        }
        let b = &n["blockchain"];
        let sync = if b["initialblockdownload"] == true {
            format!(
                "SYNCING {:.2}%",
                b["verificationprogress"].as_f64().unwrap_or(0.0) * 100.0
            )
        } else {
            "synced".into()
        };
        out.push(format!(
            "  {}  chain {}  blocks {} / headers {}  {sync}  peers {}  disk {:.1} GB{}",
            s(&n["network"]["subversion"]).trim_matches('/'),
            s(&b["chain"]),
            s(&b["blocks"]),
            s(&b["headers"]),
            s(&n["network"]["connections"]),
            b["size_on_disk"].as_f64().unwrap_or(0.0) / 1e9,
            if b["pruned"] == true { "  pruned" } else { "" }
        ));
        if b["warnings"].as_str().is_some_and(|w| !w.is_empty()) {
            out.push(format!("  warnings: {}", s(&b["warnings"])));
        }
    };
    node_line("Bitcoin Core", &d["core"], &mut out);
    if !d["bch_node"].is_null() {
        node_line("Bitcoin Cash Node (BCH)", &d["bch_node"], &mut out);
    }
    let m = &d["mujina"];
    out.push("Mujina".into());
    if m["up"] == true {
        let n = &m["node"];
        out.push(format!(
            "  hashrate {} (expected {})  paused {}  uptime {} s",
            hrs(&m["hashrate_hs"]),
            hrs(&m["expected_hs"]),
            s(&m["paused"]),
            s(&m["uptime_s"])
        ));
        let sp = &m["share_path"];
        if !sp.is_null() {
            out.push(format!(
                "  share path: new work to chips {:.1} ms avg (last {:.1}), nonce to source {:.2} ms avg (last {:.2})",
                sp["job"]["avg_ms"].as_f64().unwrap_or(0.0),
                sp["job"]["last_ms"].as_f64().unwrap_or(0.0),
                sp["nonce"]["avg_ms"].as_f64().unwrap_or(0.0),
                sp["nonce"]["last_ms"].as_f64().unwrap_or(0.0)
            ));
        }
        if !n.is_null() {
            out.push(format!(
                "  BTC: connected {}  core schema v{}  mining height {}  shares {}/{}/{} (acc/rej/stale)  blocks found {}  best {}  tag '{}'",
                s(&n["connected"]), s(&n["core_version"]), s(&n["mining_height"]),
                s(&n["shares_accepted"]), s(&n["shares_rejected"]), s(&n["shares_stale"]),
                s(&n["blocks_found"]), s(&n["best_share_difficulty"]), s(&n["coinbase_tag"])
            ));
        }
        let b = &m["bch"];
        if !b.is_null() {
            out.push(format!(
                "  BCH: {}  node {} {}  mining height {}  hashrate on BCH {}  shares {}/{}/{}  blocks found {}  best {}  tag '{}'",
                s(&b["status"]), s(&b["node_version"]), s(&b["chain"]), s(&b["mining_height"]),
                hrs(&b["hashrate_hs"]), s(&b["shares_accepted"]), s(&b["shares_rejected"]),
                s(&b["shares_stale"]), s(&b["blocks_found"]), s(&b["best_share_difficulty"]),
                s(&b["coinbase_tag"])
            ));
        }
        let boards = m["boards"].as_array().cloned().unwrap_or_default();
        if boards.is_empty() {
            out.push("  no boards connected".into());
        }
        for bd in &boards {
            let p = &bd["power"];
            if let Some(chain) = bd["chain"].as_str() {
                out.push(format!(
                    "  board {} mines {}",
                    s(&bd["name"]),
                    chain.to_uppercase()
                ));
            }
            out.push(format!(
                "  board {} ({}): {}  {} MHz  set {} mV, measured {} V  hottest chip {} C  VR {} C  in {} V {} W  hw errors {}%",
                s(&bd["name"]), s(&bd["model"]), hrs(&bd["hashrate_hs"]), s(&bd["freq_mhz"]),
                s(&bd["core_voltage_set_mv"]), s(&p["core_v"]), s(&bd["asic_c"]), s(&bd["vr_c"]),
                s(&p["input_v"]), s(&p["input_w"]), s(&bd["hw_error_pct"])
            ));
            let th = &bd["tuner"];
            let q = &th["thermal"];
            if !q.is_null() {
                let l = &q["limits"];
                let vr = &th["version_rolling"];
                out.push(format!(
                    "    NerdQAxe++ tuner {} {}  target {} C  state {} ({})  running {} MHz / {} mV (delivered {})  plateau {}  current {} A (peak {}, limit {}, trip {}){}",
                    if th["enabled"] == true { "on" } else { "off" }, s(&q["mode"]), s(&q["target_c"]),
                    s(&q["state"]), s(&q["reason"]), s(&q["frequency_mhz"]), s(&q["core_voltage_mv"]),
                    s(&q["delivered_mv"]), s(&q["plateau_mhz"]), s(&q["current_a"]), s(&q["peak_current_a"]),
                    s(&l["amps_max"]), s(&q["current_trip_a"]),
                    if q["stopped"] == true { "  STOPPED (guards on)" } else { "" }
                ));
                out.push(format!(
                    "      limits {}-{} MHz {}-{} mV  VRM {} / {} C  version rolling {} {} Hz  fans {} {} (regulator fan {})",
                    s(&l["freq_min_mhz"]), s(&l["freq_max_mhz"]), s(&l["mv_min"]), s(&l["mv_max"]),
                    s(&l["vr_backoff_c"]), s(&l["vr_panic_c"]),
                    if vr["auto"] == true { "follow-clock" } else { "fixed" }, s(&vr["hz"]),
                    s(&th["fan"]["mode"]), s(&th["fan"]["target_c"]), s(&th["fan"]["vr"]["mode"])
                ));
                for h in q["history"].as_array().into_iter().flatten().take(12) {
                    out.push(format!(
                        "      {} s ago: {}  {} MHz {} mV  {} C  {} J/TH",
                        s(&h["seconds_ago"]),
                        s(&h["reason"]),
                        s(&h["frequency_mhz"]),
                        s(&h["core_voltage_mv"]),
                        s(&h["chip_temp_c"]),
                        s(&h["joules_per_th"])
                    ));
                }
            } else if !th.is_null() {
                let st = &th["settings"];
                let vr = &th["version_rolling"];
                if th["enabled"] == true {
                    out.push(format!(
                        "    tuner on {}  state {}  running {} MHz / {} mV (measured {})  holding back: {}",
                        s(&th["mode"]), s(&th["state"]),
                        s(&th["base_mhz"]), s(&th["voltage_mv"]), s(&th["voltage_measured_mv"]),
                        s(&th["blocker"])
                    ));
                } else {
                    // Off: the board runs at the clock and voltage on its own line above.
                    out.push(format!(
                        "    tuner off (mode {}): the board runs as set{}",
                        s(&th["mode"]),
                        if th["auto_disabled"] == true {
                            "  AUTO-DISABLED"
                        } else {
                            ""
                        }
                    ));
                }
                out.push(format!(
                    "      version rolling {} {} Hz at {} MHz (job interval {} ms)  ranges {}-{} MHz {}-{} mV  fan cap {}%  chip limit {} C  power cap {} W  fans {} {} (regulator fan {})",
                    if vr["auto"] == true { "follow-clock" } else { "fixed" }, s(&vr["hz"]), s(&vr["reference_mhz"]),
                    s(&vr["job_interval_ms"]), s(&st["freq_min"]), s(&st["freq_max"]), s(&st["volt_min"]),
                    s(&st["volt_max"]), s(&st["fan_cap"]), s(&st["temp_limit"]), s(&st["power_cap"]),
                    s(&th["fan"]["mode"]), s(&th["fan"]["target_c"]), s(&th["fan"]["vr"]["mode"])
                ));
                for e in th["events"].as_array().into_iter().flatten().take(12) {
                    out.push(format!("      {} s ago: {}", s(&e["ago_s"]), s(&e["text"])));
                }
            }
            for a in bd["asics"].as_array().into_iter().flatten() {
                let measuring =
                    a["span_s"].as_f64().unwrap_or(0.0) < super::miner::HEALTH.min_span_s;
                out.push(format!(
                    "    ASIC {}: {}{}  {} MHz  {} C  10-min {}  vs others {}  nonces {} (expected split {:.1}%) z {}  0x4C errors {}  best {}  VR {} Hz{}",
                    s(&a["index"]),
                    if measuring { "measuring".into() } else { s(&a["status"]).to_uppercase() },
                    a["reason"].as_str().map(|r| format!(" ({r})")).unwrap_or_default(),
                    s(&a["freq_mhz"]), s(&a["temp_c"]), hrs(&a["avg10m_hs"]),
                    a["vs_peers_pct"].as_f64().map(|v| format!("{v:+.2}%")).unwrap_or("-".into()),
                    s(&a["nonces"]), a["share_exp_pct"].as_f64().unwrap_or(0.0),
                    a["z"].as_f64().map(|z| format!("{z:+.1}")).unwrap_or("-".into()),
                    a["err_pct"].as_f64().map(|e| format!("{e:.2}%")).unwrap_or("-".into()),
                    s(&a["best_difficulty"]), s(&a["version_rolling_hz"]),
                    a["tuner"].as_object().map(|t| format!("  trim {} ratio {}", s(&t["trim_mhz"]), s(&t["ratio"]))).unwrap_or_default()
                ));
            }
        }
    } else {
        out.push(format!("  NOT RUNNING: {}", s(&m["error"])));
    }
    let sys = &d["system"];
    out.push("Machine".into());
    out.push(format!(
        "  load {}  memory available {:.1} GB  governor {} / EPP {}",
        sys["load"],
        sys["memory"]["available"].as_f64().unwrap_or(0.0) / 1e9,
        s(&sys["freq"]["governor"]),
        s(&sys["freq"]["epp"])
    ));
    for mt in sys["disks"]["mounts"].as_array().into_iter().flatten() {
        out.push(format!(
            "  disk {}: {:.0} GB free of {:.0} GB",
            s(&mt["mount"]),
            mt["free"].as_f64().unwrap_or(0.0) / 1e9,
            mt["total"].as_f64().unwrap_or(0.0) / 1e9
        ));
    }
    for t in sys["temps"].as_array().into_iter().flatten() {
        out.push(format!(
            "  {} {}: {} C",
            s(&t["chip"]),
            s(&t["label"]),
            s(&t["c"])
        ));
    }
    for u in sys["services"].as_array().into_iter().flatten() {
        out.push(format!(
            "  {}: {} ({})  nice {}  restarts {}  since {}",
            s(&u["unit"]),
            s(&u["active"]),
            s(&u["sub"]),
            s(&u["nice"]),
            s(&u["restarts"]),
            s(if u["since"].is_null() {
                &u["next"]
            } else {
                &u["since"]
            })
        ));
    }
    if let Some(errs) = d["errors"].as_object().filter(|e| !e.is_empty()) {
        out.push("Web UI errors".into());
        for (k, v) in errs {
            out.push(format!("  {k}: {}", s(v)));
        }
    }
    let _ = json!(null);
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_records_keep_level_and_fields() {
        let rec = r#"{"__REALTIME_TIMESTAMP":"1794424563000000","PRIORITY":"4","MESSAGE":"Share rejected","JOB_ID":"812","ERROR":"InvalidJobId(812)","TARGET":"mujina_miner::job_source","CODE_LINE":"1224","_PID":"11559"}"#;
        let line = journal_line(rec, true, false).unwrap();
        assert!(
            line.ends_with("WARN  Share rejected  error=InvalidJobId(812) job_id=812"),
            "{line}"
        );
        let info = r#"{"PRIORITY":"5","MESSAGE":"Template from Bitcoin Core"}"#;
        assert!(
            journal_line(info, true, false)
                .unwrap()
                .contains("INFO  Template")
        );
        assert!(journal_line("not json", true, false).is_none());
    }

    #[test]
    fn secrets_are_hidden() {
        let out = hide_secrets("rpcpassword=abc\n#rpcuser = bob\ndbcache=4000\nrpcauth=\n");
        assert_eq!(
            out,
            "rpcpassword=<hidden>\n#rpcuser = <hidden>\ndbcache=4000\nrpcauth=\n"
        );
    }

    #[test]
    fn tail_reads_new_lines_by_offset() {
        let p = std::env::temp_dir().join(format!("mujina-tail-{}", std::process::id()));
        std::fs::write(&p, "a\nb\n").unwrap();
        let (off, lines) = tail_file(Some(&p), 0);
        assert_eq!(lines, ["a", "b"]);
        std::fs::write(&p, "a\nb\nc\n").unwrap();
        let (_, lines) = tail_file(Some(&p), off);
        assert_eq!(lines, ["c"]);
        std::fs::remove_file(p).unwrap();
    }
}
