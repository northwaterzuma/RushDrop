use mdm_app::RustCatchDesktopApp;
use mdm_app::control_ipc::IpcRequest;
use mdm_engine::{
    FtpTransferConfig, SharedRateLimiter, TransferConfig, execute_ftp_download,
    execute_http_download,
};
use mdm_ipc::ErrorCode;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[derive(Clone)]
struct MockFtpState {
    payload: Vec<u8>,
    mdtm: String,
    expected_user: String,
    expected_pass: String,
    commands_seen: Vec<String>,
    rest_offsets_seen: Vec<u64>,
    throttle_chunk_ms: u64,
    reject_auth_tls: bool,
}

fn spawn_mock_ftp_server(state: Arc<Mutex<MockFtpState>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let st = Arc::clone(&state);
            thread::spawn(move || handle_mock_ftp_client(stream, st));
        }
    });
    port
}

fn handle_mock_ftp_client(stream: TcpStream, state: Arc<Mutex<MockFtpState>>) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let _ = writer.write_all(b"220 RustCatch Mock FTP Server Ready\r\n");
    let _ = writer.flush();

    let mut authed = false;
    let mut rest_offset = 0u64;
    let mut data_listener: Option<TcpListener> = None;

    loop {
        let mut line = String::new();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        let cmd_trimmed = line.trim_end_matches(['\r', '\n']);
        {
            let mut g = state.lock().unwrap();
            g.commands_seen.push(cmd_trimmed.to_string());
        }

        let (verb, arg) = match cmd_trimmed.split_once(' ') {
            Some((v, a)) => (v.to_ascii_uppercase(), a.trim()),
            None => (cmd_trimmed.to_ascii_uppercase(), ""),
        };

        match verb.as_str() {
            "AUTH" => {
                let reject = state.lock().unwrap().reject_auth_tls;
                if reject {
                    let _ = writer.write_all(b"502 AUTH TLS disabled on mock\r\n");
                } else {
                    let _ = writer.write_all(b"500 Unknown\r\n");
                }
            }
            "USER" => {
                let expected_user = state.lock().unwrap().expected_user.clone();
                if arg == expected_user {
                    let _ = writer.write_all(b"331 Password required\r\n");
                } else {
                    let _ = writer.write_all(b"530 Unknown user\r\n");
                }
            }
            "PASS" => {
                let expected_pass = state.lock().unwrap().expected_pass.clone();
                if arg == expected_pass {
                    authed = true;
                    let _ = writer.write_all(b"230 Login successful\r\n");
                } else {
                    let _ = writer.write_all(b"530 Login incorrect\r\n");
                }
            }
            "FEAT" => {
                let _ = writer.write_all(
                    b"211-Features:\r\n REST STREAM\r\n SIZE\r\n MDTM\r\n EPSV\r\n PASV\r\n211 End\r\n",
                );
            }
            "TYPE" => {
                let _ = writer.write_all(b"200 Switching to Binary mode\r\n");
            }
            "SIZE" => {
                if !authed {
                    let _ = writer.write_all(b"530 Not logged in\r\n");
                } else {
                    let len = state.lock().unwrap().payload.len();
                    let _ = writer.write_all(format!("213 {}\r\n", len).as_bytes());
                }
            }
            "MDTM" => {
                if !authed {
                    let _ = writer.write_all(b"530 Not logged in\r\n");
                } else {
                    let mdtm = state.lock().unwrap().mdtm.clone();
                    let _ = writer.write_all(format!("213 {}\r\n", mdtm).as_bytes());
                }
            }
            "EPSV" => {
                let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                let dport = dl.local_addr().unwrap().port();
                data_listener = Some(dl);
                let _ = writer.write_all(
                    format!("229 Entering Extended Passive Mode (|||{}|)\r\n", dport).as_bytes(),
                );
            }
            "PASV" => {
                let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                let dport = dl.local_addr().unwrap().port();
                data_listener = Some(dl);
                let p1 = dport >> 8;
                let p2 = dport & 0xff;
                let _ = writer.write_all(
                    format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        p1, p2
                    )
                    .as_bytes(),
                );
            }
            "REST" => {
                if let Ok(off) = arg.parse::<u64>() {
                    rest_offset = off;
                    state.lock().unwrap().rest_offsets_seen.push(off);
                    let _ = writer
                        .write_all(format!("350 Restart position accepted ({})\r\n", off).as_bytes());
                } else {
                    let _ = writer.write_all(b"501 Invalid REST offset\r\n");
                }
            }
            "RETR" => {
                if !authed {
                    let _ = writer.write_all(b"530 Not logged in\r\n");
                    continue;
                }
                let Some(dl) = data_listener.take() else {
                    let _ = writer.write_all(b"425 Use PASV or EPSV first\r\n");
                    continue;
                };
                let (payload, delay_ms) = {
                    let g = state.lock().unwrap();
                    (g.payload.clone(), g.throttle_chunk_ms)
                };
                let _ = writer.write_all(b"150 Opening BINARY mode data connection\r\n");
                let _ = writer.flush();
                if let Ok((mut ds, _)) = dl.accept() {
                    let start = (rest_offset as usize).min(payload.len());
                    for chunk in payload[start..].chunks(2048) {
                        if ds.write_all(chunk).is_err() {
                            break;
                        }
                        let _ = ds.flush();
                        if delay_ms > 0 {
                            thread::sleep(Duration::from_millis(delay_ms));
                        }
                    }
                    let _ = ds.shutdown(std::net::Shutdown::Both);
                }
                rest_offset = 0;
                let _ = writer.write_all(b"226 Transfer complete\r\n");
            }
            "QUIT" => {
                let _ = writer.write_all(b"221 Goodbye\r\n");
                let _ = writer.flush();
                break;
            }
            _ => {
                let _ = writer.write_all(b"500 Unknown command\r\n");
            }
        }
        let _ = writer.flush();
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, BTreeMap<String, String>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 32 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    for l in lines {
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some((method, path, headers))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    send_body: bool,
) {
    let mut resp = format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        status,
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(&format!("{}: {}\r\n", k, v));
    }
    resp.push_str("\r\n");
    let _ = stream.write_all(resp.as_bytes());
    if send_body {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

#[test]
fn ftp_full_download_redacts_password_and_matches_sha256() {
    let payload: Vec<u8> = (0..18_000).map(|i| ((i * 31) % 251) as u8).collect();
    let state = Arc::new(Mutex::new(MockFtpState {
        payload: payload.clone(),
        mdtm: "20261217010203".to_string(),
        expected_user: "alice".to_string(),
        expected_pass: "s3cr3tPass!".to_string(),
        commands_seen: Vec::new(),
        rest_offsets_seen: Vec::new(),
        throttle_chunk_ms: 0,
        reject_auth_tls: false,
    }));
    let port = spawn_mock_ftp_server(Arc::clone(&state));
    let out_dir = temp_dir("rustcatch-p5t01-ftp-full");

    let cfg = FtpTransferConfig::new(
        "task-ftp-full",
        format!("ftp://alice:s3cr3tPass%21@127.0.0.1:{}/pub/sample.bin", port),
        out_dir.clone(),
        "sample.bin",
    );

    let dialogue = Arc::new(Mutex::new(Vec::new()));
    let dlg_clone = Arc::clone(&dialogue);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let res = rt
        .block_on(execute_ftp_download(
            cfg,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            move |rec| dlg_clone.lock().unwrap().push(rec),
        ))
        .unwrap();

    assert_eq!(res.bytes_received, payload.len() as u64);
    assert_eq!(res.resumed_from_bytes, 0);
    assert_eq!(res.sha256, sha256_hex(&payload));
    assert_eq!(std::fs::read(&res.final_path).unwrap(), payload);

    let logs = dialogue.lock().unwrap();
    assert!(
        logs.iter()
            .any(|r| r.method.as_deref() == Some("PASS REDACTED")),
        "dialogue should log redacted PASS command"
    );
    let joined = format!("{:?}", *logs);
    assert!(
        !joined.contains("s3cr3tPass!"),
        "raw FTP password must never leak in dialogue logs"
    );
    assert!(
        !joined.contains("s3cr3tPass%21"),
        "encoded FTP password must never leak in dialogue logs"
    );
}

#[test]
fn ftp_rest_resume_with_matching_mdtm_and_stale_part_reset_on_changed_mdtm() {
    let payload_v1: Vec<u8> = (0..98_304).map(|i| ((i * 17) % 253) as u8).collect();
    let state = Arc::new(Mutex::new(MockFtpState {
        payload: payload_v1.clone(),
        mdtm: "20261217010203".to_string(),
        expected_user: "bob".to_string(),
        expected_pass: "resumeKey".to_string(),
        commands_seen: Vec::new(),
        rest_offsets_seen: Vec::new(),
        throttle_chunk_ms: 20,
        reject_auth_tls: false,
    }));
    let port = spawn_mock_ftp_server(Arc::clone(&state));
    let out_dir = temp_dir("rustcatch-p5t01-ftp-resume");
    let url = format!("ftp://bob:resumeKey@127.0.0.1:{}/dir/archive.bin", port);

    // Phase A: cancel mid-transfer after >= 4096 bytes so .part + .ftpmeta.json are saved.
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cf_prog = Arc::clone(&cancel_flag);
    let cfg1 = FtpTransferConfig::new("task-resume-1", url.clone(), out_dir.clone(), "archive.bin");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let paused_err = rt
        .block_on(execute_ftp_download(
            cfg1,
            SharedRateLimiter::new(0),
            cancel_flag,
            move |p| {
                if p.bytes_received >= 4096 && p.active_segments > 0 {
                    cf_prog.store(true, Ordering::Release);
                }
            },
            |_| {},
        ))
        .unwrap_err();
    assert_eq!(paused_err.code, ErrorCode::Cancelled);
    let part_path = out_dir.join("archive.task-resume-1.part");
    let part_len = std::fs::metadata(&part_path).unwrap().len();
    assert!(part_len >= 4096 && part_len < payload_v1.len() as u64);

    // Phase B: resume with matching MDTM/SIZE => REST <part_len>.
    state.lock().unwrap().throttle_chunk_ms = 0;
    let cfg2 = FtpTransferConfig::new("task-resume-1", url.clone(), out_dir.clone(), "archive.bin");
    let res2 = rt
        .block_on(execute_ftp_download(
            cfg2,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| {},
        ))
        .unwrap();
    assert_eq!(res2.resumed_from_bytes, part_len);
    assert_eq!(res2.sha256, sha256_hex(&payload_v1));
    assert_eq!(
        state.lock().unwrap().rest_offsets_seen,
        vec![part_len],
        "FTP server should receive exact REST offset matching .part"
    );

    // Phase C: pause again to create stale .part, then change MDTM & payload => stale .part must reset to 0.
    state.lock().unwrap().throttle_chunk_ms = 20;
    let cancel_flag2 = Arc::new(AtomicBool::new(false));
    let cf2 = Arc::clone(&cancel_flag2);
    let cfg3 = FtpTransferConfig::new("task-stale-2", url.clone(), out_dir.clone(), "archive2.bin");
    let err3 = rt
        .block_on(execute_ftp_download(
            cfg3,
            SharedRateLimiter::new(0),
            cancel_flag2,
            move |p| {
                if p.bytes_received >= 4096 && p.active_segments > 0 {
                    cf2.store(true, Ordering::Release);
                }
            },
            |_| {},
        ))
        .unwrap_err();
    assert_eq!(err3.code, ErrorCode::Cancelled);

    let payload_v2: Vec<u8> = (0..12_000).map(|i| ((i * 7 + 9) % 241) as u8).collect();
    {
        let mut g = state.lock().unwrap();
        g.payload = payload_v2.clone();
        g.mdtm = "20261217099999".to_string();
        g.throttle_chunk_ms = 0;
        g.rest_offsets_seen.clear();
    }
    let dialogue_reset = Arc::new(Mutex::new(Vec::new()));
    let dlg_r = Arc::clone(&dialogue_reset);
    let cfg4 = FtpTransferConfig::new("task-stale-2", url, out_dir, "archive2.bin");
    let res4 = rt
        .block_on(execute_ftp_download(
            cfg4,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            move |rec| dlg_r.lock().unwrap().push(rec),
        ))
        .unwrap();
    assert_eq!(res4.resumed_from_bytes, 0);
    assert_eq!(res4.sha256, sha256_hex(&payload_v2));
    assert_eq!(std::fs::read(&res4.final_path).unwrap(), payload_v2);
    assert!(state.lock().unwrap().rest_offsets_seen.is_empty());
    assert!(
        dialogue_reset
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.event == "ftp_resume_reset")
    );
}

#[test]
fn ftps_explicit_auth_tls_refuses_plaintext_downgrade() {
    let state = Arc::new(Mutex::new(MockFtpState {
        payload: b"secret".to_vec(),
        mdtm: "20261217010203".to_string(),
        expected_user: "alice".to_string(),
        expected_pass: "secret".to_string(),
        commands_seen: Vec::new(),
        rest_offsets_seen: Vec::new(),
        throttle_chunk_ms: 0,
        reject_auth_tls: true,
    }));
    let port = spawn_mock_ftp_server(Arc::clone(&state));
    let out_dir = temp_dir("rustcatch-p5t01-ftps-refuse");

    // Non-990 port triggers Explicit AUTH TLS -> server answers 502 -> client refuses plaintext fallback.
    let cfg = FtpTransferConfig::new(
        "task-ftps-refuse",
        format!("ftps://alice:secret@127.0.0.1:{}/private.zip", port),
        out_dir,
        "private.zip",
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt
        .block_on(execute_ftp_download(
            cfg,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| {},
        ))
        .unwrap_err();

    assert_eq!(err.code, ErrorCode::AuthRequired);
    assert!(err.message.contains("plaintext downgrade refused"));
    let cmds = state.lock().unwrap().commands_seen.clone();
    assert_eq!(cmds, vec!["AUTH TLS"]);
}

#[test]
fn sftp_is_explicitly_rejected_in_ipc_and_ui_and_ftp_routes_correctly() {
    let dir = temp_dir("rustcatch-p5t01-sftp");
    let mut app = RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));

    let (sftp_resp, _) = app.handle_ipc_request(&ipc_req(
        "task.add",
        serde_json::json!({ "url": "sftp://alice@example.com/archive.tar.gz" }),
    ));
    assert!(!sftp_resp.ok);
    assert_eq!(sftp_resp.exit_code, 2);
    assert_eq!(
        sftp_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::InvalidRequest)
    );
    assert!(!app.prepare_add_url("sftp://alice@example.com/archive.tar.gz"));
    assert!(app.dialog_error.as_deref().unwrap_or("").contains("SFTP"));

    let (inspect_resp, _) = app.handle_ipc_request(&ipc_req(
        "media.inspect",
        serde_json::json!({ "url": "ftp://mirror.example.org/pub/disk.iso" }),
    ));
    assert!(inspect_resp.ok);
    assert_eq!(
        inspect_resp.data.unwrap()["routed_engine"],
        serde_json::json!("native_ftp")
    );
}

#[test]
fn http_basic_auth_succeeds_and_redacts_credentials() {
    let payload = b"basic-auth-binary-payload-0123456789".repeat(64);
    let expected_b64 = "YWxpY2U6cEBzcyMx"; // base64("alice:p@ss#1")
    let expected_auth = format!("Basic {}", expected_b64);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload_srv = payload.clone();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Some((method, _path, headers)) = read_http_request(&mut stream) else {
                continue;
            };
            let auth_ok = headers
                .get("authorization")
                .map(|v| v == &expected_auth)
                .unwrap_or(false);
            if !auth_ok {
                write_http_response(
                    &mut stream,
                    "401 Unauthorized",
                    &[("WWW-Authenticate", "Basic realm=\"RustCatch\"")],
                    b"Auth required",
                    method != "HEAD",
                );
            } else {
                write_http_response(
                    &mut stream,
                    "200 OK",
                    &[("Accept-Ranges", "none")],
                    &payload_srv,
                    method != "HEAD",
                );
            }
        }
    });

    let out_dir = temp_dir("rustcatch-p5t01-http-basic");
    let cfg = TransferConfig::new(
        "task-http-basic",
        format!("http://alice:p%40ss%231@127.0.0.1:{}/basic.bin", port),
        out_dir,
        "basic.bin",
    );
    let dialogue = Arc::new(Mutex::new(Vec::new()));
    let dlg = Arc::clone(&dialogue);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let res = rt
        .block_on(execute_http_download(
            cfg,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            move |rec| dlg.lock().unwrap().push(rec),
        ))
        .unwrap();

    assert_eq!(res.sha256, sha256_hex(&payload));
    assert_eq!(std::fs::read(&res.final_path).unwrap(), payload);

    let joined = format!("{:?}", *dialogue.lock().unwrap());
    assert!(!joined.contains("p@ss#1"));
    assert!(!joined.contains(&expected_b64));
}

fn parse_digest_params(header_val: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let rest = header_val.trim().strip_prefix("Digest ").unwrap_or(header_val);
    for part in rest.split(',') {
        if let Some((k, v)) = part.trim().split_once('=') {
            map.insert(
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            );
        }
    }
    map
}

#[test]
fn http_sha256_digest_auth_rfc7616_succeeds() {
    let payload = b"rfc7616-sha256-digest-payload".repeat(128);
    let nonce = "dcd98b7102dd2f0e8b11d0f600bfb0c093";
    let realm = "RustCatch";
    let opaque = "5ccc069c403ebaf9f0171e9517f40e41";

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload_srv = payload.clone();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Some((method, path, headers)) = read_http_request(&mut stream) else {
                continue;
            };
            let challenge = format!(
                "Digest realm=\"{}\", qop=\"auth\", algorithm=SHA-256, nonce=\"{}\", opaque=\"{}\"",
                realm, nonce, opaque
            );
            let verified = headers
                .get("authorization")
                .map(|auth| {
                    let params = parse_digest_params(auth);
                    let user = params.get("username").map(String::as_str).unwrap_or("");
                    let uri = params.get("uri").map(String::as_str).unwrap_or("");
                    let nc = params.get("nc").map(String::as_str).unwrap_or("");
                    let cnonce = params.get("cnonce").map(String::as_str).unwrap_or("");
                    let resp = params.get("response").map(String::as_str).unwrap_or("");
                    let ha1 = sha256_hex(format!("{}:{}:digestPass99", user, realm).as_bytes());
                    let ha2 = sha256_hex(format!("{}:{}", method, path).as_bytes());
                    let expected = sha256_hex(
                        format!("{}:{}:{}:{}:auth:{}", ha1, nonce, nc, cnonce, ha2).as_bytes(),
                    );
                    user == "alice" && uri == path && resp == expected
                })
                .unwrap_or(false);

            if !verified {
                write_http_response(
                    &mut stream,
                    "401 Unauthorized",
                    &[("WWW-Authenticate", &challenge)],
                    b"Digest auth required",
                    method != "HEAD",
                );
            } else {
                write_http_response(
                    &mut stream,
                    "200 OK",
                    &[("Accept-Ranges", "none")],
                    &payload_srv,
                    method != "HEAD",
                );
            }
        }
    });

    let out_dir = temp_dir("rustcatch-p5t01-http-digest");
    let cfg = TransferConfig::new(
        "task-http-digest",
        format!("http://alice:digestPass99@127.0.0.1:{}/digest.bin?v=1", port),
        out_dir,
        "digest.bin",
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let res = rt
        .block_on(execute_http_download(
            cfg,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| {},
        ))
        .unwrap();

    assert_eq!(res.sha256, sha256_hex(&payload));
    assert_eq!(std::fs::read(&res.final_path).unwrap(), payload);
}

#[test]
fn http_cross_origin_redirect_strips_authorization_and_credentials() {
    let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    let auth_seen_on_b = Arc::new(Mutex::new(Vec::<String>::new()));
    let auth_b_srv = Arc::clone(&auth_seen_on_b);
    let payload_b = b"cross-origin-public-body".to_vec();
    let payload_b_srv = payload_b.clone();
    thread::spawn(move || {
        for mut stream in listener_b.incoming().flatten() {
            let Some((method, _path, headers)) = read_http_request(&mut stream) else {
                continue;
            };
            if let Some(auth) = headers.get("authorization") {
                auth_b_srv.lock().unwrap().push(auth.clone());
            }
            write_http_response(
                &mut stream,
                "200 OK",
                &[("Accept-Ranges", "none")],
                &payload_b_srv,
                method != "HEAD",
            );
        }
    });

    let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let redirect_target = format!("http://127.0.0.1:{}/target.bin", port_b);
    thread::spawn(move || {
        for mut stream in listener_a.incoming().flatten() {
            let Some((method, _path, _headers)) = read_http_request(&mut stream) else {
                continue;
            };
            write_http_response(
                &mut stream,
                "302 Found",
                &[("Location", &redirect_target)],
                b"",
                method != "HEAD",
            );
        }
    });

    let out_dir = temp_dir("rustcatch-p5t01-cross-origin");
    let mut cfg = TransferConfig::new(
        "task-cross-origin",
        format!("http://alice:crossSecret@127.0.0.1:{}/start.bin", port_a),
        out_dir,
        "target.bin",
    );
    cfg.extra_headers.insert(
        "Authorization".to_string(),
        "Bearer SHOULD_NEVER_REACH_ORIGIN_B".to_string(),
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let res = rt
        .block_on(execute_http_download(
            cfg,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| {},
        ))
        .unwrap();

    assert_eq!(res.sha256, sha256_hex(&payload_b));
    assert!(
        auth_seen_on_b.lock().unwrap().is_empty(),
        "Cross-origin server B must NEVER receive Authorization headers"
    );
}

#[test]
fn http_negotiate_only_returns_auth_required() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Some((method, _path, _headers)) = read_http_request(&mut stream) else {
                continue;
            };
            write_http_response(
                &mut stream,
                "401 Unauthorized",
                &[("WWW-Authenticate", "Negotiate")],
                b"SPNEGO required",
                method != "HEAD",
            );
        }
    });

    let out_dir = temp_dir("rustcatch-p5t01-negotiate");
    let cfg = TransferConfig::new(
        "task-neg",
        format!("http://alice:pass@127.0.0.1:{}/corp.bin", port),
        out_dir,
        "corp.bin",
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt
        .block_on(execute_http_download(
            cfg,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| {},
        ))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRequired);
}
