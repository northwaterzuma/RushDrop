use mdm_engine::{SharedRateLimiter, TransferConfig, execute_http_download};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn temp_dir(prefix: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn p7_05_lockfree_rate_limiter_and_buffered_multi_segment_integrity() {
    // 1. Lock-free unlimited fast-path correctness
    let limiter = SharedRateLimiter::new(0);
    for _ in 0..10_000 {
        let (g, w) = limiter.acquire(16_384);
        assert_eq!(g, 16_384);
        assert_eq!(w, 0);
    }
    assert_eq!(limiter.total_consumed(), 10_000 * 16_384);
    assert_eq!(limiter.limit_bps(), 0);

    // 2. Multi-segment 2 MiB transfer with 1 MiB coalesced positioned writes & SHA-256 verification
    let payload: Arc<Vec<u8>> = Arc::new((0..(2 * 1024 * 1024)).map(|i| ((i * 31 + 11) % 251) as u8).collect());
    let expected_sha = hex::encode(Sha256::digest(&*payload));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_payload = Arc::clone(&payload);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = Arc::clone(&server_payload);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n) = sock.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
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
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"p705-etag\"\r\nConnection: keep-alive\r\n\r\n",
                            end - start + 1,
                            start,
                            end,
                            total
                        );
                        if sock.write_all(hdr.as_bytes()).await.is_err() {
                            break;
                        }
                        if !is_head && sock.write_all(&p[start..=end]).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"p705-etag\"\r\nConnection: keep-alive\r\n\r\n",
                        total
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                        break;
                    }
                    if !is_head && sock.write_all(&p).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let dir = temp_dir("p705-multi");
    let mut cfg = TransferConfig::new(
        "p705-task",
        format!("http://127.0.0.1:{}/payload.bin", addr.port()),
        dir.clone(),
        "payload.bin",
    );
    cfg.max_connections = 4;
    cfg.min_block_bytes = 256 * 1024;
    cfg.expected_sha256 = Some(expected_sha.clone());

    let t0 = Instant::now();
    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .expect("multi-segment transfer must succeed");
    let elapsed_ms = t0.elapsed().as_millis();

    assert!(res.used_multi_segment, "expected multi-segment execution");
    assert_eq!(res.sha256, expected_sha);
    assert_eq!(res.bytes_received, payload.len() as u64);
    assert_eq!(std::fs::read(&res.final_path).unwrap(), *payload);
    println!("P7_05_MULTI_2MB_MS={} sha256={}", elapsed_ms, res.sha256);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn p7_05_concurrent_small_file_pipeline_speedup() {
    let file_bytes: Arc<Vec<u8>> = Arc::new((0..4096).map(|i| (i % 251) as u8).collect());
    let expected_sha = hex::encode(Sha256::digest(&*file_bytes));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_bytes = Arc::clone(&file_bytes);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = Arc::clone(&srv_bytes);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let Ok(n) = sock.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    // Simulate 15ms RTT per request
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let is_head = req.lines().next().unwrap_or("").starts_with("HEAD ");
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"small\"\r\nConnection: keep-alive\r\n\r\n",
                        p.len()
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                        break;
                    }
                    if !is_head && sock.write_all(&p).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let dir = temp_dir("p705-concurrent");
    let t0 = Instant::now();
    let sem = Arc::new(tokio::sync::Semaphore::new(8));
    let mut js = tokio::task::JoinSet::new();
    for i in 0..24usize {
        let permit = sem.clone().acquire_owned().await.unwrap();
        let d = dir.clone();
        let url = format!("http://127.0.0.1:{}/f{}.bin", addr.port(), i);
        let sha = expected_sha.clone();
        js.spawn(async move {
            let _permit = permit;
            let mut cfg = TransferConfig::new(format!("s-{}", i), url, d, format!("f{}.bin", i));
            cfg.max_connections = 1;
            cfg.expected_sha256 = Some(sha);
            execute_http_download(
                cfg,
                SharedRateLimiter::new(0),
                Arc::new(AtomicBool::new(false)),
                |_| {},
                |_| {},
            )
            .await
        });
    }
    let mut ok_count = 0usize;
    while let Some(res) = js.join_next().await {
        let tr = res.unwrap().expect("small file download");
        assert_eq!(tr.sha256, expected_sha);
        ok_count += 1;
    }
    let elapsed_ms = t0.elapsed().as_millis();
    assert_eq!(ok_count, 24);
    // 24 files * 2 RTT * 15ms = ~720ms sequential; with 8x concurrency + keep-alive pool it finishes in ~120-250ms.
    println!("P7_05_24_SMALL_FILES_8X_MS={}", elapsed_ms);
    assert!(
        elapsed_ms < 550,
        "Expected concurrent small-file pipeline < 550ms, got {}ms",
        elapsed_ms
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn opt_in_sha256_skips_rehash_and_periodic_checkpoint_stays_monotonic() {
    let payload: Arc<Vec<u8>> =
        Arc::new((0..(1024 * 1024)).map(|i| ((i * 17 + 3) % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_payload = Arc::clone(&payload);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = Arc::clone(&srv_payload);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n) = sock.read(&mut buf).await else {
                        break;
                    };
                    if n == 0 {
                        break;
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
                    if let Some(r) =
                        range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string))
                        && let Some((s, e)) = r.split_once('-')
                    {
                        let start = s.parse::<usize>().unwrap_or(0);
                        let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"nohash-etag\"\r\nConnection: keep-alive\r\n\r\n",
                            end - start + 1,
                            start,
                            end,
                            total
                        );
                        if sock.write_all(hdr.as_bytes()).await.is_err() {
                            break;
                        }
                        if !is_head && sock.write_all(&p[start..=end]).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"nohash-etag\"\r\nConnection: keep-alive\r\n\r\n",
                        total
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                        break;
                    }
                    if !is_head && sock.write_all(&p).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let dir = temp_dir("p705-nohash");
    let mut cfg = TransferConfig::new(
        "p705-nohash-task",
        format!("http://127.0.0.1:{}/nohash.bin", addr.port()),
        dir.clone(),
        "nohash.bin",
    );
    cfg.max_connections = 4;
    cfg.min_block_bytes = 256 * 1024;
    cfg.compute_sha256 = false;

    let res = execute_http_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .await
    .expect("download with compute_sha256=false must succeed");

    assert!(res.sha256.is_empty(), "expected skipped sha256 when opt-out");
    assert_eq!(res.bytes_received, payload.len() as u64);
    assert_eq!(std::fs::read(&res.final_path).unwrap(), *payload);

    // Periodic checkpoint monotonicity without syncing .part
    let state_path = dir.join("periodic.rcstate");
    let ckpt_v2 = mdm_engine::TransferCheckpoint {
        schema_version: mdm_ipc::CURRENT_SCHEMA_VERSION,
        task_id: "t-p".to_string(),
        checkpoint_generation: 2,
        source_validator: mdm_engine::SourceValidator::from_headers(
            Some("\"etag\""),
            None,
            Some(1024),
            None,
        ),
        total_bytes: Some(1024),
        part_path: dir.join("missing.part").to_string_lossy().to_string(),
        final_path: dir.join("final.bin").to_string_lossy().to_string(),
        synced_intervals: vec![mdm_engine::ByteInterval { start: 0, end: 512 }],
        expected_sha256: None,
    };
    let mut ckpt_v1 = ckpt_v2.clone();
    ckpt_v1.checkpoint_generation = 1;
    assert!(ckpt_v2.save_periodic_if_newer(&state_path).unwrap());
    assert!(!ckpt_v1.save_periodic_if_newer(&state_path).unwrap());

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
