//! DeepSeek Harness desktop, light edition.
//!
//! The official desktop app is Electron around a web UI (~1.98 GB RAM with
//! the interface open). This is a native egui frontend that talks ACP
//! (Agent Client Protocol, JSON-RPC over stdio) to the *real* harness
//! backend (`dsh --profile rust`, base+web+acp bundles) — same sessions, same models, same tools,
//! no webview. Every model list, model switch, prompt and permission
//! answer is a real backend request; nothing is simulated.
//!
//! Startup is staged so the first frame is just the shell:
//!   stage 1: window + layout
//!   stage 2: config + backend detection (worker thread)
//!   stage 3: spawn backend + initialize (worker/reader threads)
//!   stage 4: session/list + session/new -> enabled model list
//! The UI thread never blocks on IO.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod acp;
mod config;
mod detect;
mod files;
mod markdown;
mod plugins;
mod profile;
mod terminal;
mod ui_theme;

use acp::{AcpClient, BackendEvent};
use config::Config;
use eframe::egui;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use ui_theme::*;

const INSTALL_URL: &str = "https://deepseek.com/en/harness";
/// Cap rendered history; older messages stay in the backend session log.
const MAX_RENDERED_MESSAGES: usize = 200;

// Design tokens (palette, radius/spacing/type ladders, elevation,
// icon + semibold helpers) live in ui_theme, shared by all modules.
// Motion: Fluent transitions run 100-300ms ease-out. Hover is the
// fastest, sidebar/modal/menu moves sit in the 200-250ms band.
const ANIM_PRESS: f32 = 0.10;
const ANIM_FAST: f32 = 0.15;
const ANIM_NORMAL: f32 = 0.20;
const ANIM_SLOW: f32 = 0.25;

/// Delay before the single automatic backend retry/restart, so a
/// just-exited backend process has time to fully release its ports.
const AUTO_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(1500);

#[derive(Clone, PartialEq)]
enum MsgKind {
    User,
    Assistant,
    Tool,
    Error,
    System,
}

struct Message {
    kind: MsgKind,
    text: String,
    reasoning: String,
    tool_call_id: Option<String>,
    tool_status: String,
    tool_detail: String,
}

impl Message {
    fn simple(kind: MsgKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            reasoning: String::new(),
            tool_call_id: None,
            tool_status: String::new(),
            tool_detail: String::new(),
        }
    }
}

#[derive(Clone)]
struct Attachment {
    path: PathBuf,
    name: String,
    is_image: bool,
}

/// One selectable value of a backend config option. The value is kept
/// as raw JSON (string / bool / number / ...) and sent back to the
/// backend verbatim — plugin-provided options are not always strings.
#[derive(Clone)]
struct Choice {
    value: Value,
    name: String,
    group: String,
}

/// One backend config option (model, reasoning effort, or anything a
/// plugin added, e.g. an agent-team toggle). All select-type options
/// are kept, not just the two we know by name.
#[derive(Clone)]
struct ConfigOption {
    id: String,
    name: String,
    #[allow(dead_code)]
    category: String,
    current: Value,
    current_name: String,
    choices: Vec<Choice>,
}

#[derive(Clone, Default)]
struct SessionOptions {
    options: Vec<ConfigOption>,
}

impl SessionOptions {
    fn get(&self, id: &str) -> Option<&ConfigOption> {
        self.options.iter().find(|o| o.id == id)
    }
    fn model(&self) -> Option<&ConfigOption> {
        self.get("model")
    }
    fn effort(&self) -> Option<&ConfigOption> {
        self.get("reasoning_effort")
    }
    fn current_model_name(&self) -> String {
        self.model()
            .map(|o| o.current_name.clone())
            .unwrap_or_default()
    }
}

/// Human-readable form of a raw option value. Model values are opaque
/// JSON strings like `["provider","model"]`; show the model part.
fn value_display(value: &Value) -> String {
    match value {
        Value::String(s) => {
            if let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(s) {
                if let Some(last) = parts.last().and_then(Value::as_str) {
                    return last.to_owned();
                }
            }
            s.clone()
        }
        Value::Bool(true) => "開啟".to_owned(),
        Value::Bool(false) => "關閉".to_owned(),
        Value::Null => "—".to_owned(),
        other => other.to_string(),
    }
}

fn entry_name(entry: &Value) -> Option<String> {
    for key in ["name", "label", "title", "displayName", "description"] {
        if let Some(name) = entry[key].as_str() {
            if !name.trim().is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// Recursively collect choices: entries may be plain values, {value,
/// name} objects, provider groups {name, options:[...]}, or an option
/// that is itself selectable and also has children.
fn collect_choices(entries: &[Value], group: &str, out: &mut Vec<Choice>) {
    for entry in entries {
        let children = entry["options"].as_array();
        let own_value = if entry.is_object() {
            entry.get("value").or_else(|| entry.get("id")).cloned()
        } else if entry.is_string() || entry.is_number() || entry.is_boolean() {
            Some(entry.clone())
        } else {
            None
        };
        match (own_value, children) {
            (Some(value), children) => {
                let name = entry_name(entry)
                    .unwrap_or_else(|| value_display(&value));
                if !out.iter().any(|c| c.value == value) {
                    out.push(Choice {
                        value,
                        name: name.clone(),
                        group: group.to_owned(),
                    });
                }
                if let Some(children) = children {
                    collect_choices(children, &name, out);
                }
            }
            (None, Some(children)) => {
                let group_name = entry_name(entry)
                    .unwrap_or_else(|| group.to_owned());
                collect_choices(children, &group_name, out);
            }
            (None, None) => {}
        }
    }
}

/// Parse the backend's session configOptions tolerantly: plugin-added
/// models/options may use non-string values, missing names, nested
/// groups, or boolean toggles, and none of that may drop them.
fn parse_options(config_options: &Value) -> SessionOptions {
    let mut out = SessionOptions::default();
    let entries: Vec<Value> = match config_options {
        Value::Array(arr) => arr.clone(),
        // Some backends key options by id instead of listing them.
        Value::Object(map) => map
            .iter()
            .map(|(id, opt)| {
                let mut opt = opt.clone();
                if opt["id"].is_null() {
                    opt["id"] = json!(id);
                }
                opt
            })
            .collect(),
        _ => return out,
    };
    for opt in &entries {
        let id = ["id", "configId", "key"]
            .iter()
            .find_map(|k| opt[k].as_str())
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            continue;
        }
        let current = ["currentValue", "current_value", "value", "defaultValue"]
            .iter()
            .find_map(|k| opt.get(*k))
            .cloned()
            .unwrap_or(Value::Null);
        let mut choices = Vec::new();
        if let Some(groups) = opt["options"].as_array() {
            collect_choices(groups, "", &mut choices);
        }
        // Boolean toggles (common for plugin options) may carry no
        // choice list; synthesize on/off so they stay switchable.
        let kind = opt["type"].as_str().unwrap_or_default();
        if choices.is_empty() && (kind == "boolean" || current.is_boolean()) {
            choices = vec![
                Choice {
                    value: json!(true),
                    name: "開啟".to_owned(),
                    group: String::new(),
                },
                Choice {
                    value: json!(false),
                    name: "關閉".to_owned(),
                    group: String::new(),
                },
            ];
        }
        if choices.is_empty() && kind != "select" && !kind.is_empty() {
            continue; // text/number inputs etc. are not menu material
        }
        let current_name = choices
            .iter()
            .find(|c| c.value == current)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| value_display(&current));
        let name = entry_name(opt).unwrap_or_else(|| match id.as_str() {
            "model" => "模型".to_owned(),
            "reasoning_effort" => "推理等級".to_owned(),
            other => other.to_owned(),
        });
        out.options.push(ConfigOption {
            id,
            name,
            category: opt["category"].as_str().unwrap_or_default().to_owned(),
            current,
            current_name,
            choices,
        });
    }
    out
}

/// Empty-state headline, re-rolled on each launch / new conversation.
const EMPTY_TITLES: &[&str] = &[
    "探索未至之境",
    "今天想構建什麼？",
    "把想法變成現實",
    "從一行程式開始",
    "有什麼新點子？",
    "讓我們動手吧",
    "未知的領域，等你開拓",
    "寫下你的下一步",
    "靈感從這裡出發",
    "準備好大幹一場了嗎？",
    "探索、構建、迭代",
    "你的下一個專案在等你",
];

fn random_empty_title() -> String {
    // Time-seeded xorshift; no rand dependency for one headline.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut x = seed ^ 0x2545_f491_4f6c_dd1d;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    EMPTY_TITLES[(x % EMPTY_TITLES.len() as u64) as usize].to_owned()
}

enum AppEvent {
    ConfigLoaded(Config),
    BackendVersion(String),
    BackendSpawned(AcpClient, PathBuf),
    BackendSpawnFailed(String),
    /// The delayed automatic retry fired; carries the token it was
    /// scheduled with so a manual reconnect in the meantime (which
    /// bumps the token) cancels it instead of double-spawning.
    AutoRetryBackend(u64),
    FilesPicked(Vec<PathBuf>),
    WorkspacePicked(PathBuf),
    UpdateChecked(Result<UpdateInfo, String>),
    /// Streaming progress of the installer download (bytes so far,
    /// total bytes; total is 0 when neither the release asset nor
    /// the HTTP response named a size).
    UpdateDownloadProgress { downloaded: u64, total: u64 },
    /// Installer download finished: path of the downloaded
    /// *-Setup.exe in the temp folder, or the real error.
    UpdateDownloaded(Result<PathBuf, String>),
}

#[derive(Clone)]
struct UpdateInfo {
    tag: String,
    url: String,
    newer: bool,
    /// The release's *-Setup.exe asset, when it has one.
    setup: Option<SetupAsset>,
}

/// One downloadable installer asset from a GitHub release
/// (`DeepseekHarnessRust-<version>-Setup.exe`, see
/// docs/workflow-build.yml / installer/deepseek-harness-rust.iss).
#[derive(Clone)]
struct SetupAsset {
    name: String,
    download_url: String,
    size: u64,
}

#[derive(PartialEq, Clone, Copy)]
enum SettingsTab {
    General,
    Interface,
    Backend,
    About,
}

enum UpdateState {
    Idle,
    Checking,
    Done(Result<UpdateInfo, String>),
}

/// Download/install half of the update flow, driven by the
/// 「下載並更新」 / 「立即安裝並重新啟動」 buttons in Settings → About.
/// (`Installing` is only constructed on Windows.)
#[derive(Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
enum UpdateDownloadState {
    Idle,
    Downloading { downloaded: u64, total: u64 },
    /// Installer downloaded to this temp path, ready to run.
    Downloaded(PathBuf),
    /// Real error, shown verbatim with a retry button. `downloaded`
    /// keeps the installer path when only launching it failed, so
    /// the retry re-runs the installer instead of re-downloading.
    Failed {
        message: String,
        downloaded: Option<PathBuf>,
    },
    /// Installer launched; the app is closing so it can replace
    /// the running exe.
    Installing,
}

/// A clicked update button, executed after the settings card.
enum UpdateAction {
    Check,
    Download,
    Install(PathBuf),
}

#[derive(PartialEq, Clone, Copy)]
enum View {
    Chat,
    Plugins,
    Files,
    Terminal,
}

struct PermissionPrompt {
    request_id: Value,
    tool_title: String,
    options: Vec<(String, String)>,
}

struct App {
    // staged loading
    started_loading: bool,
    status: String,
    config: Config,
    backend_path: Option<PathBuf>,
    backend_missing: bool,
    client: Option<AcpClient>,
    backend_ready: bool,
    /// Backend process exited (Disconnected) and has not been
    /// replaced yet; drives the manual "重新連接後端" entry points.
    backend_disconnected: bool,
    /// Automatic retry/restart attempts since the last successful
    /// Ready or manual reconnect. Capped at 1 so a backend that
    /// keeps failing cannot loop forever.
    auto_restart_attempts: u32,
    /// A delayed automatic retry is scheduled and not yet fired.
    auto_retry_pending: bool,
    /// Bumped on every manual reconnect / new schedule; a pending
    /// AutoRetryBackend whose token no longer matches is dropped.
    retry_token: u64,
    /// Disconnected events still expected from backend processes we
    /// deliberately replaced (manual reconnect while one was live:
    /// dropping its stdin makes it exit and report Disconnected,
    /// which must not be mistaken for the new backend dying).
    stale_disconnects_expected: u32,
    image_prompts: bool,
    app_events: Receiver<AppEvent>,
    app_tx: Sender<AppEvent>,
    backend_events: Receiver<BackendEvent>,
    backend_tx: Sender<BackendEvent>,

    view: View,
    /// Page-switch fade: prev_view detects the switch, the target
    /// bool flips so animate_bool replays 0->1 (see fade_toggle).
    prev_view: View,
    view_fade_target: bool,
    /// Empty-state title fade, same toggle trick; primed on the
    /// first frame so the startup appearance also animates.
    empty_fade_target: bool,
    empty_fade_primed: bool,
    empty_fade_t: f32,
    sidebar_open: bool,
    messages: Vec<Message>,
    input: String,
    attachments: Vec<Attachment>,

    // sessions
    current_session: Option<String>,
    active_sessions: HashSet<String>,
    options_by_session: HashMap<String, SessionOptions>,
    backend_sessions: Vec<(String, String)>, // (id, cwd) from session/list
    switching_to: Option<String>,
    prompt_in_flight: Option<String>,
    assistant_turn: Option<usize>,
    switching_model: bool,
    usage: Option<(u64, u64)>,

    backend_version: String,
    web_url: Option<String>,
    conversation_search: String,
    focus_search: bool,
    search_focused: bool,
    composer_focused: bool,
    effort_drag: Option<f32>,
    // model menu (model + reasoning + plugin options in one popup)
    model_menu_open: bool,
    model_menu_section: Option<String>,
    model_search: String,
    refreshing_options: bool,
    empty_title: String,
    plugin_page: plugins::PluginPage,
    file_browser: Option<files::FileBrowser>,
    terminal: terminal::Terminal,
    permission: Option<PermissionPrompt>,
    log_lines: Vec<String>,
    settings_status: String,
    // settings modal
    settings_open: bool,
    settings_tab: SettingsTab,
    update_state: UpdateState,
    update_download: UpdateDownloadState,
    /// Renderer this process actually started with (config may differ
    /// after the user changes it; that takes effect on restart).
    startup_renderer: String,
}

impl App {
    fn new(config: Config) -> Self {
        let (app_tx, app_events) = channel();
        let (backend_tx, backend_events) = channel();
        Self {
            started_loading: false,
            status: "載入中…".to_owned(),
            sidebar_open: config.sidebar_open,
            startup_renderer: config.renderer.clone(),
            config,
            backend_path: None,
            backend_missing: false,
            client: None,
            backend_ready: false,
            backend_disconnected: false,
            auto_restart_attempts: 0,
            auto_retry_pending: false,
            retry_token: 0,
            stale_disconnects_expected: 0,
            image_prompts: false,
            app_events,
            app_tx,
            backend_events,
            backend_tx,
            view: View::Chat,
            prev_view: View::Chat,
            view_fade_target: true,
            empty_fade_target: false,
            empty_fade_primed: false,
            empty_fade_t: 0.0,
            messages: Vec::new(),
            input: String::new(),
            attachments: Vec::new(),
            current_session: None,
            active_sessions: HashSet::new(),
            options_by_session: HashMap::new(),
            backend_sessions: Vec::new(),
            switching_to: None,
            prompt_in_flight: None,
            assistant_turn: None,
            switching_model: false,
            usage: None,
            backend_version: String::new(),
            web_url: None,
            conversation_search: String::new(),
            focus_search: false,
            search_focused: false,
            composer_focused: false,
            effort_drag: None,
            model_menu_open: false,
            model_menu_section: None,
            model_search: String::new(),
            refreshing_options: false,
            empty_title: random_empty_title(),
            plugin_page: plugins::PluginPage::new(),
            file_browser: None,
            terminal: terminal::Terminal::new(),
            permission: None,
            log_lines: Vec::new(),
            settings_status: String::new(),
            settings_open: false,
            settings_tab: SettingsTab::General,
            update_state: UpdateState::Idle,
            update_download: UpdateDownloadState::Idle,
        }
    }

    fn workspace(&self) -> String {
        if self.config.workspace.trim().is_empty() {
            detect::default_workspace().to_string_lossy().into_owned()
        } else {
            self.config.workspace.clone()
        }
    }

    fn current_options(&self) -> SessionOptions {
        self.current_session
            .as_ref()
            .and_then(|id| self.options_by_session.get(id))
            .cloned()
            .unwrap_or_default()
    }

    /// Stage 2+3 on a worker thread: load config, detect backend, spawn it.
    /// Runs automatically on the first frame (and on every reconnect):
    /// the backend is pulled up with no user action and no official
    /// UI window — the rust profile sets openBrowser:false, and we
    /// only speak ACP over its stdio.
    fn start_loading(&mut self, ctx: &egui::Context) {
        self.started_loading = true;
        self.status = "讀取設定、偵測並自動拉起後端（不開啟官方 UI）…".to_owned();
        let app_tx = self.app_tx.clone();
        let backend_tx = self.backend_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let config = Config::load();
            let workspace = if config.workspace.trim().is_empty() {
                detect::default_workspace()
            } else {
                PathBuf::from(config.workspace.trim())
            };
            let found = detect::find_backend(&config.backend_override);
            let _ = app_tx.send(AppEvent::ConfigLoaded(config));
            ctx.request_repaint();
            match found {
                Some(path) => {
                    // Our rust profile: base+web+acp in one backend, so
                    // plugins, settings and models are one world.
                    if let Err(e) = profile::ensure_profile() {
                        let _ = app_tx.send(AppEvent::BackendSpawnFailed(e.clone()));
                        let _ = backend_tx.send(BackendEvent::Log(e));
                        return;
                    }
                    match AcpClient::spawn(&path, &workspace, backend_tx, ctx.clone())
                    {
                    Ok(client) => {
                        // Real backend version, for plugin compatibility checks.
                        let version = run_backend_version(&path);
                        let _ = app_tx.send(AppEvent::BackendVersion(version));
                        let _ = app_tx.send(AppEvent::BackendSpawned(client, path));
                    }
                    Err(e) => {
                        let _ = app_tx.send(AppEvent::BackendSpawnFailed(e));
                    }
                    }
                }
                None => {
                    let _ = app_tx.send(AppEvent::BackendSpawnFailed(
                        "找不到 DeepSeek Harness 後端（dsh）".to_owned(),
                    ));
                }
            }
            ctx.request_repaint();
        });
    }

    /// Manual reconnect (settings page, missing page, disconnected
    /// banner, plugin restart): resets the automatic-retry budget
    /// and cancels any scheduled automatic retry.
    fn reconnect(&mut self, ctx: &egui::Context) {
        self.auto_restart_attempts = 0;
        self.auto_retry_pending = false;
        self.retry_token += 1;
        self.reconnect_inner(ctx);
    }

    /// Shared teardown + re-detect/respawn. Clears the current
    /// session binding (a fresh session is created once the new
    /// backend is Ready; the message list stays on screen).
    fn reconnect_inner(&mut self, ctx: &egui::Context) {
        if self.client.is_some() && !self.backend_disconnected {
            // Replacing a still-live backend: dropping the client
            // closes its stdin, it exits, and its Disconnected event
            // is still on the way — mark it stale so it cannot kill
            // the replacement. (An already-disconnected backend has
            // reported its exit; nothing more is coming from it.)
            self.stale_disconnects_expected += 1;
        }
        self.client = None;
        self.backend_ready = false;
        self.backend_missing = false;
        self.backend_disconnected = false;
        self.current_session = None;
        self.active_sessions.clear();
        self.prompt_in_flight = None;
        self.assistant_turn = None;
        self.permission = None;
        self.started_loading = false;
        self.start_loading(ctx);
    }

    /// Schedule the single automatic retry/restart after
    /// AUTO_RETRY_DELAY on a background thread. `reason` is shown in
    /// the status bar and the log; callers check the attempt budget
    /// (auto_restart_attempts == 0) before calling.
    fn schedule_auto_retry(&mut self, ctx: &egui::Context, reason: String) {
        self.auto_restart_attempts += 1;
        self.auto_retry_pending = true;
        self.retry_token += 1;
        let token = self.retry_token;
        self.status = reason.clone();
        self.log_lines.push(reason);
        let app_tx = self.app_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(AUTO_RETRY_DELAY);
            let _ = app_tx.send(AppEvent::AutoRetryBackend(token));
            ctx.request_repaint();
        });
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.app_events.try_recv() {
            match event {
                AppEvent::ConfigLoaded(config) => {
                    self.sidebar_open = config.sidebar_open;
                    ANIMATIONS.store(
                        config.animations,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    self.config = config;
                    self.status = "啟動後端…".to_owned();
                }
                AppEvent::BackendVersion(version) => {
                    self.backend_version = version;
                }
                AppEvent::BackendSpawned(client, path) => {
                    self.backend_path = Some(path);
                    self.backend_disconnected = false;
                    self.status = "連接後端（initialize）…".to_owned();
                    client.initialize(self.backend_tx.clone());
                    self.client = Some(client);
                }
                AppEvent::BackendSpawnFailed(message) => {
                    self.backend_ready = false;
                    if self.auto_restart_attempts == 0 {
                        // First pull-up failed (not found / profile /
                        // spawn error): retry once automatically
                        // before bothering the user with the missing
                        // page. Detection runs again on the retry, so
                        // a backend installed in the meantime is found.
                        self.backend_missing = false;
                        self.schedule_auto_retry(
                            ctx,
                            format!("第一次拉起失敗（{message}），自動重試中…"),
                        );
                    } else {
                        self.backend_missing = true;
                        self.status = format!("自動重試後仍無法拉起後端：{message}");
                        self.log_lines.push(self.status.clone());
                    }
                }
                AppEvent::AutoRetryBackend(token) => {
                    if token == self.retry_token && self.auto_retry_pending {
                        self.auto_retry_pending = false;
                        self.reconnect_inner(ctx);
                        // start_loading overwrote the status; restate
                        // that this pull-up is the automatic retry.
                        self.status =
                            "自動重試中：重新偵測並拉起後端（不開啟官方 UI）…".to_owned();
                    }
                    // Stale token: a manual reconnect superseded this
                    // scheduled retry; drop it silently.
                }
                AppEvent::FilesPicked(paths) => {
                    for path in paths {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.to_string_lossy().into_owned());
                        let is_image = matches!(
                            path.extension()
                                .and_then(|e| e.to_str())
                                .unwrap_or_default()
                                .to_ascii_lowercase()
                                .as_str(),
                            "png" | "jpg" | "jpeg" | "webp" | "gif"
                        );
                        self.attachments.push(Attachment { path, name, is_image });
                    }
                }
                AppEvent::UpdateChecked(result) => {
                    self.update_state = UpdateState::Done(result);
                }
                AppEvent::UpdateDownloadProgress { downloaded, total } => {
                    if matches!(
                        self.update_download,
                        UpdateDownloadState::Downloading { .. }
                    ) {
                        self.update_download = UpdateDownloadState::Downloading {
                            downloaded,
                            total,
                        };
                    }
                }
                AppEvent::UpdateDownloaded(result) => {
                    self.update_download = match result {
                        Ok(path) => UpdateDownloadState::Downloaded(path),
                        Err(message) => UpdateDownloadState::Failed {
                            message,
                            downloaded: None,
                        },
                    };
                }
                AppEvent::WorkspacePicked(path) => {
                    if let Some(browser) = &mut self.file_browser {
                        browser.set_root(path.clone());
                    }
                    self.config.workspace = path.to_string_lossy().into_owned();
                    self.config.save();
                    self.settings_status =
                        "工作區已更新，之後的新對話會用這個資料夾".to_owned();
                }
            }
        }

        while let Ok(event) = self.backend_events.try_recv() {
            self.handle_backend_event(event, ctx);
        }
    }

    fn handle_backend_event(&mut self, event: BackendEvent, ctx: &egui::Context) {
        match event {
            BackendEvent::Ready {
                agent_name,
                image_prompts,
            } => {
                self.backend_ready = true;
                self.backend_missing = false;
                self.backend_disconnected = false;
                // A backend that reached Ready earns a fresh
                // automatic-restart budget for its next exit.
                self.auto_restart_attempts = 0;
                self.image_prompts = image_prompts;
                self.status = format!("已連接 {agent_name}，載入對話與模型…");
                if let Some(client) = &self.client {
                    client.list_sessions(self.backend_tx.clone());
                    let cwd = self.workspace();
                    client.new_session(&cwd, self.backend_tx.clone());
                }
                let backend = self.backend_path.clone();
                self.plugin_page
                    .ensure_market_installed(backend.as_deref(), ctx);
            }
            BackendEvent::SessionList(sessions) => {
                self.backend_sessions = sessions;
            }
            BackendEvent::SessionActive {
                session_id,
                config_options,
                is_new,
            } => {
                self.active_sessions.insert(session_id.clone());
                self.options_by_session
                    .insert(session_id.clone(), parse_options(&config_options));
                let is_switch_target = self.switching_to.as_deref() == Some(&session_id);
                if self.current_session.is_none() || is_switch_target || is_new {
                    self.current_session = Some(session_id.clone());
                    self.switching_to = None;
                    self.status = "就緒".to_owned();
                    if !is_new {
                        self.messages.push(Message::simple(
                            MsgKind::System,
                            "已接續後端 session。歷史紀錄保存在後端，這裡顯示接續後的訊息。",
                        ));
                    }
                }
            }
            BackendEvent::ConfigUpdated {
                session_id,
                config_options,
            } => {
                self.options_by_session
                    .insert(session_id, parse_options(&config_options));
                if self.switching_model {
                    self.status = "已切換（後端確認）".to_owned();
                } else if self.refreshing_options {
                    self.status = "模型清單已更新".to_owned();
                }
                self.switching_model = false;
                self.refreshing_options = false;
            }
            BackendEvent::Update { session_id, update } => {
                if self.current_session.as_deref() == Some(&session_id) {
                    self.apply_update(&update);
                }
            }
            BackendEvent::PermissionRequest {
                request_id,
                session_id: _,
                tool_title,
                options,
            } => {
                self.permission = Some(PermissionPrompt {
                    request_id,
                    tool_title,
                    options,
                });
            }
            BackendEvent::PromptDone {
                session_id,
                stop_reason,
            } => {
                if self.prompt_in_flight.as_deref() == Some(&session_id) {
                    self.prompt_in_flight = None;
                    self.assistant_turn = None;
                    if stop_reason != "error" {
                        self.status = "就緒".to_owned();
                    }
                }
            }
            BackendEvent::Error { context, message } => {
                self.switching_model = false;
                self.refreshing_options = false;
                if context == "session/prompt" {
                    self.messages
                        .push(Message::simple(MsgKind::Error, message));
                    self.status = "後端回報錯誤".to_owned();
                } else {
                    self.status = format!("{context} 失敗：{message}");
                    self.log_lines.push(format!("[{context}] {message}"));
                }
            }
            BackendEvent::UnsupportedRequest { request_id, method } => {
                self.log_lines
                    .push(format!("未支援的後端請求 {method}，已回覆 method not found"));
                if let Some(client) = &self.client {
                    client.respond_method_not_found(&request_id);
                }
            }
            BackendEvent::Disconnected(status) => {
                if self.stale_disconnects_expected > 0 {
                    // Exit notice from a backend we deliberately
                    // replaced; the current one is unaffected.
                    self.stale_disconnects_expected -= 1;
                    self.log_lines
                        .push(format!("忽略舊後端程序的結束通知（{status}）"));
                    return;
                }
                self.backend_ready = false;
                self.backend_disconnected = true;
                self.prompt_in_flight = None;
                self.assistant_turn = None;
                if self.auto_restart_attempts == 0 {
                    // Mid-run exit (or death during initialize, before
                    // Ready): restart once automatically. The restart
                    // reuses reconnect, so the current session binding
                    // is cleared and a fresh session starts on Ready.
                    self.schedule_auto_retry(
                        ctx,
                        format!(
                            "後端已結束（{status}），自動重啟中…（將重新接續新 session）"
                        ),
                    );
                } else {
                    self.status = format!(
                        "後端已結束（{status}），自動重啟後仍失敗，請手動重新連接"
                    );
                    self.log_lines.push(self.status.clone());
                }
            }
            BackendEvent::WebUi(url) => {
                self.web_url = Some(url);
            }
            BackendEvent::Log(line) => {
                self.log_lines.push(line);
                if self.log_lines.len() > 200 {
                    self.log_lines.drain(..100);
                }
            }
        }
    }

    fn apply_update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                let text = update["content"]["text"].as_str().unwrap_or_default();
                if text.is_empty() {
                    return;
                }
                let idx = self.ensure_assistant_turn();
                self.messages[idx].text.push_str(text);
            }
            "agent_thought_chunk" => {
                let text = update["content"]["text"].as_str().unwrap_or_default();
                if text.is_empty() {
                    return;
                }
                let idx = self.ensure_assistant_turn();
                self.messages[idx].reasoning.push_str(text);
            }
            "tool_call" => {
                let mut msg = Message::simple(
                    MsgKind::Tool,
                    update["title"].as_str().unwrap_or("工具呼叫"),
                );
                msg.tool_call_id = update["toolCallId"].as_str().map(str::to_owned);
                msg.tool_status = update["status"]
                    .as_str()
                    .unwrap_or("in_progress")
                    .to_owned();
                if !update["rawInput"].is_null() {
                    msg.tool_detail = format!(
                        "輸入：{}",
                        serde_json::to_string_pretty(&update["rawInput"])
                            .unwrap_or_default()
                    );
                }
                self.messages.push(msg);
                self.assistant_turn = None;
            }
            "tool_call_update" => {
                let id = update["toolCallId"].as_str().unwrap_or_default();
                if let Some(msg) = self
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|m| m.tool_call_id.as_deref() == Some(id))
                {
                    msg.tool_status = update["status"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let content = &update["content"];
                    if !content.is_null() {
                        let text = extract_content_text(content);
                        if !text.trim().is_empty() {
                            if !msg.tool_detail.is_empty() {
                                msg.tool_detail.push_str("\n\n");
                            }
                            msg.tool_detail.push_str("輸出：\n");
                            msg.tool_detail.push_str(text.trim());
                        }
                    }
                }
            }
            "config_option_update" => {
                if let Some(session_id) = self.current_session.clone() {
                    self.options_by_session.insert(
                        session_id,
                        parse_options(&update["configOptions"]),
                    );
                }
            }
            "usage_update" => {
                let used = update["used"].as_u64().unwrap_or_default();
                let size = update["size"].as_u64().unwrap_or_default();
                if size > 0 {
                    self.usage = Some((used, size));
                }
            }
            _ => {}
        }
    }

    fn ensure_assistant_turn(&mut self) -> usize {
        if let Some(idx) = self.assistant_turn {
            if idx < self.messages.len() {
                return idx;
            }
        }
        self.messages
            .push(Message::simple(MsgKind::Assistant, String::new()));
        let idx = self.messages.len() - 1;
        self.assistant_turn = Some(idx);
        idx
    }
}

impl App {
    fn new_chat(&mut self) {
        self.empty_title = random_empty_title();
        // Replay the empty-state title fade for the new chat.
        self.empty_fade_target = !self.empty_fade_target;
        if let Some(client) = &self.client {
            self.messages.clear();
            self.assistant_turn = None;
            self.usage = None;
            self.status = "建立新對話…".to_owned();
            let cwd = self.workspace();
            client.new_session(&cwd, self.backend_tx.clone());
        }
    }

    fn switch_conversation(&mut self, session_id: &str, cwd: &str) {
        if self.current_session.as_deref() == Some(session_id) {
            self.view = View::Chat;
            return;
        }
        self.view = View::Chat;
        self.messages.clear();
        self.assistant_turn = None;
        self.usage = None;
        if self.active_sessions.contains(session_id) {
            // Already live in this backend process: just select it.
            self.current_session = Some(session_id.to_owned());
            self.status = "就緒".to_owned();
        } else if let Some(client) = &self.client {
            self.switching_to = Some(session_id.to_owned());
            self.status = "接續對話（session/resume）…".to_owned();
            client.resume_session(session_id, cwd, self.backend_tx.clone());
        }
    }

    fn send_prompt(&mut self) {
        let text = self.input.trim().to_owned();
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }
        let (Some(client), Some(session_id)) = (&self.client, &self.current_session) else {
            self.status = "後端尚未就緒".to_owned();
            return;
        };
        if self.prompt_in_flight.is_some() {
            return;
        }
        let client = client.clone();
        let session_id = session_id.clone();
        let attachments = std::mem::take(&mut self.attachments);
        self.input.clear();

        let mut display = text.clone();
        for att in &attachments {
            display.push_str(&format!("\n[附件] {}", att.name));
        }
        self.messages.push(Message::simple(MsgKind::User, display));
        self.prompt_in_flight = Some(session_id.clone());
        self.assistant_turn = None;
        self.status = "後端工作中…".to_owned();

        // Remember title from the first user message.
        let title: String = text.chars().take(40).collect();
        if !title.is_empty() && self.config.title_for(&session_id).is_none() {
            let cwd = self.workspace();
            self.config.remember_conversation(&session_id, &title, &cwd);
        }

        let backend_tx = self.backend_tx.clone();
        let image_prompts = self.image_prompts;
        // Reading/encoding attachments and writing the request happen off
        // the UI thread.
        std::thread::spawn(move || {
            let mut content = Vec::new();
            if !text.is_empty() {
                content.push(json!({"type": "text", "text": text}));
            }
            for att in &attachments {
                if att.is_image && image_prompts {
                    match std::fs::read(&att.path) {
                        Ok(bytes) => {
                            use base64::Engine;
                            let mime = match att
                                .path
                                .extension()
                                .and_then(|e| e.to_str())
                                .unwrap_or_default()
                                .to_ascii_lowercase()
                                .as_str()
                            {
                                "jpg" | "jpeg" => "image/jpeg",
                                "webp" => "image/webp",
                                "gif" => "image/gif",
                                _ => "image/png",
                            };
                            content.push(json!({
                                "type": "image",
                                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                                "mimeType": mime,
                            }));
                            continue;
                        }
                        Err(e) => {
                            content.push(json!({
                                "type": "text",
                                "text": format!("[附件讀取失敗 {}: {e}]", att.name),
                            }));
                            continue;
                        }
                    }
                }
                // Non-image (or backend route can't take images): hand the
                // backend a real file reference it can open with its tools.
                let uri = format!(
                    "file:///{}",
                    att.path.to_string_lossy().replace('\\', "/").trim_start_matches('/')
                );
                content.push(json!({
                    "type": "resource_link",
                    "uri": uri,
                    "name": att.name,
                }));
            }
            client.prompt(&session_id, Value::Array(content), backend_tx);
        });
    }

    fn pick_files(&self, ctx: &egui::Context) {
        let app_tx = self.app_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(paths) = rfd::FileDialog::new()
                .set_title("加入檔案")
                .pick_files()
            {
                let _ = app_tx.send(AppEvent::FilesPicked(paths));
                ctx.request_repaint();
            }
        });
    }

    fn pick_workspace(&self, ctx: &egui::Context) {
        let app_tx = self.app_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(path) = rfd::FileDialog::new()
                .set_title("選擇工作區資料夾")
                .pick_folder()
            {
                let _ = app_tx.send(AppEvent::WorkspacePicked(path));
                ctx.request_repaint();
            }
        });
    }
}

/// `dsh --version` from the real backend binary (for plugin compatibility).
fn run_backend_version(program: &std::path::Path) -> String {
    let ext = program
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut cmd = if cfg!(windows) && (ext == "cmd" || ext == "bat") {
        let mut c = std::process::Command::new("cmd.exe");
        c.arg("/C").arg(program);
        c
    } else {
        std::process::Command::new(program)
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// Pull plain text out of ACP tool-call content blocks.
fn extract_content_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(extract_content_text)
            .collect::<Vec<_>>()
            .join("\n"),
        serde_json::Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(|t| t.as_str()) {
                text.to_owned()
            } else if let Some(inner) = map.get("content") {
                extract_content_text(inner)
            } else {
                serde_json::to_string_pretty(content).unwrap_or_default()
            }
        }
        other => other.to_string(),
    }
}

#[derive(Clone, Copy)]
enum RailIcon {
    Chat,
    Puzzle,
    Folder,
    Terminal,
    Gear,
}

/// One activity-rail button: rounded tile, accent bar when selected,
/// hand-drawn stroke icon (no emoji font dependence).
fn rail_button(ui: &mut egui::Ui, icon: RailIcon, selected: bool, tip: &str) -> bool {
    let size = egui::vec2(48.0, 48.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let dark = ui.visuals().dark_mode;
    let hover_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("rail_hover", tip)),
        response.hovered() && !selected,
        ANIM_FAST,
    );
    let press_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("rail_press", tip)),
        response.is_pointer_button_down_on() && !selected,
        ANIM_PRESS,
    );
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, RADIUS_M, row_selected(dark));
    } else {
        if hover_t > 0.01 {
            painter.rect_filled(rect, RADIUS_M, with_alpha(row_hover(dark), hover_t));
        }
        if press_t > 0.01 {
            painter.rect_filled(rect, RADIUS_M, with_alpha(row_press(dark), press_t));
        }
    }
    if selected {
        // Accent bar on the left edge, like the reference rail.
        let bar = egui::Rect::from_min_size(
            egui::pos2(rect.min.x - 6.0, rect.center().y - 14.0),
            egui::vec2(3.5, 28.0),
        );
        painter.rect_filled(bar, RADIUS_PILL, accent_text(dark));
    }
    let color = if selected {
        text_primary(dark)
    } else {
        // Hover also lifts the glyph colour, not just the fill.
        lerp_color(text_secondary(dark), text_primary(dark), hover_t)
    };
    if icons_ready() {
        let glyph = match icon {
            RailIcon::Chat => glyph::CHAT,
            RailIcon::Puzzle => glyph::PUZZLE,
            RailIcon::Folder => glyph::FOLDER,
            RailIcon::Terminal => glyph::COMMAND_PROMPT,
            RailIcon::Gear => glyph::SETTINGS,
        };
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::new(20.0, icon_family()),
            color,
        );
        return response.on_hover_text(tip).clicked();
    }
    let stroke = egui::Stroke::new(1.8, color);
    let c = rect.center();
    let r = egui::Rect::from_center_size(c, egui::vec2(22.0, 22.0));
    match icon {
        RailIcon::Chat => {
            painter.rect_stroke(r, RADIUS_S, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [egui::pos2(c.x - 5.0, r.max.y), egui::pos2(c.x - 5.0, r.max.y + 5.0)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x - 5.0, r.max.y + 5.0), egui::pos2(c.x + 2.0, r.max.y)],
                stroke,
            );
            for dx in [-5.0, 0.0, 5.0] {
                painter.circle_filled(egui::pos2(c.x + dx, c.y), 1.6, color);
            }
        }
        RailIcon::Puzzle => {
            // Puzzle-ish: rounded square with a knob on top.
            painter.rect_stroke(
                egui::Rect::from_center_size(
                    egui::pos2(c.x, c.y + 2.0),
                    egui::vec2(20.0, 18.0),
                ),
                RADIUS_S,
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.circle_stroke(egui::pos2(c.x, c.y - 8.0), 4.0, stroke);
        }
        RailIcon::Folder => {
            let pts = vec![
                egui::pos2(r.min.x, r.min.y + 4.0),
                egui::pos2(c.x - 2.0, r.min.y + 4.0),
                egui::pos2(c.x + 2.0, r.min.y + 8.0),
                egui::pos2(r.max.x, r.min.y + 8.0),
                egui::pos2(r.max.x, r.max.y),
                egui::pos2(r.min.x, r.max.y),
            ];
            painter.add(egui::Shape::closed_line(pts, stroke));
        }
        RailIcon::Terminal => {
            painter.rect_stroke(r, RADIUS_S, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [egui::pos2(c.x - 6.0, c.y - 4.0), egui::pos2(c.x - 1.0, c.y)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x - 1.0, c.y), egui::pos2(c.x - 6.0, c.y + 4.0)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x + 2.0, c.y + 5.0), egui::pos2(c.x + 7.0, c.y + 5.0)],
                stroke,
            );
        }
        RailIcon::Gear => {
            painter.circle_stroke(c, 5.0, stroke);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                let dir = egui::vec2(a.cos(), a.sin());
                painter.line_segment(
                    [c + dir * 7.5, c + dir * 11.0],
                    egui::Stroke::new(2.2, color),
                );
            }
        }
    }
    response.on_hover_text(tip).clicked()
}

/// Fluent visuals from the ui_theme palette: blue-grey layered
/// surfaces, translucent hairlines, alpha state overlays, one
/// accent, e2 popup / e3 window shadows.
fn fluent_visuals(dark: bool) -> egui::Visuals {
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.panel_fill = canvas_bg(dark);
    v.window_fill = overlay_bg(dark);
    v.window_corner_radius = egui::CornerRadius::same(RADIUS_MODAL as u8);
    v.menu_corner_radius = egui::CornerRadius::same(RADIUS_L as u8);
    v.popup_shadow = elevation(dark, 2, 1.0);
    v.window_shadow = elevation(dark, 3, 1.0);
    v.window_stroke = egui::Stroke::new(1.0, hairline_strong(dark));
    v.faint_bg_color = faint_bg(dark);
    v.extreme_bg_color = extreme_bg(dark);
    v.text_edit_bg_color = Some(extreme_bg(dark));
    v.selection.bg_fill = selection_tint(dark);
    v.selection.stroke = egui::Stroke::new(1.0, accent_text(dark));
    v.hyperlink_color = accent_text(dark);
    v.weak_text_color = Some(text_tertiary(dark));
    v.warn_fg_color = warning_text(dark);
    v.error_fg_color = danger_text(dark);
    v.code.bg_color = faint_bg(dark);
    v.code.text_color = Some(text_secondary(dark));
    let stroke = egui::Stroke::new(1.0, hairline(dark));
    for widget in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(RADIUS_CONTROL as u8);
        widget.bg_stroke = stroke;
        widget.fg_stroke = egui::Stroke::new(1.0, text_primary(dark));
    }
    // Alpha state ladder over any surface: rest faint, hover /
    // open a step stronger, press the selection tint.
    v.widgets.inactive.bg_fill = row_hover(dark);
    v.widgets.hovered.bg_fill = row_selected(dark);
    v.widgets.open.bg_fill = row_selected(dark);
    v.widgets.active.bg_fill = selection_tint(dark);
    v.widgets.noninteractive.bg_fill = egui::Color32::TRANSPARENT;
    v
}

fn polished_visuals() -> egui::Visuals {
    fluent_visuals(true)
}

fn light_visuals() -> egui::Visuals {
    fluent_visuals(false)
}

/// One row of the model menu: label left, current value + chevron
/// right (official style), hover reveal. Returns true when clicked.
fn menu_row(ui: &mut egui::Ui, label: &str, value: &str, chevron: bool) -> bool {
    menu_row_icon(ui, None, label, value, chevron)
}

fn menu_row_icon(
    ui: &mut egui::Ui,
    icon: Option<(&str, &str)>,
    label: &str,
    value: &str,
    chevron: bool,
) -> bool {
    let width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, MENU_ROW_HEIGHT), egui::Sense::click());
    let dark = ui.visuals().dark_mode;
    let hover_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("menu_row_hover", label)),
        response.hovered(),
        ANIM_FAST,
    );
    let press_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("menu_row_press", label)),
        response.is_pointer_button_down_on(),
        ANIM_PRESS,
    );
    if hover_t > 0.01 {
        ui.painter()
            .rect_filled(rect, RADIUS_M, with_alpha(row_hover(dark), hover_t));
    }
    if press_t > 0.01 {
        ui.painter()
            .rect_filled(rect, RADIUS_M, with_alpha(row_press(dark), press_t));
    }
    let painter = ui.painter();
    let label_color = lerp_color(text_secondary(dark), text_primary(dark), hover_t);
    let mut label_x = rect.min.x + SPACE_M;
    if let Some((glyph, fallback)) = icon {
        paint_icon(
            painter,
            egui::pos2(label_x + 8.0, rect.center().y),
            glyph,
            fallback,
            16.0,
            label_color,
        );
        label_x += 24.0;
    }
    painter.text(
        egui::pos2(label_x, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(TEXT_UI),
        label_color,
    );
    let mut right = rect.max.x - SPACE_M;
    if chevron {
        paint_icon(
            painter,
            egui::pos2(right - 6.0, rect.center().y),
            glyph::CHEVRON_RIGHT,
            "›",
            14.0,
            text_tertiary(dark),
        );
        right -= 20.0;
    }
    if !value.is_empty() {
        // Truncate long values so the row never overflows the menu.
        let shown: String = if value.chars().count() > 24 {
            format!("{}…", value.chars().take(23).collect::<String>())
        } else {
            value.to_owned()
        };
        painter.text(
            egui::pos2(right, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            shown,
            egui::FontId::proportional(TEXT_CAPTION),
            text_tertiary(dark),
        );
    }
    response.clicked()
}

/// Resolve the config theme choice ("dark" / "light" / "system").
fn visuals_for(theme: &str, ctx: &egui::Context) -> egui::Visuals {
    match theme {
        "light" => light_visuals(),
        "system" if ctx.system_theme() == Some(egui::Theme::Light) => {
            light_visuals()
        }
        _ => polished_visuals(),
    }
}

/// Whether transition animations are enabled (config.animations),
/// mirrored here for free functions like nav_row.
static ANIMATIONS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

fn animations_on() -> bool {
    ANIMATIONS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Fluent ease-out transition of a boolean state over `duration`
/// seconds (egui 0.38 animate_bool_with_time_and_easing with
/// cubic_out; animate_bool_responsive is the same easing but takes
/// its duration from Style::animation_time). Returns 0..=1.
/// With animations disabled in config it jumps straight to the end
/// state. Callers must call this every frame with the current
/// state — including while a modal/menu is closed — because egui
/// returns the end value on the very first call for an id, which
/// would skip the fade-in.
fn animate_bool(
    ctx: &egui::Context,
    id: egui::Id,
    value: bool,
    duration: f32,
) -> f32 {
    if animations_on() {
        ctx.animate_bool_with_time_and_easing(
            id,
            value,
            duration,
            egui::emath::easing::cubic_out,
        )
    } else if value {
        1.0
    } else {
        0.0
    }
}

/// Fade-in factor replayed by flipping `target`: animate_bool
/// animates toward the bool, so opacity is the raw value when the
/// target is true and its complement when false. Flipping the
/// target (page switch, new chat) therefore always starts the
/// opacity near 0 and eases to 1, with a single persistent id —
/// a fresh id per replay would return the end value immediately.
/// Must be called every frame, like animate_bool. With animations
/// disabled animate_bool jumps to the end, so this returns 1.
fn fade_toggle(
    ctx: &egui::Context,
    id: egui::Id,
    target: bool,
    duration: f32,
) -> f32 {
    let raw = animate_bool(ctx, id, target, duration);
    if target {
        raw
    } else {
        1.0 - raw
    }
}

/// Small rounded badge like the official HARNESS / 預覽版 tags:
/// selection tint under accent text.
fn badge(ui: &mut egui::Ui, text: &str) {
    let dark = ui.visuals().dark_mode;
    egui::Frame::new()
        .fill(selection_tint(dark))
        .corner_radius(RADIUS_S)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                strong_text(text.to_owned())
                    .size(TEXT_MICRO)
                    .color(accent_text(dark)),
            );
        });
}

/// Truncate by approximate pixel width (CJK ~1em, ASCII ~0.55em)
/// so long Chinese plugin/conversation names cannot overflow rows.
fn truncate_to_width(text: &str, max_px: f32, font_size: f32) -> String {
    let mut width = 0.0;
    let mut out = String::new();
    for ch in text.chars() {
        let w = if (ch as u32) >= 0x2E80 {
            font_size
        } else {
            font_size * 0.55
        };
        if width + w > max_px {
            out.push('…');
            return out;
        }
        width += w;
        out.push(ch);
    }
    out
}

/// Full-width navigation row (icon + label), Fluent reveal style:
/// alpha overlay on hover/press, selected overlay + accent bar +
/// semibold label. Alignment: icon centred at +18, label at +36.
fn nav_row(
    ui: &mut egui::Ui,
    glyph: &str,
    fallback: &str,
    label: &str,
    selected: bool,
) -> bool {
    nav_row_enabled(ui, glyph, fallback, label, selected, true, None)
}

fn nav_row_enabled(
    ui: &mut egui::Ui,
    glyph: &str,
    fallback: &str,
    label: &str,
    selected: bool,
    enabled: bool,
    tip: Option<&str>,
) -> bool {
    let width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, NAV_ROW_HEIGHT), egui::Sense::click());
    let dark = ui.visuals().dark_mode;
    let hover_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("nav_hover", label)),
        enabled && response.hovered() && !selected,
        ANIM_FAST,
    );
    let press_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("nav_press", label)),
        enabled && response.is_pointer_button_down_on() && !selected,
        ANIM_PRESS,
    );
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, RADIUS_M, row_selected(dark));
        let bar = egui::Rect::from_min_size(
            egui::pos2(rect.min.x + 2.0, rect.center().y - 10.0),
            egui::vec2(3.0, 20.0),
        );
        painter.rect_filled(bar, RADIUS_PILL, accent_text(dark));
    } else {
        if hover_t > 0.01 {
            painter.rect_filled(rect, RADIUS_M, with_alpha(row_hover(dark), hover_t));
        }
        if press_t > 0.01 {
            painter.rect_filled(rect, RADIUS_M, with_alpha(row_press(dark), press_t));
        }
    }
    let color = if !enabled {
        text_tertiary(dark)
    } else if selected {
        text_primary(dark)
    } else {
        lerp_color(text_secondary(dark), text_primary(dark), hover_t)
    };
    paint_icon(
        painter,
        egui::pos2(rect.min.x + 18.0, rect.center().y),
        glyph,
        fallback,
        16.0,
        color,
    );
    let shown = truncate_to_width(label, (width - 48.0).max(32.0), TEXT_UI);
    painter.text(
        egui::pos2(rect.min.x + 36.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        shown,
        if selected {
            strong_font_id(TEXT_UI)
        } else {
            egui::FontId::proportional(TEXT_UI)
        },
        color,
    );
    let response = match tip {
        Some(tip) => response.on_hover_text(tip),
        None => response,
    };
    enabled && response.clicked()
}

/// Self-drawn circular composer button (+ / stop / send). Unlike an
/// egui Button — whose rect is fixed by layout, so it cannot scale
/// without shifting neighbours — this paints its own circle, so
/// hover lightens it and press shrinks it slightly (Fluent press
/// feedback), both eased via animate_bool and disabled wholesale
/// by config.animations. Returns true when clicked.
fn circle_button(
    ui: &mut egui::Ui,
    glyph: &str,
    fallback: &str,
    fill: egui::Color32,
    glyph_color: egui::Color32,
    enabled: bool,
    tip: &str,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(CIRCLE_BUTTON, CIRCLE_BUTTON), egui::Sense::click());
    let hover_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("circle_hover", tip)),
        enabled && response.hovered(),
        ANIM_FAST,
    );
    let press_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("circle_press", tip)),
        enabled && response.is_pointer_button_down_on(),
        ANIM_PRESS,
    );
    let radius = (CIRCLE_BUTTON / 2.0) * (1.0 + 0.03 * hover_t - 0.10 * press_t);
    let dark = ui.visuals().dark_mode;
    // Disabled is a neutral faint disc, not a washed-out accent.
    let base = if enabled { fill } else { faint_bg(dark) };
    let color = if fill == accent_fill(dark) && enabled {
        lerp_color(
            lerp_color(base, accent_fill_hover(dark), hover_t),
            accent_fill_press(dark),
            press_t,
        )
    } else {
        lerp_color(
            lerp_color(base, egui::Color32::WHITE, 0.14 * hover_t),
            egui::Color32::BLACK,
            0.12 * press_t,
        )
    };
    let painter = ui.painter();
    painter.circle_filled(rect.center(), radius, color);
    let glyph_color = if enabled {
        glyph_color
    } else {
        text_tertiary(dark)
    };
    if icons_ready() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::new(16.0, icon_family()),
            glyph_color,
        );
    } else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            fallback,
            egui::FontId::proportional(TEXT_BODY),
            glyph_color,
        );
    }
    enabled && response.on_hover_text(tip).clicked()
}

/// 40px brand mark: accent-gradient rounded square with a glyph.
fn brand_mark(ui: &mut egui::Ui, dark: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, RADIUS_L, accent_fill(dark));
    // Vertical sheen: lighter top half, clipped by eye to the tile
    // (inset so it never spills past the rounded corners).
    let sheen = egui::Rect::from_min_max(
        rect.min + egui::vec2(2.0, 2.0),
        egui::pos2(rect.max.x - 2.0, rect.center().y),
    );
    paint_vertical_gradient(
        painter,
        sheen,
        with_alpha(egui::Color32::WHITE, 0.22),
        egui::Color32::TRANSPARENT,
    );
    paint_top_highlight(painter, rect, RADIUS_L, dark);
    paint_icon(
        painter,
        rect.center(),
        glyph::CHAT,
        "D",
        20.0,
        egui::Color32::WHITE,
    );
}

/// One empty-state suggestion card (icon + title + description).
fn suggestion_card(
    ui: &mut egui::Ui,
    glyph: &str,
    fallback: &str,
    title: &str,
    desc: &str,
    width: f32,
    dark: bool,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, 76.0), egui::Sense::click());
    let hover_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("suggestion_hover", title)),
        response.hovered(),
        ANIM_FAST,
    );
    let press_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("suggestion_press", title)),
        response.is_pointer_button_down_on(),
        ANIM_PRESS,
    );
    let painter = ui.painter();
    painter.rect_filled(rect, RADIUS_L, card_bg(dark));
    if hover_t > 0.01 {
        painter.rect_filled(rect, RADIUS_L, with_alpha(row_hover(dark), hover_t));
    }
    if press_t > 0.01 {
        painter.rect_filled(rect, RADIUS_L, with_alpha(row_press(dark), press_t));
    }
    painter.rect_stroke(
        rect,
        RADIUS_L,
        egui::Stroke::new(1.0, hairline(dark)),
        egui::StrokeKind::Inside,
    );
    paint_top_highlight(painter, rect, RADIUS_L, dark);
    paint_icon(
        painter,
        egui::pos2(rect.min.x + 20.0, rect.min.y + 22.0),
        glyph,
        fallback,
        18.0,
        accent_text(dark),
    );
    painter.text(
        egui::pos2(rect.min.x + 40.0, rect.min.y + 22.0),
        egui::Align2::LEFT_CENTER,
        title,
        strong_font_id(TEXT_UI),
        lerp_color(text_secondary(dark), text_primary(dark), hover_t),
    );
    painter.text(
        egui::pos2(rect.min.x + 16.0, rect.min.y + 50.0),
        egui::Align2::LEFT_CENTER,
        desc,
        egui::FontId::proportional(TEXT_CAPTION),
        text_tertiary(dark),
    );
    response.clicked()
}

/// "Working" indicator: three pulsing dots, no spinner.
fn working_dots(ui: &mut egui::Ui, dark: bool) {
    let time = ui.input(|i| i.time);
    ui.horizontal(|ui| {
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(36.0, 16.0), egui::Sense::hover());
        for i in 0..3 {
            let phase = (time * 3.2 - i as f64 * 0.55).sin() * 0.5 + 0.5;
            let alpha = 0.25 + 0.75 * phase as f32;
            ui.painter().circle_filled(
                egui::pos2(rect.min.x + 6.0 + i as f32 * 12.0, rect.center().y),
                3.0,
                with_alpha(accent_text(dark), alpha),
            );
        }
        ui.label(
            egui::RichText::new("工作中…")
                .size(TEXT_CAPTION)
                .color(text_tertiary(dark)),
        );
    });
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(50));
}

/// Self-drawn collapsible card for reasoning/tool detail: faint
/// fill, radius 10, caption header with status icon + chevron.
/// Open state lives in egui memory keyed by `id`.
#[allow(clippy::too_many_arguments)]
fn collapsible_card(
    ui: &mut egui::Ui,
    id: (&str, usize),
    status_glyph: &str,
    status_fallback: &str,
    title: &str,
    status_color: egui::Color32,
    default_open: bool,
    dark: bool,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let state_id = ui.make_persistent_id(("collapsible_card", id.0, id.1));
    let mut open = ui
        .data(|d| d.get_temp::<bool>(state_id))
        .unwrap_or(default_open);
    egui::Frame::new()
        .fill(faint_bg(dark))
        .corner_radius(10.0)
        .stroke(egui::Stroke::new(1.0, hairline(dark)))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            let width = ui.available_width();
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(width, 24.0), egui::Sense::click());
            if response.clicked() {
                open = !open;
            }
            let painter = ui.painter();
            paint_icon(
                painter,
                egui::pos2(rect.min.x + 8.0, rect.center().y),
                status_glyph,
                status_fallback,
                14.0,
                status_color,
            );
            painter.text(
                egui::pos2(rect.min.x + 24.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                truncate_to_width(title, (width - 48.0).max(32.0), TEXT_CAPTION),
                strong_font_id(TEXT_CAPTION),
                text_secondary(dark),
            );
            paint_icon(
                painter,
                egui::pos2(rect.max.x - 8.0, rect.center().y),
                if open {
                    glyph::CHEVRON_UP
                } else {
                    glyph::CHEVRON_DOWN
                },
                if open { "⌃" } else { "⌄" },
                12.0,
                text_tertiary(dark),
            );
            if open {
                ui.add_space(SPACE_S);
                add_contents(ui);
            }
        });
    ui.data_mut(|d| d.insert_temp(state_id, open));
}


impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.started_loading {
            // First frame renders the shell only; loading starts after it.
            self.start_loading(&ctx);
        }
        self.poll_events(&ctx);
        // Sidebar plugin entries stay current (events + 30s poll,
        // file IO on the plugin page's worker thread).
        self.plugin_page.poll(&ctx);

        // Keyboard shortcuts: Ctrl+K search, Ctrl+N new chat, Ctrl+, settings.
        let (ctrl_k, ctrl_n, ctrl_comma) = ctx.input(|i| {
            (
                i.modifiers.command && i.key_pressed(egui::Key::K),
                i.modifiers.command && i.key_pressed(egui::Key::N),
                i.modifiers.command && i.key_pressed(egui::Key::Comma),
            )
        });
        if ctrl_k {
            self.sidebar_open = true;
            self.config.sidebar_open = true;
            self.focus_search = true;
        }
        if ctrl_n {
            self.view = View::Chat;
            self.new_chat();
        }
        if ctrl_comma {
            self.settings_open = true;
        }
        // Follow the OS theme live when the user picked "system".
        if self.config.theme == "system" {
            let want_dark = ctx.system_theme() != Some(egui::Theme::Light);
            if ctx.global_style().visuals.dark_mode != want_dark {
                ctx.set_visuals(visuals_for(&self.config.theme, &ctx));
            }
        }

        // ---- unified sidebar: 264px panel that collapses to the
        // 60px icon rail, animated (Fluent motion), Mica-gradient
        // fill with a hairline + inset shadow on the right edge ----
        let expand_t = animate_bool(
            &ctx,
            egui::Id::unique("sidebar_expand"),
            self.sidebar_open,
            ANIM_SLOW,
        );
        let dark = ctx.global_style().visuals.dark_mode;
        let sidebar_width = egui::lerp(RAIL_WIDTH..=SIDEBAR_WIDTH, expand_t);
        egui::Panel::left("sidebar")
            .resizable(false)
            .exact_size(sidebar_width)
            .frame(
                egui::Frame::new()
                    .fill(sidebar_bg(dark))
                    .inner_margin(egui::Margin::symmetric(
                        egui::lerp(6.0..=12.0, expand_t) as i8,
                        12,
                    )),
            )
            .show(ui, |ui| {
                let rect = ui.clip_rect();
                let (top, bottom) = sidebar_gradient(dark);
                paint_vertical_gradient(ui.painter(), rect, top, bottom);
                paint_sidebar_edge(ui.painter(), rect, dark);
                if expand_t > 0.5 {
                    self.sidebar_expanded(ui, &ctx);
                } else {
                    self.sidebar_collapsed(ui, &ctx);
                }
            });

        // ---- top bar: 48px, body-strong title, rounded usage bar.
        // Backend status lives in the sidebar footer pill only. ----
        let mut want_reconnect = false;
        egui::Panel::top("top_bar")
            .exact_size(TOP_BAR_HEIGHT)
            .frame(
                egui::Frame::new()
                    .fill(canvas_bg(dark))
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                let rect = ui.clip_rect();
                ui.painter().line_segment(
                    [
                        egui::pos2(rect.min.x, rect.max.y - 0.5),
                        egui::pos2(rect.max.x, rect.max.y - 0.5),
                    ],
                    egui::Stroke::new(1.0, hairline(dark)),
                );
                ui.horizontal(|ui| {
                    let title = self
                        .current_session
                        .as_ref()
                        .and_then(|id| self.config.title_for(id))
                        .unwrap_or("DeepSeek Harness");
                    ui.label(
                        strong_text(title.to_owned())
                            .size(TEXT_UI)
                            .color(text_primary(dark)),
                    );
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if self.backend_disconnected
                                && !self.auto_retry_pending
                                && !self.backend_missing
                                && ui
                                    .button(icon_label_job(
                                        glyph::REFRESH,
                                        "↻",
                                        "重新連接後端",
                                        TEXT_UI,
                                        text_primary(dark),
                                    ))
                                    .clicked()
                            {
                                want_reconnect = true;
                            }
                            if let Some((used, size)) = self.usage {
                                let frac =
                                    (used as f32 / size.max(1) as f32).clamp(0.0, 1.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}k / {}k",
                                        used / 1000,
                                        size / 1000
                                    ))
                                    .size(TEXT_CAPTION)
                                    .color(text_tertiary(dark)),
                                );
                                let (bar, _) = ui.allocate_exact_size(
                                    egui::vec2(90.0, 6.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(bar, RADIUS_PILL, faint_bg(dark));
                                let filled = egui::Rect::from_min_size(
                                    bar.min,
                                    egui::vec2(bar.width() * frac, bar.height()),
                                );
                                ui.painter().rect_filled(
                                    filled,
                                    RADIUS_PILL,
                                    accent_fill(dark),
                                );
                            }
                        },
                    );
                });
            });
        if want_reconnect {
            self.reconnect(&ctx);
        }

        // ---- page-switch + empty-state fades ----
        // Computed every frame so animate_bool stays primed; a view
        // change flips the toggle and the new page fades in. The
        // empty-title toggle is primed false on the first frame,
        // then flipped, so the startup title fades in too (with
        // animations off it is simply fully visible).
        if self.view != self.prev_view {
            self.prev_view = self.view;
            self.view_fade_target = !self.view_fade_target;
        }
        let view_t = fade_toggle(
            &ctx,
            egui::Id::unique("view_fade"),
            self.view_fade_target,
            ANIM_NORMAL,
        );
        self.empty_fade_t = if self.empty_fade_primed {
            fade_toggle(
                &ctx,
                egui::Id::unique("empty_title_fade"),
                self.empty_fade_target,
                ANIM_SLOW,
            )
        } else {
            let _ = animate_bool(
                &ctx,
                egui::Id::unique("empty_title_fade"),
                false,
                ANIM_SLOW,
            );
            self.empty_fade_primed = true;
            self.empty_fade_target = true;
            if animations_on() {
                0.0
            } else {
                1.0
            }
        };

        // ---- main area ----
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(canvas_bg(dark)))
            .show(ui, |ui| {
                let rect = ui.clip_rect();
                let (top, bottom) = canvas_gradient(dark);
                paint_vertical_gradient(ui.painter(), rect, top, bottom);
                ui.set_opacity(view_t);
                match self.view {
                    View::Chat => self.chat_ui(ui, &ctx),
                    View::Plugins => {
                    let backend = self.backend_path.clone();
                    let version = self.backend_version.clone();
                    let action = self
                        .plugin_page
                        .ui(ui, &ctx, backend.as_deref(), &version);
                    if matches!(action, plugins::PluginAction::RestartBackend) {
                        self.reconnect(&ctx);
                        self.status = "重新啟動後端套用插件變更…".to_owned();
                    }
                }
                    View::Files => {
                    if self.file_browser.is_none() {
                        self.file_browser = Some(files::FileBrowser::new(PathBuf::from(
                            self.workspace(),
                        )));
                    }
                    if let Some(browser) = &mut self.file_browser {
                        browser.ui(ui, &ctx);
                    }
                }
                    View::Terminal => {
                    let cwd = PathBuf::from(self.workspace());
                    self.terminal.ensure_started(&cwd, &ctx);
                    self.terminal.ui(ui, &ctx);
                }
                }
            });

        // ---- settings modal (in-app popup, official style) ----
        // Fade factor computed every frame (also while closed) so
        // the appearance animates instead of egui's first call for
        // the id returning the end value. Closing stays instant.
        let settings_t = animate_bool(
            &ctx,
            egui::Id::unique("settings_modal_fade"),
            self.settings_open,
            ANIM_NORMAL,
        );
        if self.settings_open {
            self.settings_modal(&ctx, settings_t);
        }

        // ---- permission modal (real backend request) ----
        let permission_t = animate_bool(
            &ctx,
            egui::Id::unique("permission_modal_fade"),
            self.permission.is_some(),
            ANIM_NORMAL,
        );
        if let Some(prompt) = &self.permission {
            let mut answer: Option<Option<String>> = None;
            let dark = ctx.global_style().visuals.dark_mode;
            egui::Window::new("後端請求許可")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .frame(
                    egui::Frame::new()
                        .fill(with_alpha(
                            ctx.global_style().visuals.window_fill,
                            permission_t,
                        ))
                        .corner_radius(RADIUS_MODAL)
                        .stroke(egui::Stroke::new(
                            1.0,
                            with_alpha(hairline_strong(dark), permission_t),
                        ))
                        .shadow(elevation(dark, 3, permission_t))
                        .inner_margin(egui::Margin::symmetric(
                            SPACE_L as i8,
                            SPACE_M as i8,
                        )),
                )
                .show(&ctx, |ui| {
                    ui.set_opacity(permission_t);
                    ui.horizontal(|ui| {
                        ui.label(icon_text(glyph::WARNING, "⚠").color(warning_text(dark)));
                        ui.label(
                            strong_text(format!("工具呼叫：{}", prompt.tool_title))
                                .size(TEXT_UI)
                                .color(text_primary(dark)),
                        );
                    });
                    ui.add_space(SPACE_S);
                    ui.horizontal(|ui| {
                        for (option_id, name) in &prompt.options {
                            if ui.button(name).clicked() {
                                answer = Some(Some(option_id.clone()));
                            }
                        }
                        if ui.button("取消").clicked() {
                            answer = Some(None);
                        }
                    });
                });
            if let Some(answer) = answer {
                if let (Some(client), Some(prompt)) = (&self.client, self.permission.take()) {
                    client.respond_permission(&prompt.request_id, answer.as_deref());
                }
            }
        }

        // Keep polling while a prompt runs, the backend is still
        // coming up, or an automatic retry is scheduled. A settled
        // disconnected/missing state needs no repaint loop (the
        // retry thread and user clicks request repaints themselves).
        if self.prompt_in_flight.is_some()
            || self.auto_retry_pending
            || (!self.backend_ready && !self.backend_missing && !self.backend_disconnected)
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
    }
}

impl App {

    fn workspace_name(&self) -> String {
        let ws = self.workspace();
        PathBuf::from(&ws)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or(ws)
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
        self.config.sidebar_open = self.sidebar_open;
        self.config.save();
    }

    fn backend_dot(&self) -> egui::Color32 {
        if self.backend_ready {
            egui::Color32::from_rgb(0x57, 0xAB, 0x5A)
        } else if self.backend_missing
            || (self.backend_disconnected && !self.auto_retry_pending)
        {
            egui::Color32::from_rgb(0xE5, 0x53, 0x4B)
        } else {
            egui::Color32::from_rgb(0xD2, 0x99, 0x22)
        }
    }

    /// Collapsed 60px icon rail: nav, client-plugin entries,
    /// settings, status dot.
    fn sidebar_collapsed(&mut self, ui: &mut egui::Ui, _ctx: &egui::Context) {
        ui.vertical_centered(|ui| {
            if ui
                .button(icon_text(glyph::NAV, "☰"))
                .on_hover_text("展開側邊欄")
                .clicked()
            {
                self.toggle_sidebar();
            }
            ui.add_space(SPACE_S);
            for (view, icon, tip) in [
                (View::Chat, RailIcon::Chat, "對話"),
                (View::Plugins, RailIcon::Puzzle, "插件"),
                (View::Files, RailIcon::Folder, "檔案"),
                (View::Terminal, RailIcon::Terminal, "終端機"),
            ] {
                if rail_button(ui, icon, self.view == view, tip) {
                    self.view = view;
                }
                ui.add_space(SPACE_XS);
            }
            // Client plugins (dsh.client): same launch behaviour as
            // the expanded section, icon-only. Capped so a long
            // plugin list cannot push settings off the rail.
            let client_plugins = self.plugin_page.client_plugins();
            if !client_plugins.is_empty() {
                ui.add_space(SPACE_XS);
                let (line, _) = ui.allocate_exact_size(
                    egui::vec2(28.0, 1.0),
                    egui::Sense::hover(),
                );
                ui.painter()
                    .rect_filled(line, 0.0, hairline(ui.visuals().dark_mode));
                ui.add_space(SPACE_S);
                let slots = ((ui.available_height() - 300.0) / 52.0)
                    .clamp(0.0, 6.0) as usize;
                for plugin in client_plugins.iter().take(slots) {
                    let tip = match &self.web_url {
                        Some(_) => format!(
                            "{}（{}）\n開啟官方介面（插件介面在官方 Web UI 渲染）",
                            plugin.display_name, plugin.name
                        ),
                        None => format!(
                            "{}（{}）\n官方 Web UI 尚未就緒",
                            plugin.display_name, plugin.name
                        ),
                    };
                    if rail_button(ui, RailIcon::Puzzle, false, &tip) {
                        if let Some(url) = &self.web_url {
                            open_url(url);
                        }
                    }
                    ui.add_space(SPACE_XS);
                }
            }
        });
        let bottom = ui.available_height() - 88.0;
        if bottom > 0.0 {
            ui.add_space(bottom);
        }
        ui.vertical_centered(|ui| {
            if rail_button(ui, RailIcon::Gear, self.settings_open, "設定") {
                self.settings_open = true;
            }
            ui.add_space(SPACE_S);
            status_dot(ui, self.backend_dot()).on_hover_text(&self.status);
        });
    }

    /// Expanded official-style wide sidebar (264px).
    fn sidebar_expanded(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let dark = ui.visuals().dark_mode;
        // Header: nav toggle + logo + badge.
        ui.horizontal(|ui| {
            if ui
                .button(icon_text(glyph::NAV, "☰"))
                .on_hover_text("收合側邊欄")
                .clicked()
            {
                self.toggle_sidebar();
            }
            ui.label(
                strong_text("deepseek")
                    .size(TEXT_SUBTITLE)
                    .color(text_primary(dark)),
            );
            badge(ui, "HARNESS");
        });
        ui.add_space(SPACE_M);

        // New conversation: accent-tint button, nav-aligned.
        {
            let width = ui.available_width();
            let (rect, response) = ui.allocate_exact_size(
                egui::vec2(width, NEW_CHAT_HEIGHT),
                egui::Sense::click(),
            );
            let hover_t = animate_bool(
                ui.ctx(),
                egui::Id::unique("new_chat_hover"),
                response.hovered(),
                ANIM_FAST,
            );
            let press_t = animate_bool(
                ui.ctx(),
                egui::Id::unique("new_chat_press"),
                response.is_pointer_button_down_on(),
                ANIM_PRESS,
            );
            let painter = ui.painter();
            painter.rect_filled(rect, RADIUS_M, selection_tint(dark));
            if hover_t > 0.01 {
                painter.rect_filled(
                    rect,
                    RADIUS_M,
                    with_alpha(selection_tint(dark), hover_t),
                );
            }
            if press_t > 0.01 {
                painter.rect_filled(
                    rect,
                    RADIUS_M,
                    with_alpha(row_press(dark), press_t),
                );
            }
            paint_top_highlight(painter, rect, RADIUS_M, dark);
            paint_icon(
                painter,
                egui::pos2(rect.min.x + 18.0, rect.center().y),
                glyph::ADD,
                "＋",
                16.0,
                accent_text(dark),
            );
            painter.text(
                egui::pos2(rect.min.x + 36.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                "新對話",
                strong_font_id(TEXT_UI),
                accent_text(dark),
            );
            if response.clicked() {
                self.view = View::Chat;
                self.new_chat();
            }
        }
        ui.add_space(SPACE_L);

        // Navigation rows.
        for (view, glyph, fallback, label) in [
            (View::Chat, glyph::CHAT, "對", "對話"),
            (View::Plugins, glyph::PUZZLE, "插", "插件"),
            (View::Files, glyph::FOLDER, "檔", "檔案"),
            (View::Terminal, glyph::COMMAND_PROMPT, "終", "終端機"),
        ] {
            if nav_row(ui, glyph, fallback, label, self.view == view) {
                self.view = view;
            }
            ui.add_space(SPACE_XS);
        }
        if nav_row(ui, glyph::SETTINGS, "設", "設定", self.settings_open) {
            self.settings_open = true;
        }

        // Client plugins: installed packages whose manifest declares
        // dsh.client. Their interface renders in the official Web
        // UI, so a click opens that URL in the system browser —
        // labelled as such, never faked natively. Disabled until
        // the backend hands us its Web UI URL.
        let client_plugins = self.plugin_page.client_plugins();
        if !client_plugins.is_empty() {
            ui.add_space(SPACE_L);
            ui.horizontal(|ui| {
                ui.add_space(SPACE_M);
                section_caption(ui, "插件");
                ui.label(
                    egui::RichText::new("在官方 Web UI 開啟")
                        .size(TEXT_MICRO)
                        .color(text_tertiary(dark)),
                );
            });
            ui.add_space(SPACE_XS);
            let rows_height = (client_plugins.len() as f32 * (NAV_ROW_HEIGHT + SPACE_XS))
                .min(3.0 * (NAV_ROW_HEIGHT + SPACE_XS))
                .min((ui.available_height() * 0.24).max(NAV_ROW_HEIGHT));
            egui::ScrollArea::vertical()
                .id_salt("sidebar-client-plugins")
                .max_height(rows_height)
                .show(ui, |ui| {
                    for plugin in &client_plugins {
                        let tip = match &self.web_url {
                            Some(_) => format!(
                                "{}（{}）\n開啟官方介面（插件介面在官方 Web UI 渲染）",
                                plugin.display_name, plugin.name
                            ),
                            None => format!(
                                "{}（{}）\n官方 Web UI 尚未就緒，後端就緒後可開啟",
                                plugin.display_name, plugin.name
                            ),
                        };
                        if nav_row_enabled(
                            ui,
                            glyph::PUZZLE,
                            "插",
                            &plugin.display_name,
                            false,
                            self.web_url.is_some(),
                            Some(&tip),
                        ) {
                            if let Some(url) = &self.web_url {
                                open_url(url);
                            }
                        }
                        ui.add_space(SPACE_XS);
                    }
                });
        }

        ui.add_space(SPACE_L);
        ui.horizontal(|ui| {
            ui.add_space(SPACE_M);
            section_caption(ui, "工作區");
        });
        ui.add_space(SPACE_S);

        // Self-drawn search box: magnifier + Ctrl K chip + focus
        // stroke (focus state lags one frame, the frame is painted
        // before the edit inside it runs).
        let focus_t = animate_bool(
            ui.ctx(),
            egui::Id::unique("sidebar_search_focus"),
            self.search_focused,
            ANIM_FAST,
        );
        let mut search_response = None;
        egui::Frame::new()
            .fill(extreme_bg(dark))
            .corner_radius(RADIUS_M)
            .stroke(egui::Stroke::new(
                1.0,
                lerp_color(hairline_strong(dark), accent_text(dark), focus_t),
            ))
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        icon_text(glyph::SEARCH, "搜").color(text_tertiary(dark)),
                    );
                    let edit_width = (ui.available_width() - 76.0).max(60.0);
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.conversation_search)
                            .hint_text("搜尋對話…")
                            .desired_width(edit_width)
                            .frame(egui::Frame::NONE),
                    );
                    search_response = Some(response);
                    egui::Frame::new()
                        .fill(faint_bg(dark))
                        .corner_radius(RADIUS_S)
                        .inner_margin(egui::Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("Ctrl K")
                                    .size(TEXT_MICRO)
                                    .color(text_tertiary(dark)),
                            );
                        });
                });
            });
        if let Some(response) = search_response {
            self.search_focused = response.has_focus();
            if self.focus_search {
                response.request_focus();
                self.focus_search = false;
            }
        }
        ui.add_space(SPACE_S);

        // Workspace folder row: click to pick a different folder.
        let ws_name = self.workspace_name();
        let ws_path = self.workspace();
        if nav_row_enabled(
            ui,
            glyph::FOLDER,
            "檔",
            &ws_name,
            false,
            true,
            Some(&ws_path),
        ) {
            self.pick_workspace(ctx);
        }
        ui.horizontal(|ui| {
            ui.add_space(SPACE_M);
            ui.label(
                egui::RichText::new(&ws_path)
                    .size(TEXT_MICRO)
                    .color(text_tertiary(dark)),
            )
            .on_hover_text(&ws_path);
        });
        ui.add_space(SPACE_S);

        // Conversation list (local titled index + backend session/list).
        let mut entries: Vec<(String, String, String)> = self
            .config
            .conversations
            .iter()
            .map(|c| (c.session_id.clone(), c.title.clone(), c.cwd.clone()))
            .collect();
        for (id, cwd) in &self.backend_sessions {
            if !entries.iter().any(|(e, _, _)| e == id) {
                entries.push((id.clone(), "未命名對話".to_owned(), cwd.clone()));
            }
        }
        if let Some(current) = &self.current_session {
            if !entries.iter().any(|(e, _, _)| e == current) {
                entries.insert(
                    0,
                    (current.clone(), "新對話".to_owned(), self.workspace()),
                );
            }
        }
        let query = self.conversation_search.trim().to_lowercase();
        if !query.is_empty() {
            entries.retain(|(_, title, cwd)| {
                title.to_lowercase().contains(&query)
                    || cwd.to_lowercase().contains(&query)
            });
        }
        let mut switch: Option<(String, String)> = None;
        egui::ScrollArea::vertical()
            .id_salt("sidebar-conversations")
            .max_height((ui.available_height() - 52.0).max(60.0))
            .show(ui, |ui| {
                for (id, title, cwd) in &entries {
                    let selected = self.current_session.as_deref() == Some(id.as_str())
                        && self.view == View::Chat;
                    let label = truncate_to_width(title, (ui.available_width() - 24.0).max(32.0), TEXT_UI);
                    let width = ui.available_width();
                    let (rect, response) = ui.allocate_exact_size(
                        egui::vec2(width, CONV_ROW_HEIGHT),
                        egui::Sense::click(),
                    );
                    let hover_t = animate_bool(
                        ui.ctx(),
                        egui::Id::unique(("conv_row_hover", id.as_str())),
                        response.hovered() && !selected,
                        ANIM_FAST,
                    );
                    let press_t = animate_bool(
                        ui.ctx(),
                        egui::Id::unique(("conv_row_press", id.as_str())),
                        response.is_pointer_button_down_on() && !selected,
                        ANIM_PRESS,
                    );
                    let painter = ui.painter();
                    if selected {
                        painter.rect_filled(rect, RADIUS_M, row_selected(dark));
                        let bar = egui::Rect::from_min_size(
                            egui::pos2(rect.min.x + 2.0, rect.center().y - 9.0),
                            egui::vec2(3.0, 18.0),
                        );
                        painter.rect_filled(bar, RADIUS_PILL, accent_text(dark));
                    } else {
                        if hover_t > 0.01 {
                            painter.rect_filled(
                                rect,
                                RADIUS_M,
                                with_alpha(row_hover(dark), hover_t),
                            );
                        }
                        if press_t > 0.01 {
                            painter.rect_filled(
                                rect,
                                RADIUS_M,
                                with_alpha(row_press(dark), press_t),
                            );
                        }
                    }
                    painter.text(
                        egui::pos2(rect.min.x + SPACE_M, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        &label,
                        if selected {
                            strong_font_id(TEXT_UI)
                        } else {
                            egui::FontId::proportional(TEXT_UI)
                        },
                        if selected {
                            text_primary(dark)
                        } else {
                            lerp_color(text_secondary(dark), text_primary(dark), hover_t)
                        },
                    );
                    if response.on_hover_text(cwd).clicked() {
                        switch = Some((id.clone(), cwd.clone()));
                    }
                    ui.add_space(SPACE_XS);
                }
                if entries.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(SPACE_M);
                        ui.label(
                            egui::RichText::new(if query.is_empty() {
                                "還沒有對話"
                            } else {
                                "沒有符合的對話"
                            })
                            .size(TEXT_CAPTION)
                            .color(text_tertiary(dark)),
                        );
                    });
                }
            });
        if let Some((id, cwd)) = switch {
            self.view = View::Chat;
            self.switch_conversation(&id, &cwd);
        }

        // Footer: backend status pill (the one place status shows).
        ui.add_space(SPACE_S);
        egui::Frame::new()
            .fill(faint_bg(dark))
            .corner_radius(RADIUS_PILL)
            .stroke(egui::Stroke::new(1.0, hairline(dark)))
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    status_dot(ui, self.backend_dot());
                    let status = truncate_to_width(&self.status, 180.0, TEXT_CAPTION);
                    ui.label(
                        egui::RichText::new(status)
                            .size(TEXT_CAPTION)
                            .color(text_secondary(dark)),
                    )
                    .on_hover_text(&self.status);
                });
            });
    }

    /// The composer box, shared by the centered empty state and the
    /// bottom-pinned conversation state. Focus lifts it: accent
    /// stroke, e1 -> e2 shadow, accent glow behind.
    fn composer_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let dark = ui.visuals().dark_mode;
        let focus_t = animate_bool(
            ui.ctx(),
            egui::Id::unique("composer_focus"),
            self.composer_focused,
            ANIM_FAST,
        );
        if focus_t > 0.01 {
            let rect = ui.available_rect_before_wrap();
            paint_accent_glow(
                ui.painter(),
                egui::pos2(rect.center().x, rect.min.y + 56.0),
                220.0,
                dark,
                focus_t,
            );
        }
        let frame = egui::Frame::new()
            .fill(card_bg(dark))
            .corner_radius(RADIUS_XL)
            .inner_margin(egui::Margin::symmetric(SPACE_L as i8, SPACE_M as i8))
            .stroke(egui::Stroke::new(
                1.0,
                lerp_color(hairline_strong(dark), accent_text(dark), focus_t),
            ))
            .shadow(elevation(dark, if focus_t > 0.5 { 2 } else { 1 }, 1.0))
            .show(ui, |ui| {
                if !self.attachments.is_empty() {
                    let mut remove: Option<usize> = None;
                    ui.horizontal_wrapped(|ui| {
                        for (i, att) in self.attachments.iter().enumerate() {
                            // Attachment chip: concentric radius
                            // (composer 16 - padding 8 = 8).
                            egui::Frame::new()
                                .fill(faint_bg(dark))
                                .corner_radius(RADIUS_M)
                                .stroke(egui::Stroke::new(1.0, hairline(dark)))
                                .inner_margin(egui::Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            icon_text_size(
                                                if att.is_image {
                                                    glyph::PHOTO
                                                } else {
                                                    glyph::PAGE
                                                },
                                                if att.is_image { "圖" } else { "檔" },
                                                14.0,
                                            )
                                            .color(accent_text(dark)),
                                        );
                                        ui.label(
                                            egui::RichText::new(&att.name)
                                                .size(TEXT_CAPTION)
                                                .color(text_primary(dark)),
                                        );
                                        if ui
                                            .small_button(icon_text_size(
                                                glyph::CANCEL,
                                                "✕",
                                                12.0,
                                            ))
                                            .on_hover_text("移除附件")
                                            .clicked()
                                        {
                                            remove = Some(i);
                                        }
                                    });
                                });
                        }
                    });
                    if let Some(i) = remove {
                        self.attachments.remove(i);
                    }
                    ui.add_space(SPACE_S);
                }

                let edit = egui::TextEdit::multiline(&mut self.input)
                    .hint_text("描述你想要構建的內容…（Enter 送出，Shift+Enter 換行）")
                    .font(egui::FontId::proportional(TEXT_BODY))
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .frame(egui::Frame::NONE);
                let response = ui.add(edit);
                self.composer_focused = response.has_focus();
                let enter_send = response.has_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
                ui.add_space(SPACE_S);

                ui.horizontal(|ui| {
                    if circle_button(
                        ui,
                        glyph::ADD,
                        "＋",
                        faint_bg(dark),
                        text_primary(dark),
                        true,
                        "加入檔案",
                    ) {
                        self.pick_files(ctx);
                    }
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if self.prompt_in_flight.is_some() {
                                if circle_button(
                                    ui,
                                    glyph::STOP,
                                    "■",
                                    danger_fill(dark),
                                    egui::Color32::WHITE,
                                    true,
                                    "停止",
                                ) {
                                    if let (Some(client), Some(sid)) =
                                        (&self.client, &self.current_session)
                                    {
                                        client.cancel(sid);
                                    }
                                }
                            } else {
                                let can_send =
                                    self.backend_ready && self.current_session.is_some();
                                if circle_button(
                                    ui,
                                    glyph::SEND,
                                    "↑",
                                    accent_fill(dark),
                                    egui::Color32::WHITE,
                                    can_send,
                                    "送出",
                                ) || (enter_send && can_send)
                                {
                                    self.send_prompt();
                                }
                            }
                            self.model_picker(ui);
                        },
                    );
                });
            });
        paint_top_highlight(ui.painter(), frame.response.rect, RADIUS_XL, dark);
    }

    fn chat_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let dark = ui.visuals().dark_mode;
        if self.backend_missing {
            ui.vertical_centered(|ui| {
                ui.add_space(64.0);
                brand_mark(ui, dark);
                ui.add_space(SPACE_L);
                ui.label(
                    strong_text("找不到 DeepSeek Harness 後端")
                        .size(TEXT_TITLE)
                        .color(text_primary(dark)),
                );
                ui.add_space(SPACE_S);
                ui.label(
                    egui::RichText::new(
                        "這個介面需要官方 Harness 後端（dsh）才能運作，不會假裝連上。",
                    )
                    .size(TEXT_UI)
                    .color(text_secondary(dark)),
                );
                ui.label(
                    egui::RichText::new(&self.status)
                        .size(TEXT_CAPTION)
                        .color(danger_text(dark)),
                );
                ui.add_space(SPACE_L);
                if ui
                    .button(icon_label_job(
                        glyph::DOWNLOAD,
                        "下",
                        "前往下載官方 DeepSeek Harness",
                        TEXT_UI,
                        text_primary(dark),
                    ))
                    .clicked()
                {
                    open_url(INSTALL_URL);
                }
                if ui
                    .button(icon_label_job(
                        glyph::REFRESH,
                        "↻",
                        "重新偵測",
                        TEXT_UI,
                        text_primary(dark),
                    ))
                    .clicked()
                {
                    self.reconnect(ctx);
                }
                ui.add_space(SPACE_S);
                ui.label(
                    egui::RichText::new("裝好後重開本程式，或到設定裡手動指定 dsh 路徑。")
                        .size(TEXT_CAPTION)
                        .color(text_tertiary(dark)),
                );
            });
            return;
        }

        // Backend down / automatic retry in flight: banner above the
        // conversation (messages stay visible), with a manual
        // reconnect entry once the automatic attempt is exhausted.
        if self.backend_disconnected || self.auto_retry_pending {
            let mut want_reconnect = false;
            let banner = egui::Frame::new()
                .fill(card_bg(dark))
                .corner_radius(RADIUS_L)
                .stroke(egui::Stroke::new(1.0, hairline_strong(dark)))
                .shadow(elevation(dark, 0, 1.0))
                .inner_margin(egui::Margin::symmetric(SPACE_L as i8, SPACE_M as i8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if self.auto_retry_pending {
                            ui.spinner();
                        } else {
                            ui.label(
                                icon_text(glyph::WARNING, "⚠")
                                    .color(warning_text(dark)),
                            );
                        }
                        ui.label(
                            egui::RichText::new(&self.status)
                                .size(TEXT_UI)
                                .color(text_primary(dark)),
                        );
                        if self.backend_disconnected
                            && !self.auto_retry_pending
                            && ui
                                .button(icon_label_job(
                                    glyph::REFRESH,
                                    "↻",
                                    "重新連接後端",
                                    TEXT_UI,
                                    text_primary(dark),
                                ))
                                .clicked()
                        {
                            want_reconnect = true;
                        }
                    });
                });
            paint_top_highlight(ui.painter(), banner.response.rect, RADIUS_L, dark);
            ui.add_space(SPACE_S);
            if want_reconnect {
                self.reconnect(ctx);
            }
        }

        // Empty state: brand mark, display title, subtitle, composer
        // and 2x2 suggestion cards, all on the 760px content axis.
        if self.messages.is_empty() && self.prompt_in_flight.is_none() {
            let width = ui.available_width().min(CONTENT_WIDTH);
            let margin = ((ui.available_width() - width) / 2.0).max(0.0);
            ui.add_space((ui.available_height() * 0.16).max(SPACE_XXL));
            ui.horizontal(|ui| {
                ui.add_space(margin);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.vertical_centered(|ui| {
                        ui.multiply_opacity(self.empty_fade_t);
                        brand_mark(ui, dark);
                        ui.add_space(SPACE_L);
                        ui.label(
                            strong_text(self.empty_title.clone())
                                .size(TEXT_DISPLAY)
                                .color(text_primary(dark)),
                        );
                        ui.add_space(SPACE_S);
                        ui.label(
                            egui::RichText::new(
                                "在本機的 DeepSeek Harness 後端上構建、除錯與探索",
                            )
                            .size(TEXT_UI)
                            .color(text_secondary(dark)),
                        );
                    });
                    ui.add_space(SPACE_XL);
                    // Workspace selector + current model, above the box.
                    ui.horizontal(|ui| {
                        let mut job = egui::text::LayoutJob::default();
                        if icons_ready() {
                            job.append(
                                glyph::FOLDER,
                                0.0,
                                egui::TextFormat {
                                    font_id: egui::FontId::new(16.0, icon_family()),
                                    color: text_secondary(dark),
                                    valign: egui::Align::Center,
                                    ..Default::default()
                                },
                            );
                        }
                        job.append(
                            &self.workspace_name(),
                            6.0,
                            egui::TextFormat {
                                font_id: egui::FontId::proportional(TEXT_UI),
                                color: text_primary(dark),
                                valign: egui::Align::Center,
                                ..Default::default()
                            },
                        );
                        if icons_ready() {
                            job.append(
                                glyph::CHEVRON_DOWN,
                                4.0,
                                egui::TextFormat {
                                    font_id: egui::FontId::new(12.0, icon_family()),
                                    color: text_tertiary(dark),
                                    valign: egui::Align::Center,
                                    ..Default::default()
                                },
                            );
                        }
                        if ui
                            .add(
                                egui::Button::new(job)
                                    .corner_radius(RADIUS_PILL)
                                    .min_size(egui::vec2(0.0, CHIP_HEIGHT))
                                    .fill(faint_bg(dark))
                                    .stroke(egui::Stroke::new(1.0, hairline(dark))),
                            )
                            .on_hover_text("選擇工作區資料夾")
                            .clicked()
                        {
                            self.pick_workspace(ctx);
                        }
                        let model = self.current_options().current_model_name();
                        if !model.is_empty() {
                            ui.label(
                                egui::RichText::new(model)
                                    .size(TEXT_CAPTION)
                                    .color(text_tertiary(dark)),
                            );
                        }
                    });
                    ui.add_space(SPACE_S);
                    // Accent glow behind the composer.
                    {
                        let rect = ui.available_rect_before_wrap();
                        paint_accent_glow(
                            ui.painter(),
                            egui::pos2(rect.center().x, rect.min.y + 64.0),
                            280.0,
                            dark,
                            1.0,
                        );
                    }
                    self.composer_ui(ui, ctx);
                    ui.add_space(SPACE_L);
                    let mut suggestion: Option<&str> = None;
                    let suggestions: [(&str, &str, &str, &str, &str); 4] = [
                        (
                            glyph::CODE,
                            "碼",
                            "解釋專案結構",
                            "快速摸清這個工作區的組成",
                            "解釋這個專案的結構",
                        ),
                        (
                            glyph::HISTORY,
                            "史",
                            "最近改過的檔案",
                            "找出近期變更與其目的",
                            "幫我找最近改過的檔案",
                        ),
                        (
                            glyph::LIGHTNING,
                            "電",
                            "寫一個小工具",
                            "從需求到可執行的小程式",
                            "寫一個小工具",
                        ),
                        (
                            glyph::SEARCH,
                            "搜",
                            "檢查可優化之處",
                            "效能、結構與可維護性掃描",
                            "檢查有什麼可以優化的",
                        ),
                    ];
                    let card_w = (width - SPACE_M) / 2.0;
                    for row in suggestions.chunks(2) {
                        ui.horizontal(|ui| {
                            for (i, (glyph, fallback, title, desc, prompt)) in
                                row.iter().enumerate()
                            {
                                if i > 0 {
                                    ui.add_space(SPACE_M);
                                }
                                if suggestion_card(
                                    ui, glyph, fallback, title, desc, card_w, dark,
                                ) {
                                    suggestion = Some(prompt);
                                }
                            }
                        });
                        ui.add_space(SPACE_M);
                    }
                    if let Some(text) = suggestion {
                        self.input = text.to_owned();
                    }
                });
            });
            return;
        }

        // Conversation state: composer pinned to the bottom.
        egui::Panel::bottom("composer")
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::TRANSPARENT)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                let width = ui.available_width().min(CONTENT_WIDTH);
                let margin = ((ui.available_width() - width) / 2.0).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(margin);
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        self.composer_ui(ui, ctx);
                    });
                });
            });

        // Messages, centred 760px column.
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let width = ui.available_width().min(CONTENT_WIDTH);
                let margin = ((ui.available_width() - width) / 2.0).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(margin);
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        ui.add_space(SPACE_XL);
                        let start =
                            self.messages.len().saturating_sub(MAX_RENDERED_MESSAGES);
                        if start > 0 {
                            ui.label(
                                egui::RichText::new(format!(
                                    "（只顯示最近 {MAX_RENDERED_MESSAGES} 則，完整紀錄在後端）"
                                ))
                                .size(TEXT_CAPTION)
                                .color(text_tertiary(dark)),
                            );
                            ui.add_space(SPACE_M);
                        }
                        for (i, msg) in self.messages.iter().enumerate().skip(start) {
                            self.message_ui(ui, i, msg);
                            // Turn gap 28; tool/system rows sit closer.
                            ui.add_space(match msg.kind {
                                MsgKind::User | MsgKind::Assistant => 28.0,
                                _ => SPACE_M,
                            });
                        }
                        if self.prompt_in_flight.is_some() {
                            working_dots(ui, dark);
                        }
                    });
                });
            });
    }

    fn message_ui(&self, ui: &mut egui::Ui, index: usize, msg: &Message) {
        let dark = ui.visuals().dark_mode;
        match msg.kind {
            MsgKind::User => {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    // Asymmetric tail corner (se = 6).
                    egui::Frame::new()
                        .fill(selection_tint(dark))
                        .corner_radius(egui::CornerRadius {
                            nw: RADIUS_XL as u8,
                            ne: RADIUS_XL as u8,
                            sw: RADIUS_XL as u8,
                            se: RADIUS_CONTROL as u8,
                        })
                        .stroke(egui::Stroke::new(1.0, hairline(dark)))
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .show(ui, |ui| {
                            ui.set_max_width(560.0);
                            let mut job = egui::text::LayoutJob::default();
                            job.wrap.max_width = ui.available_width();
                            job.append(
                                &msg.text,
                                0.0,
                                egui::TextFormat {
                                    font_id: egui::FontId::proportional(TEXT_BODY),
                                    line_height: Some(TEXT_BODY_LINE),
                                    color: text_primary(dark),
                                    ..Default::default()
                                },
                            );
                            ui.add(egui::Label::new(job).selectable(true).wrap());
                        });
                });
            }
            MsgKind::Assistant => {
                if !msg.reasoning.is_empty() {
                    collapsible_card(
                        ui,
                        ("reasoning", index),
                        glyph::INFO,
                        "思",
                        "思考過程",
                        text_tertiary(dark),
                        false,
                        dark,
                        |ui| {
                            ui.label(
                                egui::RichText::new(&msg.reasoning)
                                    .size(TEXT_CAPTION)
                                    .color(text_secondary(dark)),
                            );
                        },
                    );
                    if !msg.text.is_empty() {
                        ui.add_space(SPACE_S);
                    }
                }
                if !msg.text.is_empty() {
                    markdown::markdown_ui(ui, &msg.text, index);
                }
            }
            MsgKind::Tool => {
                let (status_glyph, status_fallback, status_color, status_text) =
                    match msg.tool_status.as_str() {
                        "completed" => {
                            (glyph::COMPLETED, "✓", success_text(dark), "完成")
                        }
                        "failed" => (glyph::ERROR, "✕", danger_text(dark), "失敗"),
                        _ => (glyph::REFRESH, "…", text_tertiary(dark), "執行中"),
                    };
                if msg.tool_detail.is_empty() {
                    egui::Frame::new()
                        .fill(faint_bg(dark))
                        .corner_radius(10.0)
                        .stroke(egui::Stroke::new(1.0, hairline(dark)))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    icon_text(status_glyph, status_fallback)
                                        .color(status_color),
                                );
                                ui.label(
                                    egui::RichText::new(&msg.text)
                                        .size(TEXT_CAPTION)
                                        .color(text_secondary(dark)),
                                );
                                ui.label(
                                    egui::RichText::new(status_text)
                                        .size(TEXT_MICRO)
                                        .color(text_tertiary(dark)),
                                );
                            });
                        });
                } else {
                    collapsible_card(
                        ui,
                        ("tool", index),
                        status_glyph,
                        status_fallback,
                        &format!("{} · {}", msg.text, status_text),
                        status_color,
                        false,
                        dark,
                        |ui| {
                            let detail: String =
                                msg.tool_detail.chars().take(4000).collect();
                            egui::Frame::new()
                                .fill(extreme_bg(dark))
                                .corner_radius(RADIUS_M)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(detail)
                                                .monospace()
                                                .size(TEXT_CAPTION)
                                                .color(text_secondary(dark)),
                                        )
                                        .selectable(true)
                                        .wrap(),
                                    );
                                });
                        },
                    );
                }
            }
            MsgKind::Error => {
                egui::Frame::new()
                    .fill(faint_bg(dark))
                    .corner_radius(RADIUS_L)
                    .stroke(egui::Stroke::new(1.0, danger_text(dark)))
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                icon_text(glyph::ERROR, "✕").color(danger_text(dark)),
                            );
                            ui.label(
                                egui::RichText::new(&msg.text)
                                    .size(TEXT_UI)
                                    .color(danger_text(dark)),
                            );
                        });
                    });
            }
            MsgKind::System => {
                ui.horizontal(|ui| {
                    ui.label(icon_text_size(glyph::INFO, "訊", 14.0).color(text_tertiary(dark)));
                    ui.label(
                        egui::RichText::new(&msg.text)
                            .size(TEXT_CAPTION)
                            .italics()
                            .color(text_tertiary(dark)),
                    );
                });
            }
        }
    }

    /// Ask the backend for the session's latest configOptions by
    /// re-setting the current model value (a real request; the reply
    /// carries the full, current option list, including models a
    /// plugin added after this session started).
    fn refresh_options(&mut self) {
        if self.refreshing_options || self.switching_model {
            return;
        }
        let options = self.current_options();
        let Some(opt) = options.model().or_else(|| options.options.first()) else {
            return;
        };
        if let (Some(client), Some(sid)) = (&self.client, &self.current_session) {
            self.refreshing_options = true;
            client.set_config_option(
                sid,
                &opt.id.clone(),
                &opt.current.clone(),
                self.backend_tx.clone(),
            );
        }
    }

    /// Send a real config-option switch; the UI only updates when the
    /// backend returns the confirmed configOptions.
    fn switch_option(&mut self, option_id: &str, value: &Value, label: &str) {
        if let (Some(client), Some(sid)) = (&self.client, &self.current_session) {
            self.switching_model = true;
            self.status = format!("向後端切換{label}…");
            client.set_config_option(
                sid,
                option_id,
                value,
                self.backend_tx.clone(),
            );
        }
    }

    /// Official-style model button + popup menu: the pill shows
    /// "model effort" + chevron icon; the menu lists 模型 / 推理等級 / any other
    /// backend (plugin) config options, each expanding in place.
    fn model_picker(&mut self, ui: &mut egui::Ui) {
        let options = self.current_options();
        if options.options.is_empty() {
            ui.label(egui::RichText::new("模型載入中…").size(TEXT_CAPTION).color(text_tertiary(ui.visuals().dark_mode)));
            return;
        }
        let dark = ui.visuals().dark_mode;
        let mut label = options.current_model_name();
        if label.is_empty() {
            label = "選擇模型".to_owned();
        }
        if let Some(effort) = options.effort() {
            label = format!("{label}  {}", effort.current_name);
        }
        if self.switching_model {
            label = "切換中…".to_owned();
        }
        let label = truncate_to_width(&label, 300.0, TEXT_UI);
        // Pill label + Segoe chevron (up while open, down closed).
        let mut pill = egui::text::LayoutJob::default();
        pill.append(
            &label,
            0.0,
            egui::TextFormat {
                font_id: egui::FontId::proportional(TEXT_UI),
                color: text_primary(dark),
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
        if icons_ready() {
            pill.append(
                if self.model_menu_open {
                    glyph::CHEVRON_UP
                } else {
                    glyph::CHEVRON_DOWN
                },
                4.0,
                egui::TextFormat {
                    font_id: egui::FontId::new(12.0, icon_family()),
                    color: text_tertiary(dark),
                    valign: egui::Align::Center,
                    ..Default::default()
                },
            );
        }
        let response = ui.add(
            egui::Button::new(pill)
            .corner_radius(RADIUS_PILL)
            .min_size(egui::vec2(0.0, CHIP_HEIGHT))
            .fill(if self.model_menu_open {
                row_selected(dark)
            } else {
                egui::Color32::TRANSPARENT
            })
            .stroke(egui::Stroke::NONE),
        );
        if response.clicked() {
            self.model_menu_open = !self.model_menu_open;
            if self.model_menu_open {
                // Opening the menu refreshes the list once, so models
                // added via plugins / the official UI show up.
                self.model_menu_section = None;
                self.model_search.clear();
                self.refresh_options();
            }
        }

        // Fade-in factor; computed every frame (also while closed)
        // so egui's first-call-returns-end-value cannot skip it.
        // The frame is painted before the closure runs, so its
        // fill/stroke/shadow alphas are scaled manually and the
        // contents fade via set_opacity. Closing is instant (the
        // popup un-renders), only the appearance fades. The gap
        // below also eases 2->SPACE_S, sliding the popup ~6px
        // into place (away from the button) as it fades.
        let menu_t = animate_bool(
            ui.ctx(),
            egui::Id::unique("model_menu_fade"),
            self.model_menu_open,
            ANIM_NORMAL,
        );
        let popup_id = ui.make_persistent_id("model_menu");
        let mut pick: Option<(String, Value, String)> = None;
        let mut manual_refresh = false;
        let mut section = self.model_menu_section.clone();
        egui::Popup::new(popup_id, ui.ctx().clone(), &response, ui.layer_id())
            .open_bool(&mut self.model_menu_open)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .align(egui::RectAlign::TOP_END)
            .align_alternatives(&[egui::RectAlign::BOTTOM_END])
            .gap(SPACE_S - (1.0 - menu_t) * 6.0)
            .width(340.0)
            .frame(
                egui::Frame::new()
                    .fill(with_alpha(overlay_bg(dark), menu_t))
                    .corner_radius(RADIUS_L)
                    .stroke(egui::Stroke::new(
                        1.0,
                        with_alpha(hairline_strong(dark), menu_t),
                    ))
                    .shadow(elevation(dark, 2, menu_t))
                    .inner_margin(egui::Margin::symmetric(
                        SPACE_S as i8,
                        SPACE_S as i8,
                    )),
            )
            .show(|ui| {
                ui.set_opacity(menu_t);
                ui.set_width(324.0);
                match &section {
                    None => {
                        for opt in &options.options {
                            let row_label = match opt.id.as_str() {
                                "model" => "模型".to_owned(),
                                "reasoning_effort" => "推理等級".to_owned(),
                                _ => opt.name.clone(),
                            };
                            if menu_row(ui, &row_label, &opt.current_name, true) {
                                section = Some(opt.id.clone());
                            }
                        }
                        ui.add_space(SPACE_XS);
                        ui.separator();
                        let refresh_label = if self.refreshing_options {
                            "重新整理中…"
                        } else {
                            "重新整理模型"
                        };
                        if menu_row_icon(
                            ui,
                            Some((glyph::REFRESH, "↻")),
                            refresh_label,
                            "",
                            false,
                        )
                            && !self.refreshing_options
                        {
                            manual_refresh = true;
                        }
                    }
                    Some(id) => {
                        let Some(opt) = options.get(id) else {
                            section = None;
                            return;
                        };
                        // Back row.
                        if menu_row_icon(
                            ui,
                            Some((glyph::CHEVRON_LEFT, "‹")),
                            "返回",
                            &opt.name,
                            false,
                        ) {
                            section = None;
                            return;
                        }
                        ui.separator();
                        if opt.id == "reasoning_effort" && opt.choices.len() > 1 {
                            // Codex-style drag slider across effort
                            // levels; releasing sends the real switch.
                            let current_idx = opt
                                .choices
                                .iter()
                                .position(|c| c.value == opt.current)
                                .unwrap_or(0);
                            let mut idx =
                                self.effort_drag.unwrap_or(current_idx as f32);
                            ui.add_space(SPACE_S);
                            ui.horizontal(|ui| {
                                ui.add_space(SPACE_S);
                                ui.spacing_mut().slider_width = 220.0;
                                let slider = ui.add(
                                    egui::Slider::new(
                                        &mut idx,
                                        0.0..=(opt.choices.len() - 1) as f32,
                                    )
                                    .step_by(1.0)
                                    .show_value(false),
                                );
                                let shown = opt.choices[(idx.round() as usize)
                                    .min(opt.choices.len() - 1)]
                                    .name
                                    .clone();
                                ui.label(
                                    strong_text(shown).size(TEXT_UI).color(text_primary(dark)),
                                );
                                if slider.dragged()
                                    || (slider.changed() && !slider.drag_stopped())
                                {
                                    self.effort_drag = Some(idx);
                                }
                                if slider.drag_stopped()
                                    || (slider.changed() && !slider.dragged())
                                {
                                    self.effort_drag = None;
                                    let choice = &opt.choices[(idx.round()
                                        as usize)
                                        .min(opt.choices.len() - 1)];
                                    if choice.value != opt.current {
                                        pick = Some((
                                            opt.id.clone(),
                                            choice.value.clone(),
                                            "推理等級".to_owned(),
                                        ));
                                    }
                                }
                            });
                            ui.add_space(SPACE_S);
                            ui.separator();
                        }
                        if opt.choices.len() > 8 {
                            ui.horizontal(|ui| {
                                ui.label(
                                    icon_text(glyph::SEARCH, "搜")
                                        .color(text_tertiary(dark)),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.model_search)
                                        .hint_text("搜尋…")
                                        .desired_width(f32::INFINITY),
                                );
                            });
                            ui.add_space(SPACE_S);
                        }
                        let query = self.model_search.trim().to_lowercase();
                        egui::ScrollArea::vertical()
                            .max_height(320.0)
                            .show(ui, |ui| {
                                let mut last_group = String::new();
                                for choice in &opt.choices {
                                    if !query.is_empty()
                                        && !choice
                                            .name
                                            .to_lowercase()
                                            .contains(&query)
                                        && !choice
                                            .group
                                            .to_lowercase()
                                            .contains(&query)
                                    {
                                        continue;
                                    }
                                    if choice.group != last_group {
                                        if !choice.group.is_empty() {
                                            ui.add_space(SPACE_XS);
                                            ui.horizontal(|ui| {
                                                ui.add_space(SPACE_M);
                                                section_caption(ui, &choice.group);
                                            });
                                        }
                                        last_group = choice.group.clone();
                                    }
                                    let selected = choice.value == opt.current;
                                    let width = ui.available_width();
                                    let (rect, resp) = ui.allocate_exact_size(
                                        egui::vec2(width, MENU_ROW_HEIGHT),
                                        egui::Sense::click(),
                                    );
                                    let hover_t = animate_bool(
                                        ui.ctx(),
                                        egui::Id::unique((
                                            "model_choice_hover",
                                            choice.group.as_str(),
                                            choice.name.as_str(),
                                        )),
                                        resp.hovered() && !selected,
                                        ANIM_FAST,
                                    );
                                    let press_t = animate_bool(
                                        ui.ctx(),
                                        egui::Id::unique((
                                            "model_choice_press",
                                            choice.group.as_str(),
                                            choice.name.as_str(),
                                        )),
                                        resp.is_pointer_button_down_on()
                                            && !selected,
                                        ANIM_PRESS,
                                    );
                                    if selected {
                                        ui.painter().rect_filled(
                                            rect,
                                            RADIUS_M,
                                            selection_tint(dark),
                                        );
                                    } else {
                                        if hover_t > 0.01 {
                                            ui.painter().rect_filled(
                                                rect,
                                                RADIUS_M,
                                                with_alpha(
                                                    row_hover(dark),
                                                    hover_t,
                                                ),
                                            );
                                        }
                                        if press_t > 0.01 {
                                            ui.painter().rect_filled(
                                                rect,
                                                RADIUS_M,
                                                with_alpha(row_press(dark), press_t),
                                            );
                                        }
                                    }
                                    if selected {
                                        paint_icon(
                                            ui.painter(),
                                            egui::pos2(
                                                rect.min.x + 18.0,
                                                rect.center().y,
                                            ),
                                            glyph::CHECK,
                                            "✓",
                                            14.0,
                                            accent_text(dark),
                                        );
                                    }
                                    ui.painter().text(
                                        egui::pos2(
                                            rect.min.x + 36.0,
                                            rect.center().y,
                                        ),
                                        egui::Align2::LEFT_CENTER,
                                        &choice.name,
                                        if selected {
                                            strong_font_id(TEXT_UI)
                                        } else {
                                            egui::FontId::proportional(TEXT_UI)
                                        },
                                        if selected {
                                            text_primary(dark)
                                        } else {
                                            lerp_color(
                                                text_secondary(dark),
                                                text_primary(dark),
                                                hover_t,
                                            )
                                        },
                                    );
                                    if resp.clicked() && !selected {
                                        pick = Some((
                                            opt.id.clone(),
                                            choice.value.clone(),
                                            opt.name.clone(),
                                        ));
                                    }
                                }
                            });
                    }
                }
            });
        self.model_menu_section = section;
        if manual_refresh {
            self.refresh_options();
        }
        if let Some((id, value, name)) = pick {
            self.switch_option(&id, &value, &name);
            self.model_menu_open = false;
            self.model_menu_section = None;
        }
    }

    /// Settings as an in-app modal popup (official style): dimmed
    /// backdrop, centered rounded card, category nav on the left,
    /// card-style setting rows on the right. Not a separate window.
    ///
    /// Layout: two explicit columns allocated side by side (nav
    /// fixed width, content takes the rest), each with its own
    /// top-down layout. This matters because egui's Frame inherits
    /// the parent Ui's layout direction: putting the nav Frame
    /// directly inside `horizontal_top` without a vertical scope
    /// laid the category rows out horizontally, each nav_row
    /// claiming the full remaining width and overlapping the next
    /// (the squeezed/overlapping categories bug), while also
    /// pushing the content column to the right half.
    fn settings_modal(&mut self, ctx: &egui::Context, fade_t: f32) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.settings_open = false;
            return;
        }
        let screen = ctx.content_rect();
        // Dimmed backdrop; clicking it closes the modal.
        let mut close = false;
        egui::Area::new(egui::Id::unique("settings_backdrop"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter().rect_filled(
                    rect,
                    0.0,
                    egui::Color32::from_rgba_unmultiplied(
                        0,
                        0,
                        0,
                        (150.0 * fade_t) as u8,
                    ),
                );
                if response.clicked() {
                    close = true;
                }
            });
        let (size, nav_w) = settings_modal_layout(screen.size());
        let right_w = size.x - nav_w;
        let dark = ctx.global_style().visuals.dark_mode;
        // Entrance: fade (frame alphas + set_opacity) plus a slight
        // rise — the anchor offset eases from +8px to 0 with the
        // same factor, so the card settles upward into place. The
        // window is not movable, so re-anchoring every frame is
        // exact; with animations off fade_t is 1 and offset is 0.
        let rise = (1.0 - fade_t) * 8.0;
        egui::Window::new("設定")
            .title_bar(false)
            .resizable(false)
            .movable(false)
            .collapsible(false)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, rise])
            .fixed_size(size)
            .frame(
                // Frame is painted before the closure runs, so its
                // fill/stroke/shadow alphas scale manually; contents
                // fade via set_opacity below (child Uis inherit it).
                egui::Frame::new()
                    .fill(with_alpha(overlay_bg(dark), fade_t))
                    .corner_radius(RADIUS_MODAL)
                    .stroke(egui::Stroke::new(
                        1.0,
                        with_alpha(hairline_strong(dark), fade_t),
                    ))
                    .shadow(elevation(dark, 3, fade_t))
                    .inner_margin(0.0),
            )
            .show(ctx, |ui| {
                ui.set_opacity(fade_t);
                ui.set_width(size.x);
                ui.set_height(size.y);
                ui.horizontal_top(|ui| {
                    // Columns butt against each other; no gap.
                    ui.spacing_mut().item_spacing.x = 0.0;
                    // ---- left category nav (fixed width) ----
                    ui.allocate_ui_with_layout(
                        egui::vec2(nav_w, size.y),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.spacing_mut().item_spacing =
                                egui::vec2(SPACE_S, 6.0);
                            egui::Frame::new()
                                .fill(sidebar_bg(dark))
                                .corner_radius(egui::CornerRadius {
                                    nw: RADIUS_MODAL as u8,
                                    sw: RADIUS_MODAL as u8,
                                    ne: 0,
                                    se: 0,
                                })
                                .inner_margin(egui::Margin::symmetric(14, 18))
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        ui.set_width(nav_w - 28.0);
                                        ui.set_height(size.y - 36.0);
                                        ui.label(
                                            strong_text("設定")
                                                .size(TEXT_SUBTITLE)
                                                .color(text_primary(dark)),
                                        );
                                        ui.add_space(SPACE_L);
                                        for (tab, glyph, fallback, label) in [
                                            (
                                                SettingsTab::General,
                                                glyph::SETTINGS,
                                                "一",
                                                "一般",
                                            ),
                                            (
                                                SettingsTab::Interface,
                                                glyph::INTERFACE,
                                                "介",
                                                "介面",
                                            ),
                                            (
                                                SettingsTab::Backend,
                                                glyph::BACKEND,
                                                "後",
                                                "後端",
                                            ),
                                            (
                                                SettingsTab::About,
                                                glyph::ABOUT,
                                                "關",
                                                "關於",
                                            ),
                                        ] {
                                            if nav_row(
                                                ui,
                                                glyph,
                                                fallback,
                                                label,
                                                self.settings_tab == tab,
                                            ) {
                                                self.settings_tab = tab;
                                            }
                                            ui.add_space(SPACE_XS);
                                        }
                                    });
                                });
                        },
                    );
                    // ---- right content (remaining width) ----
                    ui.allocate_ui_with_layout(
                        egui::vec2(right_w, size.y),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.spacing_mut().item_spacing =
                                egui::vec2(SPACE_S, 6.0);
                            egui::Frame::new()
                                .inner_margin(egui::Margin::symmetric(22, 18))
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        ui.set_width(right_w - 44.0);
                                        ui.set_height(size.y - 36.0);
                                        ui.horizontal(|ui| {
                                            let title = match self.settings_tab {
                                                SettingsTab::General => "一般",
                                                SettingsTab::Interface => "介面",
                                                SettingsTab::Backend => "後端",
                                                SettingsTab::About => "關於",
                                            };
                                            ui.label(
                                                strong_text(title.to_owned())
                                                    .size(TEXT_TITLE)
                                                    .color(text_primary(dark)),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(
                                                    egui::Align::Center,
                                                ),
                                                |ui| {
                                                    if ui
                                                        .button(icon_text(glyph::CANCEL, "✕"))
                                                        .on_hover_text("關閉")
                                                        .clicked()
                                                    {
                                                        close = true;
                                                    }
                                                },
                                            );
                                        });
                                        ui.add_space(SPACE_L);
                                        egui::ScrollArea::vertical()
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                match self.settings_tab {
                                                    SettingsTab::General => {
                                                        self.settings_general(
                                                            ui, ctx,
                                                        )
                                                    }
                                                    SettingsTab::Interface => {
                                                        self.settings_interface(
                                                            ui, ctx,
                                                        )
                                                    }
                                                    SettingsTab::Backend => {
                                                        self.settings_backend(
                                                            ui, ctx,
                                                        )
                                                    }
                                                    SettingsTab::About => {
                                                        self.settings_about(
                                                            ui, ctx,
                                                        )
                                                    }
                                                }
                                            });
                                    });
                                });
                        },
                    );
                });
            });
        if close {
            self.settings_open = false;
        }
    }

    fn settings_general(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        settings_card(ui, |ui| {
            setting_row(ui, "字體", "介面文字字體（圖示字型不受影響）", |ui| {
                let current = if self.config.font_family == "system" {
                    "系統預設"
                } else {
                    "微軟正黑體"
                };
                egui::ComboBox::from_id_salt("font_family")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        for (value, label) in
                            [("msjh", "微軟正黑體"), ("system", "系統預設")]
                        {
                            if ui
                                .selectable_label(
                                    self.config.font_family == value,
                                    label,
                                )
                                .clicked()
                                && self.config.font_family != value
                            {
                                self.config.font_family = value.to_owned();
                                self.config.save();
                                install_fonts(ctx, value != "system");
                            }
                        }
                    });
            });
            ui.separator();
            setting_row(ui, "字體大小", "介面基本字級，即時套用", |ui| {
                let mut size = self.config.font_size;
                let response = ui.add(
                    egui::Slider::new(&mut size, 12.0..=20.0)
                        .step_by(1.0)
                        .suffix(" px"),
                );
                if response.changed() {
                    self.config.font_size = size;
                    self.config.save();
                    apply_font_size(ctx, size);
                }
            });
        });
    }

    fn settings_interface(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(strong_text("外觀").size(TEXT_SUBTITLE).color(text_primary(ui.visuals().dark_mode)));
        ui.add_space(SPACE_S);
        let card_w = ((ui.available_width() - 30.0) / 3.0).clamp(96.0, 150.0);
        ui.horizontal(|ui| {
            for (value, glyph, fallback, label) in [
                ("light", glyph::LIGHT, "☀", "淺色"),
                ("dark", glyph::DARK, "☾", "深色"),
                ("system", glyph::SYSTEM, "系", "跟隨系統"),
            ] {
                if theme_card(
                    ui,
                    glyph,
                    fallback,
                    label,
                    self.config.theme == value,
                    card_w,
                ) && self.config.theme != value
                {
                    self.config.theme = value.to_owned();
                    self.config.save();
                    ctx.set_visuals(visuals_for(value, ctx));
                }
                ui.add_space(SPACE_S);
            }
        });
        ui.add_space(SPACE_L);
        settings_card(ui, |ui| {
            setting_row(
                ui,
                "預設渲染方式",
                "Glow（OpenGL）較輕量；WGPU 走 Vulkan/DX12。變更後重啟生效",
                |ui| {
                    let current = if self.config.renderer == "wgpu" {
                        "WGPU（Vulkan/DX12）"
                    } else {
                        "Glow（OpenGL）"
                    };
                    egui::ComboBox::from_id_salt("renderer")
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            for (value, label) in [
                                ("glow", "Glow（OpenGL）"),
                                ("wgpu", "WGPU（Vulkan/DX12）"),
                            ] {
                                if ui
                                    .selectable_label(
                                        self.config.renderer == value,
                                        label,
                                    )
                                    .clicked()
                                {
                                    self.config.renderer = value.to_owned();
                                    self.config.save();
                                }
                            }
                        });
                },
            );
            if self.config.renderer != self.startup_renderer {
                ui.label(
                    egui::RichText::new("渲染方式已變更，重啟程式後生效。")
                        .size(TEXT_CAPTION)
                        .color(accent_text(ui.visuals().dark_mode)),
                );
            }
            ui.separator();
            setting_row(ui, "過渡動畫", "側邊欄展開/收合等介面過渡", |ui| {
                if ui
                    .checkbox(&mut self.config.animations, "啟用")
                    .changed()
                {
                    self.config.save();
                    ANIMATIONS.store(
                        self.config.animations,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    // egui's own internal transitions (collapsing
                    // headers, scroll bars) follow Style::animation_time.
                    let animations = self.config.animations;
                    ctx.global_style_mut(|style| {
                        style.animation_time =
                            if animations { ANIM_NORMAL } else { 0.0 };
                    });
                }
            });
        });
    }

    fn settings_backend(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        settings_card(ui, |ui| {
            setting_row(ui, "後端", "與 DeepSeek Harness（dsh）的連接", |ui| {
                ui.label(match &self.backend_path {
                    Some(p) => p.display().to_string(),
                    None => "未偵測到".to_owned(),
                });
            });
            ui.separator();
            setting_row(ui, "狀態", "", |ui| {
                ui.label(&self.status);
            });
            if !self.backend_version.is_empty() {
                ui.separator();
                setting_row(ui, "後端版本", "", |ui| {
                    ui.label(format!("dsh {}", self.backend_version));
                });
            }
            ui.separator();
            setting_row(ui, "Profile", "base+web+acp 同一後端", |ui| {
                ui.label(format!(
                    "{}（{}）",
                    profile::PROFILE,
                    profile::profile_dir().display()
                ));
            });
            ui.separator();
            setting_row(ui, "官方 Web UI", "點按在瀏覽器開啟官方界面", |ui| {
                match &self.web_url {
                    Some(url) => {
                        if ui.link(url).clicked() {
                            open_url(url);
                        }
                    }
                    None => {
                        ui.label("尚未就緒");
                    }
                }
            });
        });
        ui.add_space(SPACE_L);
        settings_card(ui, |ui| {
            ui.label(strong_text("手動指定 dsh 路徑").size(TEXT_SUBTITLE).color(text_primary(ui.visuals().dark_mode)));
            ui.label(
                egui::RichText::new("留空 = 自動偵測")
                    .size(TEXT_CAPTION)
                    .weak(),
            );
            ui.add_space(SPACE_S);
            ui.add(
                egui::TextEdit::singleline(&mut self.config.backend_override)
                    .hint_text("例如 C:\\…\\dsh.cmd")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(SPACE_S);
            ui.horizontal(|ui| {
                if ui.button("儲存並重新連接").clicked() {
                    self.config.save();
                    self.reconnect(ctx);
                }
                if ui.button("下載官方 DeepSeek Harness").clicked() {
                    open_url(INSTALL_URL);
                }
            });
            ui.add_space(SPACE_S);
            ui.label(
                egui::RichText::new(
                    "模型、provider 與 API key 在官方 Harness 裡設定，這裡讀到的就是後端已啟用的清單。",
                )
                .size(TEXT_CAPTION)
                .weak(),
            );
        });
        ui.add_space(SPACE_L);
        settings_card(ui, |ui| {
            ui.label(strong_text("工作區").size(TEXT_SUBTITLE).color(text_primary(ui.visuals().dark_mode)));
            ui.label(
                egui::RichText::new(
                    "新對話與檔案瀏覽的起始資料夾；預設為文件資料夾下的 deepseek-harness，留空 = 使用該預設",
                )
                .size(TEXT_CAPTION)
                .weak(),
            );
            ui.add_space(SPACE_S);
            ui.add(
                egui::TextEdit::singleline(&mut self.config.workspace)
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(SPACE_S);
            ui.horizontal(|ui| {
                if ui.button("選擇資料夾").clicked() {
                    self.pick_workspace(ctx);
                }
                if ui.button("儲存").clicked() {
                    self.config.save();
                    // Keep the file browser rooted at the workspace
                    // actually in effect (empty = the default).
                    let root = PathBuf::from(self.workspace());
                    if let Some(browser) = &mut self.file_browser {
                        browser.set_root(root);
                    }
                    self.settings_status = "已儲存".to_owned();
                }
                ui.label(&self.settings_status);
            });
        });
        if !self.log_lines.is_empty() {
            ui.add_space(SPACE_L);
            egui::CollapsingHeader::new("後端日誌").show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(200.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.log_lines {
                            ui.label(
                                egui::RichText::new(line).size(TEXT_CAPTION).monospace(),
                            );
                        }
                    });
            });
        }
    }

    fn settings_about(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Update buttons inside the card record their action here;
        // it runs after the card closure releases its borrow.
        let mut action: Option<UpdateAction> = None;
        settings_card(ui, |ui| {
            setting_row(
                ui,
                "DeepSeek Harness (Rust)",
                "egui 原生介面 + ACP 後端，無 webview",
                |ui| {
                    ui.label(format!("v{}", env!("CARGO_PKG_VERSION")));
                },
            );
            ui.separator();
            // Snapshot the update state so the card closure can
            // record a clicked action without borrowing self; the
            // action runs after the card, below.
            let checking = matches!(self.update_state, UpdateState::Checking);
            let check_error = match &self.update_state {
                UpdateState::Done(Err(e)) => Some(e.clone()),
                _ => None,
            };
            let info = match &self.update_state {
                UpdateState::Done(Ok(info)) => Some(info.clone()),
                _ => None,
            };
            let download = self.update_download.clone();
            let busy = checking
                || matches!(
                    download,
                    UpdateDownloadState::Downloading { .. }
                        | UpdateDownloadState::Installing
                );
            setting_row(ui, "檢查更新", "向 GitHub 查詢最新 release", |ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new("檢查更新"))
                    .clicked()
                {
                    action = Some(UpdateAction::Check);
                }
            });
            if checking {
                ui.label(egui::RichText::new("檢查中…").size(TEXT_CAPTION).weak());
            }
            if let Some(e) = &check_error {
                ui.label(
                    egui::RichText::new(format!("檢查失敗：{e}"))
                        .size(TEXT_CAPTION)
                        .color(danger_text(ui.visuals().dark_mode)),
                );
            }
            if let Some(info) = &info {
                if info.newer {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "有新版本 {}",
                                info.tag
                            ))
                            .color(accent_text(ui.visuals().dark_mode)),
                        );
                        if ui.button("開啟 release 頁").clicked() {
                            open_url(&info.url);
                        }
                    });
                    match &download {
                        UpdateDownloadState::Idle => match &info.setup {
                            Some(_) => {
                                if ui.button("下載並更新").clicked() {
                                    action = Some(UpdateAction::Download);
                                }
                            }
                            None => {
                                ui.label(
                                    egui::RichText::new(
                                        "此 release 沒有 *-Setup.exe 安裝檔，無法自動更新，請到 release 頁手動下載。",
                                    )
                                    .size(TEXT_CAPTION)
                                    .color(danger_text(ui.visuals().dark_mode)),
                                );
                            }
                        },
                        UpdateDownloadState::Downloading {
                            downloaded,
                            total,
                        } => {
                            if *total > 0 {
                                let frac = (*downloaded as f32
                                    / *total as f32)
                                    .clamp(0.0, 1.0);
                                ui.add(
                                    egui::ProgressBar::new(frac)
                                        .desired_width(320.0)
                                        .text(format!(
                                            "下載中… {} / {}（{}%）",
                                            format_bytes(*downloaded),
                                            format_bytes(*total),
                                            (frac * 100.0) as u32
                                        )),
                                );
                            } else {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(format!(
                                        "下載中… 已下載 {}",
                                        format_bytes(*downloaded)
                                    ));
                                });
                            }
                        }
                        UpdateDownloadState::Downloaded(path) => {
                            ui.label(
                                egui::RichText::new(format!(
                                    "下載完成：{}",
                                    path.display()
                                ))
                                .size(TEXT_CAPTION)
                                .weak(),
                            );
                            if ui.button("立即安裝並重新啟動").clicked() {
                                action =
                                    Some(UpdateAction::Install(path.clone()));
                            }
                            #[cfg(not(windows))]
                            ui.label(
                                egui::RichText::new(
                                    "此平台不支援自動安裝（安裝檔為 Windows Inno Setup），只能下載。",
                                )
                                .size(TEXT_CAPTION)
                                .weak(),
                            );
                        }
                        UpdateDownloadState::Failed {
                            message,
                            downloaded,
                        } => {
                            ui.label(
                                egui::RichText::new(message.clone())
                                    .size(TEXT_CAPTION)
                                    .color(danger_text(ui.visuals().dark_mode)),
                            );
                            // Retry the step that actually failed:
                            // re-run a downloaded installer, or
                            // download again.
                            match downloaded {
                                Some(path) => {
                                    if ui
                                        .button("立即安裝並重新啟動")
                                        .clicked()
                                    {
                                        action = Some(UpdateAction::Install(
                                            path.clone(),
                                        ));
                                    }
                                }
                                None => {
                                    if info.setup.is_some()
                                        && ui.button("下載並更新").clicked()
                                    {
                                        action =
                                            Some(UpdateAction::Download);
                                    }
                                }
                            }
                        }
                        UpdateDownloadState::Installing => {
                            ui.label(
                                "安裝程式已啟動，正在關閉程式以完成更新…",
                            );
                        }
                    }
                } else {
                    ui.label(format!(
                        "已是最新版本（最新 release：{}）",
                        info.tag
                    ));
                }
            }
        });
        if let Some(action) = action {
            match action {
                UpdateAction::Check => self.start_update_check(ctx),
                UpdateAction::Download => self.start_update_download(ctx),
                UpdateAction::Install(path) => {
                    self.install_update(ctx, &path)
                }
            }
        }
        ui.add_space(SPACE_L);
        ui.label(strong_text("致謝").size(TEXT_SUBTITLE).color(text_primary(ui.visuals().dark_mode)));
        ui.add_space(SPACE_S);
        settings_card(ui, |ui| {
            let credits = [
                (
                    "DeepSeek Harness",
                    "官方後端（dsh）：模型、工具、插件與 session",
                    INSTALL_URL,
                ),
                (
                    "egui / eframe",
                    "原生即時模式 UI 框架",
                    "https://github.com/emilk/egui",
                ),
                (
                    "Segoe Fluent Icons",
                    "Windows 11 系統圖示字型（執行時載入，不打包）",
                    "https://learn.microsoft.com/en-us/windows/apps/design/style/segoe-fluent-icons-font",
                ),
                (
                    "dsh-market",
                    "插件市場索引與官方插件邏輯",
                    "https://github.com/dsh-market/dsh-market",
                ),
            ];
            for (i, (name, desc, url)) in credits.iter().enumerate() {
                setting_row(ui, name, desc, |ui| {
                    if ui.link("開啟").clicked() {
                        open_url(url);
                    }
                });
                if i + 1 < credits.len() {
                    ui.separator();
                }
            }
        });
    }

    /// Real update check: GitHub Releases API on a worker thread.
    fn start_update_check(&mut self, ctx: &egui::Context) {
        self.update_state = UpdateState::Checking;
        self.update_download = UpdateDownloadState::Idle;
        let tx = self.app_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = check_latest_release();
            let _ = tx.send(AppEvent::UpdateChecked(result));
            ctx.request_repaint();
        });
    }

    /// Stream the release's *-Setup.exe to the temp folder on a
    /// worker thread, reporting progress over the app channel so
    /// the UI never blocks on the network.
    fn start_update_download(&mut self, ctx: &egui::Context) {
        let asset = match &self.update_state {
            UpdateState::Done(Ok(info)) if info.newer => info.setup.clone(),
            _ => None,
        };
        let Some(asset) = asset else {
            self.update_download = UpdateDownloadState::Failed {
                message: "下載失敗：此 release 沒有 *-Setup.exe 安裝檔，無法自動更新。".to_owned(),
                downloaded: None,
            };
            return;
        };
        self.update_download = UpdateDownloadState::Downloading {
            downloaded: 0,
            total: asset.size,
        };
        let tx = self.app_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let progress_ctx = ctx.clone();
            let mut last_sent = std::time::Instant::now()
                - std::time::Duration::from_millis(200);
            let mut last_bytes = 0u64;
            let result = download_setup(&asset, &mut |downloaded, total| {
                // Throttle: at most ~10 progress events/sec, plus
                // one per 256 KiB on fast links.
                if last_sent.elapsed() >= std::time::Duration::from_millis(100)
                    || downloaded - last_bytes >= 256 * 1024
                {
                    last_sent = std::time::Instant::now();
                    last_bytes = downloaded;
                    let _ = progress_tx.send(AppEvent::UpdateDownloadProgress {
                        downloaded,
                        total,
                    });
                    progress_ctx.request_repaint();
                }
            });
            let _ = tx.send(AppEvent::UpdateDownloaded(result));
            ctx.request_repaint();
        });
    }

    /// Run the downloaded Inno Setup installer silently, then
    /// close this app so the installer can replace the exe; a
    /// hidden helper waits for the installer and relaunches the
    /// (updated) exe. The installer's own postinstall launch is
    /// `skipifsilent`, so without the helper nothing would restart.
    fn install_update(&mut self, ctx: &egui::Context, setup: &std::path::Path) {
        #[cfg(not(windows))]
        {
            let _ = ctx;
            self.update_download = UpdateDownloadState::Failed {
                message: format!(
                    "此平台不支援自動安裝（安裝檔為 Windows Inno Setup）：{}",
                    setup.display()
                ),
                downloaded: Some(setup.to_path_buf()),
            };
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let installer = match std::process::Command::new(setup)
                .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
            {
                Ok(child) => child,
                Err(e) => {
                    self.update_download = UpdateDownloadState::Failed {
                        message: format!(
                            "啟動安裝程式失敗（{}）：{e}",
                            setup.display()
                        ),
                        downloaded: Some(setup.to_path_buf()),
                    };
                    return;
                }
            };
            // Relaunch target: normally this very exe, replaced in
            // place. A portable copy (no Inno uninstaller beside
            // it) instead relaunches the default install location
            // the silent installer just wrote to.
            let relaunch = relaunch_exe_path();
            let helper = relaunch.as_ref().and_then(|exe| {
                spawn_restart_helper(installer.id(), exe).ok()
            });
            if helper.is_none() {
                // The installer is already running; keep the app
                // open showing the truth. Its CloseApplications
                // will close us when it needs the exe.
                self.update_download = UpdateDownloadState::Failed {
                    message: "安裝程式已啟動，但自動重新啟動失敗；安裝完成後請手動開啟程式。".to_owned(),
                    downloaded: None,
                };
                // Detach: dropping the Child handle does not kill
                // the installer.
                drop(installer);
                return;
            }
            self.update_download = UpdateDownloadState::Installing;
            self.config.save();
            // Shut our children down before closing: dropping the
            // ACP client closes the backend's stdin (its exit
            // signal, same as reconnect), and replacing the
            // terminal drops it, killing the shell. Mark the
            // backend's Disconnected as stale and cancel any
            // pending auto-retry so nothing respawns a backend
            // while the installer replaces the exe.
            if self.client.is_some() && !self.backend_disconnected {
                self.stale_disconnects_expected += 1;
            }
            self.auto_retry_pending = false;
            self.retry_token += 1;
            self.client = None;
            self.terminal = terminal::Terminal::new();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Settings modal size and nav-column width for a screen size.
/// The modal caps at 880x620 and keeps a 16px screen margin; the
/// nav column is 200px wide, shrinking to 176 then 160 as the
/// modal narrows, so the content column keeps the remaining width
/// (at the app's 640px minimum window: 608 modal, 176 nav, 432
/// content). Only in extreme narrowness (<400px modal, below the
/// app's minimum window) does the nav shrink past 160 to protect
/// a usable content width.
fn settings_modal_layout(screen: egui::Vec2) -> (egui::Vec2, f32) {
    let modal_w = 880.0_f32.min((screen.x - 32.0).max(280.0));
    let modal_h = 620.0_f32.min((screen.y - 32.0).max(280.0));
    let nav_w: f32 = if modal_w >= 720.0 {
        200.0
    } else if modal_w >= 560.0 {
        176.0
    } else {
        160.0
    };
    let nav_w = nav_w.min((modal_w - 240.0).max(96.0));
    (egui::vec2(modal_w, modal_h), nav_w)
}

/// One settings group card: rounded fill, hairline stroke, padded rows.
fn settings_card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let dark = ui.visuals().dark_mode;
    let card = egui::Frame::new()
        .fill(faint_bg(dark))
        .corner_radius(RADIUS_L)
        .stroke(egui::Stroke::new(1.0, hairline(dark)))
        .inner_margin(egui::Margin::symmetric(SPACE_L as i8, SPACE_M as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    paint_top_highlight(ui.painter(), card.response.rect, RADIUS_L, dark);
}

/// Card row: title + description on the left, control on the right.
fn setting_row(
    ui: &mut egui::Ui,
    title: &str,
    desc: &str,
    control: impl FnOnce(&mut egui::Ui),
) {
    if ui.available_width() < 520.0 {
        // Narrow modal: title/description above, control below,
        // instead of squeezing both into one row.
        ui.vertical(|ui| {
            ui.label(strong_text(title.to_owned()).size(TEXT_UI).color(text_primary(ui.visuals().dark_mode)));
            if !desc.is_empty() {
                ui.label(egui::RichText::new(desc).size(TEXT_CAPTION).color(text_tertiary(ui.visuals().dark_mode)));
            }
            ui.add_space(SPACE_XS);
            control(ui);
        });
        return;
    }
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_max_width((ui.available_width() - 240.0).max(160.0));
            ui.label(strong_text(title.to_owned()).size(TEXT_UI).color(text_primary(ui.visuals().dark_mode)));
            if !desc.is_empty() {
                ui.label(egui::RichText::new(desc).size(TEXT_CAPTION).color(text_tertiary(ui.visuals().dark_mode)));
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            control(ui);
        });
    });
}

/// Big theme choice card (official style): icon over label,
/// accent border + stronger fill when selected.
fn theme_card(
    ui: &mut egui::Ui,
    glyph: &str,
    fallback: &str,
    label: &str,
    selected: bool,
    width: f32,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, 92.0), egui::Sense::click());
    let dark = ui.visuals().dark_mode;
    let hover_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("theme_card_hover", label)),
        response.hovered() && !selected,
        ANIM_FAST,
    );
    let press_t = animate_bool(
        ui.ctx(),
        egui::Id::unique(("theme_card_press", label)),
        response.is_pointer_button_down_on() && !selected,
        ANIM_PRESS,
    );
    let painter = ui.painter();
    painter.rect_filled(rect, RADIUS_L, faint_bg(dark));
    if selected {
        painter.rect_filled(rect, RADIUS_L, selection_tint(dark));
    } else {
        if hover_t > 0.01 {
            painter.rect_filled(rect, RADIUS_L, with_alpha(row_hover(dark), hover_t));
        }
        if press_t > 0.01 {
            painter.rect_filled(rect, RADIUS_L, with_alpha(row_press(dark), press_t));
        }
    }
    if selected {
        painter.rect_stroke(
            rect,
            RADIUS_L,
            egui::Stroke::new(1.5, accent_text(dark)),
            egui::StrokeKind::Inside,
        );
    }
    paint_top_highlight(painter, rect, RADIUS_L, dark);
    let color = text_primary(dark);
    if icons_ready() {
        painter.text(
            egui::pos2(rect.center().x, rect.center().y - 14.0),
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::new(22.0, icon_family()),
            color,
        );
    } else {
        painter.text(
            egui::pos2(rect.center().x, rect.center().y - 14.0),
            egui::Align2::CENTER_CENTER,
            fallback,
            egui::FontId::proportional(TEXT_TITLE),
            color,
        );
    }
    painter.text(
        egui::pos2(rect.center().x, rect.center().y + 18.0),
        egui::Align2::CENTER_CENTER,
        label,
        if selected {
            strong_font_id(TEXT_UI)
        } else {
            egui::FontId::proportional(TEXT_UI)
        },
        color,
    );
    response.clicked()
}

/// ureq agent for GitHub, same native-tls setup as plugins.rs
/// (Schannel on Windows; ureq's default rustls is not compiled in).
/// HTTP error statuses come back as responses so callers can tell
/// a 404 ("尚無 release") apart from a network failure.
fn github_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .http_status_as_error(false)
        .timeout_connect(Some(std::time::Duration::from_secs(15)))
        .timeout_per_read(Some(std::time::Duration::from_secs(30)))
        .build()
        .into()
}

/// GET the latest GitHub release and compare its tag with our version.
fn check_latest_release() -> Result<UpdateInfo, String> {
    let agent = github_agent();
    let mut response = agent
        .get(
            "https://api.github.com/repos/syuankai/Deepseek-harness-with-rust/releases/latest",
        )
        .header(
            "User-Agent",
            concat!("deepseek-harness-rust/", env!("CARGO_PKG_VERSION")),
        )
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("連線 GitHub 失敗：{e}"))?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("讀取 GitHub 回應失敗：{e}"))?;
    if status == 404 {
        return Err(
            "尚無 release（GitHub 回應 404，尚未發布任何 release）".to_owned(),
        );
    }
    if status != 200 {
        let detail = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|j| j["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| text.chars().take(200).collect());
        return Err(format!("GitHub 回應 HTTP {status}：{detail}"));
    }
    let json: Value = serde_json::from_str(&text)
        .map_err(|e| format!("解析 GitHub 回應失敗：{e}"))?;
    parse_release(&json)
}

/// Tag, page URL, newer-than-us, and the *-Setup.exe asset (if any)
/// out of a GitHub release JSON object.
fn parse_release(json: &Value) -> Result<UpdateInfo, String> {
    let tag = json["tag_name"]
        .as_str()
        .ok_or_else(|| "回應缺少 tag_name".to_owned())?
        .to_owned();
    let url = json["html_url"].as_str().unwrap_or_default().to_owned();
    let newer = parse_semver(&tag) > parse_semver(env!("CARGO_PKG_VERSION"));
    let setup = pick_setup_asset(json);
    Ok(UpdateInfo {
        tag,
        url,
        newer,
        setup,
    })
}

/// The installer asset: `DeepseekHarnessRust-<version>-Setup.exe`
/// (installer OutputBaseFilename), falling back to any
/// `*-Setup.exe`. The plain exe asset is never picked.
fn pick_setup_asset(json: &Value) -> Option<SetupAsset> {
    let assets = json["assets"].as_array()?;
    let mut fallback: Option<SetupAsset> = None;
    for asset in assets {
        let name = asset["name"].as_str().unwrap_or_default();
        if !name.to_ascii_lowercase().ends_with("-setup.exe") {
            continue;
        }
        let download_url = asset["browser_download_url"]
            .as_str()
            .unwrap_or_default();
        if download_url.is_empty() {
            continue;
        }
        let candidate = SetupAsset {
            name: name.to_owned(),
            download_url: download_url.to_owned(),
            size: asset["size"].as_u64().unwrap_or(0),
        };
        if name.starts_with("DeepseekHarnessRust-") {
            return Some(candidate);
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
    }
    fallback
}

/// Where a downloaded installer lands: a dedicated folder under
/// the system temp dir. The asset name is reduced to its final
/// path component so a hostile/odd name cannot escape the folder.
fn setup_download_path(asset_name: &str) -> PathBuf {
    let file_name = std::path::Path::new(asset_name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| n.to_ascii_lowercase().ends_with(".exe"))
        .unwrap_or_else(|| "DeepseekHarnessRust-Setup.exe".to_owned());
    std::env::temp_dir()
        .join("deepseek-harness-rust-update")
        .join(file_name)
}

/// Stream the installer to the temp folder, calling `progress`
/// with (downloaded, total) as bytes arrive. Downloads to a
/// `.part` sibling first and renames on success, so a partial
/// file is never mistaken for a complete installer; the byte
/// count is verified against the asset size / Content-Length
/// when either is known.
fn download_setup(
    asset: &SetupAsset,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    use std::io::{Read, Write};
    if !asset.download_url.starts_with("https://") {
        return Err(format!(
            "下載失敗：安裝檔網址不是 https：{}",
            asset.download_url
        ));
    }
    let dest = setup_download_path(&asset.name);
    let dir = dest
        .parent()
        .ok_or_else(|| "下載失敗：暫存路徑不完整".to_owned())?
        .to_path_buf();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("建立暫存資料夾 {} 失敗：{e}", dir.display()))?;
    let part = dest.with_extension("exe.part");

    let agent = github_agent();
    let mut response = agent
        .get(&asset.download_url)
        .header(
            "User-Agent",
            concat!("deepseek-harness-rust/", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|e| format!("下載連線失敗：{e}"))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!(
            "下載失敗：GitHub 回應 HTTP {status}（{}）",
            asset.name
        ));
    }
    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let total = if asset.size > 0 {
        asset.size
    } else {
        content_length
    };

    let result = (|| -> Result<u64, String> {
        let mut file = std::fs::File::create(&part).map_err(|e| {
            format!("寫入暫存檔 {} 失敗：{e}", part.display())
        })?;
        let mut reader = response.body_mut().as_reader();
        let mut downloaded = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("下載讀取失敗：{e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|e| {
                format!("寫入暫存檔 {} 失敗：{e}", part.display())
            })?;
            downloaded += n as u64;
            progress(downloaded, total);
        }
        file.flush()
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("寫入暫存檔 {} 失敗：{e}", part.display()))?;
        Ok(downloaded)
    })();
    let downloaded = match result {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    if total > 0 && downloaded != total {
        let _ = std::fs::remove_file(&part);
        return Err(format!(
            "下載不完整：收到 {}，應為 {}，已捨棄",
            format_bytes(downloaded),
            format_bytes(total)
        ));
    }
    // Replace any installer left from an earlier attempt.
    let _ = std::fs::remove_file(&dest);
    std::fs::rename(&part, &dest).map_err(|e| {
        format!(
            "將下載檔移到 {} 失敗：{e}",
            dest.display()
        )
    })?;
    progress(downloaded, total);
    Ok(dest)
}

/// Human byte count for the download progress line.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Which exe the restart helper relaunches after a silent install:
/// this exe when it is an installed copy (Inno's unins000.exe sits
/// beside it, so the installer replaced it in place), otherwise
/// the installer's default location
/// (%LOCALAPPDATA%\Programs\DeepseekHarnessRust).
#[cfg(windows)]
fn relaunch_exe_path() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let installed_copy = current
        .parent()
        .map(|dir| dir.join("unins000.exe").is_file())
        .unwrap_or(false);
    if installed_copy {
        return Some(current);
    }
    std::env::var_os("LOCALAPPDATA")
        .map(|local| {
            PathBuf::from(local)
                .join("Programs")
                .join("DeepseekHarnessRust")
                .join("deepseek-harness-rust.exe")
        })
        .or(Some(current))
}

/// Hidden PowerShell helper: wait for the installer process to
/// exit, then relaunch the app (only on installer success, or if
/// it already exited before we could observe it). Detached, so it
/// survives this app closing.
#[cfg(windows)]
fn spawn_restart_helper(
    installer_pid: u32,
    exe: &std::path::Path,
) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = exe.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$ok = $true; \
         try {{ $p = Get-Process -Id {installer_pid} -ErrorAction Stop; \
                $p.WaitForExit(); \
                if ($p.ExitCode -ne 0) {{ $ok = $false }} }} catch {{ }}; \
         if ($ok) {{ Start-Process -FilePath '{exe}' }}"
    );
    std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

/// "v0.5.0" / "0.5.0" -> (0, 5, 0); non-numeric parts count as 0.
fn parse_semver(text: &str) -> (u64, u64, u64) {
    let mut parts = text
        .trim()
        .trim_start_matches('v')
        .split(['.', '-'])
        .map(|p| p.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// Apply the base UI font size to egui's text styles, keeping the
/// type ladder proportions (display/title/subtitle are explicit at
/// their call sites; this scales the ambient styles).
fn apply_font_size(ctx: &egui::Context, size: f32) {
    let size = size.clamp(12.0, 20.0);
    ctx.global_style_mut(|style| {
        for (text_style, font) in style.text_styles.iter_mut() {
            font.size = match text_style {
                egui::TextStyle::Heading => size + 6.0,
                egui::TextStyle::Small => (size - 2.0).max(10.0),
                egui::TextStyle::Monospace => size - 1.0,
                _ => size,
            };
        }
    });
}

/// Memory-map one system font file into the definitions.
/// Returns false when the file is missing/unmappable (never fatal:
/// every family has a fallback behind it).
#[cfg_attr(not(windows), allow(dead_code))]
fn load_mmap_font(
    fonts: &mut egui::FontDefinitions,
    key: &str,
    path: &std::path::Path,
) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    // SAFETY: system font file, read-only mapping; we never write it.
    let Ok(mmap) = (unsafe { memmap2::Mmap::map(&file) }) else {
        return false;
    };
    fonts.font_data.insert(
        key.to_owned(),
        std::sync::Arc::new(egui::FontData::from_blob(std::sync::Arc::new(mmap), 0)),
    );
    true
}

/// Fonts, all memory-mapped system faces (nothing copied into RAM,
/// nothing bundled):
/// - Proportional: Segoe UI (Latin) first, Microsoft JhengHei
///   behind it for CJK, then egui's bundled defaults.
/// - "semibold" family: Segoe UI Semibold, then JhengHei Bold,
///   then JhengHei — real weight for titles/selected rows instead
///   of one weight everywhere. strong_text() uses it when loaded.
/// - "icons" family: Segoe Fluent Icons (Win11), falling back to
///   Segoe MDL2 Assets (Win10), then to text/hand-drawn fallbacks.
/// `use_msjh` false (config "system") skips the Segoe/JhengHei
/// forcing and keeps egui's defaults + system font provider.
fn install_fonts(ctx: &egui::Context, use_msjh: bool) {
    #[allow(unused_mut)] // mut only used on Windows
    let mut fonts = egui::FontDefinitions::default();
    ICON_FONT_READY.store(false, std::sync::atomic::Ordering::Relaxed);
    SEMIBOLD_READY.store(false, std::sync::atomic::Ordering::Relaxed);
    #[cfg(windows)]
    {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let dir = windir.join("Fonts");
        if use_msjh {
            let has_segoe = load_mmap_font(&mut fonts, "segoe-ui", &dir.join("segoeui.ttf"));
            let has_msjh = load_mmap_font(&mut fonts, "msjh", &dir.join("msjh.ttc"));
            let prop = fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default();
            // Insert in reverse so Segoe UI ends up first, JhengHei
            // right behind it as the CJK fallback.
            if has_msjh {
                prop.insert(0, "msjh".to_owned());
            }
            if has_segoe {
                prop.insert(0, "segoe-ui".to_owned());
            }
            if has_msjh {
                fonts
                    .families
                    .entry(egui::FontFamily::Monospace)
                    .or_default()
                    .push("msjh".to_owned());
            }
            // Semibold family: seguisb -> msjhbd -> msjh (the last
            // also covers CJK glyphs seguisb does not have).
            let mut semibold: Vec<String> = Vec::new();
            if load_mmap_font(&mut fonts, "segoe-semibold", &dir.join("seguisb.ttf")) {
                semibold.push("segoe-semibold".to_owned());
            }
            if load_mmap_font(&mut fonts, "msjh-bold", &dir.join("msjhbd.ttc")) {
                semibold.push("msjh-bold".to_owned());
            }
            if !semibold.is_empty() {
                SEMIBOLD_READY.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if has_msjh {
                semibold.push("msjh".to_owned());
            }
            if !semibold.is_empty() {
                fonts.families.insert(semibold_family(), semibold);
            }
        }
        for name in ["SegoeIcons.ttf", "segmdl2.ttf"] {
            if load_mmap_font(&mut fonts, "segoe-icons", &dir.join(name)) {
                fonts
                    .families
                    .insert(icon_family(), vec!["segoe-icons".to_owned()]);
                ICON_FONT_READY.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = use_msjh;
    ctx.set_fonts(fonts);
}

fn main() -> eframe::Result {
    // Config is read up front: the renderer choice must be known before
    // the window exists, and appearance applies from the first frame.
    let config = Config::load();
    ANIMATIONS.store(
        config.animations,
        std::sync::atomic::Ordering::Relaxed,
    );
    let renderer = if config.renderer == "wgpu" {
        eframe::Renderer::Wgpu
    } else {
        eframe::Renderer::Glow
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([640.0, 440.0])
            .with_title("DeepSeek Harness"),
        // Lean rendering pipeline: no MSAA, no depth/stencil buffers
        // (egui doesn't need them; they only cost GPU memory).
        // Glow (OpenGL) by default; WGPU selectable in settings.
        renderer,
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        ..Default::default()
    };
    eframe::run_native(
        "DeepSeek Harness",
        options,
        Box::new(move |cc| {
            cc.egui_ctx
                .set_visuals(visuals_for(&config.theme, &cc.egui_ctx));
            cc.egui_ctx.global_style_mut(|style| {
                style.spacing.item_spacing = egui::vec2(SPACE_S, 6.0);
                style.spacing.button_padding = egui::vec2(10.0, 5.0);
                // Fluent motion for egui-internal transitions too;
                // 0 when the user disabled animations.
                style.animation_time =
                    if config.animations { ANIM_NORMAL } else { 0.0 };
            });
            install_fonts(&cc.egui_ctx, config.font_family != "system");
            apply_font_size(&cc.egui_ctx, config.font_size);
            Ok(Box::new(App::new(config)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_options_keeps_plugin_models_and_options() {
        // Grouped models (official shape) + a plugin boolean toggle +
        // a plugin select with numeric values and missing names.
        let opts = parse_options(&json!([
            {
                "id": "model", "name": "Model", "type": "select",
                "currentValue": "[\"deepseek-official\",\"deepseek-v4-flash\"]",
                "options": [
                    {"group": "deepseek-official", "name": "DeepSeek API",
                     "options": [
                        {"value": "[\"deepseek-official\",\"deepseek-v4-flash\"]",
                         "name": "deepseek-v4-flash"},
                        {"value": "[\"plugin\",\"nemotron\"]"}
                     ]}
                ]
            },
            {"id": "agent_team", "name": "智能體團隊協作",
             "type": "boolean", "currentValue": false},
            {"id": "plugin_level", "type": "select", "currentValue": 2,
             "options": [{"value": 1}, {"value": 2, "name": "高"}]},
            {"id": "reasoning_effort", "type": "select",
             "currentValue": "off",
             "options": [{"value": "off", "name": "Off"},
                          {"value": "high", "name": "High"}]}
        ]));
        let model = opts.model().expect("model option");
        assert_eq!(model.choices.len(), 2);
        assert_eq!(model.choices[1].name, "nemotron"); // name fallback
        assert_eq!(model.current_name, "deepseek-v4-flash");
        let team = opts.get("agent_team").expect("plugin toggle kept");
        assert_eq!(team.choices.len(), 2);
        assert_eq!(team.current_name, "關閉");
        let level = opts.get("plugin_level").expect("numeric option kept");
        assert_eq!(level.current, json!(2));
        assert_eq!(level.current_name, "高");
        assert!(opts.effort().is_some());
    }

    #[test]
    fn settings_modal_layout_columns() {
        // Roomy window: full 880x620 modal, 200 nav, 680 content.
        let (size, nav) = settings_modal_layout(egui::vec2(1180.0, 780.0));
        assert_eq!(size, egui::vec2(880.0, 620.0));
        assert_eq!(nav, 200.0);
        assert_eq!(size.x - nav, 680.0);
        // App minimum window (640x440): modal shrinks with a 16px
        // margin, nav steps down to 176, content keeps 432.
        let (size, nav) = settings_modal_layout(egui::vec2(640.0, 440.0));
        assert_eq!(size, egui::vec2(608.0, 408.0));
        assert_eq!(nav, 176.0);
        assert_eq!(size.x - nav, 432.0);
        // Narrower still: nav floors at 160 in the normal range.
        let (size, nav) = settings_modal_layout(egui::vec2(500.0, 600.0));
        assert_eq!(size.x, 468.0);
        assert_eq!(nav, 160.0);
        assert!(size.x - nav >= 240.0);
        // Extreme narrowness protects the content column instead.
        let (size, nav) = settings_modal_layout(egui::vec2(360.0, 600.0));
        assert_eq!(size.x, 328.0);
        assert!(nav < 160.0);
        assert!(size.x - nav > nav);
    }

    #[test]
    fn release_picks_setup_asset_not_plain_exe() {
        let info = parse_release(&json!({
            "tag_name": "v99.0.0",
            "html_url": "https://example.invalid/release",
            "assets": [
                {"name": "deepseek-harness-rust.exe", "size": 10,
                 "browser_download_url": "https://example.invalid/plain.exe"},
                {"name": "Other-1.0-Setup.exe", "size": 20,
                 "browser_download_url": "https://example.invalid/other.exe"},
                {"name": "DeepseekHarnessRust-99.0.0-Setup.exe", "size": 30,
                 "browser_download_url": "https://example.invalid/setup.exe"}
            ]
        }))
        .unwrap();
        assert!(info.newer);
        let setup = info.setup.expect("setup asset");
        assert_eq!(setup.name, "DeepseekHarnessRust-99.0.0-Setup.exe");
        assert_eq!(setup.size, 30);
        assert_eq!(setup.download_url, "https://example.invalid/setup.exe");
    }

    #[test]
    fn release_without_setup_asset_has_none() {
        let info = parse_release(&json!({
            "tag_name": "v0.0.1",
            "assets": [
                {"name": "deepseek-harness-rust.exe",
                 "browser_download_url": "https://example.invalid/plain.exe"}
            ]
        }))
        .unwrap();
        assert!(!info.newer);
        assert!(info.setup.is_none());
    }

    #[test]
    fn setup_download_path_stays_in_temp_folder() {
        let path = setup_download_path("DeepseekHarnessRust-1.0.0-Setup.exe");
        assert!(path.starts_with(std::env::temp_dir()));
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("DeepseekHarnessRust-1.0.0-Setup.exe")
        );
        // A name with directories cannot escape the update folder.
        let evil = setup_download_path("../../evil-Setup.exe");
        assert_eq!(
            evil.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("deepseek-harness-rust-update")
        );
    }

    #[test]
    fn format_bytes_scales() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }
}
