//! Local app state: settings + conversation index.
//!
//! The harness backend owns the real sessions (persisted under ~/.dsh);
//! we only remember display titles and which workspace each session used,
//! in %APPDATA%\DeepseekHarnessRust\config.json.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    /// Manual backend path override (empty = auto-detect).
    #[serde(default)]
    pub backend_override: String,
    /// Workspace folder new sessions start in (empty = the default
    /// `<Documents>/deepseek-harness`, see detect::default_workspace).
    #[serde(default)]
    pub workspace: String,
    /// One-time migration marker: configs written before the default
    /// workspace moved from the home directory to
    /// `<Documents>/deepseek-harness` have this false, so an empty /
    /// home-directory workspace is rewritten to the new default
    /// exactly once. After that, deliberately choosing the home
    /// directory again is respected.
    #[serde(default)]
    pub workspace_default_migrated: bool,
    /// Sidebar open/closed, remembered across launches.
    #[serde(default = "default_true")]
    pub sidebar_open: bool,
    /// Local conversation index, newest first.
    #[serde(default)]
    pub conversations: Vec<ConversationMeta>,
    /// UI font: "msjh" (Microsoft JhengHei, default) or "system".
    #[serde(default = "default_font_family")]
    pub font_family: String,
    /// Base UI font size in px (12-20).
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    /// Appearance: "dark" (default), "light" or "system".
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Renderer chosen at startup: "glow" (default) or "wgpu".
    #[serde(default = "default_renderer")]
    pub renderer: String,
    /// UI transition animations on/off.
    #[serde(default = "default_true")]
    pub animations: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend_override: String::new(),
            workspace: String::new(),
            workspace_default_migrated: false,
            sidebar_open: true,
            conversations: Vec::new(),
            font_family: default_font_family(),
            font_size: default_font_size(),
            theme: default_theme(),
            renderer: default_renderer(),
            animations: true,
        }
    }
}

fn default_font_family() -> String {
    "msjh".to_owned()
}

fn default_font_size() -> f32 {
    14.0
}

fn default_theme() -> String {
    "dark".to_owned()
}

fn default_renderer() -> String {
    "glow".to_owned()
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
        // `persist_migration` stays false when an existing config
        // could not be read/parsed: migrating in memory is fine,
        // but saving would overwrite the user's (recoverable) file
        // with defaults.
        let (mut config, persist_migration) = match config_path() {
            Some(path) => match std::fs::read_to_string(&path) {
                Ok(text) => match serde_json::from_str::<Config>(&text) {
                    Ok(config) => (config, true),
                    Err(_) => (Config::default(), false),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    (Config::default(), true)
                }
                Err(_) => (Config::default(), false),
            },
            None => (Config::default(), false),
        };
        if config.migrate_workspace() && persist_migration {
            config.save();
        }
        // Startup: make sure the default workspace folder exists
        // when it is the effective workspace (explicitly stored, or
        // empty meaning "use the default"). A custom workspace is
        // the user's own folder and is not created for them.
        // Failure only logs; it must not block startup.
        let ws = config.workspace.trim();
        if ws.is_empty()
            || crate::detect::is_same_path(
                std::path::Path::new(ws),
                &crate::detect::default_workspace(),
            )
        {
            if let Err(e) = crate::detect::ensure_default_workspace() {
                eprintln!("{e}");
            }
        }
        config
    }

    /// One-time move off the old home-directory default. Returns
    /// true when something changed and should be persisted. A
    /// workspace the user actually chose is left untouched.
    fn migrate_workspace(&mut self) -> bool {
        if self.workspace_default_migrated {
            return false;
        }
        self.workspace_default_migrated = true;
        let ws = self.workspace.trim();
        if ws.is_empty()
            || crate::detect::is_same_path(
                std::path::Path::new(ws),
                &crate::detect::legacy_default_workspace(),
            )
        {
            self.workspace = crate::detect::default_workspace()
                .to_string_lossy()
                .into_owned();
        }
        true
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

#[cfg(test)]
mod tests {
    use super::*;

    fn default_ws() -> String {
        crate::detect::default_workspace()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn empty_workspace_migrates_to_documents_default() {
        let mut config = Config::default();
        assert!(config.migrate_workspace());
        assert_eq!(config.workspace, default_ws());
        assert!(config.workspace_default_migrated);
        // Second run is a no-op.
        assert!(!config.migrate_workspace());
    }

    #[test]
    fn legacy_home_workspace_migrates() {
        let mut config = Config {
            workspace: crate::detect::legacy_default_workspace()
                .to_string_lossy()
                .into_owned(),
            ..Config::default()
        };
        assert!(config.migrate_workspace());
        assert_eq!(config.workspace, default_ws());
    }

    #[test]
    fn custom_workspace_is_left_alone() {
        let mut config = Config {
            workspace: "/somewhere/else".to_owned(),
            ..Config::default()
        };
        assert!(config.migrate_workspace()); // marker flips, value stays
        assert_eq!(config.workspace, "/somewhere/else");
    }

    #[test]
    fn home_chosen_after_migration_is_respected() {
        let home = crate::detect::legacy_default_workspace()
            .to_string_lossy()
            .into_owned();
        let mut config = Config {
            workspace: home.clone(),
            workspace_default_migrated: true,
            ..Config::default()
        };
        assert!(!config.migrate_workspace());
        assert_eq!(config.workspace, home);
    }
}
