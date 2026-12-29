//! Our own harness profile: `rust`.
//!
//! One backend process serves both surfaces because the profile bundles
//! `@deepseek-ai/dsh-base` + `@deepseek-ai/dsh-web-app` +
//! `@deepseek-ai/dsh-acp-app` (verified against dsh 0.4.0-rc.1):
//! ACP over stdio for this native UI, and the official Web UI over HTTP
//! for plugin custom interfaces. Plugins installed into this profile are
//! therefore the same plugins the agent loads and the same ones whose
//! client bundles the official Web Client renders — no split-brain
//! between an "acp" profile and a "web" profile.
//!
//! The profile lives at `$DSH_HOME/profiles/rust` (default `~/.dsh`).
//! We create it only when missing; `cordis.patch.yml` is rewritten on
//! each launch to pin a free localhost port and disable the backend's
//! own browser handoff (we open plugin UI windows ourselves).

use std::net::TcpListener;
use std::path::PathBuf;

pub const PROFILE: &str = "rust";

pub fn dsh_home() -> PathBuf {
    if let Ok(home) = std::env::var("DSH_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    let base = if cfg!(windows) {
        std::env::var("USERPROFILE").unwrap_or_default()
    } else {
        std::env::var("HOME").unwrap_or_default()
    };
    PathBuf::from(base).join(".dsh")
}

pub fn profile_dir() -> PathBuf {
    dsh_home().join("profiles").join(PROFILE)
}

/// Create the profile if missing and pin the web port for this launch.
/// Returns the port the official Web UI will listen on.
pub fn ensure_profile() -> Result<u16, String> {
    let dir = profile_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("無法建立 profile 目錄 {}：{e}", dir.display()))?;

    let package = dir.join("package.json");
    if !package.exists() {
        let body = r#"{
  "name": "dsh-profile-rust",
  "private": true,
  "dependencies": {},
  "dsh": {
    "profile": {
      "bundles": [
        "@deepseek-ai/dsh-base",
        "@deepseek-ai/dsh-web-app",
        "@deepseek-ai/dsh-acp-app"
      ]
    }
  }
}
"#;
        std::fs::write(&package, body)
            .map_err(|e| format!("無法寫入 {}：{e}", package.display()))?;
    }

    let cordis = dir.join("cordis.yml");
    if !cordis.exists() {
        std::fs::write(&cordis, "[]\n")
            .map_err(|e| format!("無法寫入 {}：{e}", cordis.display()))?;
    }

    // Pick a free port now; the backend binds it moments later.
    let port = TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .unwrap_or(3197);

    // Row overrides replace the whole config, so restate every key.
    // openBrowser: false — plugin UI windows are opened by this app.
    let patch = format!(
        "# Managed by deepseek-harness-rust: pins the official Web UI port\n\
         # for plugin custom interfaces and disables browser handoff.\n\
         - id: web-runtime\n\
         \x20 config:\n\
         \x20   openBrowser: false\n\
         \x20   printUrl: true\n\
         \x20   surfaceContext: true\n\
         - id: webserver\n\
         \x20 config:\n\
         \x20   host: 127.0.0.1\n\
         \x20   port: {port}\n\
         \x20   compression: gzip\n\
         \x20   compressionLevel: 1\n\
         \x20   compressionThresholdBytes: 1024\n"
    );
    let patch_path = dir.join("cordis.patch.yml");
    std::fs::write(&patch_path, patch)
        .map_err(|e| format!("無法寫入 {}：{e}", patch_path.display()))?;

    Ok(port)
}
