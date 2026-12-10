//! What the web UI keeps across restarts (`console-state.json` in the state
//! directory): best shares, found blocks, shares all time, the last day of
//! hashrate history, and the page's own settings. The first start carries
//! over the old Python dashboard's `dashboard-state.json`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

pub struct Records {
    path: Option<PathBuf>,
    data: Mutex<Value>,
}

impl Records {
    /// Load `path`, or the first of `legacy` that exists.
    pub fn load(path: PathBuf, legacy: &[PathBuf]) -> Self {
        let read = |p: &Path| {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .filter(Value::is_object)
        };
        let data = read(&path)
            .or_else(|| {
                legacy.iter().find_map(|p| {
                    let v = read(p)?;
                    tracing::info!(from = %p.display(), to = %path.display(), "web UI: carried over the old dashboard's records");
                    Some(v)
                })
            })
            .unwrap_or_else(|| json!({}));
        Self {
            path: Some(path),
            data: Mutex::new(data),
        }
    }

    pub fn in_memory() -> Self {
        Self {
            path: None,
            data: Mutex::new(json!({})),
        }
    }

    pub fn get(&self, key: &str) -> Value {
        self.data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub fn snapshot(&self) -> Value {
        self.data.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Change the records; returns them as changed.
    pub fn update(&self, f: impl FnOnce(&mut Value)) -> Value {
        let mut d = self.data.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut d);
        d.clone()
    }

    /// Write to disk (atomically).
    pub fn flush(&self) {
        let Some(path) = &self.path else { return };
        let text = serde_json::to_string(&self.snapshot()).unwrap_or_default();
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        if std::fs::write(&tmp, text).is_ok()
            && let Err(e) = std::fs::rename(&tmp, path)
        {
            tracing::warn!(error = %e, path = %path.display(), "web UI: could not save records");
        }
    }

    /// The page's own settings (price lookup on or off).
    pub fn settings(&self) -> Value {
        let mut s = self.get("settings");
        if !s.is_object() {
            s = json!({});
        }
        if s.get("price").is_none() {
            s["price"] = json!(
                std::env::var("MUJINA_UI_PRICE")
                    .map(|v| v != "0")
                    .unwrap_or(true)
            );
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_over_legacy_then_saves_to_new_path() {
        let dir = std::env::temp_dir().join(format!("mujina-records-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("dashboard-state.json");
        std::fs::write(&old, r#"{"best_share_all_time": 123.0}"#).unwrap();
        let new = dir.join("console-state.json");
        let r = Records::load(new.clone(), &[old]);
        assert_eq!(r.get("best_share_all_time"), json!(123.0));
        r.update(|p| p["x"] = json!(1));
        r.flush();
        let again = Records::load(new, &[]);
        assert_eq!(again.get("x"), json!(1));
        assert_eq!(again.settings()["price"], json!(true));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
