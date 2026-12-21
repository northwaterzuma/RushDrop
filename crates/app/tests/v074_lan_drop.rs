use mdm_app::{ControlIpcClient, run_headless_daemon, run_headless_daemon_with_options};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpStream;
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

fn http_send(port: u16, raw: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|n| n.parse::<u16>().ok())
        .unwrap_or(0);
    let body = out.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

fn assert_no_secret_in_dir(dir: &std::path::Path, secret: &str) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                assert_no_secret_in_dir(&p, secret);
            } else if let Ok(txt) = std::fs::read_to_string(&p) {
                assert!(!txt.contains(secret), "secret leaked in {}", p.display());
            }
        }
    }
}

#[test]
fn lan_drop_e2e_defaults_off_auth_task_add_rotate_zero_leak_and_disable() {
    let root = temp_dir("rushdrop-v074-lan-drop");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let d_srv = data_dir.clone();
    let l_srv = log_dir.clone();
    let daemon = thread::spawn(move || {
        let _ = run_headless_daemon(d_srv, l_srv);
    });

    let ep = data_dir.join("control.endpoint.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ep.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(40));
    }
    assert!(ep.exists(), "daemon endpoint must appear");

    // 1. Default OFF and status redacts token.
    let st0 = ControlIpcClient::send_request(&data_dir, "lan_drop.status", json!({}), 2000).unwrap();
    assert!(st0.ok);
    let d0 = st0.data.unwrap();
    assert_eq!(d0["enabled"], false);
    assert_eq!(d0["running"], false);
    assert!(d0.get("token").is_none());

    // 2. Enable bound to loopback port 0.
    let en = ControlIpcClient::send_request(
        &data_dir,
        "lan_drop.enable",
        json!({ "bind_host": "127.0.0.1", "port": 0 }),
        2000,
    )
    .unwrap();
    assert!(en.ok, "{:?}", en.error);
    let ed = en.data.unwrap();
    assert_eq!(ed["running"], true);
    let port = ed["port"].as_u64().unwrap() as u16;
    let token1 = ed["token"].as_str().unwrap().to_string();
    assert!(token1.len() >= 16);

    // 3. GET / serves mobile page; unauthenticated /api/add rejected with 401.
    let (st_html, html) = http_send(port, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert_eq!(st_html, 200);
    assert!(html.contains("RushDrop 手机投递"));

    let body = r#"{"url":"https://example.com/phone-drop.zip"}"#;
    let unauth_add = format!(
        "POST /api/add HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let (st_unauth, _) = http_send(port, &unauth_add);
    assert_eq!(st_unauth, 401);

    // Desktop mode must deny /api/settings.
    let (st_settings, _) = http_send(
        port,
        &format!(
            "GET /api/settings HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            token1
        ),
    );
    assert_eq!(st_settings, 403);

    // 4. Authenticated POST /api/add enqueues task and GET /api/tasks reflects it.
    let auth_add = format!(
        "POST /api/add HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        token1,
        body.len(),
        body
    );
    let (st_add, add_resp) = http_send(port, &auth_add);
    assert_eq!(st_add, 200, "{}", add_resp);
    let add_json: serde_json::Value = serde_json::from_str(&add_resp).unwrap();
    let tid = add_json["added"][0]["task_id"].as_str().unwrap().to_string();

    let list_req = format!(
        "GET /api/tasks HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
        token1
    );
    let (st_list, list_resp) = http_send(port, &list_req);
    assert_eq!(st_list, 200);
    assert!(list_resp.contains("phone-drop.zip"), "{}", list_resp);

    // Task remove via /api/task/control works; delete_files is rejected with 403.
    let del_body = format!(r#"{{"task_id":"{}","action":"delete_files"}}"#, tid);
    let (st_del, _) = http_send(
        port,
        &format!(
            "POST /api/task/control HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            token1,
            del_body.len(),
            del_body
        ),
    );
    assert_eq!(st_del, 403);

    let rm_body = format!(r#"{{"task_id":"{}","action":"remove"}}"#, tid);
    let (st_rm, rm_resp) = http_send(
        port,
        &format!(
            "POST /api/task/control HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            token1,
            rm_body.len(),
            rm_body
        ),
    );
    assert_eq!(st_rm, 200, "{}", rm_resp);

    // 5. Rotate token: old token immediately returns 401, new token succeeds.
    let rot = ControlIpcClient::send_request(&data_dir, "lan_drop.rotate_token", json!({}), 2000).unwrap();
    assert!(rot.ok);
    let token2 = rot.data.unwrap()["token"].as_str().unwrap().to_string();
    assert_ne!(token1, token2);

    let (st_old, _) = http_send(port, &list_req);
    assert_eq!(st_old, 401);

    let new_req = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
        token2
    );
    let (st_new, new_body) = http_send(port, &new_req);
    assert_eq!(st_new, 200, "{}", new_body);

    // 6. Verify zero token leakage in logs.
    assert_no_secret_in_dir(&log_dir, &token1);
    assert_no_secret_in_dir(&log_dir, &token2);

    // 7. Disable and verify config endpoint does not expose raw token.
    let dis = ControlIpcClient::send_request(&data_dir, "lan_drop.disable", json!({}), 2000).unwrap();
    assert!(dis.ok);
    assert_eq!(dis.data.unwrap()["running"], false);

    let cfg = ControlIpcClient::send_request(&data_dir, "config.get", json!({}), 2000).unwrap();
    let cfg_str = serde_json::to_string(&cfg.data.unwrap()).unwrap();
    assert!(!cfg_str.contains(&token1) && !cfg_str.contains(&token2));

    let stop = ControlIpcClient::send_request(&data_dir, "daemon.stop", json!({}), 2000).unwrap();
    assert!(stop.ok);
    daemon.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn nas_mode_auto_starts_allows_proxy_and_cookies_with_zero_secret_leak() {
    let root = temp_dir("rushdrop-v074-nas-mode");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let dl_dir = root.join("downloads");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    // Pick a free loopback port via OS binding, then drop before starting daemon.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let nas_token = "nas_smoke_tok_987654";
    // Safe single-threaded env setup scoped to this test via unique pre-configured state + IPC.
    // Note: pass token/port via persisted state to avoid racing global process env across tests.
    let store = mdm_app::JsonWalStore::new(data_dir.clone());
    let mut initial = mdm_app::PersistedState::default();
    initial.default_download_dir = Some(dl_dir.to_string_lossy().to_string());
    initial.lan_drop_enabled = true;
    initial.lan_drop_port = port;
    initial.lan_drop_token = Some(nas_token.to_string());
    mdm_app::StateRepository::save(&store, &initial).unwrap();

    let d_srv = data_dir.clone();
    let l_srv = log_dir.clone();
    let daemon = thread::spawn(move || {
        let _ = run_headless_daemon_with_options(d_srv, l_srv, true);
    });

    let ep = data_dir.join("control.endpoint.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ep.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(40));
    }
    assert!(ep.exists());

    // Wait briefly for LAN Drop listener to bind using a real status query.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Ok(resp) = ControlIpcClient::send_request(&data_dir, "lan_drop.status", json!({}), 1000)
            && resp.ok
            && resp.data.as_ref().and_then(|d| d.get("running")).and_then(|v| v.as_bool()) == Some(true)
        {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(ready, "NAS mode must auto-start LAN Drop listener");

    let (st_status, status_body) = http_send(
        port,
        &format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            nas_token
        ),
    );
    assert_eq!(st_status, 200, "{}", status_body);
    let sj: serde_json::Value = serde_json::from_str(&status_body).unwrap();
    assert_eq!(sj["nas_mode"], true);

    // Save proxy over /api/settings (socks5:// -> socks5h://).
    let net_body = r#"{"network_mode":"manual","proxy_url":"socks5://127.0.0.1:10808"}"#;
    let (st_net, net_resp) = http_send(
        port,
        &format!(
            "POST /api/settings HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            nas_token,
            net_body.len(),
            net_body
        ),
    );
    assert_eq!(st_net, 200, "{}", net_resp);
    assert!(net_resp.contains("socks5h://127.0.0.1:10808"), "{}", net_resp);

    // Upload Netscape cookies over /api/cookies and verify zero leakage.
    let cookie_secret = "NAS_SUPER_SECRET_YT_COOKIE_ABC123";
    let cookie_payload = serde_json::json!({
        "domain": "youtube.com",
        "netscape_content": format!("# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t1900000000\tSID\t{}\n", cookie_secret),
    })
    .to_string();
    let (st_ck, ck_resp) = http_send(
        port,
        &format!(
            "POST /api/cookies HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            nas_token,
            cookie_payload.len(),
            cookie_payload
        ),
    );
    assert_eq!(st_ck, 200, "{}", ck_resp);
    assert!(data_dir.join("synced_cookies.txt").is_file());

    // Confirm settings reflects cookies_configured=true.
    let (st_cfg, cfg_resp) = http_send(
        port,
        &format!(
            "GET /api/settings HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            nas_token
        ),
    );
    assert_eq!(st_cfg, 200, "{}", cfg_resp);
    assert!(cfg_resp.contains("\"cookies_configured\":true"), "{}", cfg_resp);

    assert_no_secret_in_dir(&log_dir, nas_token);
    assert_no_secret_in_dir(&log_dir, cookie_secret);

    // delete_files remains forbidden even in NAS mode.
    let del_body = r#"{"task_id":"task-1","action":"delete_files"}"#;
    let (st_del, _) = http_send(
        port,
        &format!(
            "POST /api/task/control HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            nas_token,
            del_body.len(),
            del_body
        ),
    );
    assert_eq!(st_del, 403);

    let stop = ControlIpcClient::send_request(&data_dir, "daemon.stop", json!({}), 2000).unwrap();
    assert!(stop.ok);
    daemon.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
