use mdm_app::RustCatchDesktopApp;
use mdm_app::control_ipc::IpcRequest;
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
fn doctor_reports_compiled_bittorrent_feature_flag() {
    let root = temp_dir("rushdrop-p6t06-doctor");
    let mut app = RustCatchDesktopApp::new_persistent(root.join("data"), root.join("logs"));
    let (resp, _) = app.handle_ipc_request(&ipc_req("doctor", serde_json::json!({})));
    assert!(resp.ok, "doctor failed: {:?}", resp.error);
    let data = resp.data.expect("doctor data");
    assert_eq!(
        data["compiled_features"]["bittorrent"],
        serde_json::Value::Bool(cfg!(feature = "bittorrent"))
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(not(feature = "bittorrent"))]
#[test]
fn default_build_routes_magnet_to_bittorrent_and_fails_tool_unavailable() {
    use mdm_ipc::TaskState;
    use std::time::{Duration, Instant};

    let root = temp_dir("rushdrop-p6t06-magnet");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut app = RustCatchDesktopApp::new_persistent(root.join("data"), root.join("logs"));

    let (add_resp, _) = app.handle_ipc_request(&ipc_req(
        "task.add",
        serde_json::json!({
            "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "out_dir": out_dir.to_string_lossy().to_string(),
            "start_now": true
        }),
    ));
    assert!(add_resp.ok, "task.add failed: {:?}", add_resp.error);
    let task_id = add_resp.data.unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut failed_code: Option<String> = None;
    let mut source_kind = String::new();
    while Instant::now() < deadline {
        app.drain_worker_events();
        if let Some(task) = app.coordinator.tasks.get(&task_id) {
            source_kind = task.source_kind.clone();
            if task.state == TaskState::Failed {
                failed_code = task.error_code.clone();
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(source_kind, "bittorrent");
    assert_eq!(failed_code.as_deref(), Some("ToolUnavailable"));
    let _ = std::fs::remove_dir_all(&root);
}
