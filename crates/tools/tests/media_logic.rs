//! Real product-code tests for yt-dlp error classification and media format selection.
//! Covers TEST-06F (error categories) and TEST-07D (selection strategy).

use mdm_ipc::{MediaIntent, MediaKind, MediaPreset, SizeKind, SubtitlePolicy};
use mdm_tools::media_policy::{select_formats, FormatChoice, TrackRole};
use mdm_tools::ytdlp_errors::{classify_ytdlp_stderr, YtDlpErrorCategory};

fn mk_format(id: &str, role: TrackRole, h: Option<u32>, vcodec: Option<&str>, acodec: Option<&str>) -> FormatChoice {
    FormatChoice {
        format_id: id.to_string(),
        role,
        protocol: "https".to_string(),
        video_codec: vcodec.map(str::to_string),
        audio_codec: acodec.map(str::to_string),
        container: "mp4".to_string(),
        width: None,
        height: h,
        fps: Some(30),
        dynamic_range: "SDR".to_string(),
        language: Some("original".to_string()),
        is_original: true,
        is_auto_caption: false,
        bitrate_kbps: Some(5000),
        size_bytes: Some(1024 * 1024),
        size_kind: SizeKind::Exact,
    }
}

fn intent() -> MediaIntent {
    MediaIntent {
        version: 1,
        kind: MediaKind::VideoAudio,
        preset: MediaPreset::HighestQuality,
        max_height: None,
        codec_preference: vec!["av1".into(), "vp9".into(), "h264".into()],
        container: "auto".into(),
        hdr: "preserve".into(),
        audio_language: "original".into(),
        subtitles: SubtitlePolicy { languages: vec![], source: "manual_preferred".into(), mode: "sidecar".into(), required: false },
        allow_quality_downgrade: false,
        allow_transcode: false,
        require_exact_format: false,
        selected_format_ids: vec![],
    }
}

// ---------- TEST-06F: error classification must not conflate all 403 ----------

#[test]
fn test_error_classifier_distinguishes_all_categories() {
    let cases: Vec<(&str, YtDlpErrorCategory)> = vec![
        ("HTTP Error 429: Too Many Requests", YtDlpErrorCategory::RateLimited),
        ("Sign in to confirm you're not a bot", YtDlpErrorCategory::BotBlocked),
        ("Your IP is being blocked", YtDlpErrorCategory::IpBlocked),
        ("Video not available in your country", YtDlpErrorCategory::GeoBlocked),
        ("Cookies are no longer valid", YtDlpErrorCategory::AuthRejected),
        ("This private video is unavailable", YtDlpErrorCategory::AuthRequired),
        ("Requested format is not available", YtDlpErrorCategory::FormatUnavailable),
        ("Unable to extract video info", YtDlpErrorCategory::ExtractorChanged),
        ("Widevine DRM protected", YtDlpErrorCategory::DrmProtected),
        ("No space left on device", YtDlpErrorCategory::DiskFull),
        ("ERROR: postprocessing: ffmpeg exited with code 1", YtDlpErrorCategory::MergeFailed),
        ("connection reset by peer", YtDlpErrorCategory::Network),
    ];
    for (msg, expected) in cases {
        let (got, _) = classify_ytdlp_stderr(msg);
        assert_eq!(got, expected, "misclassified: {}", msg);
    }
}

#[test]
fn test_only_network_and_rate_limited_are_retryable() {
    for (msg, retryable) in [
        ("HTTP Error 429: Too Many Requests", true),
        ("connection reset by peer", true),
        ("Private video", false),
        ("Widevine DRM protected", false),
        ("Requested format is not available", false),
    ] {
        let (_, detail) = classify_ytdlp_stderr(msg);
        assert_eq!(detail.retryable, retryable, "retryable wrong for: {}", msg);
    }
}

#[test]
fn test_rate_limited_has_retry_after() {
    let (_, detail) = classify_ytdlp_stderr("HTTP Error 429: Too Many Requests");
    assert_eq!(detail.retry_after_ms, Some(60_000));
}

#[test]
fn test_youtube_api_403_only_images_classifies_as_ip_blocked() {
    let real_stderr = "\
WARNING: [youtube] SampleVid02: Unable to download API page: HTTP Error 403: Forbidden (caused by <HTTPError 403: Forbidden>)
WARNING: Only images are available for download. use --list-formats to see them
ERROR: [youtube] SampleVid02: Requested format is not available. Use --list-formats for a list of available formats";
    let (cat, detail) = classify_ytdlp_stderr(real_stderr);
    assert_eq!(cat, YtDlpErrorCategory::IpBlocked);
    assert_eq!(detail.code, mdm_ipc::ErrorCode::IpBlocked);
    assert!(detail.message.contains("403"));
    assert!(detail.message.contains("cookies.txt"));
}

#[test]
fn test_weibo_visitor_gate_classifies_as_auth_required() {
    let real_stderr = "\
WARNING: [generic] Falling back on generic information extractor
ERROR: Unsupported URL: https://passport.weibo.com/visitor/visitor?entry=miniblog&a=enter&url=https%3A%2F%2Fweibo.com%2F&domain=weibo.com";
    let (cat, detail) = classify_ytdlp_stderr(real_stderr);
    assert_eq!(cat, YtDlpErrorCategory::AuthRequired);
    assert_eq!(detail.code, mdm_ipc::ErrorCode::AuthRequired);
    assert!(!detail.retryable);
    assert!(detail.message.contains("微博触发访客/登录校验"));
    assert!(detail.message.contains("cookies.txt"));
}

#[test]
fn test_ssl_unexpected_eof_classifies_as_network_with_tls_hint() {
    let real_stderr = "\
ERROR: [download] Got error: [SSL: UNEXPECTED_EOF_WHILE_READING] EOF occurred in violation of protocol (_ssl.c:1087). Giving up after 10 retries";
    let (cat, detail) = classify_ytdlp_stderr(real_stderr);
    assert_eq!(cat, YtDlpErrorCategory::Network);
    assert_eq!(detail.code, mdm_ipc::ErrorCode::NetworkError);
    assert!(detail.retryable);
    assert!(detail.message.contains("UNEXPECTED_EOF_WHILE_READING"));
    assert!(detail.message.contains("Chrome TLS"));
}

#[test]
fn test_youtube_bot_check_mojibake_and_cookies_hint_classify_as_bot_blocked() {
    let mojibake_stderr = "ERROR: [youtube] SampleVid03: Sign in to confirm you\u{FFFD}\u{FFFD}re not a bot. This helps protect our community. Use --cookies-from-browser or --cookies for the authentication.";
    let (cat, detail) = classify_ytdlp_stderr(mojibake_stderr);
    assert_eq!(cat, YtDlpErrorCategory::BotBlocked);
    assert_eq!(detail.code, mdm_ipc::ErrorCode::BotBlocked);
    assert!(!detail.retryable);
    assert!(detail.message.contains("同步当前站点 Cookies"));

    let hint_only = "ERROR: Use --cookies-from-browser or --cookies for the authentication.";
    let (cat2, _) = classify_ytdlp_stderr(hint_only);
    assert_eq!(cat2, YtDlpErrorCategory::BotBlocked);
}

// ---------- TEST-07D: format selection ----------

#[test]
fn test_highest_quality_picks_tallest_available() {
    let mut i = intent();
    i.max_height = Some(1080);
    let available = vec![
        mk_format("720p", TrackRole::VideoOnly, Some(720), Some("av1"), None),
        mk_format("1080p", TrackRole::VideoOnly, Some(1080), Some("av1"), None),
        mk_format("audio", TrackRole::AudioOnly, None, None, Some("aac")),
    ];
    let r = select_formats(&i, &available).unwrap();
    assert_eq!(r.selected_video.unwrap().format_id, "1080p");
    assert_eq!(r.selected_audio.unwrap().format_id, "audio");
    assert!(!r.quality_downgraded);
}

#[test]
fn test_max_height_is_upper_bound_not_guarantee() {
    let mut i = intent();
    i.max_height = Some(2160);
    let available = vec![
        mk_format("1080p", TrackRole::VideoOnly, Some(1080), Some("h264"), None),
        mk_format("audio", TrackRole::AudioOnly, None, None, Some("aac")),
    ];
    let r = select_formats(&i, &available).unwrap();
    // Up to 2160 is allowed; 1080 must be accepted, not rejected as "not 4K".
    assert_eq!(r.selected_video.unwrap().height, Some(1080));
}

#[test]
fn test_exact_missing_format_fails_without_silent_downgrade() {
    let mut i = intent();
    i.require_exact_format = true;
    i.selected_format_ids = vec!["2160p60-hdr".to_string()];
    let available = vec![mk_format("1080p", TrackRole::VideoOnly, Some(1080), Some("h264"), None)];
    let e = select_formats(&i, &available).unwrap_err();
    assert_eq!(e.code, mdm_ipc::ErrorCode::FormatUnavailable);
}

#[test]
fn test_existing_exact_format_is_honored() {
    let mut i = intent();
    i.require_exact_format = true;
    i.selected_format_ids = vec!["1080p".to_string()];
    let available = vec![
        mk_format("720p", TrackRole::VideoOnly, Some(720), Some("h264"), None),
        mk_format("1080p", TrackRole::VideoOnly, Some(1080), Some("h264"), None),
    ];
    let r = select_formats(&i, &available).unwrap();
    assert_eq!(r.selected_video.unwrap().format_id, "1080p");
    assert!(!r.quality_downgraded);
}

#[test]
fn test_incompatible_codec_explicitly_rejected_when_transcode_disallowed() {
    let mut i = intent();
    i.container = "mp4".to_string();
    i.allow_transcode = false;
    i.require_exact_format = true;
    i.selected_format_ids = vec!["vp8".to_string()];
    // VP8 cannot be muxed into MP4. The product must reject rather than
    // pretend a format change is a conversion.
    let fmt = mk_format("vp8", TrackRole::VideoOnly, Some(1080), Some("vp8"), None);
    let available = vec![fmt];
    let e = select_formats(&i, &available).unwrap_err();
    assert_eq!(e.code, mdm_ipc::ErrorCode::FormatUnavailable);
    assert!(e.message.contains("transcode"), "must explain transcode is required");
}

#[test]
fn test_parse_ffmpeg_progress_line() {
    use mdm_tools::parse_ffmpeg_progress_line;

    let sample = "frame= 6300 fps= 31 q=-1.0 size=   16896KiB time=00:03:34.02 bitrate= 646.7kbits/s speed=1.03x elapsed=0:03:27.53";
    let p = parse_ffmpeg_progress_line(sample).expect("must parse real task-9 ffmpeg progress");
    assert_eq!(p.size_bytes, 16_896 * 1024);
    assert_eq!(p.bitrate_bps, (646.7_f64 * 1000.0 / 8.0).round() as u64);
    assert_eq!(p.speed_x, Some(1.03));
    assert_eq!(p.time_str.as_deref(), Some("00:03:34.02"));

    let lsize = "Lsize=  2.5MiB time=00:00:20.00 bitrate=1.0Mbits/s speed=2.5x";
    let p2 = parse_ffmpeg_progress_line(lsize).expect("must parse Lsize/MiB/Mbits");
    assert_eq!(p2.size_bytes, (2.5_f64 * 1_048_576.0).round() as u64);
    assert_eq!(p2.bitrate_bps, 125_000);
    assert_eq!(p2.speed_x, Some(2.5));

    let kb_na = "size=1024kB time=00:00:10.00 bitrate=N/A speed=N/A";
    let p3 = parse_ffmpeg_progress_line(kb_na).expect("must parse kB with N/A bitrate/speed");
    assert_eq!(p3.size_bytes, 1_024_000);
    assert_eq!(p3.bitrate_bps, 0);
    assert_eq!(p3.speed_x, None);

    assert!(parse_ffmpeg_progress_line("WARNING: [generic] Falling back").is_none());
    assert!(parse_ffmpeg_progress_line("[mov,mp4,m4a] Found duplicated MOOV Atom").is_none());
    assert!(parse_ffmpeg_progress_line("filesize=1024KiB time=00:00:01.00").is_none());
}

#[test]
fn test_douyin_fresh_cookies_403_classifies_as_auth_required() {
    let stderr = "WARNING: [Douyin] 7721541441248169103: Failed to download web detail JSON: HTTP Error 403: Forbidden\n\
ERROR: [Douyin] 7721541441248169103: Fresh cookies (not necessarily logged in) are needed";
    let (cat, detail) = classify_ytdlp_stderr(stderr);
    assert_eq!(cat, YtDlpErrorCategory::AuthRequired);
    assert_eq!(detail.code, mdm_ipc::ErrorCode::AuthRequired);
    assert!(!detail.retryable);
    assert!(detail.message.contains("Cookies"), "unexpected message: {}", detail.message);
}
