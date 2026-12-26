use mdm_app::RustCatchDesktopApp;
use mdm_app::clipboard::extract_downloadable_clipboard_url;
use mdm_app::control_ipc::IpcRequest;
use mdm_app::model::default_category_rules;
use mdm_app::ui::UiDialog;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ipc_req(command: &str, args: serde_json::Value) -> IpcRequest {
    IpcRequest {
        version: 1,
        token: String::new(),
        command: command.to_string(),
        args,
    }
}

#[test]
fn clipboard_url_filter_accepts_media_and_archives_but_rejects_plain_pages() {
    let rules = default_category_rules();

    for accept in [
        "https://www.youtube.com/shorts/SampleVid02?feature=share",
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        "https://youtu.be/SampleVid01",
        "https://www.bilibili.com/video/BV1xx411c7mD",
        "https://github.com/northwaterzuma/RushDrop/releases/download/v0.7.6/rushdrop-win64-portable.zip",
        "ftp://mirror.example.org/pub/disk.iso",
        "https://cdn.example.org/live/stream.m3u8",
    ] {
        assert_eq!(
            extract_downloadable_clipboard_url(accept, &rules).as_deref(),
            Some(accept),
            "should detect downloadable URL: {}",
            accept
        );
    }

    for reject in [
        "",
        "   ",
        "https://www.youtube.com/",
        "https://github.com/northwaterzuma/RushDrop",
        "check this link https://example.com/a.zip",
        "line1\nhttps://example.com/a.zip",
        "sftp://host/file.bin",
        "file:///C:/a.zip",
        "not a url",
    ] {
        assert_eq!(
            extract_downloadable_clipboard_url(reject, &rules),
            None,
            "should ignore non-downloadable clipboard text: {:?}",
            reject
        );
    }
}

#[test]
fn ui_prompt_download_opens_dialog_and_restores_from_tray() {
    let dir = temp_dir("rustcatch-v05-prompt");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));

    let (hide_resp, _) = app.handle_ipc_request(&ipc_req("ui.hide", serde_json::json!({})));
    assert!(hide_resp.ok);
    assert!(app.hidden_to_tray);

    let (prompt_resp, _) = app.handle_ipc_request(&ipc_req(
        "ui.prompt_download",
        serde_json::json!({
            "url": "https://www.youtube.com/shorts/SampleVid02?feature=share",
            "source": "浏览器扩展"
        }),
    ));
    assert!(prompt_resp.ok);
    let data = prompt_resp.data.unwrap();
    assert_eq!(data["prompted"], true);
    assert_eq!(data["open_dialog"], "DownloadInfo");
    assert!(!app.hidden_to_tray);
    assert!(app.pending_show_window);
    assert_eq!(app.open_dialog, Some(UiDialog::DownloadInfo));
    assert_eq!(app.pending_file_name, "youtube_SampleVid02.mp4");
}

#[test]
fn ui_prompt_download_respects_browser_auto_start_toggle_and_force_dialog() {
    let dir = temp_dir("rustcatch-v05-autostart-mode");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));

    let (set_resp, _) = app.handle_ipc_request(&ipc_req(
        "config.set",
        serde_json::json!({ "key": "browser_auto_start_without_dialog", "value": "true" }),
    ));
    assert!(set_resp.ok);

    let (direct_resp, _) = app.handle_ipc_request(&ipc_req(
        "ui.prompt_download",
        serde_json::json!({
            "url": "https://example.invalid/archive.zip",
            "start_now": false
        }),
    ));
    assert!(direct_resp.ok);
    let direct_data = direct_resp.data.unwrap();
    assert_eq!(direct_data["task_id"], "task-1");
    assert_eq!(app.open_dialog, None);

    let (forced_resp, _) = app.handle_ipc_request(&ipc_req(
        "ui.prompt_download",
        serde_json::json!({
            "url": "https://example.invalid/second.zip",
            "force_dialog": true
        }),
    ));
    assert!(forced_resp.ok);
    assert_eq!(app.open_dialog, Some(UiDialog::DownloadInfo));
}

#[test]
fn browser_integration_dialog_and_clipboard_config_persistence_roundtrip() {
    let dir = temp_dir("rustcatch-v05-persist");
    let logs = dir.join("logs");

    {
        let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), logs.clone());
        let (dlg_resp, _) = app.handle_ipc_request(&ipc_req(
            "ui.open_dialog",
            serde_json::json!({ "dialog": "browser" }),
        ));
        assert!(dlg_resp.ok);
        assert_eq!(dlg_resp.data.unwrap()["open_dialog"], "BrowserIntegration");

        let (c1, _) = app.handle_ipc_request(&ipc_req(
            "config.set",
            serde_json::json!({ "key": "clipboard_monitor_enabled", "value": "false" }),
        ));
        assert!(c1.ok);
        let (c2, _) = app.handle_ipc_request(&ipc_req(
            "config.set",
            serde_json::json!({ "key": "browser_auto_start_without_dialog", "value": "true" }),
        ));
        assert!(c2.ok);
    }

    {
        let app = RustCatchDesktopApp::new_persistent(dir, logs);
        assert!(!app.clipboard_monitor_enabled);
        assert!(app.browser_auto_start_without_dialog);
    }
}

#[test]
fn prepare_add_url_rejects_concatenated_urls() {
    let dir = temp_dir("rustcatch-v051-concat-url");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    let mangled = "https://www.yohttps//www.bilibili.com/video/BV1Sample001?t=0.0utube.com%2Fshorts%2FSampleVid04%3Ffeature%3Dshare";
    assert!(!app.prepare_add_url(mangled));
    let err = app.dialog_error.as_deref().unwrap_or("");
    assert!(
        err.contains("拼接"),
        "expected concatenation error hint, got: {:?}",
        err
    );
}

#[test]
fn bilibili_url_routes_to_video_category_and_clears_address_bar() {
    let dir = temp_dir("rustcatch-v051-bili-clear");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    let bili = "https://www.bilibili.com/video/BV1Sample001?t=0.0";
    assert!(app.prepare_add_url(bili));
    assert_eq!(app.open_dialog, Some(UiDialog::DownloadInfo));
    assert!(
        app.pending_file_name.ends_with(".mp4"),
        "expected .mp4 filename for Bilibili video, got {}",
        app.pending_file_name
    );
    assert_eq!(app.pending_category, "视频 (Video)");

    app.pending_start_now = false;
    assert!(app.confirm_pending_download());
    assert!(
        app.add_url_input.is_empty(),
        "expected address bar to be cleared after confirm_pending_download, got {:?}",
        app.add_url_input
    );
}

#[test]
fn strip_windows_verbatim_prefix_normalizes_drive_and_unc_paths() {
    use mdm_app::autostart::strip_windows_verbatim_prefix;
    use std::path::Path;

    assert_eq!(
        strip_windows_verbatim_prefix(Path::new(r"\\?\C:\RushDrop Test\com.rustcatch.bridge.json")),
        Path::new(r"C:\RushDrop Test\com.rustcatch.bridge.json")
    );
    assert_eq!(
        strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\rustcatch.json")),
        Path::new(r"\\server\share\rustcatch.json")
    );
    assert_eq!(
        strip_windows_verbatim_prefix(Path::new("/Users/test/bridge.json")),
        Path::new("/Users/test/bridge.json")
    );
}

#[test]
fn windows_explorer_select_arg_handles_spaces_verbatim_and_slashes() {
    use mdm_app::autostart::format_windows_explorer_select_arg;
    use std::path::Path;

    let arg = format_windows_explorer_select_arg(Path::new(
        r"\\?\C:\RushDrop Test/Downloads/youtube_SampleVid05.webm",
    ));
    assert_eq!(
        arg,
        r#"/select,"C:\RushDrop Test\Downloads\youtube_SampleVid05.webm""#
    );
}

#[test]
fn parse_ytdlp_formats_json_groups_tiers_skips_storyboard_and_picks_audio() {
    use mdm_app::runner::parse_ytdlp_formats_json;

    let sample = r#"{
        "title": "Test Video",
        "duration": 100,
        "formats": [
            {"format_id": "sb0", "ext": "mhtml", "vcodec": "none", "acodec": "none"},
            {"format_id": "137", "ext": "mp4", "height": 1080, "fps": 30, "vcodec": "avc1.640028", "acodec": "none", "tbr": 3200.0},
            {"format_id": "248", "ext": "webm", "height": 1080, "fps": 30, "vcodec": "vp9", "acodec": "none", "tbr": 2200.0},
            {"format_id": "299", "ext": "mp4", "height": 1080, "fps": 60, "vcodec": "avc1.64002a", "acodec": "none", "tbr": 4800.0},
            {"format_id": "22", "ext": "mp4", "height": 720, "fps": 30, "vcodec": "avc1.64001F", "acodec": "mp4a.40.2", "tbr": 1200.0, "filesize": 15728640},
            {"format_id": "251", "ext": "webm", "vcodec": "none", "acodec": "opus", "abr": 160.0, "tbr": 160.0}
        ]
    }"#;
    let parsed = parse_ytdlp_formats_json(sample).unwrap();
    assert_eq!(parsed.title.as_deref(), Some("Test Video"));
    assert_eq!(parsed.formats.len(), 4);
    assert_eq!(parsed.formats[0].format_id, "299");
    assert_eq!(parsed.formats[0].height, Some(1080));
    assert_eq!(parsed.formats[0].fps, Some(60));
    assert_eq!(parsed.formats[1].format_id, "137");
    assert_eq!(parsed.formats[2].format_id, "22");
    assert!(parsed.formats[2].label.contains("~15.0 MB"));
    assert!(parsed.formats[3].is_audio_only);
    assert_eq!(parsed.formats[3].format_id, "251");
    assert!(parsed.formats[3].label.contains("仅音频"));
}

#[test]
fn format_expr_and_prompt_download_honor_resolution_and_audio_only_selection() {
    use mdm_app::runner::format_expr;
    use mdm_app::ui::build_media_intent_from_selection;

    assert_eq!(format_expr(None), "bv*+ba/b");
    let cap_1080 = build_media_intent_from_selection(Some(1080), None, false);
    assert_eq!(
        format_expr(Some(&cap_1080)),
        "bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b"
    );
    let exact_fmt = build_media_intent_from_selection(Some(1080), Some("137"), false);
    assert_eq!(format_expr(Some(&exact_fmt)), "137+ba/137");
    let audio_only = build_media_intent_from_selection(None, None, true);
    assert_eq!(format_expr(Some(&audio_only)), "ba/b");

    let dir = temp_dir("rustcatch-v06-quality-prompt");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    let (r1, _) = app.handle_ipc_request(&ipc_req(
        "ui.prompt_download",
        serde_json::json!({
            "url": "https://www.bilibili.com/video/BV1Sample001?t=0.0",
            "max_height": 720,
            "quality_label": "720p 高清"
        }),
    ));
    assert!(r1.ok);
    let d1 = r1.data.unwrap();
    assert_eq!(d1["quality_mode"], "720");
    assert_eq!(d1["quality_label"], "720p 高清");
    assert_eq!(app.pending_quality_mode, "720");

    let (r2, _) = app.handle_ipc_request(&ipc_req(
        "ui.prompt_download",
        serde_json::json!({
            "url": "https://www.youtube.com/shorts/SampleVid02?feature=share",
            "audio_only": true
        }),
    ));
    assert!(r2.ok);
    let d2 = r2.data.unwrap();
    assert_eq!(d2["quality_mode"], "audio");
    assert_eq!(d2["filename"], "youtube_SampleVid02.m4a");
    assert_eq!(d2["category"], "音乐 (Music)");
}

#[test]
fn desktop_and_extension_icons_are_valid_and_complete() {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icons/icon-256.png"))
        .expect("embedded 256px PNG icon must decode");
    assert_eq!(icon.width, 256);
    assert_eq!(icon.height, 256);

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    assert!(repo_root.join("assets/icons/app.ico").is_file());
    let manifest_raw =
        std::fs::read_to_string(repo_root.join("extension/manifest.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    for size in ["16", "32", "48", "128"] {
        let rel = manifest["icons"][size].as_str().expect("manifest icons entry");
        assert!(
            repo_root.join("extension").join(rel).is_file(),
            "missing extension icon {}",
            rel
        );
        assert_eq!(manifest["action"]["default_icon"][size].as_str(), Some(rel));
    }
    let host_perms = manifest["host_permissions"]
        .as_array()
        .expect("manifest must declare static host_permissions for MV3 webRequest sniffing");
    assert!(host_perms.iter().any(|v| v.as_str() == Some("http://*/*")));
    assert!(host_perms.iter().any(|v| v.as_str() == Some("https://*/*")));
}

#[test]
fn hls_query_routing_and_referer_persistence_work_end_to_end() {
    use mdm_app::runner::{DownloadEngineMode, select_download_engine};

    assert_eq!(
        select_download_engine("https://cdn.example.com/stream/playlist.m3u8?sig=1", None, DownloadEngineMode::Auto),
        "ytdlp"
    );
    assert_eq!(
        select_download_engine("https://cdn.example.com/hls?url=a.m3u8&token=xyz", None, DownloadEngineMode::Auto),
        "ytdlp"
    );
    assert_eq!(
        select_download_engine("https://cdn.example.com/dash/manifest.mpd?auth=1", None, DownloadEngineMode::Auto),
        "ytdlp"
    );

    let dir = temp_dir("rustcatch-v062-referer");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    let (r_prompt, _) = app.handle_ipc_request(&ipc_req(
        "ui.prompt_download",
        serde_json::json!({
            "url": "https://cdn.example.com/hls/master.m3u8?sig=1",
            "filename": "sample-01.mp4",
            "referer": "https://media.example.test/watch/sample-01"
        }),
    ));
    assert!(r_prompt.ok);
    assert_eq!(
        app.pending_referer.as_deref(),
        Some("https://media.example.test/watch/sample-01")
    );
    assert!(app.confirm_pending_download());
    let prompt_task_id = app.last_task_id.clone().expect("task created");
    assert_eq!(
        app.coordinator.tasks.get(&prompt_task_id).and_then(|t| t.referer.as_deref()),
        Some("https://media.example.test/watch/sample-01")
    );

    let (r_add, _) = app.handle_ipc_request(&ipc_req(
        "task.add",
        serde_json::json!({
            "url": "https://cdn.example.com/video.mp4",
            "filename": "clip.mp4",
            "referer": "https://site.example/watch/99",
            "start_now": false
        }),
    ));
    assert!(r_add.ok);
    let add_task_id = r_add.data.unwrap()["task_id"].as_str().unwrap().to_string();
    assert_eq!(
        app.coordinator.tasks.get(&add_task_id).and_then(|t| t.referer.as_deref()),
        Some("https://site.example/watch/99")
    );
}

#[test]
fn official_extension_manifest_key_derives_fixed_extension_id() {
    use mdm_app::autostart::{
        OFFICIAL_CHROME_EXTENSION_ID, derive_chrome_extension_id_from_base64_spki,
    };

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    let manifest_raw =
        std::fs::read_to_string(repo_root.join("extension/manifest.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    let key_b64 = manifest["key"]
        .as_str()
        .expect("extension/manifest.json must contain permanent RSA public key");
    let derived = derive_chrome_extension_id_from_base64_spki(key_b64)
        .expect("manifest key must decode cleanly from base64 SPKI DER");
    assert_eq!(derived, OFFICIAL_CHROME_EXTENSION_ID);
    assert_eq!(derived.len(), 32);
    assert!(derived.chars().all(|c| ('a'..='p').contains(&c)));
}

#[test]
fn ensure_official_browser_bridge_registered_respects_disable_guard() {
    let dir = temp_dir("rustcatch-v064-auto-bridge");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    // Under missing sibling nmhost (test binary dir), startup auto-register is a safe no-op.
    app.ensure_official_browser_bridge_registered();

    // Even when extra ID is empty or duplicates the official ID, manifest always includes OFFICIAL_CHROME_EXTENSION_ID.
    let manifest_empty = app.build_browser_bridge_manifest("");
    let expected_origin = format!(
        "chrome-extension://{}/",
        mdm_app::autostart::OFFICIAL_CHROME_EXTENSION_ID
    );
    let origins = manifest_empty["allowed_origins"].as_array().unwrap();
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0].as_str(), Some(expected_origin.as_str()));

    let manifest_extra = app.build_browser_bridge_manifest("customtestid0000000000000000000");
    let origins_extra = manifest_extra["allowed_origins"].as_array().unwrap();
    assert_eq!(origins_extra.len(), 2);
    assert!(origins_extra.iter().any(|v| v.as_str() == Some(expected_origin.as_str())));
    assert!(origins_extra.iter().any(|v| v.as_str() == Some("chrome-extension://customtestid0000000000000000000/")));
}

#[test]
fn sync_extension_directory_copies_updates_and_prunes_stale_files() {
    let root = temp_dir("rushdrop-v071-ext-sync");
    let src = root.join("bundled");
    let dst = root.join("stable");
    std::fs::create_dir_all(src.join("icons")).unwrap();
    std::fs::create_dir_all(dst.join("old_dir")).unwrap();

    // Missing manifest.json must be rejected.
    assert!(mdm_app::autostart::sync_extension_directory(&src, &dst).is_err());

    std::fs::write(src.join("manifest.json"), r#"{"version":"1.1.0"}"#).unwrap();
    std::fs::write(src.join("background.js"), "console.log('v2');").unwrap();
    std::fs::write(src.join("icons").join("icon-16.png"), b"png-bytes").unwrap();
    std::fs::write(dst.join("obsolete.js"), "old").unwrap();
    std::fs::write(dst.join("old_dir").join("stale.txt"), "stale").unwrap();
    std::fs::write(dst.join("background.js"), "console.log('v1');").unwrap();

    let count = mdm_app::autostart::sync_extension_directory(&src, &dst).unwrap();
    assert_eq!(count, 3);
    assert_eq!(
        std::fs::read_to_string(dst.join("manifest.json")).unwrap(),
        r#"{"version":"1.1.0"}"#
    );
    assert_eq!(
        std::fs::read_to_string(dst.join("background.js")).unwrap(),
        "console.log('v2');"
    );
    assert_eq!(
        std::fs::read(dst.join("icons").join("icon-16.png")).unwrap(),
        b"png-bytes"
    );
    assert!(!dst.join("obsolete.js").exists());
    assert!(!dst.join("old_dir").exists());

    // Self-sync is a safe no-op returning 0.
    assert_eq!(mdm_app::autostart::sync_extension_directory(&dst, &dst).unwrap(), 0);
}

#[test]
fn douyin_modal_url_canonicalizes_and_infers_video_filename() {
    let dir = temp_dir("rushdrop-douyin-modal");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    let modal_url =
        "https://www.douyin.com/user/self?from_tab_name=main&modal_id=7721541441248169103&showTab=like";
    assert!(app.prepare_add_url(modal_url));
    assert_eq!(
        app.pending_url,
        "https://www.douyin.com/video/7721541441248169103"
    );
    assert_eq!(app.pending_file_name, "douyin_7721541441248169103.mp4");
    let _ = std::fs::remove_dir_all(&dir);
}
