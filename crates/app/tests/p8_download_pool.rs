use mdm_app::{IpcRequest, RustCatchDesktopApp, read_pending_urls};
use mdm_ipc::TaskState;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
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

fn spawn_pool_http_server(payload: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let payload = Arc::new(payload);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let p = Arc::clone(&payload);
            thread::spawn(move || {
                let mut sock = stream;
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf) else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let is_head = first_line.starts_with("HEAD ");
                if first_line.contains("/fail") {
                    let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes());
                    let _ = sock.flush();
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n",
                    p.len()
                );
                let _ = sock.write_all(hdr.as_bytes());
                if !is_head {
                    let _ = sock.write_all(&p);
                }
                let _ = sock.flush();
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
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
fn test_pool_long_interval_serial_dispatch_and_completion_cleanup() {
    let payload = vec![0x42u8; 4096];
    let base_url = spawn_pool_http_server(payload.clone());
    let root = temp_dir("rushdrop-p8-pool");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let out_dir = root.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir);
    let url1 = format!("{}/item1.bin", base_url);
    let url2 = format!("{}/item2.bin", base_url);

    let (cfg_resp, _) = app.handle_ipc_request(&ipc_req(
        "pool.config",
        serde_json::json!({
            "enabled": true,
            "interval_seconds": 3600,
            "max_active": 1,
            "window_enabled": false,
            "ai_auto_pool": true
        }),
    ));
    assert!(cfg_resp.ok);

    let (add_resp, _) = app.handle_ipc_request(&ipc_req(
        "pool.add",
        serde_json::json!({
            "urls": [url1, url2],
            "out_dir": out_dir.to_string_lossy()
        }),
    ));
    assert!(add_resp.ok);
    let pool_file = app.pool_paths().pool_file;
    assert_eq!(read_pending_urls(&pool_file).len(), 2);

    // First dispatch launches only item1 (max_active = 1).
    let dispatched = app.dispatch_pool_entries(1, false);
    assert_eq!(dispatched.len(), 1);
    let first_tid = dispatched[0].1.clone();
    // Link stays in pending_urls.txt until completion!
    assert_eq!(read_pending_urls(&pool_file).len(), 2);

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        app.drain_worker_events();
        if app.coordinator.tasks.get(&first_tid).map(|t| t.state) == Some(TaskState::Completed) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        app.coordinator.tasks.get(&first_tid).map(|t| t.state),
        Some(TaskState::Completed)
    );
    assert_eq!(std::fs::read(out_dir.join("item1.bin")).unwrap(), payload);
    // Completed URL must be automatically purged from pending_urls.txt.
    let remaining = read_pending_urls(&pool_file);
    assert_eq!(remaining, vec![url2.clone()]);

    // Long cooldown (3600s) prevents immediate second dispatch.
    assert!(app.dispatch_pool_entries(1, false).is_empty());

    // Manual trigger bypasses cooldown and finishes item2.
    let (trig_resp, _) = app.handle_ipc_request(&ipc_req("pool.trigger", serde_json::json!({ "max_count": 1 })));
    assert!(trig_resp.ok);
    let second_tid = trig_resp.data.unwrap()["dispatched"][0]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let deadline2 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline2 {
        app.drain_worker_events();
        if app.coordinator.tasks.get(&second_tid).map(|t| t.state) == Some(TaskState::Completed) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(read_pending_urls(&pool_file).is_empty());
    assert_eq!(std::fs::read(out_dir.join("item2.bin")).unwrap(), payload);

    // Direct external edit to pending_urls.txt is picked up by pool.list.
    let url3 = format!("{}/external_item3.bin", base_url);
    std::fs::write(&pool_file, format!("# manual edit\n{}\n", url3)).unwrap();
    let (list_resp, _) = app.handle_ipc_request(&ipc_req("pool.list", serde_json::json!({})));
    assert!(list_resp.ok);
    assert_eq!(list_resp.data.unwrap()["pending_count"], 1);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_pool_failure_moves_to_failed_file_and_requeues() {
    let base_url = spawn_pool_http_server(vec![1u8; 64]);
    let root = temp_dir("rushdrop-p8-pool-fail");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    let fail_url = format!("{}/fail.bin", base_url);

    app.handle_ipc_request(&ipc_req(
        "pool.config",
        serde_json::json!({
            "enabled": false,
            "max_retries": 1,
            "interval_seconds": 0
        }),
    ));
    app.handle_ipc_request(&ipc_req("pool.add", serde_json::json!({ "url": fail_url })));
    let (trig_resp, _) = app.handle_ipc_request(&ipc_req("pool.trigger", serde_json::json!({ "max_count": 1 })));
    let tid = trig_resp.data.unwrap()["dispatched"][0]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        app.drain_worker_events();
        if app.coordinator.tasks.get(&tid).map(|t| t.state) == Some(TaskState::Failed) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let paths = app.pool_paths();
    assert!(read_pending_urls(&paths.pool_file).is_empty());
    assert!(std::fs::read_to_string(&paths.failed_file).unwrap().contains(&fail_url));

    let (rq_resp, _) = app.handle_ipc_request(&ipc_req("pool.requeue_failed", serde_json::json!({})));
    assert!(rq_resp.ok);
    assert_eq!(read_pending_urls(&paths.pool_file), vec![fail_url]);

    let _ = std::fs::remove_dir_all(&root);
}
