use mdm_app::RustCatchDesktopApp;
use mdm_app::control_ipc::IpcRequest;
use mdm_engine::{PeriodicSyncAction, validate_grabber_url};
use mdm_ipc::ErrorCode;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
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

fn spawn_static_site_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut sock = stream;
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf) else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ct, body): (&str, &str, Vec<u8>) = match path {
                    "/" | "/index.html" => (
                        "200 OK",
                        "text/html",
                        format!(
                            "<html><head><link rel=\"stylesheet\" href=\"/assets/style.css\"></head><body>\
                             <a href=\"/docs/page1.html\">Page1</a>\
                             <a href=\"https://external.example.com/out\">Out</a>\
                             <a href=\"http://169.254.169.254/latest/meta-data/\">Meta</a>\
                             </body></html>"
                        )
                        .into_bytes(),
                    ),
                    "/docs/page1.html" => (
                        "200 OK",
                        "text/html",
                        b"<html><body><a href=\"/docs/deep/page2.html\">Deep</a></body></html>"
                            .to_vec(),
                    ),
                    "/docs/deep/page2.html" => (
                        "200 OK",
                        "text/html",
                        b"<html><body>Depth 2 should not be fetched at depth=1</body></html>"
                            .to_vec(),
                    ),
                    "/assets/style.css" => (
                        "200 OK",
                        "text/css",
                        b"body { background: #fff; }".to_vec(),
                    ),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };
                let hdr = format!(
                    "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    status,
                    ct,
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes());
                let _ = sock.write_all(&body);
                let _ = sock.flush();
            });
        }
    });
    port
}

#[derive(Clone)]
struct SyncRemoteState {
    status: u16,
    etag: String,
    body: Vec<u8>,
}

fn spawn_dynamic_sync_server(shared: Arc<Mutex<SyncRemoteState>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state_ref = Arc::clone(&shared);
            thread::spawn(move || {
                let mut sock = stream;
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf) else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let is_head = req.lines().next().unwrap_or("").starts_with("HEAD ");
                let st = state_ref.lock().unwrap().clone();
                let status_line = match st.status {
                    200 => "200 OK",
                    404 => "404 Not Found",
                    _ => "500 Internal Server Error",
                };
                let hdr = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n",
                    status_line,
                    st.body.len(),
                    st.etag
                );
                let _ = sock.write_all(hdr.as_bytes());
                if !is_head && st.status == 200 {
                    let _ = sock.write_all(&st.body);
                }
                let _ = sock.flush();
            });
        }
    });
    port
}

#[test]
fn site_grabber_crawls_bounded_depth_rewrites_offline_links_and_blocks_ssrf() {
    assert_eq!(
        validate_grabber_url("http://127.0.0.1:80/", false)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        validate_grabber_url("http://169.254.169.254/latest/meta-data/", true)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        validate_grabber_url("file:///etc/passwd", true)
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );

    let port = spawn_static_site_server();
    let start_url = format!("http://127.0.0.1:{}/index.html", port);

    let root = temp_dir("rc-p5t02-grab");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let grab_dir = root.join("site_out");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    let (resp, _) = app.handle_ipc_request(&ipc_req(
        "grabber.run",
        serde_json::json!({
            "url": start_url,
            "out_dir": grab_dir.to_string_lossy(),
            "depth": 1,
            "max_pages": 20,
            "same_site": true,
            "rewrite_offline": true,
            "allow_lan": true,
            "mode": "direct"
        }),
    ));
    assert!(resp.ok, "grabber.run failed: {:?}", resp);
    let summary = resp.data.unwrap();
    assert_eq!(summary["pages_crawled"].as_u64(), Some(2));
    assert_eq!(summary["files_saved"].as_u64(), Some(3));

    assert!(grab_dir.join("index.html").exists());
    assert!(grab_dir.join("docs").join("page1.html").exists());
    assert!(grab_dir.join("assets").join("style.css").exists());
    assert!(
        !grab_dir.join("docs").join("deep").join("page2.html").exists(),
        "depth=2 page must not be fetched when max_depth=1"
    );

    let rewritten_index = std::fs::read_to_string(grab_dir.join("index.html")).unwrap();
    assert!(
        rewritten_index.contains("href=\"docs/page1.html\""),
        "expected rewritten page1 link, got: {}",
        rewritten_index
    );
    assert!(
        rewritten_index.contains("href=\"assets/style.css\""),
        "expected rewritten css link, got: {}",
        rewritten_index
    );
    assert!(
        rewritten_index.contains("https://external.example.com/out"),
        "non-crawled external link should stay intact"
    );

    let (hist_resp, _) =
        app.handle_ipc_request(&ipc_req("grabber.history", serde_json::json!({})));
    assert_eq!(hist_resp.data.unwrap()["runs"].as_array().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn periodic_sync_tracks_etag_skips_unchanged_backs_up_conflict_and_preserves_on_404() {
    let remote = Arc::new(Mutex::new(SyncRemoteState {
        status: 200,
        etag: "v1".to_string(),
        body: b"alpha-v1".to_vec(),
    }));
    let port = spawn_dynamic_sync_server(Arc::clone(&remote));
    let sync_url = format!("http://127.0.0.1:{}/feed.txt", port);

    let root = temp_dir("rc-p5t02-sync");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let target_file = root.join("sync_dir").join("feed.txt");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let sync_id = {
        let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
        let (add_resp, _) = app.handle_ipc_request(&ipc_req(
            "sync.add",
            serde_json::json!({
                "url": sync_url,
                "target": target_file.to_string_lossy(),
                "interval_min": 15
            }),
        ));
        assert!(add_resp.ok, "{:?}", add_resp);
        let sid = add_resp.data.unwrap()["sync_id"].as_str().unwrap().to_string();

        // Run 1: initial download
        let (r1, _) = app.handle_ipc_request(&ipc_req(
            "sync.run",
            serde_json::json!({ "sync_id": sid, "mode": "direct" }),
        ));
        assert!(r1.ok, "{:?}", r1);
        let act1: PeriodicSyncAction =
            serde_json::from_value(r1.data.unwrap()["action"].clone()).unwrap();
        assert_eq!(act1, PeriodicSyncAction::InitialDownloaded);
        assert_eq!(std::fs::read(&target_file).unwrap(), b"alpha-v1");
        sid
    };

    // Reload from disk to verify subscription & validator persistence
    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir);

    // Run 2: ETag unchanged -> skip with 0 bytes transferred
    let (r2, _) = app.handle_ipc_request(&ipc_req(
        "sync.run",
        serde_json::json!({ "sync_id": sync_id, "mode": "direct" }),
    ));
    let d2 = r2.data.unwrap();
    assert_eq!(
        serde_json::from_value::<PeriodicSyncAction>(d2["action"].clone()).unwrap(),
        PeriodicSyncAction::UnchangedSkip
    );
    assert_eq!(d2["bytes_transferred"].as_u64(), Some(0));

    // Run 3: Remote changes -> local unmodified -> UpdatedWithBackup + .prev.bak
    {
        let mut st = remote.lock().unwrap();
        st.etag = "v2".to_string();
        st.body = b"beta-v2".to_vec();
    }
    let (r3, _) = app.handle_ipc_request(&ipc_req(
        "sync.run",
        serde_json::json!({ "sync_id": sync_id, "mode": "direct" }),
    ));
    assert_eq!(
        serde_json::from_value::<PeriodicSyncAction>(r3.data.unwrap()["action"].clone()).unwrap(),
        PeriodicSyncAction::UpdatedWithBackup
    );
    assert_eq!(std::fs::read(&target_file).unwrap(), b"beta-v2");
    assert_eq!(
        std::fs::read(format!("{}.prev.bak", target_file.display())).unwrap(),
        b"alpha-v1"
    );

    // Run 4: User edits local file AND remote changes -> ConflictPreservedLocal
    std::fs::write(&target_file, b"user-local-edit").unwrap();
    {
        let mut st = remote.lock().unwrap();
        st.etag = "v3".to_string();
        st.body = b"gamma-v3".to_vec();
    }
    let (r4, _) = app.handle_ipc_request(&ipc_req(
        "sync.run",
        serde_json::json!({ "sync_id": sync_id, "mode": "direct" }),
    ));
    assert_eq!(
        serde_json::from_value::<PeriodicSyncAction>(r4.data.unwrap()["action"].clone()).unwrap(),
        PeriodicSyncAction::ConflictPreservedLocal
    );
    assert_eq!(std::fs::read(&target_file).unwrap(), b"user-local-edit");
    assert_eq!(
        std::fs::read(format!("{}.conflict.bak", target_file.display())).unwrap(),
        b"gamma-v3"
    );

    // Run 5: Remote returns 404 -> RemoteDeletedKeepLocal (never deletes user file)
    {
        let mut st = remote.lock().unwrap();
        st.status = 404;
    }
    let (r5, _) = app.handle_ipc_request(&ipc_req(
        "sync.run",
        serde_json::json!({ "sync_id": sync_id, "mode": "direct" }),
    ));
    assert_eq!(
        serde_json::from_value::<PeriodicSyncAction>(r5.data.unwrap()["action"].clone()).unwrap(),
        PeriodicSyncAction::RemoteDeletedKeepLocal
    );
    assert_eq!(std::fs::read(&target_file).unwrap(), b"user-local-edit");

    let _ = std::fs::remove_dir_all(&root);
}
