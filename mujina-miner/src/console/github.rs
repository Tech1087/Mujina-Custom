//! Official stock firmware from GitHub, fetched the way ESP-Miner's own
//! one-click update does it: the release list of
//! `shufps/ESP-Miner-NerdQAxePlus`, and from a release the merged factory
//! image `esp-miner-factory-<model>-<tag>.bin` (bootloader, partition table,
//! app at 0x10000, web UI at 0x410000), which the Flash page writes at 0x0.
//!
//! Stable means what the firmware's own updater means: not marked a
//! pre-release and no `-rc` in the tag. A download is checked before it goes
//! into the image library: its size and (when GitHub publishes one) SHA256
//! against the release, the merged-image layout, the app's version against
//! the tag, and that the web UI partition is there.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::flash::{ImageMeta, Library, check_image, sha256_hex};

pub const REPO: &str = "shufps/ESP-Miner-NerdQAxePlus";
const RELEASES_URL: &str =
    "https://api.github.com/repos/shufps/ESP-Miner-NerdQAxePlus/releases?per_page=40";
/// Downloads come only from this repository's releases.
const DOWNLOAD_PREFIX: &str = "https://github.com/shufps/ESP-Miner-NerdQAxePlus/releases/download/";
/// The release list is asked for at most this often (GitHub allows 60
/// unauthenticated API calls an hour per address).
const CACHE_FOR: Duration = Duration::from_secs(600);
const MAX_IMAGE: usize = 16 << 20;
const USER_AGENT: &str = concat!("mujina-miner/", env!("CARGO_PKG_VERSION"));

/// Layout of the factory image (the firmware's partitions.csv).
const APP_AT: usize = 0x10000;
const WWW_AT: usize = 0x410000;
const WWW_LEN: usize = 3 << 20;

/// ESP-Miner's model name for a board id, as used in the asset names.
pub fn model(board: &str) -> Option<&'static str> {
    match board {
        "nerdqx" => Some("NerdQX"),
        "nerdqaxe++" => Some("NerdQAxe++"),
        _ => None,
    }
}

pub fn factory_name(board: &str, tag: &str) -> Option<String> {
    Some(format!("esp-miner-factory-{}-{tag}.bin", model(board)?))
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Release {
    pub tag: String,
    pub name: String,
    pub published_at: String,
    pub prerelease: bool,
    pub asset: String,
    pub url: String,
    pub size: u64,
    /// "sha256:<hex>" when GitHub publishes it.
    pub digest: Option<String>,
    pub notes: String,
}

/// Whether ESP-Miner's updater counts a release as stable.
fn stable(prerelease: bool, tag: &str) -> bool {
    !prerelease && !tag.contains("-rc")
}

/// The releases (newest first, as GitHub lists them) that carry a factory
/// image for `board`. Drafts are skipped.
pub fn parse_releases(list: &Value, board: &str) -> Vec<Release> {
    let mut out = vec![];
    for r in list.as_array().into_iter().flatten() {
        if r["draft"].as_bool().unwrap_or(false) {
            continue;
        }
        let Some(tag) = r["tag_name"].as_str() else {
            continue;
        };
        let Some(want) = factory_name(board, tag) else {
            continue;
        };
        let Some(a) = r["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["name"].as_str() == Some(want.as_str()))
        else {
            continue;
        };
        let Some(url) = a["browser_download_url"].as_str() else {
            continue;
        };
        out.push(Release {
            tag: tag.to_string(),
            name: r["name"].as_str().unwrap_or(tag).to_string(),
            published_at: r["published_at"].as_str().unwrap_or("").to_string(),
            prerelease: !stable(r["prerelease"].as_bool().unwrap_or(false), tag),
            asset: want,
            url: url.to_string(),
            size: a["size"].as_u64().unwrap_or(0),
            digest: a["digest"].as_str().map(str::to_string),
            notes: r["body"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(4000)
                .collect(),
        });
    }
    out
}

/// The app's version string (ESP-IDF app descriptor, right after the
/// first segment header of the app image).
pub fn app_version(image: &[u8]) -> Option<String> {
    let desc = image.get(APP_AT + 0x20..APP_AT + 0x20 + 0x30)?;
    if desc[0..4] != 0xABCD5432u32.to_le_bytes() {
        return None;
    }
    let v = &desc[0x10..0x30];
    let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
    std::str::from_utf8(&v[..end]).ok().map(str::to_string)
}

/// Everything a downloaded factory image must pass before it is kept.
pub fn check_download(data: &[u8], rel: &Release) -> Result<(), String> {
    if rel.size != 0 && data.len() as u64 != rel.size {
        return Err(format!(
            "got {} bytes, the release says {}",
            data.len(),
            rel.size
        ));
    }
    if let Some(d) = &rel.digest
        && let Some(want) = d.strip_prefix("sha256:")
        && !want.eq_ignore_ascii_case(&sha256_hex(data))
    {
        return Err("SHA256 does not match the release's".into());
    }
    check_image(data)?;
    if data.len() < WWW_AT + WWW_LEN {
        return Err("no web UI partition in the image (not a factory image?)".into());
    }
    if data[WWW_AT..WWW_AT + 4096].iter().all(|&b| b == 0xFF) {
        return Err("the web UI partition is empty".into());
    }
    match app_version(data) {
        Some(v) if v == rel.tag || v.trim_start_matches('v') == rel.tag.trim_start_matches('v') => {
            Ok(())
        }
        Some(v) => Err(format!("the app inside says {v}, not {}", rel.tag)),
        None => Err("no ESP-IDF app at 0x10000".into()),
    }
}

static CACHE: Mutex<Option<(Instant, Value)>> = Mutex::new(None);

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| e.to_string())
}

/// GitHub's release list, cached for `CACHE_FOR` unless `refresh`.
async fn release_list(refresh: bool) -> Result<Value, String> {
    if !refresh
        && let Some((at, v)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && at.elapsed() < CACHE_FOR
    {
        return Ok(v.clone());
    }
    let resp = client()?
        .get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub not reachable: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let reset = resp
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .filter(|v| *v == "0")
            .map(|_| " (GitHub's hourly limit for this address is used up; try later)")
            .unwrap_or("");
        return Err(format!("GitHub answered {status}{reset}"));
    }
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if !v.is_array() {
        return Err("GitHub's answer is not a release list".into());
    }
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), v.clone()));
    Ok(v)
}

/// The releases for a board, for the Flash page: which is the newest
/// stable one, and which are already in the library.
pub async fn releases(lib: &Library, board: &str, refresh: bool) -> Result<Value, String> {
    model(board).ok_or("board must be nerdqx or nerdqaxe++")?;
    let list = release_list(refresh).await?;
    let rels = parse_releases(&list, board);
    let latest = rels.iter().find(|r| !r.prerelease).map(|r| r.tag.clone());
    let have = lib.sources();
    let rows: Vec<Value> = rels
        .iter()
        .take(12)
        .map(|r| {
            let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
            v["in_library"] = have.get(&r.url).cloned().map_or(Value::Null, Value::String);
            v["latest"] = json!(Some(&r.tag) == latest.as_ref());
            v
        })
        .collect();
    Ok(json!({"repo": REPO, "board": board, "latest": latest, "releases": rows}))
}

/// Download a release's factory image for a board into the library; the
/// image id. An image already downloaded from the same URL is reused.
pub async fn download(lib: &Library, board: &str, tag: &str) -> Result<String, String> {
    model(board).ok_or("board must be nerdqx or nerdqaxe++")?;
    let list = release_list(false).await?;
    let rel = parse_releases(&list, board)
        .into_iter()
        .find(|r| r.tag == tag)
        .ok_or_else(|| format!("{tag} has no factory image for this board"))?;
    if !rel.url.starts_with(DOWNLOAD_PREFIX) {
        return Err(format!(
            "refusing a download from outside {REPO}: {}",
            rel.url
        ));
    }
    if let Some(id) = lib.sources().get(&rel.url) {
        return Ok(id.clone());
    }
    if rel.size > MAX_IMAGE as u64 {
        return Err(format!(
            "{} is {} bytes, over the 16 MB flash",
            rel.asset, rel.size
        ));
    }
    info!(url = %rel.url, "Downloading stock firmware from GitHub");
    let mut resp = client()?
        .get(&rel.url)
        .send()
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "download failed: GitHub answered {}",
            resp.status()
        ));
    }
    let mut data = Vec::with_capacity(rel.size as usize);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("download failed: {e}"))?
    {
        data.extend_from_slice(&chunk);
        if data.len() > MAX_IMAGE {
            return Err("download is larger than the 16 MB flash".into());
        }
    }
    check_download(&data, &rel)?;
    let sha = sha256_hex(&data);
    let meta = ImageMeta {
        label: format!("ESP-Miner {} (official, GitHub)", rel.tag),
        kind: "stock".into(),
        board: board.into(),
        notes: format!(
            "{} from {REPO}, published {}{}. sha256 {sha}",
            rel.asset,
            rel.published_at,
            if rel.prerelease { ", pre-release" } else { "" }
        ),
        added_at: None,
        source: Some(rel.url.clone()),
    };
    let id = lib.add(&rel.asset, meta, &data)?;
    info!(image = %id, sha256 = %sha, "Stock firmware downloaded");
    Ok(id)
}

use crate::tracing::prelude::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!([
            {"tag_name": "v1.1.3-rc1", "name": "v1.1.3-rc1", "draft": false, "prerelease": false,
             "published_at": "2026-11-11T10:00:00Z", "body": "rc",
             "assets": [{"name": "esp-miner-factory-NerdQX-v1.1.3-rc1.bin", "size": 1,
                         "browser_download_url": "https://github.com/shufps/ESP-Miner-NerdQAxePlus/releases/download/v1.1.3-rc1/esp-miner-factory-NerdQX-v1.1.3-rc1.bin"}]},
            {"tag_name": "v1.1.2", "name": "v1.1.2", "draft": false, "prerelease": false,
             "published_at": "2026-11-09T18:40:00Z", "body": "notes",
             "assets": [
                {"name": "esp-miner-NerdQX.bin", "size": 3232096, "browser_download_url": "https://x/a"},
                {"name": "www.bin", "size": 3145728, "browser_download_url": "https://x/w"},
                {"name": "esp-miner-factory-NerdQX-v1.1.2.bin", "size": 15794176,
                 "digest": "sha256:00",
                 "browser_download_url": "https://github.com/shufps/ESP-Miner-NerdQAxePlus/releases/download/v1.1.2/esp-miner-factory-NerdQX-v1.1.2.bin"},
                {"name": "esp-miner-factory-NerdQAxe++-v1.1.2.bin", "size": 15794176,
                 "browser_download_url": "https://github.com/shufps/ESP-Miner-NerdQAxePlus/releases/download/v1.1.2/esp-miner-factory-NerdQAxe++-v1.1.2.bin"}]},
            {"tag_name": "v1.1.4", "draft": true, "prerelease": false, "assets": [
                {"name": "esp-miner-factory-NerdQX-v1.1.4.bin", "browser_download_url": "https://x/d"}]},
            {"tag_name": "v1.0.37.5-LTS", "name": "LTS", "draft": false, "prerelease": false,
             "published_at": "2026-11-01T00:00:00Z", "assets": [
                {"name": "esp-miner-factory-NerdQAxe++-v1.0.37.5-LTS.bin", "size": 5,
                 "browser_download_url": "https://github.com/shufps/ESP-Miner-NerdQAxePlus/releases/download/v1.0.37.5-LTS/esp-miner-factory-NerdQAxe++-v1.0.37.5-LTS.bin"}]}
        ])
    }

    #[test]
    fn picks_each_boards_factory_image_like_the_firmware_does() {
        let qx = parse_releases(&sample(), "nerdqx");
        assert_eq!(
            qx.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>(),
            ["v1.1.3-rc1", "v1.1.2"],
            "drafts and releases without this board's image are left out"
        );
        assert!(qx[0].prerelease, "an -rc tag is a pre-release");
        assert!(!qx[1].prerelease);
        assert_eq!(qx[1].asset, "esp-miner-factory-NerdQX-v1.1.2.bin");
        assert_eq!(qx[1].digest.as_deref(), Some("sha256:00"));
        let qa = parse_releases(&sample(), "nerdqaxe++");
        assert_eq!(
            qa.iter().map(|r| r.tag.as_str()).collect::<Vec<_>>(),
            ["v1.1.2", "v1.0.37.5-LTS"]
        );
        assert!(parse_releases(&sample(), "bitaxe").is_empty());
    }

    /// A factory image the way the release workflow merges one.
    fn factory(version: &str) -> Vec<u8> {
        let mut d = vec![0xFFu8; WWW_AT + WWW_LEN];
        d[0] = 0xE9;
        d[12..14].copy_from_slice(&9u16.to_le_bytes());
        d[0x8000] = 0xAA;
        d[0x8001] = 0x50;
        d[APP_AT] = 0xE9;
        d[APP_AT + 0x20..APP_AT + 0x24].copy_from_slice(&0xABCD5432u32.to_le_bytes());
        let v = &mut d[APP_AT + 0x30..APP_AT + 0x50];
        v.fill(0);
        v[..version.len()].copy_from_slice(version.as_bytes());
        d[WWW_AT..WWW_AT + 16].fill(0x11);
        d
    }

    fn rel(tag: &str, data: &[u8], digest: bool) -> Release {
        Release {
            tag: tag.into(),
            name: tag.into(),
            published_at: String::new(),
            prerelease: false,
            asset: String::new(),
            url: String::new(),
            size: data.len() as u64,
            digest: digest.then(|| format!("sha256:{}", sha256_hex(data))),
            notes: String::new(),
        }
    }

    #[test]
    fn a_download_must_be_the_release_it_claims_to_be() {
        let img = factory("v1.1.2");
        assert_eq!(app_version(&img).as_deref(), Some("v1.1.2"));
        assert_eq!(check_download(&img, &rel("v1.1.2", &img, true)), Ok(()));
        assert_eq!(check_download(&img, &rel("v1.1.2", &img, false)), Ok(()));
        // another version inside
        assert!(check_download(&img, &rel("v1.1.3", &img, false)).is_err());
        // truncated, or tampered with
        let mut r = rel("v1.1.2", &img, true);
        r.size += 1;
        assert!(check_download(&img, &r).is_err());
        let mut bad = img.clone();
        bad[100] ^= 1;
        assert!(check_download(&bad, &rel("v1.1.2", &img, true)).is_err());
        // an app-only update file, or one without the web UI
        let app_only = img[APP_AT..].to_vec();
        assert!(check_download(&app_only, &rel("v1.1.2", &app_only, false)).is_err());
        let mut no_www = img.clone();
        no_www[WWW_AT..WWW_AT + 16].fill(0xFF);
        assert!(check_download(&no_www, &rel("v1.1.2", &no_www, false)).is_err());
    }
}
