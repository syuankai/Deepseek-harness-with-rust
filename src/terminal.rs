//! A real (pipe-based) terminal panel.
//!
//! This spawns an actual shell process — PowerShell on Windows
//! (`powershell.exe -NoLogo`), falling back to `cmd.exe`; `$SHELL` or
//! `/bin/sh` elsewhere — and wires its stdin/stdout/stderr to the UI.
//! Commands really run; output is the process's real output with ANSI
//! escape sequences stripped.
//!
//! Honest limitations: this is **not** a PTY/ConPTY. There is no terminal
//! size negotiation, no raw-mode input, and no real SIGINT delivery to a
//! foreground child on Windows. Full-screen interactive programs (vim,
//! less, top, REPLs that require a TTY) will not work properly. Ordinary
//! line-oriented commands — git, pnpm, `dsh plugin ...`, builds, scripts —
//! work fine. The Ctrl+C button therefore terminates and restarts the
//! shell (labelled as such in the UI) instead of pretending to signal it.

use eframe::egui;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};

const MAX_OUTPUT_LINES: usize = 2000;
const MAX_HISTORY: usize = 100;

pub struct Terminal {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Option<Receiver<String>>,
    output_lines: Vec<String>,
    /// Cached join of `output_lines` so each frame renders one label
    /// instead of thousands.
    output_text: String,
    output_dirty: bool,
    input: String,
    history: Vec<String>,
    history_idx: Option<usize>,
    shell_name: String,
    prompt: String,
    cwd: PathBuf,
    started: bool,
    exit_status: Option<String>,
}

impl Terminal {
    pub fn new() -> Self {
        Self {
            child: None,
            stdin: None,
            rx: None,
            output_lines: Vec::new(),
            output_text: String::new(),
            output_dirty: false,
            input: String::new(),
            history: Vec::new(),
            history_idx: None,
            shell_name: String::new(),
            prompt: "$".to_owned(),
            cwd: PathBuf::new(),
            started: false,
            exit_status: None,
        }
    }

    /// Start the shell on first call (in `cwd`); later calls are no-ops.
    pub fn ensure_started(&mut self, cwd: &Path, ctx: &egui::Context) {
        if self.started {
            return;
        }
        self.started = true;
        self.start(cwd.to_path_buf(), ctx);
    }

    fn start(&mut self, cwd: PathBuf, ctx: &egui::Context) {
        self.cwd = cwd;
        self.exit_status = None;
        match spawn_shell(&self.cwd) {
            Ok((mut child, shell_name, prompt)) => {
                self.shell_name = shell_name;
                self.prompt = prompt;
                self.stdin = child.stdin.take();
                let (tx, rx) = channel::<String>();
                if let Some(stdout) = child.stdout.take() {
                    spawn_reader(stdout, tx.clone(), ctx.clone());
                }
                if let Some(stderr) = child.stderr.take() {
                    spawn_reader(stderr, tx, ctx.clone());
                }
                self.rx = Some(rx);
                self.child = Some(child);
                self.push_line(format!(
                    "[{} 已啟動，工作目錄 {}]",
                    self.shell_name,
                    self.cwd.display()
                ));
            }
            Err(e) => {
                self.exit_status = Some(format!("無法啟動 shell：{e}"));
                self.push_line(format!("[無法啟動 shell：{e}]"));
            }
        }
    }

    fn push_line(&mut self, line: String) {
        self.output_lines.push(line);
        if self.output_lines.len() > MAX_OUTPUT_LINES {
            let excess = self.output_lines.len() - MAX_OUTPUT_LINES;
            self.output_lines.drain(..excess);
        }
        self.output_dirty = true;
    }

    /// Drain pending output lines from the reader threads; also notice
    /// when the shell process has exited.
    fn poll(&mut self) {
        let lines: Vec<String> = match &self.rx {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        };
        for line in lines {
            self.push_line(line);
        }
        if self.exit_status.is_none() {
            if let Some(child) = &mut self.child {
                if let Ok(Some(status)) = child.try_wait() {
                    // Give reader threads a final drain before reporting.
                    let lines: Vec<String> = match &self.rx {
                        Some(rx) => rx.try_iter().collect(),
                        None => Vec::new(),
                    };
                    for line in lines {
                        self.push_line(line);
                    }
                    self.exit_status = Some(format!("shell 已結束（{status}）"));
                    self.stdin = None;
                }
            }
        }
    }

    fn submit(&mut self, line: &str) {
        self.push_line(format!("{} {line}", self.prompt));
        if let Some(stdin) = &mut self.stdin {
            let _ = writeln!(stdin, "{line}");
            let _ = stdin.flush();
        }
    }

    /// Pipe mode has no SIGINT to give: kill the shell and start a fresh
    /// one in the same directory, saying so in the output.
    fn interrupt_and_restart(&mut self, ctx: &egui::Context) {
        self.push_line(
            "[Ctrl+C：管線模式無法送出 SIGINT，已終止目前 shell 並重新啟動]".to_owned(),
        );
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.stdin = None;
        self.rx = None;
        let cwd = self.cwd.clone();
        self.start(cwd, ctx);
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll();
        if self.output_dirty {
            self.output_text = self.output_lines.join("\n");
            self.output_dirty = false;
        }

        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(if self.shell_name.is_empty() {
                    "終端機".to_owned()
                } else {
                    self.shell_name.clone()
                })
                .strong(),
            );
            ui.label(
                egui::RichText::new(self.cwd.display().to_string())
                    .small()
                    .weak(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("清除").clicked() {
                    self.output_lines.clear();
                    self.output_dirty = true;
                }
                if self.exit_status.is_none()
                    && ui
                        .button("Ctrl+C（重啟 shell）")
                        .on_hover_text(
                            "管線終端無法送 SIGINT；按下會終止目前 shell 並在同一目錄重新啟動",
                        )
                        .clicked()
                {
                    self.interrupt_and_restart(ctx);
                }
            });
        });
        ui.separator();

        let input_height = 34.0;
        let output_height = (ui.available_height() - input_height - 8.0).max(80.0);
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height(output_height)
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&self.output_text).monospace())
                        .selectable(true)
                        .wrap(),
                );
            });

        if let Some(status) = self.exit_status.clone() {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&status)
                        .color(egui::Color32::from_rgb(255, 170, 120)),
                );
                if ui.button("重新啟動").clicked() {
                    let cwd = self.cwd.clone();
                    self.start(cwd, ctx);
                }
            });
            return;
        }

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&self.prompt).monospace().strong());
            let edit = egui::TextEdit::singleline(&mut self.input)
                .hint_text("輸入指令，Enter 送出（↑/↓ 歷史）")
                .desired_width(f32::INFINITY)
                .font(egui::TextStyle::Monospace);
            let response = ui.add(edit);

            if response.has_focus() {
                if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                    self.history_move(-1);
                }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                    self.history_move(1);
                }
            }

            let enter = response.has_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if enter || ui.button("送出").clicked() {
                let line = std::mem::take(&mut self.input);
                let trimmed = line.trim();
                if !trimmed.is_empty()
                    && self.history.last().map(String::as_str) != Some(trimmed)
                {
                    self.history.push(trimmed.to_owned());
                    if self.history.len() > MAX_HISTORY {
                        self.history.remove(0);
                    }
                }
                self.history_idx = None;
                self.submit(&line);
                response.request_focus();
            }
        });
    }

    fn history_move(&mut self, delta: i32) {
        if self.history.is_empty() {
            return;
        }
        let len = self.history.len() as i32;
        let next = match self.history_idx {
            None if delta < 0 => len - 1,
            None => return,
            Some(idx) => idx as i32 + delta,
        };
        if next < 0 {
            self.history_idx = Some(0);
        } else if next >= len {
            self.history_idx = None;
            self.input.clear();
            return;
        } else {
            self.history_idx = Some(next as usize);
        }
        if let Some(idx) = self.history_idx {
            self.input = self.history[idx].clone();
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    reader: R,
    tx: Sender<String>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            match line {
                Ok(raw) => {
                    // Progress output often rewrites via \r; keep the
                    // final segment, then strip ANSI escapes.
                    let segment = raw.rsplit('\r').next().unwrap_or_default();
                    if tx.send(strip_ansi(segment)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
                Err(_) => break,
            }
        }
    });
}

/// Remove ANSI/VT escape sequences (CSI, OSC, and single-char escapes).
fn strip_ansi(text: &str) -> String {
    if !text.contains('\u{1b}') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: ESC [ params/intermediates ... final byte @..=~
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: ESC ] ... terminated by BEL or ESC \
            Some(']') => {
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if c == '\u{7}' || (prev == '\u{1b}' && c == '\\') {
                        break;
                    }
                    prev = c;
                }
            }
            // Other escape sequences: swallow the following char.
            Some(_) => {}
            None => {}
        }
    }
    out
}

fn base_command(program: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Returns (child, display name, prompt label).
fn spawn_shell(cwd: &Path) -> std::io::Result<(Child, String, String)> {
    #[cfg(windows)]
    {
        // PowerShell first; only fall back to cmd if it can't start.
        let mut ps = base_command("powershell.exe", cwd);
        ps.arg("-NoLogo");
        match ps.spawn() {
            Ok(child) => return Ok((child, "PowerShell".to_owned(), "PS>".to_owned())),
            Err(_) => {
                let mut cmd = base_command("cmd.exe", cwd);
                // /Q: don't echo commands back (the UI already echoes).
                cmd.arg("/Q");
                let child = cmd.spawn()?;
                return Ok((child, "cmd".to_owned(), ">".to_owned()));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        let name = Path::new(&shell)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| shell.clone());
        let child = base_command(&shell, cwd).spawn()?;
        Ok((child, name, "$".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_escapes() {
        assert_eq!(strip_ansi("\u{1b}[32mok\u{1b}[0m"), "ok");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}text"), "text");
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("中文\u{1b}[1m粗體\u{1b}[0m"), "中文粗體");
    }

    /// Real pipe test: spawn the platform shell, run echo, see its output.
    #[test]
    fn runs_real_shell_command() {
        let mut term = Terminal::new();
        let ctx = egui::Context::default();
        term.ensure_started(&std::env::temp_dir(), &ctx);
        assert!(term.exit_status.is_none(), "shell failed to start");
        term.submit("echo hello-terminal-test");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = false;
        while std::time::Instant::now() < deadline {
            term.poll();
            if term
                .output_lines
                .iter()
                .any(|l| l.trim() == "hello-terminal-test")
            {
                seen = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(seen, "echo output not received: {:?}", term.output_lines);
    }
}
