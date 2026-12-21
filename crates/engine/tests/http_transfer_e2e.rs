use mdm_engine::{
    HttpDialogueRecord, SharedRateLimiter, TransferConfig, execute_http_download,
};
use mdm_ipc::ErrorCode;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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

fn deterministic_payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + 17) % 251) as u8).collect()
}

struct MockHttpServer {
    base_url: String,
    etag: Arc<Mutex<String>>,
    bytes_served: Arc<AtomicUsize>,
    epoch: Arc<AtomicUsize>,
    _shutdown: Arc<AtomicBool>,
}

impl MockHttpServer {
    fn reset_bytes_served(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.bytes_served.store(0, Ordering::Release);
    }

    async fn start(
        payload: Vec<u8>,
        initial_etag: &str,
        support_range: bool,
        chunk_size: usize,
        chunk_delay_ms: u64,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = Arc::new(payload);
        let etag = Arc::new(Mutex::new(initial_etag.to_string()));
        let bytes_served = Arc::new(AtomicUsize::new(0));
        let epoch = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        let srv_payload = Arc::clone(&payload);
        let srv_etag = Arc::clone(&etag);
        let srv_bytes = Arc::clone(&bytes_served);
        let srv_epoch = Arc::clone(&epoch);
        let srv_stop = Arc::clone(&shutdown);

        tokio::spawn(async move {
            loop {
                if srv_stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = Arc::clone(&srv_payload);
                let et = Arc::clone(&srv_etag);
                let sb = Arc::clone(&srv_bytes);
                let ep = Arc::clone(&srv_epoch);
                let conn_epoch = srv_epoch.load(Ordering::Acquire);

                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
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
                    let req_str = String::from_utf8_lossy(&buf);
                    let first_line = req_str.lines().next().unwrap_or("");
                    let is_head = first_line.starts_with("HEAD ");
                    let range_hdr = req_str.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("range") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    });
                    let cur_etag = et.lock().unwrap().clone();
                    let total = p.len();

                    if support_range {
                        if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string)) {
                            if let Some((s_str, e_str)) = r.split_once('-') {
                                let start = s_str.parse::<usize>().unwrap_or(0);
                                let end = e_str
                                    .parse::<usize>()
                                    .unwrap_or(total.saturating_sub(1))
                                    .min(total.saturating_sub(1));
                                if start <= end && start < total {
                                    let len = end - start + 1;
                                    let hdr = format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: {}\r\nConnection: close\r\n\r\n",
                                        len, start, end, total, cur_etag
                                    );
                                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                                        return;
                                    }
                                    if !is_head {
                                        let slice = &p[start..=end];
                                        for chunk in slice.chunks(chunk_size.max(1)) {
                                            if chunk_delay_ms > 0 {
                                                tokio::time::sleep(Duration::from_millis(chunk_delay_ms)).await;
                                            }
                                            if sock.write_all(chunk).await.is_err() {
                                                return;
                                            }
                                            if ep.load(Ordering::Acquire) == conn_epoch {
                                                sb.fetch_add(chunk.len(), Ordering::Relaxed);
                                            }
                                        }
                                    }
                                    let _ = sock.shutdown().await;
                                    return;
                                }
                            }
                        }
                    }

                    let accept_ranges = if support_range { "bytes" } else { "none" };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: {}\r\nETag: {}\r\nConnection: close\r\n\r\n",
                        total, accept_ranges, cur_etag
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                        return;
                    }
                    if !is_head {
                        for chunk in p.chunks(chunk_size.max(1)) {
                            if chunk_delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(chunk_delay_ms)).await;
                            }
                            if sock.write_all(chunk).await.is_err() {
                                return;
                            }
                            if ep.load(Ordering::Acquire) == conn_epoch {
                                sb.fetch_add(chunk.len(), Ordering::Relaxed);
                            }
                        }
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            etag,
            bytes_served,
            epoch,
            _shutdown: shutdown,
        }
    }
}

#[tokio::test]
async fn test_native_http_multi_segment_download_matches_sha256_and_beats_single_stream() {
    let payload = deterministic_payload(512 * 1024);
    let expected_sha = hex::encode(Sha256::digest(&payload));
    // 64 KiB chunks with 25ms server throttle per chunk: 1 stream ~200ms, 4 streams ~50-80ms
    let srv = MockHttpServer::start(payload, "\"v1-strong\"", true, 64 * 1024, 25).await;
    let dir = temp_dir("rustcatch-e2e-multi");

    // 1) Single-stream baseline
    let mut cfg_single = TransferConfig::new(
        "task-single",
        format!("{}/sample.bin", srv.base_url),
        dir.clone(),
        "single.bin",
    );
    cfg_single.max_connections = 1;
    cfg_single.min_block_bytes = 64 * 1024;
    let t0 = Instant::now();
    let res_single = execute_http_download(
        cfg_single,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .unwrap();
    let single_ms = t0.elapsed().as_millis();
    assert_eq!(res_single.sha256, expected_sha);

    // 2) 4-segment multi-connection run
    let dialogue_events = Arc::new(Mutex::new(Vec::<HttpDialogueRecord>::new()));
    let dlg_cap = Arc::clone(&dialogue_events);
    let mut cfg_multi = TransferConfig::new(
        "task-multi",
        format!("{}/sample.bin", srv.base_url),
        dir.clone(),
        "multi.bin",
    );
    cfg_multi.max_connections = 4;
    cfg_multi.min_block_bytes = 64 * 1024;

    let t1 = Instant::now();
    let res_multi = execute_http_download(
        cfg_multi,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        move |rec| dlg_cap.lock().unwrap().push(rec),
    )
    .await
    .unwrap();
    let multi_ms = t1.elapsed().as_millis();

    assert_eq!(res_multi.sha256, expected_sha);
    assert!(res_multi.used_multi_segment);
    assert!(
        multi_ms < single_ms,
        "4-segment download ({} ms) should be faster than single-stream ({} ms)",
        multi_ms,
        single_ms
    );

    let evts = dialogue_events.lock().unwrap();
    assert!(evts.iter().any(|e| e.event == "http_request"));
    assert!(evts.iter().any(|e| e.event == "http_response" && e.status_code == Some(206)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_native_http_pause_and_resume_preserves_bytes_without_redownload() {
    let payload = deterministic_payload(512 * 1024);
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let srv = MockHttpServer::start(payload, "\"resume-v1\"", true, 32 * 1024, 30).await;
    let dir = temp_dir("rustcatch-e2e-resume");

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let mut cfg = TransferConfig::new(
        "task-resume",
        format!("{}/big.bin", srv.base_url),
        dir.clone(),
        "big.bin",
    );
    cfg.max_connections = 2;
    cfg.min_block_bytes = 64 * 1024;

    let err = execute_http_download(
        cfg.clone(),
        SharedRateLimiter::new(0),
        cancel,
        move |p| {
            if p.bytes_received >= 64 * 1024 {
                cancel_trigger.store(true, Ordering::Release);
            }
        },
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(dir.join("big.task-resume.part").exists());
    assert!(dir.join("big.task-resume.rcstate").exists());

    // Reset served byte counter and resume from checkpoint
    srv.reset_bytes_served();
    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .unwrap();
    let served_on_resume = srv.bytes_served.load(Ordering::Relaxed);
    assert_eq!(res.sha256, expected_sha);
    assert!(
        res.resumed_from_bytes >= 64 * 1024,
        "expected resumed_from_bytes >= 64 KiB, got {}",
        res.resumed_from_bytes
    );
    assert!(
        served_on_resume <= 512 * 1024 - 64 * 1024,
        "resume redownloaded already synced bytes: served={}",
        served_on_resume
    );
    assert!(!dir.join("big.task-resume.rcstate").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_native_http_refuses_splice_when_etag_changes() {
    let payload = deterministic_payload(256 * 1024);
    let srv = MockHttpServer::start(payload, "\"etag-v1\"", true, 32 * 1024, 30).await;
    let dir = temp_dir("rustcatch-e2e-etag");

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let mut cfg = TransferConfig::new(
        "task-etag",
        format!("{}/pkg.bin", srv.base_url),
        dir.clone(),
        "pkg.bin",
    );
    cfg.max_connections = 2;
    cfg.min_block_bytes = 64 * 1024;

    let err = execute_http_download(
        cfg.clone(),
        SharedRateLimiter::new(0),
        cancel,
        move |p| {
            if p.bytes_received >= 32 * 1024 {
                cancel_trigger.store(true, Ordering::Release);
            }
        },
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);

    // Remote file mutates its ETag before resume
    *srv.etag.lock().unwrap() = "\"etag-v2\"".to_string();
    let dialogue_events = Arc::new(Mutex::new(Vec::<HttpDialogueRecord>::new()));
    let dlg_cap = Arc::clone(&dialogue_events);

    let err2 = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        move |rec| dlg_cap.lock().unwrap().push(rec),
    )
    .await
    .unwrap_err();

    assert_eq!(err2.code, ErrorCode::ResourceChanged);
    assert!(dialogue_events
        .lock()
        .unwrap()
        .iter()
        .any(|e| e.event == "range_reject"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_native_http_single_stream_fallback_when_range_unsupported() {
    let payload = deterministic_payload(96 * 1024);
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let srv = MockHttpServer::start(payload, "\"no-range\"", false, 32 * 1024, 0).await;
    let dir = temp_dir("rustcatch-e2e-norange");

    let cfg = TransferConfig::new(
        "task-norange",
        format!("{}/stream.bin", srv.base_url),
        dir.clone(),
        "stream.bin",
    );
    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(res.sha256, expected_sha);
    assert!(!res.used_multi_segment);
    assert!(res.final_path.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_native_http_collision_policy_rename_never_overwrites_existing_file() {
    let payload = deterministic_payload(64 * 1024);
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let srv = MockHttpServer::start(payload, "\"col-v1\"", true, 32 * 1024, 0).await;
    let dir = temp_dir("rustcatch-e2e-collision");

    let existing = dir.join("sample.bin");
    std::fs::write(&existing, b"precious-user-file-do-not-overwrite").unwrap();

    let cfg = TransferConfig::new(
        "task-col",
        format!("{}/sample.bin", srv.base_url),
        dir.clone(),
        "sample.bin",
    );
    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(res.sha256, expected_sha);
    assert_eq!(res.final_path, dir.join("sample (1).bin"));
    assert_eq!(
        std::fs::read(&existing).unwrap(),
        b"precious-user-file-do-not-overwrite"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
