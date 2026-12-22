use mdm_app::RustCatchDesktopApp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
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

fn post_jsonrpc(
    port: u16,
    body: &Value,
    origin: Option<&str>,
    host_override: Option<&str>,
) -> (u16, String, String) {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
    let payload = serde_json::to_vec(body).unwrap();
    let host = host_override
        .map(str::to_string)
        .unwrap_or_else(|| format!("127.0.0.1:{}", port));
    let mut req = format!(
        "POST /jsonrpc HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        host,
        payload.len()
    );
    if let Some(o) = origin {
        req.push_str(&format!("Origin: {}\r\n", o));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes()).unwrap();
    sock.write_all(&payload).unwrap();
    sock.flush().unwrap();

    let mut raw = String::new();
    sock.read_to_string(&mut raw).unwrap();
    let (hdr, body_str) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = hdr
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, hdr.to_string(), body_str.to_string())
}

fn spawn_file_server(data: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload = Arc::new(data);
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
                let is_head = req.lines().next().unwrap_or("").starts_with("HEAD ");
                let total = p.len();
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"aria2-e2e\"\r\nConnection: close\r\n\r\n",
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
    format!("http://127.0.0.1:{}/test.bin", port)
}

#[test]
fn test_aria2_ariang_multicall_tampermonkey_lifecycle_and_security_gates() {
    let root = temp_dir("rushdrop-p6t04-aria2");
    let data = root.join("data");
    let logs = root.join("logs");
    let dl = root.join("downloads");
    std::fs::create_dir_all(&dl).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data.clone(), logs);
    app.default_download_dir = Some(dl.to_string_lossy().to_string());
    let allowed_origin = "http://127.0.0.1:8080".to_string();
    app.apply_aria2_rpc_state(true, 0, Some(vec![allowed_origin.clone()]))
        .unwrap();
    let port = app.aria2_rpc_server.as_ref().unwrap().port();
    let secret = mdm_app::store::load_aria2_secret(&data).unwrap();
    let tok = format!("token:{}", secret);

    let payload: Vec<u8> = (0..(24 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let file_url = spawn_file_server(payload);

    // Run a lightweight pump thread? No — drive drain_aria2_rpc_calls from a helper thread!
    // Wait: RustCatchDesktopApp isn't Send across threads, so spawn the HTTP client on a thread
    // and pump app on the test thread.
    let call_rpc = |app: &mut RustCatchDesktopApp,
                    body: Value,
                    origin: Option<&str>,
                    host_override: Option<&str>|
     -> (u16, String, Value) {
        let orig = origin.map(str::to_string);
        let h_ov = host_override.map(str::to_string);
        let handle = thread::spawn(move || post_jsonrpc(port, &body, orig.as_deref(), h_ov.as_deref()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() && Instant::now() < deadline {
            app.drain_aria2_rpc_calls();
            app.drain_worker_events();
            thread::sleep(Duration::from_millis(5));
        }
        let (st, hdr, b) = handle.join().unwrap();
        let val = serde_json::from_str(&b).unwrap_or(Value::String(b));
        (st, hdr, val)
    };

    // 1. AriaNg system.multicall handshake + polling with keys projection
    let multicall = json!({
        "jsonrpc": "2.0",
        "id": "mc-1",
        "method": "system.multicall",
        "params": [[
            { "methodName": "aria2.getVersion", "params": [tok] },
            { "methodName": "aria2.getGlobalStat", "params": [tok] },
            { "methodName": "aria2.tellActive", "params": [tok, ["gid", "status"]] },
            { "methodName": "aria2.tellWaiting", "params": [tok, 0, 10, ["gid", "status"]] },
            { "methodName": "aria2.tellStopped", "params": [tok, 0, 10, ["gid", "status"]] }
        ]]
    });
    let (st, hdr, mc_val) = call_rpc(&mut app, multicall, Some(&allowed_origin), None);
    assert_eq!(st, 200);
    assert!(hdr.contains(&format!("Access-Control-Allow-Origin: {}", allowed_origin)));
    let arr = mc_val["result"].as_array().unwrap();
    assert_eq!(arr[0][0]["version"], "1.37.0");
    assert!(arr[1][0]["numActive"].is_string());
    assert!(arr[1][0]["downloadSpeed"].is_string());

    // 2. Tampermonkey push -> download complete -> removeDownloadResult keeps file on disk
    let add_req = json!({
        "jsonrpc": "2.0",
        "id": "add-1",
        "method": "aria2.addUri",
        "params": [tok, [file_url], { "out": "saved_by_aria2.bin", "referer": "https://example.com/" }]
    });
    let (st, _, add_val) = call_rpc(&mut app, add_req, None, None);
    assert_eq!(st, 200);
    let gid = add_val["result"].as_str().unwrap().to_string();
    assert_eq!(gid.len(), 16);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.drain_aria2_rpc_calls();
        app.drain_worker_events();
        let tell = json!({
            "jsonrpc": "2.0",
            "id": "t-1",
            "method": "aria2.tellStatus",
            "params": [tok, gid, ["gid", "status", "totalLength", "completedLength"]]
        });
        let (_, _, tv) = call_rpc(&mut app, tell, None, None);
        if tv["result"]["status"] == "complete" {
            assert!(tv["result"]["totalLength"].is_string());
            assert!(tv["result"]["completedLength"].is_string());
            break;
        }
        assert!(Instant::now() < deadline, "last tellStatus={}", tv);
        thread::sleep(Duration::from_millis(20));
    }

    let rem_req = json!({
        "jsonrpc": "2.0",
        "id": "rem-1",
        "method": "aria2.removeDownloadResult",
        "params": [tok, gid]
    });
    let (_, _, rem_val) = call_rpc(&mut app, rem_req, None, None);
    assert_eq!(rem_val["result"], gid);

    let after_tell = json!({
        "jsonrpc": "2.0",
        "id": "t-2",
        "method": "aria2.tellStatus",
        "params": [tok, gid]
    });
    let (_, _, tv2) = call_rpc(&mut app, after_tell, None, None);
    assert!(tv2["error"].is_object(), "expected not-found after removeDownloadResult");
    let saved = dl.join("saved_by_aria2.bin");
    assert!(saved.is_file(), "removeDownloadResult MUST preserve file on disk");
    assert_eq!(hex::encode(Sha256::digest(std::fs::read(&saved).unwrap())), expected_sha);

    // 3. Four negative security tests
    // (a) missing token
    let no_tok = json!({ "jsonrpc": "2.0", "id": "s-1", "method": "aria2.getVersion", "params": [] });
    let (_, _, v1) = call_rpc(&mut app, no_tok, None, None);
    assert_eq!(v1["error"]["message"], "Unauthorized");

    // (b) system.multicall 2nd sub-call missing token
    let bad_mc = json!({
        "jsonrpc": "2.0",
        "id": "s-2",
        "method": "system.multicall",
        "params": [[
            { "methodName": "aria2.getVersion", "params": [tok] },
            { "methodName": "aria2.getGlobalStat", "params": [] }
        ]]
    });
    let (_, _, v2) = call_rpc(&mut app, bad_mc, None, None);
    assert_eq!(v2["result"][1]["message"], "Unauthorized");

    // (c) unlisted Origin -> HTTP 403 and NO ACAO header
    let bad_orig = json!({ "jsonrpc": "2.0", "id": "s-3", "method": "aria2.getVersion", "params": [tok] });
    let (st3, hdr3, _) = call_rpc(&mut app, bad_orig, Some("https://attacker.invalid"), None);
    assert_eq!(st3, 403);
    assert!(!hdr3.to_ascii_lowercase().contains("access-control-allow-origin"));

    // (d) directory traversal in options.dir rejected
    let bad_dir = json!({
        "jsonrpc": "2.0",
        "id": "s-4",
        "method": "aria2.addUri",
        "params": [tok, [file_url], { "dir": "../outside", "out": "evil.bin" }]
    });
    let (_, _, v4) = call_rpc(&mut app, bad_dir, None, None);
    assert_eq!(v4["error"]["code"], 1);
    assert!(
        v4["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outside allowed download root")
    );
    assert!(app.coordinator.tasks.is_empty());

    // (e) DNS rebinding Host rejected
    let bad_host = json!({ "jsonrpc": "2.0", "id": "s-5", "method": "aria2.getVersion", "params": [tok] });
    let (st5, _, _) = call_rpc(&mut app, bad_host, None, Some("evil.rebind.invalid"));
    assert_eq!(st5, 403);

    drop(app);
    let _ = std::fs::remove_dir_all(&root);
}
