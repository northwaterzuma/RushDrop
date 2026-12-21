use mdm_app::RustCatchDesktopApp;
use mdm_app::control_ipc::IpcRequest;
use mdm_app::model::{CATEGORY_COMPRESSED, CATEGORY_DOCUMENTS, CATEGORY_GENERAL};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

fn read_all_files_text(dir: &PathBuf) -> String {
    let mut out = String::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.push_str(&read_all_files_text(&path));
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            out.push_str(&text);
            out.push('\n');
        }
    }
    out
}

fn spawn_204_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind probe listener");
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut sock = stream;
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf);
                let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            });
        }
    });
    port
}

fn reserve_dead_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

#[test]
fn custom_category_extension_rules_classify_and_persist_across_restart() {
    let root = temp_dir("rc-p3c-rules");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    {
        let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
        let (r1, _) = app.handle_ipc_request(&ipc_req(
            "config.set",
            serde_json::json!({
                "key": "category_rules.compressed",
                "value": "zip, rar, 7z, .ISO"
            }),
        ));
        assert!(r1.ok, "set compressed rule failed: {:?}", r1.error);

        let (r2, _) = app.handle_ipc_request(&ipc_req(
            "config.set",
            serde_json::json!({
                "key": "category_rules.documents",
                "value": "pdf, txt, md, epub"
            }),
        ));
        assert!(r2.ok, "set documents rule failed: {:?}", r2.error);

        let (add_iso, _) = app.handle_ipc_request(&ipc_req(
            "task.add",
            serde_json::json!({
                "url": "https://example.com/ubuntu.iso",
                "start_now": false
            }),
        ));
        assert!(add_iso.ok, "{:?}", add_iso.error);
        assert_eq!(
            add_iso.data.as_ref().and_then(|d| d.get("category")).and_then(|v| v.as_str()),
            Some(CATEGORY_COMPRESSED)
        );

        let (add_epub, _) = app.handle_ipc_request(&ipc_req(
            "task.add",
            serde_json::json!({
                "url": "https://example.com/handbook.epub",
                "start_now": false
            }),
        ));
        assert!(add_epub.ok, "{:?}", add_epub.error);
        assert_eq!(
            add_epub.data.as_ref().and_then(|d| d.get("category")).and_then(|v| v.as_str()),
            Some(CATEGORY_DOCUMENTS)
        );
    }

    {
        let mut reloaded = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
        let (get_rule, _) = reloaded.handle_ipc_request(&ipc_req(
            "config.get",
            serde_json::json!({ "key": "category_rules.compressed" }),
        ));
        assert!(get_rule.ok);
        let exts = get_rule
            .data
            .as_ref()
            .and_then(|d| d.get("value"))
            .and_then(|v| v.as_array())
            .expect("value array");
        assert!(exts.iter().any(|v| v.as_str() == Some("iso")));

        let (add_iso2, _) = reloaded.handle_ipc_request(&ipc_req(
            "task.add",
            serde_json::json!({
                "url": "https://example.com/archive.iso",
                "start_now": false
            }),
        ));
        assert!(add_iso2.ok);
        assert_eq!(
            add_iso2.data.as_ref().and_then(|d| d.get("category")).and_then(|v| v.as_str()),
            Some(CATEGORY_COMPRESSED)
        );

        let (reset_resp, _) = reloaded.handle_ipc_request(&ipc_req(
            "config.set",
            serde_json::json!({ "key": "category_rules", "value": "default" }),
        ));
        assert!(reset_resp.ok);

        let (add_iso3, _) = reloaded.handle_ipc_request(&ipc_req(
            "task.add",
            serde_json::json!({
                "url": "https://example.com/ubuntu2.iso",
                "start_now": false
            }),
        ));
        assert!(add_iso3.ok);
        assert_eq!(
            add_iso3.data.as_ref().and_then(|d| d.get("category")).and_then(|v| v.as_str()),
            Some(CATEGORY_GENERAL)
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn network_test_direct_succeeds_and_manual_dead_proxy_fails_without_fallback_or_secret_leak() {
    let ok_port = spawn_204_server();
    let dead_port = reserve_dead_port();
    let target_url = format!("http://127.0.0.1:{}/probe", ok_port);

    let root = temp_dir("rc-p3c-net");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir.clone());

    let (direct_resp, _) = app.handle_ipc_request(&ipc_req(
        "network.test",
        serde_json::json!({
            "mode": "direct",
            "url": target_url,
            "timeout_ms": 2000
        }),
    ));
    assert!(direct_resp.ok, "direct network.test failed: {:?}", direct_resp);
    assert_eq!(
        direct_resp
            .data
            .as_ref()
            .and_then(|d| d.get("status_code"))
            .and_then(|v| v.as_u64()),
        Some(204)
    );

    let (dead_resp, _) = app.handle_ipc_request(&ipc_req(
        "network.test",
        serde_json::json!({
            "mode": "manual",
            "proxy": format!("http://alice:TopSecret999@127.0.0.1:{}", dead_port),
            "url": target_url,
            "timeout_ms": 1500
        }),
    ));
    assert!(
        !dead_resp.ok,
        "manual mode with dead proxy must NEVER silently fall back to direct: {:?}",
        dead_resp
    );
    assert_eq!(dead_resp.exit_code, 10);
    let serialized = serde_json::to_string(&dead_resp).unwrap();
    assert!(
        !serialized.contains("TopSecret999"),
        "proxy password leaked in response: {}",
        serialized
    );
    assert!(
        serialized.contains("***"),
        "redacted proxy missing in response: {}",
        serialized
    );

    let (missing_proxy, _) = app.handle_ipc_request(&ipc_req(
        "network.test",
        serde_json::json!({
            "mode": "manual",
            "url": target_url
        }),
    ));
    assert!(!missing_proxy.ok);
    assert_eq!(missing_proxy.exit_code, 2);

    let all_logs = read_all_files_text(&log_dir);
    assert!(
        !all_logs.contains("TopSecret999"),
        "proxy password leaked in logs"
    );
    assert!(
        all_logs.contains("network_test"),
        "network_test daemon log entry missing: {}",
        all_logs
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn options_draft_category_rules_and_nonblocking_proxy_test_flow() {
    let ok_port = spawn_204_server();
    let root = temp_dir("rc-p3c-ui");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    app.options_category_rules
        .insert(CATEGORY_COMPRESSED.to_string(), "zip, 7z, zst".to_string());
    app.apply_category_rules_draft();
    assert!(
        app.category_rules
            .get(CATEGORY_COMPRESSED)
            .is_some_and(|v| v.contains(&"zst".to_string()))
    );

    app.reset_category_rules_draft_to_default();
    assert!(
        app.options_category_rules
            .get(CATEGORY_COMPRESSED)
            .is_some_and(|s| s.contains("rar") && !s.contains("zst"))
    );

    app.trigger_proxy_connectivity_test(
        "direct".to_string(),
        None,
        format!("http://127.0.0.1:{}/probe", ok_port),
    );
    assert!(app.proxy_test_in_flight);

    let deadline = Instant::now() + Duration::from_secs(5);
    while app.proxy_test_in_flight && Instant::now() < deadline {
        app.drain_worker_events();
        thread::sleep(Duration::from_millis(20));
    }

    assert!(!app.proxy_test_in_flight, "async proxy probe timed out");
    let (ok, msg) = app
        .proxy_test_status
        .clone()
        .expect("proxy_test_status populated");
    assert!(ok, "expected probe success, got: {}", msg);
    assert!(msg.contains("HTTP 204"), "unexpected status msg: {}", msg);

    let _ = std::fs::remove_dir_all(&root);
}
