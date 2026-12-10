//! The Flash page: put nerdqx-raw / nerdqaxe-raw on a board so Mujina can
//! drive it, or put a stock ESP-Miner image back.
//!
//! Images are merged ESP32-S3 images written at 0x0 (bootloader, partition
//! table, app). The bundled raw firmware ships with Mujina (`firmware/` in
//! the tree); stock images are uploaded on the page and kept in the state
//! directory (`firmware/`). Every image is checked before it is offered: an
//! ESP32-S3 image header at 0x0 and a partition table at 0x8000.
//!
//! Getting into the ROM bootloader:
//! - stock firmware leaves the ESP32-S3's USB-Serial-JTAG up (303a:1001),
//!   which can reset the chip into the bootloader: one click.
//! - a raw board's USB is the bridge firmware's own (c0de:caf1/caf2), which
//!   cannot. Mujina stops driving the board, then the page asks for BOOT to
//!   be held while the USB cable is replugged; the bootloader shows up as
//!   303a:1001 and is flashed.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::backplane::BackplaneCommand;
use crate::tracing::prelude::*;

pub const ESPRESSIF_VID: u16 = 0x303a;
pub const USB_JTAG_PID: u16 = 0x1001;
pub const RAW_VID: u16 = 0xc0de;

/// Which board a raw bridge's PID belongs to.
pub fn raw_board(pid: u16) -> Option<(&'static str, &'static str)> {
    match pid {
        0xcaf2 => Some(("nerdqx", "nerdqx-raw")),
        0xcaf1 => Some(("nerdqaxe++", "nerdqaxe-raw")),
        _ => None,
    }
}

/// Raw bridge builds (USB bcdDevice) that restart into the ROM bootloader
/// on command (System page 0x02), so flashing needs no BOOT button:
/// nerdqx-raw and nerdqaxe-raw 0.1.1 and later. Earlier builds (nerdqx-raw
/// 0.1.0, nerdqaxe-raw 0.0.1) report 0x0001.
pub fn raw_can_restart_to_bootloader(pid: u16, bcd: Option<u16>) -> bool {
    matches!(pid, 0xcaf1 | 0xcaf2) && bcd.is_some_and(|v| v >= 0x0011)
}

/// The bridge firmware's version from its bcdDevice (`0xJJMN`: minor M,
/// patch N), as "0.M.N".
pub fn raw_version(bcd: u16) -> String {
    match bcd {
        0x0001 => "0.1.0".into(),
        v => format!("0.{}.{}", (v >> 4) & 0xF, v & 0xF),
    }
}

/// Boards (USB serial numbers) the Flash page wants restarted into their
/// bootloader as they are released: the board driver sends the command on
/// its own control channel while shutting down, the channel it was just
/// talking to the bridge on.
static BOOTLOADER_REQUESTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn request_bootloader(serial: &str) {
    let mut r = BOOTLOADER_REQUESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !r.iter().any(|s| s == serial) {
        r.push(serial.to_string());
    }
}

/// Whether the Flash page asked for this board's bootloader (and forget
/// the request).
pub fn take_bootloader_request(serial: &str) -> bool {
    let mut r = BOOTLOADER_REQUESTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = r.len();
    r.retain(|s| s != serial);
    r.len() != before
}

/// Whether a raw board with this USB serial number is on USB.
fn raw_present(serial: &str) -> bool {
    scan()
        .iter()
        .any(|d| d.kind == "raw" && d.serial.as_deref() == Some(serial))
}

pub const BOARDS: &[(&str, &str)] = &[("nerdqx", "NerdQX"), ("nerdqaxe++", "NerdQAxe++")];

/// What is wrong with an image, if anything. ESP32-S3 merged image: image
/// magic 0xE9 at 0x0 with chip ID 9 (ESP32-S3) in the extended header, and
/// a partition table (magic 0xAA50) at 0x8000.
pub fn check_image(data: &[u8]) -> Result<(), String> {
    if data.len() < 0x9000 {
        return Err("too small to be a merged image (bootloader + partition table + app)".into());
    }
    if data.len() > 16 << 20 {
        return Err("larger than the 16 MB flash".into());
    }
    if data[0] != 0xE9 {
        return Err(
            "no ESP32 image header at 0x0 (is this an app-only .bin? use the factory/merged image)"
                .into(),
        );
    }
    let chip_id = u16::from_le_bytes([data[12], data[13]]);
    if chip_id != 9 {
        return Err(format!("built for chip ID {chip_id}, not the ESP32-S3 (9)"));
    }
    if data[0x8000..0x8002] != [0xAA, 0x50] {
        return Err("no partition table at 0x8000 (use the factory/merged image)".into());
    }
    Ok(())
}

pub fn sha256_hex(data: &[u8]) -> String {
    use bitcoin::hashes::{Hash, sha256};
    hex::encode(sha256::Hash::hash(data).to_byte_array())
}

// ---------------------------------------------------------------------------
//  Image library
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
pub struct ImageMeta {
    pub label: String,
    /// "raw" (Mujina drives the board) or "stock" (ESP-Miner).
    pub kind: String,
    /// "nerdqx" or "nerdqaxe++".
    pub board: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub added_at: Option<f64>,
    /// Where it was downloaded from (the GitHub asset URL); `None` for an
    /// upload or a bundled image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

fn list_bins(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() && depth > 0 {
            list_bins(&p, depth - 1, out);
        } else if p.extension().is_some_and(|x| x == "bin") {
            out.push(p);
        }
    }
}

pub struct Library {
    pub bundled: PathBuf,
    pub uploads: PathBuf,
    sums: Mutex<std::collections::HashMap<PathBuf, (std::time::SystemTime, String)>>,
}

impl Library {
    pub fn new(bundled: PathBuf, uploads: PathBuf) -> Self {
        Self {
            bundled,
            uploads,
            sums: Mutex::default(),
        }
    }

    fn meta_for(bin: &Path) -> ImageMeta {
        let side = bin.with_extension("json");
        std::fs::read_to_string(side)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| ImageMeta {
                label: bin
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                ..Default::default()
            })
    }

    fn sha(&self, p: &Path, data: &[u8]) -> String {
        let mtime = p.metadata().and_then(|m| m.modified()).ok();
        let mut g = self.sums.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(m), Some((cm, s))) = (mtime, g.get(p))
            && *cm == m
        {
            return s.clone();
        }
        let s = sha256_hex(data);
        if let Some(m) = mtime {
            g.insert(p.to_path_buf(), (m, s.clone()));
        }
        s
    }

    /// Every image: `id`, where it is, its metadata and whether it checks out.
    pub fn list(&self) -> Vec<Value> {
        let mut out = vec![];
        for (origin, dir) in [("bundled", &self.bundled), ("upload", &self.uploads)] {
            let mut bins = vec![];
            list_bins(dir, 2, &mut bins);
            bins.sort();
            for p in bins {
                let Ok(data) = std::fs::read(&p) else {
                    continue;
                };
                let meta = Self::meta_for(&p);
                let rel = p
                    .strip_prefix(dir)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .into_owned();
                let problem = check_image(&data).err();
                // a published checksum next to a bundled image must match
                let sums_file = p.parent().map(|d| d.join("SHA256SUMS"));
                let sha = self.sha(&p, &data);
                let published = sums_file
                    .and_then(|f| std::fs::read_to_string(f).ok())
                    .and_then(|t| {
                        let name = p.file_name()?.to_string_lossy().into_owned();
                        t.lines().find_map(|l| {
                            let (h, n) = l.split_once(char::is_whitespace)?;
                            (n.trim().trim_start_matches('*') == name).then(|| h.to_string())
                        })
                    });
                let checksum_ok = published.as_ref().map(|h| *h == sha);
                out.push(json!({
                    "id": format!("{origin}:{rel}"), "origin": origin, "file": rel,
                    "size": data.len(), "sha256": sha, "checksum_ok": checksum_ok,
                    "label": meta.label, "kind": meta.kind, "board": meta.board,
                    "notes": meta.notes, "added_at": meta.added_at, "source": meta.source,
                    "problem": problem.or_else(|| (checksum_ok == Some(false)).then(|| "does not match its SHA256SUMS".to_string())),
                }));
            }
        }
        out
    }

    /// Downloaded images by where they came from: source URL -> image id.
    pub fn sources(&self) -> std::collections::HashMap<String, String> {
        let mut bins = vec![];
        list_bins(&self.uploads, 2, &mut bins);
        bins.into_iter()
            .filter_map(|p| {
                let src = Self::meta_for(&p).source?;
                let rel = p
                    .strip_prefix(&self.uploads)
                    .ok()?
                    .to_string_lossy()
                    .into_owned();
                Some((src, format!("upload:{rel}")))
            })
            .collect()
    }

    pub fn path_of(&self, id: &str) -> Option<PathBuf> {
        let (origin, rel) = id.split_once(':')?;
        if rel.contains("..") || rel.starts_with('/') {
            return None;
        }
        let base = match origin {
            "bundled" => &self.bundled,
            "upload" => &self.uploads,
            _ => return None,
        };
        Some(base.join(rel)).filter(|p| p.is_file())
    }

    pub fn add(&self, name: &str, meta: ImageMeta, data: &[u8]) -> Result<String, String> {
        check_image(data)?;
        if !["raw", "stock"].contains(&meta.kind.as_str()) {
            return Err("kind must be raw or stock".into());
        }
        if !BOARDS.iter().any(|(b, _)| *b == meta.board) {
            return Err("board must be nerdqx or nerdqaxe++".into());
        }
        let stem: String = name
            .trim_end_matches(".bin")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '-'
                }
            })
            .take(80)
            .collect();
        let stem = if stem.is_empty() {
            "image".to_string()
        } else {
            stem
        };
        std::fs::create_dir_all(&self.uploads).map_err(|e| e.to_string())?;
        let mut file = format!("{stem}.bin");
        let mut n = 1;
        while self.uploads.join(&file).exists() {
            n += 1;
            file = format!("{stem}-{n}.bin");
        }
        let bin = self.uploads.join(&file);
        std::fs::write(&bin, data).map_err(|e| e.to_string())?;
        let meta = ImageMeta {
            added_at: Some(super::now()),
            ..meta
        };
        std::fs::write(
            bin.with_extension("json"),
            serde_json::to_string_pretty(&meta).unwrap_or_default(),
        )
        .map_err(|e| e.to_string())?;
        Ok(format!("upload:{file}"))
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        if !id.starts_with("upload:") {
            return Err("only uploaded images can be removed".into());
        }
        let p = self.path_of(id).ok_or("no such image")?;
        std::fs::remove_file(&p).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(p.with_extension("json"));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
//  USB devices
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, serde::Serialize)]
pub struct Device {
    /// sysfs name (e.g. "1-2.3")
    pub id: String,
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<String>,
    pub product: Option<String>,
    /// "raw" (bridge firmware), or "esp" (ESP32-S3 USB-Serial-JTAG: stock
    /// firmware running, or the ROM bootloader).
    pub kind: &'static str,
    pub board: Option<&'static str>,
    pub firmware: Option<&'static str>,
    /// Raw bridge version ("0.1.1"), from bcdDevice.
    pub version: Option<String>,
    /// A raw board that restarts into its bootloader on command.
    pub no_button: bool,
    pub tty: Option<String>,
}

fn sysfs(dir: &Path, f: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(f))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn find_tty(dir: &Path, depth: usize) -> Option<String> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in &entries {
        let name = p.file_name()?.to_string_lossy().into_owned();
        if name.starts_with("ttyACM") || name.starts_with("ttyUSB") {
            return Some(format!("/dev/{name}"));
        }
    }
    if depth == 0 {
        return None;
    }
    entries
        .iter()
        .filter(|p| p.is_dir() && !p.is_symlink())
        .find_map(|p| find_tty(p, depth - 1))
}

/// Boards and ESP32-S3s on USB.
pub fn scan() -> Vec<Device> {
    let root = Path::new("/sys/bus/usb/devices");
    let Ok(rd) = std::fs::read_dir(root) else {
        return vec![];
    };
    let mut out = vec![];
    for e in rd.flatten() {
        let dir = root.join(e.file_name());
        let hex = |f: &str| sysfs(&dir, f).and_then(|v| u16::from_str_radix(&v, 16).ok());
        let (Some(vid), Some(pid)) = (hex("idVendor"), hex("idProduct")) else {
            continue;
        };
        let (kind, board, firmware) = if vid == RAW_VID {
            match raw_board(pid) {
                Some((b, f)) => ("raw", Some(b), Some(f)),
                None => continue,
            }
        } else if vid == ESPRESSIF_VID && pid == USB_JTAG_PID {
            ("esp", None, None)
        } else {
            continue;
        };
        // the raw bridge's control port is its first ACM interface
        let tty = std::fs::canonicalize(&dir)
            .ok()
            .and_then(|d| find_tty(&d, 3));
        let bcd = (kind == "raw").then(|| hex("bcdDevice")).flatten();
        out.push(Device {
            version: bcd.map(raw_version),
            no_button: kind == "raw" && raw_can_restart_to_bootloader(pid, bcd),
            id: e.file_name().to_string_lossy().into_owned(),
            vid,
            pid,
            serial: sysfs(&dir, "serial"),
            product: sysfs(&dir, "product"),
            kind,
            board,
            firmware,
            tty,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

// ---------------------------------------------------------------------------
//  Flash job
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, serde::Serialize, Default)]
pub struct JobState {
    pub id: u64,
    /// waiting_bootloader | connecting | writing | verifying | resetting |
    /// done | error | cancelled
    pub phase: String,
    pub board: String,
    pub image: String,
    pub image_label: String,
    pub image_kind: String,
    pub target: String,
    pub written: usize,
    pub total: usize,
    /// Waiting for someone to hold BOOT (a board that can't restart into
    /// its bootloader on its own, or didn't).
    pub needs_button: bool,
    pub message: String,
    pub log: Vec<String>,
    pub started_at: f64,
    pub finished_at: Option<f64>,
}

impl JobState {
    fn running(&self) -> bool {
        !matches!(self.phase.as_str(), "done" | "error" | "cancelled" | "")
    }
}

type Shared = Arc<Mutex<JobState>>;

fn set(s: &Shared, f: impl FnOnce(&mut JobState)) {
    f(&mut s.lock().unwrap_or_else(|e| e.into_inner()));
}

fn log(s: &Shared, line: impl Into<String>) {
    let line = line.into();
    info!(flash = %line);
    set(s, |j| {
        j.message = line.clone();
        j.log
            .push(format!("{:>6.1}s  {line}", super::now() - j.started_at));
    });
}

pub struct Flasher {
    pub library: Library,
    job: Shared,
    cancel: Mutex<Option<tokio_util::sync::CancellationToken>>,
    backplane: Option<mpsc::Sender<BackplaneCommand>>,
    next_id: std::sync::atomic::AtomicU64,
}

#[derive(Debug, serde::Deserialize)]
pub struct StartRequest {
    /// sysfs id of the device (from `scan`)
    pub device: String,
    pub image: String,
    /// Which board this is: needed for an ESP32-S3 on stock firmware, which
    /// does not say. Checked against a raw board's own.
    pub board: Option<String>,
}

struct ProgressCb(Shared);

impl espflash::target::ProgressCallbacks for ProgressCb {
    fn init(&mut self, _addr: u32, total: usize) {
        set(&self.0, |j| {
            j.phase = "writing".into();
            j.total = total;
            j.written = 0;
        });
    }
    fn update(&mut self, current: usize) {
        set(&self.0, |j| j.written = current);
    }
    fn verifying(&mut self) {
        set(&self.0, |j| j.phase = "verifying".into());
    }
    fn finish(&mut self, _skipped: bool) {}
}

impl Flasher {
    pub fn new(library: Library, backplane: Option<mpsc::Sender<BackplaneCommand>>) -> Self {
        Self {
            library,
            job: Arc::new(Mutex::new(JobState::default())),
            cancel: Mutex::new(None),
            backplane,
            next_id: 1.into(),
        }
    }

    pub fn status(&self) -> JobState {
        self.job.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn cancel(&self) -> Result<(), String> {
        let st = self.status();
        if st.phase != "waiting_bootloader" {
            return Err(
                "only waiting for the bootloader can be cancelled; a write in progress must finish"
                    .into(),
            );
        }
        if let Some(c) = self.cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
            c.cancel();
        }
        Ok(())
    }

    pub fn start(self: &Arc<Self>, req: StartRequest) -> Result<JobState, String> {
        if self.status().running() {
            return Err("a flash is already running".into());
        }
        let dev = scan()
            .into_iter()
            .find(|d| d.id == req.device)
            .ok_or("that device is gone; refresh the list")?;
        let path = self.library.path_of(&req.image).ok_or("no such image")?;
        let data = std::fs::read(&path).map_err(|e| e.to_string())?;
        check_image(&data)?;
        let meta = Library::meta_for(&path);
        let board = match (dev.board, req.board.as_deref()) {
            (Some(b), Some(r)) if b != r => {
                return Err(format!(
                    "this board runs {} firmware, not {r}",
                    dev.firmware.unwrap_or("?")
                ));
            }
            (Some(b), _) => b.to_string(),
            (None, Some(r)) if BOARDS.iter().any(|(b, _)| *b == r) => r.to_string(),
            (None, _) => {
                return Err("say which board this ESP32-S3 is on (NerdQX or NerdQAxe++)".into());
            }
        };
        if meta.board != board {
            return Err(format!(
                "the image is for {}, the board is a {}",
                label(&meta.board),
                label(&board)
            ));
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let token = tokio_util::sync::CancellationToken::new();
        *self.cancel.lock().unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
        *self.job.lock().unwrap_or_else(|e| e.into_inner()) = JobState {
            id,
            phase: if dev.kind == "raw" {
                "waiting_bootloader".into()
            } else {
                "connecting".into()
            },
            board: board.clone(),
            image: req.image.clone(),
            image_label: meta.label.clone(),
            image_kind: meta.kind.clone(),
            target: format!(
                "{} {}",
                dev.product.clone().unwrap_or_default(),
                dev.serial.clone().unwrap_or_default()
            ),
            total: data.len(),
            started_at: super::now(),
            ..Default::default()
        };
        let me = self.clone();
        tokio::spawn(async move { me.run(dev, data, meta, token).await });
        Ok(self.status())
    }

    async fn run(
        self: Arc<Self>,
        dev: Device,
        data: Vec<u8>,
        meta: ImageMeta,
        cancel: tokio_util::sync::CancellationToken,
    ) {
        let job = self.job.clone();
        log(
            &job,
            format!(
                "{} ({}, {} bytes, sha256 {})",
                meta.label,
                meta.kind,
                data.len(),
                &sha256_hex(&data)[..16]
            ),
        );
        let raw_serial = (dev.kind == "raw").then(|| dev.serial.clone()).flatten();
        let target = if dev.kind == "raw" {
            let no_button = dev.no_button && raw_serial.is_some();
            if no_button && let Some(serial) = &raw_serial {
                request_bootloader(serial);
            }
            if let (Some(bp), Some(serial)) = (&self.backplane, &raw_serial) {
                log(
                    &job,
                    format!("Stopping Mujina on board {serial} (chips parked, rail off)"),
                );
                let (tx, rx) = oneshot::channel();
                let _ = bp
                    .send(BackplaneCommand::Release {
                        serial: serial.clone(),
                        reply: tx,
                    })
                    .await;
                let _ = tokio::time::timeout(Duration::from_secs(30), rx).await;
            }
            const ASK_FOR_BOOT: &str = "Hold BOOT on the ESP32 board and press RESET (or replug the USB cable), then let go of BOOT. Waiting for the bootloader (5 minutes).";
            let before: Vec<String> = scan()
                .into_iter()
                .filter(|d| d.kind == "esp")
                .map(|d| d.id)
                .collect();
            let started = tokio::time::Instant::now();
            let deadline = started + Duration::from_secs(300);
            // A bridge that restarts into its bootloader on command needs no
            // button; give it 20 s before asking for one.
            let mut asked = true;
            if no_button && let Some(serial) = raw_serial.clone() {
                // The driver sent the restart as it let go of the board
                // (when it was running). Give the bridge a few seconds to
                // leave USB; else send it once more on the raw port.
                let gone = async {
                    for _ in 0..20 {
                        if !raw_present(&serial) {
                            return true;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    false
                };
                if take_bootloader_request(&serial) {
                    // the board was not running, so no driver sent it
                    log(
                        &job,
                        "The board was not running; sending the restart on its control port",
                    );
                    if let Some(tty) = dev.tty.clone()
                        && let Err(e) = restart_to_bootloader(&tty).await
                    {
                        log(&job, format!("Could not send the restart ({e})"));
                    }
                }
                if gone.await {
                    log(
                        &job,
                        format!(
                            "The bridge ({} {}) restarted into its bootloader; no BOOT button needed",
                            raw_board(dev.pid).map_or("raw bridge", |(_, fw)| fw),
                            dev.version.clone().unwrap_or_default()
                        ),
                    );
                    asked = false;
                } else if let Some(tty) = scan()
                    .into_iter()
                    .find(|d| d.kind == "raw" && d.serial.as_deref() == Some(&serial))
                    .and_then(|d| d.tty)
                {
                    log(
                        &job,
                        format!(
                            "The bridge is still on USB 5 s after the restart; sending it again on {tty}"
                        ),
                    );
                    match restart_to_bootloader(&tty).await {
                        Ok(()) => asked = false,
                        Err(e) => log(&job, format!("Could not send the restart ({e})")),
                    }
                }
            }
            if asked {
                log(&job, ASK_FOR_BOOT);
                set(&job, |j| j.needs_button = true);
            }
            let found = loop {
                if cancel.is_cancelled() {
                    break None;
                }
                if tokio::time::Instant::now() > deadline {
                    break None;
                }
                if !asked && started.elapsed() > Duration::from_secs(20) {
                    log(
                        &job,
                        format!("The bootloader did not appear on its own. {ASK_FOR_BOOT}"),
                    );
                    set(&job, |j| j.needs_button = true);
                    asked = true;
                }
                if let Some(d) = scan()
                    .into_iter()
                    .find(|d| d.kind == "esp" && !before.contains(&d.id) && d.tty.is_some())
                {
                    break Some(d);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            };
            match found {
                Some(d) => {
                    log(
                        &job,
                        format!(
                            "Bootloader found ({} on {})",
                            d.id,
                            d.tty.clone().unwrap_or_default()
                        ),
                    );
                    d
                }
                None => {
                    let cancelled = cancel.is_cancelled();
                    set(&job, |j| {
                        j.phase = if cancelled { "cancelled" } else { "error" }.into();
                        j.finished_at = Some(super::now());
                    });
                    log(
                        &job,
                        if cancelled {
                            "Cancelled; Mujina takes the board back"
                        } else {
                            "No bootloader appeared in 5 minutes; Mujina takes the board back"
                        },
                    );
                    self.resume(raw_serial).await;
                    return;
                }
            }
        } else {
            dev
        };
        set(&job, |j| j.phase = "connecting".into());
        let Some(tty) = target.tty.clone() else {
            self.fail(
                &job,
                "the ESP32-S3 has no serial port (is cdc_acm loaded?)",
                raw_serial,
            )
            .await;
            return;
        };
        log(&job, format!("Connecting to the ESP32-S3 on {tty}"));
        let job2 = job.clone();
        let result =
            tokio::task::spawn_blocking(move || write_image(&tty, &data, ProgressCb(job2)))
                .await
                .unwrap_or_else(|e| Err(format!("flash thread failed: {e}")));
        match result {
            Ok(info) => {
                set(&job, |j| {
                    j.phase = "done".into();
                    j.written = j.total;
                    j.finished_at = Some(super::now());
                });
                log(
                    &job,
                    format!("Written and verified ({info}); the board is restarting"),
                );
                if meta.kind == "raw" {
                    log(
                        &job,
                        "It comes back as a raw board and Mujina starts it within a few seconds",
                    );
                    self.resume(raw_serial).await;
                } else {
                    log(
                        &job,
                        "It now runs stock ESP-Miner on its own (set it up over its Wi-Fi access point if it asks)",
                    );
                    // a stock board will not come back as a raw serial
                    if let (Some(bp), Some(s)) = (&self.backplane, raw_serial) {
                        let _ = bp.send(BackplaneCommand::Resume { serial: s }).await;
                    }
                }
            }
            Err(e) => self.fail(&job, &e, raw_serial).await,
        }
    }

    async fn fail(&self, job: &Shared, why: &str, raw_serial: Option<String>) {
        set(job, |j| {
            j.phase = "error".into();
            j.finished_at = Some(super::now());
        });
        log(job, format!("Failed: {why}"));
        log(
            job,
            "The board's flash may be incomplete. It is safe to retry: hold BOOT, press RESET, let go of BOOT, and flash again.",
        );
        self.resume(raw_serial).await;
    }

    async fn resume(&self, serial: Option<String>) {
        if let (Some(bp), Some(s)) = (&self.backplane, serial) {
            let _ = bp.send(BackplaneCommand::Resume { serial: s }).await;
        }
    }
}

/// Send System 0x02 (restart into the ROM bootloader) on a raw bridge's
/// control port. No reply comes; the board leaves USB and comes back as
/// 303a:1001. Retried for a few seconds while Mujina lets go of the port.
async fn restart_to_bootloader(tty: &str) -> Result<(), String> {
    use crate::mgmt_protocol::bitaxe_raw::{Packet, Page};
    let frame = Packet::new(Page::System, 0x02, vec![0xB0, 0x07, 0x10, 0xAD]).encode();
    let tty = tty.to_string();
    tokio::task::spawn_blocking(move || {
        let mut last = String::new();
        for _ in 0..10 {
            match serialport::new(&tty, 115_200)
                .timeout(Duration::from_secs(1))
                .open()
            {
                Ok(mut port) => {
                    port.write_all(&frame).map_err(|e| e.to_string())?;
                    port.flush().map_err(|e| e.to_string())?;
                    std::thread::sleep(Duration::from_millis(200));
                    return Ok(());
                }
                Err(e) => last = e.to_string(),
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        Err(format!("cannot open {tty}: {last}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn label(board: &str) -> &str {
    BOARDS
        .iter()
        .find(|(b, _)| *b == board)
        .map(|(_, l)| *l)
        .unwrap_or("an unknown board")
}

/// Connect to the ROM bootloader on `tty` (resetting into it over
/// USB-Serial-JTAG when the chip is running), write `data` at 0x0, verify,
/// and reset the chip.
#[cfg(target_os = "linux")]
fn write_image(tty: &str, data: &[u8], mut progress: ProgressCb) -> Result<String, String> {
    use espflash::connection::{Connection, ResetAfterOperation, ResetBeforeOperation};
    use espflash::flasher::Flasher;
    use espflash::target::Chip;

    let info = serialport::available_ports()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find_map(|p| match p.port_type {
            serialport::SerialPortType::UsbPort(info) if p.port_name == tty => Some(info),
            _ => None,
        })
        .ok_or_else(|| format!("{tty} is not a USB serial port"))?;
    let port = serialport::new(tty, 115_200)
        .flow_control(serialport::FlowControl::None)
        .timeout(Duration::from_secs(3))
        .open_native()
        .map_err(|e| format!("cannot open {tty}: {e}"))?;
    let conn = Connection::new(
        port,
        info,
        ResetAfterOperation::HardReset,
        ResetBeforeOperation::DefaultReset,
        115_200,
    );
    let mut flasher = Flasher::connect(conn, true, true, false, Some(Chip::Esp32s3), None)
        .map_err(|e| format!("no answer from the bootloader: {e}"))?;
    let dev = flasher
        .device_info()
        .map(|d| {
            format!(
                "{} rev {}.{}, {} flash",
                d.chip,
                d.revision.map(|r| r.0).unwrap_or(0),
                d.revision.map(|r| r.1).unwrap_or(0),
                d.flash_size
            )
        })
        .unwrap_or_else(|_| "ESP32-S3".into());
    flasher
        .write_bin_to_flash(0, data, &mut progress)
        .map_err(|e| format!("write failed: {e}"))?;
    // A board sent here by nerdqx-raw's restart command boots with
    // RTC_CNTL_OPTION1.FORCE_DOWNLOAD_BOOT set; clear it, or the reset below
    // could land in the bootloader again instead of the new firmware.
    const RTC_CNTL_OPTION1: u32 = 0x6000_812C;
    if let Ok(v) = flasher.connection().read_reg(RTC_CNTL_OPTION1)
        && v & 1 != 0
    {
        let _ = flasher
            .connection()
            .write_reg(RTC_CNTL_OPTION1, v & !1, None);
    }
    // Over USB-Serial-JTAG the reset restarts the chip part way through
    // the RTS/DTR sequence, so the rest of it can fail with the device
    // already gone: not an error once the image is written and verified.
    if let Err(e) = flasher.connection().reset_after(true, Chip::Esp32s3) {
        debug!(error = %e, "Reset after flashing reported an error (the chip usually restarted anyway)");
    }
    Ok(dev)
}

#[cfg(not(target_os = "linux"))]
fn write_image(_tty: &str, _data: &[u8], _progress: ProgressCb) -> Result<String, String> {
    Err("flashing is only built for Linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Vec<u8> {
        let mut d = vec![0xFFu8; 0x10000];
        d[0] = 0xE9;
        d[12] = 9;
        d[13] = 0;
        d[0x8000] = 0xAA;
        d[0x8001] = 0x50;
        d
    }

    #[test]
    fn a_bootloader_request_is_taken_once_by_its_board() {
        request_bootloader("aa11");
        request_bootloader("aa11");
        assert!(!take_bootloader_request("bb22"));
        assert!(take_bootloader_request("aa11"));
        assert!(!take_bootloader_request("aa11"), "taken once");
    }

    #[test]
    fn raw_bridges_0_1_1_and_later_restart_into_their_bootloader() {
        assert_eq!(raw_version(0x0001), "0.1.0");
        assert_eq!(raw_version(0x0011), "0.1.1");
        assert!(!raw_can_restart_to_bootloader(0xcaf2, Some(0x0001)));
        assert!(raw_can_restart_to_bootloader(0xcaf2, Some(0x0011)));
        assert!(raw_can_restart_to_bootloader(0xcaf2, Some(0x0020)));
        assert!(!raw_can_restart_to_bootloader(0xcaf2, None));
        // nerdqaxe-raw: 0.0.1 can't, the 0.1.1 rebuild can
        assert!(!raw_can_restart_to_bootloader(0xcaf1, Some(0x0001)));
        assert!(raw_can_restart_to_bootloader(0xcaf1, Some(0x0011)));
        assert!(!raw_can_restart_to_bootloader(0xcafe, Some(0x0011)));
    }

    #[test]
    fn image_checks() {
        assert!(check_image(&image()).is_ok());
        let mut app_only = image();
        app_only[0x8000] = 0xFF;
        assert!(
            check_image(&app_only)
                .unwrap_err()
                .contains("partition table")
        );
        let mut esp32 = image();
        esp32[12] = 0;
        assert!(check_image(&esp32).unwrap_err().contains("chip ID 0"));
        assert!(check_image(&[0xE9; 100]).is_err());
    }

    #[test]
    fn library_adds_lists_and_removes() {
        let dir = std::env::temp_dir().join(format!("mujina-fw-{}", std::process::id()));
        let lib = Library::new(dir.join("bundled"), dir.join("up"));
        let meta = ImageMeta {
            label: "ESP-Miner 1.1.1".into(),
            kind: "stock".into(),
            board: "nerdqx".into(),
            ..Default::default()
        };
        assert!(
            lib.add(
                "x.bin",
                ImageMeta {
                    board: "s9".into(),
                    ..meta.clone()
                },
                &image()
            )
            .is_err()
        );
        let id = lib.add("esp miner/1.1.1.bin", meta, &image()).unwrap();
        assert_eq!(id, "upload:esp-miner-1.1.1.bin");
        let l = lib.list();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0]["board"], "nerdqx");
        assert!(l[0]["problem"].is_null());
        assert!(lib.path_of("upload:../x").is_none());
        lib.remove(&id).unwrap();
        assert!(lib.list().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn bundled_raw_images_check_out() {
        for p in [
            "nerdqx-raw/nerdqx-raw-merged.bin",
            "nerdqaxe-raw/nerdqaxe-raw-merged.bin",
        ] {
            let p = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../firmware")
                .join(p);
            if let Ok(d) = std::fs::read(&p) {
                check_image(&d).unwrap();
            }
        }
    }
}
