//! VSCode-style file browser + editor for the workspace.
//!
//! Everything is real file IO: lazy directory listing on background
//! threads, editing the actual file, Ctrl+S writes it back. While a file
//! is open we poll its mtime every 500 ms so changes made by the harness
//! backend (the agent editing files) show up live:
//! - external change + local clean  -> auto-reload, with a notice
//! - external change + local dirty  -> conflict banner; the user picks
//!   "load external" or "keep mine (overwrite on save)". Neither side is
//!   ever silently overwritten.

use crate::ui_theme::{
    danger_text, glyph, icon_label_job, icon_text, sidebar_bg, status_dot, strong_text,
    warning_text,
    RADIUS_L, SPACE_20, TEXT_CAPTION, TEXT_UI,
};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

/// Single directory level cap; beyond this we show a truncation notice
/// instead of enumerating forever.
const MAX_ENTRIES_PER_DIR: usize = 2000;
/// Files larger than this are not loaded into the editor.
const MAX_EDIT_BYTES: u64 = 2 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    name: String,
    is_dir: bool,
}

struct DirListing {
    entries: Vec<Entry>,
    truncated: bool,
}

type DirResult = (PathBuf, Result<DirListing, String>);

pub struct FileBrowser {
    root: PathBuf,
    expanded: HashSet<PathBuf>,
    children: HashMap<PathBuf, DirListing>,
    loading: HashSet<PathBuf>,
    dir_errors: HashMap<PathBuf, String>,
    dir_tx: Sender<DirResult>,
    dir_rx: Receiver<DirResult>,
    needs_root_load: bool,

    open_path: Option<PathBuf>,
    content: String,
    loaded_content: String,
    loaded_mtime: Option<SystemTime>,
    editor_error: Option<String>,
    conflict: bool,
    external_mtime: Option<SystemTime>,
    deleted_notice_shown: bool,
    status: String,
    last_poll: Instant,
}

impl FileBrowser {
    pub fn new(root: PathBuf) -> Self {
        let (dir_tx, dir_rx) = channel();
        let mut expanded = HashSet::new();
        expanded.insert(root.clone());
        Self {
            root,
            expanded,
            children: HashMap::new(),
            loading: HashSet::new(),
            dir_errors: HashMap::new(),
            dir_tx,
            dir_rx,
            needs_root_load: true,
            open_path: None,
            content: String::new(),
            loaded_content: String::new(),
            loaded_mtime: None,
            editor_error: None,
            conflict: false,
            external_mtime: None,
            deleted_notice_shown: false,
            status: String::new(),
            last_poll: Instant::now(),
        }
    }

    pub fn set_root(&mut self, root: PathBuf) {
        if root == self.root {
            return;
        }
        self.root = root;
        self.expanded.clear();
        self.expanded.insert(self.root.clone());
        self.children.clear();
        self.dir_errors.clear();
        self.needs_root_load = true;
    }

    fn dirty(&self) -> bool {
        self.open_path.is_some() && self.editor_error.is_none() && self.content != self.loaded_content
    }

    /// Enumerate a directory on a background thread; result arrives via
    /// channel and is picked up in `ui`.
    fn request_listing(&mut self, path: &Path, ctx: &egui::Context) {
        if self.loading.contains(path) {
            return;
        }
        self.loading.insert(path.to_path_buf());
        let path = path.to_path_buf();
        let tx = self.dir_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = list_dir(&path);
            let _ = tx.send((path, result));
            ctx.request_repaint();
        });
    }

    fn poll_dir_results(&mut self) {
        while let Ok((path, result)) = self.dir_rx.try_recv() {
            self.loading.remove(&path);
            match result {
                Ok(listing) => {
                    self.dir_errors.remove(&path);
                    self.children.insert(path, listing);
                }
                Err(e) => {
                    self.dir_errors.insert(path, e);
                }
            }
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.children.clear();
        self.dir_errors.clear();
        let expanded: Vec<PathBuf> = self.expanded.iter().cloned().collect();
        for dir in expanded {
            self.request_listing(&dir, ctx);
        }
        self.status = "已重新整理目錄樹".to_owned();
    }

    fn open_file(&mut self, path: PathBuf) {
        self.open_path = Some(path.clone());
        self.conflict = false;
        self.deleted_notice_shown = false;
        self.load_open_file();
    }

    /// (Re)read the open file from disk into the editor.
    fn load_open_file(&mut self) {
        let Some(path) = self.open_path.clone() else {
            return;
        };
        self.editor_error = None;
        let metadata = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                self.editor_error = Some(format!("無法讀取檔案資訊：{e}"));
                self.content.clear();
                self.loaded_content.clear();
                return;
            }
        };
        if metadata.len() > MAX_EDIT_BYTES {
            self.editor_error = Some(format!(
                "檔案過大（{:.1} MB），不載入編輯器（上限 {} MB）。",
                metadata.len() as f64 / (1024.0 * 1024.0),
                MAX_EDIT_BYTES / (1024 * 1024)
            ));
            self.content.clear();
            self.loaded_content.clear();
            self.loaded_mtime = metadata.modified().ok();
            return;
        }
        match std::fs::read(&path) {
            Ok(bytes) => {
                if bytes.iter().take(8192).any(|b| *b == 0) {
                    self.editor_error =
                        Some("看起來是二進位檔案，不載入編輯器。".to_owned());
                    self.content.clear();
                    self.loaded_content.clear();
                } else {
                    match String::from_utf8(bytes) {
                        Ok(text) => {
                            self.loaded_content = text.clone();
                            self.content = text;
                        }
                        Err(_) => {
                            self.editor_error = Some(
                                "檔案不是有效的 UTF-8 文字，不硬開以免亂碼。".to_owned(),
                            );
                            self.content.clear();
                            self.loaded_content.clear();
                        }
                    }
                }
                self.loaded_mtime = metadata.modified().ok();
            }
            Err(e) => {
                self.editor_error = Some(format!("讀取失敗：{e}"));
                self.content.clear();
                self.loaded_content.clear();
            }
        }
    }

    fn save(&mut self) {
        let Some(path) = self.open_path.clone() else {
            return;
        };
        if self.editor_error.is_some() {
            return;
        }
        match std::fs::write(&path, &self.content) {
            Ok(()) => {
                self.loaded_content = self.content.clone();
                self.loaded_mtime = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok();
                self.conflict = false;
                self.deleted_notice_shown = false;
                self.status = format!("已儲存 {}", path.display());
            }
            Err(e) => {
                self.status = format!("儲存失敗：{e}");
            }
        }
    }

    /// 500 ms mtime poll: this is what makes agent edits appear live.
    fn poll_external_change(&mut self, ctx: &egui::Context) {
        if self.open_path.is_none() {
            return;
        }
        ctx.request_repaint_after(POLL_INTERVAL);
        if self.last_poll.elapsed() < POLL_INTERVAL {
            return;
        }
        self.last_poll = Instant::now();
        let Some(path) = self.open_path.clone() else {
            return;
        };
        match std::fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(mtime) => {
                self.deleted_notice_shown = false;
                if Some(mtime) != self.loaded_mtime {
                    if self.dirty() {
                        if !self.conflict {
                            self.conflict = true;
                            self.external_mtime = Some(mtime);
                            self.status =
                                "檔案已被外部修改，且你有未儲存的編輯".to_owned();
                        }
                    } else {
                        self.load_open_file();
                        self.status = "已同步外部變更".to_owned();
                    }
                }
            }
            Err(_) => {
                if !self.deleted_notice_shown {
                    self.deleted_notice_shown = true;
                    self.status =
                        "檔案已被外部刪除；按儲存會重新建立".to_owned();
                }
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll_dir_results();
        if self.needs_root_load {
            self.needs_root_load = false;
            let root = self.root.clone();
            self.request_listing(&root, ctx);
        }
        self.poll_external_change(ctx);

        // ---- left: directory tree ----
        egui::Panel::left("file_browser_tree")
            .resizable(true)
            .default_size(264.0)
            .size_range(160.0..=480.0)
            .frame(
                egui::Frame::new()
                    .fill(sidebar_bg(ui.visuals().dark_mode))
                    .inner_margin(egui::Margin::symmetric(12, 12)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        strong_text(
                            self.root
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| self.root.to_string_lossy().into_owned()),
                        )
                    )
                    .on_hover_text(self.root.to_string_lossy());
                    if ui
                        .small_button(icon_text(glyph::REFRESH, "↻"))
                        .on_hover_text("重新整理")
                        .clicked()
                    {
                        self.refresh(ctx);
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let root = self.root.clone();
                        self.tree_ui(ui, ctx, &root, 0);
                    });
            });

        // ---- right: editor ----
        self.editor_ui(ui, ctx);
    }

    fn tree_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, dir: &Path, depth: usize) {
        if self.loading.contains(dir) && !self.children.contains_key(dir) {
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 14.0);
                ui.spinner();
                ui.label(egui::RichText::new("讀取中…").size(TEXT_CAPTION).weak());
            });
            return;
        }
        if let Some(error) = self.dir_errors.get(dir).cloned() {
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 14.0);
                ui.label(
                    egui::RichText::new(format!("無法讀取：{error}"))
                        .size(TEXT_CAPTION)
                        .color(danger_text(ui.visuals().dark_mode)),
                );
            });
            return;
        }
        let Some(listing) = self.children.get(dir) else {
            return;
        };
        let count = listing.entries.len();
        let truncated = listing.truncated;
        for i in 0..count {
            // Clone one entry at a time so recursion can borrow self mutably.
            let entry = self.children[dir].entries[i].clone();
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 14.0);
                if entry.is_dir {
                    let expanded = self.expanded.contains(&entry.path);
                    if ui
                        .small_button(icon_text(
                            if expanded {
                                glyph::CHEVRON_DOWN
                            } else {
                                glyph::CHEVRON_RIGHT
                            },
                            if expanded { "▼" } else { "▶" },
                        ))
                        .clicked()
                    {
                        self.toggle_dir(&entry.path, ctx);
                    }
                    if ui
                        .selectable_label(
                            false,
                            icon_label_job(
                                glyph::FOLDER,
                                "夾",
                                &entry.name,
                                TEXT_UI,
                                ui.visuals().text_color(),
                            ),
                        )
                        .clicked()
                    {
                        self.toggle_dir(&entry.path, ctx);
                    }
                } else {
                    ui.add_space(SPACE_20);
                    let selected = self.open_path.as_deref() == Some(entry.path.as_path());
                    if ui
                        .selectable_label(
                            selected,
                            icon_label_job(
                                glyph::PAGE,
                                "檔",
                                &entry.name,
                                TEXT_UI,
                                ui.visuals().text_color(),
                            ),
                        )
                        .clicked()
                    {
                        self.open_file(entry.path.clone());
                    }
                }
            });
            if entry.is_dir && self.expanded.contains(&entry.path) {
                self.tree_ui(ui, ctx, &entry.path, depth + 1);
            }
        }
        if truncated {
            ui.horizontal(|ui| {
                ui.add_space(depth as f32 * 14.0);
                ui.label(
                    egui::RichText::new(format!(
                        "（只列前 {MAX_ENTRIES_PER_DIR} 項，其餘截斷）"
                    ))
                    .size(TEXT_CAPTION)
                    .weak(),
                );
            });
        }
    }

    fn toggle_dir(&mut self, path: &Path, ctx: &egui::Context) {
        if self.expanded.contains(path) {
            self.expanded.remove(path);
        } else {
            self.expanded.insert(path.to_path_buf());
            if !self.children.contains_key(path) {
                self.request_listing(path, ctx);
            }
        }
    }

    fn editor_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(path) = self.open_path.clone() else {
            ui.vertical_centered(|ui| {
                ui.add_space(64.0);
                ui.label(egui::RichText::new("從左側選一個檔案開啟").size(TEXT_UI).color(crate::ui_theme::text_secondary(ui.visuals().dark_mode)));
                if !self.status.is_empty() {
                    ui.label(egui::RichText::new(&self.status).size(TEXT_CAPTION).weak());
                }
            });
            return;
        };

        // Header: path, dirty marker, save.
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(path.display().to_string()).size(TEXT_CAPTION),
            );
            if self.dirty() {
                status_dot(ui, warning_text(ui.visuals().dark_mode))
                    .on_hover_text("有未儲存的編輯");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        self.dirty(),
                        egui::Button::new(icon_label_job(
                            glyph::SAVE,
                            "存",
                            "儲存 (Ctrl+S)",
                            TEXT_UI,
                            ui.visuals().text_color(),
                        )),
                    )
                    .clicked()
                {
                    self.save();
                }
            });
        });
        if !self.status.is_empty() {
            ui.label(egui::RichText::new(&self.status).size(TEXT_CAPTION).weak());
        }
        ui.separator();

        // Conflict banner: never silently overwrite either side.
        if self.conflict {
            egui::Frame::new()
                .fill(ui.visuals().faint_bg_color)
                .corner_radius(RADIUS_L)
                .stroke(egui::Stroke::new(
                    1.0,
                    warning_text(ui.visuals().dark_mode),
                ))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            icon_text(glyph::WARNING, "⚠")
                                .color(warning_text(ui.visuals().dark_mode)),
                        );
                        ui.label("檔案已被外部（例如 agent）修改，而你也有未儲存的編輯。");
                    });
                    ui.horizontal(|ui| {
                        if ui.button("載入外部版本（捨棄我的編輯）").clicked() {
                            self.conflict = false;
                            self.load_open_file();
                            self.status = "已載入外部版本".to_owned();
                        }
                        if ui.button("保留我的編輯（儲存時覆寫）").clicked() {
                            self.conflict = false;
                            // Acknowledge this external mtime so the banner
                            // doesn't re-fire; a further external change
                            // will conflict again.
                            self.loaded_mtime = self.external_mtime;
                            self.status =
                                "保留本地編輯；儲存時將覆寫外部版本".to_owned();
                        }
                    });
                });
            ui.add_space(8.0);
        }

        if let Some(error) = &self.editor_error {
            ui.label(
                egui::RichText::new(error)
                    .color(warning_text(ui.visuals().dark_mode)),
            );
            return;
        }

        // Ctrl+S saves the real file.
        if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::S)) {
            self.save();
        }

        let _ = ctx;
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.content)
                        .code_editor()
                        .desired_width(f32::INFINITY)
                        .desired_rows(40),
                );
            });
    }
}

fn list_dir(path: &Path) -> Result<DirListing, String> {
    let read = std::fs::read_dir(path).map_err(|e| e.to_string())?;
    let mut entries: Vec<Entry> = Vec::new();
    let mut truncated = false;
    for item in read {
        let Ok(item) = item else { continue };
        if entries.len() >= MAX_ENTRIES_PER_DIR {
            truncated = true;
            break;
        }
        let is_dir = item.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push(Entry {
            path: item.path(),
            name: item.file_name().to_string_lossy().into_owned(),
            is_dir,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(DirListing { entries, truncated })
}
