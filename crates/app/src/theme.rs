//! IDM Classic Light Design Tokens、像素对齐工具与等宽数字格式化器。

use eframe::egui::{self, Color32, FontFamily, FontId, Rounding, Stroke, TextStyle, Visuals};
use mdm_ipc::TaskState;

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
    pub const STATUS_RUNNING: Color32 = Color32::from_rgb(37, 133, 90);
    pub const STATUS_PAUSED: Color32 = Color32::from_rgb(192, 122, 18);
    pub const STATUS_FAILED: Color32 = Color32::from_rgb(197, 48, 48);
    pub const STATUS_DONE: Color32 = Color32::from_rgb(27, 106, 201);
    pub const STATUS_QUEUED: Color32 = Color32::from_rgb(100, 116, 139);

    pub const BORDER: Color32 = Color32::from_rgb(213, 220, 230);
    pub const PROGRESS_TRACK: Color32 = Color32::from_rgb(226, 232, 240);
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(26, 34, 48);
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(92, 105, 122);
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(138, 150, 166);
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

/// 应用 IDM 经典浅色主题、紧凑间距与字体字号阶梯。
pub fn apply_idm_light_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::light();
    visuals.panel_fill = IdmTheme::PANEL_BG;
    visuals.window_fill = IdmTheme::CANVAS_BG;
    visuals.extreme_bg_color = IdmTheme::CANVAS_BG;
    visuals.faint_bg_color = IdmTheme::ROW_ALT_BG;
    visuals.selection.bg_fill = IdmTheme::ROW_SELECTED_BG;
    visuals.selection.stroke = Stroke::new(1.0, IdmTheme::ACCENT_BLUE);

    let r = Rounding::same(3.0);
    visuals.window_rounding = Rounding::same(6.0);
    visuals.window_stroke = Stroke::new(1.5, Color32::from_rgb(160, 174, 192));
    visuals.window_shadow = egui::epaint::Shadow {
        offset: egui::vec2(0.0, 6.0),
        blur: 20.0,
        spread: 0.0,
        color: Color32::from_black_alpha(68),
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: egui::vec2(0.0, 3.0),
        blur: 10.0,
        spread: 0.0,
        color: Color32::from_black_alpha(44),
    };
    visuals.menu_rounding = r;
    visuals.widgets.noninteractive.rounding = r;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, IdmTheme::BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, IdmTheme::TEXT_PRIMARY);
    visuals.widgets.inactive.rounding = r;
    visuals.widgets.inactive.bg_fill = IdmTheme::CANVAS_BG;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, IdmTheme::BORDER);
    visuals.widgets.hovered.rounding = r;
    visuals.widgets.hovered.bg_fill = IdmTheme::ROW_HOVER_BG;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, IdmTheme::ACCENT_BLUE);
    visuals.widgets.active.rounding = r;
    visuals.widgets.active.bg_fill = IdmTheme::ROW_SELECTED_BG;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, IdmTheme::ACCENT_BLUE);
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

pub fn state_badge(state: TaskState) -> (&'static str, Color32) {
    match state {
        TaskState::HandoffPending => ("待确认", IdmTheme::STATUS_QUEUED),
        TaskState::AwaitingUser => ("待用户操作", IdmTheme::STATUS_PAUSED),
        TaskState::Queued => ("等待中", IdmTheme::STATUS_QUEUED),
        TaskState::Resolving => ("解析中", IdmTheme::ACCENT_BLUE),
        TaskState::Running => ("下载中", IdmTheme::STATUS_RUNNING),
        TaskState::Pausing => ("暂停中", IdmTheme::STATUS_PAUSED),
        TaskState::Paused => ("已暂停", IdmTheme::STATUS_PAUSED),
        TaskState::Finishing => ("合并校验", IdmTheme::ACCENT_BLUE),
        TaskState::Completed => ("已完成", IdmTheme::STATUS_DONE),
        TaskState::Failed => ("失败", IdmTheme::STATUS_FAILED),
        TaskState::Cancelling => ("取消中", IdmTheme::STATUS_PAUSED),
        TaskState::Cancelled => ("已取消", IdmTheme::TEXT_MUTED),
    }
}
