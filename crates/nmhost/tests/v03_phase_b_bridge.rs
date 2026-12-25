use mdm_app::autostart::{query_native_host_registry_at, set_native_host_registry_at};
use mdm_app::{ControlIpcClient, run_headless_daemon};
use mdm_ipc::{ResponseStatus, compute_hello_hmac};
use rushdrop_nmhost::{NativeHostSession, load_allowed_origins_from_manifest};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ORIGIN: &str = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/";

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_range_server(payload: Vec<u8>) -> String {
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
                let range_hdr = req.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("range") {
                        Some(v.trim().to_string())
                    } else {
                        None
                    }
                });
                let total = p.len();
                if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string))
                    && let Some((s, e)) = r.split_once('-')
                {
                    let start = s.parse::<usize>().unwrap_or(0);
                    let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"nmh-b\"\r\nConnection: close\r\n\r\n",
                        end - start + 1,
                        start,
                        end,
                        total
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    if !is_head {
                        let _ = sock.write_all(&p[start..=end]);
                    }
                    let _ = sock.flush();
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"nmh-b\"\r\nConnection: close\r\n\r\n",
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

fn send_frame(
    session: &mut NativeHostSession,
    op: &str,
    request_id: &str,
    idem: &str,
    payload: serde_json::Value,
) -> mdm_ipc::BrowserBridgeResponse {
    let raw = serde_json::to_vec(&json!({
        "version": 1,
        "request_id": request_id,
        "idempotency_key": idem,
        "op": op,
        "payload": payload,
    }))
    .unwrap();
    session.handle_raw_frame(&raw, 1_794_815_091_000)
}

fn authenticate(session: &mut NativeHostSession) -> String {
    let neg = send_frame(
        session,
        "hello",
        "h-neg",
        "",
        json!({"stage": "negotiate", "supported_versions": [1]}),
    );
    assert_eq!(neg.status, ResponseStatus::Ok);

    let enr = send_frame(
        session,
        "hello",
        "h-enr",
        "",
        json!({"stage": "enroll", "supported_versions": [1]}),
    );
    assert_eq!(enr.status, ResponseStatus::Ok);
    let inst = enr.data.as_ref().unwrap()["registered_instance_id"]
        .as_str()
        .unwrap()
        .to_string();
    let secret = hex::decode(enr.data.as_ref().unwrap()["enrollment_secret"].as_str().unwrap())
        .unwrap();

    let chl = send_frame(
        session,
        "hello",
        "h-chl",
        "",
        json!({"stage": "challenge", "supported_versions": [1], "registered_instance_id": inst}),
    );
    assert_eq!(chl.status, ResponseStatus::Ok);
    let chal_id = chl.data.as_ref().unwrap()["challenge_id"]
        .as_str()
        .unwrap()
        .to_string();
    let nonce = chl.data.as_ref().unwrap()["challenge"]
        .as_str()
        .unwrap()
        .to_string();
    let proof = compute_hello_hmac(&secret, 1, &chal_id, &nonce, ORIGIN, &inst);

    let prv = send_frame(
        session,
        "hello",
        "h-prv",
        "",
        json!({
            "stage": "prove",
            "supported_versions": [1],
            "registered_instance_id": inst,
            "challenge_id": chal_id,
            "auth_proof": proof
        }),
    );
    assert_eq!(prv.status, ResponseStatus::Ok);
    inst
}

#[test]
fn nmhost_forwards_committed_handoff_and_task_add_to_real_core_ipc() {
    let payload: Vec<u8> = (0..65536).map(|i| ((i * 17 + 3) % 251) as u8).collect();
    let base_url = spawn_range_server(payload.clone());

    let root = temp_dir("rc-v03b-bridge");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    let d_clone = data_dir.clone();
    let l_clone = log_dir.clone();
    let daemon_thread = thread::spawn(move || {
        run_headless_daemon(d_clone, l_clone).unwrap();
    });

    let wait_start = Instant::now();
    while ControlIpcClient::load_endpoint(&data_dir).is_none() {
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "headless daemon endpoint timeout"
        );
        thread::sleep(Duration::from_millis(25));
    }

    let mut session = NativeHostSession::new(vec![ORIGIN.to_string()], ORIGIN.to_string());
    session.set_core_forward_dirs(data_dir.clone(), log_dir.clone());
    let inst = authenticate(&mut session);

    let out_str = out_dir.to_string_lossy().to_string();
    let url1 = format!("{}/bridge_item.bin?sig=NM_BRIDGE_SECRET&id=1", base_url);

    let prep = send_frame(
        &mut session,
        "handoff.prepare",
        "prep-1",
        "idem-bridge-1",
        json!({
            "mode": "browser_intercept",
            "browser": {
                "installation_id": inst,
                "profile_id": "default",
                "download_id": 101,
                "tab_id": 5,
                "frame_id": 0,
                "document_id": "doc-101",
                "nav_epoch": 1
            },
            "source": {
                "kind": "direct_http",
                "url": url1,
                "page_url": "https://example.invalid/dl",
                "method": "GET",
                "replayability": "known_replayable",
                "replayability_evidence_ref": "mv3_rule"
            },
            "output": {
                "directory_policy": "user_selected",
                "directory_ref": out_str,
                "file_name_hint": "bridge_item.bin"
            },
            "network_profile_id": "system-default"
        }),
    );
    assert_eq!(prep.status, ResponseStatus::Prepared, "prep={:?}", prep);
    let rev = prep.revision.unwrap().0.to_string();
    let tok = prep.handoff_token.unwrap();
    let local_id = prep.task_id.unwrap();

    let commit = send_frame(
        &mut session,
        "handoff.commit",
        "commit-1",
        "idem-bridge-1",
        json!({
            "task_id": local_id,
            "expected_revision": rev,
            "handoff_token": tok,
            "browser_download_id": 101,
            "browser_cancel_confirmed": true
        }),
    );
    assert_eq!(commit.status, ResponseStatus::Queued, "commit={:?}", commit);
    let cdata = commit.data.as_ref().unwrap();
    assert_eq!(cdata["forwarded_to_core"], true, "cdata={}", cdata);
    let core_task_id = cdata["core_task_id"].as_str().unwrap().to_string();

    let dl_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let resp = ControlIpcClient::send_request(
            &data_dir,
            "task.show",
            json!({ "task_id": core_task_id }),
            2000,
        )
        .unwrap();
        assert!(resp.ok, "task.show failed: {:?}", resp.error);
        let st = resp.data.as_ref().unwrap()["snapshot"]["state"]
            .as_str()
            .unwrap()
            .to_string();
        if st == "Completed" {
            break;
        }
        assert!(
            st != "Failed" && dl_deadline > Instant::now(),
            "unexpected state={} while waiting for forwarded handoff",
            st
        );
        thread::sleep(Duration::from_millis(50));
    }

    assert_eq!(std::fs::read(out_dir.join("bridge_item.bin")).unwrap(), payload);
    let logs_resp = ControlIpcClient::send_request(
        &data_dir,
        "logs.tail",
        json!({ "task_id": core_task_id, "lines": 50 }),
        2000,
    )
    .unwrap();
    let logs_str = logs_resp.data.unwrap().to_string();
    assert!(logs_str.contains("http_response"));
    assert!(logs_str.contains("REDACTED"));
    assert!(!logs_str.contains("NM_BRIDGE_SECRET"));

    // Also verify task.add forwards to core IPC
    let direct_add = send_frame(
        &mut session,
        "task.add",
        "add-2",
        "idem-bridge-2",
        json!({
            "source": {
                "kind": "direct_http",
                "url": format!("{}/second_item.bin", base_url),
                "page_url": "https://example.invalid/dl",
                "method": "GET",
                "replayability": "known_replayable",
                "replayability_evidence_ref": "mv3_action"
            },
            "output": {
                "directory_policy": "user_selected",
                "directory_ref": out_dir.to_string_lossy(),
                "file_name_hint": "second_item.bin"
            }
        }),
    );
    assert!(
        matches!(
            direct_add.status,
            ResponseStatus::Accepted | ResponseStatus::Ok
        ),
        "add={:?}",
        direct_add
    );
    assert_eq!(direct_add.data.as_ref().unwrap()["forwarded_to_core"], true);

    // Headless daemon must reject prompt_dialog: true instead of faking prompted_dialog: true.
    // GUI DownloadInfo dialog popping is covered by mdm-app's ui_prompt_download_opens_dialog_and_restores_from_tray.
    let prompt_add = send_frame(
        &mut session,
        "task.add",
        "add-3",
        "idem-bridge-3",
        json!({
            "source": {
                "kind": "page_url",
                "url": "https://www.youtube.com/shorts/SampleVid02?feature=share",
                "page_url": "https://www.youtube.com/shorts/SampleVid02?feature=share",
                "platform_media_id": null
            },
            "output": {
                "directory_policy": "category_default",
                "file_name_hint": "download.bin"
            },
            "max_height": 720,
            "quality_label": "720p 高清",
            "prompt_dialog": true
        }),
    );
    assert_eq!(prompt_add.data.as_ref().unwrap()["forwarded_to_core"], false);
    let fwd_err = prompt_add.data.as_ref().unwrap()["forward_error"]
        .as_str()
        .unwrap_or("");
    // Headless daemon returns HEADLESS_NO_GUI; nmhost either surfaces it directly or refuses to kill
    // an active headless download with the Chinese user-facing protection message.
    assert!(
        fwd_err.contains("HEADLESS_NO_GUI") || fwd_err.contains("后台无头服务正在执行"),
        "expected HEADLESS_NO_GUI or active-download protection message, got: {}",
        fwd_err
    );
    let ui_st = ControlIpcClient::send_request(&data_dir, "ui.status", json!({}), 2000).unwrap();
    assert_ne!(ui_st.data.as_ref().unwrap()["open_dialog"], "DownloadInfo");

    // Empty media.formats url must cleanly reject with InvalidRequest
    let bad_fmt = send_frame(
        &mut session,
        "media.formats",
        "fmt-bad",
        "idem-fmt-bad",
        json!({ "url": "" }),
    );
    assert_eq!(bad_fmt.status, ResponseStatus::Error);
    assert_eq!(
        bad_fmt.error.unwrap().code,
        mdm_ipc::ErrorCode::InvalidRequest
    );

    let stop = ControlIpcClient::send_request(&data_dir, "daemon.stop", json!({}), 2000).unwrap();
    assert!(stop.ok);
    daemon_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn manifest_allowed_origins_loader_and_windows_nmh_registry_roundtrip() {
    let root = temp_dir("rc-v03b-nmh");
    let manifest_path = root.join("com.rushdrop.bridge.json");
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&json!({
            "name": "com.rushdrop.bridge",
            "description": "Test",
            "path": r"C:\Test\rushdrop-nmhost.exe",
            "type": "stdio",
            "allowed_origins": [
                "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/",
                "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/"
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let loaded = load_allowed_origins_from_manifest(&manifest_path);
    assert_eq!(loaded.len(), 2);
    assert_eq!(
        loaded[0],
        "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"
    );

    #[cfg(windows)]
    {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let test_subkey = format!(
            r"Software\RustCatch\CI_NMH_Test_{}_{}",
            std::process::id(),
            nanos
        );
        assert_eq!(query_native_host_registry_at(&test_subkey).unwrap(), None);
        assert!(set_native_host_registry_at(&test_subkey, Some(&manifest_path)).unwrap());
        assert_eq!(
            query_native_host_registry_at(&test_subkey)
                .unwrap()
                .as_deref(),
            Some(manifest_path.to_string_lossy().as_ref())
        );
        assert!(!set_native_host_registry_at(&test_subkey, None).unwrap());
        assert_eq!(query_native_host_registry_at(&test_subkey).unwrap(), None);
    }
    #[cfg(not(windows))]
    {
        assert!(
            set_native_host_registry_at(
                "Software\\RustCatch\\Test",
                Some(std::path::Path::new("/tmp/a.json"))
            )
            .unwrap()
        );
        assert_eq!(query_native_host_registry_at("Software\\RustCatch\\Test").unwrap(), None);
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cookies_sync_requires_auth_validates_netscape_header_and_never_logs_secrets() {
    let root = temp_dir("rc-v073-cookies-sync");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    // Unauthenticated cookies.sync must be rejected.
    let mut unauthed = NativeHostSession::new(vec![ORIGIN.to_string()], ORIGIN.to_string());
    let denied = send_frame(
        &mut unauthed,
        "cookies.sync",
        "c-denied",
        "",
        json!({
            "domain": "youtube.com",
            "netscape_content": "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tSECRET_VAL\n"
        }),
    );
    assert_eq!(denied.status, ResponseStatus::Error);

    let data_dir_srv = data_dir.clone();
    let log_dir_srv = log_dir.clone();
    let daemon_thread = thread::spawn(move || {
        let _ = run_headless_daemon(data_dir_srv, log_dir_srv);
    });
    let ep_path = data_dir.join("control.endpoint.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ep_path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(ep_path.exists(), "headless daemon must publish endpoint");

    let mut session = NativeHostSession::new(vec![ORIGIN.to_string()], ORIGIN.to_string());
    session.set_core_forward_dirs(data_dir.clone(), log_dir.clone());
    let _inst = authenticate(&mut session);

    // Bad header must be rejected.
    let bad = send_frame(
        &mut session,
        "cookies.sync",
        "c-bad",
        "",
        json!({
            "domain": "youtube.com",
            "netscape_content": "not a netscape file"
        }),
    );
    assert_eq!(bad.status, ResponseStatus::Error);

    // Valid Netscape cookie sync must succeed and merge across domains.
    let secret_yt = "ULTRA_SECRET_YT_COOKIE_VALUE_999";
    let ok_yt = send_frame(
        &mut session,
        "cookies.sync",
        "c-yt",
        "",
        json!({
            "domain": "youtube.com",
            "netscape_content": format!("# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t1900000000\tSAPISID\t{}\n", secret_yt)
        }),
    );
    assert_eq!(ok_yt.status, ResponseStatus::Ok, "{:?}", ok_yt.error);
    assert_eq!(ok_yt.data.as_ref().unwrap()["synced_count"], 1);
    assert_eq!(ok_yt.data.as_ref().unwrap()["total_count"], 1);

    let secret_fb = "ULTRA_SECRET_FB_COOKIE_VALUE_888";
    let ok_fb = send_frame(
        &mut session,
        "cookies.sync",
        "c-fb",
        "",
        json!({
            "domain": "facebook.com",
            "netscape_content": format!("# Netscape HTTP Cookie File\n#HttpOnly_.facebook.com\tTRUE\t/\tTRUE\t1900000000\tc_user\t{}\n", secret_fb)
        }),
    );
    assert_eq!(ok_fb.status, ResponseStatus::Ok, "{:?}", ok_fb.error);
    assert_eq!(ok_fb.data.as_ref().unwrap()["synced_count"], 1);
    assert_eq!(ok_fb.data.as_ref().unwrap()["total_count"], 2);

    let synced_path = data_dir.join("synced_cookies.txt");
    let synced_content = std::fs::read_to_string(&synced_path).unwrap();
    assert!(synced_content.contains(secret_yt));
    assert!(synced_content.contains(secret_fb));

    let cfg = ControlIpcClient::send_request(
        &data_dir,
        "config.get",
        json!({ "key": "ytdlp_cookies_file" }),
        2000,
    )
    .unwrap();
    assert!(cfg.ok);
    assert_eq!(
        cfg.data.as_ref().unwrap()["value"].as_str(),
        Some(synced_path.to_string_lossy().as_ref())
    );

    // Ensure raw cookie values NEVER appear in daemon or site-dialogue logs.
    fn check_dir_no_secrets(dir: &std::path::Path, secrets: &[&str]) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    check_dir_no_secrets(&p, secrets);
                } else if let Ok(text) = std::fs::read_to_string(&p) {
                    for s in secrets {
                        assert!(!text.contains(s), "secret leaked in {}", p.display());
                    }
                }
            }
        }
    }
    check_dir_no_secrets(&log_dir, &[secret_yt, secret_fb]);

    let cleared = ControlIpcClient::send_request(&data_dir, "cookies.clear", json!({}), 2000).unwrap();
    assert!(cleared.ok);
    assert!(!synced_path.exists());

    let stop = ControlIpcClient::send_request(&data_dir, "daemon.stop", json!({}), 2000).unwrap();
    assert!(stop.ok);
    daemon_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_firefox_argv_and_4stage_hmac_handshake_succeeds() {
    let args = vec![
        "rushdrop-nmhost".to_string(),
        "/tmp/com.rushdrop.bridge.firefox.json".to_string(),
        "extension@rushdrop.app".to_string(),
    ];
    let origin = rushdrop_nmhost::resolve_caller_origin_from_args(&args)
        .expect("Firefox argv must resolve canonical moz-addon origin");
    assert_eq!(origin, "moz-addon://extension@rushdrop.app/");

    let dir = temp_dir("rushdrop-ff-manifest");
    let ff_manifest = dir.join("com.rushdrop.bridge.firefox.json");
    std::fs::write(
        &ff_manifest,
        serde_json::to_string_pretty(&json!({
            "name": "com.rushdrop.bridge",
            "description": "RushDrop",
            "path": "/usr/local/bin/rushdrop-nmhost",
            "type": "stdio",
            "allowed_extensions": ["extension@rushdrop.app"]
        }))
        .unwrap(),
    )
    .unwrap();
    let allowed = load_allowed_origins_from_manifest(&ff_manifest);
    assert!(allowed.contains(&origin), "allowed={:?}", allowed);

    let mut session = NativeHostSession::new(allowed, origin.clone());
    let neg = send_frame(
        &mut session,
        "hello",
        "ff-neg",
        "ff-neg",
        json!({ "stage": "negotiate", "supported_versions": [1] }),
    );
    assert_eq!(neg.status, ResponseStatus::Ok, "{:?}", neg.error);
    assert_eq!(
        neg.data.as_ref().unwrap()["min_extension_version"].as_str(),
        Some(rushdrop_nmhost::MIN_EXTENSION_VERSION)
    );
    assert!(neg.data.as_ref().unwrap()["host_version"].is_string());

    let enr = send_frame(
        &mut session,
        "hello",
        "ff-enr",
        "ff-enr",
        json!({ "stage": "enroll", "supported_versions": [1] }),
    );
    assert_eq!(enr.status, ResponseStatus::Ok, "{:?}", enr.error);
    let inst_id = enr.data.as_ref().unwrap()["registered_instance_id"]
        .as_str()
        .unwrap()
        .to_string();
    let secret = hex::decode(
        enr.data.as_ref().unwrap()["enrollment_secret"]
            .as_str()
            .unwrap(),
    )
    .unwrap();

    let chal = send_frame(
        &mut session,
        "hello",
        "ff-chal",
        "ff-chal",
        json!({
            "stage": "challenge",
            "supported_versions": [1],
            "registered_instance_id": inst_id
        }),
    );
    assert_eq!(chal.status, ResponseStatus::Ok, "{:?}", chal.error);
    let chal_id = chal.data.as_ref().unwrap()["challenge_id"]
        .as_str()
        .unwrap()
        .to_string();
    let nonce = chal.data.as_ref().unwrap()["challenge"]
        .as_str()
        .unwrap()
        .to_string();

    let proof = compute_hello_hmac(&secret, 1, &chal_id, &nonce, &origin, &inst_id);
    let prv = send_frame(
        &mut session,
        "hello",
        "ff-prv",
        "ff-prv",
        json!({
            "stage": "prove",
            "supported_versions": [1],
            "registered_instance_id": inst_id,
            "challenge_id": chal_id,
            "auth_proof": proof
        }),
    );
    assert_eq!(prv.status, ResponseStatus::Ok, "{:?}", prv.error);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_unlisted_firefox_addon_id_rejected() {
    let args = vec![
        "rushdrop-nmhost".to_string(),
        "/tmp/com.rushdrop.bridge.firefox.json".to_string(),
        "evil@attacker.org".to_string(),
    ];
    let origin = rushdrop_nmhost::resolve_caller_origin_from_args(&args)
        .expect("evil addon id still canonicalizes");
    assert_eq!(origin, "moz-addon://evil@attacker.org/");

    let mut session = NativeHostSession::new(
        vec!["moz-addon://extension@rushdrop.app/".to_string()],
        origin,
    );
    let resp = send_frame(
        &mut session,
        "hello",
        "ff-evil",
        "ff-evil",
        json!({ "stage": "negotiate", "supported_versions": [1] }),
    );
    assert_eq!(resp.status, ResponseStatus::Error);
    assert_eq!(
        resp.error.as_ref().unwrap().code,
        mdm_ipc::ErrorCode::PermissionDenied
    );
}

#[test]
fn headless_core_rejects_ui_prompt_download_with_headless_no_gui() {
    let root = temp_dir("rc-headless-no-gui");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let d_clone = data_dir.clone();
    let l_clone = log_dir.clone();
    let daemon_thread = thread::spawn(move || {
        run_headless_daemon(d_clone, l_clone).unwrap();
    });

    let wait_start = Instant::now();
    while !data_dir.join("control.endpoint.json").is_file() {
        assert!(wait_start.elapsed() < Duration::from_secs(5), "headless endpoint missing");
        thread::sleep(Duration::from_millis(50));
    }

    let status_resp = ControlIpcClient::send_request(
        &data_dir,
        "daemon.status",
        json!({}),
        3000,
    )
    .expect("daemon.status");
    assert!(status_resp.ok);
    let st_data = status_resp.data.unwrap();
    assert_eq!(st_data["has_gui_frontend"], false);
    assert_eq!(st_data["active_tasks"], 0);

    let prompt_resp = ControlIpcClient::send_request(
        &data_dir,
        "ui.prompt_download",
        json!({ "url": "https://example.com/demo.mp4", "force_dialog": true }),
        3000,
    )
    .expect("ui.prompt_download response");
    assert!(!prompt_resp.ok, "headless core must not fake prompted: true");
    let err_msg = prompt_resp.error.as_ref().map(|e| e.message.as_str()).unwrap_or("");
    assert!(err_msg.contains("HEADLESS_NO_GUI"), "unexpected error: {}", err_msg);

    let _ = ControlIpcClient::send_request(&data_dir, "daemon.stop", json!({}), 3000);
    let _ = daemon_thread.join();
    let _ = std::fs::remove_dir_all(&root);
}
