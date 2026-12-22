//! IDM Classic 浅色/深色/跟随系统 Design Tokens、像素对齐工具与等宽数字格式化器。

use eframe::egui::{self, Color32, FontFamily, FontId, Rounding, Stroke, TextStyle, Visuals};
use mdm_ipc::TaskState;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
    System,
}

impl ThemeMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "system",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            "system" => Some(Self::System),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Light => "浅色 (Light)",
            Self::Dark => "深色 (Dark)",
            Self::System => "跟随系统 (System)",
        }
    }

    pub fn resolve_dark(self, system_dark: Option<bool>) -> bool {
        match self {
            Self::Light => false,
            Self::Dark => true,
            Self::System => system_dark.unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub canvas_bg: Color32,
    pub panel_bg: Color32,
    pub header_bg: Color32,
    pub row_alt_bg: Color32,
    pub row_hover_bg: Color32,
    pub row_selected_bg: Color32,
    pub row_selected_bar: Color32,
    pub accent_blue: Color32,
    pub accent_blue_soft: Color32,
    pub status_running: Color32,
    pub status_paused: Color32,
    pub status_failed: Color32,
    pub status_done: Color32,
    pub status_queued: Color32,
    pub border: Color32,
    pub hairline_border: Color32,
    pub progress_track: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
}

impl ThemePalette {
    pub const fn light() -> Self {
        Self {
            canvas_bg: IdmTheme::CANVAS_BG,
            panel_bg: IdmTheme::PANEL_BG,
            header_bg: IdmTheme::HEADER_BG,
            row_alt_bg: IdmTheme::ROW_ALT_BG,
            row_hover_bg: IdmTheme::ROW_HOVER_BG,
            row_selected_bg: IdmTheme::ROW_SELECTED_BG,
            row_selected_bar: IdmTheme::ROW_SELECTED_BAR,
            accent_blue: IdmTheme::ACCENT_BLUE,
            accent_blue_soft: IdmTheme::ACCENT_BLUE_SOFT,
            status_running: IdmTheme::STATUS_RUNNING,
            status_paused: IdmTheme::STATUS_PAUSED,
            status_failed: IdmTheme::STATUS_FAILED,
            status_done: IdmTheme::STATUS_DONE,
            status_queued: IdmTheme::STATUS_QUEUED,
            border: IdmTheme::BORDER,
            hairline_border: Color32::from_rgb(236, 240, 245),
            progress_track: IdmTheme::PROGRESS_TRACK,
            text_primary: IdmTheme::TEXT_PRIMARY,
            text_secondary: IdmTheme::TEXT_SECONDARY,
            text_muted: IdmTheme::TEXT_MUTED,
        }
    }

    pub const fn dark() -> Self {
        Self {
            canvas_bg: Color32::from_rgb(20, 24, 31),
            panel_bg: Color32::from_rgb(27, 32, 41),
            header_bg: Color32::from_rgb(34, 41, 52),
            row_alt_bg: Color32::from_rgb(24, 29, 37),
            row_hover_bg: Color32::from_rgb(38, 49, 66),
            row_selected_bg: Color32::from_rgb(30, 58, 95),
            row_selected_bar: Color32::from_rgb(96, 165, 250),
            accent_blue: Color32::from_rgb(96, 165, 250),
            accent_blue_soft: Color32::from_rgb(30, 48, 78),
            status_running: Color32::from_rgb(74, 222, 128),
            status_paused: Color32::from_rgb(251, 191, 36),
            status_failed: Color32::from_rgb(248, 113, 113),
            status_done: Color32::from_rgb(96, 165, 250),
            status_queued: Color32::from_rgb(148, 163, 184),
            border: Color32::from_rgb(51, 61, 77),
            hairline_border: Color32::from_rgb(39, 47, 60),
            progress_track: Color32::from_rgb(42, 51, 66),
            text_primary: Color32::from_rgb(232, 238, 246),
            text_secondary: Color32::from_rgb(172, 185, 204),
            text_muted: Color32::from_rgb(140, 154, 175),
        }
    }
}

pub struct IdmTheme;

impl IdmTheme {
    pub const CANVAS_BG: Color32 = Color32::from_rgb(255, 255, 255);
    pub const PANEL_BG: Color32 = Color32::from_rgb(244, 246, 250);
    pub const HEADER_BG: Color32 = Color32::from_rgb(234, 239, 246);
    pub const ROW_ALT_BG: Color32 = Color32::from_rgb(250, 251, 253);
    pub const ROW_HOVER_BG: Color32 = Color32::from_rgb(235, 243, 255);
    pub const ROW_SELECTED_BG: Color32 = Color32::from_rgb(212, 230, 255);
    pub const ROW_SELECTED_BAR: Color32 = Color32::from_rgb(27, 106, 201);

    pub const ACCENT_BLUE: Color32 = Color32::from_rgb(27, 106, 201);
    pub const ACCENT_BLUE_SOFT: Color32 = Color32::from_rgb(219, 234, 254);
    // 针对 WCAG 2.1 >= 4.5:1 微调的浅色前景（保证在 row_alt_bg / header_bg 上可读）。
    pub const STATUS_RUNNING: Color32 = Color32::from_rgb(31, 125, 83);
    pub const STATUS_PAUSED: Color32 = Color32::from_rgb(156, 94, 0);
    pub const STATUS_FAILED: Color32 = Color32::from_rgb(197, 48, 48);
    pub const STATUS_DONE: Color32 = Color32::from_rgb(27, 106, 201);
    pub const STATUS_QUEUED: Color32 = Color32::from_rgb(100, 116, 139);

    pub const BORDER: Color32 = Color32::from_rgb(213, 220, 230);
    pub const PROGRESS_TRACK: Color32 = Color32::from_rgb(226, 232, 240);
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(26, 34, 48);
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(92, 105, 122);
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(96, 110, 126);
}

pub fn palette(dark_mode: bool) -> ThemePalette {
    if dark_mode {
        ThemePalette::dark()
    } else {
        ThemePalette::light()
    }
}

pub fn palette_for_ui(ui: &egui::Ui) -> ThemePalette {
    palette(ui.visuals().dark_mode)
}

/// 按显示器缩放倍率对齐物理像素网格，消除细线与进度条发虚。
pub fn snap_px(value: f32, pixels_per_point: f32) -> f32 {
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    (value * ppp).round() / ppp
}

/// 应用 IDM 经典浅色/深色/跟随系统主题，保持原有紧凑间距与字号阶梯不变。
pub fn apply_idm_theme(ctx: &egui::Context, mode: ThemeMode, system_dark: Option<bool>) {
    let dark_mode = mode.resolve_dark(system_dark);
    let pal = palette(dark_mode);
    let mut visuals = if dark_mode {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.panel_fill = pal.panel_bg;
    visuals.window_fill = pal.canvas_bg;
    visuals.extreme_bg_color = pal.canvas_bg;
    visuals.faint_bg_color = pal.row_alt_bg;
    visuals.override_text_color = Some(pal.text_primary);
    visuals.selection.bg_fill = pal.row_selected_bg;
    visuals.selection.stroke = Stroke::new(1.0, pal.accent_blue);

    let r = Rounding::same(3.0);
    visuals.window_rounding = Rounding::same(6.0);
    visuals.window_stroke = Stroke::new(
        1.5,
        if dark_mode {
            pal.border
        } else {
            Color32::from_rgb(160, 174, 192)
        },
    );
    visuals.window_shadow = egui::epaint::Shadow {
        offset: egui::vec2(0.0, 6.0),
        blur: 20.0,
        spread: 0.0,
        color: Color32::from_black_alpha(if dark_mode { 128 } else { 68 }),
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: egui::vec2(0.0, 3.0),
        blur: 10.0,
        spread: 0.0,
        color: Color32::from_black_alpha(if dark_mode { 96 } else { 44 }),
    };
    visuals.menu_rounding = r;
    visuals.widgets.noninteractive.rounding = r;
    visuals.widgets.noninteractive.bg_fill = pal.panel_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, pal.text_primary);
    visuals.widgets.inactive.rounding = r;
    visuals.widgets.inactive.bg_fill = pal.canvas_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, pal.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, pal.text_primary);
    visuals.widgets.hovered.rounding = r;
    visuals.widgets.hovered.bg_fill = pal.row_hover_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, pal.accent_blue);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, pal.text_primary);
    visuals.widgets.active.rounding = r;
    visuals.widgets.active.bg_fill = pal.row_selected_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, pal.accent_blue);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, pal.text_primary);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.menu_margin = egui::Margin::same(8.0);
    style.spacing.window_margin = egui::Margin::same(14.0);
    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(15.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Body,
        FontId::new(13.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(12.5, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.5, FontFamily::Monospace),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(11.5, FontFamily::Proportional),
    );
    ctx.set_style(style);
}

/// 兼容既有调用：应用 IDM 经典浅色主题。
pub fn apply_idm_light_theme(ctx: &egui::Context) {
    apply_idm_theme(ctx, ThemeMode::Light, None);
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

pub fn format_speed(bps: u64) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let s = bps as f64;
    if s >= MB {
        format!("{:.2} MB/s", s / MB)
    } else if s >= KB {
        format!("{:.1} KB/s", s / KB)
    } else {
        format!("{} B/s", bps)
    }
}

pub fn format_eta(received: u64, total: Option<u64>, speed_bps: u64) -> String {
    let Some(tot) = total else {
        return "--".to_string();
    };
    if tot <= received {
        return "0s".to_string();
    }
    if speed_bps == 0 {
        return "--".to_string();
    }
    let rem_secs = (tot - received).div_ceil(speed_bps);
    if rem_secs >= 3600 {
        let h = rem_secs / 3600;
        let m = (rem_secs % 3600) / 60;
        format!("{}h {:02}m", h, m)
    } else if rem_secs >= 60 {
        let m = rem_secs / 60;
        let s = rem_secs % 60;
        format!("{:02}:{:02}", m, s)
    } else {
        format!("{}s", rem_secs)
    }
}

pub fn state_badge_for(state: TaskState, dark_mode: bool) -> (&'static str, Color32) {
    let pal = palette(dark_mode);
    match state {
        TaskState::HandoffPending => ("待确认", pal.status_queued),
        TaskState::AwaitingUser => ("待用户操作", pal.status_paused),
        TaskState::Queued => ("等待中", pal.status_queued),
        TaskState::Resolving => ("解析中", pal.accent_blue),
        TaskState::Running => ("下载中", pal.status_running),
        TaskState::Pausing => ("暂停中", pal.status_paused),
        TaskState::Paused => ("已暂停", pal.status_paused),
        TaskState::Finishing => ("合并校验", pal.accent_blue),
        TaskState::Completed => ("已完成", pal.status_done),
        TaskState::Failed => ("失败", pal.status_failed),
        TaskState::Cancelling => ("取消中", pal.status_paused),
        TaskState::Cancelled => ("已取消", pal.text_muted),
    }
}

pub fn state_badge(state: TaskState) -> (&'static str, Color32) {
    state_badge_for(state, false)
}
