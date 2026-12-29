//! Plugin market page, following the official DeepSeek Harness logic.
//!
//! Truth sources, nothing simulated:
//! - Installed plugins: `$DSH_HOME/profiles/rust/package.json`
//!   (`dependencies` + `dsh.profile.bundles`).
//! - Market catalog: the dsh-market index JSON
//!   (`https://cdn.jsdelivr.net/npm/dsh-plugin-catalog/index.json`),
//!   fetched only when the market source is first opened.
//! - Compatibility: `engines.dsh` semver range vs the running harness
//!   version (prereleases included, like the official
//!   `semver.satisfies(..., { includePrerelease: true })`).
//!   Plugins with no compatible version are not listed.
//! - Install / remove: the real harness CLI
//!   (`dsh plugin --profile rust add|remove ...`) on a background thread,
//!   with its output streamed into the page log.

use eframe::egui;
use serde::Deserialize;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

const CATALOG_URL: &str = "https://cdn.jsdelivr.net/npm/dsh-plugin-catalog/index.json";
const PROFILE: &str = crate::profile::PROFILE;
const MARKET_PACKAGE: &str = "dshmarket";
const MAX_RENDERED: usize = 100;

#[derive(PartialEq, Clone, Copy)]
pub enum PluginAction {
    None,
    RestartBackend,
}

#[derive(PartialEq, Clone, Copy)]
enum Source {
    Installed,
    Market,
}

// ---------------------------------------------------------------------------
// Data model (slim; the raw catalog JSON is dropped after parsing)
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct InstalledEntry {
    name: String,
    spec: String,
    is_bundle: bool,
}

#[derive(Clone, Default)]
struct MarketVersion {
    version: String,
    source_type: String,
    source_url: String,
    commit: String,
    path: String,
    engines_dsh: String,
}

#[derive(Clone, Default)]
struct MarketPlugin {
    name: String,
    title: String,
    description: String,
    author: String,
    homepage: String,
    repository: String,
    category: String,
    github_stars: u64,
    versions: Vec<MarketVersion>,
    /// Precomputed lowercase haystack for search.
    search: String,
}

impl MarketPlugin {
    /// Index of the recommended version for `dsh_version`: highest
    /// compatible non-prerelease, else highest compatible prerelease.
    fn recommended(&self, dsh_version: &str) -> Option<usize> {
        let mut best_stable: Option<(usize, Version)> = None;
        let mut best_pre: Option<(usize, Version)> = None;
        for (i, v) in self.versions.iter().enumerate() {
            if !satisfies(dsh_version, &v.engines_dsh) {
                continue;
            }
            let Some(parsed) = Version::parse(&v.version) else {
                continue;
            };
            let slot = if parsed.pre.is_empty() {
                &mut best_stable
            } else {
                &mut best_pre
            };
            if slot.as_ref().map(|(_, cur)| parsed > *cur).unwrap_or(true) {
                *slot = Some((i, parsed));
            }
        }
        best_stable.or(best_pre).map(|(i, _)| i)
    }
}

/// Install spec handed to `dsh plugin --profile rust add <spec>`.
fn install_spec(plugin: &MarketPlugin, version: &MarketVersion) -> Option<String> {
    match version.source_type.as_str() {
        "npm" => Some(format!("{}@{}", plugin.name, version.version)),
        "git" => {
            let mut url = version.source_url.trim().to_owned();
            if url.is_empty() {
                return None;
            }
            if !url.ends_with(".git") {
                url.push_str(".git");
            }
            let mut spec = format!("git+{url}");
            if !version.commit.is_empty() {
                spec.push('#');
                spec.push_str(&version.commit);
            }
            let path = version.path.trim().trim_matches('/');
            if !path.is_empty() && path != "." {
                spec.push_str("&path:/");
                spec.push_str(path);
            }
            Some(spec)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Catalog JSON shapes
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(untagged)]
enum LocalizedText {
    Text(String),
    Map(std::collections::HashMap<String, String>),
    #[default]
    None,
}

impl LocalizedText {
    /// Prefer zh, then en, then any value.
    fn pick(&self) -> String {
        match self {
            LocalizedText::Text(s) => s.clone(),
            LocalizedText::Map(m) => m
                .get("zh")
                .or_else(|| m.get("zh-CN"))
                .or_else(|| m.get("zh-TW"))
                .or_else(|| m.get("en"))
                .or_else(|| m.values().next())
                .cloned()
                .unwrap_or_default(),
            LocalizedText::None => String::new(),
        }
    }
    fn all(&self) -> String {
        match self {
            LocalizedText::Text(s) => s.clone(),
            LocalizedText::Map(m) => m.values().cloned().collect::<Vec<_>>().join(" "),
            LocalizedText::None => String::new(),
        }
    }
}

#[derive(Deserialize, Default)]
struct RawCatalog {
    #[serde(default)]
    plugins: Vec<RawPlugin>,
}

#[derive(Deserialize, Default)]
struct RawPlugin {
    #[serde(default)]
    name: String,
    #[serde(default)]
    title: LocalizedText,
    #[serde(default)]
    description: LocalizedText,
    #[serde(default)]
    author: serde_json::Value,
    #[serde(default)]
    homepage: String,
    #[serde(default)]
    repository: RawRepository,
    #[serde(default)]
    metadata: RawMetadata,
    #[serde(default)]
    versions: Vec<RawVersion>,
}

#[derive(Deserialize, Default)]
struct RawRepository {
    #[serde(default)]
    url: String,
}

#[derive(Deserialize, Default)]
struct RawMetadata {
    #[serde(default)]
    category: String,
    #[serde(default, rename = "sortKeys")]
    sort_keys: RawSortKeys,
}

#[derive(Deserialize, Default)]
struct RawSortKeys {
    #[serde(default)]
    github_stars: u64,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)] // publish_timestamp kept for catalog-format completeness
struct RawVersion {
    #[serde(default)]
    version: String,
    #[serde(default, rename = "publishTimestamp")]
    publish_timestamp: i64,
    #[serde(default)]
    source: RawSource,
    #[serde(default)]
    engines: RawEngines,
}

#[derive(Deserialize, Default)]
struct RawSource {
    #[serde(default, rename = "type")]
    source_type: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    path: String,
}

#[derive(Deserialize, Default)]
struct RawEngines {
    #[serde(default)]
    dsh: String,
}

fn author_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(m) => m
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

fn fetch_catalog() -> Result<Vec<MarketPlugin>, String> {
    // native-tls (Schannel on Windows) must be selected explicitly;
    // ureq's default provider is rustls, which we don't compile in.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into();
    let mut response = agent
        .get(CATALOG_URL)
        .call()
        .map_err(|e| format!("抓取插件索引失敗：{e}"))?;
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("讀取插件索引失敗：{e}"))?;
    let raw: RawCatalog =
        serde_json::from_str(&text).map_err(|e| format!("解析插件索引失敗：{e}"))?;
    drop(text);
    let mut plugins: Vec<MarketPlugin> = raw
        .plugins
        .into_iter()
        .filter(|p| !p.name.is_empty())
        .map(|p| {
            let title = {
                let t = p.title.pick();
                if t.is_empty() {
                    p.name.clone()
                } else {
                    t
                }
            };
            let search = format!(
                "{} {} {} {}",
                p.name,
                p.title.all(),
                p.description.all(),
                p.metadata.category
            )
            .to_lowercase();
            MarketPlugin {
                name: p.name,
                title,
                description: p.description.pick(),
                author: author_string(&p.author),
                homepage: p.homepage,
                repository: p.repository.url,
                category: p.metadata.category,
                github_stars: p.metadata.sort_keys.github_stars,
                versions: p
                    .versions
                    .into_iter()
                    .map(|v| MarketVersion {
                        version: v.version,
                        source_type: v.source.source_type,
                        source_url: v.source.url,
                        commit: v.source.commit,
                        path: v.source.path,
                        engines_dsh: v.engines.dsh,
                    })
                    .collect(),
                search,
            }
        })
        .collect();
    plugins.sort_by(|a, b| b.github_stars.cmp(&a.github_stars));
    Ok(plugins)
}

// ---------------------------------------------------------------------------
// Installed plugins: profile package.json is the source of truth
// ---------------------------------------------------------------------------

fn dsh_home() -> PathBuf {
    if let Some(home) = std::env::var_os("DSH_HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.map(|h| PathBuf::from(h).join(".dsh"))
        .unwrap_or_else(|| PathBuf::from(".dsh"))
}

fn profile_package_json() -> PathBuf {
    dsh_home()
        .join("profiles")
        .join(PROFILE)
        .join("package.json")
}

fn read_installed() -> Result<Vec<InstalledEntry>, String> {
    let path = profile_package_json();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("讀取 {} 失敗：{e}", path.display())),
    };
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 {} 失敗：{e}", path.display()))?;
    let bundles: HashSet<String> = value["dsh"]["profile"]["bundles"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut entries: Vec<InstalledEntry> = Vec::new();
    if let Some(deps) = value["dependencies"].as_object() {
        for (name, spec) in deps {
            entries.push(InstalledEntry {
                name: name.clone(),
                spec: spec.as_str().unwrap_or_default().to_owned(),
                is_bundle: bundles.contains(name),
            });
        }
    }
    for bundle in &bundles {
        if !entries.iter().any(|e| &e.name == bundle) {
            entries.push(InstalledEntry {
                name: bundle.clone(),
                spec: String::new(),
                is_bundle: true,
            });
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Running the real harness CLI
// ---------------------------------------------------------------------------

fn backend_command(program: &Path) -> std::process::Command {
    let ext = program
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    #[allow(unused_mut)] // mut only used for CREATE_NO_WINDOW on Windows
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
    cmd
}

fn display_command(backend: &Path, args: &[String]) -> String {
    let mut parts = vec![backend.to_string_lossy().into_owned()];
    parts.extend(args.iter().map(|a| {
        if a.contains(char::is_whitespace) || a.contains('&') {
            format!("\"{a}\"")
        } else {
            a.clone()
        }
    }));
    parts.join(" ")
}

enum Event {
    Installed(Result<Vec<InstalledEntry>, String>),
    Catalog(Result<Vec<MarketPlugin>, String>),
    Log(String),
    CommandDone { label: String, success: bool },
}

/// Spawn `dsh plugin --profile rust <args...>`; stream output to the log.
fn run_plugin_command(
    backend: PathBuf,
    args: Vec<String>,
    label: String,
    tx: Sender<Event>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        let _ = tx.send(Event::Log(format!("$ {}", display_command(&backend, &args))));
        ctx.request_repaint();
        let spawned = backend_command(&backend)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                let _ = tx.send(Event::Log(format!("無法執行後端 CLI：{e}")));
                let _ = tx.send(Event::CommandDone {
                    label,
                    success: false,
                });
                ctx.request_repaint();
                return;
            }
        };
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(spawn_line_reader(stdout, tx.clone(), ctx.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(spawn_line_reader(stderr, tx.clone(), ctx.clone()));
        }
        let success = child.wait().map(|s| s.success()).unwrap_or(false);
        for reader in readers {
            let _ = reader.join();
        }
        let _ = tx.send(Event::CommandDone { label, success });
        ctx.request_repaint();
    });
}

fn spawn_line_reader<R: std::io::Read + Send + 'static>(
    reader: R,
    tx: Sender<Event>,
    ctx: egui::Context,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            match line {
                Ok(line) => {
                    let _ = tx.send(Event::Log(line));
                    ctx.request_repaint();
                }
                Err(_) => break,
            }
        }
    })
}

fn open_url(url: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

// ---------------------------------------------------------------------------
// Page state
// ---------------------------------------------------------------------------

struct ConfirmAction {
    title: String,
    command_display: String,
    args: Vec<String>,
    label: String,
}

pub struct PluginPage {
    source: Source,
    events: Receiver<Event>,
    tx: Sender<Event>,

    installed: Vec<InstalledEntry>,
    installed_names: HashSet<String>,
    installed_loading: bool,
    installed_loaded_once: bool,
    installed_error: Option<String>,

    catalog: Option<Vec<MarketPlugin>>,
    catalog_loading: bool,
    catalog_requested: bool,
    catalog_error: Option<String>,
    search: String,
    detail: Option<usize>,
    /// Cache: (query, dsh_version) -> (plugin idx, recommended version idx)
    filter_cache: Option<(String, String, Vec<(usize, usize)>)>,

    confirm: Option<ConfirmAction>,
    running: Option<String>,
    restart_needed: bool,
    log: Vec<String>,

    market_ensure_started: bool,
    market_status: String,
}

impl PluginPage {
    pub fn new() -> Self {
        let (tx, events) = channel();
        Self {
            source: Source::Installed,
            events,
            tx,
            installed: Vec::new(),
            installed_names: HashSet::new(),
            installed_loading: false,
            installed_loaded_once: false,
            installed_error: None,
            catalog: None,
            catalog_loading: false,
            catalog_requested: false,
            catalog_error: None,
            search: String::new(),
            detail: None,
            filter_cache: None,
            confirm: None,
            running: None,
            restart_needed: false,
            log: Vec::new(),
            market_ensure_started: false,
            market_status: String::new(),
        }
    }

    /// First call: if `dshmarket` is not in the rust profile, install it via
    /// the harness CLI in the background. Later calls are no-ops. If the
    /// backend path is not known yet, retry on a later call.
    pub fn ensure_market_installed(
        &mut self,
        backend: Option<&Path>,
        ctx: &egui::Context,
    ) {
        if self.market_ensure_started {
            return;
        }
        let Some(backend) = backend else {
            self.market_status = "尚未偵測到後端，無法檢查 dshmarket".to_owned();
            return;
        };
        self.market_ensure_started = true;
        let backend = backend.to_path_buf();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            match read_installed() {
                Ok(entries) if entries.iter().any(|e| e.name == MARKET_PACKAGE) => {
                    let _ = tx.send(Event::Log(
                        "dshmarket 已安裝在 rust profile".to_owned(),
                    ));
                    let _ = tx.send(Event::Installed(Ok(entries)));
                    ctx.request_repaint();
                }
                Ok(_) => {
                    let _ = tx.send(Event::Log(
                        "rust profile 尚未安裝 dshmarket，自動安裝中…".to_owned(),
                    ));
                    ctx.request_repaint();
                    run_plugin_command(
                        backend,
                        vec![
                            "plugin".to_owned(),
                            "--profile".to_owned(),
                            PROFILE.to_owned(),
                            "add".to_owned(),
                            MARKET_PACKAGE.to_owned(),
                        ],
                        format!("安裝 {MARKET_PACKAGE}"),
                        tx,
                        ctx,
                    );
                }
                Err(e) => {
                    let _ = tx.send(Event::Log(format!("檢查 dshmarket 失敗：{e}")));
                    ctx.request_repaint();
                }
            }
        });
    }

    fn refresh_installed(&mut self, ctx: &egui::Context) {
        if self.installed_loading {
            return;
        }
        self.installed_loading = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Event::Installed(read_installed()));
            ctx.request_repaint();
        });
    }

    fn load_catalog(&mut self, ctx: &egui::Context) {
        if self.catalog_requested {
            return;
        }
        self.catalog_requested = true;
        self.catalog_loading = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Event::Catalog(fetch_catalog()));
            ctx.request_repaint();
        });
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        let mut refresh_after_command = false;
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Installed(result) => {
                    self.installed_loading = false;
                    self.installed_loaded_once = true;
                    match result {
                        Ok(entries) => {
                            self.installed_names =
                                entries.iter().map(|e| e.name.clone()).collect();
                            self.installed = entries;
                            self.installed_error = None;
                        }
                        Err(e) => self.installed_error = Some(e),
                    }
                }
                Event::Catalog(result) => {
                    self.catalog_loading = false;
                    match result {
                        Ok(plugins) => {
                            self.log.push(format!(
                                "插件索引載入完成：{} 個插件",
                                plugins.len()
                            ));
                            self.catalog = Some(plugins);
                            self.filter_cache = None;
                            self.catalog_error = None;
                        }
                        Err(e) => {
                            self.catalog_error = Some(e);
                            self.catalog_requested = false; // allow retry
                        }
                    }
                }
                Event::Log(line) => {
                    self.log.push(line);
                    if self.log.len() > 300 {
                        self.log.drain(..100);
                    }
                }
                Event::CommandDone { label, success } => {
                    self.running = None;
                    if success {
                        self.log.push(format!("✓ {label} 完成"));
                        self.restart_needed = true;
                        refresh_after_command = true;
                    } else {
                        self.log.push(format!("✕ {label} 失敗，看上方輸出"));
                    }
                }
            }
        }
        if refresh_after_command {
            self.refresh_installed(ctx);
        }
    }
}

impl PluginPage {
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        backend: Option<&Path>,
        dsh_version: &str,
    ) -> PluginAction {
        self.poll_events(ctx);
        if !self.installed_loaded_once && !self.installed_loading {
            self.refresh_installed(ctx);
        }
        let mut action = PluginAction::None;

        // ---- source selector ----
        ui.horizontal(|ui| {
            ui.heading("插件");
            ui.add_space(12.0);
            if ui
                .selectable_label(self.source == Source::Installed, "已安裝")
                .clicked()
            {
                self.source = Source::Installed;
                self.detail = None;
            }
            if ui
                .selectable_label(self.source == Source::Market, "dsh-market")
                .clicked()
            {
                self.source = Source::Market;
                self.load_catalog(ctx);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.restart_needed
                    && ui.button("重新啟動後端套用").clicked()
                {
                    self.restart_needed = false;
                    action = PluginAction::RestartBackend;
                }
                if let Some(running) = &self.running {
                    ui.spinner();
                    ui.label(egui::RichText::new(running).small().weak());
                }
            });
        });

        if backend.is_none() {
            ui.label(
                egui::RichText::new(
                    "尚未偵測到 DeepSeek Harness 後端：可以瀏覽，但安裝/移除需要後端 CLI。",
                )
                .color(egui::Color32::from_rgb(230, 190, 90)),
            );
        }
        if !self.market_status.is_empty() {
            ui.label(egui::RichText::new(&self.market_status).small().weak());
        }
        ui.separator();

        // Reserve space for the log at the bottom.
        let log_height = if self.log.is_empty() { 0.0 } else { 150.0 };
        let body_height = (ui.available_height() - log_height).max(120.0);
        ui.allocate_ui(egui::vec2(ui.available_width(), body_height), |ui| {
            match self.source {
                Source::Installed => self.installed_ui(ui, ctx, backend),
                Source::Market => {
                    if let Some(idx) = self.detail {
                        self.detail_ui(ui, backend, dsh_version, idx);
                    } else {
                        self.market_ui(ui, ctx, backend, dsh_version);
                    }
                }
            }
        });

        if !self.log.is_empty() {
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height(140.0)
                .stick_to_bottom(true)
                .id_salt("plugin-log")
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.label(egui::RichText::new(line).small().monospace());
                    }
                });
        }

        // ---- confirm dialog ----
        if let Some(confirm) = &self.confirm {
            let mut decision: Option<bool> = None;
            egui::Window::new(&confirm.title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("將執行以下指令（真實的 harness CLI）：");
                    ui.label(
                        egui::RichText::new(&confirm.command_display)
                            .monospace()
                            .small(),
                    );
                    ui.label(
                        egui::RichText::new(
                            "插件是第三方程式碼，會以你的權限執行。",
                        )
                        .small()
                        .weak(),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("取消").clicked() {
                            decision = Some(false);
                        }
                        if ui.button("確認執行").clicked() {
                            decision = Some(true);
                        }
                    });
                });
            if let Some(go) = decision {
                let confirm = self.confirm.take().expect("confirm present");
                if go {
                    if let Some(backend) = backend {
                        self.running = Some(confirm.label.clone());
                        run_plugin_command(
                            backend.to_path_buf(),
                            confirm.args,
                            confirm.label,
                            self.tx.clone(),
                            ctx.clone(),
                        );
                    }
                }
            }
        }

        action
    }

    fn installed_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, backend: Option<&Path>) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "來源：{}",
                    profile_package_json().display()
                ))
                .small()
                .weak(),
            );
            if ui.button("重新整理").clicked() {
                self.refresh_installed(ctx);
            }
            if self.installed_loading {
                ui.spinner();
            }
        });
        if let Some(error) = &self.installed_error {
            ui.label(
                egui::RichText::new(error).color(egui::Color32::from_rgb(255, 130, 130)),
            );
        }
        if self.installed.is_empty() && !self.installed_loading {
            ui.label("rust profile 目前沒有已安裝的插件。");
        }
        let mut remove: Option<String> = None;
        egui::ScrollArea::vertical()
            .id_salt("installed-list")
            .show(ui, |ui| {
                for entry in &self.installed {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&entry.name).strong());
                        if entry.is_bundle {
                            ui.label(egui::RichText::new("[bundle]").small().weak());
                        }
                        if !entry.spec.is_empty() {
                            ui.label(egui::RichText::new(&entry.spec).small().weak());
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let enabled = backend.is_some() && self.running.is_none();
                                if ui
                                    .add_enabled(enabled, egui::Button::new("移除"))
                                    .clicked()
                                {
                                    remove = Some(entry.name.clone());
                                }
                            },
                        );
                    });
                    ui.separator();
                }
            });
        if let (Some(name), Some(backend)) = (remove, backend) {
            let args = vec![
                "plugin".to_owned(),
                "--profile".to_owned(),
                PROFILE.to_owned(),
                "remove".to_owned(),
                name.clone(),
            ];
            self.confirm = Some(ConfirmAction {
                title: format!("移除插件 {name}"),
                command_display: display_command(backend, &args),
                args,
                label: format!("移除 {name}"),
            });
        }
    }

    fn filtered(&mut self, dsh_version: &str) -> Vec<(usize, usize)> {
        let query = self.search.trim().to_lowercase();
        if let Some((cached_query, cached_version, result)) = &self.filter_cache {
            if *cached_query == query && cached_version == dsh_version {
                return result.clone();
            }
        }
        let mut result = Vec::new();
        if let Some(catalog) = &self.catalog {
            if !dsh_version.is_empty() {
                for (i, plugin) in catalog.iter().enumerate() {
                    if !query.is_empty() && !plugin.search.contains(&query) {
                        continue;
                    }
                    // Filter out plugins with no version compatible with the
                    // running harness, per the official logic.
                    if let Some(recommended) = plugin.recommended(dsh_version) {
                        result.push((i, recommended));
                    }
                }
            }
        }
        self.filter_cache = Some((query, dsh_version.to_owned(), result.clone()));
        result
    }

    fn market_ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        backend: Option<&Path>,
        dsh_version: &str,
    ) {
        if self.catalog_loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("抓取 dsh-market 插件索引中…");
            });
            return;
        }
        if let Some(error) = &self.catalog_error {
            ui.label(
                egui::RichText::new(error).color(egui::Color32::from_rgb(255, 130, 130)),
            );
            if ui.button("重試").clicked() {
                self.catalog_error = None;
                self.load_catalog(ctx);
            }
            return;
        }
        if self.catalog.is_none() {
            ui.label("尚未載入插件索引。");
            return;
        }
        if dsh_version.is_empty() {
            ui.label(
                egui::RichText::new(
                    "尚未取得 harness 版本，無法判斷插件相容性，因此不列出插件。",
                )
                .color(egui::Color32::from_rgb(230, 190, 90)),
            );
            return;
        }

        ui.horizontal(|ui| {
            ui.label("搜尋");
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("名稱 / 標題 / 描述")
                    .desired_width(320.0),
            );
            ui.label(
                egui::RichText::new(format!("相容於 dsh {dsh_version}"))
                    .small()
                    .weak(),
            );
        });

        let filtered = self.filtered(dsh_version);
        ui.label(
            egui::RichText::new(format!(
                "共 {} 個相容插件，顯示前 {} 個",
                filtered.len(),
                filtered.len().min(MAX_RENDERED)
            ))
            .small()
            .weak(),
        );

        let mut open_detail: Option<usize> = None;
        let mut install: Option<(usize, usize)> = None;
        let catalog = self.catalog.as_ref().expect("catalog loaded");
        egui::ScrollArea::vertical()
            .id_salt("market-list")
            .show(ui, |ui| {
                for &(plugin_idx, version_idx) in filtered.iter().take(MAX_RENDERED) {
                    let plugin = &catalog[plugin_idx];
                    let version = &plugin.versions[version_idx];
                    let installed = self.installed_names.contains(&plugin.name);
                    egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .corner_radius(10.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .link(egui::RichText::new(&plugin.title).strong())
                                    .clicked()
                                {
                                    open_detail = Some(plugin_idx);
                                }
                                if plugin.github_stars > 0 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "★ {}",
                                            plugin.github_stars
                                        ))
                                        .small()
                                        .weak(),
                                    );
                                }
                                if installed {
                                    ui.label(
                                        egui::RichText::new("已安裝")
                                            .small()
                                            .color(egui::Color32::from_rgb(90, 200, 120)),
                                    );
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let enabled = backend.is_some()
                                            && self.running.is_none()
                                            && install_spec(plugin, version).is_some();
                                        if ui
                                            .add_enabled(
                                                enabled,
                                                egui::Button::new(format!(
                                                    "安裝 {}",
                                                    version.version
                                                )),
                                            )
                                            .clicked()
                                        {
                                            install = Some((plugin_idx, version_idx));
                                        }
                                    },
                                );
                            });
                            ui.label(
                                egui::RichText::new(&plugin.name).small().weak(),
                            );
                            if !plugin.description.is_empty() {
                                let desc: String =
                                    plugin.description.chars().take(160).collect();
                                ui.label(desc);
                            }
                        });
                    ui.add_space(8.0);
                }
            });

        if let Some(idx) = open_detail {
            self.detail = Some(idx);
        }
        if let Some((plugin_idx, version_idx)) = install {
            self.confirm_install(backend, plugin_idx, version_idx);
        }
    }

    fn detail_ui(
        &mut self,
        ui: &mut egui::Ui,
        backend: Option<&Path>,
        dsh_version: &str,
        plugin_idx: usize,
    ) {
        if ui.button("← 返回列表").clicked() {
            self.detail = None;
            return;
        }
        let Some(catalog) = &self.catalog else {
            ui.label("索引尚未載入。");
            return;
        };
        let Some(plugin) = catalog.get(plugin_idx) else {
            self.detail = None;
            return;
        };
        let plugin = plugin.clone();
        let installed = self.installed_names.contains(&plugin.name);

        egui::ScrollArea::vertical()
            .id_salt("plugin-detail")
            .show(ui, |ui| {
                ui.heading(&plugin.title);
                ui.label(egui::RichText::new(&plugin.name).weak());
                if !plugin.author.is_empty() {
                    ui.label(format!("作者：{}", plugin.author));
                }
                if plugin.github_stars > 0 {
                    ui.label(format!("★ {}", plugin.github_stars));
                }
                if !plugin.category.is_empty() {
                    ui.label(format!("分類：{}", plugin.category));
                }
                if installed {
                    ui.label(
                        egui::RichText::new("已安裝在 rust profile")
                            .color(egui::Color32::from_rgb(90, 200, 120)),
                    );
                }
                ui.add_space(6.0);
                if !plugin.description.is_empty() {
                    ui.label(&plugin.description);
                }
                ui.add_space(6.0);
                if !plugin.homepage.is_empty()
                    && ui.link(format!("首頁：{}", plugin.homepage)).clicked()
                {
                    open_url(&plugin.homepage);
                }
                if !plugin.repository.is_empty()
                    && ui
                        .link(format!("Repository：{}", plugin.repository))
                        .clicked()
                {
                    open_url(&plugin.repository);
                }

                ui.add_space(12.0);
                ui.label(egui::RichText::new("版本").strong());
                let recommended = if dsh_version.is_empty() {
                    None
                } else {
                    plugin.recommended(dsh_version)
                };
                let mut install_version: Option<usize> = None;
                for (i, version) in plugin.versions.iter().enumerate() {
                    let compatible = !dsh_version.is_empty()
                        && satisfies(dsh_version, &version.engines_dsh);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&version.version).monospace());
                        if Some(i) == recommended {
                            ui.label(
                                egui::RichText::new("推薦")
                                    .small()
                                    .color(egui::Color32::from_rgb(90, 200, 120)),
                            );
                        }
                        if dsh_version.is_empty() {
                            ui.label(egui::RichText::new("相容性未知").small().weak());
                        } else if compatible {
                            ui.label(
                                egui::RichText::new("相容")
                                    .small()
                                    .color(egui::Color32::from_rgb(90, 200, 120)),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("不相容")
                                    .small()
                                    .color(egui::Color32::from_rgb(255, 130, 130)),
                            );
                        }
                        if !version.engines_dsh.is_empty() {
                            ui.label(
                                egui::RichText::new(format!(
                                    "engines.dsh: {}",
                                    version.engines_dsh
                                ))
                                .small()
                                .weak(),
                            );
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let enabled = compatible
                                    && backend.is_some()
                                    && self.running.is_none()
                                    && install_spec(&plugin, version).is_some();
                                if ui
                                    .add_enabled(enabled, egui::Button::new("安裝"))
                                    .clicked()
                                {
                                    install_version = Some(i);
                                }
                            },
                        );
                    });
                    ui.separator();
                }
                if let Some(version_idx) = install_version {
                    self.confirm_install(backend, plugin_idx, version_idx);
                }
            });
    }

    fn confirm_install(
        &mut self,
        backend: Option<&Path>,
        plugin_idx: usize,
        version_idx: usize,
    ) {
        let (Some(backend), Some(catalog)) = (backend, &self.catalog) else {
            return;
        };
        let Some(plugin) = catalog.get(plugin_idx) else {
            return;
        };
        let Some(version) = plugin.versions.get(version_idx) else {
            return;
        };
        let Some(spec) = install_spec(plugin, version) else {
            self.log.push(format!(
                "插件 {} {} 的來源類型 {} 不支援安裝",
                plugin.name, version.version, version.source_type
            ));
            return;
        };
        let args = vec![
            "plugin".to_owned(),
            "--profile".to_owned(),
            PROFILE.to_owned(),
            "add".to_owned(),
            spec.clone(),
        ];
        self.confirm = Some(ConfirmAction {
            title: format!("安裝 {} {}", plugin.name, version.version),
            command_display: display_command(backend, &args),
            args,
            label: format!("安裝 {} {}", plugin.name, version.version),
        });
    }
}

// ---------------------------------------------------------------------------
// Minimal semver: versions + ranges (>= <= > < = ^ ~ || AND, x wildcards,
// prereleases compared normally, matching includePrerelease: true)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<String>,
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v').trim_start_matches('=');
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, pre.split('+').next().unwrap_or_default()),
            None => (text.split('+').next().unwrap_or_default(), ""),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().unwrap_or("0").parse().ok()?;
        let patch = parts.next().unwrap_or("0").parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            pre: if pre.is_empty() {
                Vec::new()
            } else {
                pre.split('.').map(str::to_owned).collect()
            },
        })
    }

    fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: Vec::new(),
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let core = (self.major, self.minor, self.patch).cmp(&(
            other.major,
            other.minor,
            other.patch,
        ));
        if core != Ordering::Equal {
            return core;
        }
        // A release outranks any of its prereleases.
        match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                    let ord = match (a.parse::<u64>(), b.parse::<u64>()) {
                        (Ok(x), Ok(y)) => x.cmp(&y),
                        (Ok(_), Err(_)) => Ordering::Less, // numeric < alphanumeric
                        (Err(_), Ok(_)) => Ordering::Greater,
                        (Err(_), Err(_)) => a.cmp(b),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                self.pre.len().cmp(&other.pre.len())
            }
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One comparator expanded to (lower bound inclusive/exclusive, upper bound
/// exclusive) checks against `version`.
fn comparator_matches(version: &Version, comparator: &str) -> bool {
    let comparator = comparator.trim();
    if comparator.is_empty() || comparator == "*" || comparator.eq_ignore_ascii_case("x") {
        return true;
    }
    let (op, rest) = {
        let mut op = "";
        let mut rest = comparator;
        for candidate in [">=", "<=", ">", "<", "=", "^", "~"] {
            if let Some(stripped) = comparator.strip_prefix(candidate) {
                op = candidate;
                rest = stripped.trim();
                break;
            }
        }
        (op, rest)
    };

    // Split partial version into specified numeric components; x/* /missing
    // become wildcards.
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, pre),
        None => (rest, ""),
    };
    let raw_parts: Vec<&str> = core.split('.').collect();
    let mut nums: Vec<Option<u64>> = Vec::new();
    for part in &raw_parts {
        if *part == "x" || *part == "X" || *part == "*" {
            nums.push(None);
        } else if let Ok(n) = part.trim_start_matches('v').parse::<u64>() {
            nums.push(Some(n));
        } else {
            return false; // unparseable comparator never matches
        }
    }
    while nums.len() < 3 {
        nums.push(None);
    }
    let specified = nums.iter().take_while(|n| n.is_some()).count();
    if specified == 0 {
        return true; // "*", "x.x", ...
    }
    let base = Version {
        major: nums[0].unwrap_or(0),
        minor: nums[1].unwrap_or(0),
        patch: nums[2].unwrap_or(0),
        pre: if pre.is_empty() {
            Vec::new()
        } else {
            pre.split('.').map(str::to_owned).collect()
        },
    };
    // First version above the wildcard range, e.g. 0.2.x -> 0.3.0.
    let above = match specified {
        1 => Version::new(base.major + 1, 0, 0),
        2 => Version::new(base.major, base.minor + 1, 0),
        _ => base.clone(),
    };

    match op {
        "" | "=" => {
            if specified == 3 {
                version == &base
            } else {
                version >= &base && version < &above
            }
        }
        ">=" => version >= &base,
        ">" => {
            if specified == 3 {
                version > &base
            } else {
                version >= &above
            }
        }
        "<=" => {
            if specified == 3 {
                version <= &base
            } else {
                version < &above
            }
        }
        "<" => version < &base,
        "^" => {
            // Left-most non-zero component is the compatibility boundary.
            let upper = if base.major > 0 || specified == 1 {
                Version::new(base.major + 1, 0, 0)
            } else if base.minor > 0 || specified == 2 {
                Version::new(0, base.minor + 1, 0)
            } else {
                Version::new(0, 0, base.patch + 1)
            };
            version >= &base && version < &upper
        }
        "~" => {
            let upper = if specified == 1 {
                Version::new(base.major + 1, 0, 0)
            } else {
                Version::new(base.major, base.minor + 1, 0)
            };
            version >= &base && version < &upper
        }
        _ => false,
    }
}

/// Does `version` satisfy the semver `range`? Empty range means any.
pub fn satisfies(version: &str, range: &str) -> bool {
    let range = range.trim();
    if range.is_empty() {
        return true;
    }
    let Some(version) = Version::parse(version) else {
        return false;
    };
    range.split("||").any(|alternative| {
        let alternative = alternative.trim();
        if alternative.is_empty() {
            return true;
        }
        // Hyphen range: "1.2.3 - 2.3.4"
        if let Some((low, high)) = alternative.split_once(" - ") {
            return comparator_matches(&version, &format!(">={}", low.trim()))
                && comparator_matches(&version, &format!("<={}", high.trim()));
        }
        alternative
            .split_whitespace()
            .all(|comparator| comparator_matches(&version, comparator))
    })
}

#[cfg(test)]
mod tests {
    use super::{fetch_catalog, satisfies};

    /// Real dsh-market catalog: fetch + parse + compatibility filter.
    /// Run with: cargo test real_catalog -- --ignored
    #[test]
    #[ignore]
    fn real_catalog_parses_and_filters() {
        let plugins = fetch_catalog().expect("fetch dsh-market catalog");
        assert!(plugins.len() > 1000, "only {} plugins", plugins.len());
        let market = plugins
            .iter()
            .find(|p| p.name == "dshmarket")
            .expect("dshmarket in catalog");
        assert!(
            market.recommended("0.4.0-rc.1").is_some(),
            "dshmarket should be compatible with dsh 0.4.0-rc.1"
        );
        let compatible = plugins
            .iter()
            .filter(|p| p.recommended("0.4.0-rc.1").is_some())
            .count();
        assert!(compatible > 100, "only {compatible} compatible plugins");
    }

    #[test]
    fn common_ranges() {
        assert!(satisfies("0.4.0-rc.1", ">=0.1.0-rc.7"));
        assert!(!satisfies("0.4.0", "^0.2.0-rc.1"));
        assert!(satisfies("0.4.0-rc.1", "*"));
        assert!(satisfies("1.2.3", ""));
        assert!(satisfies("0.2.9", "0.2.x"));
        assert!(!satisfies("0.3.0", "0.2.x"));
        assert!(satisfies("0.2.0", "0.2.x"));
    }

    #[test]
    fn operators_and_alternatives() {
        assert!(satisfies("1.5.0", ">=1.0.0 <2.0.0"));
        assert!(!satisfies("2.0.0", ">=1.0.0 <2.0.0"));
        assert!(satisfies("3.0.0", "^1.0.0 || ^3.0.0"));
        assert!(!satisfies("2.0.0", "^1.0.0 || ^3.0.0"));
        assert!(satisfies("1.2.9", "~1.2.3"));
        assert!(!satisfies("1.3.0", "~1.2.3"));
        assert!(satisfies("1.9.0", "^1.2.3"));
        assert!(!satisfies("2.0.0", "^1.2.3"));
        assert!(satisfies("0.0.3", "^0.0.3"));
        assert!(!satisfies("0.0.4", "^0.0.3"));
        assert!(satisfies("1.5.0", "1.2.3 - 1.8.0"));
        assert!(!satisfies("1.9.0", "1.2.3 - 1.8.0"));
        assert!(satisfies("2.0.0", ">1.x"));
        assert!(satisfies("1.9.9", "<=1.x"));
        assert!(!satisfies("2.0.0", "<=1.x"));
    }

    #[test]
    fn prereleases() {
        assert!(satisfies("0.4.0-rc.1", ">=0.4.0-rc.1"));
        assert!(!satisfies("0.4.0-rc.1", ">=0.4.0"));
        assert!(satisfies("0.4.0", ">=0.4.0-rc.1"));
        assert!(satisfies("1.0.0-alpha.2", ">1.0.0-alpha.1"));
        assert!(satisfies("1.0.0-alpha.beta", ">1.0.0-alpha.1"));
        assert!(!satisfies("1.0.0-alpha", ">=1.0.0"));
    }
}
