//! Markdown-lite for assistant messages: a hand-written subset
//! (headings, bold/italic, inline code, fenced code with language
//! label + copy button, lists, quotes, hairlines, links) rendered
//! with egui LayoutJobs. No dependency, and streaming-tolerant:
//! an unclosed fence renders as a code block to end-of-text, and
//! unclosed inline markers render literally instead of vanishing.

use crate::ui_theme::{
    accent_text, extreme_bg, faint_bg, glyph, hairline, icon_text, open_url, strong_font_id,
    text_primary, text_secondary, text_tertiary, RADIUS_L, RADIUS_M, SPACE_S, SPACE_XS,
    TEXT_BODY, TEXT_BODY_LINE, TEXT_CAPTION, TEXT_SUBTITLE, TEXT_TITLE, TEXT_UI,
};
use eframe::egui;

#[derive(Debug, PartialEq)]
enum Block {
    Heading(u8, String),
    Paragraph(String),
    Code { lang: String, code: String },
    Quote(String),
    ListItem { indent: usize, marker: String, text: String },
    Rule,
}

#[derive(Debug, PartialEq, Clone)]
struct Segment {
    text: String,
    bold: bool,
    italic: bool,
    code: bool,
    link: Option<String>,
}

impl Segment {
    fn plain(text: &str, bold: bool, italic: bool) -> Self {
        Self {
            text: text.to_owned(),
            bold,
            italic,
            code: false,
            link: None,
        }
    }
}

fn heading_level(line: &str) -> Option<(u8, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
        Some((hashes as u8, line[hashes + 1..].trim()))
    } else {
        None
    }
}

fn list_item(line: &str) -> Option<(usize, String, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[indent..];
    let level = (indent / 2).min(3);
    for marker in ["- ", "* ", "+ "] {
        if let Some(text) = rest.strip_prefix(marker) {
            return Some((level, "•".to_owned(), text));
        }
    }
    // Ordered: "1. text" / "2) text"
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 3 {
        let after = &rest[digits..];
        if let Some(text) = after.strip_prefix(". ").or_else(|| after.strip_prefix(") ")) {
            return Some((level, format!("{}.", &rest[..digits]), text));
        }
    }
    None
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3
        && (t.chars().all(|c| c == '-')
            || t.chars().all(|c| c == '*')
            || t.chars().all(|c| c == '_'))
}

fn starts_block(line: &str) -> bool {
    line.trim_start().starts_with("```")
        || heading_level(line).is_some()
        || is_rule(line)
        || line.trim_start().starts_with("> ")
        || line.trim() == ">"
        || list_item(line).is_some()
}

fn parse_blocks(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.trim().to_owned();
            let mut code = Vec::new();
            i += 1;
            // Unclosed fence (streaming): everything left is code.
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i]);
                i += 1;
            }
            i += 1; // closing fence, or one past the end
            blocks.push(Block::Code {
                lang,
                code: code.join("\n"),
            });
            continue;
        }
        if let Some((level, title)) = heading_level(line) {
            blocks.push(Block::Heading(level, title.to_owned()));
            i += 1;
            continue;
        }
        if is_rule(line) {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }
        if trimmed.starts_with('>') {
            let mut quote = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                quote.push(
                    lines[i]
                        .trim_start()
                        .trim_start_matches('>')
                        .trim_start()
                        .to_owned(),
                );
                i += 1;
            }
            blocks.push(Block::Quote(quote.join("\n")));
            continue;
        }
        if let Some((indent, marker, item)) = list_item(line) {
            blocks.push(Block::ListItem {
                indent,
                marker,
                text: item.to_owned(),
            });
            i += 1;
            continue;
        }
        // Paragraph: until a blank line or another block starts.
        let mut para = vec![line];
        i += 1;
        while i < lines.len() && !lines[i].trim().is_empty() && !starts_block(lines[i]) {
            para.push(lines[i]);
            i += 1;
        }
        blocks.push(Block::Paragraph(para.join("\n")));
    }
    blocks
}

fn parse_inline_into(s: &str, bold: bool, italic: bool, out: &mut Vec<Segment>) {
    let mut rest = s;
    while !rest.is_empty() {
        // Earliest special marker.
        let mut earliest: Option<(usize, &str)> = None;
        for marker in ["**", "`", "[", "*", "\\"] {
            if let Some(pos) = rest.find(marker) {
                if earliest.map(|(p, _)| pos < p).unwrap_or(true) {
                    earliest = Some((pos, marker));
                }
            }
        }
        let Some((pos, marker)) = earliest else {
            out.push(Segment::plain(rest, bold, italic));
            return;
        };
        if pos > 0 {
            out.push(Segment::plain(&rest[..pos], bold, italic));
            rest = &rest[pos..];
            continue;
        }
        match marker {
            "\\" if rest.len() > 1 => {
                let ch = rest[1..].chars().next().unwrap();
                out.push(Segment::plain(&ch.to_string(), bold, italic));
                rest = &rest[1 + ch.len_utf8()..];
            }
            "**" => {
                if let Some(end) = rest[2..].find("**") {
                    if end > 0 {
                        parse_inline_into(&rest[2..2 + end], true, italic, out);
                        rest = &rest[2 + end + 2..];
                        continue;
                    }
                }
                out.push(Segment::plain("**", bold, italic));
                rest = &rest[2..];
            }
            "`" => {
                if let Some(end) = rest[1..].find('`') {
                    if end > 0 && !rest[1..1 + end].contains('\n') {
                        out.push(Segment {
                            text: rest[1..1 + end].to_owned(),
                            bold,
                            italic,
                            code: true,
                            link: None,
                        });
                        rest = &rest[1 + end + 1..];
                        continue;
                    }
                }
                out.push(Segment::plain("`", bold, italic));
                rest = &rest[1..];
            }
            "[" => {
                let parsed = (|| {
                    let close = rest.find("](")?;
                    let url_end = rest[close + 2..].find(')')? + close + 2;
                    let url = &rest[close + 2..url_end];
                    if url.is_empty() || url.contains(char::is_whitespace) {
                        return None;
                    }
                    Some((rest[1..close].to_owned(), url.to_owned(), url_end + 1))
                })();
                match parsed {
                    Some((label, url, consumed)) => {
                        out.push(Segment {
                            text: label,
                            bold,
                            italic,
                            code: false,
                            link: Some(url),
                        });
                        rest = &rest[consumed..];
                    }
                    None => {
                        out.push(Segment::plain("[", bold, italic));
                        rest = &rest[1..];
                    }
                }
            }
            "*" => {
                if let Some(end) = rest[1..].find('*') {
                    let inner = &rest[1..1 + end];
                    if end > 0 && !inner.contains('\n') && !inner.starts_with(' ') {
                        parse_inline_into(inner, bold, true, out);
                        rest = &rest[1 + end + 1..];
                        continue;
                    }
                }
                out.push(Segment::plain("*", bold, italic));
                rest = &rest[1..];
            }
            _ => {
                out.push(Segment::plain(rest, bold, italic));
                return;
            }
        }
    }
}

fn parse_inline(s: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    parse_inline_into(s, false, false, &mut out);
    out.into_iter().filter(|seg| !seg.text.is_empty()).collect()
}

fn segment_format(seg: &Segment, size: f32, dark: bool) -> egui::TextFormat {
    let color = if seg.link.is_some() {
        accent_text(dark)
    } else {
        text_primary(dark)
    };
    let font_id = if seg.code {
        egui::FontId::monospace(size - 1.0)
    } else if seg.bold {
        strong_font_id(size)
    } else {
        egui::FontId::proportional(size)
    };
    egui::TextFormat {
        font_id,
        line_height: Some(if size >= TEXT_BODY {
            TEXT_BODY_LINE
        } else {
            size + 8.0
        }),
        color,
        background: if seg.code {
            faint_bg(dark)
        } else {
            egui::Color32::TRANSPARENT
        },
        background_corner_radius: egui::CornerRadius::same(4),
        italics: seg.italic,
        underline: if seg.link.is_some() {
            egui::Stroke::new(1.0, accent_text(dark))
        } else {
            egui::Stroke::NONE
        },
        ..Default::default()
    }
}

/// Inline text as one selectable LayoutJob; when it contains links,
/// fall back to wrapped run widgets so links stay clickable.
fn inline_ui(ui: &mut egui::Ui, text: &str, size: f32, dark: bool) {
    let segments = parse_inline(text);
    if !segments.iter().any(|s| s.link.is_some()) {
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = ui.available_width();
        for seg in &segments {
            job.append(&seg.text, 0.0, segment_format(seg, size, dark));
        }
        ui.add(egui::Label::new(job).selectable(true).wrap());
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for seg in &segments {
            if let Some(url) = &seg.link {
                if ui
                    .link(
                        egui::RichText::new(&seg.text)
                            .size(size)
                            .color(accent_text(dark)),
                    )
                    .on_hover_text(url)
                    .clicked()
                {
                    open_url(url);
                }
            } else {
                // Chunk long runs so wrapping still works beside links.
                for chunk in chunk_text(&seg.text) {
                    let mut job = egui::text::LayoutJob::default();
                    job.append(&chunk, 0.0, segment_format(seg, size, dark));
                    ui.add(egui::Label::new(job).selectable(true));
                }
            }
        }
    });
}

fn chunk_text(text: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if ch == ' ' || current.chars().count() >= 16 {
            chunks.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Render one assistant message body. `id_base` keeps code-block
/// scroll areas stable per message.
pub fn markdown_ui(ui: &mut egui::Ui, text: &str, id_base: usize) {
    let dark = ui.visuals().dark_mode;
    let blocks = parse_blocks(text);
    let last = blocks.len().saturating_sub(1);
    for (idx, block) in blocks.iter().enumerate() {
        match block {
            Block::Heading(level, title) => {
                let size = match level {
                    1 => TEXT_TITLE,
                    2 => TEXT_SUBTITLE,
                    _ => TEXT_BODY,
                };
                let mut job = egui::text::LayoutJob::default();
                job.wrap.max_width = ui.available_width();
                for seg in parse_inline(title) {
                    let mut fmt = segment_format(&seg, size, dark);
                    fmt.font_id = strong_font_id(size);
                    job.append(&seg.text, 0.0, fmt);
                }
                if idx > 0 {
                    ui.add_space(SPACE_S);
                }
                ui.add(egui::Label::new(job).selectable(true).wrap());
            }
            Block::Paragraph(para) => inline_ui(ui, para, TEXT_BODY, dark),
            Block::Code { lang, code } => {
                egui::Frame::new()
                    .fill(extreme_bg(dark))
                    .corner_radius(RADIUS_L)
                    .stroke(egui::Stroke::new(1.0, hairline(dark)))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(if lang.is_empty() {
                                    "code"
                                } else {
                                    lang.as_str()
                                })
                                .size(TEXT_CAPTION)
                                .color(text_tertiary(dark)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .small_button(icon_text(glyph::COPY, "複製"))
                                        .on_hover_text("複製程式碼")
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(code.clone());
                                    }
                                },
                            );
                        });
                        egui::ScrollArea::horizontal()
                            .id_salt(("md-code", id_base, idx))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(code)
                                            .monospace()
                                            .size(TEXT_UI)
                                            .color(text_secondary(dark)),
                                    )
                                    .selectable(true),
                                );
                            });
                    });
            }
            Block::Quote(quote) => {
                let response = egui::Frame::new()
                    .fill(faint_bg(dark))
                    .corner_radius(RADIUS_M)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        inline_ui(ui, quote, TEXT_BODY, dark);
                    })
                    .response;
                // Accent bar on the left edge, painted over the frame.
                let rect = response.rect;
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
                    RADIUS_M,
                    accent_text(dark),
                );
            }
            Block::ListItem {
                indent,
                marker,
                text,
            } => {
                ui.horizontal_top(|ui| {
                    ui.add_space(*indent as f32 * 16.0 + SPACE_XS);
                    ui.label(
                        egui::RichText::new(marker)
                            .size(TEXT_BODY)
                            .color(text_tertiary(dark)),
                    );
                    ui.vertical(|ui| inline_ui(ui, text, TEXT_BODY, dark));
                });
            }
            Block::Rule => {
                ui.add_space(SPACE_XS);
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 1.0),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(rect, 0.0, hairline(dark));
                ui.add_space(SPACE_XS);
            }
        }
        if idx != last {
            ui.add_space(10.0); // paragraph gap
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_parse_and_streaming_fence_is_tolerated() {
        let blocks = parse_blocks(
            "# 標題\n\n一段 **粗體** 文字\n\n- 項目一\n- 項目二\n\n> 引用\n\n---\n\n```rust\nfn main() {}\n",
        );
        assert_eq!(blocks[0], Block::Heading(1, "標題".to_owned()));
        assert!(matches!(blocks[1], Block::Paragraph(_)));
        assert!(matches!(blocks[2], Block::ListItem { .. }));
        assert!(matches!(blocks[4], Block::Quote(_)));
        assert_eq!(blocks[5], Block::Rule);
        // Unclosed fence: rest is code, nothing lost.
        assert_eq!(
            blocks[6],
            Block::Code {
                lang: "rust".to_owned(),
                code: "fn main() {}".to_owned()
            }
        );
    }

    #[test]
    fn inline_bold_code_link_and_unclosed_markers() {
        let segs = parse_inline("a **b** `c` [d](https://example.com) **未閉合");
        assert!(segs.iter().any(|s| s.text == "b" && s.bold));
        assert!(segs.iter().any(|s| s.text == "c" && s.code));
        assert!(segs
            .iter()
            .any(|s| s.text == "d" && s.link.as_deref() == Some("https://example.com")));
        // Unclosed bold stays literal, text is not swallowed.
        assert!(segs.iter().any(|s| s.text.contains("未閉合")));
        assert!(segs.iter().any(|s| s.text == "**"));
    }
}
