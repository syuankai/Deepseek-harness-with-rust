//! Minimal DeepSeek Chat Completions client with SSE streaming.
//!
//! Endpoint shape (OpenAI-compatible):
//!   POST {base_url}/chat/completions
//!   Authorization: Bearer <api key>
//!   { "model": "...", "messages": [...], "stream": true }
//!
//! Streamed lines look like:
//!   data: {"choices":[{"delta":{"content":"..."}}]}
//!   data: [DONE]

use serde::Serialize;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

#[derive(Clone, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

pub enum StreamEvent {
    /// A piece of the visible answer.
    Content(String),
    /// A piece of the model's reasoning, if the API sends it.
    Reasoning(String),
    /// Stream finished normally.
    Done,
    /// Something went wrong; the string is shown to the user as-is.
    Error(String),
}

/// Runs on a background thread. Sends events until Done/Error, or until
/// `cancel` is set (checked between streamed lines).
pub fn stream_chat(
    base_url: String,
    api_key: String,
    model: String,
    messages: Vec<ChatMessage>,
    cancel: std::sync::Arc<AtomicBool>,
    tx: Sender<StreamEvent>,
    ctx: eframe::egui::Context,
) {
    let send = |ev: StreamEvent| {
        let _ = tx.send(ev);
        ctx.request_repaint();
    };

    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let body = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });

    let agent: ureq::Agent = ureq::Agent::config_builder()
        // We want the error body ourselves instead of ureq turning
        // non-2xx into a bare status-code error.
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        // No global timeout: a thinking model may stream for a while.
        // The Stop button is the way out.
        .build()
        .into();

    let response = agent
        .post(&url)
        .header("Authorization", &format!("Bearer {api_key}"))
        .header("Accept", "text/event-stream")
        .send_json(&body);

    let mut response = match response {
        Ok(r) => r,
        Err(e) => {
            send(StreamEvent::Error(format!("連線失敗：{e}")));
            return;
        }
    };

    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let text = response
            .body_mut()
            .read_to_string()
            .unwrap_or_else(|_| String::new());
        let text = text.trim();
        let detail = if text.is_empty() {
            String::new()
        } else {
            format!("\n{}", truncate(text, 500))
        };
        send(StreamEvent::Error(format!(
            "API 回傳 HTTP {status}{detail}"
        )));
        return;
    }

    let reader = BufReader::new(response.body_mut().as_reader());
    for line in reader.lines() {
        if cancel.load(Ordering::Relaxed) {
            send(StreamEvent::Done);
            return;
        }
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                send(StreamEvent::Error(format!("讀取串流失敗：{e}")));
                return;
            }
        };
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        let delta = &value["choices"][0]["delta"];
        if let Some(reasoning) = delta["reasoning_content"].as_str() {
            if !reasoning.is_empty() {
                send(StreamEvent::Reasoning(reasoning.to_owned()));
            }
        }
        if let Some(content) = delta["content"].as_str() {
            if !content.is_empty() {
                send(StreamEvent::Content(content.to_owned()));
            }
        }
    }
    send(StreamEvent::Done);
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let cut: String = s.chars().take(max_chars).collect();
        format!("{cut}…")
    }
}
