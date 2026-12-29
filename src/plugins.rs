//! Plugin market page, following the official DeepSeek Harness logic.
//!
//! Truth sources, nothing simulated:
//! - Installed plugins: `$DSH_HOME/profiles/rust/package.json`
//!   (`dependencies` + `dsh.profile.bundles`).
//! - Market catalog: the dsh-market index JSON
//!   (`https://cdn.jsdelivr.net/npm/dsh-plugin-catalog/index.json`),
//!   streamed in batches when the market source is first opened, so
//!   plugins appear (and are searchable) while the rest downloads.
//! - Compatibility: `engines.dsh` semver range vs the running harness
//!   version (prereleases included, like the official
//!   `semver.satisfies(..., { includePrerelease: true })`).
//!   Plugins with no compatible version are not listed.
//! - Install / remove: the real harness CLI
//!   (`dsh plugin --profile rust add|remove ...`) on a background thread,
//!   with its output streamed into the page log.

use crate::ui_theme::{
    danger_text, glyph, hairline, icon_label_job, icon_text, open_url,
    paint_top_highlight, strong_text, success_text,
    warning_text,
    RADIUS_L, TEXT_CAPTION, TEXT_TITLE, TEXT_UI,
};
use eframe::egui;
use serde::Deserialize;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

const CATALOG_URL: &str = "https://cdn.jsdelivr.net/npm/dsh-plugin-catalog/index.json";
const PROFILE: &str = crate::profile::PROFILE;
const MARKET_PACKAGE: &str = "dshmarket";
/// Market list page size; "載入更多" grows the visible count by this much.
const PAGE_SIZE: usize = 50;
/// Plugins per batch sent from the catalog streaming thread to the UI.
const BATCH_SIZE: usize = 25;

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
    /// The installed package's own manifest declares `dsh.client`:
    /// it contributes UI to the official Web UI, so the sidebar lists
    /// it as a launchable plugin entry.
    has_client: bool,
    /// Human name from the manifest (dsh.client / displayName), or
    /// the package name when the manifest gives none.
    display_name: String,
}

/// One installed plugin with a client UI, for the sidebar section.
#[derive(Clone)]
pub struct ClientPlugin {
    pub name: String,
    pub display_name: String,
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

/// Convert one raw catalog entry to the slim UI model. `None` for
/// nameless entries, which cannot be installed or displayed usefully.
fn convert_plugin(p: RawPlugin) -> Option<MarketPlugin> {
    if p.name.is_empty() {
        return None;
    }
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
    Some(MarketPlugin {
        name: p.name,
        title,
        description: p.description.pick(),
        author: author_string(&p.author),
        homepage: p.homepage,
        repository: p.repository.url,
        category: p.metadata.category,
        github_stars: p.metadata.sort_keys.github_stars,
        // Versions are kept whole: the detail page lists them all and
        // install/compatibility need source + engines per version.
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
    })
}

// ---------------------------------------------------------------------------
// Incremental scanner for the catalog's top-level "plugins" array.
//
// The catalog is ~7.8MB / ~9400 plugins; instead of downloading and
// parsing it whole before showing anything, the body is streamed and
// each complete plugin object is cut out as soon as its closing brace
// arrives. Scanning happens on raw bytes, so chunk boundaries may fall
// anywhere — inside strings, escapes, or multi-byte UTF-8 — and only
// complete objects are handed to serde_json.
// ---------------------------------------------------------------------------

#[derive(PartialEq)]
enum ScanState {
    /// Looking for the top-level `"plugins"` key (other fields, nested
    /// objects included, may precede it).
    SeekKey,
    /// Saw `"plugins"` at depth 1; expecting `:`.
    AfterKey,
    /// Saw `"plugins":`; expecting `[`.
    AfterColon,
    /// Inside the plugins array, between elements.
    InArray,
    /// Inside one array element (object captured, others skipped).
    InElement,
    /// Skipping a primitive element (number/bool/null) to its terminator.
    SkipPrimitive,
    /// Closing `]` of the plugins array seen; the rest is ignored.
    Done,
}

struct CatalogScanner {
    state: ScanState,
    /// Structural `{}`/`[]` depth while seeking the key. The key only
    /// counts at depth 1, so a nested `"plugins"` is not mistaken for it.
    depth: i32,
    in_string: bool,
    escaped: bool,
    /// Content of the string being scanned while seeking, capped: only
    /// an exact `plugins` match matters, anything longer is overflow.
    string_buf: Vec<u8>,
    string_overflow: bool,
    /// Bytes of the plugin object currently being captured.
    object: Vec<u8>,
    object_depth: i32,
    capture: bool,
}

impl CatalogScanner {
    fn new() -> Self {
        Self {
            state: ScanState::SeekKey,
            depth: 0,
            in_string: false,
            escaped: false,
            string_buf: Vec::new(),
            string_overflow: false,
            object: Vec::new(),
            object_depth: 0,
            capture: false,
        }
    }

    /// The plugins array was found (streaming has begun).
    fn started(&self) -> bool {
        matches!(
            self.state,
            ScanState::InArray
                | ScanState::InElement
                | ScanState::SkipPrimitive
                | ScanState::Done
        )
    }

    /// The plugins array's closing `]` was seen.
    fn is_done(&self) -> bool {
        self.state == ScanState::Done
    }

    /// Feed one chunk; returns the JSON bytes of every plugin object
    /// completed by it, in catalog order.
    fn feed(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < chunk.len() {
            // step() returns false when the byte must be reprocessed in
            // the new state (only AfterKey/AfterColon fall back to
            // SeekKey, which always consumes, so this cannot spin).
            if self.step(chunk[i], &mut out) {
                i += 1;
            }
        }
        out
    }

    fn start_string(&mut self) {
        self.in_string = true;
        self.escaped = false;
        self.string_buf.clear();
        self.string_overflow = false;
    }

    /// Consume one byte inside a string; true when the string just ended.
    /// With `record`, plain content bytes are kept for the key match; an
    /// escape disqualifies the match (catalog keys are plain ASCII).
    fn string_step(&mut self, byte: u8, record: bool) -> bool {
        if self.escaped {
            self.escaped = false;
            self.string_overflow = true;
            return false;
        }
        match byte {
            b'\\' => {
                self.escaped = true;
                self.string_overflow = true;
                false
            }
            b'"' => {
                self.in_string = false;
                true
            }
            _ => {
                if record {
                    if self.string_buf.len() < 16 {
                        self.string_buf.push(byte);
                    } else {
                        self.string_overflow = true;
                    }
                }
                false
            }
        }
    }

    fn step(&mut self, byte: u8, out: &mut Vec<Vec<u8>>) -> bool {
        match self.state {
            ScanState::SeekKey => {
                if self.in_string {
                    if self.string_step(byte, true)
                        && self.depth == 1
                        && !self.string_overflow
                        && self.string_buf == b"plugins"
                    {
                        self.state = ScanState::AfterKey;
                    }
                } else {
                    match byte {
                        b'"' => self.start_string(),
                        b'{' | b'[' => self.depth += 1,
                        b'}' | b']' => self.depth -= 1,
                        _ => {}
                    }
                }
                true
            }
            ScanState::AfterKey => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => true,
                b':' => {
                    self.state = ScanState::AfterColon;
                    true
                }
                _ => {
                    self.state = ScanState::SeekKey;
                    false
                }
            },
            ScanState::AfterColon => match byte {
                b' ' | b'\t' | b'\r' | b'\n' => true,
                b'[' => {
                    self.state = ScanState::InArray;
                    true
                }
                _ => {
                    self.state = ScanState::SeekKey;
                    false
                }
            },
            ScanState::InArray => {
                match byte {
                    b' ' | b'\t' | b'\r' | b'\n' | b',' => {}
                    b']' => self.state = ScanState::Done,
                    b'{' => {
                        self.capture = true;
                        self.object_depth = 1;
                        self.object.clear();
                        self.object.push(byte);
                        self.state = ScanState::InElement;
                    }
                    b'[' => {
                        self.capture = false;
                        self.object_depth = 1;
                        self.state = ScanState::InElement;
                    }
                    b'"' => {
                        self.capture = false;
                        self.object_depth = 0;
                        self.start_string();
                        self.state = ScanState::InElement;
                    }
                    _ => self.state = ScanState::SkipPrimitive,
                }
                true
            }
            ScanState::InElement => {
                if self.capture {
                    self.object.push(byte);
                }
                if self.in_string {
                    if self.string_step(byte, false) && self.object_depth == 0 {
                        // A bare string element just ended.
                        self.state = ScanState::InArray;
                    }
                } else {
                    match byte {
                        b'"' => self.start_string(),
                        b'{' | b'[' => self.object_depth += 1,
                        b'}' | b']' => {
                            self.object_depth -= 1;
                            if self.object_depth == 0 {
                                if self.capture {
                                    out.push(std::mem::take(&mut self.object));
                                }
                                self.state = ScanState::InArray;
                            }
                        }
                        _ => {}
                    }
                }
                true
            }
            ScanState::SkipPrimitive => {
                match byte {
                    b',' => self.state = ScanState::InArray,
                    b']' => self.state = ScanState::Done,
                    _ => {}
                }
                true
            }
            ScanState::Done => true,
        }
    }
}

fn catalog_agent() -> ureq::Agent {
    // native-tls (Schannel on Windows) must be selected explicitly;
    // ureq's default provider is rustls, which we don't compile in.
    ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into()
}

/// Stream the catalog, handing converted plugins to `on_batch` in
/// batches (every `BATCH_SIZE` plugins, or when a chunk boundary finds
/// the last flush at least 50ms old) so the UI can show them while the
/// rest downloads. Plugins keep catalog order: streaming cannot sort
/// globally by stars, so no sorting is done (stars still display).
///
/// Returns `(delivered, skipped_malformed)`. On error, batches already
/// handed over stay valid; the caller keeps them and offers a retry.
fn fetch_catalog_streaming(
    on_batch: &mut dyn FnMut(Vec<MarketPlugin>),
) -> Result<(usize, usize), String> {
    let agent = catalog_agent();
    let mut response = agent
        .get(CATALOG_URL)
        .call()
        .map_err(|e| format!("抓取插件索引失敗：{e}"))?;
    let mut reader = response.body_mut().as_reader();
    let mut scanner = CatalogScanner::new();
    let mut batch: Vec<MarketPlugin> = Vec::with_capacity(BATCH_SIZE);
    let mut total = 0usize;
    let mut skipped = 0usize;
    let mut last_flush = Instant::now();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                if !batch.is_empty() {
                    on_batch(std::mem::take(&mut batch));
                }
                return Err(format!("讀取插件索引失敗：{e}"));
            }
        };
        if n == 0 {
            break;
        }
        for object in scanner.feed(&buf[..n]) {
            match serde_json::from_slice::<RawPlugin>(&object) {
                Ok(raw) => {
                    if let Some(plugin) = convert_plugin(raw) {
                        batch.push(plugin);
                        total += 1;
                    }
                }
                // One malformed entry must not kill the whole catalog.
                Err(_) => skipped += 1,
            }
            if batch.len() >= BATCH_SIZE {
                on_batch(std::mem::take(&mut batch));
                last_flush = Instant::now();
            }
        }
        if !batch.is_empty() && last_flush.elapsed() >= Duration::from_millis(50) {
            on_batch(std::mem::take(&mut batch));
            last_flush = Instant::now();
        }
    }
    if !batch.is_empty() {
        on_batch(batch);
    }
    if !scanner.started() {
        return Err("解析插件索引失敗：找不到 plugins 陣列".to_owned());
    }
    if !scanner.is_done() {
        return Err(format!("插件索引傳輸中斷（已載入 {total} 個插件）"));
    }
    Ok((total, skipped))
}

/// Background-thread entry: stream batches to the UI, then Done/Error.
fn stream_catalog(tx: Sender<Event>, ctx: egui::Context) {
    let result = fetch_catalog_streaming(&mut |batch| {
        let _ = tx.send(Event::CatalogBatch(batch));
        ctx.request_repaint();
    });
    match result {
        Ok((total, skipped)) => {
            if skipped > 0 {
                let _ = tx.send(Event::Log(format!(
                    "插件索引有 {skipped} 個條目解析失敗，已略過"
                )));
            }
            let _ = tx.send(Event::CatalogDone(total));
        }
        Err(e) => {
            let _ = tx.send(Event::CatalogError(e));
        }
    }
    ctx.request_repaint();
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

/// `dsh.client` in a package manifest -> Some(display name if the
/// manifest gives one). `dsh.client: false`/absent -> None.
fn manifest_client(manifest: &serde_json::Value) -> Option<Option<String>> {
    let client = &manifest["dsh"]["client"];
    if client.is_null() || client.as_bool() == Some(false) {
        return None;
    }
    let display = [
        client["displayName"].as_str(),
        client["title"].as_str(),
        client["name"].as_str(),
        manifest["displayName"].as_str(),
    ]
    .into_iter()
    .flatten()
    .find(|n| !n.trim().is_empty())
    .map(str::to_owned);
    Some(display)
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
                ..Default::default()
            });
        }
    }
    for bundle in &bundles {
        if !entries.iter().any(|e| &e.name == bundle) {
            entries.push(InstalledEntry {
                name: bundle.clone(),
                spec: String::new(),
                is_bundle: true,
                ..Default::default()
            });
        }
    }
    // Manifest scan: a plugin with `dsh.client` in its own
    // package.json (profile node_modules) renders UI in the official
    // Web UI. Missing/unreadable manifests simply mean "no client
    // entry" (bundles may resolve from the harness install itself).
    let modules = crate::profile::profile_dir().join("node_modules");
    for entry in &mut entries {
        entry.display_name = entry.name.clone();
        let manifest_path = modules.join(&entry.name).join("package.json");
        let Ok(text) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(display) = manifest_client(&manifest) {
            entry.has_client = true;
            if let Some(display) = display {
                entry.display_name = display;
            }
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
    /// One streamed batch of catalog plugins (appended; indices stable).
    CatalogBatch(Vec<MarketPlugin>),
    /// Catalog stream finished; total plugins delivered.
    CatalogDone(usize),
    /// Catalog stream failed; already-delivered batches stay loaded.
    CatalogError(String),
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


// ---------------------------------------------------------------------------
// Page state
// ---------------------------------------------------------------------------

struct ConfirmAction {
    title: String,
    command_display: String,
    args: Vec<String>,
    label: String,
}

/// Incremental search/compatibility filter over the catalog. While the
/// catalog streams in, only newly appended plugins are processed
/// (`processed` = catalog length already covered); a query/version
/// change or a catalog reset (processed > len) recomputes from scratch.
struct FilterCache {
    query: String,
    version: String,
    processed: usize,
    /// (plugin idx, recommended version idx) pairs, catalog order.
    result: Vec<(usize, usize)>,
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

    /// Streamed catalog, appended batch by batch; indices never move,
    /// so an open detail page stays valid while loading continues.
    catalog: Vec<MarketPlugin>,
    catalog_loading: bool,
    catalog_requested: bool,
    catalog_error: Option<String>,
    search: String,
    detail: Option<usize>,
    /// How many filtered plugins the market list currently shows.
    visible_count: usize,
    filter_cache: Option<FilterCache>,

    confirm: Option<ConfirmAction>,
    running: Option<String>,
    restart_needed: bool,
    log: Vec<String>,

    market_ensure_started: bool,
    market_status: String,
    /// Last installed-list refresh; the sidebar polls this page so
    /// plugin entries stay current without reading files per frame.
    last_installed_refresh: Instant,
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
            catalog: Vec::new(),
            catalog_loading: false,
            catalog_requested: false,
            catalog_error: None,
            search: String::new(),
            detail: None,
            visible_count: PAGE_SIZE,
            filter_cache: None,
            confirm: None,
            running: None,
            restart_needed: false,
            log: Vec::new(),
            market_ensure_started: false,
            market_status: String::new(),
            last_installed_refresh: Instant::now(),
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
        self.last_installed_refresh = Instant::now();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Event::Installed(read_installed()));
            ctx.request_repaint();
        });
    }

    /// Cheap per-frame poll for the sidebar: drain events, load the
    /// installed list once, then re-read it at most every 30 s (and
    /// immediately after an install/remove command finishes, via
    /// poll_events). File IO stays on the refresh worker thread.
    pub fn poll(&mut self, ctx: &egui::Context) {
        self.poll_events(ctx);
        if !self.installed_loaded_once && !self.installed_loading {
            self.refresh_installed(ctx);
        } else if self.last_installed_refresh.elapsed() >= Duration::from_secs(30) {
            self.refresh_installed(ctx);
        }
    }

    /// Installed plugins that declare a client UI (`dsh.client`),
    /// in installed-list order. The sidebar renders these; clicking
    /// one opens the official Web UI, where the plugin's interface
    /// actually renders (this app embeds no webview).
    pub fn client_plugins(&self) -> Vec<ClientPlugin> {
        self.installed
            .iter()
            .filter(|e| e.has_client)
            .map(|e| ClientPlugin {
                name: e.name.clone(),
                display_name: e.display_name.clone(),
            })
            .collect()
    }

    /// Start streaming the catalog from scratch (any partial catalog
    /// from a failed attempt is discarded first). No-op while a load is
    /// running or after one completed; after an error
    /// `catalog_requested` is cleared, so this doubles as the retry.
    fn load_catalog(&mut self, ctx: &egui::Context) {
        if self.catalog_requested || self.catalog_loading {
            return;
        }
        self.catalog_requested = true;
        self.catalog_loading = true;
        self.catalog_error = None;
        self.catalog.clear();
        self.detail = None;
        self.filter_cache = None;
        self.visible_count = PAGE_SIZE;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || stream_catalog(tx, ctx));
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
                Event::CatalogBatch(batch) => {
                    self.catalog.extend(batch);
                }
                Event::CatalogDone(total) => {
                    self.catalog_loading = false;
                    self.catalog_error = None;
                    self.log
                        .push(format!("插件索引載入完成：{total} 個插件"));
                }
                Event::CatalogError(e) => {
                    self.catalog_loading = false;
                    self.catalog_error = Some(e);
                    // Allow retry; already-loaded plugins stay visible
                    // until the retry clears them and refetches.
                    self.catalog_requested = false;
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
                        self.log.push(format!("[完成] {label}"));
                        self.restart_needed = true;
                        refresh_after_command = true;
                    } else {
                        self.log.push(format!("[失敗] {label}，看上方輸出"));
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
            ui.label(strong_text("插件").size(TEXT_TITLE));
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
                    ui.label(egui::RichText::new(running).size(TEXT_CAPTION).weak());
                }
            });
        });

        if backend.is_none() {
            ui.label(
                egui::RichText::new(
                    "尚未偵測到 DeepSeek Harness 後端：可以瀏覽，但安裝/移除需要後端 CLI。",
                )
                .color(warning_text(ui.visuals().dark_mode)),
            );
        }
        if !self.market_status.is_empty() {
            ui.label(egui::RichText::new(&self.market_status).size(TEXT_CAPTION).weak());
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
                        ui.label(egui::RichText::new(line).size(TEXT_CAPTION).monospace());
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
                            .size(TEXT_CAPTION),
                    );
                    ui.label(
                        egui::RichText::new(
                            "插件是第三方程式碼，會以你的權限執行。",
                        )
                        .size(TEXT_CAPTION)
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
                .size(TEXT_CAPTION)
                .weak(),
            );
            if ui
                .button(icon_label_job(
                    glyph::REFRESH,
                    "↻",
                    "重新整理",
                    TEXT_UI,
                    ui.visuals().text_color(),
                ))
                .clicked()
            {
                self.refresh_installed(ctx);
            }
            if self.installed_loading {
                ui.spinner();
            }
        });
        if let Some(error) = &self.installed_error {
            ui.label(
                egui::RichText::new(error).color(danger_text(ui.visuals().dark_mode)),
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
                        ui.label(strong_text(entry.name.clone()).size(TEXT_UI));
                        if entry.has_client {
                            ui.label(icon_text(glyph::PUZZLE, "插"))
                                .on_hover_text("有介面（dsh.client），在官方 Web UI 渲染");
                        }
                        if entry.is_bundle {
                            ui.label(egui::RichText::new("[bundle]").size(TEXT_CAPTION).weak());
                        }
                        if !entry.spec.is_empty() {
                            ui.label(egui::RichText::new(&entry.spec).size(TEXT_CAPTION).weak());
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let enabled = backend.is_some() && self.running.is_none();
                                if ui
                                    .add_enabled(
                                        enabled,
                                        egui::Button::new(icon_label_job(
                                            glyph::DELETE,
                                            "刪",
                                            "移除",
                                            TEXT_UI,
                                            ui.visuals().text_color(),
                                        )),
                                    )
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

    /// Plugins matching the search text with a version compatible with
    /// `dsh_version`, in catalog order. Incremental: while streaming,
    /// only plugins appended since the last call are examined, so the
    /// result grows with the catalog without rescanning it per batch.
    fn filtered(&mut self, dsh_version: &str) -> Vec<(usize, usize)> {
        let query = self.search.trim().to_lowercase();
        let cache = self.filter_cache.get_or_insert_with(|| FilterCache {
            query: query.clone(),
            version: dsh_version.to_owned(),
            processed: 0,
            result: Vec::new(),
        });
        if cache.query != query
            || cache.version != dsh_version
            || cache.processed > self.catalog.len()
        {
            cache.query = query.clone();
            cache.version = dsh_version.to_owned();
            cache.processed = 0;
            cache.result.clear();
        }
        if !dsh_version.is_empty() {
            for i in cache.processed..self.catalog.len() {
                let plugin = &self.catalog[i];
                if !query.is_empty() && !plugin.search.contains(&query) {
                    continue;
                }
                // Filter out plugins with no version compatible with the
                // running harness, per the official logic.
                if let Some(recommended) = plugin.recommended(dsh_version) {
                    cache.result.push((i, recommended));
                }
            }
            cache.processed = self.catalog.len();
        }
        cache.result.clone()
    }

    fn market_ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        backend: Option<&Path>,
        dsh_version: &str,
    ) {
        // Loading and error states are banners, not blockers: whatever
        // has streamed in so far stays searchable below them.
        if self.catalog_loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!(
                    "抓取 dsh-market 插件索引中…已載入 {} 個插件",
                    self.catalog.len()
                ));
            });
        }
        if let Some(error) = self.catalog_error.clone() {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&error)
                        .color(danger_text(ui.visuals().dark_mode)),
                );
                if ui.button("重試").clicked() {
                    // Clears the partial catalog and refetches.
                    self.load_catalog(ctx);
                }
            });
            if !self.catalog.is_empty() {
                ui.label(
                    egui::RichText::new(format!(
                        "以下為中斷前已載入的 {} 個插件",
                        self.catalog.len()
                    ))
                    .size(TEXT_CAPTION)
                    .weak(),
                );
            }
        }
        if !self.catalog_requested
            && !self.catalog_loading
            && self.catalog.is_empty()
            && self.catalog_error.is_none()
        {
            ui.label("尚未載入插件索引。");
            if ui.button("載入插件索引").clicked() {
                self.load_catalog(ctx);
            }
            return;
        }

        let mut search_changed = false;
        ui.horizontal(|ui| {
            ui.label(icon_text(glyph::SEARCH, "搜"));
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("名稱 / 標題 / 描述")
                        .desired_width(320.0),
                )
                .changed()
            {
                search_changed = true;
            }
            if !dsh_version.is_empty() {
                ui.label(
                    egui::RichText::new(format!("相容於 dsh {dsh_version}"))
                        .size(TEXT_CAPTION)
                        .weak(),
                );
            }
        });
        if search_changed {
            self.visible_count = PAGE_SIZE;
        }
        if dsh_version.is_empty() {
            ui.label(
                egui::RichText::new(
                    "尚未取得 harness 版本，無法判斷插件相容性，因此不列出插件。",
                )
                .color(warning_text(ui.visuals().dark_mode)),
            );
            return;
        }

        let filtered = self.filtered(dsh_version);
        let visible_count = self.visible_count;
        ui.label(
            egui::RichText::new(if self.catalog_loading {
                format!(
                    "已載入 {} 個插件，其中 {} 個相容，顯示前 {} 個（載入中，結果會增加）",
                    self.catalog.len(),
                    filtered.len(),
                    filtered.len().min(visible_count)
                )
            } else {
                format!(
                    "共 {} 個相容插件，顯示前 {} 個",
                    filtered.len(),
                    filtered.len().min(visible_count)
                )
            })
            .size(TEXT_CAPTION)
            .weak(),
        );

        let mut open_detail: Option<usize> = None;
        let mut install: Option<(usize, usize)> = None;
        let mut load_more = false;
        let filtered_len = filtered.len();
        let catalog = &self.catalog;
        egui::ScrollArea::vertical()
            .id_salt("market-list")
            .show(ui, |ui| {
                for &(plugin_idx, version_idx) in filtered.iter().take(visible_count) {
                    let plugin = &catalog[plugin_idx];
                    let version = &plugin.versions[version_idx];
                    let installed = self.installed_names.contains(&plugin.name);
                    let card = egui::Frame::new()
                        .fill(ui.visuals().faint_bg_color)
                        .corner_radius(RADIUS_L)
                        .stroke(egui::Stroke::new(
                            1.0,
                            hairline(ui.visuals().dark_mode),
                        ))
                        .inner_margin(12.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .link(strong_text(plugin.title.clone()).size(TEXT_UI))
                                    .clicked()
                                {
                                    open_detail = Some(plugin_idx);
                                }
                                if plugin.github_stars > 0 {
                                    ui.label(icon_label_job(
                                        glyph::FAVORITE_STAR,
                                        "星",
                                        &plugin.github_stars.to_string(),
                                        TEXT_CAPTION,
                                        ui.visuals().weak_text_color(),
                                    ));
                                }
                                if installed {
                                    ui.label(icon_label_job(
                                        glyph::CHECK,
                                        "✓",
                                        "已安裝",
                                        TEXT_CAPTION,
                                        success_text(ui.visuals().dark_mode),
                                    ));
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
                                egui::RichText::new(&plugin.name).size(TEXT_CAPTION).weak(),
                            );
                            if !plugin.description.is_empty() {
                                let desc: String =
                                    plugin.description.chars().take(160).collect();
                                ui.label(desc);
                            }
                        });
                    paint_top_highlight(
                        ui.painter(),
                        card.response.rect,
                        RADIUS_L,
                        ui.visuals().dark_mode,
                    );
                    ui.add_space(8.0);
                }
                if filtered_len > visible_count
                    && ui
                        .button(format!(
                            "載入更多（還有 {} 個）",
                            filtered_len - visible_count
                        ))
                        .clicked()
                {
                    load_more = true;
                }
            });

        if load_more {
            self.visible_count += PAGE_SIZE;
        }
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
        if ui
            .button(icon_label_job(
                glyph::BACK,
                "←",
                "返回列表",
                TEXT_UI,
                ui.visuals().text_color(),
            ))
            .clicked()
        {
            self.detail = None;
            return;
        }
        let Some(plugin) = self.catalog.get(plugin_idx) else {
            self.detail = None;
            return;
        };
        let plugin = plugin.clone();
        let installed = self.installed_names.contains(&plugin.name);

        egui::ScrollArea::vertical()
            .id_salt("plugin-detail")
            .show(ui, |ui| {
                ui.label(strong_text(plugin.title.clone()).size(TEXT_TITLE));
                ui.label(egui::RichText::new(&plugin.name).size(TEXT_CAPTION).color(crate::ui_theme::text_tertiary(ui.visuals().dark_mode)));
                if !plugin.author.is_empty() {
                    ui.label(format!("作者：{}", plugin.author));
                }
                if plugin.github_stars > 0 {
                    ui.label(icon_label_job(
                    glyph::FAVORITE_STAR,
                    "星",
                    &plugin.github_stars.to_string(),
                    TEXT_UI,
                    ui.visuals().text_color(),
                ));
                }
                if !plugin.category.is_empty() {
                    ui.label(format!("分類：{}", plugin.category));
                }
                if installed {
                    ui.label(
                        egui::RichText::new("已安裝在 rust profile")
                            .color(success_text(ui.visuals().dark_mode)),
                    );
                }
                ui.add_space(8.0);
                if !plugin.description.is_empty() {
                    ui.label(&plugin.description);
                }
                ui.add_space(8.0);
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
                ui.label(strong_text("版本").size(TEXT_UI));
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
                                    .size(TEXT_CAPTION)
                                    .color(success_text(ui.visuals().dark_mode)),
                            );
                        }
                        if dsh_version.is_empty() {
                            ui.label(egui::RichText::new("相容性未知").size(TEXT_CAPTION).weak());
                        } else if compatible {
                            ui.label(
                                egui::RichText::new("相容")
                                    .size(TEXT_CAPTION)
                                    .color(success_text(ui.visuals().dark_mode)),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("不相容")
                                    .size(TEXT_CAPTION)
                                    .color(danger_text(ui.visuals().dark_mode)),
                            );
                        }
                        if !version.engines_dsh.is_empty() {
                            ui.label(
                                egui::RichText::new(format!(
                                    "engines.dsh: {}",
                                    version.engines_dsh
                                ))
                                .size(TEXT_CAPTION)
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
        let Some(backend) = backend else {
            return;
        };
        let Some(plugin) = self.catalog.get(plugin_idx) else {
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
    use super::{
        convert_plugin, fetch_catalog_streaming, manifest_client, satisfies,
        CatalogScanner, RawPlugin,
    };

    /// Real dsh-market catalog: streamed fetch + parse + compatibility
    /// filter. Run with: cargo test real_catalog -- --ignored
    #[test]
    #[ignore]
    fn real_catalog_parses_and_filters() {
        let mut plugins = Vec::new();
        let (total, _skipped) = fetch_catalog_streaming(&mut |batch| {
            plugins.extend(batch);
        })
        .expect("stream dsh-market catalog");
        assert_eq!(total, plugins.len());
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

    /// Fake catalog exercising the scanner's hard cases: a decoy
    /// `"plugins"` inside a string value and nested in another field
    /// before the real array, braces/brackets and escaped quotes inside
    /// strings, non-object array elements, and Chinese text (multi-byte
    /// UTF-8 split across chunk boundaries by the 1-byte feeding below).
    const FAKE_CATALOG: &str = r##"{"generatedAt":"2026-01-01","note":"\"plugins\": [{\"name\":\"decoy\"}]","meta":{"plugins":[{"name":"nested-decoy"}]},"count":3,"plugins":[{"name":"alpha","title":{"zh":"甲插件 {[]} \"引號\" \\ 反斜線"},"description":"括號 } ] [ { 與跳脫 \" 還有中文測試","metadata":{"category":"工具","sortKeys":{"github_stars":42}},"versions":[{"version":"1.0.0","source":{"type":"npm"},"engines":{"dsh":">=0.1.0"}}]},"junk",42,true,{"name":"beta","description":"中文跨邊界測試","versions":[]},{"name":"gamma","nested":{"a":[1,{"b":"}]"}]},"versions":[]}],"tail":true}"##;

    fn scan_in_chunks(json: &str, sizes: &[usize]) -> (Vec<Vec<u8>>, CatalogScanner) {
        let mut scanner = CatalogScanner::new();
        let bytes = json.as_bytes();
        let mut out = Vec::new();
        let (mut i, mut s) = (0, 0);
        while i < bytes.len() {
            let n = sizes[s % sizes.len()].min(bytes.len() - i);
            out.extend(scanner.feed(&bytes[i..i + n]));
            i += n;
            s += 1;
        }
        (out, scanner)
    }

    #[test]
    fn scanner_extracts_plugins_in_any_chunking() {
        // Whole input, 1-byte chunks (splits every escape and every
        // multi-byte UTF-8 sequence), and irregular chunk sizes.
        for sizes in [&[usize::MAX][..], &[1][..], &[3, 7, 1, 64, 2, 13, 5][..]] {
            let (objects, scanner) = scan_in_chunks(FAKE_CATALOG, sizes);
            assert!(scanner.started() && scanner.is_done());
            assert_eq!(objects.len(), 3, "chunk sizes {sizes:?}");
            let names: Vec<String> = objects
                .iter()
                .map(|o| {
                    serde_json::from_slice::<RawPlugin>(o)
                        .expect("extracted object parses")
                        .name
                })
                .collect();
            assert_eq!(names, ["alpha", "beta", "gamma"]);
            // Content survives intact through conversion.
            let alpha = convert_plugin(
                serde_json::from_slice::<RawPlugin>(&objects[0]).unwrap(),
            )
            .expect("alpha converts");
            assert!(alpha.title.contains("甲插件"), "title: {}", alpha.title);
            assert!(alpha.description.contains("中文測試"));
            assert_eq!(alpha.github_stars, 42);
            assert_eq!(alpha.versions.len(), 1);
            assert!(alpha.search.contains("甲插件"));
        }
    }

    #[test]
    fn scanner_handles_empty_and_truncated() {
        let (objects, scanner) = scan_in_chunks(r#"{"plugins":[]}"#, &[1]);
        assert!(objects.is_empty() && scanner.is_done());

        // Truncated mid-object: nothing emitted for the partial plugin,
        // started but not done (the caller reports the interruption and
        // keeps whatever completed before it).
        let (objects, scanner) =
            scan_in_chunks(r#"{"plugins":[{"name":"x"},{"name":"y""#, &[4]);
        assert_eq!(objects.len(), 1);
        assert!(scanner.started() && !scanner.is_done());

        // No plugins array at all.
        let (objects, scanner) = scan_in_chunks(r#"{"other":[1,2]}"#, &[2]);
        assert!(objects.is_empty() && !scanner.started());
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
    #[test]
    fn manifest_client_detection() {
        // Object form with a display name.
        assert_eq!(
            manifest_client(&serde_json::json!({
                "name": "dshmarket",
                "dsh": {"client": {"displayName": "插件市場"}}
            })),
            Some(Some("插件市場".to_owned()))
        );
        // Boolean true: client UI, no display name given.
        assert_eq!(
            manifest_client(&serde_json::json!({"dsh": {"client": true}})),
            Some(None)
        );
        // Absent / false: no sidebar entry.
        assert_eq!(manifest_client(&serde_json::json!({"name": "x"})), None);
        assert_eq!(
            manifest_client(&serde_json::json!({"dsh": {"client": false}})),
            None
        );
    }
}
