use mdm_app::control_ipc::IpcRequest;
use mdm_app::site_log::LogRedactor;
use mdm_app::RustCatchDesktopApp;
use mdm_ipc::ErrorCode;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8).wrapping_mul(31))
        .collect()
}

fn read_http_req(sock: &mut std::net::TcpStream) -> Option<(String, String, BTreeMap<String, String>)> {
    let mut buf = [0u8; 4096];
    let n = sock.read(&mut buf).ok()?;
    if n == 0 {
        return None;
    }
    let raw = String::from_utf8_lossy(&buf[..n]);
    let mut lines = raw.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some((method, path, headers))
}

fn check_no_secret_in_dir(dir: &Path, secret: &str) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                check_no_secret_in_dir(&p, secret);
            } else if let Ok(text) = std::fs::read_to_string(&p) {
                assert!(
                    !text.contains(secret),
                    "secret leaked in {}",
                    p.display()
                );
            }
        }
    }
}

#[test]
fn test_hf_endpoint_glob_sha256_redirect_strip_and_redaction() {
    let file_gguf = Arc::new(deterministic_bytes(64 * 1024, 7));
    let gguf_sha = hex::encode(Sha256::digest(&*file_gguf));
    let file_other = Arc::new(deterministic_bytes(8 * 1024, 13));
    let other_sha = hex::encode(Sha256::digest(&*file_other));
    let hf_secret = "hf_SecretTestTokenValue1234567890ABCDEF";

    // Cross-origin CDN server (uses localhost while hub uses 127.0.0.1 so host differs!)
    let cdn_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cdn_port = cdn_listener.local_addr().unwrap().port();
    let cdn_saw_auth = Arc::new(AtomicBool::new(false));
    let cdn_auth_flag = Arc::clone(&cdn_saw_auth);
    let cdn_gguf = Arc::clone(&file_gguf);
    let cdn_other = Arc::clone(&file_other);
    thread::spawn(move || {
        for stream in cdn_listener.incoming().flatten() {
            let auth_flag = Arc::clone(&cdn_auth_flag);
            let g = Arc::clone(&cdn_gguf);
            let o = Arc::clone(&cdn_other);
            thread::spawn(move || {
                let mut sock = stream;
                let Some((method, path, hdrs)) = read_http_req(&mut sock) else {
                    return;
                };
                if hdrs.contains_key("authorization") {
                    auth_flag.store(true, Ordering::SeqCst);
                }
                let body = if path.contains("gguf") { &g } else { &o };
                let total = body.len();
                if let Some(r) = hdrs.get("range").and_then(|s| s.strip_prefix("bytes="))
                    && let Some((s, e)) = r.split_once('-')
                {
                    let start = s.parse::<usize>().unwrap_or(0);
                    let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"cdn-1\"\r\nConnection: close\r\n\r\n",
                        end - start + 1,
                        start,
                        end,
                        total
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    if method != "HEAD" {
                        let _ = sock.write_all(&body[start..=end]);
                    }
                    let _ = sock.flush();
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"cdn-1\"\r\nConnection: close\r\n\r\n",
                    total
                );
                let _ = sock.write_all(hdr.as_bytes());
                if method != "HEAD" {
                    let _ = sock.write_all(body);
                }
                let _ = sock.flush();
            });
        }
    });

    // Mock HF Hub Tree API & Resolve redirector
    let hub_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let hub_port = hub_listener.local_addr().unwrap().port();
    let hub_tree_hits = Arc::new(AtomicUsize::new(0));
    let tree_hits = Arc::clone(&hub_tree_hits);
    let tree_json = serde_json::json!([
        {
            "type": "file",
            "path": "model-Q4_K_M.gguf",
            "size": file_gguf.len(),
            "lfs": { "oid": gguf_sha, "size": file_gguf.len() }
        },
        {
            "type": "file",
            "path": "model-F16.gguf",
            "size": file_other.len(),
            "lfs": { "oid": other_sha, "size": file_other.len() }
        }
    ])
    .to_string();

    thread::spawn(move || {
        for stream in hub_listener.incoming().flatten() {
            let hits = Arc::clone(&tree_hits);
            let tj = tree_json.clone();
            thread::spawn(move || {
                let mut sock = stream;
                let Some((_method, path, _hdrs)) = read_http_req(&mut sock) else {
                    return;
                };
                if path.starts_with("/api/models/") {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        tj.len(),
                        tj
                    );
                    let _ = sock.write_all(resp.as_bytes());
                    let _ = sock.flush();
                    return;
                }
                if path.contains("/resolve/") {
                    let target_name = if path.contains("Q4_K_M") {
                        "model-Q4_K_M.gguf"
                    } else {
                        "model-F16.gguf"
                    };
                    let loc = format!("http://localhost:{}/{}", cdn_port, target_name);
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        loc
                    );
                    let _ = sock.write_all(resp.as_bytes());
                    let _ = sock.flush();
                }
            });
        }
    });

    let root = temp_dir("rushdrop-p6t03-hf");
    let data = root.join("data");
    let logs = root.join("logs");
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data.clone(), logs.clone());
    let (tok_resp, _) = app.handle_ipc_request(&ipc_req(
        "hf.token.set",
        serde_json::json!({ "token": hf_secret }),
    ));
    assert!(tok_resp.ok);
    let (status_resp, _) = app.handle_ipc_request(&ipc_req("hf.token.status", serde_json::json!({})));
    assert!(status_resp.ok);
    assert_eq!(status_resp.data.as_ref().unwrap()["configured"], true);
    assert!(!status_resp.data.unwrap().to_string().contains(hf_secret));

    let ep = format!("http://127.0.0.1:{}", hub_port);
    let (ep_resp, _) = app.handle_ipc_request(&ipc_req(
        "config.set",
        serde_json::json!({ "key": "hf_endpoint", "value": ep }),
    ));
    assert!(ep_resp.ok);

    let (add_resp, _) = app.handle_ipc_request(&ipc_req(
        "hf.add",
        serde_json::json!({
            "repo_or_url": "hf://org/demo-model",
            "include": ["*Q4_K_M*.gguf"],
            "out_dir": out.to_string_lossy(),
            "start_now": true
        }),
    ));
    assert!(add_resp.ok, "{:?}", add_resp.error);
    let task_id = add_resp.data.unwrap()["task_id"].as_str().unwrap().to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.drain_worker_events();
        let st = app.coordinator.tasks.get(&task_id).unwrap().state;
        if st == mdm_ipc::TaskState::Completed {
            break;
        }
        assert_ne!(st, mdm_ipc::TaskState::Failed, "{:?}", app.coordinator.tasks.get(&task_id));
        assert!(Instant::now() < deadline, "timed out waiting for HF task");
        thread::sleep(Duration::from_millis(25));
    }

    assert!(hub_tree_hits.load(Ordering::SeqCst) >= 1);
    assert!(
        !cdn_saw_auth.load(Ordering::SeqCst),
        "Authorization header MUST be stripped on cross-origin redirect to CDN"
    );
    let downloaded = out.join("org__demo-model").join("model-Q4_K_M.gguf");
    assert!(downloaded.is_file());
    assert!(!out.join("org__demo-model").join("model-F16.gguf").exists());
    assert_eq!(
        hex::encode(Sha256::digest(std::fs::read(&downloaded).unwrap())),
        gguf_sha
    );

    // Ensure raw HF token NEVER appears in logs and LogRedactor masks hf_ tokens & token:<secret>.
    check_no_secret_in_dir(&logs, hf_secret);
    let masked = LogRedactor::redact_free_text(&format!("leak {} and token:MyAriaSecret1234", hf_secret));
    assert!(!masked.contains(hf_secret), "masked={}", masked);
    assert!(masked.contains("hf_[REDACTED]"));
    assert!(masked.contains("token:REDACTED"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_hf_resume_skips_completed_subfile_and_resumes_second_via_range() {
    let f1 = Arc::new(deterministic_bytes(16 * 1024, 1));
    let f2 = Arc::new(deterministic_bytes(32 * 1024, 2));
    let f1_sha = hex::encode(Sha256::digest(&*f1));
    let f2_sha = hex::encode(Sha256::digest(&*f2));
    let f1_hits = Arc::new(AtomicUsize::new(0));
    let f2_ranges = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let f1_c = Arc::clone(&f1);
    let f2_c = Arc::clone(&f2);
    let f1_hits_c = Arc::clone(&f1_hits);
    let f2_ranges_c = Arc::clone(&f2_ranges);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let p1 = Arc::clone(&f1_c);
            let p2 = Arc::clone(&f2_c);
            let h1 = Arc::clone(&f1_hits_c);
            let r2 = Arc::clone(&f2_ranges_c);
            thread::spawn(move || {
                let mut sock = stream;
                let Some((method, path, hdrs)) = read_http_req(&mut sock) else {
                    return;
                };
                if path.contains("a.bin") {
                    h1.fetch_add(1, Ordering::SeqCst);
                }
                let body = if path.contains("a.bin") { &p1 } else { &p2 };
                let total = body.len();
                if let Some(r) = hdrs.get("range").and_then(|s| s.strip_prefix("bytes="))
                    && let Some((s, e)) = r.split_once('-')
                {
                    if path.contains("b.bin") {
                        r2.lock().unwrap().push(format!("bytes={}-{}", s, e));
                    }
                    let start = s.parse::<usize>().unwrap_or(0);
                    let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"hf-res\"\r\nConnection: close\r\n\r\n",
                        end - start + 1,
                        start,
                        end,
                        total
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    if method != "HEAD" {
                        let _ = sock.write_all(&body[start..=end]);
                    }
                    let _ = sock.flush();
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"hf-res\"\r\nConnection: close\r\n\r\n",
                    total
                );
                let _ = sock.write_all(hdr.as_bytes());
                if method != "HEAD" {
                    let _ = sock.write_all(body);
                }
                let _ = sock.flush();
            });
        }
    });

    let root = temp_dir("rushdrop-p6t03-resume");
    let data = root.join("data");
    let logs = root.join("logs");
    let out = root.join("out");
    let repo_dir = out.join("org__resume-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    // Seed completed first file & 50%-complete second file checkpoint
    std::fs::write(repo_dir.join("a.bin"), &*f1).unwrap();
    let half = f2.len() / 2;
    let mut b_part = vec![0u8; f2.len()];
    b_part[..half].copy_from_slice(&f2[..half]);
    let part_path = repo_dir.join("b.task-1-sub-1.part");
    std::fs::write(&part_path, &b_part).unwrap();
    let ckpt = mdm_engine::TransferCheckpoint {
        schema_version: mdm_ipc::CURRENT_SCHEMA_VERSION,
        task_id: "task-1-sub-1".to_string(),
        checkpoint_generation: 1,
        source_validator: mdm_engine::SourceValidator::from_headers(
            Some("\"hf-res\""),
            None,
            Some(f2.len() as u64),
            None,
        ),
        total_bytes: Some(f2.len() as u64),
        part_path: part_path.to_string_lossy().to_string(),
        final_path: repo_dir.join("b.bin").to_string_lossy().to_string(),
        synced_intervals: vec![mdm_engine::ByteInterval {
            start: 0,
            end: half as u64,
        }],
        expected_sha256: Some(f2_sha.clone()),
    };
    ckpt.save_durable(&repo_dir.join("b.task-1-sub-1.rcstate")).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data, logs);
    let ep = format!("http://127.0.0.1:{}", port);
    let (add_resp, _) = app.handle_ipc_request(&ipc_req(
        "hf.add",
        serde_json::json!({
            "repo_or_url": "hf://org/resume-repo",
            "endpoint": ep,
            "out_dir": out.to_string_lossy(),
            "start_now": false
        }),
    ));
    let task_id = add_resp.data.unwrap()["task_id"].as_str().unwrap().to_string();
    {
        let t = app.coordinator.tasks.get_mut(&task_id).unwrap();
        t.hf_sub_files = vec![
            mdm_app::model::HfSubFileRecord {
                rel_path: "a.bin".to_string(),
                size_bytes: f1.len() as u64,
                lfs_sha256: Some(f1_sha),
                completed: true,
            },
            mdm_app::model::HfSubFileRecord {
                rel_path: "b.bin".to_string(),
                size_bytes: f2.len() as u64,
                lfs_sha256: Some(f2_sha.clone()),
                completed: false,
            },
        ];
    }
    let rev = app.coordinator.tasks.get(&task_id).unwrap().revision;
    let (res_resp, _) = app.handle_ipc_request(&ipc_req(
        "task.resume",
        serde_json::json!({ "task_id": task_id, "expected_revision": rev.to_string() }),
    ));
    assert!(res_resp.ok, "{:?}", res_resp.error);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.drain_worker_events();
        let st = app.coordinator.tasks.get(&task_id).unwrap().state;
        if st == mdm_ipc::TaskState::Completed {
            break;
        }
        assert_ne!(st, mdm_ipc::TaskState::Failed, "{:?}", app.coordinator.tasks.get(&task_id));
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(25));
    }

    assert_eq!(f1_hits.load(Ordering::SeqCst), 0, "completed sub-file must NOT be re-requested");
    let ranges = f2_ranges.lock().unwrap().clone();
    assert!(
        ranges.iter().any(|r| r.starts_with(&format!("bytes={}-", half))),
        "expected Range resume starting at {}, got {:?}",
        half,
        ranges
    );
    assert_eq!(
        hex::encode(Sha256::digest(std::fs::read(repo_dir.join("b.bin")).unwrap())),
        f2_sha
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_hf_error_mappings_401_403_and_path_traversal() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut sock = stream;
                let Some((_m, path, _h)) = read_http_req(&mut sock) else {
                    return;
                };
                if path.contains("need-auth") {
                    let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                } else if path.contains("gated") {
                    let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                } else {
                    let body = serde_json::json!([{ "type": "file", "path": "../evil.bin", "size": 10 }]).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes());
                }
                let _ = sock.flush();
            });
        }
    });

    let root = temp_dir("rushdrop-p6t03-errs");
    let mut app = RustCatchDesktopApp::new_persistent(root.join("data"), root.join("logs"));
    let ep = format!("http://127.0.0.1:{}", port);

    let (r401, _) = app.handle_ipc_request(&ipc_req(
        "hf.inspect",
        serde_json::json!({ "repo_or_url": "org/need-auth", "endpoint": ep }),
    ));
    assert!(!r401.ok);
    assert_eq!(r401.exit_code, 4);
    assert_eq!(r401.error.unwrap().code, ErrorCode::AuthRequired);

    let (r403, _) = app.handle_ipc_request(&ipc_req(
        "hf.inspect",
        serde_json::json!({ "repo_or_url": "org/gated", "endpoint": ep }),
    ));
    assert!(!r403.ok);
    assert_eq!(r403.exit_code, 4);
    assert_eq!(r403.error.unwrap().code, ErrorCode::AuthRejected);

    let (rtrav, _) = app.handle_ipc_request(&ipc_req(
        "hf.inspect",
        serde_json::json!({ "repo_or_url": "org/evil", "endpoint": ep }),
    ));
    assert!(!rtrav.ok);
    assert_eq!(rtrav.exit_code, 2);
    assert_eq!(rtrav.error.unwrap().code, ErrorCode::InvalidRequest);

    let _ = std::fs::remove_dir_all(&root);
}
