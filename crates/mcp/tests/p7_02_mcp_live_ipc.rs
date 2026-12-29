use mdm_app::run_headless_daemon;
use mdm_ipc::{ControlIpcClient, ControlIpcSession};
use rushdrop_mcp::{MCP_PROTOCOL_VERSION, McpBackend, McpServer};
use serde_json::json;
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

fn spawn_test_http_server(payload: Vec<u8>) -> String {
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
                let req = String::from_utf8_lossy(&buf[..n]);
                let is_head = req.lines().next().unwrap_or("").starts_with("HEAD ");
                let total = p.len();
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"mcp-e2e\"\r\nConnection: close\r\n\r\n",
                    total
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

#[test]
fn mcp_jsonrpc_live_daemon_e2e_download_diagnostics_and_delete_guard() {
    let payload: Vec<u8> = (0..(32 * 1024)).map(|i| ((i * 29 + 7) % 251) as u8).collect();
    let base_url = spawn_test_http_server(payload.clone());

    let root = temp_dir("rushdrop-mcp-e2e");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let d_clone = data_dir.clone();
    let l_clone = log_dir.clone();
    let server_thread = thread::spawn(move || {
        run_headless_daemon(d_clone, l_clone).unwrap();
    });

    let endpoint_file = data_dir.join("control.endpoint.json");
    for _ in 0..80 {
        if endpoint_file.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(endpoint_file.exists(), "daemon endpoint must be ready");

    let mcp = McpServer::default_stdio_read_add_control();
    let mut backend = McpBackend::LiveDaemon {
        session: ControlIpcSession::new(),
        data_dir: data_dir.clone(),
        log_dir: log_dir.clone(),
        allow_autostart: false,
    };

    // 1. initialize
    let init_resp = mcp
        .handle_message(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            &mut backend,
            0,
        )
        .expect("initialize response");
    assert_eq!(init_resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "rushdrop-mcp");

    // 2. notifications/initialized emits no response
    let notif = mcp.handle_message(
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        &mut backend,
        0,
    );
    assert!(notif.is_none(), "JSON-RPC notifications must not emit a response");

    // 3. tools/list contains safe tools and never exposes file deletion
    let list_resp = mcp
        .handle_message(
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
            &mut backend,
            0,
        )
        .expect("tools/list response");
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert!(tools.len() >= 13);
    assert!(!tools.iter().any(|t| t["name"].as_str().unwrap_or("").contains("delete")));

    // 4. tools/call downloads_add -> real download on live daemon
    let url = format!("{}/mcp_demo.bin?sig=MCP_SECRET_777", base_url);
    let add_resp = mcp
        .handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "downloads_add",
                    "arguments": {
                        "url": url,
                        "file_name_hint": "mcp_demo.bin",
                        "out_dir": out_dir.to_string_lossy().to_string(),
                        "immediate": true
                    }
                }
            }),
            &mut backend,
            0,
        )
        .expect("downloads_add response");
    assert_eq!(add_resp["result"]["isError"], false, "add failed: {}", add_resp);
    let task_id = add_resp["result"]["structuredContent"]["task_id"]
        .as_str()
        .expect("task_id")
        .to_string();

    // 5. Wait via keep-alive downloads_get until Completed
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut completed = false;
    while Instant::now() < deadline {
        let get_resp = mcp
            .handle_message(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": { "name": "downloads_get", "arguments": { "task_id": task_id } }
                }),
                &mut backend,
                0,
            )
            .expect("downloads_get");
        if get_resp["result"]["structuredContent"]["snapshot"]["state"] == "Completed" {
            completed = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(completed, "MCP-submitted task must complete on real daemon");
    assert_eq!(std::fs::read(out_dir.join("mcp_demo.bin")).unwrap(), payload);

    // 6. diagnostics_get returns redacted dialogue logs without secret leakage
    let diag_resp = mcp
        .handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "diagnostics_get", "arguments": { "task_id": task_id, "lines": 20 } }
            }),
            &mut backend,
            0,
        )
        .expect("diagnostics_get");
    assert_eq!(diag_resp["result"]["isError"], false);
    let diag_str = diag_resp.to_string();
    assert!(!diag_str.contains("MCP_SECRET_777"), "secret leaked in MCP diagnostics");

    // 7. Forbidden delete tool is rejected with isError: true & PermissionDenied
    let del_resp = mcp
        .handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "downloads_delete_files", "arguments": { "task_id": task_id } }
            }),
            &mut backend,
            0,
        )
        .expect("delete guard");
    assert_eq!(del_resp["result"]["isError"], true);
    assert!(del_resp.to_string().contains("PermissionDenied"));

    // 8. Default MCP downloads_add (without `immediate`) routes into the buffer pool automatically.
    let pool_url = format!("{}/mcp_pooled.bin", base_url);
    let pooled_add = mcp
        .handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "downloads_add",
                    "arguments": {
                        "url": pool_url,
                        "file_name_hint": "mcp_pooled.bin",
                        "out_dir": out_dir.to_string_lossy().to_string()
                    }
                }
            }),
            &mut backend,
            0,
        )
        .expect("pooled downloads_add");
    assert_eq!(pooled_add["result"]["isError"], false, "pooled add failed: {}", pooled_add);
    assert_eq!(pooled_add["result"]["structuredContent"]["pooled"], true);

    let pool_list = mcp
        .handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "pool_list", "arguments": {} }
            }),
            &mut backend,
            0,
        )
        .expect("pool_list");
    assert_eq!(pool_list["result"]["structuredContent"]["pending_count"], 1);
    let pool_file = pool_list["result"]["structuredContent"]["pool_file"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(std::fs::read_to_string(&pool_file).unwrap().contains(&pool_url));

    // Trigger pooled download and verify completion cleans pending_urls.txt.
    let trig = mcp
        .handle_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": { "name": "pool_trigger", "arguments": { "max_count": 1 } }
            }),
            &mut backend,
            0,
        )
        .expect("pool_trigger");
    assert_eq!(trig["result"]["isError"], false, "pool_trigger failed: {}", trig);
    let pool_deadline = Instant::now() + Duration::from_secs(10);
    let mut pool_drained = false;
    while Instant::now() < pool_deadline {
        let content = std::fs::read_to_string(&pool_file).unwrap_or_default();
        if !content.contains(&pool_url) {
            pool_drained = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(pool_drained, "completed pooled URL must be purged from pending_urls.txt");
    assert_eq!(std::fs::read(out_dir.join("mcp_pooled.bin")).unwrap(), payload);

    // Cleanly stop daemon
    let _ = ControlIpcClient::send_request(&data_dir, "daemon.stop", json!({}), 2000);
    server_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
