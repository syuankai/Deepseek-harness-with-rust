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

/// The user's home directory, if the environment names one.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(home) = std::env::var_os("USERPROFILE") {
            if !home.is_empty() {
                return Some(PathBuf::from(home));
            }
        }
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The pre-v0.7 default workspace: the home directory itself. Only
/// used to recognise (and migrate) configs still pointing at it.
pub fn legacy_default_workspace() -> PathBuf {
    home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Default workspace for new sessions and the file browser:
/// `<Documents>/deepseek-harness` under the user's home
/// (`%USERPROFILE%\Documents\deepseek-harness` on Windows,
/// `~/Documents/deepseek-harness` elsewhere), so agent work lands in
/// one dedicated folder instead of scattered across the home dir.
pub fn default_workspace() -> PathBuf {
    match home_dir() {
        Some(home) => home.join("Documents").join("deepseek-harness"),
        None => PathBuf::from("deepseek-harness"),
    }
}

/// Create the default workspace folder if needed and return it.
/// Failure is reported to the caller, never fatal: the app still
/// starts, and the backend spawn / file browser surface the real
/// error if the folder truly cannot be used.
pub fn ensure_default_workspace() -> Result<PathBuf, String> {
    let dir = default_workspace();
    std::fs::create_dir_all(&dir)
        .map(|()| dir.clone())
        .map_err(|e| format!("建立預設工作區 {} 失敗：{e}", dir.display()))
}

/// Path equality tolerant of a trailing separator (and, on Windows,
/// of case and `/` vs `\`), for recognising a stored workspace that
/// is really the old home-directory default.
pub fn is_same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    fn normalize(p: &std::path::Path) -> String {
        let s = p.to_string_lossy();
        let s = s.trim_end_matches(['/', '\\']);
        #[cfg(windows)]
        {
            s.replace('/', "\\").to_lowercase()
        }
        #[cfg(not(windows))]
        {
            s.to_owned()
        }
    }
    let (a, b) = (normalize(a), normalize(b));
    !a.is_empty() && a == b
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn default_workspace_is_documents_deepseek_harness() {
        let dir = default_workspace();
        assert_eq!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("deepseek-harness")
        );
        if home_dir().is_some() {
            assert_eq!(
                dir.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str()),
                Some("Documents")
            );
            assert!(dir.starts_with(home_dir().unwrap()));
        }
    }

    #[test]
    fn is_same_path_ignores_trailing_separator() {
        assert!(is_same_path(Path::new("/home/u"), Path::new("/home/u/")));
        assert!(is_same_path(Path::new("/home/u/"), Path::new("/home/u")));
        assert!(!is_same_path(Path::new("/home/u"), Path::new("/home/u/docs")));
        assert!(!is_same_path(Path::new(""), Path::new("/home/u")));
    }
}
