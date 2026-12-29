//! Tiny JSON config: API key, base URL, model.
//!
//! Stored at %APPDATA%\DeepseekHarnessRust\config.json on Windows
//! (~/.config/deepseek-harness-rust/config.json elsewhere).
//! The API key is stored in plain text — this is a personal tool,
//! treat that file like a password. Setting the DEEPSEEK_API_KEY
//! environment variable overrides the saved key and nothing is written.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
pub const DEFAULT_MODEL: &str = "deepseek-flash";
pub const MODELS: [&str; 2] = ["deepseek-flash", "deepseek-v4-pro"];

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: DEFAULT_BASE_URL.to_owned(),
            model: DEFAULT_MODEL.to_owned(),
        }
    }
}

fn config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));

    base.map(|b| {
        #[cfg(windows)]
        let dir = b.join("DeepseekHarnessRust");
        #[cfg(not(windows))]
        let dir = b.join("deepseek-harness-rust");
        dir.join("config.json")
    })
}

impl Config {
    pub fn load() -> Self {
        let mut cfg = config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default();
        if cfg.base_url.trim().is_empty() {
            cfg.base_url = DEFAULT_BASE_URL.to_owned();
        }
        if cfg.model.trim().is_empty() {
            cfg.model = DEFAULT_MODEL.to_owned();
        }
        if let Ok(key) = std::env::var("DEEPSEEK_API_KEY") {
            if !key.trim().is_empty() {
                cfg.api_key = key.trim().to_owned();
            }
        }
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path().ok_or("找不到設定檔目錄")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())
    }
}
