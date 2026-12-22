//! Optional BitTorrent / magnet engine isolated behind the non-default `bittorrent` Cargo feature.
//!
//! Default builds never link `librqbit` and return `ErrorCode::ToolUnavailable` deterministically.
//! When enabled, UPnP/NAT-PMP is always OFF and `seed_ratio_limit == 0.0` stops seeding immediately
//! upon piece-hash completion.

use crate::rate_limiter::SharedRateLimiter;
use crate::transfer::{TransferProgress, TransferResult};
use mdm_ipc::{ErrorCode, ErrorDetail};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[derive(Debug, Clone)]
pub struct BtTransferConfig {
    pub source: String,
    pub output_dir: PathBuf,
    pub selected_file_indices: Option<Vec<usize>>,
    pub max_upload_bps: u64,
    pub seed_ratio_limit: f32,
    pub enable_dht: bool,
    pub listen_port: Option<u16>,
    pub initial_peers: Vec<SocketAddr>,
}

impl BtTransferConfig {
    pub fn new(source: impl Into<String>, output_dir: PathBuf) -> Self {
        Self {
            source: source.into(),
            output_dir,
            selected_file_indices: None,
            max_upload_bps: 0,
            seed_ratio_limit: 0.0,
            enable_dht: false,
            listen_port: None,
            initial_peers: Vec::new(),
        }
    }
}

pub fn is_bittorrent_source(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        return true;
    }
    let path_part = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    path_part.to_ascii_lowercase().ends_with(".torrent")
}

#[cfg(not(feature = "bittorrent"))]
pub async fn execute_bt_download<P>(
    _config: BtTransferConfig,
    _limiter: SharedRateLimiter,
    _cancel_flag: Arc<AtomicBool>,
    _on_progress: P,
) -> Result<TransferResult, ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync + 'static,
{
    Err(ErrorDetail {
        code: ErrorCode::ToolUnavailable,
        message: "当前构建未启用 BitTorrent 模块 (--features bittorrent)".to_string(),
        retryable: false,
        retry_after_ms: None,
    })
}

#[cfg(feature = "bittorrent")]
pub async fn execute_bt_download<P>(
    config: BtTransferConfig,
    limiter: SharedRateLimiter,
    cancel_flag: Arc<AtomicBool>,
    on_progress: P,
) -> Result<TransferResult, ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync + 'static,
{
    use librqbit::limits::LimitsConfig;
    use librqbit::{
        AddTorrent, AddTorrentOptions, DhtSessionConfig, ListenerMode, ListenerOptions, Session,
        SessionOptions,
    };
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::num::NonZeroU32;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    std::fs::create_dir_all(&config.output_dir).map_err(|e| ErrorDetail {
        code: ErrorCode::DiskFull,
        message: format!("Failed to create BT output directory: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;

    let download_bps = NonZeroU32::new(limiter.limit_bps().min(u32::MAX as u64) as u32);
    let upload_bps = NonZeroU32::new(config.max_upload_bps.min(u32::MAX as u64) as u32);

    let listen_addr: SocketAddr = (
        std::net::Ipv4Addr::LOCALHOST,
        config.listen_port.unwrap_or(0),
    )
        .into();

    let opts = SessionOptions {
        dht: if config.enable_dht {
            Some(DhtSessionConfig {
                persistence: None,
                ..Default::default()
            })
        } else {
            None
        },
        persistence: None,
        fastresume: false,
        disable_local_service_discovery: true,
        ipv4_only: true,
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpOnly,
            listen_addr,
            enable_upnp_port_forwarding: false,
            utp_opts: None,
            announce_port: None,
            ipv4_only: true,
            max_pending_incoming_handshake_checks: 16,
        }),
        ratelimits: LimitsConfig {
            download_bps,
            upload_bps,
        },
        ..Default::default()
    };

    let session = Session::new_with_opts(config.output_dir.clone(), opts)
        .await
        .map_err(|e| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Failed to initialize BitTorrent session: {}", e),
            retryable: true,
            retry_after_ms: Some(2000),
        })?;

    let add = if config.source.trim().to_ascii_lowercase().starts_with("magnet:?")
        || config.source.trim().starts_with("http://")
        || config.source.trim().starts_with("https://")
    {
        AddTorrent::from_url(config.source.trim().to_string())
    } else {
        AddTorrent::from_local_filename(config.source.trim()).map_err(|e| ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: format!("Failed to read torrent file: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?
    };

    let add_opts = AddTorrentOptions {
        overwrite: true,
        only_files: config.selected_file_indices.clone(),
        initial_peers: if config.initial_peers.is_empty() {
            None
        } else {
            Some(config.initial_peers.clone())
        },
        disable_trackers: !config.initial_peers.is_empty() && !config.enable_dht,
        ..Default::default()
    };

    let handle = session
        .add_torrent(add, Some(add_opts))
        .await
        .map_err(|e| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Failed to add torrent: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?
        .into_handle()
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Torrent added in list-only mode unexpectedly".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?;

    let mut target_file_rel: Option<String> = None;
    loop {
        if cancel_flag.load(Ordering::Acquire) {
            session.stop().await;
            return Err(ErrorDetail {
                code: ErrorCode::Cancelled,
                message: "BitTorrent download paused or cancelled".to_string(),
                retryable: true,
                retry_after_ms: None,
            });
        }
        let st = handle.stats();
        let speed_bps = st
            .live
            .as_ref()
            .map(|l| (l.download_speed.mbps * 125_000.0) as u64)
            .unwrap_or(0);
        let active_peers = st
            .live
            .as_ref()
            .map(|l| l.snapshot.peer_stats.live)
            .unwrap_or(0);
        on_progress(TransferProgress {
            bytes_received: st.progress_bytes,
            total_bytes: if st.total_bytes > 0 {
                Some(st.total_bytes)
            } else {
                None
            },
            speed_bps,
            active_segments: active_peers as usize,
        });
        if target_file_rel.is_none() {
            target_file_rel = handle.with_metadata(|m| {
                let first_idx = config
                    .selected_file_indices
                    .as_ref()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(0);
                m.file_infos
                    .get(first_idx)
                    .map(|fi| fi.relative_filename.to_string_lossy().to_string())
            }).ok().flatten();
        }
        if st.finished {
            break;
        }
        if let Some(ref err_msg) = st.error {
            session.stop().await;
            return Err(ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("BitTorrent error: {}", err_msg),
                retryable: true,
                retry_after_ms: Some(2000),
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let final_stats = handle.stats();
    let final_path = match target_file_rel {
        Some(rel) => config.output_dir.join(rel),
        None => config.output_dir.clone(),
    };

    // Respect seed_ratio_limit == 0.0: stop session immediately after completion.
    if config.seed_ratio_limit <= 0.0 {
        session.stop().await;
    }

    let sha256 = if final_path.is_file() {
        let mut f = std::fs::File::open(&final_path).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to open downloaded BT file for SHA-256: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("Failed to hash downloaded BT file: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        hex::encode(hasher.finalize())
    } else {
        String::new()
    };

    Ok(TransferResult {
        final_path,
        bytes_received: final_stats.progress_bytes,
        total_bytes: Some(final_stats.total_bytes),
        sha256,
        resumed_from_bytes: 0,
        used_multi_segment: true,
    })
}
