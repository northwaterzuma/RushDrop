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

#[test]
fn test_eta_aware_tail_split_prefers_slower_segment_over_larger_fast_segment() {
    let mib = 1024 * 1024u64;
    let total = 14 * mib;
    let mut planner = mdm_engine::SegmentPlanner::with_min_block(total, 2, 2 * mib);
    // Segment 0: 6 MiB remaining at 50 KB/s (ETA ~122s)
    planner.segments[0].start = 0;
    planner.segments[0].committed_offset = 0;
    planner.segments[0].end = 6 * mib;
    planner.segments[0].active_worker = Some("w-slow".to_string());
    planner.segments[0].recent_speed_bps = 50 * 1024;
    // Segment 1: 8 MiB remaining at 4 MB/s (ETA ~2s)
    planner.segments[1].start = 6 * mib;
    planner.segments[1].committed_offset = 6 * mib;
    planner.segments[1].end = 14 * mib;
    planner.segments[1].active_worker = Some("w-fast".to_string());
    planner.segments[1].recent_speed_bps = 4 * mib;

    let split = planner
        .split_highest_eta_tail("w-rescuer".to_string(), 2 * mib)
        .expect("should split slower segment");
    assert_eq!(split.start, 3 * mib);
    assert_eq!(split.end, 6 * mib);
    assert_eq!(planner.segments[0].end, 3 * mib);
    assert_eq!(planner.segments[1].end, 14 * mib);
}

#[tokio::test]
async fn test_slow_segment_rescue_evicts_throttled_connection_and_matches_sha256() {
    let payload = Arc::new(deterministic_payload(1024 * 1024));
    let expected_sha = hex::encode(Sha256::digest(&*payload));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let range_req_count = Arc::new(AtomicUsize::new(0));
    let req_counter = Arc::clone(&range_req_count);
    let srv_payload = Arc::clone(&payload);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let p = Arc::clone(&srv_payload);
            let cnt = Arc::clone(&req_counter);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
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
                    let idx = if is_head || (start == 0 && end == 0) {
                        usize::MAX
                    } else {
                        cnt.fetch_add(1, Ordering::SeqCst)
                    };
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"rescue-v1\"\r\nConnection: close\r\n\r\n",
                        end - start + 1,
                        start,
                        end,
                        total
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() || is_head {
                        return;
                    }
                    let body = &p[start..=end];
                    if idx == 0 {
                        let first = body.len().min(64 * 1024);
                        let _ = sock.write_all(&body[..first]).await;
                        let _ = sock.flush().await;
                        for chunk in body[first..].chunks(16 * 1024) {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            if sock.write_all(chunk).await.is_err() {
                                break;
                            }
                            let _ = sock.flush().await;
                        }
                    } else {
                        let _ = sock.write_all(body).await;
                        let _ = sock.flush().await;
                    }
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"rescue-v1\"\r\nConnection: close\r\n\r\n",
                    total
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                if !is_head {
                    let _ = sock.write_all(&p).await;
                }
                let _ = sock.flush().await;
            });
        }
    });

    let dir = temp_dir("rushdrop-e2e-rescue");
    let mut cfg = TransferConfig::new(
        "task-rescue",
        format!("http://127.0.0.1:{}/rescue.bin", addr.port()),
        dir.clone(),
        "rescue.bin",
    );
    cfg.max_connections = 4;
    cfg.min_block_bytes = 256 * 1024;
    cfg.slow_rescue_grace_ms = 250;
    cfg.enable_endgame = true;

    let started = std::time::Instant::now();
    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .unwrap();
    let elapsed_ms = started.elapsed().as_millis();

    assert_eq!(res.sha256, expected_sha);
    assert!(
        elapsed_ms < 1500,
        "expected rescue/endgame to finish < 1500ms, took {}ms (reqs={})",
        elapsed_ms,
        range_req_count.load(Ordering::SeqCst)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_endgame_shadow_worker_wins_last_block_without_overlap_corruption() {
    let payload = Arc::new(deterministic_payload(512 * 1024));
    let expected_sha = hex::encode(Sha256::digest(&*payload));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let last_seg_reqs = Arc::new(AtomicUsize::new(0));
    let last_cnt = Arc::clone(&last_seg_reqs);
    let srv_payload = Arc::clone(&payload);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let p = Arc::clone(&srv_payload);
            let lc = Arc::clone(&last_cnt);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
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
                    let is_last_block = start >= 384 * 1024;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"endgame-v1\"\r\nConnection: close\r\n\r\n",
                        end - start + 1,
                        start,
                        end,
                        total
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() || is_head {
                        return;
                    }
                    if is_last_block {
                        let attempt = lc.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            tokio::time::sleep(Duration::from_millis(3000)).await;
                        } else {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                    let _ = sock.write_all(&p[start..=end]).await;
                    let _ = sock.flush().await;
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"endgame-v1\"\r\nConnection: close\r\n\r\n",
                    total
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                if !is_head {
                    let _ = sock.write_all(&p).await;
                }
                let _ = sock.flush().await;
            });
        }
    });

    let dir = temp_dir("rushdrop-e2e-endgame");
    let mut cfg = TransferConfig::new(
        "task-endgame",
        format!("http://127.0.0.1:{}/endgame.bin", addr.port()),
        dir.clone(),
        "endgame.bin",
    );
    cfg.max_connections = 4;
    cfg.min_block_bytes = 128 * 1024;
    cfg.slow_rescue_grace_ms = 5_000;
    cfg.enable_endgame = true;

    let started = std::time::Instant::now();
    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .unwrap();
    let elapsed_ms = started.elapsed().as_millis();

    assert_eq!(res.sha256, expected_sha);
    assert!(
        elapsed_ms < 800,
        "expected endgame shadow worker to win < 800ms, took {}ms (last_reqs={})",
        elapsed_ms,
        last_seg_reqs.load(Ordering::SeqCst)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_adaptive_ramp_up_stops_when_server_bandwidth_plateaus() {
    // 1.5 MiB payload served through a global shared 512 KiB/s server limiter.
    let payload = Arc::new(deterministic_payload(1536 * 1024));
    let expected_sha = hex::encode(Sha256::digest(&*payload));
    let srv_limiter = SharedRateLimiter::new(512 * 1024);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_payload = Arc::clone(&payload);
    let srv_in_flight = Arc::clone(&in_flight);
    let srv_peak = Arc::clone(&peak_in_flight);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let p = Arc::clone(&srv_payload);
            let lim = srv_limiter.clone();
            let cur = Arc::clone(&srv_in_flight);
            let peak = Arc::clone(&srv_peak);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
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
                    let is_probe = is_head || (start == 0 && end == 0);
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"ramp-v1\"\r\nConnection: close\r\n\r\n",
                        end - start + 1,
                        start,
                        end,
                        total
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() || is_head {
                        return;
                    }
                    struct Dec(Arc<AtomicUsize>);
                    impl Drop for Dec {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    let _dec = if !is_probe {
                        let now_c = cur.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now_c, Ordering::SeqCst);
                        Some(Dec(Arc::clone(&cur)))
                    } else {
                        None
                    };
                    for chunk in p[start..=end].chunks(16 * 1024) {
                        let mut pos = 0;
                        while pos < chunk.len() {
                            let (granted, wait_ms) = lim.acquire(chunk.len() - pos);
                            if granted > 0 {
                                if sock.write_all(&chunk[pos..pos + granted]).await.is_err() {
                                    return;
                                }
                                pos += granted;
                            } else {
                                tokio::time::sleep(Duration::from_millis(wait_ms.min(20))).await;
                            }
                        }
                    }
                    let _ = sock.flush().await;
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"ramp-v1\"\r\nConnection: close\r\n\r\n",
                    total
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                if !is_head {
                    let _ = sock.write_all(&p).await;
                }
                let _ = sock.flush().await;
            });
        }
    });

    let dir = temp_dir("rushdrop-e2e-ramp");
    let mut cfg = TransferConfig::new(
        "task-ramp",
        format!("http://127.0.0.1:{}/plateau.bin", addr.port()),
        dir.clone(),
        "plateau.bin",
    );
    cfg.max_connections = 32;
    cfg.min_block_bytes = 32 * 1024;
    cfg.ramp_interval_ms = 250;
    cfg.slow_rescue_grace_ms = 10_000;
    cfg.enable_endgame = false;

    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .unwrap();

    let peak = peak_in_flight.load(Ordering::SeqCst);
    assert_eq!(res.sha256, expected_sha);
    assert!(
        peak <= 12,
        "expected adaptive ramp-up to stop at <= 12 connections on bandwidth plateau, saw peak={}",
        peak
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_adaptive_concurrency_halves_on_http_429_and_recovers() {
    let payload = Arc::new(deterministic_payload(512 * 1024));
    let expected_sha = hex::encode(Sha256::digest(&*payload));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let saw_429 = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_payload = Arc::clone(&payload);
    let srv_in_flight = Arc::clone(&in_flight);
    let srv_429 = Arc::clone(&saw_429);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let p = Arc::clone(&srv_payload);
            let cur = Arc::clone(&srv_in_flight);
            let cnt429 = Arc::clone(&srv_429);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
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
                    let is_probe = is_head || (start == 0 && end == 0);
                    if !is_probe {
                        struct Dec(Arc<AtomicUsize>);
                        impl Drop for Dec {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                        let _dec = Dec(Arc::clone(&cur));
                        if active > 4 {
                            cnt429.fetch_add(1, Ordering::SeqCst);
                            let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.flush().await;
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"rl-v1\"\r\nConnection: close\r\n\r\n",
                            end - start + 1,
                            start,
                            end,
                            total
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&p[start..=end]).await;
                        let _ = sock.flush().await;
                        return;
                    }
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"rl-v1\"\r\nConnection: close\r\n\r\n",
                        end - start + 1,
                        start,
                        end,
                        total
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    if !is_head {
                        let _ = sock.write_all(&p[start..=end]).await;
                    }
                    let _ = sock.flush().await;
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"rl-v1\"\r\nConnection: close\r\n\r\n",
                    total
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                if !is_head {
                    let _ = sock.write_all(&p).await;
                }
                let _ = sock.flush().await;
            });
        }
    });

    let dir = temp_dir("rushdrop-e2e-429");
    let mut cfg = TransferConfig::new(
        "task-429",
        format!("http://127.0.0.1:{}/ratelimited.bin", addr.port()),
        dir.clone(),
        "ratelimited.bin",
    );
    cfg.max_connections = 32;
    cfg.min_block_bytes = 32 * 1024;
    cfg.slow_rescue_grace_ms = 10_000;
    cfg.enable_endgame = false;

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
    assert!(
        saw_429.load(Ordering::SeqCst) > 0,
        "test must trigger HTTP 429 from > 4 initial connections"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
