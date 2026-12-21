use crc32fast::hash as crc32;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use mdm_app::RustCatchDesktopApp;
use mdm_app::control_ipc::IpcRequest;
use mdm_app::runner::WorkerEvent;
use mdm_app::scheduler::trigger_os_shutdown_if_allowed;
use mdm_engine::parse_zip_tail_preview;
use mdm_ipc::ErrorCode;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

struct ZipSpec<'a> {
    name: &'a str,
    data: &'a [u8],
    deflate: bool,
    encrypted: bool,
}

fn build_test_zip(specs: &[ZipSpec<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for spec in specs {
        let local_offset = out.len() as u32;
        let flags: u16 = if spec.encrypted { 0x0001 } else { 0 };
        let (method, compressed) = if spec.deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(spec.data).unwrap();
            (8u16, enc.finish().unwrap())
        } else {
            (0u16, spec.data.to_vec())
        };
        let sum = crc32(spec.data);
        let name_bytes = spec.name.as_bytes();

        // Local file header
        out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&sum.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        // Central directory file header
        cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&flags.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&sum.to_le_bytes());
        cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(spec.data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // EOCD
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
    out.extend_from_slice(&(specs.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn spawn_range_zip_server(archive: Vec<u8>, allow_range: bool) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let archive = Arc::new(archive);
    let sent_bytes = Arc::new(AtomicUsize::new(0));
    let sent_ref = Arc::clone(&sent_bytes);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let data = Arc::clone(&archive);
            let sent = Arc::clone(&sent_ref);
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
                let total = data.len();
                if allow_range {
                    if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string)) {
                        if let Some((s, e)) = r.split_once('-') {
                            let start = s.parse::<usize>().unwrap_or(0);
                            let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                            let slice = &data[start..=end];
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                slice.len(),
                                start,
                                end,
                                total
                            );
                            let _ = sock.write_all(hdr.as_bytes());
                            if !is_head {
                                sent.fetch_add(slice.len(), Ordering::Relaxed);
                                let _ = sock.write_all(slice);
                            }
                            let _ = sock.flush();
                            return;
                        }
                    }
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: {}\r\nConnection: close\r\n\r\n",
                    total,
                    if allow_range { "bytes" } else { "none" }
                );
                let _ = sock.write_all(hdr.as_bytes());
                if !is_head {
                    sent.fetch_add(data.len(), Ordering::Relaxed);
                    let _ = sock.write_all(&data);
                }
                let _ = sock.flush();
            });
        }
    });

    (port, sent_bytes)
}

#[test]
fn remote_zip_range_preview_and_selective_extract_avoid_full_download() {
    let big_filler: Vec<u8> = (0..(512 * 1024)).map(|i| ((i * 31) % 251) as u8).collect();
    let target_text = b"RustCatch selective Range extraction works cleanly without pulling 512 KiB sibling payload!\n";
    let expected_sha = hex::encode(Sha256::digest(target_text));
    let secret_bytes = b"encrypted-stub";

    let zip_bytes = build_test_zip(&[
        ZipSpec {
            name: "big_sibling.bin",
            data: &big_filler,
            deflate: false,
            encrypted: false,
        },
        ZipSpec {
            name: "docs/readme.txt",
            data: target_text,
            deflate: true,
            encrypted: false,
        },
        ZipSpec {
            name: "vault/secret.bin",
            data: secret_bytes,
            deflate: false,
            encrypted: true,
        },
    ]);
    let total_size = zip_bytes.len();
    assert!(total_size > 512 * 1024);

    let (port, sent_bytes) = spawn_range_zip_server(zip_bytes, true);
    let url = format!("http://127.0.0.1:{}/bundle.zip", port);

    let root = temp_dir("rc-p5t03-zip");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let out_dir = root.join("extract");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    let (prev_resp, _) = app.handle_ipc_request(&ipc_req(
        "zip.preview",
        serde_json::json!({
            "url": url,
            "mode": "direct",
            "timeout_ms": 5000
        }),
    ));
    assert!(prev_resp.ok, "zip.preview failed: {:?}", prev_resp);
    let p_data = prev_resp.data.unwrap();
    assert_eq!(p_data["entry_count"].as_u64(), Some(3));
    assert!(
        p_data["bytes_fetched"].as_u64().unwrap() < (total_size as u64) / 2,
        "preview fetched too much: {:?}",
        p_data
    );

    let before_extract = sent_bytes.load(Ordering::Relaxed);
    let (ext_resp, _) = app.handle_ipc_request(&ipc_req(
        "zip.extract",
        serde_json::json!({
            "url": url,
            "entry": "docs/readme.txt",
            "out_dir": out_dir.to_string_lossy(),
            "mode": "direct",
            "timeout_ms": 5000
        }),
    ));
    assert!(ext_resp.ok, "zip.extract failed: {:?}", ext_resp);
    let e_data = ext_resp.data.unwrap();
    assert_eq!(e_data["sha256"].as_str(), Some(expected_sha.as_str()));
    let extracted_file = PathBuf::from(e_data["output_path"].as_str().unwrap());
    assert_eq!(std::fs::read(&extracted_file).unwrap(), target_text);

    let total_sent = sent_bytes.load(Ordering::Relaxed);
    assert!(
        total_sent < total_size / 2,
        "selective preview+extract transferred {} bytes out of {}; failed to skip big_sibling.bin",
        total_sent,
        total_size
    );
    assert!(total_sent >= before_extract);

    let (enc_resp, _) = app.handle_ipc_request(&ipc_req(
        "zip.extract",
        serde_json::json!({
            "url": url,
            "entry": "vault/secret.bin",
            "out_dir": out_dir.to_string_lossy(),
            "mode": "direct"
        }),
    ));
    assert!(!enc_resp.ok);
    assert_eq!(
        enc_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::FormatUnavailable)
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn remote_zip_preview_rejects_non_range_server_and_unsafe_paths_and_split_archives() {
    let payload = b"hello";
    let zip_bytes = build_test_zip(&[ZipSpec {
        name: "hello.txt",
        data: payload,
        deflate: false,
        encrypted: false,
    }]);
    let (port, sent_bytes) = spawn_range_zip_server(zip_bytes.clone(), false);
    let url = format!("http://127.0.0.1:{}/no_range.zip", port);

    let root = temp_dir("rc-p5t03-norange");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let mut app = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    let (resp, _) = app.handle_ipc_request(&ipc_req(
        "zip.preview",
        serde_json::json!({ "url": url, "mode": "direct" }),
    ));
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::FormatUnavailable)
    );
    // HEAD succeeded with Content-Length so zero body bytes were downloaded.
    assert_eq!(sent_bytes.load(Ordering::Relaxed), 0);

    // Unsafe traversal rejected
    let evil_zip = build_test_zip(&[ZipSpec {
        name: "../evil.txt",
        data: b"x",
        deflate: false,
        encrypted: false,
    }]);
    let err = parse_zip_tail_preview(&evil_zip, evil_zip.len() as u64).unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionDenied);

    // Multi-volume split archive rejected
    let mut split_zip = zip_bytes;
    let eocd = split_zip.len() - 22;
    split_zip[eocd + 4] = 1; // disk_num = 1
    let split_err = parse_zip_tail_preview(&split_zip, split_zip.len() as u64).unwrap_err();
    assert_eq!(split_err.code, ErrorCode::FormatUnavailable);

    // Zip-bomb compression ratio > 200 rejected
    let zeros = vec![0u8; 64 * 1024];
    let bomb_zip = build_test_zip(&[ZipSpec {
        name: "bomb.bin",
        data: &zeros,
        deflate: true,
        encrypted: false,
    }]);
    let bomb_err = parse_zip_tail_preview(&bomb_zip, bomb_zip.len() as u64).unwrap_err();
    assert_eq!(bomb_err.code, ErrorCode::PermissionDenied);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn completion_action_persistence_and_cancellable_shutdown_countdown() {
    unsafe {
        std::env::set_var("RUSTCATCH_DISABLE_SYSTEM_SHUTDOWN", "1");
        std::env::set_var("RUSTCATCH_DISABLE_COMPLETION_OS_ACTIONS", "1");
    }
    let root = temp_dir("rc-p5t03-comp");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    {
        let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
        let (set_resp, _) = app.handle_ipc_request(&ipc_req(
            "completion.set",
            serde_json::json!({
                "notify_desktop": false,
                "open_folder": true,
                "shutdown_on_complete": true,
                "shutdown_countdown": 10
            }),
        ));
        assert!(set_resp.ok, "{:?}", set_resp);
        let cfg = &set_resp.data.unwrap()["config"];
        assert_eq!(cfg["notify_desktop"], false);
        assert_eq!(cfg["open_folder_on_complete"], true);
        assert_eq!(cfg["shutdown_on_queue_complete"], true);
        // Clamped to safe minimum 30 seconds
        assert_eq!(cfg["shutdown_countdown_seconds"], 30);
    }

    let mut reloaded = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    assert!(reloaded.completion_action.shutdown_on_queue_complete);
    assert!(reloaded.completion_action.open_folder_on_complete);
    assert!(!reloaded.completion_action.notify_desktop);
    assert_eq!(reloaded.completion_action.shutdown_countdown_seconds, 30);

    // Add one task and mark it Running -> Completed to trigger eligible queue-complete shutdown countdown.
    let (add_resp, _) = reloaded.handle_ipc_request(&ipc_req(
        "task.add",
        serde_json::json!({
            "url": "https://example.com/file.bin",
            "start_now": true
        }),
    ));
    let task_id = add_resp.data.unwrap()["task_id"].as_str().unwrap().to_string();
    let attempt_id = reloaded
        .coordinator
        .tasks
        .get(&task_id)
        .unwrap()
        .attempt_id
        .clone()
        .unwrap();
    reloaded.worker.cancel(&task_id);
    reloaded.record_worker_event(WorkerEvent::Completed {
        task_id,
        attempt_id,
        final_path: None,
    });

    assert!(reloaded.shutdown_countdown.active);
    assert_eq!(reloaded.shutdown_countdown.remaining_seconds, 30);

    let (cancel_resp, _) =
        reloaded.handle_ipc_request(&ipc_req("completion.cancel_shutdown", serde_json::json!({})));
    assert!(cancel_resp.ok);
    let cd = &cancel_resp.data.unwrap()["shutdown_countdown"];
    assert_eq!(cd["active"], false);
    assert_eq!(cd["cancelled_by_user"], true);
    assert_eq!(trigger_os_shutdown_if_allowed().unwrap(), false);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn zip64_eocd_and_locator_tail_preview_parses_cleanly() {
    // Construct a minimal synthetic tail window with 1 CD entry carrying ZIP64 extra field (0x0001),
    // ZIP64 EOCD record (56 B), ZIP64 EOCD Locator (20 B), and standard EOCD with 0xFFFF/0xFFFFFFFF sentinels.
    let virtual_prefix_bytes: u64 = 5_000_000_000; // > 4 GiB offset simulated via total_archive_size
    let mut tail = Vec::new();
    let cd_offset = virtual_prefix_bytes + tail.len() as u64;

    let name = b"big_movie_64.mkv";
    let mut z64_extra = Vec::new();
    z64_extra.extend_from_slice(&0x0001u16.to_le_bytes());
    z64_extra.extend_from_slice(&24u16.to_le_bytes()); // 3 x u64
    z64_extra.extend_from_slice(&5_200_000_000u64.to_le_bytes()); // uncompressed
    z64_extra.extend_from_slice(&4_500_000_000u64.to_le_bytes()); // compressed
    z64_extra.extend_from_slice(&128u64.to_le_bytes()); // local_header_offset

    // 46-byte Central Directory header with 0xFFFF_FFFF sentinels
    tail.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
    tail.extend_from_slice(&45u16.to_le_bytes());
    tail.extend_from_slice(&45u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0x12345678u32.to_le_bytes());
    tail.extend_from_slice(&u32::MAX.to_le_bytes());
    tail.extend_from_slice(&u32::MAX.to_le_bytes());
    tail.extend_from_slice(&(name.len() as u16).to_le_bytes());
    tail.extend_from_slice(&(z64_extra.len() as u16).to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u32.to_le_bytes());
    tail.extend_from_slice(&u32::MAX.to_le_bytes());
    tail.extend_from_slice(name);
    tail.extend_from_slice(&z64_extra);

    let cd_size = (virtual_prefix_bytes + tail.len() as u64) - cd_offset;
    let z64_eocd_offset = virtual_prefix_bytes + tail.len() as u64;

    // ZIP64 EOCD (56 bytes)
    tail.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
    tail.extend_from_slice(&44u64.to_le_bytes());
    tail.extend_from_slice(&45u16.to_le_bytes());
    tail.extend_from_slice(&45u16.to_le_bytes());
    tail.extend_from_slice(&0u32.to_le_bytes());
    tail.extend_from_slice(&0u32.to_le_bytes());
    tail.extend_from_slice(&1u64.to_le_bytes());
    tail.extend_from_slice(&1u64.to_le_bytes());
    tail.extend_from_slice(&cd_size.to_le_bytes());
    tail.extend_from_slice(&cd_offset.to_le_bytes());

    // ZIP64 EOCD Locator (20 bytes)
    tail.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
    tail.extend_from_slice(&0u32.to_le_bytes());
    tail.extend_from_slice(&z64_eocd_offset.to_le_bytes());
    tail.extend_from_slice(&1u32.to_le_bytes());

    // Standard EOCD (22 bytes)
    tail.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(&u16::MAX.to_le_bytes());
    tail.extend_from_slice(&u16::MAX.to_le_bytes());
    tail.extend_from_slice(&u32::MAX.to_le_bytes());
    tail.extend_from_slice(&u32::MAX.to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());

    let total_size = virtual_prefix_bytes + tail.len() as u64;
    let parsed = parse_zip_tail_preview(&tail, total_size).expect("ZIP64 tail must parse");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].name, "big_movie_64.mkv");
    assert_eq!(parsed[0].uncompressed_size, 5_200_000_000);
    assert_eq!(parsed[0].compressed_size, 4_500_000_000);
    assert_eq!(parsed[0].local_header_offset, 128);
    assert_eq!(parsed[0].crc32, 0x12345678);
}
