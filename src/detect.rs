//! Finding the installed DeepSeek Harness backend (`dsh`) on this machine.
//!
//! Search order (first existing file wins):
//! 1. path the installer recorded in %APPDATA%\DeepseekHarnessRust\backend.txt
//! 2. user-configured override from settings
//! 3. official Desktop install: %LOCALAPPDATA%\Programs\DeepSeek Harness\
//!    resources\runtime\cli\bin\dsh.cmd (per-user NSIS install)
//! 4. npm global: %APPDATA%\npm\dsh.cmd
//! 5. %ProgramFiles%\DeepSeek Harness\resources\runtime\cli\bin\dsh.cmd
//! 6. `dsh` / `dsh.cmd` / `dsh.exe` on PATH

use std::path::PathBuf;

pub fn app_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("DeepseekHarnessRust"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|p| p.join("deepseek-harness-rust"))
    }
}

fn candidate_paths(override_path: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();

    if let Some(dir) = app_data_dir() {
        if let Ok(recorded) = std::fs::read_to_string(dir.join("backend.txt")) {
            let recorded = recorded.trim();
            if !recorded.is_empty() {
                out.push(PathBuf::from(recorded));
            }
        }
    }
    if !override_path.trim().is_empty() {
        out.push(PathBuf::from(override_path.trim()));
    }

    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            out.push(
                PathBuf::from(local)
                    .join("Programs")
                    .join("DeepSeek Harness")
                    .join("resources")
                    .join("runtime")
                    .join("cli")
                    .join("bin")
                    .join("dsh.cmd"),
            );
        }
        if let Some(roaming) = std::env::var_os("APPDATA") {
            out.push(PathBuf::from(roaming).join("npm").join("dsh.cmd"));
        }
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            out.push(
                PathBuf::from(pf)
                    .join("DeepSeek Harness")
                    .join("resources")
                    .join("runtime")
                    .join("cli")
                    .join("bin")
                    .join("dsh.cmd"),
            );
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in ["dsh.cmd", "dsh.exe", "dsh"] {
                out.push(dir.join(name));
            }
        }
    }
    out
}

/// Returns the first candidate that actually exists on disk.
pub fn find_backend(override_path: &str) -> Option<PathBuf> {
    candidate_paths(override_path)
        .into_iter()
        .find(|p| p.is_file())
}

pub fn default_workspace() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(home) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(home);
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}
