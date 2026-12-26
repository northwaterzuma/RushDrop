//! Real product-code tests for HLS/DASH parsing safety and yt-dlp argv hardening.
//! Covers TEST-05B (manifest safety) and TEST-06/12A (no shell, locked paths).

use mdm_ipc::ErrorCode;
use mdm_tools::components::{
    ComponentEntry, ComponentLockManifest, ComponentVerificationCache, hash_file_streaming,
};
use mdm_tools::proc::build_ytdlp_command;
use mdm_tools::streams::DrmStatus;
use mdm_tools::streams::{parse_dash_manifest, parse_hls_manifest, resolve_and_validate_media_uri};
use mdm_tools::video::{extract_weibo_visitor_target, extract_youtube_identity};
use std::path::Path;

const BASE: &str = "https://cdn.example.invalid/hls/master.m3u8";

// ---------- TEST-05B: manifest URI validation (SSRF / local file) ----------

#[test]
fn test_manifest_uri_rejects_file_javascript_data_and_non_http() {
    for bad in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/plain,x",
        "ftp://host/a",
    ] {
        assert!(
            resolve_and_validate_media_uri(BASE, bad).is_err(),
            "must reject {}",
            bad
        );
    }
}

#[test]
fn test_manifest_uri_resolves_relative_segments() {
    let r = resolve_and_validate_media_uri(BASE, "seg001.ts").unwrap();
    assert_eq!(r, "https://cdn.example.invalid/hls/seg001.ts");
    let r2 = resolve_and_validate_media_uri(BASE, "/absolute/seg.ts").unwrap();
    assert_eq!(r2, "https://cdn.example.invalid/absolute/seg.ts");
}

// ---------- TEST-05B: HLS DRM classification and discontinuity ----------

#[test]
fn test_hls_aes128_is_standard_not_drm() {
    let m3u8 = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\nseg1.ts\n";
    let p = parse_hls_manifest(BASE, m3u8).unwrap();
    assert_eq!(p.drm, DrmStatus::StandardHlsAes128);
    assert_eq!(p.segments.len(), 1);
}

#[test]
fn test_hls_fairplay_and_widevine_keyformats_are_protected() {
    for key_line in [
        "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"\n",
        "#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.apple.streamingkeydelivery\"\n",
    ] {
        let m3u8 = format!("#EXTM3U\n{}seg.ts\n", key_line);
        let e = parse_hls_manifest(BASE, &m3u8).unwrap_err();
        assert_eq!(e.code, ErrorCode::DrmProtected);
    }
}

#[test]
fn test_hls_discontinuity_and_byterange_identity() {
    let m3u8 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\nseg0.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-BYTERANGE:1024@0\nseg1.ts\n";
    let p = parse_hls_manifest(BASE, m3u8).unwrap();
    assert_eq!(p.segments[0].sequence, 5);
    assert_eq!(p.segments[0].discontinuity_seq, 0);
    assert_eq!(p.segments[1].sequence, 6);
    assert_eq!(p.segments[1].discontinuity_seq, 1);
    assert_eq!(p.segments[1].byte_range, Some((0, 1024)));
}

// ---------- TEST-05B: DASH XXE + DRM ----------

#[test]
fn test_dash_rejects_xxe_and_content_protection() {
    let xxe =
        "<?xml version=\"1.0\"?><!DOCTYPE mpd [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><MPD/>";
    assert_eq!(
        parse_dash_manifest("https://cdn.example.invalid/a.mpd", xxe)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    let drm = "<MPD><Period><ContentProtection cenc:pssh=\"AAA\"/></Period></MPD>";
    assert_eq!(
        parse_dash_manifest("https://cdn.example.invalid/a.mpd", drm)
            .unwrap_err()
            .code,
        ErrorCode::DrmProtected
    );
}

// ---------- TEST-06 / TEST-12A: subprocess argv hardening ----------

#[test]
fn test_ytdlp_command_uses_locked_paths_and_no_shell_injection() {
    let spec = build_ytdlp_command(
        Path::new("C:/Program Files/RustCatch/components/yt-dlp.exe"),
        Path::new("C:/Program Files/RustCatch/components/ffmpeg"),
        Path::new("C:/Program Files/RustCatch/components/deno.exe"),
        "http://127.0.0.1:19876",
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://www.youtube.com/watch?v=abc123",
        99, // clamp to <=8
    )
    .unwrap();
    assert!(spec.executable.ends_with("yt-dlp.exe"));
    assert!(spec.args.contains(&"--ignore-config".to_string()));
    assert!(spec.args.contains(&"--js-runtimes".to_string()));
    assert!(spec.args.iter().any(|arg| arg.starts_with("deno:")));
    assert!(spec.args.contains(&"--no-exec".to_string()));
    // Never pass --keep-video: yt-dlp FFmpegMergerPP natively deletes intermediate video/audio
    // stream files only after a verified exit-0 merge, preventing 3-file leftovers on disk.
    assert!(!spec.args.contains(&"--keep-video".to_string()));
    // fragment concurrency clamped
    assert!(spec.args.contains(&"8".to_string()));
    assert!(!spec.args.contains(&"99".to_string()));
    // page URL passed as a discrete argv after "--", never shell-joined
    let dash = spec.args.iter().position(|a| a == "--").unwrap();
    assert_eq!(
        spec.args[dash + 1],
        "https://www.youtube.com/watch?v=abc123"
    );
    // no shell metacharacters are introduced into a standalone "command" string
    assert!(
        !spec
            .args
            .iter()
            .any(|a| a.contains("&&") || a.contains("; "))
    );
    assert!(
        spec.clean_env
            .iter()
            .any(|(k, v)| k == "PYTHONUTF8" && v == "1")
    );
    assert!(
        spec.clean_env
            .iter()
            .any(|(k, v)| k == "PYTHONIOENCODING" && v == "utf-8:replace")
    );
}

#[test]
fn test_ytdlp_command_rejects_unsafe_page_url() {
    for bad in [
        "-evil-flag",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "not-a-url",
    ] {
        let r = build_ytdlp_command(
            Path::new("yt-dlp.exe"),
            Path::new("ffmpeg"),
            Path::new("deno.exe"),
            "http://127.0.0.1:1",
            "bv",
            "%(id)s",
            bad,
            4,
        );
        assert!(r.is_err(), "must reject unsafe URL {}", bad);
    }
}

#[test]
fn test_ytdlp_probe_command_builds_dump_json_and_rejects_unsafe_url() {
    use mdm_tools::{YtdlpCommandOptions, build_ytdlp_probe_command};

    let spec = build_ytdlp_probe_command(
        Path::new("yt-dlp.exe"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: Some("http://127.0.0.1:7890"),
            cookies_file: None,
            referer: None,
            ..Default::default()
        },
        "https://www.youtube.com/watch?v=abc123",
    )
    .unwrap();
    assert!(spec.args.contains(&"--dump-single-json".to_string()));
    assert!(spec.args.contains(&"--skip-download".to_string()));
    assert!(spec.args.contains(&"--no-playlist".to_string()));
    assert!(spec.args.contains(&"--ignore-config".to_string()));
    assert!(spec.clean_env.iter().any(|(k, v)| k == "PYTHONUTF8" && v == "1"));
    assert!(
        spec.clean_env
            .iter()
            .any(|(k, v)| k == "PYTHONIOENCODING" && v == "utf-8:replace")
    );
    assert!(
        build_ytdlp_probe_command(
            Path::new("yt-dlp.exe"),
            Path::new("deno.exe"),
            YtdlpCommandOptions::default(),
            "-evil-flag"
        )
        .is_err()
    );
}

#[test]
fn test_ytdlp_command_options_proxy_modes_and_cookies() {
    use mdm_tools::{YtdlpCommandOptions, build_ytdlp_command_with_options};

    // direct: explicit `--proxy ""`
    let direct = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: Some(""),
            cookies_file: None,
            referer: None,
            ..Default::default()
        },
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://www.youtube.com/watch?v=abc123",
        4,
    )
    .unwrap();
    let idx = direct.args.iter().position(|a| a == "--proxy").unwrap();
    assert_eq!(direct.args[idx + 1], "");

    // system: omit `--proxy` so OS/env proxy applies
    let system = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: None,
            cookies_file: None,
            referer: None,
            ..Default::default()
        },
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://www.youtube.com/watch?v=abc123",
        4,
    )
    .unwrap();
    assert!(!system.args.contains(&"--proxy".to_string()));

    // cookies file valid vs leading dash injection
    let cookies = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: Some("http://127.0.0.1:7897"),
            cookies_file: Some(Path::new("C:/RushDrop/cookies.txt")),
            referer: None,
            ..Default::default()
        },
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://www.youtube.com/watch?v=abc123",
        4,
    )
    .unwrap();
    let cidx = cookies.args.iter().position(|a| a == "--cookies").unwrap();
    assert_eq!(cookies.args[cidx + 1], "C:/RushDrop/cookies.txt");

    let bad_cookies = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: None,
            cookies_file: Some(Path::new("--exec=calc")),
            referer: None,
            ..Default::default()
        },
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://www.youtube.com/watch?v=abc123",
        4,
    );
    assert!(bad_cookies.is_err());
}

// ---------- TEST-07A: YouTube identity normalization ----------

#[test]
fn test_youtube_watch_shorts_and_you_be_identity() {
    assert_eq!(
        extract_youtube_identity("https://www.youtube.com/watch?v=abc123"),
        Some(("youtube".into(), "abc123".into()))
    );
    assert_eq!(
        extract_youtube_identity("https://www.youtube.com/shorts/xyz789"),
        Some(("youtube".into(), "xyz789".into()))
    );
    assert_eq!(
        extract_youtube_identity("https://youtu.be/shortid"),
        Some(("youtube".into(), "shortid".into()))
    );
    assert_eq!(
        extract_youtube_identity("https://example.invalid/watch?v=x"),
        None
    );
}

// ---------- Weibo visitor-gate redirect recovery ----------

#[test]
fn test_weibo_visitor_redirect_recovers_real_media_url() {
    let line = "[redirect] Following redirect to https://passport.weibo.com/visitor/visitor?entry=krvideo&a=enter&url=https%3A%2F%2Fweibo.com%2Ftv%2Fshow%2F1034%3A0000000000000001%3Ffrom%3Dold_pc_videoshow&domain=.weibo.com";
    assert_eq!(
        extract_weibo_visitor_target(line),
        Some("https://weibo.com/tv/show/1034:0000000000000001?from=old_pc_videoshow".into())
    );
}

#[test]
fn test_non_visitor_redirects_are_ignored() {
    assert_eq!(
        extract_weibo_visitor_target("[redirect] Following redirect to https://example.com/video"),
        None
    );
    assert_eq!(
        extract_weibo_visitor_target("[generic] unrelated line"),
        None
    );
    // Gate whose url= target is not a weibo host must be rejected.
    assert_eq!(
        extract_weibo_visitor_target(
            "[redirect] Following redirect to https://passport.weibo.com/visitor/visitor?url=https%3A%2F%2Fevil.example%2Fx"
        ),
        None
    );
    // Gate whose url= target is bare Weibo root homepage must also be rejected.
    assert_eq!(
        extract_weibo_visitor_target(
            "[redirect] Following redirect to https://passport.weibo.com/visitor/visitor?entry=miniblog&a=enter&url=https%3A%2F%2Fweibo.com%2F&domain=weibo.com"
        ),
        None
    );
}

#[test]
fn test_component_verification_cache_avoids_redundant_hashing_and_detects_tamper() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rustcatch-comp-cache-{}-{}",
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let tool_path = dir.join("tool.bin");
    std::fs::write(&tool_path, b"initial-component-bytes").unwrap();
    let expected_sha = hash_file_streaming(&tool_path).unwrap();

    let manifest = ComponentLockManifest {
        schema_version: 1,
        project: "RustCatch".to_string(),
        component_set_id: Some("test-set-v1".to_string()),
        status: "resolved_verified".to_string(),
        platform_triple: "test".to_string(),
        components: vec![ComponentEntry {
            id: "yt-dlp".to_string(),
            role: "extract".to_string(),
            version: Some("1.0.0".to_string()),
            sha256: Some(expected_sha),
            relative_executable: Some("tool.bin".to_string()),
            compatibility_verified: true,
            status: "verified".to_string(),
        }],
    };

    let cache = ComponentVerificationCache::new();
    assert_eq!(
        manifest.verify_ready_for_execution_cached(&dir, &cache).unwrap(),
        "test-set-v1"
    );
    assert_eq!(cache.hash_computations(), 1);

    // Second check with unchanged metadata hits cache with zero extra hashing.
    assert_eq!(
        manifest.verify_ready_for_execution_cached(&dir, &cache).unwrap(),
        "test-set-v1"
    );
    assert_eq!(cache.hash_computations(), 1);

    // Tamper with content and length -> cache invalidates and SHA-256 mismatch is caught.
    std::fs::write(&tool_path, b"tampered-component-bytes-longer").unwrap();
    let err = manifest
        .verify_ready_for_execution_cached(&dir, &cache)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ToolUnavailable);
    assert_eq!(cache.hash_computations(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_ytdlp_tls_fallback_and_chunk_size_options() {
    use mdm_tools::{YtdlpCommandOptions, build_ytdlp_command_with_options};

    let spec = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            impersonate_chrome: true,
            legacy_ssl: true,
            http_chunk_size: Some("10M"),
            ..Default::default()
        },
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://www.bilibili.com/video/BV1Sample001",
        1,
    )
    .unwrap();
    let imp_idx = spec.args.iter().position(|a| a == "--impersonate").unwrap();
    assert_eq!(spec.args[imp_idx + 1], "chrome");
    assert!(spec.args.contains(&"--legacy-server-connect".to_string()));
    let chunk_idx = spec.args.iter().position(|a| a == "--http-chunk-size").unwrap();
    assert_eq!(spec.args[chunk_idx + 1], "10M");

    assert!(
        build_ytdlp_command_with_options(
            Path::new("yt-dlp.exe"),
            Path::new("ffmpeg"),
            Path::new("deno.exe"),
            YtdlpCommandOptions {
                http_chunk_size: Some("--exec=calc"),
                ..Default::default()
            },
            "bv*+ba/b",
            "%(id)s.%(ext)s",
            "https://www.bilibili.com/video/BV1Sample001",
            1,
        )
        .is_err()
    );
}

#[test]
fn test_ytdlp_command_and_probe_honor_valid_referer_and_reject_unsafe_referer() {
    use mdm_tools::{
        YtdlpCommandOptions, build_ytdlp_command_with_options, build_ytdlp_probe_command,
    };

    let dl = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: None,
            cookies_file: None,
            referer: Some("https://media.example.test/watch/sample-01"),
            ..Default::default()
        },
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://cdn.example.com/hls/master.m3u8?token=abc",
        4,
    )
    .unwrap();
    let ridx = dl.args.iter().position(|a| a == "--referer").unwrap();
    assert_eq!(dl.args[ridx + 1], "https://media.example.test/watch/sample-01");

    let probe = build_ytdlp_probe_command(
        Path::new("yt-dlp.exe"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: None,
            cookies_file: None,
            referer: Some("https://example.org/watch/123"),
            ..Default::default()
        },
        "https://cdn.example.com/hls/master.m3u8",
    )
    .unwrap();
    let pidx = probe.args.iter().position(|a| a == "--referer").unwrap();
    assert_eq!(probe.args[pidx + 1], "https://example.org/watch/123");

    for bad_ref in ["--exec=calc", "javascript:alert(1)", "ftp://example.com"] {
        assert!(
            build_ytdlp_command_with_options(
                Path::new("yt-dlp.exe"),
                Path::new("ffmpeg"),
                Path::new("deno.exe"),
                YtdlpCommandOptions {
                    proxy_arg: None,
                    cookies_file: None,
                    referer: Some(bad_ref),
                    ..Default::default()
                },
                "bv*+ba/b",
                "%(id)s.%(ext)s",
                "https://cdn.example.com/hls/master.m3u8",
                4,
            )
            .is_err()
        );
        assert!(
            build_ytdlp_probe_command(
                Path::new("yt-dlp.exe"),
                Path::new("deno.exe"),
                YtdlpCommandOptions {
                    proxy_arg: None,
                    cookies_file: None,
                    referer: Some(bad_ref),
                    ..Default::default()
                },
                "https://cdn.example.com/hls/master.m3u8",
            )
            .is_err()
        );
    }
}

#[test]
fn cookies_file_takes_precedence_and_browser_allowlist_blocks_injection() {
    use mdm_tools::{build_ytdlp_command_with_options, build_ytdlp_probe_command, YtdlpCommandOptions};
    let both = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: None,
            cookies_file: Some(Path::new("C:/safe/cookies.txt")),
            cookies_from_browser: Some("firefox"),
            ..Default::default()
        },
        "bv*+ba/b",
        "%(id)s.%(ext)s",
        "https://www.youtube.com/watch?v=SampleVid03",
        4,
    )
    .unwrap();
    assert!(both.args.iter().any(|a| a == "--cookies"));
    assert!(!both.args.iter().any(|a| a == "--cookies-from-browser"));

    let browser_only = build_ytdlp_probe_command(
        Path::new("yt-dlp.exe"),
        Path::new("deno.exe"),
        YtdlpCommandOptions {
            proxy_arg: None,
            cookies_file: None,
            cookies_from_browser: Some("FireFox"),
            ..Default::default()
        },
        "https://www.youtube.com/watch?v=SampleVid03",
    )
    .unwrap();
    let idx = browser_only
        .args
        .iter()
        .position(|a| a == "--cookies-from-browser")
        .unwrap();
    assert_eq!(browser_only.args[idx + 1], "firefox");

    for bad in ["--exec=calc", "chrome;whoami", "edge/../../etc", "netscape"] {
        assert!(
            build_ytdlp_probe_command(
                Path::new("yt-dlp.exe"),
                Path::new("deno.exe"),
                YtdlpCommandOptions {
                    cookies_from_browser: Some(bad),
                    ..Default::default()
                },
                "https://www.youtube.com/watch?v=SampleVid03",
            )
            .is_err(),
            "must reject unsafe browser value: {}",
            bad
        );
    }
}

#[test]
fn test_douyin_modal_url_canonicalization_and_ytdlp_argv() {
    use mdm_tools::{
        YtdlpCommandOptions, build_ytdlp_command_with_options, build_ytdlp_probe_command,
        canonicalize_media_page_url, extract_douyin_video_id,
    };

    let modal_url = "https://www.douyin.com/user/self?from_tab_name=main&modal_id=7721541441248169103&showTab=like";
    assert_eq!(
        extract_douyin_video_id(modal_url).as_deref(),
        Some("7721541441248169103")
    );
    assert_eq!(
        canonicalize_media_page_url(modal_url),
        "https://www.douyin.com/video/7721541441248169103"
    );
    assert_eq!(
        extract_douyin_video_id("https://live.douyin.com/123456789012?modal_id=7721541441248169103"),
        None
    );
    assert_eq!(
        canonicalize_media_page_url("https://www.douyin.com/discover?modal_id=abc"),
        "https://www.douyin.com/discover?modal_id=abc"
    );
    assert_eq!(
        canonicalize_media_page_url("https://www.douyin.com/note/7721541441248169103"),
        "https://www.douyin.com/note/7721541441248169103"
    );

    let dl = build_ytdlp_command_with_options(
        Path::new("yt-dlp.exe"),
        Path::new("ffmpeg_dir"),
        Path::new("qjs.exe"),
        YtdlpCommandOptions::default(),
        "best",
        "out.%(ext)s",
        modal_url,
        4,
    )
    .unwrap();
    assert_eq!(
        dl.args.last().map(String::as_str),
        Some("https://www.douyin.com/video/7721541441248169103")
    );

    let probe = build_ytdlp_probe_command(
        Path::new("yt-dlp.exe"),
        Path::new("qjs.exe"),
        YtdlpCommandOptions::default(),
        modal_url,
    )
    .unwrap();
    assert_eq!(
        probe.args.last().map(String::as_str),
        Some("https://www.douyin.com/video/7721541441248169103")
    );
}
