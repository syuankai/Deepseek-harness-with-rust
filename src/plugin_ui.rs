//! Plugin custom-UI page.
//!
//! The official DeepSeek Harness Web Client owns plugin UI rendering: a
//! plugin registers React components into slots, and only that client can
//! render them faithfully. This page therefore does two real things and
//! simulates neither:
//!
//! 1. It scans the `rust` profile on disk (`package.json` dependencies plus
//!    each installed package's own `package.json`) and reports which
//!    plugins declare a custom client UI via a `dsh.client` field.
//! 2. Opening a plugin spawns this same executable in `--plugin-ui` mode,
//!    which loads the backend's official Web UI URL in a separate WebView2
//!    window (Windows). The main window stays native egui; closing the
//!    WebView window releases that child process and its WebView2 memory.

use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

const PROFILE: &str = "rust";

#[derive(Clone, Default)]
struct PluginUiEntry {
    name: String,
    /// Version from the installed package manifest, when readable.
    version: Option<String>,
    /// Dependency spec recorded in the profile, shown as a fallback.
    spec: String,
    description: Option<String>,
    has_client: bool,
    /// Set when this package's manifest could not be read or parsed. Such a
    /// plugin is *not* reported as having no UI; its state is unknown.
    error: Option<String>,
}

struct ScanResult {
    profile_dir: PathBuf,
    entries: Vec<PluginUiEntry>,
    error: Option<String>,
}

enum PageEvent {
    Scan(ScanResult),
    Spawned(Result<String, String>),
}

pub struct PluginUiPage {
    tx: Sender<PageEvent>,
    rx: Receiver<PageEvent>,
    entries: Vec<PluginUiEntry>,
    profile_dir: Option<PathBuf>,
    loading: bool,
    loaded_once: bool,
    scan_error: Option<String>,
    spawn_status: Option<Result<String, String>>,
}

impl PluginUiPage {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        Self {
            tx,
            rx,
            entries: Vec::new(),
            profile_dir: None,
            loading: false,
            loaded_once: false,
            scan_error: None,
            spawn_status: None,
        }
    }

    /// `web_url`: official Web UI URL printed by the backend (with token),
    /// or `None` while the backend Web UI is not ready yet.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        web_url: Option<&str>,
    ) {
        self.poll_events();
        if !self.loaded_once && !self.loading {
            self.refresh(ctx);
        }

        let web_url = web_url.map(str::trim).filter(|url| !url.is_empty());
        let mut open: Option<(String, bool)> = None;

        ui.heading("插件界面");
        ui.label(
            egui::RichText::new(
                "插件界面由官方 Web Client 依 slot 系統渲染（插件註冊的 React 元件），\
                 會在獨立的 WebView2 視窗中載入官方界面；關閉該視窗即釋放它占用的資源，\
                 主程式本身仍是原生介面。插件頁面在官方界面中的位置依插件註冊的 slot 而定\
                 （設定頁、插件頁、側邊欄等），開啟後請在官方界面內前往。",
            )
            .small()
            .weak(),
        );
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            let enabled = web_url.is_some();
            if ui
                .add_enabled(enabled, egui::Button::new("開啟官方界面（全螢幕）"))
                .clicked()
            {
                open = Some(("DeepSeek Harness 官方界面".to_owned(), true));
            }
            if ui
                .add_enabled(enabled, egui::Button::new("開啟官方界面（小視窗）"))
                .clicked()
            {
                open = Some(("DeepSeek Harness 官方界面".to_owned(), false));
            }
            if ui
                .add_enabled(!self.loading, egui::Button::new("重新整理"))
                .clicked()
            {
                self.refresh(ctx);
            }
            if self.loading {
                ui.spinner();
                ui.label(egui::RichText::new("讀取插件清單中…").small().weak());
            }
        });

        if web_url.is_none() {
            ui.label(
                egui::RichText::new(
                    "後端 Web UI 尚未就緒（尚未取得含 token 的官方界面 URL），\
                     因此開啟按鈕暫時停用；後端就緒後即可開啟。",
                )
                .color(egui::Color32::from_rgb(230, 190, 90)),
            );
        }
        if let Some(profile_dir) = &self.profile_dir {
            ui.label(
                egui::RichText::new(format!("掃描來源：{}", profile_dir.display()))
                    .small()
                    .weak(),
            );
        }
        if let Some(error) = &self.scan_error {
            ui.label(
                egui::RichText::new(error)
                    .color(egui::Color32::from_rgb(255, 130, 130)),
            );
        }
        if let Some(status) = &self.spawn_status {
            match status {
                Ok(message) => {
                    ui.label(egui::RichText::new(message).small().weak());
                }
                Err(error) => {
                    ui.label(
                        egui::RichText::new(error)
                            .color(egui::Color32::from_rgb(255, 130, 130)),
                    );
                }
            }
        }

        ui.separator();

        // Clone so button handling below can mutate `self` freely; the
        // installed-plugin list is small.
        let entries = self.entries.clone();
        let with_ui: Vec<&PluginUiEntry> = entries
            .iter()
            .filter(|entry| entry.error.is_none() && entry.has_client)
            .collect();
        let without_ui: Vec<&PluginUiEntry> = entries
            .iter()
            .filter(|entry| entry.error.is_none() && !entry.has_client)
            .collect();
        let unknown: Vec<&PluginUiEntry> =
            entries.iter().filter(|entry| entry.error.is_some()).collect();

        egui::ScrollArea::vertical()
            .id_salt("plugin-ui-list")
            .show(ui, |ui| {
                ui.strong("有自定義界面的插件");
                if with_ui.is_empty() && !self.loading {
                    ui.label(
                        egui::RichText::new(
                            "目前 rust profile 中沒有宣告 dsh.client 的插件。",
                        )
                        .weak(),
                    );
                }
                for entry in &with_ui {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&entry.name).strong());
                        if let Some(version) = &entry.version {
                            ui.label(
                                egui::RichText::new(format!("v{version}"))
                                    .small()
                                    .weak(),
                            );
                        } else if !entry.spec.is_empty() {
                            ui.label(
                                egui::RichText::new(&entry.spec).small().weak(),
                            );
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let enabled = web_url.is_some();
                                if ui
                                    .add_enabled(
                                        enabled,
                                        egui::Button::new("小視窗開啟"),
                                    )
                                    .clicked()
                                {
                                    open = Some((
                                        format!("插件界面：{}", entry.name),
                                        false,
                                    ));
                                }
                                if ui
                                    .add_enabled(
                                        enabled,
                                        egui::Button::new("全螢幕開啟"),
                                    )
                                    .clicked()
                                {
                                    open = Some((
                                        format!("插件界面：{}", entry.name),
                                        true,
                                    ));
                                }
                            },
                        );
                    });
                    if let Some(description) = &entry.description {
                        if !description.trim().is_empty() {
                            ui.label(
                                egui::RichText::new(description).small().weak(),
                            );
                        }
                    }
                    ui.separator();
                }

                if !unknown.is_empty() {
                    ui.add_space(8.0);
                    ui.strong("無法判定是否有自定義界面");
                    for entry in &unknown {
                        ui.label(
                            egui::RichText::new(&entry.name)
                                .color(egui::Color32::from_rgb(230, 190, 90)),
                        );
                        if let Some(error) = &entry.error {
                            ui.label(
                                egui::RichText::new(error)
                                    .small()
                                    .color(egui::Color32::from_rgb(255, 130, 130)),
                            );
                        }
                        ui.separator();
                    }
                }

                ui.add_space(8.0);
                ui.strong("無自定義界面");
                if without_ui.is_empty() && !self.loading {
                    ui.label(egui::RichText::new("（無）").weak());
                }
                for entry in &without_ui {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&entry.name).weak());
                        if let Some(version) = &entry.version {
                            ui.label(
                                egui::RichText::new(format!("v{version}"))
                                    .small()
                                    .weak(),
                            );
                        } else if !entry.spec.is_empty() {
                            ui.label(
                                egui::RichText::new(&entry.spec).small().weak(),
                            );
                        }
                        ui.label(
                            egui::RichText::new("無自定義界面").small().weak(),
                        );
                    });
                    if let Some(description) = &entry.description {
                        if !description.trim().is_empty() {
                            ui.label(
                                egui::RichText::new(description).small().weak(),
                            );
                        }
                    }
                }
            });

        if let Some((title, full)) = open {
            if let Some(url) = web_url {
                self.spawn_window(url.to_owned(), title, full, ctx);
            }
        }
    }

    fn poll_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                PageEvent::Scan(result) => {
                    self.loading = false;
                    self.loaded_once = true;
                    self.profile_dir = Some(result.profile_dir);
                    self.entries = result.entries;
                    self.scan_error = result.error;
                }
                PageEvent::Spawned(result) => {
                    self.spawn_status = Some(result);
                }
            }
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        if self.loading {
            return;
        }
        self.loading = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = scan_profile();
            let _ = tx.send(PageEvent::Scan(result));
            ctx.request_repaint();
        });
    }

    fn spawn_window(
        &mut self,
        url: String,
        title: String,
        full: bool,
        ctx: &egui::Context,
    ) {
        self.spawn_status = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mode = if full { "full" } else { "small" };
            let result = std::env::current_exe()
                .map_err(|e| format!("取得目前執行檔路徑失敗：{e}"))
                .and_then(|exe| {
                    std::process::Command::new(&exe)
                        .arg("--plugin-ui")
                        .arg(&url)
                        .arg(&title)
                        .arg(mode)
                        .spawn()
                        .map(|child| {
                            format!(
                                "已啟動「{title}」視窗子行程（PID {}，{}）。",
                                child.id(),
                                if full { "全螢幕" } else { "小視窗" }
                            )
                        })
                        .map_err(|e| {
                            format!(
                                "啟動插件界面視窗失敗（{} --plugin-ui … {mode}）：{e}",
                                exe.display()
                            )
                        })
                });
            let _ = tx.send(PageEvent::Spawned(result));
            ctx.request_repaint();
        });
    }
}

impl Default for PluginUiPage {
    fn default() -> Self {
        Self::new()
    }
}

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

fn scan_profile() -> ScanResult {
    let profile_dir = dsh_home().join("profiles").join(PROFILE);
    let profile_manifest = profile_dir.join("package.json");

    let text = match std::fs::read_to_string(&profile_manifest) {
        Ok(text) => text,
        Err(e) => {
            return ScanResult {
                profile_dir,
                entries: Vec::new(),
                error: Some(format!(
                    "讀取 {} 失敗：{e}",
                    profile_manifest.display()
                )),
            };
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(e) => {
            return ScanResult {
                profile_dir,
                entries: Vec::new(),
                error: Some(format!(
                    "解析 {} 失敗：{e}",
                    profile_manifest.display()
                )),
            };
        }
    };

    let mut dependencies: Vec<(String, String)> = Vec::new();
    if let Some(deps) = value.get("dependencies") {
        match deps.as_object() {
            Some(deps) => {
                for (name, spec) in deps {
                    dependencies.push((
                        name.clone(),
                        spec.as_str().unwrap_or_default().to_owned(),
                    ));
                }
            }
            None => {
                return ScanResult {
                    profile_dir,
                    entries: Vec::new(),
                    error: Some(format!(
                        "{} 的 dependencies 不是物件，無法列出插件。",
                        profile_manifest.display()
                    )),
                };
            }
        }
    }
    dependencies.sort_by(|a, b| a.0.cmp(&b.0));

    let entries = dependencies
        .into_iter()
        .map(|(name, spec)| read_plugin_entry(&profile_dir, name, spec))
        .collect();

    ScanResult {
        profile_dir,
        entries,
        error: None,
    }
}

fn read_plugin_entry(
    profile_dir: &std::path::Path,
    name: String,
    spec: String,
) -> PluginUiEntry {
    // Scoped names such as `@scope/pkg` naturally map to
    // `node_modules/@scope/pkg/package.json` through Path::join.
    let manifest = profile_dir
        .join("node_modules")
        .join(&name)
        .join("package.json");
    let text = match std::fs::read_to_string(&manifest) {
        Ok(text) => text,
        Err(e) => {
            return PluginUiEntry {
                name,
                spec,
                error: Some(format!("讀取 {} 失敗：{e}", manifest.display())),
                ..Default::default()
            };
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(e) => {
            return PluginUiEntry {
                name,
                spec,
                error: Some(format!("解析 {} 失敗：{e}", manifest.display())),
                ..Default::default()
            };
        }
    };

    PluginUiEntry {
        name,
        spec,
        version: value
            .get("version")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        description: value
            .get("description")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        has_client: value
            .get("dsh")
            .and_then(|dsh| dsh.get("client"))
            .is_some(),
        error: None,
    }
}

/// `--plugin-ui` child-process entry point. `full` maximizes the window;
/// otherwise it opens a centered 900x640 window.
#[cfg(windows)]
pub fn run_window(url: &str, title: &str, full: bool) -> i32 {
    use tao::{
        dpi::{LogicalSize, PhysicalPosition},
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoop},
        window::WindowBuilder,
    };
    use wry::WebViewBuilder;

    let event_loop = EventLoop::new();
    let mut builder = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(900.0, 640.0))
        .with_visible(false);
    if full {
        builder = builder.with_maximized(true);
    }
    let window = match builder.build(&event_loop) {
        Ok(window) => window,
        Err(e) => {
            eprintln!("建立插件界面視窗失敗：{e}");
            return 1;
        }
    };

    if !full {
        if let Some(monitor) = window
            .current_monitor()
            .or_else(|| window.primary_monitor())
        {
            let monitor_size = monitor.size();
            let monitor_position = monitor.position();
            let window_size = window.outer_size();
            let x = monitor_position.x
                + (monitor_size.width as i32 - window_size.width as i32) / 2;
            let y = monitor_position.y
                + (monitor_size.height as i32 - window_size.height as i32) / 2;
            window.set_outer_position(PhysicalPosition::new(x, y));
        }
    }

    let webview = match WebViewBuilder::new().with_url(url).build(&window) {
        Ok(webview) => webview,
        Err(e) => {
            eprintln!("建立 WebView2 插件界面失敗：{e}");
            return 1;
        }
    };

    window.set_visible(true);
    window.set_focus();

    // Tao's `run` diverges: it terminates this child process with the
    // ControlFlow exit code when the window is closed.
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        // Keep the window and WebView alive for the whole event loop.
        let _ = &window;
        let _ = &webview;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *control_flow = ControlFlow::Exit;
        }
    })
}

#[cfg(not(windows))]
pub fn run_window(url: &str, title: &str, full: bool) -> i32 {
    let _ = title;
    let _ = full;
    eprintln!("此平台不支援 WebView 視窗，無法開啟插件界面。");
    eprintln!("官方 Web UI URL：{url}");
    1
}
