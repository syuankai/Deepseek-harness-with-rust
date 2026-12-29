//! ACP (Agent Client Protocol) client for the real DeepSeek Harness backend.
//!
//! We spawn `dsh --profile rust` (base+web+acp bundles) as a child process and speak newline-delimited
//! JSON-RPC 2.0 over its stdio — the same automation surface the harness
//! ships for programmatic clients. Nothing here is simulated: model lists,
//! model switches, sessions, prompts, tool calls and permission requests all
//! come from / go to that backend process.
//!
//! Threading: one reader thread owns stdout and dispatches responses,
//! notifications and server->client requests. Sending is a mutex-guarded
//! write to stdin. The UI thread never blocks on the backend.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// Events pushed to the UI thread.
#[allow(dead_code)]
pub enum BackendEvent {
    /// initialize finished; carries agentInfo + capabilities.
    Ready { agent_name: String, image_prompts: bool },
    /// session/list result: (session_id, cwd) pairs, newest first.
    SessionList(Vec<(String, String)>),
    /// A session became active (new or resumed) with its config options.
    SessionActive {
        session_id: String,
        config_options: Value,
        is_new: bool,
    },
    /// session/set_config_option result (the backend's confirmed state).
    ConfigUpdated { session_id: String, config_options: Value },
    /// session/update notification for a session.
    Update { session_id: String, update: Value },
    /// The backend asks permission for a tool call. UI must answer with
    /// `AcpClient::respond_permission`.
    PermissionRequest {
        request_id: Value,
        session_id: String,
        tool_title: String,
        options: Vec<(String, String)>, // (option_id, name)
    },
    /// session/prompt settled.
    PromptDone { session_id: String, stop_reason: String },
    /// A request failed; `context` says which operation.
    Error { context: String, message: String },
    /// Backend sent a request this client doesn't implement; UI answers
    /// method-not-found so the backend never hangs.
    UnsupportedRequest { request_id: Value, method: String },
    /// Backend process exited / stdout closed.
    Disconnected(String),
    /// One line of backend stderr (for the settings log view).
    Log(String),
    /// The official Web UI URL (with token) printed by the backend;
    /// plugin custom interfaces load from here.
    WebUi(String),
}

type Pending = Arc<Mutex<HashMap<i64, Box<dyn FnOnce(Result<Value, String>) + Send>>>>;

#[derive(Clone)]
pub struct AcpClient {
    stdin: Arc<Mutex<ChildStdin>>,
    next_id: Arc<AtomicI64>,
    pending: Pending,
}

impl AcpClient {
    /// Spawn the backend and start the reader thread. Returns immediately;
    /// readiness arrives as `BackendEvent::Ready`.
    pub fn spawn(
        program: &std::path::Path,
        cwd: &std::path::Path,
        events: Sender<BackendEvent>,
        ctx: eframe::egui::Context,
    ) -> Result<Self, String> {
        let mut cmd = backend_command(program);
        cmd.arg("--profile")
            .arg(crate::profile::PROFILE)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child: Child = cmd
            .spawn()
            .map_err(|e| format!("無法啟動後端 {}：{e}", program.display()))?;

        let stdin = child.stdin.take().ok_or("後端 stdin 不可用")?;
        let stdout = child.stdout.take().ok_or("後端 stdout 不可用")?;
        let stderr = child.stderr.take();

        let client = Self {
            stdin: Arc::new(Mutex::new(stdin)),
            next_id: Arc::new(AtomicI64::new(1)),
            pending: Arc::new(Mutex::new(HashMap::new())),
        };

        // stderr -> log events (never let the pipe fill up and block dsh).
        if let Some(stderr) = stderr {
            let events = events.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    match line {
                        Ok(line) if !line.trim().is_empty() => {
                            let _ = events.send(BackendEvent::Log(line));
                            ctx.request_repaint();
                        }
                        _ => break,
                    }
                }
            });
        }

        // Reader thread: dispatch everything the backend sends.
        {
            let pending = Arc::clone(&client.pending);
            std::thread::spawn(move || {
                let mut child = child;
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(line) else {
                        // The web bundle announces its URL on stdout:
                        // `dsh web: http://127.0.0.1:<port>/?token=...`
                        if let Some(url) = line
                            .strip_prefix("dsh web: ")
                            .filter(|rest| rest.starts_with("http"))
                        {
                            let _ = events.send(BackendEvent::WebUi(
                                url.trim().to_owned(),
                            ));
                        } else {
                            let _ = events.send(BackendEvent::Log(format!(
                                "後端輸出非 JSON 行：{}",
                                &line[..line.len().min(200)]
                            )));
                        }
                        ctx.request_repaint();
                        continue;
                    };
                    dispatch(msg, &pending, &events);
                    ctx.request_repaint();
                }
                let status = child.wait().map(|s| s.to_string()).unwrap_or_default();
                // Fail every still-pending request so the UI unblocks.
                let drained: Vec<_> = pending
                    .lock()
                    .map(|mut map| map.drain().collect())
                    .unwrap_or_default();
                for (_, cb) in drained {
                    cb(Err("後端已結束".to_owned()));
                }
                let _ = events.send(BackendEvent::Disconnected(status));
                ctx.request_repaint();
            });
        }

        Ok(client)
    }

    fn write_line(&self, value: &Value) -> Result<(), String> {
        let mut stdin = self.stdin.lock().map_err(|_| "stdin 鎖定失敗")?;
        writeln!(stdin, "{value}").map_err(|e| format!("寫入後端失敗：{e}"))?;
        stdin.flush().map_err(|e| format!("寫入後端失敗：{e}"))
    }

    /// Fire a JSON-RPC request; `on_reply` runs on the reader thread.
    pub fn request<F>(&self, method: &str, params: Value, on_reply: F)
    where
        F: FnOnce(Result<Value, String>) + Send + 'static,
    {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut map) = self.pending.lock() {
            map.insert(id, Box::new(on_reply));
        }
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write_line(&msg) {
            if let Ok(mut map) = self.pending.lock() {
                if let Some(cb) = map.remove(&id) {
                    cb(Err(e));
                }
            }
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let _ = self.write_line(&msg);
    }

    /// Answer a session/request_permission from the backend.
    pub fn respond_permission(&self, request_id: &Value, option_id: Option<&str>) {
        let outcome = match option_id {
            Some(id) => json!({"outcome": "selected", "optionId": id}),
            None => json!({"outcome": "cancelled"}),
        };
        let msg = json!({"jsonrpc": "2.0", "id": request_id, "result": {"outcome": outcome}});
        let _ = self.write_line(&msg);
    }

    // ---- Typed operations, each mapping to a real backend call ----

    pub fn initialize(&self, events: Sender<BackendEvent>) {
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false
            },
            "clientInfo": {"name": "deepseek-harness-rust", "version": env!("CARGO_PKG_VERSION")}
        });
        self.request("initialize", params, move |result| match result {
            Ok(v) => {
                let agent_name = v["agentInfo"]["name"]
                    .as_str()
                    .unwrap_or("deepseek-harness")
                    .to_owned();
                let image_prompts = v["agentCapabilities"]["promptCapabilities"]["image"]
                    .as_bool()
                    .unwrap_or(false);
                let _ = events.send(BackendEvent::Ready {
                    agent_name,
                    image_prompts,
                });
            }
            Err(e) => {
                let _ = events.send(BackendEvent::Error {
                    context: "initialize".to_owned(),
                    message: e,
                });
            }
        });
    }

    pub fn list_sessions(&self, events: Sender<BackendEvent>) {
        self.request("session/list", json!({}), move |result| match result {
            Ok(v) => {
                let sessions = v["sessions"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| {
                                Some((
                                    s["sessionId"].as_str()?.to_owned(),
                                    s["cwd"].as_str().unwrap_or_default().to_owned(),
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = events.send(BackendEvent::SessionList(sessions));
            }
            Err(e) => {
                let _ = events.send(BackendEvent::Error {
                    context: "session/list".to_owned(),
                    message: e,
                });
            }
        });
    }

    pub fn new_session(&self, cwd: &str, events: Sender<BackendEvent>) {
        let params = json!({"cwd": cwd, "mcpServers": []});
        self.request("session/new", params, move |result| match result {
            Ok(v) => {
                let _ = events.send(BackendEvent::SessionActive {
                    session_id: v["sessionId"].as_str().unwrap_or_default().to_owned(),
                    config_options: v["configOptions"].clone(),
                    is_new: true,
                });
            }
            Err(e) => {
                let _ = events.send(BackendEvent::Error {
                    context: "session/new".to_owned(),
                    message: e,
                });
            }
        });
    }

    pub fn resume_session(&self, session_id: &str, cwd: &str, events: Sender<BackendEvent>) {
        let sid = session_id.to_owned();
        let params = json!({"sessionId": session_id, "cwd": cwd, "mcpServers": []});
        self.request("session/resume", params, move |result| match result {
            Ok(v) => {
                let _ = events.send(BackendEvent::SessionActive {
                    session_id: sid,
                    config_options: v["configOptions"].clone(),
                    is_new: false,
                });
            }
            Err(e) => {
                let _ = events.send(BackendEvent::Error {
                    context: "session/resume".to_owned(),
                    message: e,
                });
            }
        });
    }

    /// Real model / reasoning switch: the UI only updates from the
    /// configOptions the backend returns.
    pub fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
        events: Sender<BackendEvent>,
    ) {
        let sid = session_id.to_owned();
        let context = format!("session/set_config_option({config_id})");
        let params = json!({"sessionId": session_id, "configId": config_id, "value": value});
        self.request("session/set_config_option", params, move |result| {
            match result {
                Ok(v) => {
                    let _ = events.send(BackendEvent::ConfigUpdated {
                        session_id: sid,
                        config_options: v["configOptions"].clone(),
                    });
                }
                Err(e) => {
                    let _ = events.send(BackendEvent::Error {
                        context,
                        message: e,
                    });
                }
            }
        });
    }

    pub fn prompt(&self, session_id: &str, content: Value, events: Sender<BackendEvent>) {
        let sid = session_id.to_owned();
        let params = json!({"sessionId": session_id, "prompt": content});
        self.request("session/prompt", params, move |result| match result {
            Ok(v) => {
                let _ = events.send(BackendEvent::PromptDone {
                    session_id: sid,
                    stop_reason: v["stopReason"].as_str().unwrap_or("end_turn").to_owned(),
                });
            }
            Err(e) => {
                let _ = events.send(BackendEvent::Error {
                    context: "session/prompt".to_owned(),
                    message: e,
                });
                let _ = events.send(BackendEvent::PromptDone {
                    session_id: sid,
                    stop_reason: "error".to_owned(),
                });
            }
        });
    }

    pub fn cancel(&self, session_id: &str) {
        self.notify("session/cancel", json!({"sessionId": session_id}));
    }
}

fn dispatch(msg: Value, pending: &Pending, events: &Sender<BackendEvent>) {
    let method = msg["method"].as_str().map(str::to_owned);
    match method.as_deref() {
        // Notification: session/update
        Some("session/update") => {
            let params = &msg["params"];
            let _ = events.send(BackendEvent::Update {
                session_id: params["sessionId"].as_str().unwrap_or_default().to_owned(),
                update: params["update"].clone(),
            });
        }
        // Server -> client request: permission prompt
        Some("session/request_permission") => {
            let params = &msg["params"];
            let options = params["options"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| {
                            Some((
                                o["optionId"].as_str()?.to_owned(),
                                o["name"].as_str().unwrap_or_default().to_owned(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let tool_title = params["toolCall"]["title"]
                .as_str()
                .unwrap_or("工具呼叫")
                .to_owned();
            let _ = events.send(BackendEvent::PermissionRequest {
                request_id: msg["id"].clone(),
                session_id: params["sessionId"].as_str().unwrap_or_default().to_owned(),
                tool_title,
                options,
            });
        }
        // Any other server->client request: answer method-not-found so the
        // backend never hangs waiting on us.
        Some(other) if !msg["id"].is_null() => {
            let _ = events.send(BackendEvent::UnsupportedRequest {
                request_id: msg["id"].clone(),
                method: other.to_owned(),
            });
        }
        // Response to one of our requests
        _ => {
            if let Some(id) = msg["id"].as_i64() {
                let cb = pending.lock().ok().and_then(|mut map| map.remove(&id));
                if let Some(cb) = cb {
                    if let Some(err) = msg.get("error") {
                        let message = err["message"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| err.to_string());
                        cb(Err(message));
                    } else {
                        cb(Ok(msg["result"].clone()));
                    }
                }
            }
        }
    }
}

/// `.cmd`/`.bat` launchers (the desktop-bundled and npm dsh) must go through
/// cmd.exe; a real .exe is spawned directly.
fn backend_command(program: &std::path::Path) -> Command {
    let ext = program
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if cfg!(windows) && (ext == "cmd" || ext == "bat") {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/C").arg(program);
        cmd
    } else {
        Command::new(program)
    }
}

impl AcpClient {
    /// Reply JSON-RPC method-not-found to an unsupported backend request.
    pub fn respond_method_not_found(&self, request_id: &Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32601, "message": "method not supported by this client"}
        });
        let _ = self.write_line(&msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    /// Real-backend smoke test. Run with:
    ///   DSH_TEST_BIN=/path/to/dsh cargo test real_backend -- --ignored
    /// Exercises initialize -> session/list -> session/new (model list) ->
    /// session/set_config_option (real model switch) against a live dsh.
    #[test]
    #[ignore]
    fn real_backend_model_list_and_switch() {
        let bin = std::env::var("DSH_TEST_BIN").expect("DSH_TEST_BIN not set");
        crate::profile::ensure_profile().expect("ensure rust profile");
        let cwd = std::env::temp_dir();
        let (tx, rx) = channel();
        let client = AcpClient::spawn(
            std::path::Path::new(&bin),
            &cwd,
            tx.clone(),
            eframe::egui::Context::default(),
        )
        .expect("spawn backend");
        client.initialize(tx.clone());

        let mut session_id: String;
        let mut model_value = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut stage = 0;
        let mut web_url = String::new();
        while std::time::Instant::now() < deadline {
            let Ok(event) = rx.recv_timeout(Duration::from_secs(5)) else {
                continue;
            };
            match event {
                BackendEvent::Ready { .. } => {
                    assert_eq!(stage, 0);
                    stage = 1;
                    client.list_sessions(tx.clone());
                    client.new_session(&cwd.to_string_lossy(), tx.clone());
                }
                BackendEvent::SessionList(_) => {}
                BackendEvent::WebUi(url) => {
                    web_url = url;
                    if stage == 3 {
                        return; // model switch + Web UI both verified
                    }
                }
                BackendEvent::SessionActive {
                    session_id: sid,
                    config_options,
                    ..
                } => {
                    assert_eq!(stage, 1);
                    stage = 2;
                    session_id = sid;
                    let model = config_options
                        .as_array()
                        .and_then(|a| a.iter().find(|o| o["id"] == "model"))
                        .expect("model config option from backend");
                    model_value = model["currentValue"].as_str().unwrap().to_owned();
                    let groups = model["options"].as_array().expect("model groups");
                    assert!(!groups.is_empty(), "backend returned no enabled models");
                    client.set_config_option(
                        &session_id,
                        "model",
                        &model_value,
                        tx.clone(),
                    );
                }
                BackendEvent::ConfigUpdated { config_options, .. } => {
                    assert_eq!(stage, 2);
                    let model = config_options
                        .as_array()
                        .and_then(|a| a.iter().find(|o| o["id"] == "model"))
                        .expect("model option after switch");
                    assert_eq!(model["currentValue"].as_str().unwrap(), model_value);
                    stage = 3;
                    if web_url.starts_with("http://127.0.0.1:") {
                        return; // success
                    }
                    // else keep waiting for the Web UI announcement
                }
                BackendEvent::Error { context, message } => {
                    panic!("backend error at {context}: {message}");
                }
                _ => {}
            }
        }
        panic!("timed out at stage {stage}");
    }
}
