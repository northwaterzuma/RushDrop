//! Ported from antonio-orionus/Arroxy `packages/ytdlp-errors` (MIT License)
//! Commit: `6df64a067f063c53a25c8deaca02e1345ffb1f87`

use mdm_ipc::{ErrorCode, ErrorDetail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum YtDlpErrorCategory {
    Network,
    RateLimited,
    AuthRequired,
    AuthRejected,
    BotBlocked,
    IpBlocked,
    GeoBlocked,
    FormatUnavailable,
    ExtractorChanged,
    DrmProtected,
    DiskFull,
    MergeFailed,
}

impl YtDlpErrorCategory {
    pub fn to_error_code(self) -> ErrorCode {
        match self {
            Self::Network => ErrorCode::NetworkError,
            Self::RateLimited => ErrorCode::RateLimited,
            Self::AuthRequired => ErrorCode::AuthRequired,
            Self::AuthRejected => ErrorCode::AuthRejected,
            Self::BotBlocked => ErrorCode::BotBlocked,
            Self::IpBlocked => ErrorCode::IpBlocked,
            Self::GeoBlocked => ErrorCode::GeoBlocked,
            Self::FormatUnavailable => ErrorCode::FormatUnavailable,
            Self::ExtractorChanged => ErrorCode::ExtractorChanged,
            Self::DrmProtected => ErrorCode::DrmProtected,
            Self::DiskFull => ErrorCode::DiskFull,
            Self::MergeFailed => ErrorCode::MergeFailed,
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Network | Self::RateLimited)
    }
}

/// Classifies yt-dlp / FFmpeg stderr output into the 12 canonical error categories.
/// Never conflates all 403 responses into generic network failure.
pub fn classify_ytdlp_stderr(stderr: &str) -> (YtDlpErrorCategory, ErrorDetail) {
    let lower = stderr.to_ascii_lowercase();

    let category = if lower.contains("drm protected") || lower.contains("widevine") || lower.contains("playready") || lower.contains("fairplay") {
        YtDlpErrorCategory::DrmProtected
    } else if lower.contains("no space left on device") || lower.contains("enospc") || lower.contains("disk full") {
        YtDlpErrorCategory::DiskFull
    } else if (lower.contains("sign in to confirm") && lower.contains("not a bot"))
        || lower.contains("confirm you're not a bot")
        || lower.contains("use --cookies-from-browser or --cookies")
        || lower.contains("captcha")
        || lower.contains("bot check")
        || lower.contains("po token")
        || lower.contains("botguard")
    {
        YtDlpErrorCategory::BotBlocked
    } else if lower.contains("http error 429") || lower.contains("too many requests") || lower.contains("rate limit") {
        YtDlpErrorCategory::RateLimited
    } else if lower.contains("not available in your country") || lower.contains("geo-restricted") || lower.contains("uploader has not made this video available") {
        YtDlpErrorCategory::GeoBlocked
    } else if lower.contains("your ip is being blocked")
        || lower.contains("ip address has been blocked")
        || (lower.contains("unable to download api page") && lower.contains("http error 403"))
        || (lower.contains("only images are available") && lower.contains("403"))
    {
        YtDlpErrorCategory::IpBlocked
    } else if lower.contains("cookies are no longer valid") || lower.contains("http error 401") || lower.contains("session expired") {
        YtDlpErrorCategory::AuthRejected
    } else if lower.contains("private video")
        || lower.contains("members-only")
        || lower.contains("sign in to view")
        || lower.contains("age-restricted")
        || lower.contains("passport.weibo.com/visitor")
        || lower.contains("weibo.com/visitor")
        || lower.contains("fresh cookies")
        || (lower.contains("cookies") && lower.contains("are needed"))
    {
        YtDlpErrorCategory::AuthRequired
    } else if lower.contains("requested format is not available") || lower.contains("format not found") {
        YtDlpErrorCategory::FormatUnavailable
    } else if lower.contains("unable to extract") || lower.contains("nsig extraction failed") || lower.contains("signature extraction failed") {
        YtDlpErrorCategory::ExtractorChanged
    } else if lower.contains("postprocessing:") || lower.contains("ffmpeg exited with") || lower.contains("conversion failed") || lower.contains("error muxing") {
        YtDlpErrorCategory::MergeFailed
    } else {
        YtDlpErrorCategory::Network
    };

    let retry_after_ms = if category == YtDlpErrorCategory::RateLimited {
        Some(60_000)
    } else if category == YtDlpErrorCategory::Network {
        Some(30_000)
    } else {
        None
    };

    let is_weibo_visitor = lower.contains("passport.weibo.com/visitor")
        || lower.contains("weibo.com/visitor");
    let is_fresh_cookies_needed = lower.contains("fresh cookies")
        || (lower.contains("cookies") && lower.contains("are needed"));
    let is_ssl_eof = lower.contains("unexpected_eof_while_reading")
        || lower.contains("eof occurred in violation of protocol");
    let message = match category {
        YtDlpErrorCategory::IpBlocked => {
            "当前代理/出口 IP 被目标站点接口 HTTP 403 风控拦截（仅返回缩略图或拒绝访问）；请切换干净代理节点，或在选项中配置登录态 cookies.txt 后重试".to_string()
        }
        YtDlpErrorCategory::BotBlocked => {
            "目标站点触发人机验证或登录校验（PO Token / BotGuard）；请在 RushDrop 浏览器扩展弹窗点击「同步当前站点 Cookies」，或在「设置 → 选项」配置 cookies.txt / 浏览器 Cookies 来源，也可切换干净代理节点后重试".to_string()
        }
        YtDlpErrorCategory::AuthRequired if is_fresh_cookies_needed => {
            "目标站点需要新鲜浏览器 Cookies 或接口风控拦截（如抖音详情接口 403）；请优先在浏览器播放视频后点击视频右上角 RushDrop 悬浮条下载直链，或在扩展弹窗点击「同步当前站点 Cookies」后重试".to_string()
        }
        YtDlpErrorCategory::AuthRequired if is_weibo_visitor => {
            "微博触发访客/登录校验（或抓取到首页链接而非单条视频）；请先播放视频 1 秒后再点击下载按钮，或打开单条视频页（/tv/show/...），或在设置中配置 cookies.txt 后重试".to_string()
        }
        YtDlpErrorCategory::Network if is_ssl_eof => {
            "目标站点或代理 TLS/SSL 连接异常中断（UNEXPECTED_EOF_WHILE_READING，已自动尝试 Chrome TLS 指纹回退仍失败）；请检查代理节点稳定性或在「设置 -> 网络模式」切换 direct / manual 后重试".to_string()
        }
        _ => format!("Media pipeline classified error as {:?}", category),
    };

    let detail = ErrorDetail {
        code: category.to_error_code(),
        message,
        retryable: category.is_retryable(),
        retry_after_ms,
    };
    (category, detail)
}
