//! DeepSeek Harness, but tiny: a native Rust desktop chat window.
//!
//! The official harness is a web app; opening its UI ate ~2 GB of RAM.
//! This is the opposite bet: egui (immediate-mode, OpenGL) + a blocking
//! HTTP client on a thread. One exe, no webview, no Node, no browser.
//!
//! v0.1.0 scope: plain chat with streaming replies. No tools, no plugins,
//! no agent loop yet — those come after the chat shell feels right.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod config;

use api::{ChatMessage, StreamEvent};
use config::{Config, MODELS};
use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

#[derive(Clone, PartialEq)]
enum Role {
    User,
    Assistant,
    Error,
}

struct Message {
    role: Role,
    content: String,
    reasoning: String,
}

struct App {
    config: Config,
    show_settings: bool,
    settings_status: String,
    messages: Vec<Message>,
    input: String,
    /// Some while a reply is streaming in.
    stream_rx: Option<Receiver<StreamEvent>>,
    cancel: Arc<AtomicBool>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let config = Config::load();
        Self {
            show_settings: config.api_key.trim().is_empty(),
            config,
            settings_status: String::new(),
            messages: Vec::new(),
            input: String::new(),
            stream_rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn is_streaming(&self) -> bool {
        self.stream_rx.is_some()
    }

    fn send(&mut self, ctx: &egui::Context) {
        let text = self.input.trim().to_owned();
        if text.is_empty() || self.is_streaming() {
            return;
        }
        if self.config.api_key.trim().is_empty() {
            self.show_settings = true;
            self.settings_status = "先填 API key 才能送出".to_owned();
            return;
        }
        self.input.clear();
        self.messages.push(Message {
            role: Role::User,
            content: text,
            reasoning: String::new(),
        });
        // Placeholder the stream fills in.
        self.messages.push(Message {
            role: Role::Assistant,
            content: String::new(),
            reasoning: String::new(),
        });

        let history: Vec<ChatMessage> = self
            .messages
            .iter()
            .filter(|m| m.role != Role::Error && !m.content.is_empty())
            .map(|m| ChatMessage {
                role: match m.role {
                    Role::User => "user".to_owned(),
                    _ => "assistant".to_owned(),
                },
                content: m.content.clone(),
            })
            .collect();

        let (tx, rx) = channel();
        self.stream_rx = Some(rx);
        self.cancel = Arc::new(AtomicBool::new(false));

        let base_url = self.config.base_url.clone();
        let api_key = self.config.api_key.trim().to_owned();
        let model = self.config.model.clone();
        let cancel = Arc::clone(&self.cancel);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            api::stream_chat(base_url, api_key, model, history, cancel, tx, ctx);
        });
    }

    fn poll_stream(&mut self) {
        let Some(rx) = &self.stream_rx else { return };
        let mut finished = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                StreamEvent::Content(piece) => {
                    if let Some(last) = self.messages.last_mut() {
                        last.content.push_str(&piece);
                    }
                }
                StreamEvent::Reasoning(piece) => {
                    if let Some(last) = self.messages.last_mut() {
                        last.reasoning.push_str(&piece);
                    }
                }
                StreamEvent::Done => finished = true,
                StreamEvent::Error(err) => {
                    // Drop the empty assistant placeholder, show the error.
                    if self
                        .messages
                        .last()
                        .is_some_and(|m| m.role == Role::Assistant && m.content.is_empty())
                    {
                        self.messages.pop();
                    }
                    self.messages.push(Message {
                        role: Role::Error,
                        content: err,
                        reasoning: String::new(),
                    });
                    finished = true;
                }
            }
        }
        if finished {
            self.stream_rx = None;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_stream();
        let ctx = ui.ctx().clone();

        egui::Panel::top("top_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("DeepSeek Harness (Rust)");
                ui.separator();
                egui::ComboBox::from_id_salt("model_picker")
                    .selected_text(&self.config.model)
                    .show_ui(ui, |ui| {
                        for model in MODELS {
                            ui.selectable_value(
                                &mut self.config.model,
                                model.to_owned(),
                                model,
                            );
                        }
                    });
                if ui.button("設定").clicked() {
                    self.show_settings = !self.show_settings;
                }
                if ui.button("新對話").clicked() && !self.is_streaming() {
                    self.messages.clear();
                }
                if self.is_streaming() {
                    ui.spinner();
                    ui.label("回覆中…");
                }
            });

            if self.show_settings {
                ui.separator();
                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([8.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("API key");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.api_key)
                                .password(true)
                                .hint_text("sk-…")
                                .desired_width(420.0),
                        );
                        ui.end_row();
                        ui.label("Base URL");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.base_url)
                                .desired_width(420.0),
                        );
                        ui.end_row();
                        ui.label("模型（可自填）");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.config.model)
                                .desired_width(420.0),
                        );
                        ui.end_row();
                    });
                ui.horizontal(|ui| {
                    if ui.button("儲存設定").clicked() {
                        self.settings_status = match self.config.save() {
                            Ok(()) => "已儲存（%APPDATA%\\DeepseekHarnessRust\\config.json）"
                                .to_owned(),
                            Err(e) => format!("儲存失敗：{e}"),
                        };
                    }
                    ui.label(&self.settings_status);
                });
                ui.label(
                    egui::RichText::new(
                        "key 以明文存在設定檔裡，當密碼看待；也可以改用環境變數 DEEPSEEK_API_KEY。",
                    )
                    .small()
                    .weak(),
                );
            }
        });

        egui::Panel::bottom("input_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let edit = egui::TextEdit::multiline(&mut self.input)
                    .hint_text("輸入訊息，Enter 送出，Shift+Enter 換行")
                    .desired_rows(3)
                    .desired_width(ui.available_width() - 110.0);
                let response = ui.add(edit);

                let enter_send = response.has_focus()
                    && ui.input(|i| {
                        i.key_pressed(egui::Key::Enter) && !i.modifiers.shift
                    });

                ui.vertical(|ui| {
                    if self.is_streaming() {
                        if ui.button("停止").clicked() {
                            self.cancel.store(true, Ordering::Relaxed);
                        }
                    } else if ui.button("送出").clicked() || enter_send {
                        self.send(&ctx);
                    }
                });
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if self.messages.is_empty() {
                        ui.label(
                            egui::RichText::new(
                                "還沒有訊息。填好 API key，在下面打字就可以開始聊。",
                            )
                            .weak(),
                        );
                    }
                    for (i, msg) in self.messages.iter().enumerate() {
                        let (name, color) = match msg.role {
                            Role::User => ("你", egui::Color32::from_rgb(130, 200, 255)),
                            Role::Assistant => {
                                ("DeepSeek", egui::Color32::from_rgb(150, 230, 170))
                            }
                            Role::Error => ("錯誤", egui::Color32::from_rgb(255, 130, 130)),
                        };
                        ui.label(egui::RichText::new(name).strong().color(color));
                        if !msg.reasoning.is_empty() {
                            egui::CollapsingHeader::new("思考過程")
                                .id_salt(("reasoning", i))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(&msg.reasoning).small().weak(),
                                    );
                                });
                        }
                        if msg.content.is_empty() && self.is_streaming() {
                            ui.label(egui::RichText::new("…").weak());
                        } else {
                            ui.add(
                                egui::Label::new(&msg.content)
                                    .selectable(true)
                                    .wrap(),
                            );
                        }
                        ui.add_space(10.0);
                    }
                });
        });

        if self.is_streaming() {
            // Keep polling the channel even if no repaint is requested.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([920.0, 680.0])
            .with_min_inner_size([480.0, 360.0])
            .with_title("DeepSeek Harness (Rust)"),
        ..Default::default()
    };
    eframe::run_native(
        "DeepSeek Harness (Rust)",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
