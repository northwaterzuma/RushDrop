use mdm_engine::{BtTransferConfig, SharedRateLimiter, execute_bt_download, is_bittorrent_source};
#[cfg(not(feature = "bittorrent"))]
use mdm_ipc::ErrorCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(prefix: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn detects_magnet_and_torrent_sources() {
    assert!(is_bittorrent_source("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"));
    assert!(is_bittorrent_source("https://example.com/linux.torrent?sig=1"));
    assert!(is_bittorrent_source("/tmp/sample.torrent"));
    assert!(!is_bittorrent_source("https://example.com/archive.zip"));
}

#[cfg(not(feature = "bittorrent"))]
#[tokio::test]
async fn default_build_rejects_magnet_with_tool_unavailable() {
    let dir = temp_dir("rushdrop-bt-disabled");
    let cfg = BtTransferConfig::new(
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        dir.clone(),
    );
    let err = execute_bt_download(
        cfg,
        SharedRateLimiter::new(0),
        Arc::new(AtomicBool::new(false)),
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ToolUnavailable);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "bittorrent")]
#[tokio::test]
async fn loopback_bt_transfer_matches_sha256_and_preserves_file() {
    use librqbit::{
        AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerMode, ListenerOptions,
        Session, SessionOptions, create_torrent,
    };
    use sha2::{Digest, Sha256};

    let root = temp_dir("rushdrop-bt-loopback");
    let seed_dir = root.join("seed");
    let dl_dir = root.join("download");
    std::fs::create_dir_all(&seed_dir).unwrap();
    std::fs::create_dir_all(&dl_dir).unwrap();

    // 256 KiB payload (8 x 32 KiB pieces)
    let payload: Vec<u8> = (0..(256 * 1024))
        .map(|i| ((i * 37 + 13) % 251) as u8)
        .collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));
    let seed_file = seed_dir.join("payload.bin");
    std::fs::write(&seed_file, &payload).unwrap();

    let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
    let created = create_torrent(
        &seed_file,
        CreateTorrentOptions {
            name: Some("payload.bin"),
            trackers: Vec::new(),
            piece_length: Some(32 * 1024),
        },
        &spawner,
    )
    .await
    .unwrap();
    let torrent_path = root.join("payload.torrent");
    std::fs::write(&torrent_path, created.as_bytes().unwrap()).unwrap();

    let seed_opts = SessionOptions {
        dht: None,
        persistence: None,
        fastresume: false,
        disable_local_service_discovery: true,
        ipv4_only: true,
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpOnly,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            enable_upnp_port_forwarding: false,
            utp_opts: None,
            announce_port: None,
            ipv4_only: true,
            max_pending_incoming_handshake_checks: 16,
        }),
        ..Default::default()
    };
    let seeder = Session::new_with_opts(seed_dir.clone(), seed_opts)
        .await
        .unwrap();
    let seed_addr = seeder.listen_addr().expect("seeder must bind localhost port");
    let _seed_handle = seeder
        .add_torrent(
            AddTorrent::from_bytes(created.as_bytes().unwrap()),
            Some(AddTorrentOptions {
                overwrite: true,
                disable_trackers: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();

    // Give seeder a moment to mark pieces verified.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let mut cfg = BtTransferConfig::new(torrent_path.to_string_lossy().to_string(), dl_dir.clone());
    cfg.enable_dht = false;
    cfg.seed_ratio_limit = 0.0;
    cfg.initial_peers = vec![seed_addr];

    let res = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        execute_bt_download(
            cfg,
            SharedRateLimiter::new(0),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        ),
    )
    .await
    .expect("loopback BT download timed out")
    .unwrap();

    assert_eq!(res.sha256, expected_sha);
    assert!(res.final_path.is_file());
    seeder.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}
