use mdm_app::autostart::{
    format_autostart_command, query_registry_autostart_at, set_registry_autostart_at,
};
use mdm_app::control_ipc::IpcRequest;
use mdm_app::store::{JsonWalStore, PersistedState, StateRepository};
use mdm_app::tray::{SystemTrayHandle, notify_icon_struct_size};
use mdm_app::RustCatchDesktopApp;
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

#[test]
fn autostart_command_quotes_spaces_and_appends_minimized_flag() {
    let path = Path::new(r"C:\Program Files\RustCatch\rustcatch.exe");
    assert_eq!(
        format_autostart_command(path, true),
        r#""C:\Program Files\RustCatch\rustcatch.exe" --start-minimized"#
    );
    assert_eq!(
        format_autostart_command(path, false),
        r#""C:\Program Files\RustCatch\rustcatch.exe""#
    );
}

#[test]
fn windows_registry_autostart_roundtrip_on_isolated_test_key() {
    #[cfg(windows)]
    {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let test_subkey = format!(r"Software\RustCatch\CI_Test_{}_{}", std::process::id(), nanos);
        let test_val = "RustCatchTestEntry";
        let exe = Path::new(r"C:\Test Folder\rustcatch.exe");

        assert_eq!(
            query_registry_autostart_at(&test_subkey, test_val).unwrap(),
            None
        );

        let enabled = set_registry_autostart_at(&test_subkey, test_val, true, Some(exe)).unwrap();
        assert!(enabled);

        let read_back = query_registry_autostart_at(&test_subkey, test_val)
            .unwrap()
            .expect("registry entry must exist");
        assert_eq!(
            read_back,
            r#""C:\Test Folder\rustcatch.exe" --start-minimized"#
        );

        let disabled = set_registry_autostart_at(&test_subkey, test_val, false, None).unwrap();
        assert!(!disabled);
        assert_eq!(
            query_registry_autostart_at(&test_subkey, test_val).unwrap(),
            None
        );
    }
    #[cfg(not(windows))]
    {
        assert!(
            set_registry_autostart_at("Software\\RustCatch\\Test", "Entry", true, None).unwrap()
        );
        assert_eq!(
            query_registry_autostart_at("Software\\RustCatch\\Test", "Entry").unwrap(),
            None
        );
    }
}

#[test]
fn windows_tray_handle_starts_updates_tooltip_and_shuts_down_cleanly() {
    assert_eq!(notify_icon_struct_size(), 976);
    let (mut handle, _rx) = SystemTrayHandle::start(None).expect("tray handle init");
    handle.update_tooltip("RustCatch - 2 个任务运行中");
    handle.shutdown();
    assert!(!handle.is_active());
}

#[test]
fn ui_show_hide_ipc_and_launch_at_startup_persist_roundtrip() {
    let root = temp_dir("rc-v03a");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    // Persist launch_at_startup=true directly via JsonWalStore and verify app reloads it cleanly.
    let store = JsonWalStore::new(data_dir.clone());
    let persisted = PersistedState {
        launch_at_startup: true,
        ..Default::default()
    };
    store.save(&persisted).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    assert!(app.launch_at_startup);
    app.sync_options_draft();
    assert!(app.options_launch_at_startup);

    let make_req = |cmd: &str| IpcRequest {
        version: 1,
        token: String::new(),
        command: cmd.to_string(),
        args: serde_json::json!({}),
    };

    let (hide_resp, stop_flag) = app.handle_ipc_request(&make_req("ui.hide"));
    assert!(!stop_flag);
    assert_eq!(hide_resp.data.unwrap()["hidden_to_tray"], true);
    assert!(app.hidden_to_tray);
    assert!(app.pending_hide_window);

    let (status_resp, _) = app.handle_ipc_request(&make_req("ui.status"));
    assert_eq!(status_resp.data.unwrap()["hidden_to_tray"], true);

    let (show_resp, _) = app.handle_ipc_request(&make_req("ui.show"));
    assert_eq!(show_resp.data.unwrap()["hidden_to_tray"], false);
    assert!(!app.hidden_to_tray);
    assert!(app.pending_show_window);

    let _ = std::fs::remove_dir_all(&root);
}
