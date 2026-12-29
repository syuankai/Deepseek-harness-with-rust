//! Local app state: settings + conversation index.
//!
//! The harness backend owns the real sessions (persisted under ~/.dsh);
//! we only remember display titles and which workspace each session used,
//! in %APPDATA%\DeepseekHarnessRust\config.json.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Config {
    /// Manual backend path override (empty = auto-detect).
    #[serde(default)]
    pub backend_override: String,
    /// Workspace folder new sessions start in (empty = user home).
    #[serde(default)]
    pub workspace: String,
    /// Sidebar open/closed, remembered across launches.
    #[serde(default = "default_true")]
    pub sidebar_open: bool,
    /// Local conversation index, newest first.
    #[serde(default)]
    pub conversations: Vec<ConversationMeta>,
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ConversationMeta {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
}

fn config_path() -> Option<PathBuf> {
    crate::detect::app_data_dir().map(|d| d.join("config.json"))
}

impl Config {
    pub fn load() -> Self {
        config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Config>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Some(path) = config_path() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(text) = serde_json::to_string_pretty(self) {
                let _ = std::fs::write(path, text);
            }
        }
    }

    /// Insert or update a conversation, keeping newest first. Caps the
    /// index so a long-lived install doesn't grow it without bound.
    pub fn remember_conversation(&mut self, session_id: &str, title: &str, cwd: &str) {
        self.conversations.retain(|c| c.session_id != session_id);
        self.conversations.insert(
            0,
            ConversationMeta {
                session_id: session_id.to_owned(),
                title: title.to_owned(),
                cwd: cwd.to_owned(),
            },
        );
        self.conversations.truncate(200);
        self.save();
    }

    pub fn title_for(&self, session_id: &str) -> Option<&str> {
        self.conversations
            .iter()
            .find(|c| c.session_id == session_id)
            .map(|c| c.title.as_str())
    }
}
