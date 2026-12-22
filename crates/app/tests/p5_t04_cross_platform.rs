use mdm_app::RustCatchDesktopApp;
use mdm_app::autostart::{
    TargetOs, apply_os_autostart, detect_platform_capabilities, linux_autostart_desktop_path,
    macos_launch_agent_path, native_host_manifest_paths, query_linux_autostart_at,
    query_macos_autostart_at, render_linux_autostart_desktop, render_macos_launch_agent_plist,
    set_linux_autostart_at, set_macos_autostart_at,
};
use mdm_app::control_ipc::IpcRequest;
use std::path::{Path, PathBuf};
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
fn macos_launch_agent_plist_render_write_query_remove_roundtrip() {
    let home = temp_dir("rustcatch-p5t04-macos-autostart");
    let plist_path = macos_launch_agent_path(&home);
    assert!(
        plist_path
            .to_string_lossy()
            .replace('\\', "/")
            .ends_with("/Library/LaunchAgents/com.rushdrop.app.plist")
    );

    let fake_exe = Path::new("/Applications/RustCatch & Tools/rustcatch");
    let xml = render_macos_launch_agent_plist(fake_exe, true);
    assert!(xml.contains("<key>Label</key>"));
    assert!(xml.contains("RustCatch &amp; Tools"));
    assert!(xml.contains("<string>--start-minimized</string>"));
    assert!(xml.contains("<key>RunAtLoad</key>"));

    assert!(set_macos_autostart_at(&plist_path, true, Some(fake_exe)).unwrap());
    assert!(plist_path.exists());
    let queried = query_macos_autostart_at(&plist_path).unwrap();
    assert_eq!(queried.as_deref(), Some("/Applications/RustCatch & Tools/rustcatch"));

    assert!(!set_macos_autostart_at(&plist_path, false, None).unwrap());
    assert!(!plist_path.exists());
    assert_eq!(query_macos_autostart_at(&plist_path).unwrap(), None);
}

#[test]
fn linux_xdg_desktop_autostart_write_query_remove_roundtrip() {
    let root = temp_dir("rustcatch-p5t04-linux-autostart");
    let home = root.join("home");
    let xdg = root.join("xdg_cfg");
    let desktop_path = linux_autostart_desktop_path(Some(&xdg), &home);
    assert!(
        desktop_path
            .to_string_lossy()
            .replace('\\', "/")
            .ends_with("/xdg_cfg/autostart/rushdrop.desktop")
    );

    let fake_exe = Path::new("/opt/rustcatch/rustcatch");
    let rendered = render_linux_autostart_desktop(fake_exe, true);
    assert!(rendered.contains("[Desktop Entry]"));
    assert!(rendered.contains("X-GNOME-Autostart-enabled=true"));
    assert!(rendered.contains("--start-minimized"));

    assert!(set_linux_autostart_at(&desktop_path, true, Some(fake_exe)).unwrap());
    let queried = query_linux_autostart_at(&desktop_path).unwrap();
    assert_eq!(
        queried.as_deref(),
        Some("\"/opt/rustcatch/rustcatch\" --start-minimized")
    );

    assert!(!set_linux_autostart_at(&desktop_path, false, None).unwrap());
    assert!(!desktop_path.exists());
    assert_eq!(query_linux_autostart_at(&desktop_path).unwrap(), None);
}

#[test]
fn native_host_manifest_paths_cover_macos_and_linux_browsers() {
    let home = PathBuf::from("/Users/testuser");
    let mac_paths = native_host_manifest_paths(TargetOs::MacOs, "all", &home, None);
    let mac_browsers: Vec<&str> = mac_paths.iter().map(|(b, _)| *b).collect();
    assert_eq!(mac_browsers, vec!["chrome", "edge", "chromium", "firefox"]);
    assert!(
        mac_paths[0]
            .1
            .to_string_lossy()
            .replace('\\', "/")
            .contains("/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.rushdrop.bridge.json")
    );

    let xdg = PathBuf::from("/tmp/custom-xdg");
    let linux_paths = native_host_manifest_paths(TargetOs::Linux, "all", &home, Some(&xdg));
    let linux_browsers: Vec<&str> = linux_paths.iter().map(|(b, _)| *b).collect();
    assert_eq!(linux_browsers, vec!["chrome", "edge", "chromium", "firefox"]);
    assert!(
        linux_paths[0]
            .1
            .to_string_lossy()
            .replace('\\', "/")
            .contains("/tmp/custom-xdg/google-chrome/NativeMessagingHosts/com.rushdrop.bridge.json")
    );
    assert!(
        linux_paths[3]
            .1
            .to_string_lossy()
            .replace('\\', "/")
            .contains("/.mozilla/native-messaging-hosts/com.rushdrop.bridge.json")
    );
}

#[test]
fn doctor_reports_truthful_platform_capabilities_and_autostart_guard() {
    unsafe {
        std::env::set_var("RUSTCATCH_DISABLE_AUTOSTART_REG", "1");
    }
    assert!(apply_os_autostart(true).unwrap());

    let dir = temp_dir("rustcatch-p5t04-doctor");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    let (resp, _) = app.handle_ipc_request(&ipc_req("doctor", serde_json::json!({})));
    assert!(resp.ok);
    let data = resp.data.unwrap();
    let cap = detect_platform_capabilities();
    assert_eq!(data["platform"], cap);
    assert_eq!(data["platform"]["os"], std::env::consts::OS);
    assert_eq!(data["platform"]["tray_supported"], cfg!(windows));
    assert_eq!(data["platform"]["credential_redaction"], true);
}

#[test]
fn ytdlp_cookies_file_config_persists_and_clears() {
    let dir = temp_dir("rustcatch-cookies-cfg");
    let logs = dir.join("logs");
    let cookies_path = dir.join("cookies.txt");
    std::fs::write(&cookies_path, "# Netscape HTTP Cookie File\n").unwrap();

    {
        let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), logs.clone());
        let (set_resp, _) = app.handle_ipc_request(&ipc_req(
            "config.set",
            serde_json::json!({
                "key": "ytdlp_cookies_file",
                "value": cookies_path.to_string_lossy(),
            }),
        ));
        assert!(set_resp.ok);
    }

    {
        let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), logs);
        let (get_resp, _) = app.handle_ipc_request(&ipc_req(
            "config.get",
            serde_json::json!({ "key": "ytdlp_cookies_file" }),
        ));
        assert!(get_resp.ok);
        assert_eq!(
            get_resp.data.unwrap()["value"],
            serde_json::json!(cookies_path.to_string_lossy())
        );

        let (clear_resp, _) = app.handle_ipc_request(&ipc_req(
            "config.set",
            serde_json::json!({ "key": "ytdlp_cookies_file", "value": "clear" }),
        ));
        assert!(clear_resp.ok);
        assert_eq!(app.ytdlp_cookies_file, None);
    }
}

#[test]
fn firefox_manifest_uses_allowed_extensions_without_allowed_origins() {
    let home = PathBuf::from("/Users/testuser");
    let mac_paths = native_host_manifest_paths(TargetOs::MacOs, "firefox", &home, None);
    assert_eq!(mac_paths.len(), 1);
    assert_eq!(mac_paths[0].0, "firefox");

    let xdg = PathBuf::from("/tmp/custom-xdg");
    let linux_paths = native_host_manifest_paths(TargetOs::Linux, "firefox", &home, Some(&xdg));
    assert_eq!(linux_paths.len(), 1);
    assert_eq!(linux_paths[0].0, "firefox");

    let app = RustCatchDesktopApp::new_persistent(
        temp_dir("rushdrop-ff-ui-data"),
        temp_dir("rushdrop-ff-ui-logs"),
    );
    let ff_manifest = app.build_firefox_bridge_manifest("");
    assert!(
        ff_manifest.get("allowed_extensions").is_some(),
        "Firefox manifest must include allowed_extensions"
    );
    assert!(
        ff_manifest.get("allowed_origins").is_none(),
        "Firefox manifest must NOT include allowed_origins"
    );
    assert_eq!(
        ff_manifest["allowed_extensions"],
        serde_json::json!([mdm_app::autostart::OFFICIAL_FIREFOX_EXTENSION_ID])
    );

    let cr_manifest = app.build_browser_bridge_manifest("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    assert!(cr_manifest.get("allowed_origins").is_some());
    assert!(cr_manifest.get("allowed_extensions").is_none());
}
