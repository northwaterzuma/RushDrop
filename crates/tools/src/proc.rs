//! Structured argv builder for controlled yt-dlp and FFmpeg execution.
//! Never invokes a shell (`cmd.exe` / `/bin/sh`), never inherits untrusted PATH or user configs,
//! and enforces `--ignore-config` and locked binary paths.

use mdm_ipc::{ErrorCode, ErrorDetail};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlledCommandSpec {
    pub executable: String,
    pub args: Vec<String>,
    pub clean_env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct YtdlpCommandOptions<'a> {
    /// `None` lets yt-dlp follow OS/env system proxy; `Some("")` forces direct (`--proxy ""`);
    /// `Some(url)` enforces explicit proxy.
    pub proxy_arg: Option<&'a str>,
    /// Optional Netscape `cookies.txt` file passed via `--cookies <path>`.
    pub cookies_file: Option<&'a Path>,
    /// Optional browser name passed via `--cookies-from-browser <browser>` when `cookies_file` is unset.
    pub cookies_from_browser: Option<&'a str>,
    /// Optional HTTP `Referer` header passed via `--referer <url>`.
    pub referer: Option<&'a str>,
    /// Impersonate Chrome TLS/HTTP fingerprint via `--impersonate chrome`.
    pub impersonate_chrome: bool,
    /// Allow legacy SSL/TLS server connect via `--legacy-server-connect`.
    pub legacy_ssl: bool,
    /// Optional HTTP chunk size (e.g. `"10M"`) passed via `--http-chunk-size` on download.
    pub http_chunk_size: Option<&'a str>,
}

/// Validates and normalizes an allowed browser name for `--cookies-from-browser`.
pub fn validate_cookies_browser(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "chrome" => Some("chrome"),
        "edge" => Some("edge"),
        "firefox" => Some("firefox"),
        "brave" => Some("brave"),
        "chromium" => Some("chromium"),
        "opera" => Some("opera"),
        "vivaldi" => Some("vivaldi"),
        "safari" => Some("safari"),
        _ => None,
    }
}

fn push_ytdlp_common_options(
    args: &mut Vec<String>,
    options: &YtdlpCommandOptions<'_>,
) -> Result<(), ErrorDetail> {
    if let Some(proxy_val) = options.proxy_arg {
        args.push("--proxy".to_string());
        args.push(proxy_val.to_string());
    }
    let mut has_cookies_file = false;
    if let Some(cookies_path) = options.cookies_file {
        let trimmed = cookies_path.to_string_lossy().trim().to_string();
        if trimmed.starts_with('-') {
            return Err(ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: "Invalid cookies file path".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        if !trimmed.is_empty() {
            args.push("--cookies".to_string());
            args.push(trimmed);
            has_cookies_file = true;
        }
    }
    if !has_cookies_file {
        if let Some(raw_browser) = options.cookies_from_browser {
            let trimmed = raw_browser.trim();
            if !trimmed.is_empty() {
                let Some(browser) = validate_cookies_browser(trimmed) else {
                    return Err(ErrorDetail {
                        code: ErrorCode::InvalidRequest,
                        message: format!(
                            "Invalid cookies-from-browser value '{}'; allowed: chrome, edge, firefox, brave, chromium, opera, vivaldi, safari",
                            trimmed
                        ),
                        retryable: false,
                        retry_after_ms: None,
                    });
                };
                args.push("--cookies-from-browser".to_string());
                args.push(browser.to_string());
            }
        }
    }
    if let Some(raw_ref) = options.referer {
        let trimmed = raw_ref.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with('-')
                || !(trimmed.starts_with("https://") || trimmed.starts_with("http://"))
            {
                return Err(ErrorDetail {
                    code: ErrorCode::InvalidRequest,
                    message: "Invalid or unsafe media Referer URL".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
            args.push("--referer".to_string());
            args.push(trimmed.to_string());
        }
    }
    if options.legacy_ssl {
        args.push("--legacy-server-connect".to_string());
    }
    if options.impersonate_chrome {
        args.push("--impersonate".to_string());
        args.push("chrome".to_string());
    }
    Ok(())
}

fn js_runtime_arg(js_bin: &Path) -> String {
    let fname = js_bin
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if fname.starts_with("qjs") || fname.starts_with("quickjs") {
        format!("quickjs:{}", js_bin.to_string_lossy())
    } else {
        format!("deno:{}", js_bin.to_string_lossy())
    }
}

/// Resolves the fastest available JS runtime binary: prefers a lightweight `quickjs`/`qjs`
/// binary if installed in `components/quickjs/`, otherwise falls back to the locked `deno` path.
pub fn resolve_preferred_js_runtime(root: &Path, locked_deno: &Path) -> std::path::PathBuf {
    let qjs_name = if cfg!(windows) { "qjs.exe" } else { "qjs" };
    let qjs_path = root.join("components").join("quickjs").join(qjs_name);
    if qjs_path.is_file() {
        return qjs_path;
    }
    locked_deno.to_path_buf()
}

/// Constructs a hardened `yt-dlp` argv invocation bound to a verified component set and explicit proxy/cookie options.
#[allow(clippy::too_many_arguments)]
pub fn build_ytdlp_command_with_options(
    ytdlp_bin: &Path,
    ffmpeg_dir: &Path,
    deno_bin: &Path,
    options: YtdlpCommandOptions<'_>,
    format_expr: &str,
    output_template: &str,
    page_url: &str,
    fragment_concurrency: u8,
) -> Result<ControlledCommandSpec, ErrorDetail> {
    if page_url.starts_with('-')
        || !(page_url.starts_with("https://") || page_url.starts_with("http://"))
    {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Invalid or unsafe media page URL".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    let canonical_url = crate::video::canonicalize_media_page_url(page_url);
    let mut args = vec![
        "--ignore-config".to_string(),
        "--no-Playlist".to_ascii_lowercase(),
        "--newline".to_string(),
        "--progress-template".to_string(),
        "download:RCPROG|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s".to_string(),
        "--no-exec".to_string(),
        "--concurrent-fragments".to_string(),
        fragment_concurrency.clamp(1, 8).to_string(),
        "--ffmpeg-location".to_string(),
        ffmpeg_dir.to_string_lossy().to_string(),
    ];
    push_ytdlp_common_options(&mut args, &options)?;
    if let Some(chunk_size) = options.http_chunk_size {
        let trimmed = chunk_size.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with('-') || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(ErrorDetail {
                    code: ErrorCode::InvalidRequest,
                    message: "Invalid http chunk size".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
            args.push("--http-chunk-size".to_string());
            args.push(trimmed.to_string());
        }
    }
    args.extend([
        "--js-runtimes".to_string(),
        js_runtime_arg(deno_bin),
        "-f".to_string(),
        format_expr.to_string(),
        "-o".to_string(),
        output_template.to_string(),
        "--".to_string(),
        canonical_url,
    ]);

    let clean_env = build_ytdlp_clean_env(deno_bin);

    Ok(ControlledCommandSpec {
        executable: ytdlp_bin.to_string_lossy().to_string(),
        args,
        clean_env,
    })
}

fn build_ytdlp_clean_env(deno_bin: &Path) -> Vec<(String, String)> {
    vec![
        (
            "DENO_INSTALL_ROOT".to_string(),
            deno_bin
                .parent()
                .unwrap_or(Path::new("."))
                .to_string_lossy()
                .to_string(),
        ),
        ("NO_COLOR".to_string(), "1".to_string()),
        ("PYTHONUTF8".to_string(), "1".to_string()),
        ("PYTHONIOENCODING".to_string(), "utf-8:replace".to_string()),
    ]
}

/// Constructs a hardened non-downloading `yt-dlp --dump-single-json` argv invocation to probe resolutions.
pub fn build_ytdlp_probe_command(
    ytdlp_bin: &Path,
    deno_bin: &Path,
    options: YtdlpCommandOptions<'_>,
    page_url: &str,
) -> Result<ControlledCommandSpec, ErrorDetail> {
    if page_url.starts_with('-')
        || !(page_url.starts_with("https://") || page_url.starts_with("http://"))
    {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Invalid or unsafe media page URL".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    let mut args = vec![
        "--ignore-config".to_string(),
        "--no-playlist".to_string(),
        "--dump-single-json".to_string(),
        "--no-warnings".to_string(),
        "--skip-download".to_string(),
    ];
    push_ytdlp_common_options(&mut args, &options)?;
    let canonical_url = crate::video::canonicalize_media_page_url(page_url);
    args.extend([
        "--js-runtimes".to_string(),
        js_runtime_arg(deno_bin),
        "--".to_string(),
        canonical_url,
    ]);
    Ok(ControlledCommandSpec {
        executable: ytdlp_bin.to_string_lossy().to_string(),
        args,
        clean_env: build_ytdlp_clean_env(deno_bin),
    })
}

/// Constructs a hardened `yt-dlp` argv invocation bound to a verified component set and local relay.
#[allow(clippy::too_many_arguments)]
pub fn build_ytdlp_command(
    ytdlp_bin: &Path,
    ffmpeg_dir: &Path,
    deno_bin: &Path,
    local_relay_proxy_url: &str,
    format_expr: &str,
    output_template: &str,
    page_url: &str,
    fragment_concurrency: u8,
) -> Result<ControlledCommandSpec, ErrorDetail> {
    let trimmed = local_relay_proxy_url.trim();
    let proxy_arg = if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    };
    build_ytdlp_command_with_options(
        ytdlp_bin,
        ffmpeg_dir,
        deno_bin,
        YtdlpCommandOptions {
            proxy_arg,
            cookies_file: None,
            cookies_from_browser: None,
            referer: None,
            ..Default::default()
        },
        format_expr,
        output_template,
        page_url,
        fragment_concurrency,
    )
}
