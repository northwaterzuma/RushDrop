//! 中文字体加载：egui 默认字体（Hack / Ubuntu-Light）不含 CJK 字形。
//! - Proportional 族以打包的 Noto Sans SC 子集为首选，保留默认西文字体做兜底。
//! - Monospace 族保留 egui 原生等宽字体（Hack）在第 0 位，确保速度/大小/百分比数字水平不抖动，
//!   并将 Noto Sans SC 放在后方承接中文字符。
//! - 仅在环境变量 `RUSTCATCH_SYSTEM_CJK_FONT=1` 时按需加载系统完整 CJK 字体（避免默认多占 ~57 MB 内存）。

use eframe::egui::{FontData, FontDefinitions, FontFamily};
use std::path::Path;

const CJK_FONT: &[u8] = include_bytes!("../../../assets/fonts/NotoSansSC-subset.ttf");
const MAX_SYSTEM_FONT_BYTES: u64 = 32 * 1024 * 1024;

fn try_load_system_cjk_font() -> Option<Vec<u8>> {
    let candidates: &[&str] = &[
        #[cfg(windows)]
        r"C:\Windows\Fonts\msyh.ttc",
        #[cfg(windows)]
        r"C:\Windows\Fonts\simhei.ttf",
        #[cfg(target_os = "macos")]
        "/System/Library/Fonts/PingFang.ttc",
        #[cfg(all(unix, not(target_os = "macos")))]
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        #[cfg(all(unix, not(target_os = "macos")))]
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttf",
    ];
    for candidate in candidates {
        let path = Path::new(candidate);
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SYSTEM_FONT_BYTES {
            continue;
        }
        if let Ok(bytes) = std::fs::read(path) {
            return Some(bytes);
        }
    }
    None
}

/// 构造应用字体定义；测试可传 `load_system_fallback = false` 保持纯内存确定性。
pub fn build_font_definitions(load_system_fallback: bool) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert("NotoSansSC".to_owned(), FontData::from_static(CJK_FONT));

    let has_system = if load_system_fallback {
        if let Some(bytes) = try_load_system_cjk_font() {
            fonts
                .font_data
                .insert("SystemCJK".to_owned(), FontData::from_owned(bytes));
            true
        } else {
            false
        }
    } else {
        false
    };

    let prop = fonts.families.entry(FontFamily::Proportional).or_default();
    prop.insert(0, "NotoSansSC".to_owned());
    if has_system {
        prop.insert(1, "SystemCJK".to_owned());
    }

    let mono = fonts.families.entry(FontFamily::Monospace).or_default();
    // 保持 egui 原生等宽西文/数字字体在第 0 位，避免吞吐与大小列数字抖动
    mono.push("NotoSansSC".to_owned());
    if has_system {
        mono.push("SystemCJK".to_owned());
    }

    fonts
}

/// 是否通过环境变量 `RUSHDROP_SYSTEM_CJK_FONT=1`（兼容 `RUSTCATCH_SYSTEM_CJK_FONT=1`）请求启用系统完整中文字体回退。
pub fn env_requests_system_cjk_font() -> bool {
    ["RUSHDROP_SYSTEM_CJK_FONT", "RUSTCATCH_SYSTEM_CJK_FONT"]
        .iter()
        .any(|key| {
            std::env::var(key)
                .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
                .unwrap_or(false)
        })
}

/// 按显式开关或环境变量安装 IDM 浅色界面字体配置（Proportional 中文优先 + Monospace 等宽数字对齐）。
pub fn install_chinese_font_with_option(ctx: &eframe::egui::Context, enabled: bool) {
    let load_system = enabled || env_requests_system_cjk_font();
    ctx.set_fonts(build_font_definitions(load_system));
}

/// 安装 IDM 浅色界面字体配置（Proportional 中文优先 + Monospace 等宽数字对齐）。
/// 默认仅使用内嵌轻量字集，设置 `RUSHDROP_SYSTEM_CJK_FONT=1` 可启用系统生僻字回退。
pub fn install_chinese_font(ctx: &eframe::egui::Context) {
    install_chinese_font_with_option(ctx, false);
}
