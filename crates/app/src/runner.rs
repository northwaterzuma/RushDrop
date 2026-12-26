//! Dual-engine background download worker pool:
//! - Direct HTTP/HTTPS URLs route to the native multi-segment `mdm_engine::transfer` engine.
//! - Video-site pages / HLS / DASH / MediaIntent tasks route to controlled `yt-dlp + Deno + FFmpeg`.
//! Both engines share `SharedRateLimiter`, bounded concurrency, process-tree cancellation,
//! and full redacted JSONL logging into `logs/site-dialogue/`.

use crate::model::{HfSourceMeta, HfSubFileRecord};
use crate::process_tree::{ChildWaitOutcome, ManagedChild};
use crate::site_log::{LogRedactor, SiteDialogueDetails, SiteLogConfig, SiteLogStore};
use mdm_engine::{
    FtpTransferConfig, GrabberRequest, GrabberRunSummary, NetworkTestResult, PeriodicSyncOutcome,
    PeriodicSyncRequest, SharedRateLimiter, TransferConfig, ZipExtractResult, ZipPreviewResult,
    execute_ftp_download, execute_http_download, execute_periodic_sync, execute_site_grab,
    extract_remote_zip_entry, fetch_remote_zip_preview, normalize_network_mode,
    normalize_proxy_url_for_remote_dns, redact_proxy_url, test_network_connectivity,
};
use mdm_ipc::{ErrorCode, ErrorDetail, MediaIntent, MediaKind};
use mdm_tools::{
    ComponentLockManifest, ComponentVerificationCache, YtdlpCommandOptions,
    build_ytdlp_command_with_options, build_ytdlp_probe_command, classify_ytdlp_stderr,
    extract_weibo_visitor_target, parse_ffmpeg_progress_line, parse_ytdlp_progress_line,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

const COMPONENT_LOCK_JSON: &str = include_str!("../../../COMPONENT_LOCK.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DownloadEngineMode {
    #[default]
    Auto,
    NativeHttp,
    NativeFtp,
    YtDlp,
    HuggingFace,
    BitTorrent,
}

/// Routes media sites / HLS / DASH / MediaIntent URLs to `ytdlp`, `ftp`/`ftps` to `native_ftp`,
/// Hugging Face URLs/`hf://` to `huggingface`, `magnet:?`/`.torrent` to `bittorrent`,
/// and ordinary direct HTTP/HTTPS links to `native_http`.
pub fn select_download_engine(
    raw_url: &str,
    media_intent: Option<&MediaIntent>,
    mode: DownloadEngineMode,
) -> &'static str {
    match mode {
        DownloadEngineMode::NativeHttp => return "native_http",
        DownloadEngineMode::NativeFtp => return "native_ftp",
        DownloadEngineMode::YtDlp => return "ytdlp",
        DownloadEngineMode::HuggingFace => return "huggingface",
        DownloadEngineMode::BitTorrent => return "bittorrent",
        DownloadEngineMode::Auto => {}
    }
    if mdm_engine::is_bittorrent_source(raw_url) {
        return "bittorrent";
    }
    if mdm_tools::is_huggingface_url(raw_url) {
        return "huggingface";
    }
    if media_intent.is_some() {
        return "ytdlp";
    }
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return "native_http";
    };
    if matches!(parsed.scheme(), "ftp" | "ftps") {
        return "native_ftp";
    }
    let path_lower = parsed.path().to_ascii_lowercase();
    let query_lower = parsed.query().unwrap_or("").to_ascii_lowercase();
    if path_lower.contains(".m3u8")
        || path_lower.contains(".mpd")
        || query_lower.contains(".m3u8")
        || query_lower.contains(".mpd")
    {
        return "ytdlp";
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    const MEDIA_HOSTS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "bilibili.com",
        "b23.tv",
        "weibo.com",
        "t.cn",
        "twitter.com",
        "x.com",
        "facebook.com",
        "fb.watch",
        "instagram.com",
        "reddit.com",
        "redd.it",
        "dailymotion.com",
        "nicovideo.jp",
        "threads.net",
        "vimeo.com",
        "twitch.tv",
        "tiktok.com",
        "douyin.com",
    ];
    if MEDIA_HOSTS
        .iter()
        .any(|mh| host == *mh || host.ends_with(&format!(".{}", mh)))
    {
        "ytdlp"
    } else {
        "native_http"
    }
}

#[derive(Debug, Clone)]
pub struct StartRequest {
    pub task_id: String,
    pub attempt_id: String,
    pub page_url: String,
    pub file_name_hint: String,
    pub output_dir: Option<String>,
    pub media_intent: Option<MediaIntent>,
    pub engine_mode: DownloadEngineMode,
    pub max_connections: u8,
    pub network_mode: String,
    pub proxy_url: Option<String>,
    pub ytdlp_cookies_file: Option<String>,
    pub ytdlp_cookies_from_browser: Option<String>,
    pub referer: Option<String>,
    pub audio_url: Option<String>,
    pub hf_source: Option<HfSourceMeta>,
    pub hf_sub_files: Vec<HfSubFileRecord>,
    pub hf_token: Option<String>,
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    Log {
        task_id: String,
        message: String,
    },
    Progress {
        task_id: String,
        attempt_id: String,
        bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: u64,
    },
    HfSubFilesUpdated {
        task_id: String,
        attempt_id: String,
        sub_files: Vec<HfSubFileRecord>,
        total_bytes: u64,
        completed_paths: Vec<String>,
    },
    Completed {
        task_id: String,
        attempt_id: String,
        final_path: Option<String>,
    },
    Cancelled {
        task_id: String,
        attempt_id: String,
    },
    Failed {
        task_id: String,
        attempt_id: String,
        error: ErrorDetail,
    },
}

struct ActiveTaskControl {
    attempt_id: String,
    cancel_flag: Arc<AtomicBool>,
}

struct DispatcherState {
    pending: VecDeque<(StartRequest, Arc<AtomicBool>)>,
    running: HashMap<String, ActiveTaskControl>,
    shutdown: bool,
}

#[derive(Clone)]
struct WorkerEventSender {
    tx: Sender<WorkerEvent>,
    wake_cb: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl WorkerEventSender {
    fn send(&self, event: WorkerEvent) -> Result<(), mpsc::SendError<WorkerEvent>> {
        let res = self.tx.send(event);
        if res.is_ok() {
            let cb = self.wake_cb.lock().ok().and_then(|g| g.clone());
            if let Some(cb) = cb {
                cb();
            }
        }
        res
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaFormatOption {
    pub label: String,
    pub format_id: String,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub ext: String,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub filesize_bytes: Option<u64>,
    pub has_audio: bool,
    pub is_audio_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaProbeResult {
    pub title: Option<String>,
    pub duration_sec: Option<u64>,
    pub cached: bool,
    pub formats: Vec<MediaFormatOption>,
}

const FORMAT_PROBE_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct WorkerHandle {
    state: Arc<(Mutex<DispatcherState>, Condvar)>,
    event_tx: WorkerEventSender,
    rate_limiter: SharedRateLimiter,
    rate_limit_bps: Arc<AtomicU64>,
    tokio_rt: Arc<tokio::runtime::Runtime>,
    component_cache: Arc<ComponentVerificationCache>,
    format_probe_cache: Arc<Mutex<HashMap<String, (Instant, MediaProbeResult)>>>,
}

impl WorkerHandle {
    pub fn start(&self, request: StartRequest) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.pending.retain(|(r, _)| r.task_id != request.task_id);
        guard
            .pending
            .push_back((request, Arc::new(AtomicBool::new(false))));
        cvar.notify_one();
    }

    /// Cancels an active or queued task attempt.
    /// Native HTTP tasks stop and flush checkpoints; yt-dlp tasks terminate their process tree within <= 500ms.
    pub fn cancel(&self, task_id: &str) -> bool {
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if let Some(ctrl) = guard.running.get(task_id) {
            ctrl.cancel_flag.store(true, Ordering::Release);
            return true;
        }
        if let Some(pos) = guard.pending.iter().position(|(r, _)| r.task_id == task_id) {
            let (req, flag) = guard.pending.remove(pos).unwrap();
            flag.store(true, Ordering::Release);
            let _ = self.event_tx.send(WorkerEvent::Cancelled {
                task_id: req.task_id,
                attempt_id: req.attempt_id,
            });
            return true;
        }
        false
    }

    pub fn set_global_rate_limit(&self, bytes_per_sec: u64) {
        self.rate_limit_bps.store(bytes_per_sec, Ordering::Relaxed);
        self.rate_limiter.set_rate(bytes_per_sec);
    }

    pub fn global_rate_limit(&self) -> u64 {
        self.rate_limit_bps.load(Ordering::Relaxed)
    }

    pub fn set_wake_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.event_tx.wake_cb.lock() {
            *guard = Some(cb);
        }
    }

    pub fn run_network_test_blocking(
        &self,
        network_mode: &str,
        proxy_url: Option<&str>,
        target_url: &str,
        timeout_ms: u64,
    ) -> NetworkTestResult {
        self.tokio_rt
            .block_on(test_network_connectivity(network_mode, proxy_url, target_url, timeout_ms))
    }

    pub fn spawn_network_test(
        &self,
        network_mode: String,
        proxy_url: Option<String>,
        target_url: String,
        timeout_ms: u64,
    ) -> Receiver<NetworkTestResult> {
        let (tx, rx) = mpsc::channel();
        let wake_cb = Arc::clone(&self.event_tx.wake_cb);
        self.tokio_rt.spawn(async move {
            let res = test_network_connectivity(
                &network_mode,
                proxy_url.as_deref(),
                &target_url,
                timeout_ms,
            )
            .await;
            let _ = tx.send(res);
            if let Some(cb) = wake_cb.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
        });
        rx
    }

    pub fn clear_format_probe_cache(&self) {
        if let Ok(mut guard) = self.format_probe_cache.lock() {
            guard.clear();
        }
    }

    pub fn probe_media_formats_blocking(
        &self,
        url: &str,
        network_mode: &str,
        proxy_url: Option<&str>,
        cookies_file: Option<&str>,
        cookies_from_browser: Option<&str>,
        referer: Option<&str>,
    ) -> Result<MediaProbeResult, String> {
        let canonical = mdm_tools::canonicalize_media_page_url(url);
        let trimmed = canonical.as_str();
        let normalized_net = normalize_network_mode(network_mode);
        let cache_key = format!(
            "{}|{}|{}|{}|{}|{}",
            trimmed,
            normalized_net,
            proxy_url.unwrap_or("").trim(),
            cookies_file.unwrap_or("").trim(),
            cookies_from_browser.unwrap_or("").trim(),
            referer.unwrap_or("").trim()
        );
        if let Ok(mut guard) = self.format_probe_cache.lock() {
            if let Some((ts, cached_res)) = guard.get(&cache_key)
                && ts.elapsed() < FORMAT_PROBE_CACHE_TTL
            {
                let mut hit = cached_res.clone();
                hit.cached = true;
                return Ok(hit);
            }
            guard.retain(|_, (ts, _)| ts.elapsed() < FORMAT_PROBE_CACHE_TTL);
        }

        if let Some(native_res) = try_native_zero_process_probe(
            &self.tokio_rt,
            trimmed,
            &normalized_net,
            proxy_url,
            cookies_file,
            referer,
        ) {
            if let Ok(mut guard) = self.format_probe_cache.lock() {
                guard.insert(cache_key, (Instant::now(), native_res.clone()));
            }
            return Ok(native_res);
        }

        let res = probe_media_formats_with_locked_ytdlp(
            trimmed,
            &normalized_net,
            proxy_url,
            cookies_file,
            cookies_from_browser,
            referer,
            &self.component_cache,
        )?;
        if let Ok(mut guard) = self.format_probe_cache.lock() {
            guard.insert(cache_key, (Instant::now(), res.clone()));
        }
        Ok(res)
    }

    pub fn spawn_media_formats_probe(
        &self,
        url: String,
        network_mode: String,
        proxy_url: Option<String>,
        cookies_file: Option<String>,
        cookies_from_browser: Option<String>,
        referer: Option<String>,
    ) -> Receiver<Result<MediaProbeResult, String>> {
        let (tx, rx) = mpsc::channel();
        let handle = self.clone();
        let wake_cb = Arc::clone(&self.event_tx.wake_cb);
        thread::spawn(move || {
            let res = handle.probe_media_formats_blocking(
                &url,
                &network_mode,
                proxy_url.as_deref(),
                cookies_file.as_deref(),
                cookies_from_browser.as_deref(),
                referer.as_deref(),
            );
            let _ = tx.send(res);
            if let Some(cb) = wake_cb.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
        });
        rx
    }

    pub fn run_zip_preview_blocking(
        &self,
        url: &str,
        network_mode: &str,
        proxy_url: Option<&str>,
        timeout_ms: u64,
    ) -> Result<ZipPreviewResult, ErrorDetail> {
        self.tokio_rt.block_on(fetch_remote_zip_preview(
            url,
            network_mode,
            proxy_url,
            timeout_ms,
        ))
    }

    pub fn spawn_zip_preview(
        &self,
        url: String,
        network_mode: String,
        proxy_url: Option<String>,
        timeout_ms: u64,
    ) -> Receiver<Result<ZipPreviewResult, ErrorDetail>> {
        let (tx, rx) = mpsc::channel();
        let wake_cb = Arc::clone(&self.event_tx.wake_cb);
        self.tokio_rt.spawn(async move {
            let res =
                fetch_remote_zip_preview(&url, &network_mode, proxy_url.as_deref(), timeout_ms)
                    .await;
            let _ = tx.send(res);
            if let Some(cb) = wake_cb.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
        });
        rx
    }

    pub fn run_zip_extract_blocking(
        &self,
        url: &str,
        entry_name: &str,
        output_dir: &Path,
        network_mode: &str,
        proxy_url: Option<&str>,
        timeout_ms: u64,
    ) -> Result<ZipExtractResult, ErrorDetail> {
        self.tokio_rt.block_on(extract_remote_zip_entry(
            url,
            entry_name,
            output_dir,
            network_mode,
            proxy_url,
            timeout_ms,
        ))
    }

    pub fn spawn_zip_extract(
        &self,
        url: String,
        entry_name: String,
        output_dir: PathBuf,
        network_mode: String,
        proxy_url: Option<String>,
        timeout_ms: u64,
    ) -> Receiver<Result<ZipExtractResult, ErrorDetail>> {
        let (tx, rx) = mpsc::channel();
        let wake_cb = Arc::clone(&self.event_tx.wake_cb);
        self.tokio_rt.spawn(async move {
            let res = extract_remote_zip_entry(
                &url,
                &entry_name,
                &output_dir,
                &network_mode,
                proxy_url.as_deref(),
                timeout_ms,
            )
            .await;
            let _ = tx.send(res);
            if let Some(cb) = wake_cb.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
        });
        rx
    }

    pub fn run_hf_inspect_blocking(
        &self,
        target: &mdm_tools::HfTarget,
        hf_token: Option<&str>,
        network_mode: &str,
        proxy_url: Option<&str>,
    ) -> Result<Vec<mdm_tools::HfRemoteFile>, ErrorDetail> {
        self.tokio_rt.block_on(mdm_tools::fetch_hf_repo_files(
            target,
            hf_token,
            network_mode,
            proxy_url,
        ))
    }

    pub fn run_site_grab_blocking(
        &self,
        req: GrabberRequest,
    ) -> Result<GrabberRunSummary, ErrorDetail> {
        self.tokio_rt.block_on(execute_site_grab(req))
    }

    pub fn spawn_site_grab(
        &self,
        req: GrabberRequest,
    ) -> Receiver<Result<GrabberRunSummary, ErrorDetail>> {
        let (tx, rx) = mpsc::channel();
        let wake_cb = Arc::clone(&self.event_tx.wake_cb);
        self.tokio_rt.spawn(async move {
            let res = execute_site_grab(req).await;
            let _ = tx.send(res);
            if let Some(cb) = wake_cb.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
        });
        rx
    }

    pub fn run_periodic_sync_blocking(
        &self,
        req: PeriodicSyncRequest,
    ) -> Result<PeriodicSyncOutcome, ErrorDetail> {
        self.tokio_rt.block_on(execute_periodic_sync(req))
    }

    pub fn spawn_periodic_sync(
        &self,
        req: PeriodicSyncRequest,
    ) -> Receiver<Result<PeriodicSyncOutcome, ErrorDetail>> {
        let (tx, rx) = mpsc::channel();
        let wake_cb = Arc::clone(&self.event_tx.wake_cb);
        self.tokio_rt.spawn(async move {
            let res = execute_periodic_sync(req).await;
            let _ = tx.send(res);
            if let Some(cb) = wake_cb.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
        });
        rx
    }
}

pub fn spawn_worker() -> (WorkerHandle, Receiver<WorkerEvent>) {
    let log_store = Arc::new(SiteLogStore::new(SiteLogConfig {
        root_dir: std::env::temp_dir().join("rustcatch-default-logs"),
        ..Default::default()
    }));
    spawn_worker_with_config(log_store, 3)
}

pub fn spawn_worker_with_config(
    log_store: Arc<SiteLogStore>,
    max_concurrent: usize,
) -> (WorkerHandle, Receiver<WorkerEvent>) {
    let concurrency = max_concurrent.clamp(1, 8);
    let (raw_tx, event_rx) = mpsc::channel::<WorkerEvent>();
    let wake_cb: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = Arc::new(Mutex::new(None));
    let event_tx = WorkerEventSender {
        tx: raw_tx,
        wake_cb,
    };
    let state = Arc::new((
        Mutex::new(DispatcherState {
            pending: VecDeque::new(),
            running: HashMap::new(),
            shutdown: false,
        }),
        Condvar::new(),
    ));
    let cache = Arc::new(ComponentVerificationCache::new());
    let rate_limiter = SharedRateLimiter::new(0);
    let rate_limit_bps = Arc::new(AtomicU64::new(0));
    let rt_workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(4, 8))
        .unwrap_or(4);
    let tokio_rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(rt_workers)
            .enable_all()
            .build()
            .expect("create shared tokio runtime for worker pool"),
    );

    for _ in 0..concurrency {
        let worker_state = Arc::clone(&state);
        let worker_tx = event_tx.clone();
        let worker_logs = Arc::clone(&log_store);
        let worker_cache = Arc::clone(&cache);
        let worker_limiter = rate_limiter.clone();
        let worker_rt = Arc::clone(&tokio_rt);
        thread::spawn(move || {
            let (lock, cvar) = &*worker_state;
            loop {
                let (request, cancel_flag) = {
                    let mut guard = lock.lock().unwrap();
                    while guard.pending.is_empty() && !guard.shutdown {
                        guard = cvar.wait(guard).unwrap();
                    }
                    if guard.shutdown {
                        break;
                    }
                    let (req, flag) = guard.pending.pop_front().unwrap();
                    guard.running.insert(
                        req.task_id.clone(),
                        ActiveTaskControl {
                            attempt_id: req.attempt_id.clone(),
                            cancel_flag: Arc::clone(&flag),
                        },
                    );
                    (req, flag)
                };

                handle_request(
                    request.clone(),
                    &worker_tx,
                    &worker_logs,
                    &worker_cache,
                    &worker_limiter,
                    &worker_rt,
                    &cancel_flag,
                );

                let mut guard = lock.lock().unwrap();
                if let Some(ctrl) = guard.running.get(&request.task_id) {
                    if ctrl.attempt_id == request.attempt_id {
                        guard.running.remove(&request.task_id);
                    }
                }
            }
        });
    }

    (
        WorkerHandle {
            state,
            event_tx,
            rate_limiter,
            rate_limit_bps,
            tokio_rt,
            component_cache: cache,
            format_probe_cache: Arc::new(Mutex::new(HashMap::new())),
        },
        event_rx,
    )
}

fn log(event_tx: &WorkerEventSender, task_id: &str, message: impl Into<String>) {
    let redacted = LogRedactor::redact_free_text(&message.into());
    let _ = event_tx.send(WorkerEvent::Log {
        task_id: task_id.to_string(),
        message: redacted,
    });
}

fn fail(event_tx: &WorkerEventSender, task_id: &str, attempt_id: &str, error: ErrorDetail) {
    let _ = event_tx.send(WorkerEvent::Failed {
        task_id: task_id.to_string(),
        attempt_id: attempt_id.to_string(),
        error,
    });
}

fn load_manifest(root: &Path) -> Result<ComponentLockManifest, ErrorDetail> {
    let runtime_path = root.join("COMPONENT_LOCK.json");
    let json = match std::fs::read_to_string(&runtime_path) {
        Ok(json) => json,
        Err(_) => COMPONENT_LOCK_JSON.to_string(),
    };
    serde_json::from_str(&json).map_err(|err| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("COMPONENT_LOCK.json 解析失败: {}", err),
        retryable: false,
        retry_after_ms: None,
    })
}

fn install_root() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn component_path(manifest: &ComponentLockManifest, root: &Path, id: &str) -> Option<PathBuf> {
    manifest
        .components
        .iter()
        .find(|component| component.id == id)
        .and_then(|component| component.relative_executable.as_ref())
        .map(|relative| root.join(relative))
}

fn expand_single_format_selector(fid: &str, max_height: Option<u32>) -> String {
    if let Some(aid) = fid.strip_prefix("bili-audio-") {
        let clean_aid = aid.trim();
        if !clean_aid.is_empty() && clean_aid.bytes().all(|b| b.is_ascii_digit()) {
            return format!("{clean_aid}/ba/b");
        }
        return "ba/b".to_string();
    }
    if let Some(rest) = fid.strip_prefix("bili-")
        && let Some((qn_str, cid_str)) = rest.split_once('-')
        && let (Ok(qn), Ok(codecid)) = (qn_str.parse::<u32>(), cid_str.parse::<u32>())
    {
        let inferred_h = max_height.unwrap_or(match qn {
            127 => 4320,
            120 | 125 | 126 => 2160,
            80 | 112 | 116 => 1080,
            64 | 74 => 720,
            32 => 480,
            16 => 360,
            _ => 1080,
        });
        let stream_id = 30000u32.saturating_add(qn);
        let vcodec_pref = match codecid {
            7 => Some("avc"),
            12 => Some("hev"),
            13 => Some("av01"),
            _ => None,
        };
        return match vcodec_pref {
            Some(vc) => format!(
                "{stream_id}+ba/bv*[height<={inferred_h}][vcodec^={vc}]+ba/bv*[height<={inferred_h}]+ba/b[height<={inferred_h}]/bv*+ba/b"
            ),
            None => format!(
                "{stream_id}+ba/bv*[height<={inferred_h}]+ba/b[height<={inferred_h}]/bv*+ba/b"
            ),
        };
    }
    if let Some(rest) = fid.strip_prefix("hls-") {
        if let Some((h_part, _)) = rest.split_once("p-")
            && let Ok(h) = h_part.parse::<u32>()
            && h >= 144
        {
            return format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b");
        }
        if rest.bytes().all(|b| b.is_ascii_digit()) {
            return "bv*+ba/b".to_string();
        }
    }
    format!("{fid}+ba/{fid}")
}

pub fn format_expr(intent: Option<&MediaIntent>) -> String {
    let Some(intent) = intent else {
        return "bv*+ba/b".to_string();
    };
    let clean_ids: Vec<String> = intent
        .selected_format_ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.'))
        })
        .map(str::to_string)
        .collect();
    if !clean_ids.is_empty() {
        return match intent.kind {
            MediaKind::AudioOnly => {
                if clean_ids.len() == 1 && clean_ids[0].starts_with("bili-audio-") {
                    expand_single_format_selector(&clean_ids[0], intent.max_height)
                } else {
                    clean_ids.join("+")
                }
            }
            MediaKind::VideoOnly => clean_ids.join("+"),
            _ if clean_ids.len() == 1 => {
                expand_single_format_selector(&clean_ids[0], intent.max_height)
            }
            _ => clean_ids.join("+"),
        };
    }
    match intent.kind {
        MediaKind::AudioOnly => "ba/b".to_string(),
        MediaKind::VideoOnly => match intent.max_height {
            Some(h) => format!("bv*[height<={h}]/b[height<={h}]"),
            None => "bv*/b".to_string(),
        },
        MediaKind::SubtitlesOnly => "sub".to_string(),
        _ => match intent.max_height {
            Some(h) => format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b"),
            None => "bv*+ba/b".to_string(),
        },
    }
}

fn short_codec_name(raw: Option<&str>) -> String {
    let c = raw.unwrap_or("").trim().to_ascii_lowercase();
    if c.starts_with("avc") || c.contains("h264") {
        "h264".to_string()
    } else if c.starts_with("av01") || c == "av1" {
        "av1".to_string()
    } else if c.starts_with("hev") || c.starts_with("hvc") || c.contains("265") {
        "hevc".to_string()
    } else if c.starts_with("vp9") {
        "vp9".to_string()
    } else if c.starts_with("mp4a") || c == "aac" {
        "aac".to_string()
    } else if c.starts_with("opus") {
        "opus".to_string()
    } else {
        c
    }
}

fn format_approx_size(bytes: Option<u64>) -> Option<String> {
    let b = bytes?;
    if b == 0 {
        return None;
    }
    if b >= 1024 * 1024 * 1024 {
        Some(format!("~{:.2} GB", b as f64 / (1024.0 * 1024.0 * 1024.0)))
    } else {
        Some(format!("~{:.1} MB", b as f64 / (1024.0 * 1024.0)))
    }
}

pub fn parse_ytdlp_formats_json(raw_json: &str) -> Result<MediaProbeResult, String> {
    let root: serde_json::Value =
        serde_json::from_str(raw_json).map_err(|e| format!("解析 yt-dlp 格式 JSON 失败: {}", e))?;
    let title = root
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let duration_sec = root
        .get("duration")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.round() as u64)));

    let arr = root
        .get("formats")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "yt-dlp 未返回 formats 列表".to_string())?;

    struct RawCandidate {
        opt: MediaFormatOption,
        score: u64,
        high_fps: bool,
    }

    let mut video_tiers: HashMap<(u32, bool), RawCandidate> = HashMap::new();
    let mut best_audio: Option<(RawCandidate, u64)> = None;

    for item in arr {
        let Some(fid) = item
            .get("format_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let ext = item
            .get("ext")
            .and_then(|v| v.as_str())
            .unwrap_or("mp4")
            .trim()
            .to_ascii_lowercase();
        if ext == "mhtml" || ext == "jpg" || ext == "png" || ext == "webp" {
            continue;
        }
        let vcodec = item
            .get("vcodec")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .map(str::to_string);
        let acodec = item
            .get("acodec")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .map(str::to_string);
        let has_video = vcodec
            .as_deref()
            .is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"));
        let has_audio = acodec
            .as_deref()
            .is_some_and(|a| !a.is_empty() && !a.eq_ignore_ascii_case("none"));
        if !has_video && !has_audio {
            continue;
        }
        let height = item
            .get("height")
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.round() as u64)))
            .map(|h| h as u32)
            .filter(|&h| h >= 144);
        let fps = item
            .get("fps")
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.round() as u64)))
            .map(|f| f as u32)
            .filter(|&f| f > 0);
        let tbr = item
            .get("tbr")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let abr = item
            .get("abr")
            .and_then(|v| v.as_f64())
            .unwrap_or(tbr);
        let explicit_size = item
            .get("filesize")
            .or_else(|| item.get("filesize_approx"))
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.round() as u64)))
            .filter(|&s| s > 0);
        let filesize_bytes = explicit_size.or_else(|| {
            if let Some(dur) = duration_sec
                && dur > 0
                && tbr > 1.0
            {
                Some(((tbr * 1000.0 / 8.0) * dur as f64) as u64)
            } else {
                None
            }
        });

        if has_video && let Some(h) = height {
            let high_fps = fps.unwrap_or(30) >= 50;
            let codec_short = short_codec_name(vcodec.as_deref());
            let mut rank = (tbr * 10.0) as u64;
            if ext == "mp4" || ext == "webm" {
                rank = rank.saturating_add(20_000);
            }
            if matches!(codec_short.as_str(), "h264" | "av1" | "vp9" | "hevc") {
                rank = rank.saturating_add(10_000);
            }
            if codec_short == "h264" {
                rank = rank.saturating_add(2_000);
            }
            if has_audio {
                rank = rank.saturating_add(500);
            }

            let mut parts = vec![format!("{}p", h)];
            if let Some(f) = fps {
                parts.push(format!("{}fps", f));
            }
            if !codec_short.is_empty() && codec_short != "none" {
                parts.push(codec_short);
            } else {
                parts.push(ext.clone());
            }
            if let Some(sz) = format_approx_size(filesize_bytes) {
                parts.push(sz);
            }
            let cand = RawCandidate {
                opt: MediaFormatOption {
                    label: parts.join(" · "),
                    format_id: fid.to_string(),
                    height: Some(h),
                    fps,
                    ext: ext.clone(),
                    vcodec,
                    acodec,
                    filesize_bytes,
                    has_audio,
                    is_audio_only: false,
                },
                score: rank,
                high_fps,
            };
            video_tiers
                .entry((h, high_fps))
                .and_modify(|cur| {
                    if cand.score > cur.score {
                        *cur = RawCandidate {
                            opt: cand.opt.clone(),
                            score: cand.score,
                            high_fps: cand.high_fps,
                        };
                    }
                })
                .or_insert(cand);
        } else if !has_video && has_audio {
            let codec_short = short_codec_name(acodec.as_deref());
            let mut rank = (abr * 100.0) as u64;
            if ext == "m4a" || ext == "webm" {
                rank = rank.saturating_add(5_000);
            }
            let mut parts = vec!["仅音频".to_string()];
            if !codec_short.is_empty() && codec_short != "none" {
                parts.push(codec_short);
            } else {
                parts.push(ext.clone());
            }
            if let Some(sz) = format_approx_size(filesize_bytes) {
                parts.push(sz);
            }
            let cand = RawCandidate {
                opt: MediaFormatOption {
                    label: parts.join(" · "),
                    format_id: fid.to_string(),
                    height: None,
                    fps: None,
                    ext,
                    vcodec,
                    acodec,
                    filesize_bytes,
                    has_audio: true,
                    is_audio_only: true,
                },
                score: rank,
                high_fps: false,
            };
            if best_audio
                .as_ref()
                .is_none_or(|(_, cur_rank)| rank > *cur_rank)
            {
                best_audio = Some((cand, rank));
            }
        }
    }

    let mut videos: Vec<RawCandidate> = video_tiers.into_values().collect();
    videos.sort_by(|a, b| {
        b.opt
            .height
            .unwrap_or(0)
            .cmp(&a.opt.height.unwrap_or(0))
            .then_with(|| b.high_fps.cmp(&a.high_fps))
            .then_with(|| b.score.cmp(&a.score))
    });
    videos.truncate(10);

    let mut formats: Vec<MediaFormatOption> = videos.into_iter().map(|c| c.opt).collect();
    if let Some((audio, _)) = best_audio {
        formats.push(audio.opt);
    }

    Ok(MediaProbeResult {
        title,
        duration_sec,
        cached: false,
        formats,
    })
}

fn configure_ytdlp_child_env(
    command: &mut Command,
    normalized_net_mode: &str,
    manual_proxy: Option<&str>,
    clean_env: &[(String, String)],
) {
    command.env_clear();
    for key in [
        "SystemRoot",
        "WINDIR",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "TEMP",
        "TMP",
        "HOME",
        "XDG_CACHE_HOME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        if let Ok(value) = std::env::var(key) {
            command.env(key, value);
        }
    }
    if normalized_net_mode == "system" {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
        ] {
            if let Ok(value) = std::env::var(key) {
                command.env(key, value);
            }
        }
    } else if normalized_net_mode == "manual" {
        if let Some(proxy) = manual_proxy.map(str::trim).filter(|s| !s.is_empty()) {
            let lower = proxy.to_ascii_lowercase();
            let env_keys: &[&str] = if lower.starts_with("http://") || lower.starts_with("https://") {
                &[
                    "HTTP_PROXY",
                    "HTTPS_PROXY",
                    "ALL_PROXY",
                    "http_proxy",
                    "https_proxy",
                    "all_proxy",
                ]
            } else {
                &["ALL_PROXY", "all_proxy"]
            };
            for key in env_keys {
                command.env(key, proxy);
            }
        }
    }
    command.envs(clean_env.iter().cloned());
}

fn should_use_ytdlp_http_chunk_size(page_url: &str) -> Option<&'static str> {
    let parsed = url::Url::parse(page_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "bilibili.com"
        || host.ends_with(".bilibili.com")
    {
        Some("10M")
    } else {
        None
    }
}

fn needs_chrome_tls_fallback(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "unexpected_eof_while_reading",
        "eof occurred in violation of protocol",
        "_ssl.c",
        "http error 403",
        "cloudflare",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn convert_native_probe_output(native: mdm_tools::NativeProbeOutput) -> MediaProbeResult {
    MediaProbeResult {
        title: native.title,
        duration_sec: native.duration_sec,
        cached: false,
        formats: native
            .formats
            .into_iter()
            .map(|f| MediaFormatOption {
                label: f.label,
                format_id: f.format_id,
                height: f.height,
                fps: f.fps,
                ext: f.ext,
                vcodec: f.vcodec,
                acodec: f.acodec,
                filesize_bytes: f.filesize_bytes,
                has_audio: f.has_audio,
                is_audio_only: f.is_audio_only,
            })
            .collect(),
    }
}

fn try_native_zero_process_probe(
    tokio_rt: &tokio::runtime::Runtime,
    page_url: &str,
    normalized_net_mode: &str,
    proxy_url: Option<&str>,
    cookies_file: Option<&str>,
    referer: Option<&str>,
) -> Option<MediaProbeResult> {
    tokio_rt
        .block_on(mdm_tools::probe_media_formats_native_async(
            page_url,
            normalized_net_mode,
            proxy_url,
            cookies_file,
            referer,
        ))
        .map(convert_native_probe_output)
}

fn probe_media_formats_with_locked_ytdlp(
    page_url: &str,
    normalized_net_mode: &str,
    proxy_url: Option<&str>,
    cookies_file: Option<&str>,
    cookies_from_browser: Option<&str>,
    referer: Option<&str>,
    cache: &ComponentVerificationCache,
) -> Result<MediaProbeResult, String> {
    let root = install_root();
    let manifest = load_manifest(&root).map_err(|e| e.message)?;
    let _set_id = manifest
        .verify_ready_for_execution_cached(&root, cache)
        .map_err(|e| format!("组件未就绪: {}", e.message))?;
    let ytdlp_bin = component_path(&manifest, &root, "yt-dlp")
        .ok_or_else(|| "COMPONENT_LOCK 缺少 yt-dlp 路径".to_string())?;
    let deno_fallback = if cfg!(windows) {
        "components/deno/deno.exe"
    } else {
        "components/deno/deno"
    };
    let deno_bin = mdm_tools::resolve_preferred_js_runtime(
        &root,
        &component_path(&manifest, &root, "quickjs")
            .or_else(|| component_path(&manifest, &root, "deno"))
            .unwrap_or_else(|| root.join(deno_fallback)),
    );
    let effective_manual_proxy = if normalized_net_mode == "manual" {
        proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_proxy_url_for_remote_dns)
    } else {
        None
    };
    let ytdlp_proxy_arg = match normalized_net_mode {
        "direct" => Some(""),
        "manual" => Some(effective_manual_proxy.as_deref().unwrap_or("")),
        _ => None,
    };
    let cookies_path = cookies_file
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let effective_cookies_file = cookies_path.as_deref().filter(|p| p.is_file());
    let cookies_browser = cookies_from_browser
        .and_then(mdm_tools::validate_cookies_browser);
    let run_probe_once = |impersonate_chrome: bool| -> Result<(bool, Vec<String>, String), String> {
        let spec = build_ytdlp_probe_command(
            &ytdlp_bin,
            &deno_bin,
            YtdlpCommandOptions {
                proxy_arg: ytdlp_proxy_arg,
                cookies_file: effective_cookies_file,
                cookies_from_browser: cookies_browser,
                referer,
                impersonate_chrome,
                legacy_ssl: true,
                ..Default::default()
            },
            page_url,
        )
        .map_err(|e| e.message)?;

        let mut command = Command::new(&spec.executable);
        apply_no_window(&mut command);
        command.args(&spec.args);
        configure_ytdlp_child_env(
            &mut command,
            normalized_net_mode,
            effective_manual_proxy.as_deref(),
            &spec.clean_env,
        );
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = ManagedChild::spawn(&mut command)
            .map_err(|e| format!("启动 yt-dlp 探测失败: {}", e))?;
        let stdout = child.take_stdout().expect("stdout piped");
        let stderr = child.take_stderr().expect("stderr piped");

        let stdout_thread = thread::spawn(move || {
            let mut lines = Vec::new();
            read_lossy_lines(stdout, |line| {
                if !line.trim().is_empty() {
                    lines.push(line);
                }
            });
            lines
        });
        let stderr_thread = thread::spawn(move || {
            let mut lines = Vec::new();
            read_lossy_lines(stderr, |line| {
                if !line.trim().is_empty() {
                    lines.push(line);
                }
            });
            lines.join("\n")
        });

        let deadline = Instant::now() + Duration::from_secs(25);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        child.kill_tree();
                        let _ = stdout_thread.join();
                        let _ = stderr_thread.join();
                        return Err("分辨率探测超时（已保留预设分辨率供选择）".to_string());
                    }
                    thread::sleep(Duration::from_millis(40));
                }
                Err(e) => {
                    child.kill_tree();
                    return Err(format!("等待探测进程失败: {}", e));
                }
            }
        };
        let out_lines = stdout_thread.join().unwrap_or_default();
        let err_text = stderr_thread.join().unwrap_or_default();
        Ok((status.success(), out_lines, err_text))
    };

    let (mut ok, mut out_lines, mut err_text) = run_probe_once(false)?;
    if !ok && needs_chrome_tls_fallback(&err_text) {
        (ok, out_lines, err_text) = run_probe_once(true)?;
    }
    if !ok {
        let (cat, _) = classify_ytdlp_stderr(&err_text);
        if cat == mdm_tools::YtDlpErrorCategory::BotBlocked {
            return Err("目标站点触发人机验证，请在扩展弹窗点击「同步当前站点 Cookies」后重试".to_string());
        }
        let short_err = err_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("yt-dlp 探测退出非零");
        return Err(short_err.to_string());
    }
    let json_line = out_lines
        .into_iter()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| "yt-dlp 未输出有效的格式 JSON".to_string())?;
    parse_ytdlp_formats_json(&json_line)
}

fn is_known_media_or_temp_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "webm"
            | "mkv"
            | "mov"
            | "m4a"
            | "m4v"
            | "m4s"
            | "mp3"
            | "aac"
            | "flac"
            | "opus"
            | "ogg"
            | "wav"
            | "flv"
            | "ts"
            | "avi"
            | "bin"
            | "part"
            | "ytdl"
    )
}

fn output_stem(file_name_hint: &str) -> &str {
    file_name_hint
        .rsplit_once('.')
        .filter(|(stem, ext)| !stem.is_empty() && is_known_media_or_temp_ext(ext))
        .map(|(stem, _)| stem)
        .unwrap_or(file_name_hint)
}

/// Empty output directory falls back to a `Downloads` sub-folder next to the executable.
fn resolve_output_dir(requested: Option<&str>, root: &Path) -> PathBuf {
    match requested.map(str::trim) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => root.join("Downloads"),
    }
}

fn output_template(request: &StartRequest, out_dir: &Path) -> String {
    let raw_base = out_dir.join(output_stem(&request.file_name_hint));
    let escaped_base = raw_base.to_string_lossy().replace('%', "%%");
    format!("{}.%(ext)s", escaped_base)
}

/// yt-dlp intermediate track files look like `<stem>.f399.mp4`, `<stem>.f251-drc.webm`,
/// `<stem>.fdash_h264-1080p.mp4`, or `<stem>.fhls-audio.m4a`; merged output keeps `<stem>.<ext>`.
fn is_fragment(name: &str, stem: &str) -> bool {
    let prefix = format!("{}.f", stem);
    let Some(rest) = name.strip_prefix(&prefix) else {
        return false;
    };
    let Some((format_id, ext)) = rest.rsplit_once('.') else {
        return false;
    };
    !format_id.is_empty()
        && is_known_media_or_temp_ext(ext)
        && format_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.'))
}

fn read_lossy_lines<R: std::io::Read, F: FnMut(String)>(reader: R, mut on_line: F) {
    let mut br = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match br.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                while buf.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
                    buf.pop();
                }
                on_line(String::from_utf8_lossy(&buf).into_owned());
            }
        }
    }
}

/// Splits stream output on both `\n` and `\r` so FFmpeg carriage-return progress updates arrive immediately.
fn read_lossy_segments<R: Read, F: FnMut(String)>(mut reader: R, mut on_segment: F) {
    let mut chunk = [0u8; 4096];
    let mut acc = Vec::new();
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => {
                if !acc.is_empty() {
                    on_segment(String::from_utf8_lossy(&acc).into_owned());
                    acc.clear();
                }
                break;
            }
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !acc.is_empty() {
                            on_segment(String::from_utf8_lossy(&acc).into_owned());
                            acc.clear();
                        }
                    } else {
                        acc.push(b);
                    }
                }
            }
        }
    }
}

fn apply_no_window(_cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        _cmd.creation_flags(0x0800_0000);
    }
}

fn probe_has_audio(ffprobe: &Path, file: &Path) -> bool {
    if let Some(summary) = mdm_tools::inspect_container_tracks(file) {
        return summary.has_audio;
    }
    let mut cmd = Command::new(ffprobe);
    cmd.args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0"])
        .arg(file);
    apply_no_window(&mut cmd);
    cmd.output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line.trim() == "audio")
        })
        .unwrap_or(false)
}

/// Verifies the merged output, removes yt-dlp fragments kept by `--keep-video`,
/// and returns `(summary_line, final_path)`.
fn finalize_output(
    out_dir: &Path,
    file_name_hint: &str,
    ffprobe: &Path,
) -> Result<(String, PathBuf), String> {
    let stem = output_stem(file_name_hint);
    let entries = std::fs::read_dir(out_dir)
        .map_err(|err| format!("读取输出目录失败: {}", err))?;
    let mut candidates = Vec::new();
    let mut fragments = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(stem) {
            continue;
        }
        if is_fragment(&name, stem) {
            fragments.push(entry.path());
            continue;
        }
        let ext = name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            ext.as_str(),
            "mp4" | "webm" | "mkv" | "mov" | "m4a" | "mp3" | "flac" | "opus"
        ) {
            candidates.push(entry.path());
        }
    }
    if candidates.is_empty() {
        let exact = out_dir.join(stem);
        if exact.is_file() && std::fs::metadata(&exact).is_ok_and(|m| m.len() > 0) {
            candidates.push(exact);
        }
    }
    let final_path = candidates
        .into_iter()
        .max_by_key(|path| std::fs::metadata(path).and_then(|m| m.modified()).ok())
        .ok_or_else(|| format!("未在 {} 找到合并成品", out_dir.display()))?;
    let has_audio = probe_has_audio(ffprobe, &final_path);
    let mut removed = 0usize;
    for fragment in fragments {
        if std::fs::remove_file(&fragment).is_ok() {
            removed += 1;
        }
    }
    let summary = format!(
        "下载完成: {} | 音轨: {} | 已清理 {} 个中间文件",
        final_path.display(),
        if has_audio { "有" } else { "无" },
        removed
    );
    Ok((summary, final_path))
}

fn handle_native_http_request(
    request: StartRequest,
    event_tx: &WorkerEventSender,
    log_store: &Arc<SiteLogStore>,
    rate_limiter: &SharedRateLimiter,
    tokio_rt: &Arc<tokio::runtime::Runtime>,
    cancel_flag: &Arc<AtomicBool>,
) {
    let dialogue = Arc::new(log_store.open_attempt(
        &request.task_id,
        &request.attempt_id,
        &request.page_url,
        "http_native",
    ));
    dialogue.record(
        "attempt_started",
        SiteDialogueDetails {
            hint_for_ai: Some("Native HTTP multi-segment transfer starting".to_string()),
            ..Default::default()
        },
    );

    if cancel_flag.load(Ordering::Acquire) {
        dialogue.finish("cancelled", Some("Cancelled"), Some("Cancelled before launch"));
        let _ = event_tx.send(WorkerEvent::Cancelled {
            task_id: request.task_id,
            attempt_id: request.attempt_id,
        });
        return;
    }

    let root = install_root();
    let out_dir = resolve_output_dir(request.output_dir.as_deref(), &root);
    let mut cfg = TransferConfig::new(
        request.task_id.clone(),
        request.page_url.clone(),
        out_dir.clone(),
        request.file_name_hint.clone(),
    );
    cfg.max_connections = request
        .max_connections
        .clamp(1, mdm_engine::HARD_MAX_CONNECTIONS);
    cfg.network_mode = normalize_network_mode(&request.network_mode);
    cfg.proxy_url = request.proxy_url.clone();
    cfg.compute_sha256 = cfg.expected_sha256.is_some();
    if let Some(r) = request
        .referer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.extra_headers
            .insert("Referer".to_string(), r.to_string());
        cfg.extra_headers.insert(
            "User-Agent".to_string(),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
        );
    }

    let net_note = match cfg.effective_proxy_url() {
        Some(p) => format!("{} ({})", cfg.network_mode, redact_proxy_url(p)),
        None => cfg.network_mode.clone(),
    };

    log(
        event_tx,
        &request.task_id,
        format!(
            "启动原生 HTTP 多段引擎 (并发连接={}, 网络={})，保存目录: {}",
            cfg.max_connections,
            net_note,
            out_dir.display()
        ),
    );

    let prog_tx = event_tx.clone();
    let prog_task_id = request.task_id.clone();
    let prog_attempt_id = request.attempt_id.clone();
    let dialogue_cb = Arc::clone(&dialogue);

    let outcome = tokio_rt.block_on(execute_http_download(
        cfg,
        rate_limiter.clone(),
        Arc::clone(cancel_flag),
        move |p| {
            let _ = prog_tx.send(WorkerEvent::Progress {
                task_id: prog_task_id.clone(),
                attempt_id: prog_attempt_id.clone(),
                bytes: p.bytes_received,
                total_bytes: p.total_bytes,
                speed_bps: p.speed_bps,
            });
        },
        move |rec| {
            dialogue_cb.record(
                &rec.event,
                SiteDialogueDetails {
                    method: rec.method,
                    url: Some(rec.url),
                    segment_id: rec.segment_id,
                    status_code: rec.status_code,
                    req_headers: rec.req_headers,
                    resp_headers: rec.resp_headers,
                    latency_ms: rec.latency_ms,
                    bytes_transferred: rec.bytes_transferred,
                    body_preview: None,
                    error_code: rec.error_code,
                    hint_for_ai: rec.hint_for_ai,
                },
            );
        },
    ));

    match outcome {
        Ok(res) => {
            let final_str = res.final_path.to_string_lossy().to_string();
            let sha_note = if res.sha256.is_empty() {
                "skipped".to_string()
            } else {
                format!("{}...", res.sha256.chars().take(12).collect::<String>())
            };
            let summary = format!(
                "原生 HTTP 下载完成: {} | {} B | 多段={} | 断点续传={} B | SHA256={}",
                final_str,
                res.bytes_received,
                res.used_multi_segment,
                res.resumed_from_bytes,
                sha_note
            );
            log(event_tx, &request.task_id, summary.clone());
            dialogue.finish("completed", None, Some(&summary));
            let _ = event_tx.send(WorkerEvent::Completed {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
                final_path: Some(final_str),
            });
        }
        Err(err) if err.code == ErrorCode::Cancelled => {
            dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
            log(event_tx, &request.task_id, "原生 HTTP 任务已暂停并保存断点");
            let _ = event_tx.send(WorkerEvent::Cancelled {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
            });
        }
        Err(err) => {
            let code_str = format!("{:?}", err.code);
            dialogue.finish("failed", Some(&code_str), Some(&err.message));
            log(event_tx, &request.task_id, format!("{}: {}", code_str, err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
        }
    }
}

fn handle_native_ftp_request(
    request: StartRequest,
    event_tx: &WorkerEventSender,
    log_store: &Arc<SiteLogStore>,
    rate_limiter: &SharedRateLimiter,
    tokio_rt: &Arc<tokio::runtime::Runtime>,
    cancel_flag: &Arc<AtomicBool>,
) {
    let dialogue = Arc::new(log_store.open_attempt(
        &request.task_id,
        &request.attempt_id,
        &request.page_url,
        "ftp_native",
    ));
    dialogue.record(
        "attempt_started",
        SiteDialogueDetails {
            hint_for_ai: Some("Native FTP/FTPS transfer starting".to_string()),
            ..Default::default()
        },
    );

    if cancel_flag.load(Ordering::Acquire) {
        dialogue.finish("cancelled", Some("Cancelled"), Some("Cancelled before launch"));
        let _ = event_tx.send(WorkerEvent::Cancelled {
            task_id: request.task_id,
            attempt_id: request.attempt_id,
        });
        return;
    }

    let root = install_root();
    let out_dir = resolve_output_dir(request.output_dir.as_deref(), &root);
    let mut cfg = FtpTransferConfig::new(
        request.task_id.clone(),
        request.page_url.clone(),
        out_dir.clone(),
        request.file_name_hint.clone(),
    );
    cfg.compute_sha256 = cfg.expected_sha256.is_some();

    log(
        event_tx,
        &request.task_id,
        format!(
            "启动原生 FTP/FTPS 引擎 ({})，保存目录: {}",
            mdm_ipc::redact_sensitive_url(&request.page_url),
            out_dir.display()
        ),
    );

    let prog_tx = event_tx.clone();
    let prog_task_id = request.task_id.clone();
    let prog_attempt_id = request.attempt_id.clone();
    let dialogue_cb = Arc::clone(&dialogue);

    let outcome = tokio_rt.block_on(execute_ftp_download(
        cfg,
        rate_limiter.clone(),
        Arc::clone(cancel_flag),
        move |p| {
            let _ = prog_tx.send(WorkerEvent::Progress {
                task_id: prog_task_id.clone(),
                attempt_id: prog_attempt_id.clone(),
                bytes: p.bytes_received,
                total_bytes: p.total_bytes,
                speed_bps: p.speed_bps,
            });
        },
        move |rec| {
            dialogue_cb.record(
                &rec.event,
                SiteDialogueDetails {
                    method: rec.method,
                    url: Some(rec.url),
                    segment_id: rec.segment_id,
                    status_code: rec.status_code,
                    req_headers: rec.req_headers,
                    resp_headers: rec.resp_headers,
                    latency_ms: rec.latency_ms,
                    bytes_transferred: rec.bytes_transferred,
                    body_preview: None,
                    error_code: rec.error_code,
                    hint_for_ai: rec.hint_for_ai,
                },
            );
        },
    ));

    match outcome {
        Ok(res) => {
            let final_str = res.final_path.to_string_lossy().to_string();
            let sha_note = if res.sha256.is_empty() {
                "skipped".to_string()
            } else {
                format!("{}...", res.sha256.chars().take(12).collect::<String>())
            };
            let summary = format!(
                "原生 FTP/FTPS 下载完成 ({:?}): {} | {} B | 断点续传={} B | SHA256={}",
                res.security,
                final_str,
                res.bytes_received,
                res.resumed_from_bytes,
                sha_note
            );
            log(event_tx, &request.task_id, summary.clone());
            dialogue.finish("completed", None, Some(&summary));
            let _ = event_tx.send(WorkerEvent::Completed {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
                final_path: Some(final_str),
            });
        }
        Err(err) if err.code == ErrorCode::Cancelled => {
            dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
            log(event_tx, &request.task_id, "原生 FTP/FTPS 任务已暂停并保存断点");
            let _ = event_tx.send(WorkerEvent::Cancelled {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
            });
        }
        Err(err) => {
            let code_str = format!("{:?}", err.code);
            dialogue.finish("failed", Some(&code_str), Some(&err.message));
            log(event_tx, &request.task_id, format!("{}: {}", code_str, err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
        }
    }
}

enum RunOnceOutcome {
    Finished {
        success: bool,
        stderr: String,
        stdout_lines: Vec<String>,
    },
    Cancelled,
}

fn handle_huggingface_request(
    request: StartRequest,
    event_tx: &WorkerEventSender,
    log_store: &Arc<SiteLogStore>,
    rate_limiter: &SharedRateLimiter,
    tokio_rt: &Arc<tokio::runtime::Runtime>,
    cancel_flag: &Arc<AtomicBool>,
) {
    let target = if let Some(ref meta) = request.hf_source {
        mdm_tools::HfTarget {
            repo_id: meta.repo_id.clone(),
            repo_type: mdm_tools::HfRepoType::parse_str(&meta.repo_type),
            revision: meta.revision.clone(),
            endpoint: meta.endpoint.clone(),
            subpath: None,
            single_file: false,
        }
    } else if let Some(t) =
        mdm_tools::parse_hf_target(&request.page_url, mdm_tools::DEFAULT_HF_ENDPOINT)
    {
        t
    } else {
        fail(
            event_tx,
            &request.task_id,
            &request.attempt_id,
            ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: format!("Invalid Hugging Face target: {}", request.page_url),
                retryable: false,
                retry_after_ms: None,
            },
        );
        return;
    };

    let dialogue = Arc::new(log_store.open_attempt(
        &request.task_id,
        &request.attempt_id,
        &format!("{}/{}", target.endpoint.trim_end_matches('/'), target.repo_id),
        "huggingface",
    ));
    dialogue.record(
        "attempt_started",
        SiteDialogueDetails {
            hint_for_ai: Some("Starting Hugging Face multi-file download".to_string()),
            ..Default::default()
        },
    );

    if cancel_flag.load(Ordering::Acquire) {
        dialogue.finish("cancelled", Some("Cancelled"), Some("Cancelled before launch"));
        let _ = event_tx.send(WorkerEvent::Cancelled {
            task_id: request.task_id,
            attempt_id: request.attempt_id,
        });
        return;
    }

    let root = install_root();
    let base_out_dir = resolve_output_dir(request.output_dir.as_deref(), &root);
    let safe_repo_dir_name = target.repo_id.replace(['/', '\\', ':'], "__");
    let repo_dir = base_out_dir.join(&safe_repo_dir_name);
    if let Err(e) = std::fs::create_dir_all(&repo_dir) {
        fail(
            event_tx,
            &request.task_id,
            &request.attempt_id,
            ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to create HF repo directory: {}", e),
                retryable: false,
                retry_after_ms: None,
            },
        );
        return;
    }

    let mut sub_files = request.hf_sub_files.clone();
    if sub_files.is_empty() {
        log(
            event_tx,
            &request.task_id,
            format!(
                "正在解析 Hugging Face 仓库文件列表: {}@{} ({})",
                target.repo_id, target.revision, target.endpoint
            ),
        );
        let fetched = tokio_rt.block_on(mdm_tools::fetch_hf_repo_files(
            &target,
            request.hf_token.as_deref(),
            &request.network_mode,
            request.proxy_url.as_deref(),
        ));
        let remote_files = match fetched {
            Ok(list) => list,
            Err(err) => {
                dialogue.finish("failed", Some(&format!("{:?}", err.code)), Some(&err.message));
                log(event_tx, &request.task_id, format!("{:?}: {}", err.code, err.message));
                fail(event_tx, &request.task_id, &request.attempt_id, err);
                return;
            }
        };
        let (inc, exc) = request
            .hf_source
            .as_ref()
            .map(|m| (m.include_globs.as_slice(), m.exclude_globs.as_slice()))
            .unwrap_or((&[], &[]));
        let filtered = mdm_tools::filter_hf_files(remote_files, inc, exc);
        if filtered.is_empty() {
            let err = ErrorDetail {
                code: ErrorCode::NotFound,
                message: "Hugging Face 仓库中未匹配到符合过滤条件的文件".to_string(),
                retryable: false,
                retry_after_ms: None,
            };
            dialogue.finish("failed", Some("NotFound"), Some(&err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
            return;
        }
        sub_files = filtered
            .into_iter()
            .map(|f| HfSubFileRecord {
                rel_path: f.path,
                size_bytes: f.size_bytes,
                lfs_sha256: f.lfs_sha256,
                completed: false,
            })
            .collect();
        let total_bytes: u64 = sub_files.iter().map(|s| s.size_bytes).sum();
        let _ = event_tx.send(WorkerEvent::HfSubFilesUpdated {
            task_id: request.task_id.clone(),
            attempt_id: request.attempt_id.clone(),
            sub_files: sub_files.clone(),
            total_bytes,
            completed_paths: Vec::new(),
        });
    }

    const HF_SMALL_FILE_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
    const HF_SMALL_FILE_CONCURRENCY: usize = 8;

    let total_bytes: u64 = sub_files.iter().map(|s| s.size_bytes).sum();
    let mut completed_bytes = 0u64;
    let mut completed_paths: Vec<String> = Vec::new();
    let mut small_indices: Vec<usize> = Vec::new();
    let mut large_indices: Vec<usize> = Vec::new();

    for idx in 0..sub_files.len() {
        if let Err(err) = mdm_tools::validate_hf_rel_path(&sub_files[idx].rel_path) {
            dialogue.finish("failed", Some("InvalidRequest"), Some(&err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
            return;
        }
        let rel = &sub_files[idx].rel_path;
        let expected_size = sub_files[idx].size_bytes;
        let dest_path = repo_dir.join(rel);
        if sub_files[idx].completed
            && dest_path.is_file()
            && dest_path.metadata().ok().map(|m| m.len()) == Some(expected_size)
        {
            completed_bytes = completed_bytes.saturating_add(expected_size);
            completed_paths.push(dest_path.to_string_lossy().to_string());
            continue;
        }
        if expected_size <= HF_SMALL_FILE_THRESHOLD_BYTES {
            small_indices.push(idx);
        } else {
            large_indices.push(idx);
        }
    }

    // Phase 1: Concurrent small-file pipeline (up to 8 parallel single-stream downloads sharing pooled TLS/keep-alive).
    if !small_indices.is_empty() {
        let shared_done = Arc::new(std::sync::atomic::AtomicU64::new(completed_bytes));
        let last_emit = Arc::new(std::sync::Mutex::new(Instant::now()));
        let mut prepared = Vec::with_capacity(small_indices.len());
        for idx in small_indices {
            let rel = sub_files[idx].rel_path.clone();
            let dest_path = repo_dir.join(&rel);
            let sub_out_dir = dest_path.parent().unwrap_or(&repo_dir).to_path_buf();
            if let Err(e) = std::fs::create_dir_all(&sub_out_dir) {
                let err = ErrorDetail {
                    code: ErrorCode::DiskFull,
                    message: format!("Failed to create sub-directory {}: {}", sub_out_dir.display(), e),
                    retryable: false,
                    retry_after_ms: None,
                };
                dialogue.finish("failed", Some("DiskFull"), Some(&err.message));
                fail(event_tx, &request.task_id, &request.attempt_id, err);
                return;
            }
            let sub_filename = dest_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "file.bin".to_string());
            let download_url = mdm_tools::build_hf_resolve_url(
                &target.endpoint,
                target.repo_type,
                &target.repo_id,
                &target.revision,
                &rel,
            );
            let mut cfg = TransferConfig::new(
                format!("{}-sub-{}", request.task_id, idx),
                download_url,
                sub_out_dir,
                sub_filename,
            );
            cfg.max_connections = 1;
            cfg.network_mode = request.network_mode.clone();
            cfg.proxy_url = request.proxy_url.clone();
            cfg.expected_sha256 = sub_files[idx].lfs_sha256.clone();
            cfg.compute_sha256 = cfg.expected_sha256.is_some();
            cfg.collision_policy = mdm_ipc::CollisionPolicy::Overwrite;
            if let Some(tok) = request
                .hf_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cfg.extra_headers
                    .insert("Authorization".to_string(), format!("Bearer {}", tok));
            }
            prepared.push((idx, cfg));
        }

        let batch_res: Result<Vec<(usize, mdm_engine::TransferResult)>, ErrorDetail> =
            tokio_rt.block_on(async {
                let sem = Arc::new(tokio::sync::Semaphore::new(HF_SMALL_FILE_CONCURRENCY));
                let mut js = tokio::task::JoinSet::new();
                for (idx, cfg) in prepared {
                    let permit = sem.clone().acquire_owned().await.unwrap();
                    let lim = rate_limiter.clone();
                    let cf = Arc::clone(cancel_flag);
                    let prog_tx = event_tx.clone();
                    let prog_task_id = request.task_id.clone();
                    let prog_attempt_id = request.attempt_id.clone();
                    let done_ref = Arc::clone(&shared_done);
                    let emit_ref = Arc::clone(&last_emit);
                    let dlg_cb = Arc::clone(&dialogue);
                    js.spawn(async move {
                        let _permit = permit;
                        let last_file_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                        let lfb = Arc::clone(&last_file_bytes);
                        let res = execute_http_download(
                            cfg,
                            lim,
                            cf,
                            move |p| {
                                let prev = lfb.swap(p.bytes_received, Ordering::Relaxed);
                                let delta = p.bytes_received.saturating_sub(prev);
                                let cur = done_ref.fetch_add(delta, Ordering::Relaxed) + delta;
                                if let Ok(mut guard) = emit_ref.try_lock()
                                    && guard.elapsed() >= Duration::from_millis(120)
                                {
                                    *guard = Instant::now();
                                    let _ = prog_tx.send(WorkerEvent::Progress {
                                        task_id: prog_task_id.clone(),
                                        attempt_id: prog_attempt_id.clone(),
                                        bytes: cur,
                                        total_bytes: Some(total_bytes),
                                        speed_bps: p.speed_bps,
                                    });
                                }
                            },
                            move |rec| {
                                dlg_cb.record(
                                    &rec.event,
                                    SiteDialogueDetails {
                                        method: rec.method,
                                        url: Some(rec.url),
                                        segment_id: rec.segment_id,
                                        status_code: rec.status_code,
                                        req_headers: rec.req_headers,
                                        resp_headers: rec.resp_headers,
                                        latency_ms: rec.latency_ms,
                                        bytes_transferred: rec.bytes_transferred,
                                        body_preview: None,
                                        error_code: rec.error_code,
                                        hint_for_ai: rec.hint_for_ai,
                                    },
                                );
                            },
                        )
                        .await;
                        (idx, res)
                    });
                }

                let mut done_list = Vec::new();
                while let Some(joined) = js.join_next().await {
                    match joined {
                        Ok((idx, Ok(res))) => done_list.push((idx, res)),
                        Ok((_, Err(err))) => {
                            js.abort_all();
                            return Err(err);
                        }
                        Err(e) => {
                            js.abort_all();
                            return Err(ErrorDetail {
                                code: ErrorCode::InternalError,
                                message: format!("HF sub-file task panicked: {}", e),
                                retryable: false,
                                retry_after_ms: None,
                            });
                        }
                    }
                }
                Ok(done_list)
            });

        match batch_res {
            Ok(done_list) => {
                for (idx, res) in done_list {
                    sub_files[idx].completed = true;
                    completed_bytes = completed_bytes.saturating_add(res.bytes_received);
                    completed_paths.push(res.final_path.to_string_lossy().to_string());
                }
                let _ = event_tx.send(WorkerEvent::HfSubFilesUpdated {
                    task_id: request.task_id.clone(),
                    attempt_id: request.attempt_id.clone(),
                    sub_files: sub_files.clone(),
                    total_bytes,
                    completed_paths: completed_paths.clone(),
                });
            }
            Err(err) if err.code == ErrorCode::Cancelled => {
                dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
                let _ = event_tx.send(WorkerEvent::Cancelled {
                    task_id: request.task_id,
                    attempt_id: request.attempt_id,
                });
                return;
            }
            Err(err) => {
                dialogue.finish("failed", Some(&format!("{:?}", err.code)), Some(&err.message));
                log(event_tx, &request.task_id, format!("{:?}: {}", err.code, err.message));
                fail(event_tx, &request.task_id, &request.attempt_id, err);
                return;
            }
        }
    }

    // Phase 2: Multi-segment large LFS shards (> 4 MiB) using full requested connection count.
    for idx in large_indices {
        if cancel_flag.load(Ordering::Acquire) {
            dialogue.finish("cancelled", Some("Cancelled"), Some("Paused between HF sub-files"));
            let _ = event_tx.send(WorkerEvent::Cancelled {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
            });
            return;
        }
        let rel = sub_files[idx].rel_path.clone();
        let expected_size = sub_files[idx].size_bytes;
        let dest_path = repo_dir.join(&rel);
        let sub_out_dir = dest_path.parent().unwrap_or(&repo_dir).to_path_buf();
        if let Err(e) = std::fs::create_dir_all(&sub_out_dir) {
            let err = ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to create sub-directory {}: {}", sub_out_dir.display(), e),
                retryable: false,
                retry_after_ms: None,
            };
            dialogue.finish("failed", Some("DiskFull"), Some(&err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
            return;
        }
        let sub_filename = dest_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file.bin".to_string());
        let download_url = mdm_tools::build_hf_resolve_url(
            &target.endpoint,
            target.repo_type,
            &target.repo_id,
            &target.revision,
            &rel,
        );
        let mut cfg = TransferConfig::new(
            format!("{}-sub-{}", request.task_id, idx),
            download_url,
            sub_out_dir,
            sub_filename,
        );
        cfg.max_connections = request.max_connections;
        cfg.network_mode = request.network_mode.clone();
        cfg.proxy_url = request.proxy_url.clone();
        cfg.expected_sha256 = sub_files[idx].lfs_sha256.clone();
        cfg.compute_sha256 = cfg.expected_sha256.is_some();
        cfg.collision_policy = mdm_ipc::CollisionPolicy::Overwrite;
        if let Some(tok) = request
            .hf_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.extra_headers
                .insert("Authorization".to_string(), format!("Bearer {}", tok));
        }

        let prog_tx = event_tx.clone();
        let prog_task_id = request.task_id.clone();
        let prog_attempt_id = request.attempt_id.clone();
        let base_done = completed_bytes;
        let dialogue_cb = Arc::clone(&dialogue);

        log(
            event_tx,
            &request.task_id,
            format!(
                "HF 大文件 [{}/{}]: {} ({} B)",
                idx + 1,
                sub_files.len(),
                rel,
                expected_size
            ),
        );

        let outcome = tokio_rt.block_on(execute_http_download(
            cfg,
            rate_limiter.clone(),
            Arc::clone(cancel_flag),
            move |p| {
                let _ = prog_tx.send(WorkerEvent::Progress {
                    task_id: prog_task_id.clone(),
                    attempt_id: prog_attempt_id.clone(),
                    bytes: base_done.saturating_add(p.bytes_received),
                    total_bytes: Some(total_bytes),
                    speed_bps: p.speed_bps,
                });
            },
            move |rec| {
                dialogue_cb.record(
                    &rec.event,
                    SiteDialogueDetails {
                        method: rec.method,
                        url: Some(rec.url),
                        segment_id: rec.segment_id,
                        status_code: rec.status_code,
                        req_headers: rec.req_headers,
                        resp_headers: rec.resp_headers,
                        latency_ms: rec.latency_ms,
                        bytes_transferred: rec.bytes_transferred,
                        body_preview: None,
                        error_code: rec.error_code,
                        hint_for_ai: rec.hint_for_ai,
                    },
                );
            },
        ));

        match outcome {
            Ok(res) => {
                sub_files[idx].completed = true;
                completed_bytes = completed_bytes.saturating_add(res.bytes_received);
                completed_paths.push(res.final_path.to_string_lossy().to_string());
                let _ = event_tx.send(WorkerEvent::HfSubFilesUpdated {
                    task_id: request.task_id.clone(),
                    attempt_id: request.attempt_id.clone(),
                    sub_files: sub_files.clone(),
                    total_bytes,
                    completed_paths: completed_paths.clone(),
                });
            }
            Err(err) if err.code == ErrorCode::Cancelled => {
                dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
                let _ = event_tx.send(WorkerEvent::Cancelled {
                    task_id: request.task_id,
                    attempt_id: request.attempt_id,
                });
                return;
            }
            Err(err) => {
                dialogue.finish("failed", Some(&format!("{:?}", err.code)), Some(&err.message));
                log(event_tx, &request.task_id, format!("{:?}: {}", err.code, err.message));
                fail(event_tx, &request.task_id, &request.attempt_id, err);
                return;
            }
        }
    }

    let final_str = repo_dir.to_string_lossy().to_string();
    let summary = format!(
        "Hugging Face 仓库下载完成: {} | {} 个文件 | {} B",
        final_str,
        sub_files.len(),
        completed_bytes
    );
    log(event_tx, &request.task_id, summary.clone());
    dialogue.finish("completed", None, Some(&summary));
    let _ = event_tx.send(WorkerEvent::Completed {
        task_id: request.task_id,
        attempt_id: request.attempt_id,
        final_path: Some(final_str),
    });
}

fn handle_bittorrent_request(
    request: StartRequest,
    event_tx: &WorkerEventSender,
    log_store: &Arc<SiteLogStore>,
    rate_limiter: &SharedRateLimiter,
    tokio_rt: &Arc<tokio::runtime::Runtime>,
    cancel_flag: &Arc<AtomicBool>,
) {
    let dialogue = Arc::new(log_store.open_attempt(
        &request.task_id,
        &request.attempt_id,
        &request.page_url,
        "bittorrent",
    ));
    let root = install_root();
    let out_dir = resolve_output_dir(request.output_dir.as_deref(), &root);
    let mut cfg = mdm_engine::BtTransferConfig::new(request.page_url.clone(), out_dir);
    cfg.enable_dht = true;
    let prog_tx = event_tx.clone();
    let tid = request.task_id.clone();
    let aid = request.attempt_id.clone();
    let outcome = tokio_rt.block_on(mdm_engine::execute_bt_download(
        cfg,
        rate_limiter.clone(),
        Arc::clone(cancel_flag),
        move |p| {
            let _ = prog_tx.send(WorkerEvent::Progress {
                task_id: tid.clone(),
                attempt_id: aid.clone(),
                bytes: p.bytes_received,
                total_bytes: p.total_bytes,
                speed_bps: p.speed_bps,
            });
        },
    ));
    match outcome {
        Ok(res) => {
            let final_str = res.final_path.to_string_lossy().to_string();
            dialogue.finish("completed", None, Some(&final_str));
            let _ = event_tx.send(WorkerEvent::Completed {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
                final_path: Some(final_str),
            });
        }
        Err(err) if err.code == ErrorCode::Cancelled => {
            dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
            let _ = event_tx.send(WorkerEvent::Cancelled {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
            });
        }
        Err(err) => {
            dialogue.finish("failed", Some(&format!("{:?}", err.code)), Some(&err.message));
            log(event_tx, &request.task_id, format!("{:?}: {}", err.code, err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
        }
    }
}

fn handle_request(
    request: StartRequest,
    event_tx: &WorkerEventSender,
    log_store: &Arc<SiteLogStore>,
    cache: &Arc<ComponentVerificationCache>,
    rate_limiter: &SharedRateLimiter,
    tokio_rt: &Arc<tokio::runtime::Runtime>,
    cancel_flag: &Arc<AtomicBool>,
) {
    if request
        .audio_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| s.starts_with("http://") || s.starts_with("https://"))
    {
        handle_native_dash_pair_request(
            request,
            event_tx,
            log_store,
            rate_limiter,
            tokio_rt,
            cancel_flag,
        );
        return;
    }
    let engine = select_download_engine(
        &request.page_url,
        request.media_intent.as_ref(),
        request.engine_mode,
    );
    if engine == "native_http" {
        handle_native_http_request(
            request,
            event_tx,
            log_store,
            rate_limiter,
            tokio_rt,
            cancel_flag,
        );
        return;
    }
    if engine == "native_ftp" {
        handle_native_ftp_request(
            request,
            event_tx,
            log_store,
            rate_limiter,
            tokio_rt,
            cancel_flag,
        );
        return;
    }
    if engine == "huggingface" {
        handle_huggingface_request(
            request,
            event_tx,
            log_store,
            rate_limiter,
            tokio_rt,
            cancel_flag,
        );
        return;
    }
    if engine == "bittorrent" {
        handle_bittorrent_request(
            request,
            event_tx,
            log_store,
            rate_limiter,
            tokio_rt,
            cancel_flag,
        );
        return;
    }

    let dialogue = Arc::new(log_store.open_attempt(
        &request.task_id,
        &request.attempt_id,
        &request.page_url,
        "ytdlp",
    ));
    dialogue.record(
        "attempt_started",
        SiteDialogueDetails {
            hint_for_ai: Some("Worker picked up task attempt".to_string()),
            ..Default::default()
        },
    );

    if cancel_flag.load(Ordering::Acquire) {
        dialogue.finish("cancelled", Some("Cancelled"), Some("Cancelled before launch"));
        let _ = event_tx.send(WorkerEvent::Cancelled {
            task_id: request.task_id,
            attempt_id: request.attempt_id,
        });
        return;
    }

    log(
        event_tx,
        &request.task_id,
        format!(
            "worker 已启动，attempt={}，准备校验媒体组件",
            request.attempt_id
        ),
    );

    let root = install_root();
    let manifest = match load_manifest(&root) {
        Ok(manifest) => manifest,
        Err(error) => {
            dialogue.finish("failed", Some("InternalError"), Some(&error.message));
            log(event_tx, &request.task_id, error.message.clone());
            fail(event_tx, &request.task_id, &request.attempt_id, error);
            return;
        }
    };
    let component_set_id = match manifest.verify_ready_for_execution_cached(&root, cache) {
        Ok(set_id) => set_id,
        Err(error) => {
            let message = format!(
                "组件闸门拒绝执行：{}。COMPONENT_LOCK 必须先解析并核验 yt-dlp/EJS/Deno/FFmpeg；当前包未内置已验证组件。",
                error.message
            );
            dialogue.finish("failed", Some("ToolUnavailable"), Some(&message));
            log(event_tx, &request.task_id, &message);
            fail(
                event_tx,
                &request.task_id,
                &request.attempt_id,
                ErrorDetail {
                    code: error.code,
                    message,
                    retryable: false,
                    retry_after_ms: None,
                },
            );
            return;
        }
    };
    log(
        event_tx,
        &request.task_id,
        format!("组件集 {} 校验通过，准备调用受控 yt-dlp", component_set_id),
    );

    let ytdlp_bin = match component_path(&manifest, &root, "yt-dlp") {
        Some(path) => path,
        None => {
            let error = ErrorDetail {
                code: ErrorCode::ToolUnavailable,
                message: "COMPONENT_LOCK 缺少 yt-dlp 可执行路径".to_string(),
                retryable: false,
                retry_after_ms: None,
            };
            dialogue.finish("failed", Some("ToolUnavailable"), Some(&error.message));
            fail(event_tx, &request.task_id, &request.attempt_id, error);
            return;
        }
    };
    let deno_fallback = if cfg!(windows) {
        "components/deno/deno.exe"
    } else {
        "components/deno/deno"
    };
    let ffmpeg_fallback = if cfg!(windows) {
        "components/ffmpeg/ffmpeg.exe"
    } else {
        "components/ffmpeg/ffmpeg"
    };
    let ffprobe_fallback = if cfg!(windows) {
        "components/ffmpeg/ffprobe.exe"
    } else {
        "components/ffmpeg/ffprobe"
    };
    let deno_bin = mdm_tools::resolve_preferred_js_runtime(
        &root,
        &component_path(&manifest, &root, "quickjs")
            .or_else(|| component_path(&manifest, &root, "deno"))
            .unwrap_or_else(|| root.join(deno_fallback)),
    );
    let ffmpeg_bin = component_path(&manifest, &root, "ffmpeg")
        .unwrap_or_else(|| root.join(ffmpeg_fallback));
    let ffprobe_bin = component_path(&manifest, &root, "ffprobe")
        .unwrap_or_else(|| root.join(ffprobe_fallback));
    let out_dir = resolve_output_dir(request.output_dir.as_deref(), &root);
    if let Err(error) = std::fs::create_dir_all(&out_dir) {
        let detail = ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("创建下载目录失败 {}: {}", out_dir.display(), error),
            retryable: false,
            retry_after_ms: None,
        };
        dialogue.finish("failed", Some("InternalError"), Some(&detail.message));
        log(event_tx, &request.task_id, detail.message.clone());
        fail(event_tx, &request.task_id, &request.attempt_id, detail);
        return;
    }
    log(
        event_tx,
        &request.task_id,
        format!("下载目录: {}", out_dir.display()),
    );

    let normalized_net_mode = normalize_network_mode(&request.network_mode);
    let effective_manual_proxy = if normalized_net_mode == "manual" {
        request
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_proxy_url_for_remote_dns)
    } else {
        None
    };
    let ytdlp_proxy_arg = match normalized_net_mode.as_str() {
        "direct" => Some(""),
        "manual" => Some(effective_manual_proxy.as_deref().unwrap_or("")),
        _ => None,
    };
    let net_mode_display = match effective_manual_proxy.as_deref() {
        Some(p) => format!("manual ({})", redact_proxy_url(p)),
        None => normalized_net_mode.clone(),
    };
    let cookies_path = request
        .ytdlp_cookies_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(ref cpath) = cookies_path {
        if !cpath.is_file() {
            let detail = ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: format!("配置的 cookies.txt 文件不存在: {}", cpath.display()),
                retryable: false,
                retry_after_ms: None,
            };
            dialogue.finish("failed", Some("InvalidRequest"), Some(&detail.message));
            log(event_tx, &request.task_id, detail.message.clone());
            fail(event_tx, &request.task_id, &request.attempt_id, detail);
            return;
        }
    }

    let cookies_browser = request
        .ytdlp_cookies_from_browser
        .as_deref()
        .and_then(mdm_tools::validate_cookies_browser);
    let cookies_display = if let Some(ref cpath) = cookies_path {
        let fname = cpath
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "cookies.txt".to_string());
        format!("已加载 ({})", fname)
    } else if let Some(browser) = cookies_browser {
        format!("浏览器 ({})", browser)
    } else {
        "未配置".to_string()
    };

    if mdm_tools::extract_bilibili_bvid(&request.page_url).is_some()
        && request.media_intent.as_ref().map(|m| m.kind) != Some(MediaKind::SubtitlesOnly)
    {
        match try_bilibili_native_dash_download(
            &request,
            &out_dir,
            &ffmpeg_bin,
            &normalized_net_mode,
            effective_manual_proxy.as_deref(),
            cookies_path.as_deref(),
            rate_limiter,
            tokio_rt,
            cancel_flag,
            event_tx,
            &dialogue,
        ) {
            Ok(final_path) => {
                let final_str = final_path.to_string_lossy().to_string();
                let summary = format!("B站原生多段引擎下载完成: {}", final_str);
                log(event_tx, &request.task_id, summary.clone());
                dialogue.finish("completed", None, Some(&summary));
                let _ = event_tx.send(WorkerEvent::Completed {
                    task_id: request.task_id,
                    attempt_id: request.attempt_id,
                    final_path: Some(final_str),
                });
                return;
            }
            Err(err) if err.code == ErrorCode::Cancelled => {
                dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
                log(event_tx, &request.task_id, "任务已停止，原生多段传输已清理");
                let _ = event_tx.send(WorkerEvent::Cancelled {
                    task_id: request.task_id,
                    attempt_id: request.attempt_id,
                });
                return;
            }
            Err(err) => {
                log(
                    event_tx,
                    &request.task_id,
                    format!("B站原生多段直连回退 yt-dlp: {}", err.message),
                );
            }
        }
    }

    let run_once = |page_url: &str,
                    impersonate_chrome: bool,
                    fragment_concurrency: u8|
     -> Result<RunOnceOutcome, ErrorDetail> {
        let spec = build_ytdlp_command_with_options(
            &ytdlp_bin,
            ffmpeg_bin.parent().unwrap_or(&root),
            &deno_bin,
            YtdlpCommandOptions {
                proxy_arg: ytdlp_proxy_arg,
                cookies_file: cookies_path.as_deref(),
                cookies_from_browser: cookies_browser,
                referer: request.referer.as_deref(),
                impersonate_chrome,
                legacy_ssl: true,
                http_chunk_size: should_use_ytdlp_http_chunk_size(page_url),
            },
            &format_expr(request.media_intent.as_ref()),
            &output_template(&request, &out_dir),
            page_url,
            fragment_concurrency,
        )?;
        log(
            event_tx,
            &request.task_id,
            format!(
                "执行命令: {}（argv 由受控构造器生成，不经 shell，网络模式={}，Cookies={}）",
                spec.executable, net_mode_display, cookies_display
            ),
        );
        dialogue.record(
            "process_spawn",
            SiteDialogueDetails {
                url: Some(page_url.to_string()),
                hint_for_ai: Some("Spawning controlled yt-dlp inside process tree guard".to_string()),
                ..Default::default()
            },
        );

        let mut command = Command::new(&spec.executable);
        apply_no_window(&mut command);
        command.args(&spec.args);
        configure_ytdlp_child_env(
            &mut command,
            &normalized_net_mode,
            effective_manual_proxy.as_deref(),
            &spec.clean_env,
        );
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = ManagedChild::spawn(&mut command).map_err(|error| ErrorDetail {
            code: ErrorCode::ToolUnavailable,
            message: format!("yt-dlp 启动失败: {}", error),
            retryable: false,
            retry_after_ms: None,
        })?;
        let stdout = child.take_stdout().expect("stdout piped");
        let stderr = child.take_stderr().expect("stderr piped");

        let dialogue_err = Arc::clone(&dialogue);
        let stderr_tx = event_tx.clone();
        let stderr_task_id = request.task_id.clone();
        let stderr_attempt_id = request.attempt_id.clone();
        let stderr_thread = thread::spawn(move || {
            let mut collected = Vec::new();
            let mut last_prog_emit: Option<Instant> = None;
            let mut last_diag_emit: Option<Instant> = None;
            let mut first_ffmpeg_prog: Option<Instant> = None;
            let mut live_hint_emitted = false;
            read_lossy_segments(stderr, |seg| {
                if let Some(ffp) = parse_ffmpeg_progress_line(&seg) {
                    let now = Instant::now();
                    let first_at = *first_ffmpeg_prog.get_or_insert(now);
                    if last_prog_emit
                        .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(500))
                    {
                        let _ = stderr_tx.send(WorkerEvent::Progress {
                            task_id: stderr_task_id.clone(),
                            attempt_id: stderr_attempt_id.clone(),
                            bytes: ffp.size_bytes,
                            total_bytes: None,
                            speed_bps: ffp.bitrate_bps,
                        });
                        last_prog_emit = Some(now);
                    }
                    if last_diag_emit
                        .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(10))
                    {
                        dialogue_err.record(
                            "ffmpeg_progress",
                            SiteDialogueDetails {
                                bytes_transferred: Some(ffp.size_bytes),
                                body_preview: Some(seg.clone()),
                                ..Default::default()
                            },
                        );
                        last_diag_emit = Some(now);
                    }
                    let looks_realtime = ffp.speed_x.is_some_and(|s| (0.5..=1.5).contains(&s))
                        || now.duration_since(first_at) >= Duration::from_secs(5);
                    if !live_hint_emitted && ffp.size_bytes > 0 && looks_realtime {
                        live_hint_emitted = true;
                        log(
                            &stderr_tx,
                            &stderr_task_id,
                            "提示: 当前由 ffmpeg 实时拉取 HLS 流（若为直播流/页面广告流将不会自动结束，可随时点击停止；如误抓广告请先播放正片 2 秒后在扩展列表选正片 playlist.m3u8）",
                        );
                    }
                    return;
                }
                dialogue_err.record(
                    "ytdlp_stderr",
                    SiteDialogueDetails {
                        body_preview: Some(seg.clone()),
                        ..Default::default()
                    },
                );
                collected.push(seg);
            });
            collected.join("\n")
        });

        let stdout_tx = event_tx.clone();
        let stdout_task_id = request.task_id.clone();
        let stdout_attempt_id = request.attempt_id.clone();
        let dialogue_out = Arc::clone(&dialogue);
        let stdout_thread = thread::spawn(move || {
            let mut stdout_lines = Vec::new();
            let mut last_prog_emit: Option<Instant> = None;
            read_lossy_lines(stdout, |line| {
                if let Some(prog) = parse_ytdlp_progress_line(&line) {
                    let now = Instant::now();
                    let is_done = prog
                        .total_bytes
                        .is_some_and(|tot| tot > 0 && prog.downloaded_bytes >= tot);
                    if is_done
                        || last_prog_emit
                            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(150))
                    {
                        last_prog_emit = Some(now);
                        let _ = stdout_tx.send(WorkerEvent::Progress {
                            task_id: stdout_task_id.clone(),
                            attempt_id: stdout_attempt_id.clone(),
                            bytes: prog.downloaded_bytes,
                            total_bytes: prog.total_bytes,
                            speed_bps: prog.speed_bps,
                        });
                    }
                    return;
                }
                dialogue_out.record(
                    "ytdlp_stdout",
                    SiteDialogueDetails {
                        body_preview: Some(line.clone()),
                        ..Default::default()
                    },
                );
                log(&stdout_tx, &stdout_task_id, line.clone());
                stdout_lines.push(line);
            });
            stdout_lines
        });

        let wait_res = child
            .wait_with_cancel(cancel_flag)
            .map_err(|error| ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("等待 yt-dlp 失败: {}", error),
                retryable: false,
                retry_after_ms: None,
            })?;

        let stdout_lines = stdout_thread.join().unwrap_or_default();
        let stderr_text = stderr_thread.join().unwrap_or_default();

        match wait_res {
            ChildWaitOutcome::Cancelled => Ok(RunOnceOutcome::Cancelled),
            ChildWaitOutcome::Exited(status) => {
                if !stderr_text.trim().is_empty() {
                    log(
                        event_tx,
                        &request.task_id,
                        format!("yt-dlp stderr: {}", stderr_text),
                    );
                }
                Ok(RunOnceOutcome::Finished {
                    success: status.success(),
                    stderr: stderr_text,
                    stdout_lines,
                })
            }
        }
    };

    let initial_fragment_concurrency = request.max_connections.clamp(4, 8);
    let fallback_fragment_concurrency = request.max_connections.clamp(1, 2);
    let mut current_url = request.page_url.clone();
    let (success, stderr_text) = match run_once(&current_url, false, initial_fragment_concurrency) {
        Ok(RunOnceOutcome::Cancelled) => {
            dialogue.finish(
                "cancelled",
                Some("Cancelled"),
                Some("Process tree killed cleanly"),
            );
            log(event_tx, &request.task_id, "任务已停止，子进程树已清理");
            let _ = event_tx.send(WorkerEvent::Cancelled {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
            });
            return;
        }
        Ok(RunOnceOutcome::Finished {
            success: true,
            stderr,
            ..
        }) => (true, stderr),
        Ok(RunOnceOutcome::Finished {
            success: false,
            stderr,
            stdout_lines,
        }) => {
            let recovered = stdout_lines
                .iter()
                .find_map(|line| extract_weibo_visitor_target(line));
            if let Some(real_url) = recovered.filter(|url| url != &current_url) {
                log(
                    event_tx,
                    &request.task_id,
                    format!(
                        "检测到微博访客校验跳转，已从重定向中还原真实地址并重试一次: {}",
                        real_url
                    ),
                );
                dialogue.record(
                    "redirect",
                    SiteDialogueDetails {
                        url: Some(real_url.clone()),
                        hint_for_ai: Some("Recovered real Weibo URL from visitor gate".to_string()),
                        ..Default::default()
                    },
                );
                current_url = real_url;
                match run_once(&current_url, false, initial_fragment_concurrency) {
                    Ok(RunOnceOutcome::Cancelled) => {
                        dialogue.finish(
                            "cancelled",
                            Some("Cancelled"),
                            Some("Cancelled during redirect retry"),
                        );
                        let _ = event_tx.send(WorkerEvent::Cancelled {
                            task_id: request.task_id,
                            attempt_id: request.attempt_id,
                        });
                        return;
                    }
                    Ok(RunOnceOutcome::Finished {
                        success: ok,
                        stderr: err,
                        ..
                    }) => (ok, err),
                    Err(error) => {
                        dialogue.finish(
                            "failed",
                            Some(&format!("{:?}", error.code)),
                            Some(&error.message),
                        );
                        fail(event_tx, &request.task_id, &request.attempt_id, error);
                        return;
                    }
                }
            } else if needs_chrome_tls_fallback(&stderr)
                || needs_chrome_tls_fallback(&stdout_lines.join("\n"))
            {
                log(
                    event_tx,
                    &request.task_id,
                    "检测到 TLS/SSL 连接异常中断或 TLS 指纹拦截，自动切换 Chrome TLS 引擎 (--impersonate chrome) 单并发重试...",
                );
                dialogue.record(
                    "tls_fallback",
                    SiteDialogueDetails {
                        url: Some(current_url.clone()),
                        hint_for_ai: Some(
                            "Retrying once with --impersonate chrome and single fragment concurrency"
                                .to_string(),
                        ),
                        ..Default::default()
                    },
                );
                match run_once(&current_url, true, fallback_fragment_concurrency) {
                    Ok(RunOnceOutcome::Cancelled) => {
                        dialogue.finish(
                            "cancelled",
                            Some("Cancelled"),
                            Some("Cancelled during Chrome TLS fallback retry"),
                        );
                        let _ = event_tx.send(WorkerEvent::Cancelled {
                            task_id: request.task_id,
                            attempt_id: request.attempt_id,
                        });
                        return;
                    }
                    Ok(RunOnceOutcome::Finished {
                        success: ok,
                        stderr: err,
                        ..
                    }) => (ok, err),
                    Err(error) => {
                        dialogue.finish(
                            "failed",
                            Some(&format!("{:?}", error.code)),
                            Some(&error.message),
                        );
                        fail(event_tx, &request.task_id, &request.attempt_id, error);
                        return;
                    }
                }
            } else {
                let (_, error) = classify_ytdlp_stderr(&stderr);
                let error = if stderr.trim().is_empty() {
                    ErrorDetail {
                        code: ErrorCode::InternalError,
                        message: "yt-dlp 失败且 stderr 为空".to_string(),
                        retryable: false,
                        retry_after_ms: None,
                    }
                } else {
                    error
                };
                dialogue.finish(
                    "failed",
                    Some(&format!("{:?}", error.code)),
                    Some(&error.message),
                );
                fail(event_tx, &request.task_id, &request.attempt_id, error);
                return;
            }
        }
        Err(error) => {
            dialogue.finish(
                "failed",
                Some(&format!("{:?}", error.code)),
                Some(&error.message),
            );
            fail(event_tx, &request.task_id, &request.attempt_id, error);
            return;
        }
    };

    if success {
        let final_path = match finalize_output(&out_dir, &request.file_name_hint, &ffprobe_bin) {
            Ok((summary, path)) => {
                dialogue.record(
                    "finalize",
                    SiteDialogueDetails {
                        hint_for_ai: Some(summary.clone()),
                        ..Default::default()
                    },
                );
                log(event_tx, &request.task_id, summary);
                Some(path.to_string_lossy().to_string())
            }
            Err(error) => {
                dialogue.record(
                    "finalize_warning",
                    SiteDialogueDetails {
                        hint_for_ai: Some(error.clone()),
                        ..Default::default()
                    },
                );
                log(
                    event_tx,
                    &request.task_id,
                    format!("成品校验提示: {}", error),
                );
                None
            }
        };
        dialogue.finish("completed", None, Some("Download completed"));
        let _ = event_tx.send(WorkerEvent::Completed {
            task_id: request.task_id.clone(),
            attempt_id: request.attempt_id.clone(),
            final_path,
        });
    } else {
        let (_, error) = classify_ytdlp_stderr(&stderr_text);
        let error = if stderr_text.trim().is_empty() {
            ErrorDetail {
                code: ErrorCode::InternalError,
                message: "yt-dlp 失败且 stderr 为空".to_string(),
                retryable: false,
                retry_after_ms: None,
            }
        } else {
            error
        };
        dialogue.finish(
            "failed",
            Some(&format!("{:?}", error.code)),
            Some(&error.message),
        );
        fail(event_tx, &request.task_id, &request.attempt_id, error);
    }
}

fn resolve_unique_output_path(out_dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let base = out_dir.join(format!("{}.{}", stem, ext));
    if !base.exists() {
        return base;
    }
    for idx in 1..10_000 {
        let candidate = out_dir.join(format!("{} ({}).{}", stem, idx, ext));
        if !candidate.exists() {
            return candidate;
        }
    }
    out_dir.join(format!(
        "{}_{}.{}",
        stem,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        ext
    ))
}

fn emit_combined_bili_progress(
    tx: &WorkerEventSender,
    tid: &str,
    aid: &str,
    vd: &AtomicU64,
    ad: &AtomicU64,
    vt: &AtomicU64,
    at: &AtomicU64,
    vs: &AtomicU64,
    as_: &AtomicU64,
    le: &Mutex<Option<Instant>>,
) {
    if let Ok(mut guard) = le.try_lock() {
        let now = Instant::now();
        if guard.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(150)) {
            *guard = Some(now);
            let tot = vt.load(Ordering::Relaxed).saturating_add(at.load(Ordering::Relaxed));
            let _ = tx.send(WorkerEvent::Progress {
                task_id: tid.to_string(),
                attempt_id: aid.to_string(),
                bytes: vd.load(Ordering::Relaxed).saturating_add(ad.load(Ordering::Relaxed)),
                total_bytes: (tot > 0).then_some(tot),
                speed_bps: vs.load(Ordering::Relaxed).saturating_add(as_.load(Ordering::Relaxed)),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_bilibili_native_dash_download(
    request: &StartRequest,
    out_dir: &Path,
    ffmpeg_bin: &Path,
    normalized_net_mode: &str,
    effective_manual_proxy: Option<&str>,
    cookies_path: Option<&Path>,
    rate_limiter: &SharedRateLimiter,
    tokio_rt: &Arc<tokio::runtime::Runtime>,
    cancel_flag: &Arc<AtomicBool>,
    event_tx: &WorkerEventSender,
    dialogue: &Arc<crate::site_log::SiteDialogueHandle>,
) -> Result<PathBuf, ErrorDetail> {
    let cookies_str = cookies_path.and_then(|p| p.to_str());
    let probe = tokio_rt
        .block_on(mdm_tools::probe_media_formats_native_async(
            &request.page_url,
            normalized_net_mode,
            effective_manual_proxy,
            cookies_str,
            request.referer.as_deref(),
        ))
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "未获取到 B站 DASH 直链".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?;

    let kind = request
        .media_intent
        .as_ref()
        .map(|m| m.kind)
        .unwrap_or(MediaKind::VideoAudio);
    let max_h = request.media_intent.as_ref().and_then(|m| m.max_height);
    let sel_fid = request
        .media_intent
        .as_ref()
        .filter(|m| m.selected_format_ids.len() == 1)
        .map(|m| m.selected_format_ids[0].trim());

    let audio_url = if kind != MediaKind::VideoOnly {
        probe
            .formats
            .iter()
            .find(|f| f.is_audio_only && f.resolved_url.is_some())
            .and_then(|f| f.resolved_url.clone())
    } else {
        None
    };

    let video_url = if kind != MediaKind::AudioOnly {
        let pick_by_id = sel_fid.and_then(|fid| {
            probe
                .formats
                .iter()
                .find(|f| !f.is_audio_only && f.format_id == fid && f.resolved_url.is_some())
        });
        let pick_by_height = max_h.and_then(|mh| {
            probe.formats.iter().find(|f| {
                !f.is_audio_only
                    && f.resolved_url.is_some()
                    && f.height.is_some_and(|h| h <= mh)
            })
        });
        let pick_best = probe
            .formats
            .iter()
            .find(|f| !f.is_audio_only && f.resolved_url.is_some());
        pick_by_id
            .or(pick_by_height)
            .or(pick_best)
            .and_then(|f| f.resolved_url.clone())
    } else {
        None
    };

    if kind == MediaKind::AudioOnly && audio_url.is_none() {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "未获取到 B站音频直链".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if kind != MediaKind::AudioOnly && video_url.is_none() {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "未获取到 B站视频直链".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if video_url.is_some() && audio_url.is_some() && !ffmpeg_bin.is_file() {
        return Err(ErrorDetail {
            code: ErrorCode::ToolUnavailable,
            message: "缺少 ffmpeg 无法无损合并音视频".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let mut headers = std::collections::BTreeMap::new();
    headers.insert("Referer".to_string(), "https://www.bilibili.com/".to_string());
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
    );
    if let Some(cp) = cookies_path
        && let Some(cookie_hdr) = mdm_tools::extract_cookie_header_for_domain(cp, "bilibili.com")
    {
        headers.insert("Cookie".to_string(), cookie_hdr);
    }

    let stem = output_stem(&request.file_name_hint);
    let conns = request.max_connections.clamp(4, 8);
    let temp_v_name = format!("{}.bili_v_{}.m4s", stem, request.attempt_id);
    let temp_a_name = format!("{}.bili_a_{}.m4a", stem, request.attempt_id);
    let temp_v_path = out_dir.join(&temp_v_name);
    let temp_a_path = out_dir.join(&temp_a_name);
    let cleanup_temps = || {
        let _ = std::fs::remove_file(&temp_v_path);
        let _ = std::fs::remove_file(&temp_a_path);
    };

    log(
        event_tx,
        &request.task_id,
        format!(
            "启用 B站原生 Rust 多段 DASH 直连引擎 (并发连接={}/轨)",
            conns
        ),
    );
    dialogue.record(
        "native_dash_fastpath",
        SiteDialogueDetails {
            url: Some(request.page_url.clone()),
            hint_for_ai: Some("Attempting concurrent Rust multi-segment Bilibili DASH download".to_string()),
            ..Default::default()
        },
    );

    let v_done = Arc::new(AtomicU64::new(0));
    let a_done = Arc::new(AtomicU64::new(0));
    let v_total = Arc::new(AtomicU64::new(0));
    let a_total = Arc::new(AtomicU64::new(0));
    let v_speed = Arc::new(AtomicU64::new(0));
    let a_speed = Arc::new(AtomicU64::new(0));
    let last_emit = Arc::new(Mutex::new(None::<Instant>));

    let make_cfg = |tid_suffix: &str, url: String, hint: String| {
        let mut cfg = TransferConfig::new(
            format!("{}-{}", request.task_id, tid_suffix),
            url,
            out_dir.to_path_buf(),
            hint,
        );
        cfg.max_connections = conns;
        cfg.network_mode = normalized_net_mode.to_string();
        cfg.proxy_url = effective_manual_proxy.map(str::to_string);
        cfg.extra_headers = headers.clone();
        cfg.collision_policy = mdm_ipc::CollisionPolicy::Overwrite;
        cfg.compute_sha256 = false;
        cfg
    };

    let dl_res: Result<(Option<PathBuf>, Option<PathBuf>), ErrorDetail> = tokio_rt.block_on(async {
        let v_fut = async {
            if let Some(url) = video_url {
                let cfg = make_cfg("bv", url, temp_v_name.clone());
                let tx = event_tx.clone();
                let tid = request.task_id.clone();
                let aid = request.attempt_id.clone();
                let (vd, ad, vt, at, vs, as_, le) = (
                    Arc::clone(&v_done),
                    Arc::clone(&a_done),
                    Arc::clone(&v_total),
                    Arc::clone(&a_total),
                    Arc::clone(&v_speed),
                    Arc::clone(&a_speed),
                    Arc::clone(&last_emit),
                );
                let res = execute_http_download(
                    cfg,
                    rate_limiter.clone(),
                    Arc::clone(cancel_flag),
                    move |p| {
                        vd.store(p.bytes_received, Ordering::Relaxed);
                        if let Some(t) = p.total_bytes {
                            vt.store(t, Ordering::Relaxed);
                        }
                        vs.store(p.speed_bps, Ordering::Relaxed);
                        emit_combined_bili_progress(
                            &tx, &tid, &aid, &vd, &ad, &vt, &at, &vs, &as_, &le,
                        );
                    },
                    |_| {},
                )
                .await?;
                Ok::<Option<PathBuf>, ErrorDetail>(Some(res.final_path))
            } else {
                Ok(None)
            }
        };
        let a_fut = async {
            if let Some(url) = audio_url {
                let cfg = make_cfg("ba", url, temp_a_name.clone());
                let tx = event_tx.clone();
                let tid = request.task_id.clone();
                let aid = request.attempt_id.clone();
                let (vd, ad, vt, at, vs, as_, le) = (
                    Arc::clone(&v_done),
                    Arc::clone(&a_done),
                    Arc::clone(&v_total),
                    Arc::clone(&a_total),
                    Arc::clone(&v_speed),
                    Arc::clone(&a_speed),
                    Arc::clone(&last_emit),
                );
                let res = execute_http_download(
                    cfg,
                    rate_limiter.clone(),
                    Arc::clone(cancel_flag),
                    move |p| {
                        ad.store(p.bytes_received, Ordering::Relaxed);
                        if let Some(t) = p.total_bytes {
                            at.store(t, Ordering::Relaxed);
                        }
                        as_.store(p.speed_bps, Ordering::Relaxed);
                        emit_combined_bili_progress(
                            &tx, &tid, &aid, &vd, &ad, &vt, &at, &vs, &as_, &le,
                        );
                    },
                    |_| {},
                )
                .await?;
                Ok::<Option<PathBuf>, ErrorDetail>(Some(res.final_path))
            } else {
                Ok(None)
            }
        };
        let (vr, ar) = tokio::join!(v_fut, a_fut);
        match (vr, ar) {
            (Ok(vp), Ok(ap)) => Ok((vp, ap)),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
    });

    let (vp_opt, ap_opt) = match dl_res {
        Ok(pair) => pair,
        Err(err) => {
            cleanup_temps();
            return Err(err);
        }
    };

    let final_path = match (vp_opt, ap_opt) {
        (Some(vp), Some(ap)) => {
            let target = resolve_unique_output_path(out_dir, stem, "mp4");
            let mut cmd = Command::new(ffmpeg_bin);
            apply_no_window(&mut cmd);
            cmd.args(["-y", "-loglevel", "error", "-i"])
                .arg(&vp)
                .arg("-i")
                .arg(&ap)
                .args(["-c", "copy", "-movflags", "+faststart"])
                .arg(&target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            let mut child = ManagedChild::spawn(&mut cmd).map_err(|e| {
                cleanup_temps();
                ErrorDetail {
                    code: ErrorCode::ToolUnavailable,
                    message: format!("启动 ffmpeg 合并失败: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                }
            })?;
            let wait_res = child.wait_with_cancel(cancel_flag).map_err(|e| {
                cleanup_temps();
                ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("等待 ffmpeg 合并失败: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                }
            })?;
            cleanup_temps();
            match wait_res {
                ChildWaitOutcome::Cancelled => {
                    let _ = std::fs::remove_file(&target);
                    return Err(ErrorDetail {
                        code: ErrorCode::Cancelled,
                        message: "ffmpeg merge cancelled".to_string(),
                        retryable: true,
                        retry_after_ms: None,
                    });
                }
                ChildWaitOutcome::Exited(st) if st.success() && target.is_file() => target,
                ChildWaitOutcome::Exited(st) => {
                    let _ = std::fs::remove_file(&target);
                    return Err(ErrorDetail {
                        code: ErrorCode::InternalError,
                        message: format!("ffmpeg 合并退出码异常: {}", st),
                        retryable: false,
                        retry_after_ms: None,
                    });
                }
            }
        }
        (None, Some(ap)) => {
            let target = resolve_unique_output_path(out_dir, stem, "m4a");
            std::fs::rename(&ap, &target).map_err(|e| {
                cleanup_temps();
                ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("提交 B站音频文件失败: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                }
            })?;
            target
        }
        (Some(vp), None) => {
            let target = resolve_unique_output_path(out_dir, stem, "mp4");
            std::fs::rename(&vp, &target).map_err(|e| {
                cleanup_temps();
                ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("提交 B站视频文件失败: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                }
            })?;
            target
        }
        (None, None) => {
            cleanup_temps();
            return Err(ErrorDetail {
                code: ErrorCode::FormatUnavailable,
                message: "未获取到可用媒体轨".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
    };

    Ok(final_path)
}

fn root_domain_for_cookies(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let trimmed = host.strip_prefix("www.").unwrap_or(&host);
    let parts: Vec<&str> = trimmed.split('.').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        Some(parts[parts.len() - 2..].join("."))
    } else if !trimmed.is_empty() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn handle_native_dash_pair_request(
    request: StartRequest,
    event_tx: &WorkerEventSender,
    log_store: &Arc<SiteLogStore>,
    rate_limiter: &SharedRateLimiter,
    tokio_rt: &Arc<tokio::runtime::Runtime>,
    cancel_flag: &Arc<AtomicBool>,
) {
    let dialogue = Arc::new(log_store.open_attempt(
        &request.task_id,
        &request.attempt_id,
        &request.page_url,
        "http_native_dash",
    ));
    dialogue.record(
        "attempt_started",
        SiteDialogueDetails {
            hint_for_ai: Some("Native HTTP paired DASH transfer starting".to_string()),
            ..Default::default()
        },
    );

    if cancel_flag.load(Ordering::Acquire) {
        dialogue.finish("cancelled", Some("Cancelled"), Some("Cancelled before launch"));
        let _ = event_tx.send(WorkerEvent::Cancelled {
            task_id: request.task_id,
            attempt_id: request.attempt_id,
        });
        return;
    }

    let Some(audio_url_str) = request
        .audio_url
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string)
    else {
        let err = ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "缺少有效的 DASH 音频轨 URL".to_string(),
            retryable: false,
            retry_after_ms: None,
        };
        dialogue.finish("failed", Some("InvalidRequest"), Some(&err.message));
        fail(event_tx, &request.task_id, &request.attempt_id, err);
        return;
    };

    let audio_only = request
        .media_intent
        .as_ref()
        .is_some_and(|m| m.kind == MediaKind::AudioOnly);
    let root = install_root();
    let out_dir = resolve_output_dir(request.output_dir.as_deref(), &root);
    if let Err(err) = std::fs::create_dir_all(&out_dir) {
        let detail = ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("创建下载目录失败 {}: {}", out_dir.display(), err),
            retryable: false,
            retry_after_ms: None,
        };
        dialogue.finish("failed", Some("InternalError"), Some(&detail.message));
        log(event_tx, &request.task_id, detail.message.clone());
        fail(event_tx, &request.task_id, &request.attempt_id, detail);
        return;
    }

    let ffmpeg_fallback = if cfg!(windows) {
        "components/ffmpeg/ffmpeg.exe"
    } else {
        "components/ffmpeg/ffmpeg"
    };
    let ffmpeg_bin = if !audio_only {
        let resolved = load_manifest(&root)
            .ok()
            .and_then(|m| component_path(&m, &root, "ffmpeg"))
            .unwrap_or_else(|| root.join(ffmpeg_fallback));
        if !resolved.is_file() {
            let detail = ErrorDetail {
                code: ErrorCode::ToolUnavailable,
                message: "当前便携包缺少 ffmpeg，无法合流 DASH 音视频，请使用完整便携版".to_string(),
                retryable: false,
                retry_after_ms: None,
            };
            dialogue.finish("failed", Some("ToolUnavailable"), Some(&detail.message));
            log(event_tx, &request.task_id, detail.message.clone());
            fail(event_tx, &request.task_id, &request.attempt_id, detail);
            return;
        }
        Some(resolved)
    } else {
        None
    };

    let normalized_net_mode = normalize_network_mode(&request.network_mode);
    let effective_manual_proxy = if normalized_net_mode == "manual" {
        request
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_proxy_url_for_remote_dns)
    } else {
        None
    };

    let mut headers = std::collections::BTreeMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
    );
    if let Some(r) = request
        .referer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        headers.insert("Referer".to_string(), r.to_string());
    }
    if let Some(cpath) = request
        .ytdlp_cookies_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        && let Some(dom) = request
            .referer
            .as_deref()
            .and_then(root_domain_for_cookies)
            .or_else(|| root_domain_for_cookies(&request.page_url))
        && let Some(cookie_hdr) = mdm_tools::extract_cookie_header_for_domain(&cpath, &dom)
    {
        headers.insert("Cookie".to_string(), cookie_hdr);
    }

    let stem = output_stem(&request.file_name_hint);
    let conns = request.max_connections.clamp(4, 8);
    let temp_v_name = format!("{}.dash_v_{}.m4s", stem, request.attempt_id);
    let temp_a_name = format!("{}.dash_a_{}.m4a", stem, request.attempt_id);
    let temp_v_path = out_dir.join(&temp_v_name);
    let temp_a_path = out_dir.join(&temp_a_name);
    let cleanup_temps = || {
        let _ = std::fs::remove_file(&temp_v_path);
        let _ = std::fs::remove_file(&temp_a_path);
    };

    log(
        event_tx,
        &request.task_id,
        format!(
            "启动原生 HTTP DASH {}引擎 (并发连接={}/轨)，保存目录: {}",
            if audio_only { "仅音频" } else { "双轨合流" },
            conns,
            out_dir.display()
        ),
    );

    let v_done = Arc::new(AtomicU64::new(0));
    let a_done = Arc::new(AtomicU64::new(0));
    let v_total = Arc::new(AtomicU64::new(0));
    let a_total = Arc::new(AtomicU64::new(0));
    let v_speed = Arc::new(AtomicU64::new(0));
    let a_speed = Arc::new(AtomicU64::new(0));
    let last_emit = Arc::new(Mutex::new(None::<Instant>));

    let make_cfg = |tid_suffix: &str, url: String, hint: String| {
        let mut cfg = TransferConfig::new(
            format!("{}-{}", request.task_id, tid_suffix),
            url,
            out_dir.to_path_buf(),
            hint,
        );
        cfg.max_connections = conns;
        cfg.network_mode = normalized_net_mode.clone();
        cfg.proxy_url = effective_manual_proxy.clone();
        cfg.extra_headers = headers.clone();
        cfg.collision_policy = mdm_ipc::CollisionPolicy::Overwrite;
        cfg.compute_sha256 = false;
        cfg
    };

    let video_url = if audio_only {
        None
    } else {
        Some(request.page_url.clone())
    };
    let dl_res: Result<(Option<PathBuf>, Option<PathBuf>), ErrorDetail> = tokio_rt.block_on(async {
        let v_fut = async {
            if let Some(url) = video_url {
                let cfg = make_cfg("dv", url, temp_v_name.clone());
                let tx = event_tx.clone();
                let tid = request.task_id.clone();
                let aid = request.attempt_id.clone();
                let (vd, ad, vt, at, vs, as_, le) = (
                    Arc::clone(&v_done),
                    Arc::clone(&a_done),
                    Arc::clone(&v_total),
                    Arc::clone(&a_total),
                    Arc::clone(&v_speed),
                    Arc::clone(&a_speed),
                    Arc::clone(&last_emit),
                );
                let res = execute_http_download(
                    cfg,
                    rate_limiter.clone(),
                    Arc::clone(cancel_flag),
                    move |p| {
                        vd.store(p.bytes_received, Ordering::Relaxed);
                        if let Some(t) = p.total_bytes {
                            vt.store(t, Ordering::Relaxed);
                        }
                        vs.store(p.speed_bps, Ordering::Relaxed);
                        emit_combined_bili_progress(
                            &tx, &tid, &aid, &vd, &ad, &vt, &at, &vs, &as_, &le,
                        );
                    },
                    |_| {},
                )
                .await?;
                Ok::<Option<PathBuf>, ErrorDetail>(Some(res.final_path))
            } else {
                Ok(None)
            }
        };
        let a_fut = async {
            let cfg = make_cfg("da", audio_url_str, temp_a_name.clone());
            let tx = event_tx.clone();
            let tid = request.task_id.clone();
            let aid = request.attempt_id.clone();
            let (vd, ad, vt, at, vs, as_, le) = (
                Arc::clone(&v_done),
                Arc::clone(&a_done),
                Arc::clone(&v_total),
                Arc::clone(&a_total),
                Arc::clone(&v_speed),
                Arc::clone(&a_speed),
                Arc::clone(&last_emit),
            );
            let res = execute_http_download(
                cfg,
                rate_limiter.clone(),
                Arc::clone(cancel_flag),
                move |p| {
                    ad.store(p.bytes_received, Ordering::Relaxed);
                    if let Some(t) = p.total_bytes {
                        at.store(t, Ordering::Relaxed);
                    }
                    as_.store(p.speed_bps, Ordering::Relaxed);
                    emit_combined_bili_progress(
                        &tx, &tid, &aid, &vd, &ad, &vt, &at, &vs, &as_, &le,
                    );
                },
                |_| {},
            )
            .await?;
            Ok::<Option<PathBuf>, ErrorDetail>(Some(res.final_path))
        };
        let (vr, ar) = tokio::join!(v_fut, a_fut);
        match (vr, ar) {
            (Ok(vp), Ok(ap)) => Ok((vp, ap)),
            (Err(e), _) | (_, Err(e)) => Err(e),
        }
    });

    let (vp_opt, ap_opt) = match dl_res {
        Ok(pair) => pair,
        Err(err) if err.code == ErrorCode::Cancelled => {
            cleanup_temps();
            dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
            log(event_tx, &request.task_id, "原生 HTTP DASH 任务已停止并清理临时轨");
            let _ = event_tx.send(WorkerEvent::Cancelled {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
            });
            return;
        }
        Err(err) => {
            cleanup_temps();
            let code_str = format!("{:?}", err.code);
            dialogue.finish("failed", Some(&code_str), Some(&err.message));
            log(event_tx, &request.task_id, format!("{}: {}", code_str, err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
            return;
        }
    };

    let merge_res: Result<PathBuf, ErrorDetail> = match (vp_opt, ap_opt) {
        (Some(vp), Some(ap)) => {
            let ff = ffmpeg_bin.expect("checked above");
            let target = resolve_unique_output_path(&out_dir, stem, "mp4");
            let mut cmd = Command::new(&ff);
            apply_no_window(&mut cmd);
            cmd.args(["-y", "-loglevel", "error", "-i"])
                .arg(&vp)
                .arg("-i")
                .arg(&ap)
                .args(["-c", "copy", "-movflags", "+faststart"])
                .arg(&target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            match ManagedChild::spawn(&mut cmd) {
                Ok(mut child) => match child.wait_with_cancel(cancel_flag) {
                    Ok(ChildWaitOutcome::Exited(st)) if st.success() && target.is_file() => {
                        cleanup_temps();
                        Ok(target)
                    }
                    Ok(ChildWaitOutcome::Cancelled) => {
                        cleanup_temps();
                        let _ = std::fs::remove_file(&target);
                        Err(ErrorDetail {
                            code: ErrorCode::Cancelled,
                            message: "ffmpeg merge cancelled".to_string(),
                            retryable: true,
                            retry_after_ms: None,
                        })
                    }
                    Ok(ChildWaitOutcome::Exited(st)) => {
                        cleanup_temps();
                        let _ = std::fs::remove_file(&target);
                        Err(ErrorDetail {
                            code: ErrorCode::MergeFailed,
                            message: format!("ffmpeg 合流退出码异常: {}", st),
                            retryable: false,
                            retry_after_ms: None,
                        })
                    }
                    Err(e) => {
                        cleanup_temps();
                        let _ = std::fs::remove_file(&target);
                        Err(ErrorDetail {
                            code: ErrorCode::InternalError,
                            message: format!("等待 ffmpeg 合流失败: {}", e),
                            retryable: false,
                            retry_after_ms: None,
                        })
                    }
                },
                Err(e) => {
                    cleanup_temps();
                    Err(ErrorDetail {
                        code: ErrorCode::ToolUnavailable,
                        message: format!("启动 ffmpeg 合流失败: {}", e),
                        retryable: false,
                        retry_after_ms: None,
                    })
                }
            }
        }
        (None, Some(ap)) => {
            let target = resolve_unique_output_path(&out_dir, stem, "m4a");
            match std::fs::rename(&ap, &target) {
                Ok(()) => {
                    cleanup_temps();
                    Ok(target)
                }
                Err(e) => {
                    cleanup_temps();
                    Err(ErrorDetail {
                        code: ErrorCode::InternalError,
                        message: format!("提交 DASH 音频文件失败: {}", e),
                        retryable: false,
                        retry_after_ms: None,
                    })
                }
            }
        }
        _ => {
            cleanup_temps();
            Err(ErrorDetail {
                code: ErrorCode::FormatUnavailable,
                message: "未获取到可用 DASH 媒体轨".to_string(),
                retryable: false,
                retry_after_ms: None,
            })
        }
    };

    match merge_res {
        Ok(final_path) => {
            let final_str = final_path.to_string_lossy().to_string();
            let summary = format!(
                "原生 HTTP DASH {}完成: {}",
                if audio_only { "音频下载" } else { "双轨合流" },
                final_str
            );
            log(event_tx, &request.task_id, summary.clone());
            dialogue.finish("completed", None, Some(&summary));
            let _ = event_tx.send(WorkerEvent::Completed {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
                final_path: Some(final_str),
            });
        }
        Err(err) if err.code == ErrorCode::Cancelled => {
            dialogue.finish("cancelled", Some("Cancelled"), Some(&err.message));
            log(event_tx, &request.task_id, "原生 HTTP DASH 合流已取消");
            let _ = event_tx.send(WorkerEvent::Cancelled {
                task_id: request.task_id,
                attempt_id: request.attempt_id,
            });
        }
        Err(err) => {
            let code_str = format!("{:?}", err.code);
            dialogue.finish("failed", Some(&code_str), Some(&err.message));
            log(event_tx, &request.task_id, format!("{}: {}", code_str, err.message));
            fail(event_tx, &request.task_id, &request.attempt_id, err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_component_lock_reports_tool_unavailable() {
        let (handle, events) = spawn_worker();
        handle.start(StartRequest {
            task_id: "task-test".to_string(),
            attempt_id: "att-test".to_string(),
            page_url: "https://youtu.be/SampleVid01".to_string(),
            file_name_hint: "youtube_SampleVid01.mp4".to_string(),
            output_dir: None,
            media_intent: None,
            engine_mode: DownloadEngineMode::Auto,
            max_connections: 8,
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

        let mut failure = None;
        for _ in 0..4 {
            match events.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(WorkerEvent::Failed { error, .. }) => {
                    failure = Some(error);
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        let failure = failure.expect("worker must report a terminal failure");
        assert_eq!(failure.code, ErrorCode::ToolUnavailable);
        assert!(failure.message.contains("COMPONENT_LOCK"));
    }

    #[test]
    fn empty_output_dir_falls_back_to_downloads_subfolder() {
        let root = Path::new("C:/apps/rustcatch");
        let resolved = resolve_output_dir(None, root);
        assert_eq!(resolved, root.join("Downloads"));
        assert_eq!(
            resolve_output_dir(Some("  D:/videos  "), root),
            PathBuf::from("D:/videos")
        );
        assert_eq!(
            resolve_output_dir(Some("   "), root),
            root.join("Downloads")
        );

        let request = StartRequest {
            task_id: "t".into(),
            attempt_id: "a".into(),
            page_url: "https://youtu.be/x".into(),
            file_name_hint: "youtube_x.mp4".into(),
            output_dir: None,
            media_intent: None,
            engine_mode: DownloadEngineMode::Auto,
            max_connections: 8,
            network_mode: "system".to_string(),
            proxy_url: None,
            ytdlp_cookies_file: None,
            ytdlp_cookies_from_browser: None,
            referer: None,
            audio_url: None,
            hf_source: None,
            hf_sub_files: Vec::new(),
            hf_token: None,
        };
        assert_eq!(
            output_template(&request, &resolved),
            format!("{}.%(ext)s", root.join("Downloads").join("youtube_x").to_string_lossy())
        );
    }

    #[test]
    fn fragment_files_are_detected_but_merged_output_is_kept() {
        assert!(is_fragment("youtube_x.f399.mp4", "youtube_x"));
        assert!(is_fragment("youtube_x.f251.webm", "youtube_x"));
        assert!(is_fragment("youtube_x.f251-7.webm", "youtube_x"));
        assert!(is_fragment("youtube_x.f251-drc.webm", "youtube_x"));
        // Non-digit format IDs (Facebook/Twitter/HLS/DASH/Bilibili) must also be detected as intermediate streams
        assert!(is_fragment("video_x.fdash_h264-1080p.mp4", "video_x"));
        assert!(is_fragment("video_x.fhls-audio-128000.m4a", "video_x"));
        assert!(is_fragment("video_x.fhd.mp4", "video_x"));
        assert!(is_fragment("video_x.f137.1.mp4", "video_x"));
        assert!(!is_fragment("youtube_x.webm", "youtube_x"));
        assert!(!is_fragment("youtube_x.mp4", "youtube_x"));
        assert!(!is_fragment("youtube_x.flac", "youtube_x"));
        assert!(!is_fragment("youtube_x.flv", "youtube_x"));
        assert!(!is_fragment("other.f399.mp4", "youtube_x"));
        assert_eq!(output_stem("Release v1.2"), "Release v1.2");
        assert_eq!(output_stem("Release v1.2.mp4"), "Release v1.2");
    }

    #[test]
    fn synthetic_native_probe_format_ids_translate_to_valid_ytdlp_selectors() {
        let mut intent = crate::ui::default_media_intent();
        intent.selected_format_ids = vec!["bili-80-7".to_string()];
        let expr = format_expr(Some(&intent));
        assert!(expr.starts_with("30080+ba/"), "expr={}", expr);
        assert!(expr.contains("vcodec^=avc"), "expr={}", expr);

        intent.kind = MediaKind::AudioOnly;
        intent.selected_format_ids = vec!["bili-audio-30280".to_string()];
        assert_eq!(format_expr(Some(&intent)), "30280/ba/b");

        intent.kind = crate::ui::default_media_intent().kind;
        intent.selected_format_ids = vec!["hls-720p-1".to_string()];
        assert_eq!(
            format_expr(Some(&intent)),
            "bv*[height<=720]+ba/b[height<=720]/bv*+ba/b"
        );
    }

    #[test]
    fn finalize_output_removes_fragments_and_reports_final_path() {
        let root = std::env::temp_dir().join(format!(
            "rustcatch-finalize-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).expect("create temp dir");
        let stem = "youtube_x";
        std::fs::write(root.join(format!("{}.f399.mp4", stem)), b"video").unwrap();
        std::fs::write(root.join(format!("{}.f251.webm", stem)), b"audio").unwrap();
        std::fs::write(root.join(format!("{}.f251-7.webm", stem)), b"audio2").unwrap();
        std::fs::write(root.join(format!("{}.webm", stem)), b"merged").unwrap();
        std::fs::write(root.join("unrelated.txt"), b"keep").unwrap();

        let (summary, final_path) = finalize_output(
            &root,
            "youtube_x.mp4",
            Path::new("C:/nonexistent/ffprobe.exe"),
        )
        .expect("finalize must find merged output");
        assert!(summary.contains("音轨: 无"), "summary={}", summary);
        assert!(summary.contains("已清理 3 个中间文件"), "summary={}", summary);
        assert_eq!(final_path, root.join("youtube_x.webm"));
        assert!(!root.join(format!("{}.f399.mp4", stem)).exists());
        assert!(!root.join(format!("{}.f251.webm", stem)).exists());
        assert!(!root.join(format!("{}.f251-7.webm", stem)).exists());
        assert!(root.join(format!("{}.webm", stem)).exists());
        assert!(root.join("unrelated.txt").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ytdlp_http_chunk_size_applies_only_to_rate_limited_cdns() {
        assert_eq!(
            should_use_ytdlp_http_chunk_size("https://www.youtube.com/watch?v=demo"),
            Some("10M")
        );
        assert_eq!(
            should_use_ytdlp_http_chunk_size("https://youtu.be/demo"),
            Some("10M")
        );
        assert_eq!(
            should_use_ytdlp_http_chunk_size("https://www.bilibili.com/video/BV1demo"),
            Some("10M")
        );
        assert_eq!(
            should_use_ytdlp_http_chunk_size("https://cdn.example.invalid/vod/master.m3u8"),
            None
        );
    }

    #[test]
    fn select_download_engine_routes_overseas_video_sites_to_ytdlp() {
        for url in [
            "https://www.facebook.com/watch/?v=1234567890",
            "https://fb.watch/abc123XYZ/",
            "https://www.instagram.com/reel/C123456/",
            "https://www.reddit.com/r/rust/comments/abc/video/",
            "https://www.dailymotion.com/video/x8abcde",
        ] {
            assert_eq!(
                select_download_engine(url, None, DownloadEngineMode::Auto),
                "ytdlp",
                "expected ytdlp for {}",
                url
            );
        }
    }
}
