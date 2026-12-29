//! Shared Fluent 2 / WinUI design tokens and painting helpers.
//!
//! One home for the palette (blue-grey temperature, not neutral grey),
//! the elevation ladder, icon-font access and semibold text, so
//! main/files/plugins/terminal all draw from the same tokens instead
//! of hard-coding greys per module. Everything here is cheap: flat
//! fills, alpha overlays and small gradient meshes — no blur, no
//! extra dependencies, fonts stay memory-mapped system fonts.

use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};

// ---- radius ladder (concentric: inner = outer - padding) ----
// controls 4-6, rows 8, cards/menus 12, composer 16, modal 20.
pub const RADIUS_S: f32 = 4.0;
pub const RADIUS_CONTROL: f32 = 6.0;
pub const RADIUS_M: f32 = 8.0;
pub const RADIUS_L: f32 = 12.0;
pub const RADIUS_XL: f32 = 16.0;
pub const RADIUS_MODAL: f32 = 20.0;
pub const RADIUS_PILL: f32 = 100.0;

// ---- spacing grid: 4 / 8 / 12 / 16 / 20 / 24 / 32 ----
pub const SPACE_XS: f32 = 4.0;
pub const SPACE_S: f32 = 8.0;
pub const SPACE_M: f32 = 12.0;
pub const SPACE_L: f32 = 16.0;
pub const SPACE_20: f32 = 20.0;
pub const SPACE_XL: f32 = 24.0;
pub const SPACE_XXL: f32 = 32.0;

// ---- type ladder (no magic half sizes) ----
pub const TEXT_DISPLAY: f32 = 32.0;
pub const TEXT_TITLE: f32 = 20.0;
pub const TEXT_SUBTITLE: f32 = 16.0;
pub const TEXT_BODY: f32 = 15.0; // message body, line height 24
pub const TEXT_BODY_LINE: f32 = 24.0;
pub const TEXT_UI: f32 = 14.0;
pub const TEXT_CAPTION: f32 = 12.0;
pub const TEXT_MICRO: f32 = 11.0;

// ---- layout ----
pub const SIDEBAR_WIDTH: f32 = 264.0;
pub const RAIL_WIDTH: f32 = 60.0;
pub const CONTENT_WIDTH: f32 = 760.0;
pub const TOP_BAR_HEIGHT: f32 = 48.0;
pub const NAV_ROW_HEIGHT: f32 = 36.0;
pub const CONV_ROW_HEIGHT: f32 = 34.0;
pub const MENU_ROW_HEIGHT: f32 = 36.0;
pub const CHIP_HEIGHT: f32 = 34.0;
pub const CIRCLE_BUTTON: f32 = 32.0;
pub const NEW_CHAT_HEIGHT: f32 = 38.0;

// ---- icon font (Segoe Fluent Icons, mmap'd in install_fonts) ----

/// Set once the Segoe icon font actually loaded; until then (and on
/// non-Windows) every icon falls back to a text glyph / hand-drawn
/// shape, never tofu.
pub static ICON_FONT_READY: AtomicBool = AtomicBool::new(false);
/// Set once a real semibold face loaded (seguisb / msjhbd).
pub static SEMIBOLD_READY: AtomicBool = AtomicBool::new(false);

pub fn icons_ready() -> bool {
    ICON_FONT_READY.load(Ordering::Relaxed)
}

pub fn icon_family() -> egui::FontFamily {
    egui::FontFamily::Name("icons".into())
}

pub fn semibold_family() -> egui::FontFamily {
    egui::FontFamily::Name("semibold".into())
}

/// Segoe Fluent Icons codepoints (Microsoft glyph catalog; the same
/// codepoints exist in Segoe MDL2 Assets, the Windows 10 fallback).
pub mod glyph {
    pub const NAV: &str = "\u{E700}"; // GlobalNavigationButton
    pub const ADD: &str = "\u{E710}"; // Add
    pub const CANCEL: &str = "\u{E711}"; // Cancel
    pub const SETTINGS: &str = "\u{E713}"; // Settings
    pub const STOP: &str = "\u{E71A}"; // Stop
    pub const SEARCH: &str = "\u{E721}"; // Search
    pub const SEND: &str = "\u{E724}"; // Send
    pub const BACK: &str = "\u{E72B}"; // Back
    pub const REFRESH: &str = "\u{E72C}"; // Refresh
    pub const FAVORITE_STAR: &str = "\u{E734}"; // FavoriteStar
    pub const CHECK: &str = "\u{E73E}"; // CheckMark
    pub const DELETE: &str = "\u{E74D}"; // Delete
    pub const SAVE: &str = "\u{E74E}"; // Save
    pub const COMMAND_PROMPT: &str = "\u{E756}"; // CommandPrompt
    pub const CHEVRON_DOWN: &str = "\u{E70D}"; // ChevronDown
    pub const CHEVRON_UP: &str = "\u{E70E}"; // ChevronUp
    pub const CHEVRON_LEFT: &str = "\u{E76B}"; // ChevronLeft
    pub const CHEVRON_RIGHT: &str = "\u{E76C}"; // ChevronRight
    pub const WARNING: &str = "\u{E7BA}"; // Warning
    pub const PAGE: &str = "\u{E7C3}"; // Page
    pub const ERROR: &str = "\u{E783}"; // Error
    pub const CLEAR: &str = "\u{E894}"; // Clear
    pub const INFO: &str = "\u{E946}"; // Info
    pub const FOLDER: &str = "\u{E8B7}"; // Folder
    pub const COPY: &str = "\u{E8C8}"; // Copy
    pub const CHAT: &str = "\u{E8F2}"; // ChatBubbles
    pub const PHOTO: &str = "\u{E91B}"; // Photo
    pub const COMPLETED: &str = "\u{E930}"; // Completed
    pub const CODE: &str = "\u{E943}"; // Code
    pub const LIGHTNING: &str = "\u{E945}"; // LightningBolt
    pub const PUZZLE: &str = "\u{EA86}"; // Puzzle
    pub const HISTORY: &str = "\u{E81C}"; // History
    pub const LIGHT: &str = "\u{E706}"; // Brightness
    pub const DARK: &str = "\u{E708}"; // QuietHours
    pub const SYSTEM: &str = "\u{E7F4}"; // TVMonitor
    pub const INTERFACE: &str = "\u{E771}"; // Personalize
    pub const BACKEND: &str = "\u{E839}"; // Ethernet
    pub const ABOUT: &str = "\u{E897}"; // Help
    pub const DOWNLOAD: &str = "\u{E896}"; // Download
}

/// RichText in the Segoe icon font when available, else fallback text.
pub fn icon_text(glyph: &str, fallback: &str) -> egui::RichText {
    icon_text_size(glyph, fallback, 16.0)
}

pub fn icon_text_size(glyph: &str, fallback: &str, size: f32) -> egui::RichText {
    if icons_ready() {
        egui::RichText::new(glyph).family(icon_family()).size(size)
    } else {
        egui::RichText::new(fallback).size(size.min(TEXT_UI))
    }
}

/// Paint one icon centred at `pos` (icon font, else fallback text).
pub fn paint_icon(
    painter: &egui::Painter,
    pos: egui::Pos2,
    glyph: &str,
    fallback: &str,
    size: f32,
    color: egui::Color32,
) {
    if icons_ready() {
        painter.text(
            pos,
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::new(size, icon_family()),
            color,
        );
    } else {
        painter.text(
            pos,
            egui::Align2::CENTER_CENTER,
            fallback,
            egui::FontId::proportional(size.min(TEXT_UI)),
            color,
        );
    }
}

/// Icon + label as one LayoutJob, for buttons/selectable rows that
/// need a Segoe glyph beside proportional text (a single RichText
/// cannot mix font families).
pub fn icon_label_job(
    glyph: &str,
    fallback: &str,
    label: &str,
    size: f32,
    color: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    if icons_ready() {
        job.append(
            glyph,
            0.0,
            egui::TextFormat {
                font_id: egui::FontId::new(size + 2.0, icon_family()),
                color,
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
    } else if !fallback.is_empty() {
        job.append(
            fallback,
            0.0,
            egui::TextFormat {
                font_id: egui::FontId::proportional(size),
                color,
                valign: egui::Align::Center,
                ..Default::default()
            },
        );
    }
    job.append(
        label,
        6.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(size),
            color,
            valign: egui::Align::Center,
            ..Default::default()
        },
    );
    job
}

// ---- semibold text ----

/// Emphasis text in the real semibold face when one loaded
/// (seguisb.ttf, else msjhbd.ttc), falling back to egui's `.strong()`
/// — a single weight everywhere was half of the "plain" look.
pub fn strong_text(text: impl Into<String>) -> egui::RichText {
    let text = text.into();
    if SEMIBOLD_READY.load(Ordering::Relaxed) {
        egui::RichText::new(text).family(semibold_family())
    } else {
        egui::RichText::new(text).strong()
    }
}

pub fn strong_font_id(size: f32) -> egui::FontId {
    if SEMIBOLD_READY.load(Ordering::Relaxed) {
        egui::FontId::new(size, semibold_family())
    } else {
        egui::FontId::proportional(size)
    }
}

// ---- palette: blue-grey temperature, three text levels ----

const fn rgb(r: u8, g: u8, b: u8) -> egui::Color32 {
    egui::Color32::from_rgb(r, g, b)
}

pub fn sidebar_bg(dark: bool) -> egui::Color32 {
    if dark { rgb(0x16, 0x18, 0x1D) } else { rgb(0xEC, 0xEE, 0xF2) }
}
pub fn canvas_bg(dark: bool) -> egui::Color32 {
    if dark { rgb(0x1E, 0x21, 0x28) } else { rgb(0xF7, 0xF8, 0xFA) }
}
pub fn card_bg(dark: bool) -> egui::Color32 {
    if dark { rgb(0x26, 0x2B, 0x34) } else { rgb(0xFF, 0xFF, 0xFF) }
}
pub fn overlay_bg(dark: bool) -> egui::Color32 {
    if dark { rgb(0x2E, 0x34, 0x3F) } else { rgb(0xFF, 0xFF, 0xFF) }
}
pub fn extreme_bg(dark: bool) -> egui::Color32 {
    if dark { rgb(0x14, 0x16, 0x1B) } else { rgb(0xEF, 0xF1, 0xF5) }
}
/// Faint inset surface (settings cards, tool cards): between canvas
/// and card in dark, the extreme tone in light.
pub fn faint_bg(dark: bool) -> egui::Color32 {
    if dark { rgb(0x23, 0x28, 0x33) } else { rgb(0xEF, 0xF1, 0xF5) }
}
pub fn text_primary(dark: bool) -> egui::Color32 {
    if dark { rgb(0xF2, 0xF4, 0xF8) } else { rgb(0x1A, 0x1D, 0x23) }
}
pub fn text_secondary(dark: bool) -> egui::Color32 {
    if dark { rgb(0xB4, 0xBA, 0xC6) } else { rgb(0x56, 0x5D, 0x68) }
}
pub fn text_tertiary(dark: bool) -> egui::Color32 {
    if dark { rgb(0x86, 0x8E, 0x9C) } else { rgb(0x82, 0x8A, 0x96) }
}
/// Accent for text/links/bars (readable on the surface).
pub fn accent_text(dark: bool) -> egui::Color32 {
    if dark { rgb(0x7F, 0xB0, 0xFF) } else { rgb(0x24, 0x56, 0xC8) }
}
/// Accent for filled surfaces (send button, primary actions).
pub fn accent_fill(dark: bool) -> egui::Color32 {
    if dark { rgb(0x3B, 0x6F, 0xE0) } else { rgb(0x2F, 0x62, 0xD6) }
}
pub fn accent_fill_hover(dark: bool) -> egui::Color32 {
    if dark { rgb(0x4A, 0x7D, 0xE8) } else { rgb(0x3A, 0x6F, 0xE0) }
}
pub fn accent_fill_press(dark: bool) -> egui::Color32 {
    if dark { rgb(0x2F, 0x5F, 0xC4) } else { rgb(0x26, 0x53, 0xB8) }
}
/// Selection tint rgba(91,140,255,0.16) (light: same hue, a touch
/// stronger so it survives on white).
pub fn selection_tint(dark: bool) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(91, 140, 255, if dark { 41 } else { 46 })
}

/// Translucent hairline: white alpha in dark, black alpha in light,
/// so it composites correctly over gradients and tints.
pub fn hairline(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 20)
    } else {
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 18)
    }
}
pub fn hairline_strong(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 36)
    } else {
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 30)
    }
}

// State overlays: alpha washes over whatever surface is beneath
// (hover 0.055 / selected 0.09 / press 0.13), white in dark mode,
// black in light mode. Scale with with_alpha() by the hover factor.
fn state_overlay(dark: bool, alpha: u8) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, alpha)
    } else {
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, alpha)
    }
}
pub fn row_hover(dark: bool) -> egui::Color32 {
    state_overlay(dark, 14)
}
pub fn row_selected(dark: bool) -> egui::Color32 {
    state_overlay(dark, 23)
}
pub fn row_press(dark: bool) -> egui::Color32 {
    state_overlay(dark, 33)
}

// Status colours (text-safe on both themes).
pub fn success_text(dark: bool) -> egui::Color32 {
    if dark { rgb(0x7E, 0xD4, 0x8A) } else { rgb(0x1F, 0x7A, 0x33) }
}
pub fn warning_text(dark: bool) -> egui::Color32 {
    if dark { rgb(0xE8, 0xC4, 0x6B) } else { rgb(0x8A, 0x5F, 0x00) }
}
pub fn danger_text(dark: bool) -> egui::Color32 {
    if dark { rgb(0xFF, 0x9A, 0x94) } else { rgb(0xB3, 0x26, 0x1E) }
}
pub fn danger_fill(dark: bool) -> egui::Color32 {
    if dark { rgb(0xA8, 0x3A, 0x36) } else { rgb(0xC0, 0x39, 0x2B) }
}

/// Color with its alpha scaled by a fade factor (0..=1), for
/// surfaces painted before Ui::set_opacity can reach them
/// (window/popup frames, modal backdrop) and for easing overlays.
pub fn with_alpha(color: egui::Color32, t: f32) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (color.a() as f32 * t.clamp(0.0, 1.0)) as u8,
    )
}

/// Per-channel color interpolation for hover/press transitions.
pub fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    egui::Color32::from_rgba_unmultiplied(
        ch(a.r(), b.r()),
        ch(a.g(), b.g()),
        ch(a.b(), b.b()),
        ch(a.a(), b.a()),
    )
}

// ---- elevation: four shadow levels instead of one soft shadow ----
// e0 resting card, e1 composer, e2 menus/popovers, e3 modal.

pub fn elevation(dark: bool, level: u8, t: f32) -> egui::Shadow {
    let (offset_y, blur, alpha) = match level {
        0 => (1, 4, if dark { 64.0 } else { 26.0 }),
        1 => (2, 12, if dark { 92.0 } else { 38.0 }),
        2 => (8, 32, if dark { 124.0 } else { 50.0 }),
        _ => (16, 48, if dark { 156.0 } else { 68.0 }),
    };
    egui::Shadow {
        offset: [0, offset_y],
        blur,
        spread: 0,
        color: egui::Color32::from_rgba_unmultiplied(
            0,
            0,
            0,
            (alpha * t.clamp(0.0, 1.0)) as u8,
        ),
    }
}


// ---- Mica approximation: vertical gradient meshes ----
// Real Mica samples the wallpaper with blur; we fake the depth cue
// with a subtle top-lighter vertical gradient per surface.

pub fn canvas_gradient(dark: bool) -> (egui::Color32, egui::Color32) {
    if dark {
        (rgb(0x23, 0x28, 0x33), rgb(0x1B, 0x1E, 0x25))
    } else {
        (rgb(0xFA, 0xFB, 0xFC), rgb(0xF2, 0xF4, 0xF7))
    }
}
pub fn sidebar_gradient(dark: bool) -> (egui::Color32, egui::Color32) {
    if dark {
        (rgb(0x19, 0x1C, 0x22), rgb(0x14, 0x16, 0x1B))
    } else {
        (rgb(0xF0, 0xF2, 0xF5), rgb(0xE6, 0xE9, 0xEE))
    }
}

/// Fill `rect` with a vertical gradient mesh (4 vertices, 2 tris).
pub fn paint_vertical_gradient(
    painter: &egui::Painter,
    rect: egui::Rect,
    top: egui::Color32,
    bottom: egui::Color32,
) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// Sidebar right edge: hairline plus an 8px inset shadow gradient,
/// so the panel reads as floating over the canvas.
pub fn paint_sidebar_edge(painter: &egui::Painter, rect: egui::Rect, dark: bool) {
    let shadow = egui::Rect::from_min_max(
        egui::pos2(rect.max.x - 8.0, rect.min.y),
        rect.max,
    );
    let mut mesh = egui::Mesh::default();
    let clear = egui::Color32::TRANSPARENT;
    let edge = egui::Color32::from_rgba_unmultiplied(0, 0, 0, if dark { 42 } else { 26 });
    mesh.colored_vertex(shadow.left_top(), clear);
    mesh.colored_vertex(shadow.right_top(), edge);
    mesh.colored_vertex(shadow.right_bottom(), edge);
    mesh.colored_vertex(shadow.left_bottom(), clear);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
    painter.line_segment(
        [
            egui::pos2(rect.max.x - 0.5, rect.min.y),
            egui::pos2(rect.max.x - 0.5, rect.max.y),
        ],
        egui::Stroke::new(1.0, hairline_strong(dark)),
    );
}

/// 1px highlight along a card's top edge (Fluent's light-catching
/// rim); inset by the corner radius so it stays on the flat part.
pub fn paint_top_highlight(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: f32,
    dark: bool,
) {
    let color = if dark {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 26)
    } else {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 180)
    };
    painter.line_segment(
        [
            egui::pos2(rect.min.x + radius, rect.min.y + 0.5),
            egui::pos2(rect.max.x - radius, rect.min.y + 0.5),
        ],
        egui::Stroke::new(1.0, color),
    );
}

/// Soft accent glow behind the empty-state composer: concentric
/// discs with falling alpha (no blur pass, a handful of fills).
pub fn paint_accent_glow(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    dark: bool,
    strength: f32,
) {
    let base = accent_fill(dark);
    for i in (1..=6).rev() {
        let t = i as f32 / 6.0;
        let alpha = ((if dark { 26.0 } else { 18.0 }) * (1.0 - t) + 3.0)
            * strength.clamp(0.0, 1.0);
        painter.circle_filled(
            center,
            radius * t,
            egui::Color32::from_rgba_unmultiplied(
                base.r(),
                base.g(),
                base.b(),
                alpha as u8,
            ),
        );
    }
}

/// Small filled status dot (painted, not a text glyph).
pub fn status_dot(ui: &mut egui::Ui, color: egui::Color32) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
    response
}

/// Caption-strong section label (sidebar sections, menu groups).
pub fn section_caption(ui: &mut egui::Ui, text: &str) {
    let dark = ui.visuals().dark_mode;
    ui.label(
        strong_text(text.to_owned())
            .size(TEXT_CAPTION)
            .color(text_tertiary(dark)),
    );
}

/// Open a URL in the system browser (official Web UI, links).
pub fn open_url(url: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevation_ladder_and_hairlines() {
        assert_eq!(elevation(true, 0, 1.0).offset, [0, 1]);
        assert_eq!(elevation(true, 0, 1.0).blur, 4);
        assert_eq!(elevation(true, 1, 1.0).blur, 12);
        assert_eq!(elevation(false, 2, 1.0).offset, [0, 8]);
        assert_eq!(elevation(false, 3, 1.0).blur, 48);
        // Fade factor scales shadow alpha only.
        assert_eq!(elevation(true, 3, 0.0).color.a(), 0);
        assert_eq!(hairline(true).a(), 20);
        assert_eq!(hairline_strong(false).a(), 30);
        assert_eq!(selection_tint(true).a(), 41); // rgba(91,140,255,0.16)
        assert_eq!(row_hover(true).a(), 14); // white 0.055
        assert_eq!(row_selected(false).a(), 23); // black 0.09
        assert_eq!(row_press(true).a(), 33); // white 0.13
    }
}
