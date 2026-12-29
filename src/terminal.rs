//! A real (pipe-based) terminal panel.
//!
//! This spawns an actual shell process — PowerShell on Windows
//! (`powershell.exe -NoLogo -NoProfile -Command -`), falling back to
//! `cmd.exe /Q`; `$SHELL` or `/bin/sh` elsewhere — and wires its
//! stdin/stdout/stderr to the UI. Commands really run; output is the
//! process's real output with ANSI escape sequences stripped and
//! non-UTF-8 bytes decoded lossily (so a legacy-codepage shell cannot
//! kill the reader thread).
//!
//! The `-Command -` matters: per Microsoft's `about_PowerShell_exe`,
//! with `-Command -` the command text is read from redirected stdin
//! and "parsed and executed one statement at a time, as though they
//! were typed at the PowerShell command prompt". Without it, a
//! long-lived piped stdin is not executed line-by-line (input sits in
//! the pipe until EOF), so commands appear to do nothing.
//!
//! Honest limitations: this is **not** a PTY/ConPTY. There is no terminal
//! size negotiation, no raw-mode input, and no real SIGINT delivery to a
//! foreground child on Windows. Full-screen interactive programs (vim,
//! less, top, REPLs that require a TTY) will not work properly. Ordinary
//! line-oriented commands — git, pnpm, `dsh plugin ...`, builds, scripts —
//! work fine. The Ctrl+C button therefore terminates and restarts the
//! shell (labelled as such in the UI) instead of pretending to signal it.

use crate::ui_theme::{
    extreme_bg, glyph, hairline, icon_label_job, icon_text, strong_text, warning_text,
    RADIUS_L,
    TEXT_CAPTION, TEXT_UI,
};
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
            Ok((mut child, shell_name, prompt, init_line)) => {
                self.shell_name = shell_name;
                self.prompt = prompt;
                self.stdin = child.stdin.take();
                // Silent startup line (e.g. UTF-8 console encoding for
                // PowerShell): written straight to the pipe, never
                // echoed by the UI, and chosen to produce no output.
                // Writing before the shell is ready is fine — the pipe
                // buffers it. A failure here is still reported.
                let mut init_failure = None;
                if let Some(init) = init_line {
                    if let Some(stdin) = &mut self.stdin {
                        if let Err(e) =
                            writeln!(stdin, "{init}").and_then(|()| stdin.flush())
                        {
                            init_failure = Some(format!("[初始化送出失敗：{e}]"));
                        }
                    }
                }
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
                if let Some(msg) = init_failure {
                    self.push_line(msg);
                }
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
        // Never swallow write errors: a broken pipe / dead shell must
        // be visible in the output, not look like "command ignored".
        let failure = match &mut self.stdin {
            Some(stdin) => writeln!(stdin, "{line}")
                .and_then(|()| stdin.flush())
                .err()
                .map(|e| format!("[送出失敗：{e}（shell 可能已結束，可用 Ctrl+C 按鈕重啟）]")),
            None => Some(
                "[送出失敗：shell 已結束，請按「重新啟動」或 Ctrl+C 按鈕重啟]".to_owned(),
            ),
        };
        if let Some(msg) = failure {
            self.push_line(msg);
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
            ui.label(icon_text(glyph::COMMAND_PROMPT, "終"));
            ui.label(
                strong_text(if self.shell_name.is_empty() {
                    "終端機".to_owned()
                } else {
                    self.shell_name.clone()
                })
                .size(TEXT_UI),
            );
            ui.label(
                egui::RichText::new(self.cwd.display().to_string())
                    .size(TEXT_CAPTION)
                    .weak(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button(icon_label_job(
                        glyph::CLEAR,
                        "清",
                        "清除",
                        TEXT_UI,
                        ui.visuals().text_color(),
                    ))
                    .clicked()
                {
                    self.output_lines.clear();
                    self.output_dirty = true;
                }
                if self.exit_status.is_none()
                    && ui
                        .button(icon_label_job(
                            glyph::STOP,
                            "停",
                            "Ctrl+C（重啟 shell）",
                            TEXT_UI,
                            ui.visuals().text_color(),
                        ))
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
        egui::Frame::new()
            .fill(extreme_bg(ui.visuals().dark_mode))
            .corner_radius(RADIUS_L)
            .stroke(egui::Stroke::new(
                1.0,
                hairline(ui.visuals().dark_mode),
            ))
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .max_height((output_height - 16.0).max(64.0))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&self.output_text).monospace(),
                            )
                            .selectable(true)
                            .wrap(),
                        );
                    });
            });

        if let Some(status) = self.exit_status.clone() {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&status)
                        .color(warning_text(ui.visuals().dark_mode)),
                );
                if ui
                    .button(icon_label_job(
                        glyph::REFRESH,
                        "↻",
                        "重新啟動",
                        TEXT_UI,
                        ui.visuals().text_color(),
                    ))
                    .clicked()
                {
                    let cwd = self.cwd.clone();
                    self.start(cwd, ctx);
                }
            });
            return;
        }

        ui.horizontal(|ui| {
            ui.label(strong_text(self.prompt.clone()).size(TEXT_UI));
            // Reserve room for the 送出 button: desired_width(INFINITY)
            // makes the edit take the whole row and pushes the button
            // off-screen, leaving no clickable submit path.
            let button_reserve = 72.0;
            let edit_width = (ui.available_width()
                - button_reserve
                - ui.spacing().item_spacing.x)
                .max(80.0);
            let edit = egui::TextEdit::singleline(&mut self.input)
                .hint_text("輸入指令，Enter 送出（上下鍵切換歷史）")
                .desired_width(edit_width)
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

            // A singleline TextEdit surrenders focus on Enter, so by
            // the time we check, has_focus() is already false that
            // frame; egui's idiom is lost_focus() && Enter. Accept
            // either so Enter works regardless.
            let enter = (response.lost_focus() || response.has_focus())
                && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if enter
                || ui
                    .button(icon_label_job(
                        glyph::SEND,
                        "送",
                        "送出",
                        TEXT_UI,
                        ui.visuals().text_color(),
                    ))
                    .clicked()
            {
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
                // Keep typing after either Enter or the 送出 button.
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
        let mut reader = BufReader::new(reader);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(decode_line(&buf)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            }
        }
    });
}

/// Decode one raw output line. Lossy UTF-8 on purpose: a shell still
/// emitting a legacy codepage (e.g. Big5/cp950) must show replacement
/// characters, not kill the reader thread the way `BufRead::lines`
/// (strict UTF-8) would — that failure looks exactly like "commands
/// do nothing". Progress output often rewrites via `\r`; keep only
/// the final segment, then strip ANSI escapes.
fn decode_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches(['\r', '\n']);
    let segment = text.rsplit('\r').next().unwrap_or_default();
    strip_ansi(segment)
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

/// Silent PowerShell startup line: UTF-8 in/out so Chinese commands
/// and output are not mangled by the legacy console codepage
/// (cp950 on zh-TW). Assignments produce no output; the try/catch
/// guards keep a no-console process (CREATE_NO_WINDOW) from printing
/// an error if a setter refuses. `$OutputEncoding` additionally
/// governs what PowerShell pipes into native executables.
#[cfg(windows)]
const POWERSHELL_INIT: &str = "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}; \
     try { [Console]::InputEncoding=[System.Text.Encoding]::UTF8 } catch {}; \
     $OutputEncoding=[System.Text.Encoding]::UTF8";

/// Returns (child, display name, prompt label, silent init line).
fn spawn_shell(
    cwd: &Path,
) -> std::io::Result<(Child, String, String, Option<&'static str>)> {
    #[cfg(windows)]
    {
        // PowerShell first; only fall back to cmd if it can't start.
        // -Command - : read commands from redirected stdin and execute
        // them one statement at a time (about_PowerShell_exe). Without
        // it, piped stdin is not executed line-by-line and commands
        // appear to do nothing until EOF. -NoProfile keeps startup
        // deterministic (a broken/slow profile can't wedge the panel).
        let mut ps = base_command("powershell.exe", cwd);
        ps.args(["-NoLogo", "-NoProfile", "-Command", "-"]);
        match ps.spawn() {
            Ok(child) => {
                return Ok((
                    child,
                    "PowerShell".to_owned(),
                    "PS>".to_owned(),
                    Some(POWERSHELL_INIT),
                ))
            }
            Err(_) => {
                let mut cmd = base_command("cmd.exe", cwd);
                // /Q: don't echo commands back (the UI already echoes).
                // cmd executes piped stdin line-by-line as-is. No
                // `chcp 65001` init: under CREATE_NO_WINDOW there is
                // no console for it to retarget, so it would at best
                // do nothing and at worst print an error into the
                // output; the lossy decoder covers its legacy-codepage
                // output instead. This path is only a fallback anyway.
                cmd.arg("/Q");
                let child = cmd.spawn()?;
                return Ok((child, "cmd".to_owned(), ">".to_owned(), None));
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
        Ok((child, name, "$".to_owned(), None))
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

    /// Submitting with no live shell must surface an error line in
    /// the output instead of silently swallowing the command.
    #[test]
    fn submit_without_shell_reports_error() {
        let mut term = Terminal::new();
        assert!(term.stdin.is_none());
        term.submit("echo hi");
        assert!(
            term.output_lines.iter().any(|l| l.contains("送出失敗")),
            "no error line reported: {:?}",
            term.output_lines
        );
    }

    #[test]
    fn decode_line_is_lossy_and_strips_cr_and_ansi() {
        // Big5 bytes for 中文 are invalid UTF-8: must decode lossily,
        // not error out and kill the reader.
        let big5 = [0xA4, 0xA4, 0xA4, 0xE5, b'\r', b'\n'];
        let decoded = decode_line(&big5);
        assert!(decoded.contains('\u{fffd}'), "got {decoded:?}");
        assert_eq!(decode_line("progress\rdone\r\n".as_bytes()), "done");
        assert_eq!(decode_line("\u{1b}[32mok\u{1b}[0m\n".as_bytes()), "ok");
        assert_eq!(decode_line("中文\n".as_bytes()), "中文");
        assert_eq!(decode_line(b"\r\n"), "");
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
