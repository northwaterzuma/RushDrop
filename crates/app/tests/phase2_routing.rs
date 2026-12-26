use mdm_app::{
    DownloadEngineMode, SiteLogConfig, SiteLogStore, StartRequest, WorkerEvent,
    select_download_engine, spawn_worker_with_config,
};
use mdm_tools::parse_ytdlp_progress_line;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_all_files_text(dir: &Path) -> String {
    let mut out = String::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.push_str(&read_all_files_text(&p));
            } else if let Ok(text) = std::fs::read_to_string(&p) {
                out.push_str(&text);
                out.push('\n');
            }
        }
    }
    out
}

fn spawn_test_http_server(payload: Vec<u8>) -> String {
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            addr_tx.send(format!("http://127.0.0.1:{}", addr.port())).unwrap();
            let payload = Arc::new(payload);

            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = Arc::clone(&payload);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(1024);
                    let mut tmp = [0u8; 512];
                    loop {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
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
                    if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string)) {
                        if let Some((s, e)) = r.split_once('-') {
                            let start = s.parse::<usize>().unwrap_or(0);
                            let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"p2-test\"\r\nConnection: close\r\n\r\n",
                                end - start + 1, start, end, total
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            if !is_head {
                                let _ = sock.write_all(&p[start..=end]).await;
                            }
                            let _ = sock.shutdown().await;
                            return;
                        }
                    }
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"p2-test\"\r\nConnection: close\r\n\r\n",
                        total
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    if !is_head {
                        let _ = sock.write_all(&p).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
    });
    addr_rx.recv_timeout(Duration::from_secs(3)).unwrap()
}

#[test]
fn test_dual_engine_routing_rules() {
    assert_eq!(
        select_download_engine("https://youtu.be/SampleVid01", None, DownloadEngineMode::Auto),
        "ytdlp"
    );
    assert_eq!(
        select_download_engine("https://cdn.example.com/live/master.m3u8", None, DownloadEngineMode::Auto),
        "ytdlp"
    );
    assert_eq!(
        select_download_engine("https://cdn.example.com/archive.zip", None, DownloadEngineMode::Auto),
        "native_http"
    );
    assert_eq!(
        select_download_engine("https://youtu.be/SampleVid01", None, DownloadEngineMode::NativeHttp),
        "native_http"
    );
}

#[test]
fn test_runner_routes_direct_http_to_native_engine_and_logs_redacted_dialogue() {
    let payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let base_url = spawn_test_http_server(payload);

    let root = temp_dir("rustcatch-p2-routing");
    let out_dir = root.join("downloads");
    let log_dir = root.join("logs");
    let log_store = Arc::new(SiteLogStore::new(SiteLogConfig {
        root_dir: log_dir.clone(),
        ..Default::default()
    }));

    let (handle, events) = spawn_worker_with_config(Arc::clone(&log_store), 2);
    handle.start(StartRequest {
        task_id: "task-p2-1".to_string(),
        attempt_id: "att-p2-1".to_string(),
        page_url: format!("{}/asset.bin?sig=SECRET_P2&token=TOK_P2&id=99", base_url),
        file_name_hint: "asset.bin".to_string(),
        output_dir: Some(out_dir.to_string_lossy().to_string()),
        media_intent: None,
        engine_mode: DownloadEngineMode::Auto,
        max_connections: 4,
        network_mode: "system".to_string(),
        proxy_url: None,
        ytdlp_cookies_file: None,
        ytdlp_cookies_from_browser: None,
        referer: None,
        audio_url: None,
        hf_source: None,
        hf_sub_files: Vec::new(),
        hf_token: None,
    });

    let mut completed_path = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(evt) = events.recv_timeout(Duration::from_millis(200)) {
            match evt {
                WorkerEvent::Completed { final_path, .. } => {
                    completed_path = final_path;
                    break;
                }
                WorkerEvent::Failed { error, .. } => {
                    panic!("native HTTP worker unexpectedly failed: {:?}", error);
                }
                _ => {}
            }
        }
    }

    let final_path = PathBuf::from(completed_path.expect("must complete"));
    assert!(final_path.exists());
    let actual_sha = hex::encode(Sha256::digest(std::fs::read(&final_path).unwrap()));
    assert_eq!(actual_sha, expected_sha);

    let all_logs = read_all_files_text(&log_dir);
    assert!(all_logs.contains("http_request"));
    assert!(all_logs.contains("http_response"));
    assert!(all_logs.contains("id=99"));
    assert!(all_logs.contains("REDACTED"));
    assert!(!all_logs.contains("SECRET_P2"));
    assert!(!all_logs.contains("TOK_P2"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_runner_executes_multiple_native_downloads_concurrently() {
    let payload: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 199) as u8).collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let base_url = spawn_test_http_server(payload);

    let root = temp_dir("rustcatch-p2-concurrent");
    let out_dir = root.join("downloads");
    let log_dir = root.join("logs");
    let log_store = Arc::new(SiteLogStore::new(SiteLogConfig {
        root_dir: log_dir,
        ..Default::default()
    }));

    let (handle, events) = spawn_worker_with_config(log_store, 2);
    for i in 1..=2 {
        handle.start(StartRequest {
            task_id: format!("task-c-{}", i),
            attempt_id: format!("att-c-{}", i),
            page_url: format!("{}/file_{}.bin", base_url, i),
            file_name_hint: format!("file_{}.bin", i),
            output_dir: Some(out_dir.to_string_lossy().to_string()),
            media_intent: None,
            engine_mode: DownloadEngineMode::Auto,
            max_connections: 2,
            network_mode: "system".to_string(),
            proxy_url: None,
            ytdlp_cookies_file: None,
            ytdlp_cookies_from_browser: None,
            referer: None,
            audio_url: None,
            hf_source: None,
            hf_sub_files: Vec::new(),
            hf_token: None,
        });
    }

    let mut completed = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while completed.len() < 2 && Instant::now() < deadline {
        if let Ok(evt) = events.recv_timeout(Duration::from_millis(200)) {
            match evt {
                WorkerEvent::Completed { final_path, .. } => {
                    completed.push(final_path.unwrap());
                }
                WorkerEvent::Failed { error, .. } => {
                    panic!("concurrent download failed: {:?}", error);
                }
                _ => {}
            }
        }
    }
    assert_eq!(completed.len(), 2);
    for p in completed {
        let sha = hex::encode(Sha256::digest(std::fs::read(p).unwrap()));
        assert_eq!(sha, expected_sha);
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_ipc_task_add_and_prompt_download_preserve_audio_url() {
    let dir = temp_dir("rushdrop-p2-dash-ipc");
    let mut app = mdm_app::RustCatchDesktopApp::new_persistent(dir.clone(), dir.join("logs"));
    app.has_gui_frontend = true;

    let video_url = "https://cdn.example.invalid/obj/group12345678/media-video-avc1";
    let audio_url = "https://cdn.example.invalid/obj/group12345678/media-audio-und-mp4a";

    let add_req = mdm_app::IpcRequest {
        version: 1,
        token: String::new(),
        command: "task.add".to_string(),
        args: serde_json::json!({
            "url": video_url,
            "audio_url": audio_url,
            "filename": "sample_dash.mp4",
            "referer": "https://www.douyin.com/",
            "start_now": false
        }),
    };
    let (add_resp, _) = app.handle_ipc_request(&add_req);
    assert!(add_resp.ok, "task.add failed: {:?}", add_resp.error);
    let data = add_resp.data.unwrap();
    assert_eq!(data["engine"], "native_dash");
    let tid = data["task_id"].as_str().unwrap().to_string();
    let rec = app.coordinator.tasks.get(&tid).unwrap();
    assert_eq!(rec.source_kind, "direct_http");
    assert_eq!(rec.audio_url.as_deref(), Some(audio_url));
    assert_eq!(rec.referer.as_deref(), Some("https://www.douyin.com/"));

    let prompt_req = mdm_app::IpcRequest {
        version: 1,
        token: String::new(),
        command: "ui.prompt_download".to_string(),
        args: serde_json::json!({
            "url": video_url,
            "audio_url": audio_url,
            "filename": "prompt_dash.mp4",
            "referer": "https://www.douyin.com/"
        }),
    };
    let (prompt_resp, _) = app.handle_ipc_request(&prompt_req);
    assert!(prompt_resp.ok, "ui.prompt_download failed: {:?}", prompt_resp.error);
    assert_eq!(app.pending_audio_url.as_deref(), Some(audio_url));
    app.pending_start_now = false;
    assert!(app.confirm_download_info_dialog());
    let prompted_tid = app.last_task_id.clone().unwrap();
    let prompted_rec = app.coordinator.tasks.get(&prompted_tid).unwrap();
    assert_eq!(prompted_rec.source_kind, "direct_http");
    assert_eq!(prompted_rec.audio_url.as_deref(), Some(audio_url));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_native_dash_pair_audio_only_downloads_m4a() {
    let audio_payload: Vec<u8> = (0..(32 * 1024)).map(|i| (i % 211) as u8).collect();
    let expected_sha = hex::encode(Sha256::digest(&audio_payload));
    let base_url = spawn_test_http_server(audio_payload);

    let root = temp_dir("rushdrop-p2-dash-audio-only");
    let out_dir = root.join("downloads");
    let log_dir = root.join("logs");
    let log_store = Arc::new(SiteLogStore::new(SiteLogConfig {
        root_dir: log_dir,
        ..Default::default()
    }));

    let (handle, events) = spawn_worker_with_config(log_store, 1);
    handle.start(StartRequest {
        task_id: "task-dash-audio".to_string(),
        attempt_id: "att-dash-audio".to_string(),
        page_url: format!("{}/media-video-avc1", base_url),
        file_name_hint: "dash_clip.mp4".to_string(),
        output_dir: Some(out_dir.to_string_lossy().to_string()),
        media_intent: Some(mdm_app::build_media_intent_from_selection(None, None, true)),
        engine_mode: DownloadEngineMode::Auto,
        max_connections: 2,
        network_mode: "system".to_string(),
        proxy_url: None,
        ytdlp_cookies_file: None,
        ytdlp_cookies_from_browser: None,
        referer: Some("https://www.douyin.com/".to_string()),
        audio_url: Some(format!("{}/media-audio-und-mp4a", base_url)),
        hf_source: None,
        hf_sub_files: Vec::new(),
        hf_token: None,
    });

    let mut completed_path = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(evt) = events.recv_timeout(Duration::from_millis(200)) {
            match evt {
                WorkerEvent::Completed { final_path, .. } => {
                    completed_path = final_path;
                    break;
                }
                WorkerEvent::Failed { error, .. } => {
                    panic!("dash audio_only worker failed: {:?}", error);
                }
                _ => {}
            }
        }
    }
    let final_path = PathBuf::from(completed_path.expect("must complete"));
    assert_eq!(final_path.extension().and_then(|e| e.to_str()), Some("m4a"));
    let actual_sha = hex::encode(Sha256::digest(std::fs::read(&final_path).unwrap()));
    assert_eq!(actual_sha, expected_sha);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_ytdlp_structured_progress_parser() {
    let parsed = parse_ytdlp_progress_line("RCPROG|1048576|10485760|NA|524288.5").unwrap();
    assert_eq!(parsed.downloaded_bytes, 1_048_576);
    assert_eq!(parsed.total_bytes, Some(10_485_760));
    assert_eq!(parsed.speed_bps, 524_289);

    let est = parse_ytdlp_progress_line("RCPROG|2048|NA|4096|None").unwrap();
    assert_eq!(est.downloaded_bytes, 2048);
    assert_eq!(est.total_bytes, Some(4096));
    assert_eq!(est.speed_bps, 0);

    assert!(parse_ytdlp_progress_line("[download] 10% of 100MiB").is_none());
}
