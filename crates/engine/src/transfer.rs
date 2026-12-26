//! Native multi-segment HTTP/HTTPS Range download engine using `reqwest`,
//! strict RFC 9110 `SourceValidator` / `evaluate_range_response` checks,
//! dynamic 4 MiB tail-splitting with `generation` fencing, `SharedRateLimiter`,
//! durable atomic checkpoints, and full HTTP site-dialogue telemetry.

use crate::auth::{
    AuthScheme, build_basic_auth_header, build_digest_auth_header, extract_url_credentials,
    parse_www_authenticate_headers, select_auth_challenge, should_forward_credentials_on_redirect,
};
use crate::checkpoint::TransferCheckpoint;
use crate::http_validator::{
    RangeResponseDecision, SourceValidator, evaluate_range_response, parse_content_range,
};
use crate::planner::{
    ByteInterval, DEFAULT_MAX_CONNECTIONS, HARD_MAX_CONNECTIONS, MIN_WORK_BLOCK_BYTES,
    SegmentPlanner,
};
use crate::rate_limiter::SharedRateLimiter;
use mdm_ipc::{CollisionPolicy, ErrorCode, ErrorDetail, sanitize_file_name};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use url::Url;

const MAX_REDIRECTS: usize = 10;
const HASH_CHUNK_BYTES: usize = 1024 * 1024;
const SEGMENT_WRITE_BUFFER_BYTES: usize = 256 * 1024;
const SEGMENT_FLUSH_MAX_AGE_MS: u64 = 100;
const DEFAULT_CHECKPOINT_INTERVAL_BYTES: u64 = 2 * 1024 * 1024;
const PERIODIC_CHECKPOINT_MIN_INTERVAL_MS: u64 = 5_000;
const DEFAULT_SLOW_RESCUE_GRACE_MS: u64 = 8_000;
const DEFAULT_RAMP_INTERVAL_MS: u64 = 3_000;
const DEFAULT_GLOBAL_CONNECTION_BUDGET: usize = 64;
const SUPERVISOR_TICK_MS: u64 = 250;
const MAX_THROTTLE_EVENTS_PER_TRANSFER: usize = 16;
const THROTTLE_HALVING_DEBOUNCE_MS: u64 = 250;
static GLOBAL_ACTIVE_HTTP_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
pub const DEFAULT_CONNECTIVITY_TEST_URL: &str = "https://www.gstatic.com/generate_204";

struct GlobalConnectionGuard;

impl GlobalConnectionGuard {
    fn acquire() -> Self {
        GLOBAL_ACTIVE_HTTP_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for GlobalConnectionGuard {
    fn drop(&mut self) {
        GLOBAL_ACTIVE_HTTP_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Adaptive per-transfer concurrency controller:
/// - Requests `<= 8` run directly at the requested cap.
/// - Requests `9..=32` start at `8` and step `+4` per `ramp_interval_ms` only when measured
///   throughput improves `>= 10%`, enough splittable bytes remain, and global budget permits.
/// - HTTP 429/503/connection reset halves `current_cap` (min 1) and freezes ramp-up.
#[derive(Debug, Clone)]
pub struct AdaptiveConcurrencyController {
    pub requested_max: usize,
    pub current_cap: usize,
    pub ramp_interval_ms: u64,
    pub global_budget: usize,
    pub plateau_reached: bool,
    pub freeze_until: Option<Instant>,
    last_eval_at: Instant,
    last_eval_bytes: u64,
    prev_window_bps: u64,
    last_throttle_at: Option<Instant>,
}

impl AdaptiveConcurrencyController {
    pub fn new(
        requested_max: u8,
        ramp_interval_ms: u64,
        global_budget: usize,
        initial_bytes: u64,
    ) -> Self {
        let req = requested_max.clamp(1, HARD_MAX_CONNECTIONS) as usize;
        let initial_cap = req.min(DEFAULT_MAX_CONNECTIONS as usize);
        Self {
            requested_max: req,
            current_cap: initial_cap,
            ramp_interval_ms: ramp_interval_ms.max(50),
            global_budget: global_budget.max(1),
            plateau_reached: false,
            freeze_until: None,
            last_eval_at: Instant::now(),
            last_eval_bytes: initial_bytes,
            prev_window_bps: 0,
            last_throttle_at: None,
        }
    }

    pub fn is_frozen(&self, now: Instant) -> bool {
        self.freeze_until.is_some_and(|until| now < until)
    }

    pub fn on_tick(
        &mut self,
        now: Instant,
        total_committed_bytes: u64,
        remaining_splittable_bytes: u64,
        min_block: u64,
        global_active: usize,
    ) -> bool {
        if self.requested_max <= DEFAULT_MAX_CONNECTIONS as usize
            || self.plateau_reached
            || self.current_cap >= self.requested_max
        {
            return false;
        }
        if let Some(until) = self.freeze_until {
            if now < until {
                return false;
            }
            self.freeze_until = None;
            self.last_eval_at = now;
            self.last_eval_bytes = total_committed_bytes;
            return false;
        }
        let dt_ms = now.duration_since(self.last_eval_at).as_millis() as u64;
        if dt_ms < self.ramp_interval_ms {
            return false;
        }
        let delta = total_committed_bytes.saturating_sub(self.last_eval_bytes);
        let window_bps = ((delta as u128 * 1000) / dt_ms.max(1) as u128) as u64;
        self.last_eval_at = now;
        self.last_eval_bytes = total_committed_bytes;

        let can_grow = remaining_splittable_bytes >= min_block.saturating_mul(2)
            && global_active < self.global_budget;
        if !can_grow {
            return false;
        }
        if self.prev_window_bps == 0 {
            if window_bps > 0 {
                self.prev_window_bps = window_bps;
                let next = (self.current_cap + 4).min(self.requested_max);
                let grew = next > self.current_cap;
                self.current_cap = next;
                return grew;
            }
            return false;
        }
        if window_bps >= self.prev_window_bps.saturating_mul(110) / 100 {
            self.prev_window_bps = window_bps;
            let next = (self.current_cap + 4).min(self.requested_max);
            let grew = next > self.current_cap;
            self.current_cap = next;
            return grew;
        }
        self.plateau_reached = true;
        false
    }

    pub fn on_throttle(&mut self, now: Instant, retry_after_ms: Option<u64>) -> bool {
        let freeze_ms = retry_after_ms.unwrap_or(30_000).clamp(100, 300_000);
        let target_until = now + Duration::from_millis(freeze_ms);
        self.freeze_until = Some(
            self.freeze_until
                .map_or(target_until, |cur| cur.max(target_until)),
        );
        if self
            .last_throttle_at
            .is_some_and(|prev| now.duration_since(prev) < Duration::from_millis(THROTTLE_HALVING_DEBOUNCE_MS))
        {
            return false;
        }
        self.last_throttle_at = Some(now);
        self.current_cap = (self.current_cap / 2).max(1);
        self.plateau_reached = true;
        true
    }
}

fn is_throttle_or_reset_error(err: &ErrorDetail) -> bool {
    if err.code == ErrorCode::RateLimited {
        return true;
    }
    if err.code == ErrorCode::NetworkError && err.retryable {
        let lower = err.message.to_ascii_lowercase();
        return lower.contains("reset")
            || lower.contains("503")
            || lower.contains("429")
            || lower.contains("refused");
    }
    false
}

/// Normalizes a configured network mode string to `system`, `manual`, or `direct`.
pub fn normalize_network_mode(mode: &str) -> String {
    match mode.trim().to_ascii_lowercase().as_str() {
        "direct" => "direct".to_string(),
        "manual" | "proxy" => "manual".to_string(),
        _ => "system".to_string(),
    }
}

/// Upgrades `socks5://` to `socks5h://` so DNS resolves remotely through the SOCKS5 proxy.
/// Leaves `http://`, `https://`, `socks5h://`, and empty strings unchanged.
pub fn normalize_proxy_url_for_remote_dns(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        if scheme.eq_ignore_ascii_case("socks5") {
            return format!("socks5h://{}", rest);
        }
    }
    trimmed.to_string()
}

/// Masks any embedded credentials inside a proxy URL before logging or displaying.
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let has_user = !parsed.username().is_empty();
        let has_pass = parsed.password().is_some();
        if has_user || has_pass {
            let _ = parsed.set_username("***");
            if has_pass {
                let _ = parsed.set_password(Some("***"));
            }
        }
        return parsed.to_string();
    }
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        if let Some((_, host_part)) = rest.rsplit_once('@') {
            return format!("{}://***@{}", scheme, host_part);
        }
    }
    "***".to_string()
}

fn sanitize_proxy_error_text(err_msg: &str, proxy_url: Option<&str>) -> String {
    let mut sanitized = err_msg.to_string();
    if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let masked = redact_proxy_url(raw);
        sanitized = sanitized.replace(raw, &masked);
        if let Ok(parsed) = Url::parse(raw) {
            if let Some(pass) = parsed.password() {
                if !pass.is_empty() {
                    sanitized = sanitized.replace(pass, "***");
                }
            }
        }
    }
    sanitized
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NetworkTestResult {
    pub ok: bool,
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    pub effective_mode: String,
    pub redacted_proxy: Option<String>,
    pub target_url: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HttpDialogueRecord {
    pub event: String,
    pub method: Option<String>,
    pub url: String,
    pub segment_id: Option<u32>,
    pub status_code: Option<u16>,
    pub req_headers: BTreeMap<String, String>,
    pub resp_headers: BTreeMap<String, String>,
    pub latency_ms: Option<u64>,
    pub bytes_transferred: Option<u64>,
    pub error_code: Option<String>,
    pub hint_for_ai: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct TransferProgress {
    pub bytes_received: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub active_segments: usize,
}

#[derive(Debug, Clone)]
pub struct TransferConfig {
    pub task_id: String,
    pub url: String,
    pub output_dir: PathBuf,
    pub file_name_hint: String,
    pub max_connections: u8,
    pub min_block_bytes: u64,
    pub collision_policy: CollisionPolicy,
    pub extra_headers: BTreeMap<String, String>,
    pub network_mode: String,
    pub proxy_url: Option<String>,
    pub expected_sha256: Option<String>,
    pub compute_sha256: bool,
    pub checkpoint_interval_bytes: u64,
    pub slow_rescue_grace_ms: u64,
    pub enable_endgame: bool,
    pub ramp_interval_ms: u64,
    pub global_connection_budget: usize,
}

impl TransferConfig {
    pub fn new(
        task_id: impl Into<String>,
        url: impl Into<String>,
        output_dir: PathBuf,
        file_name_hint: impl Into<String>,
    ) -> Self {
        Self {
            task_id: task_id.into(),
            url: url.into(),
            output_dir,
            file_name_hint: file_name_hint.into(),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            min_block_bytes: MIN_WORK_BLOCK_BYTES,
            collision_policy: CollisionPolicy::Rename,
            extra_headers: BTreeMap::new(),
            network_mode: "system".to_string(),
            proxy_url: None,
            expected_sha256: None,
            compute_sha256: true,
            checkpoint_interval_bytes: DEFAULT_CHECKPOINT_INTERVAL_BYTES,
            slow_rescue_grace_ms: DEFAULT_SLOW_RESCUE_GRACE_MS,
            enable_endgame: true,
            ramp_interval_ms: DEFAULT_RAMP_INTERVAL_MS,
            global_connection_budget: DEFAULT_GLOBAL_CONNECTION_BUDGET,
        }
    }

    pub fn effective_proxy_url(&self) -> Option<&str> {
        if matches!(self.network_mode.trim().to_ascii_lowercase().as_str(), "manual" | "proxy") {
            self.proxy_url.as_deref().map(str::trim).filter(|s| !s.is_empty())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferResult {
    pub final_path: PathBuf,
    pub bytes_received: u64,
    pub total_bytes: Option<u64>,
    pub sha256: String,
    pub resumed_from_bytes: u64,
    pub used_multi_segment: bool,
}

struct ProbeOutcome {
    effective_url: String,
    forward_credentials: bool,
    url_credentials: Option<(String, String)>,
    validator: SourceValidator,
    supports_range: bool,
}

struct SegmentLiveControl {
    target_end: AtomicU64,
    evicted: AtomicBool,
}

struct PlannerRuntime {
    planner: SegmentPlanner,
    validator: SourceValidator,
    part_path: PathBuf,
    state_path: PathBuf,
    final_path_hint: PathBuf,
    expected_sha256: Option<String>,
    task_id: String,
    generation: u64,
    last_checkpoint_bytes: u64,
    last_checkpoint_at: Instant,
    active_workers: usize,
    resumed_from_bytes: u64,
    started_at: Instant,
    last_progress_emit: Instant,
    speed_window_at: Instant,
    speed_window_bytes: u64,
    last_speed_bps: u64,
    live_controls: HashMap<u32, (String, Arc<SegmentLiveControl>)>,
}

impl PlannerRuntime {
    fn register_live_control(
        &mut self,
        segment_id: u32,
        worker_id: &str,
        target_end: u64,
    ) -> Arc<SegmentLiveControl> {
        let ctrl = Arc::new(SegmentLiveControl {
            target_end: AtomicU64::new(target_end),
            evicted: AtomicBool::new(false),
        });
        if let Some((_, old)) = self
            .live_controls
            .insert(segment_id, (worker_id.to_string(), Arc::clone(&ctrl)))
        {
            old.evicted.store(true, Ordering::Release);
        }
        ctrl
    }

    fn sync_live_controls(&mut self) {
        let mut stale_ids = Vec::new();
        for (&seg_id, (owner, ctrl)) in &self.live_controls {
            match self.planner.segments.iter().find(|s| s.segment_id == seg_id) {
                Some(seg) => {
                    ctrl.target_end.store(seg.end, Ordering::Release);
                    if seg.active_worker.as_deref() != Some(owner.as_str())
                        || seg.committed_offset >= seg.end
                    {
                        ctrl.evicted.store(true, Ordering::Release);
                        stale_ids.push(seg_id);
                    }
                }
                None => {
                    ctrl.evicted.store(true, Ordering::Release);
                    stale_ids.push(seg_id);
                }
            }
        }
        for id in stale_ids {
            self.live_controls.remove(&id);
        }
    }
}

fn sanitize_task_token(task_id: &str) -> String {
    let cleaned: String = task_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(36)
        .collect();
    if cleaned.is_empty() {
        "task".to_string()
    } else {
        cleaned
    }
}

pub(crate) fn build_http_client(
    network_mode: &str,
    proxy_url: Option<&str>,
    connect_timeout: Duration,
    total_timeout: Option<Duration>,
) -> Result<reqwest::Client, ErrorDetail> {
    build_http_client_with_options(
        network_mode,
        proxy_url,
        connect_timeout,
        total_timeout,
        false,
        false,
    )
}

fn build_http_client_with_options(
    network_mode: &str,
    proxy_url: Option<&str>,
    connect_timeout: Duration,
    total_timeout: Option<Duration>,
    force_http1: bool,
    follow_redirects: bool,
) -> Result<reqwest::Client, ErrorDetail> {
    let redirect_policy = if follow_redirects {
        reqwest::redirect::Policy::limited(MAX_REDIRECTS)
    } else {
        reqwest::redirect::Policy::none()
    };
    let mut builder = reqwest::Client::builder()
        .redirect(redirect_policy)
        .tcp_nodelay(true)
        .pool_max_idle_per_host(32)
        .connect_timeout(connect_timeout);
    if force_http1 {
        // Force distinct TCP connections for parallel Range segments instead of multiplexing onto one HTTP/2 stream window.
        builder = builder.http1_only();
    }

    if let Some(timeout) = total_timeout {
        builder = builder.timeout(timeout);
    }

    let mode = normalize_network_mode(network_mode);
    match mode.as_str() {
        "direct" => {
            builder = builder.no_proxy();
        }
        "manual" => {
            let proxy_raw = proxy_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ErrorDetail {
                    code: ErrorCode::InvalidRequest,
                    message: "Manual network mode requires a proxy URL".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                })?;
            let parsed_proxy = Url::parse(proxy_raw).map_err(|e| ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: format!("Invalid proxy URL '{}': {}", redact_proxy_url(proxy_raw), e),
                retryable: false,
                retry_after_ms: None,
            })?;
            if !matches!(
                parsed_proxy.scheme(),
                "http" | "https" | "socks5" | "socks5h"
            ) {
                return Err(ErrorDetail {
                    code: ErrorCode::InvalidRequest,
                    message: format!(
                        "Unsupported proxy scheme '{}' (expected http|https|socks5|socks5h)",
                        parsed_proxy.scheme()
                    ),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
            // Do NOT call `.no_proxy()` when an explicit proxy is configured; reqwest's `.no_proxy()` clears custom proxies.
            let effective_proxy = normalize_proxy_url_for_remote_dns(proxy_raw);
            let proxy = reqwest::Proxy::all(&effective_proxy).map_err(|e| ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: format!(
                    "Invalid proxy URL '{}': {}",
                    redact_proxy_url(proxy_raw),
                    sanitize_proxy_error_text(&e.to_string(), Some(proxy_raw))
                ),
                retryable: false,
                retry_after_ms: None,
            })?;
            builder = builder.proxy(proxy);
        }
        _ => {}
    }

    builder.build().map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!(
            "Failed to construct HTTP client: {}",
            sanitize_proxy_error_text(&e.to_string(), proxy_url)
        ),
        retryable: false,
        retry_after_ms: None,
    })
}

/// Returns a process-wide pooled `reqwest::Client` keyed by `(network_mode, effective_proxy)`
/// so multi-file downloads (e.g. Hugging Face repos) reuse live TLS sessions and HTTP keep-alive sockets.
pub(crate) fn pooled_http_client(
    network_mode: &str,
    proxy_url: Option<&str>,
) -> Result<reqwest::Client, ErrorDetail> {
    static POOL: OnceLock<Mutex<HashMap<(String, Option<String>), reqwest::Client>>> =
        OnceLock::new();
    let mode = normalize_network_mode(network_mode);
    let proxy_key = if mode == "manual" {
        proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_proxy_url_for_remote_dns)
    } else {
        None
    };
    let key = (mode.clone(), proxy_key.clone());
    let map = POOL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(existing) = guard.get(&key)
    {
        return Ok(existing.clone());
    }
    let fresh = build_http_client_with_options(
        &mode,
        proxy_key.as_deref(),
        Duration::from_secs(20),
        None,
        true,
        false,
    )?;
    if let Ok(mut guard) = map.lock() {
        if guard.len() >= 16 {
            guard.clear();
        }
        guard.insert(key, fresh.clone());
    }
    Ok(fresh)
}

/// Returns a process-wide pooled general-purpose `reqwest::Client` (HTTP/2 + TLS keep-alive)
/// keyed by `(network_mode, effective_proxy, timeout_ms, follow_redirects)`.
pub fn pooled_general_http_client(
    network_mode: &str,
    proxy_url: Option<&str>,
    timeout_ms: Option<u64>,
    follow_redirects: bool,
) -> Result<reqwest::Client, ErrorDetail> {
    static GENERAL_POOL: OnceLock<
        Mutex<HashMap<(String, Option<String>, Option<u64>, bool), reqwest::Client>>,
    > = OnceLock::new();
    let mode = normalize_network_mode(network_mode);
    let proxy_key = if mode == "manual" {
        proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_proxy_url_for_remote_dns)
    } else {
        None
    };
    let key = (mode.clone(), proxy_key.clone(), timeout_ms, follow_redirects);
    let map = GENERAL_POOL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(existing) = guard.get(&key)
    {
        return Ok(existing.clone());
    }
    let fresh = build_http_client_with_options(
        &mode,
        proxy_key.as_deref(),
        Duration::from_secs(15),
        timeout_ms.map(Duration::from_millis),
        false,
        follow_redirects,
    )?;
    if let Ok(mut guard) = map.lock() {
        if guard.len() >= 32 {
            guard.clear();
        }
        guard.insert(key, fresh.clone());
    }
    Ok(fresh)
}

#[cfg(windows)]
fn try_mark_sparse_file(file: &File) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            h_device: *mut c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
    }
    let mut bytes_returned: u32 = 0;
    unsafe {
        let _ = DeviceIoControl(
            file.as_raw_handle().cast::<c_void>(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn try_mark_sparse_file(_file: &File) {}

#[cfg(windows)]
fn write_all_at_offset(file: &File, mut offset: u64, mut buf: &[u8]) -> Result<(), ErrorDetail> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let written = file.seek_write(buf, offset).map_err(|e| ErrorDetail {
            code: ErrorCode::DiskFull,
            message: format!("Failed to write part file at offset {}: {}", offset, e),
            retryable: false,
            retry_after_ms: None,
        })?;
        if written == 0 {
            return Err(ErrorDetail {
                code: ErrorCode::DiskFull,
                message: "Zero-byte write to part file".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        offset += written as u64;
        buf = &buf[written..];
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at_offset(file: &File, offset: u64, buf: &[u8]) -> Result<(), ErrorDetail> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset).map_err(|e| ErrorDetail {
        code: ErrorCode::DiskFull,
        message: format!("Failed to write part file at offset {}: {}", offset, e),
        retryable: false,
        retry_after_ms: None,
    })
}

/// Typed proof that bytes up to this offset have already been written to the OS file.
/// Prevents committing unflushed RAM buffer offsets into `SegmentPlanner` or checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlushedOffset(u64);

/// Coalesces small HTTP chunks in memory and only yields a `FlushedOffset` after
/// positioned OS writes succeed, making unflushed-progress commits a compile-time error.
struct SegmentWriteBuffer {
    flushed_offset: u64,
    buf: Vec<u8>,
}

impl SegmentWriteBuffer {
    fn new(start_offset: u64, capacity: usize) -> Self {
        Self {
            flushed_offset: start_offset,
            buf: Vec::with_capacity(capacity),
        }
    }

    #[inline]
    fn flushed_offset(&self) -> FlushedOffset {
        FlushedOffset(self.flushed_offset)
    }

    #[inline]
    fn buffered_end(&self) -> u64 {
        self.flushed_offset.saturating_add(self.buf.len() as u64)
    }

    #[inline]
    fn len(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline]
    fn push_slice(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    #[inline]
    fn discard(&mut self) {
        self.buf.clear();
    }

    fn take_write_slice(&mut self, max_end: Option<u64>) -> Option<(u64, Vec<u8>, usize)> {
        if self.buf.is_empty() {
            return None;
        }
        let write_len = match max_end {
            Some(end) => {
                let rem = end.saturating_sub(self.flushed_offset) as usize;
                self.buf.len().min(rem)
            }
            None => self.buf.len(),
        };
        if write_len == 0 {
            self.buf.clear();
            return None;
        }
        let start_off = self.flushed_offset;
        let taken = std::mem::take(&mut self.buf);
        Some((start_off, taken, write_len))
    }

    fn restore_after_write(&mut self, mut buf: Vec<u8>, new_flushed_offset: u64) -> FlushedOffset {
        buf.clear();
        self.buf = buf;
        self.flushed_offset = new_flushed_offset;
        FlushedOffset(self.flushed_offset)
    }

    #[allow(dead_code)]
    fn flush_up_to(
        &mut self,
        file: &File,
        max_end: Option<u64>,
    ) -> Result<FlushedOffset, ErrorDetail> {
        if self.buf.is_empty() {
            return Ok(self.flushed_offset());
        }
        let write_len = match max_end {
            Some(end) => {
                let rem = end.saturating_sub(self.flushed_offset) as usize;
                self.buf.len().min(rem)
            }
            None => self.buf.len(),
        };
        if write_len > 0 {
            write_all_at_offset(file, self.flushed_offset, &self.buf[..write_len])?;
            self.flushed_offset += write_len as u64;
        }
        self.buf.clear();
        Ok(FlushedOffset(self.flushed_offset))
    }
}

fn commit_flushed_progress(
    rt: &mut PlannerRuntime,
    worker_id: &str,
    segment_id: u32,
    seg_gen: u64,
    flushed: FlushedOffset,
) -> Result<(), ErrorDetail> {
    rt.planner
        .commit_progress_by_worker(worker_id, segment_id, seg_gen, flushed.0)?;
    let elapsed_ms = rt.started_at.elapsed().as_millis() as u64;
    rt.planner.note_segment_progress(segment_id, elapsed_ms);
    Ok(())
}

/// Probes network/proxy reachability against `target_url` with credential redaction and zero silent fallback.
pub async fn test_network_connectivity(
    network_mode: &str,
    proxy_url: Option<&str>,
    target_url: &str,
    timeout_ms: u64,
) -> NetworkTestResult {
    let effective_mode = normalize_network_mode(network_mode);
    let cleaned_proxy = if effective_mode == "manual" {
        proxy_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_proxy_url_for_remote_dns)
    } else {
        None
    };
    let redacted_proxy = cleaned_proxy.as_deref().map(redact_proxy_url);

    let trimmed_target = target_url.trim();
    let display_target = if trimmed_target.is_empty() {
        DEFAULT_CONNECTIVITY_TEST_URL.to_string()
    } else {
        trimmed_target.to_string()
    };
    let Ok(parsed_target) = Url::parse(&display_target) else {
        return NetworkTestResult {
            ok: false,
            status_code: None,
            latency_ms: 0,
            effective_mode,
            redacted_proxy,
            target_url: mdm_ipc::redact_sensitive_url(&display_target),
            error: Some(format!(
                "Invalid test URL '{}'",
                mdm_ipc::redact_sensitive_url(&display_target)
            )),
        };
    };
    if !matches!(parsed_target.scheme(), "http" | "https") {
        return NetworkTestResult {
            ok: false,
            status_code: None,
            latency_ms: 0,
            effective_mode,
            redacted_proxy,
            target_url: mdm_ipc::redact_sensitive_url(parsed_target.as_str()),
            error: Some(format!(
                "Unsupported URL scheme '{}' (only http/https supported)",
                parsed_target.scheme()
            )),
        };
    }

    let timeout = Duration::from_millis(timeout_ms.clamp(100, 15_000));
    let safe_target = mdm_ipc::redact_sensitive_url(parsed_target.as_str());
    let client = match build_http_client(
        &effective_mode,
        cleaned_proxy.as_deref(),
        timeout,
        Some(timeout),
    ) {
        Ok(c) => c,
        Err(err) => {
            return NetworkTestResult {
                ok: false,
                status_code: None,
                latency_ms: 0,
                effective_mode,
                redacted_proxy,
                target_url: safe_target,
                error: Some(sanitize_proxy_error_text(
                    &err.message,
                    cleaned_proxy.as_deref(),
                )),
            };
        }
    };

    let started = Instant::now();
    match client.get(parsed_target.as_str()).send().await {
        Ok(resp) => {
            let status = resp.status();
            let code = status.as_u16();
            let ok = status.is_success() || status.is_redirection();
            NetworkTestResult {
                ok,
                status_code: Some(code),
                latency_ms: started.elapsed().as_millis() as u64,
                effective_mode,
                redacted_proxy,
                target_url: safe_target,
                error: if ok {
                    None
                } else {
                    Some(format!("Proxy/target returned HTTP {}", code))
                },
            }
        }
        Err(err) => NetworkTestResult {
            ok: false,
            status_code: None,
            latency_ms: started.elapsed().as_millis() as u64,
            effective_mode,
            redacted_proxy,
            target_url: safe_target,
            error: Some(sanitize_proxy_error_text(
                &err.to_string(),
                cleaned_proxy.as_deref(),
            )),
        },
    }
}

fn build_request_headers(
    extra_headers: &BTreeMap<String, String>,
    allow_credentials: bool,
    range_header: Option<&str>,
    if_range: Option<&str>,
    dynamic_auth: Option<&str>,
) -> (HeaderMap, BTreeMap<String, String>) {
    let mut map = HeaderMap::new();
    let mut logged = BTreeMap::new();

    map.insert(
        reqwest::header::USER_AGENT,
        HeaderValue::from_static("RushDrop/0.7"),
    );
    logged.insert("User-Agent".to_string(), "RushDrop/0.7".to_string());

    map.insert(
        reqwest::header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    logged.insert("Accept-Encoding".to_string(), "identity".to_string());

    if let Some(r) = range_header {
        if let Ok(val) = HeaderValue::from_str(r) {
            map.insert(reqwest::header::RANGE, val);
            logged.insert("Range".to_string(), r.to_string());
        }
    }
    if let Some(ir) = if_range {
        if let Ok(val) = HeaderValue::from_str(ir) {
            map.insert(reqwest::header::IF_RANGE, val);
            logged.insert("If-Range".to_string(), ir.to_string());
        }
    }

    for (k, v) in extra_headers {
        let is_cred = k.eq_ignore_ascii_case("authorization")
            || k.eq_ignore_ascii_case("cookie")
            || k.eq_ignore_ascii_case("proxy-authorization");
        if is_cred && !allow_credentials {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.insert(name, val);
            logged.insert(
                k.clone(),
                if is_cred {
                    "[REDACTED]".to_string()
                } else {
                    v.clone()
                },
            );
        }
    }

    if allow_credentials {
        if let Some(auth_val) = dynamic_auth {
            if let Ok(val) = HeaderValue::from_str(auth_val) {
                map.insert(reqwest::header::AUTHORIZATION, val);
                logged.insert("Authorization".to_string(), "[REDACTED]".to_string());
            }
        }
    }

    (map, logged)
}

fn headers_to_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers.iter() {
        if let Ok(val_str) = v.to_str() {
            out.insert(k.as_str().to_string(), val_str.to_string());
        }
    }
    out
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn map_reqwest_error(err: reqwest::Error, has_proxy: bool) -> ErrorDetail {
    let message = if has_proxy {
        format!(
            "HTTP error under configured proxy (direct fallback disabled): {}",
            err
        )
    } else {
        format!("HTTP transport error: {}", err)
    };
    ErrorDetail {
        code: ErrorCode::NetworkError,
        message,
        retryable: true,
        retry_after_ms: Some(3_000),
    }
}

fn classify_terminal_http_status(status: u16, headers: &HeaderMap) -> ErrorDetail {
    let retry_after_ms = header_str(headers, "retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.saturating_mul(1000));
    match status {
        401 | 403 => ErrorDetail {
            code: ErrorCode::AuthRequired,
            message: format!("Server rejected request with HTTP {}", status),
            retryable: false,
            retry_after_ms: None,
        },
        404 | 410 => ErrorDetail {
            code: ErrorCode::NotFound,
            message: format!("Remote resource not found (HTTP {})", status),
            retryable: false,
            retry_after_ms: None,
        },
        429 | 503 => ErrorDetail {
            code: ErrorCode::RateLimited,
            message: format!("Rate limited or temporarily unavailable (HTTP {})", status),
            retryable: true,
            retry_after_ms: retry_after_ms.or(Some(30_000)),
        },
        _ => ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Unexpected HTTP status {}", status),
            retryable: status >= 500,
            retry_after_ms,
        },
    }
}

fn request_uri_for_digest(raw_url: &str) -> String {
    match Url::parse(raw_url) {
        Ok(u) => match u.query() {
            Some(q) => format!("{}?{}", u.path(), q),
            None => u.path().to_string(),
        },
        Err(_) => "/".to_string(),
    }
}

/// Sends an HTTP request while manually resolving redirects so every hop is logged,
/// URL userinfo is never forwarded blindly or logged, `Authorization` / `Cookie`
/// are stripped on cross-origin hops, and 401 Basic / RFC 7616 SHA-256 Digest challenges
/// are handled without SSPI fallback downgrades.
#[allow(clippy::too_many_arguments)]
async fn send_with_redirects<F>(
    client: &reqwest::Client,
    method: reqwest::Method,
    initial_url: &str,
    extra_headers: &BTreeMap<String, String>,
    initial_forward_creds: bool,
    initial_creds: Option<&(String, String)>,
    range_header: Option<&str>,
    if_range: Option<&str>,
    segment_id: Option<u32>,
    has_proxy: bool,
    on_dialogue: &F,
) -> Result<(reqwest::Response, String, bool), ErrorDetail>
where
    F: Fn(HttpDialogueRecord) + Send + Sync,
{
    let (clean_initial, extracted_creds) = extract_url_credentials(initial_url);
    let active_creds = initial_creds.cloned().or(extracted_creds);
    let mut current_url = clean_initial;
    let mut forward_creds = initial_forward_creds;
    let mut dynamic_auth: Option<String> = None;
    let mut auth_retried_for_hop = false;

    for _hop in 0..=(MAX_REDIRECTS + 4) {
        let (headers, req_logged) = build_request_headers(
            extra_headers,
            forward_creds,
            range_header,
            if_range,
            dynamic_auth.as_deref(),
        );
        on_dialogue(HttpDialogueRecord {
            event: "http_request".to_string(),
            method: Some(method.as_str().to_string()),
            url: current_url.clone(),
            segment_id,
            status_code: None,
            req_headers: req_logged,
            resp_headers: BTreeMap::new(),
            latency_ms: None,
            bytes_transferred: None,
            error_code: None,
            hint_for_ai: None,
        });

        let t0 = Instant::now();
        let resp = client
            .request(method.clone(), &current_url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| {
                let detail = map_reqwest_error(e, has_proxy);
                on_dialogue(HttpDialogueRecord {
                    event: "error".to_string(),
                    method: Some(method.as_str().to_string()),
                    url: current_url.clone(),
                    segment_id,
                    status_code: None,
                    req_headers: BTreeMap::new(),
                    resp_headers: BTreeMap::new(),
                    latency_ms: Some(t0.elapsed().as_millis() as u64),
                    bytes_transferred: None,
                    error_code: Some(format!("{:?}", detail.code)),
                    hint_for_ai: Some(detail.message.clone()),
                });
                detail
            })?;

        let status = resp.status().as_u16();
        let resp_logged = headers_to_map(resp.headers());
        let latency_ms = t0.elapsed().as_millis() as u64;

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = header_str(resp.headers(), "location") else {
                return Err(ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: format!("HTTP {} redirect missing Location header", status),
                    retryable: false,
                    retry_after_ms: None,
                });
            };
            let base = Url::parse(&current_url).map_err(|e| ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: format!("Invalid URL '{}': {}", current_url, e),
                retryable: false,
                retry_after_ms: None,
            })?;
            let resolved = base.join(loc.trim()).map_err(|e| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("Invalid redirect Location '{}': {}", loc, e),
                retryable: false,
                retry_after_ms: None,
            })?;
            let (next_clean_url, _) = extract_url_credentials(resolved.as_str());
            let same_origin = should_forward_credentials_on_redirect(&current_url, &next_clean_url);
            forward_creds = forward_creds && same_origin;
            dynamic_auth = None;
            auth_retried_for_hop = false;

            on_dialogue(HttpDialogueRecord {
                event: "redirect".to_string(),
                method: Some(method.as_str().to_string()),
                url: next_clean_url.clone(),
                segment_id,
                status_code: Some(status),
                req_headers: BTreeMap::new(),
                resp_headers: resp_logged,
                latency_ms: Some(latency_ms),
                bytes_transferred: None,
                error_code: None,
                hint_for_ai: Some(if same_origin {
                    "Same-origin redirect".to_string()
                } else {
                    "Cross-origin redirect: stripped Authorization/Cookie".to_string()
                }),
            });

            current_url = next_clean_url;
            continue;
        }

        if status == 401 {
            let raw_auth_vals: Vec<&str> = resp
                .headers()
                .get_all(reqwest::header::WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect();
            let parsed_challenges = parse_www_authenticate_headers(&raw_auth_vals);
            let schemes: Vec<AuthScheme> = parsed_challenges.iter().map(|c| c.scheme).collect();
            let selected_scheme = if schemes.is_empty() {
                None
            } else {
                match select_auth_challenge(&schemes, false) {
                    Ok(s) => Some(s),
                    Err(err) => {
                        on_dialogue(HttpDialogueRecord {
                            event: "http_response".to_string(),
                            method: Some(method.as_str().to_string()),
                            url: current_url.clone(),
                            segment_id,
                            status_code: Some(status),
                            req_headers: BTreeMap::new(),
                            resp_headers: resp_logged,
                            latency_ms: Some(latency_ms),
                            bytes_transferred: None,
                            error_code: Some("AuthRequired".to_string()),
                            hint_for_ai: Some(err.message.clone()),
                        });
                        return Err(err);
                    }
                }
            };

            if !auth_retried_for_hop && forward_creds {
                if let (Some(scheme), Some((user, pass))) = (selected_scheme, &active_creds)
                {
                    let auth_val = match scheme {
                        AuthScheme::Basic => Some(build_basic_auth_header(user, pass)),
                        AuthScheme::Digest => {
                            let ch = parsed_challenges
                                .iter()
                                .find(|c| c.scheme == AuthScheme::Digest)
                                .expect("digest challenge present");
                            let uri = request_uri_for_digest(&current_url);
                            let cnonce = "0a4f113b";
                            Some(build_digest_auth_header(
                                method.as_str(),
                                &uri,
                                user,
                                pass,
                                ch,
                                1,
                                cnonce,
                            )?)
                        }
                        _ => None,
                    };
                    if let Some(header_val) = auth_val {
                        on_dialogue(HttpDialogueRecord {
                            event: "http_response".to_string(),
                            method: Some(method.as_str().to_string()),
                            url: current_url.clone(),
                            segment_id,
                            status_code: Some(status),
                            req_headers: BTreeMap::new(),
                            resp_headers: resp_logged,
                            latency_ms: Some(latency_ms),
                            bytes_transferred: None,
                            error_code: Some("HTTP_401".to_string()),
                            hint_for_ai: Some(format!(
                                "Received 401 challenge ({:?}); retrying with redacted credentials",
                                scheme
                            )),
                        });
                        dynamic_auth = Some(header_val);
                        auth_retried_for_hop = true;
                        continue;
                    }
                }
            }
        }

        on_dialogue(HttpDialogueRecord {
            event: "http_response".to_string(),
            method: Some(method.as_str().to_string()),
            url: current_url.clone(),
            segment_id,
            status_code: Some(status),
            req_headers: BTreeMap::new(),
            resp_headers: resp_logged,
            latency_ms: Some(latency_ms),
            bytes_transferred: None,
            error_code: if status >= 400 {
                Some(format!("HTTP_{}", status))
            } else {
                None
            },
            hint_for_ai: if status == 401 && !forward_creds {
                Some("Cross-origin redirect: credentials withheld on 401 challenge".to_string())
            } else {
                None
            },
        });

        return Ok((resp, current_url, forward_creds));
    }

    Err(ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Exceeded {} HTTP redirects", MAX_REDIRECTS),
        retryable: false,
        retry_after_ms: None,
    })
}

async fn probe_source<F>(
    client: &reqwest::Client,
    config: &TransferConfig,
    has_proxy: bool,
    on_dialogue: &F,
) -> Result<ProbeOutcome, ErrorDetail>
where
    F: Fn(HttpDialogueRecord) + Send + Sync,
{
    let (_, extracted_creds) = extract_url_credentials(&config.url);
    let (head_resp, eff_url, creds) = send_with_redirects(
        client,
        reqwest::Method::HEAD,
        &config.url,
        &config.extra_headers,
        true,
        extracted_creds.as_ref(),
        None,
        None,
        None,
        has_proxy,
        on_dialogue,
    )
    .await?;

    let active_creds = if creds { extracted_creds } else { None };
    let head_status = head_resp.status().as_u16();
    if head_status == 200 {
        let headers = head_resp.headers();
        let total_bytes = header_str(headers, "content-length")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| head_resp.content_length());
        let etag = header_str(headers, "etag");
        let last_modified = header_str(headers, "last-modified");
        let content_encoding = header_str(headers, "content-encoding");
        let accept_ranges = header_str(headers, "accept-ranges")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();

        let validator =
            SourceValidator::from_headers(etag, last_modified, total_bytes, content_encoding);

        if accept_ranges == "bytes" {
            return Ok(ProbeOutcome {
                effective_url: eff_url,
                forward_credentials: creds,
                url_credentials: active_creds,
                validator,
                supports_range: true,
            });
        }
        if accept_ranges == "none" || total_bytes.is_none() || total_bytes == Some(0) {
            return Ok(ProbeOutcome {
                effective_url: eff_url,
                forward_credentials: creds,
                url_credentials: active_creds,
                validator,
                supports_range: false,
            });
        }
        // HEAD omitted Accept-Ranges: run a 1-byte Range GET probe to verify server support
    } else if !matches!(head_status, 405 | 501 | 403) {
        return Err(classify_terminal_http_status(head_status, head_resp.headers()));
    }

    let (probe_resp, probe_url, probe_creds) = send_with_redirects(
        client,
        reqwest::Method::GET,
        &eff_url,
        &config.extra_headers,
        creds,
        active_creds.as_ref(),
        Some("bytes=0-0"),
        None,
        None,
        has_proxy,
        on_dialogue,
    )
    .await?;

    let probe_url_creds = if probe_creds { active_creds } else { None };
    let status = probe_resp.status().as_u16();
    let headers = probe_resp.headers();
    let etag = header_str(headers, "etag");
    let last_modified = header_str(headers, "last-modified");
    let content_encoding = header_str(headers, "content-encoding");

    match status {
        206 => {
            let cr_hdr = header_str(headers, "content-range").ok_or_else(|| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: "HTTP 206 probe missing Content-Range".to_string(),
                retryable: false,
                retry_after_ms: None,
            })?;
            let cr = parse_content_range(cr_hdr)?;
            let validator =
                SourceValidator::from_headers(etag, last_modified, cr.total, content_encoding);
            Ok(ProbeOutcome {
                effective_url: probe_url,
                forward_credentials: probe_creds,
                url_credentials: probe_url_creds,
                validator,
                supports_range: true,
            })
        }
        200 => {
            let total_bytes = header_str(headers, "content-length")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .or_else(|| probe_resp.content_length());
            let validator =
                SourceValidator::from_headers(etag, last_modified, total_bytes, content_encoding);
            Ok(ProbeOutcome {
                effective_url: probe_url,
                forward_credentials: probe_creds,
                url_credentials: probe_url_creds,
                validator,
                supports_range: false,
            })
        }
        _ => Err(classify_terminal_http_status(status, headers)),
    }
}

fn build_runtime_checkpoint(rt: &PlannerRuntime) -> TransferCheckpoint {
    let intervals: Vec<ByteInterval> = rt
        .planner
        .segments
        .iter()
        .filter(|s| s.committed_offset > s.start)
        .map(|s| ByteInterval {
            start: s.start,
            end: s.committed_offset,
        })
        .collect();
    TransferCheckpoint {
        schema_version: mdm_ipc::CURRENT_SCHEMA_VERSION,
        task_id: rt.task_id.clone(),
        checkpoint_generation: rt.generation,
        source_validator: rt.validator.clone(),
        total_bytes: rt.validator.total_bytes,
        part_path: rt.part_path.to_string_lossy().to_string(),
        final_path: rt.final_path_hint.to_string_lossy().to_string(),
        synced_intervals: intervals,
        expected_sha256: rt.expected_sha256.clone(),
    }
}

pub(crate) async fn acquire_rate_budget(
    limiter: &SharedRateLimiter,
    requested: usize,
    cancel_flag: &AtomicBool,
) -> Result<usize, ErrorDetail> {
    loop {
        if cancel_flag.load(Ordering::Acquire) {
            return Err(ErrorDetail {
                code: ErrorCode::Cancelled,
                message: "Download cancelled".to_string(),
                retryable: true,
                retry_after_ms: None,
            });
        }
        let (granted, wait_ms) = limiter.acquire(requested);
        if granted > 0 {
            return Ok(granted);
        }
        tokio::time::sleep(Duration::from_millis(wait_ms.min(25))).await;
    }
}

async fn buffer_chunk_rate_limited(
    write_buf: &mut SegmentWriteBuffer,
    bytes: &[u8],
    limiter: &SharedRateLimiter,
    cancel_flag: &AtomicBool,
) -> Result<(), ErrorDetail> {
    let mut pos = 0usize;
    while pos < bytes.len() {
        let granted = acquire_rate_budget(limiter, bytes.len() - pos, cancel_flag).await?;
        write_buf.push_slice(&bytes[pos..pos + granted]);
        pos += granted;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn flush_segment_buffer<P>(
    buf: &mut SegmentWriteBuffer,
    part_file: &Arc<File>,
    runtime: &Arc<Mutex<PlannerRuntime>>,
    worker_id: &str,
    segment_id: u32,
    downgraded_single_stream: bool,
    config: &TransferConfig,
    seg_gen: &mut u64,
    target_end: &mut u64,
    split_aborted: &mut bool,
    on_progress: &Arc<P>,
) -> Result<(), ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync + 'static,
{
    if buf.is_empty() {
        return Ok(());
    }
    if downgraded_single_stream {
        let Some((start_off, taken, write_len)) = buf.take_write_slice(None) else {
            return Ok(());
        };
        let file_clone = Arc::clone(part_file);
        let returned = tokio::task::spawn_blocking(move || {
            write_all_at_offset(&file_clone, start_off, &taken[..write_len])?;
            Ok::<Vec<u8>, ErrorDetail>(taken)
        })
        .await
        .map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Disk write task panicked: {}", e),
            retryable: false,
            retry_after_ms: None,
        })??;
        let _ = buf.restore_after_write(returned, start_off + write_len as u64);
        return Ok(());
    }

    // Verify ownership & latest bounds BEFORE writing so an evicted worker never clobbers a rescuer.
    let max_end = {
        let rt = runtime.lock().unwrap();
        if rt.planner.segment_owner(segment_id) != Some(worker_id) {
            *split_aborted = true;
            buf.discard();
            return Ok(());
        }
        if let Some((latest_gen, _, latest_end)) = rt.planner.segment_bounds(segment_id) {
            if latest_gen != *seg_gen {
                *seg_gen = latest_gen;
                *target_end = latest_end;
            }
        }
        *target_end
    };
    if max_end <= buf.flushed_offset().0 {
        *split_aborted = true;
        buf.discard();
        return Ok(());
    }
    let Some((start_off, taken, write_len)) = buf.take_write_slice(Some(max_end)) else {
        *split_aborted = true;
        return Ok(());
    };
    let file_clone = Arc::clone(part_file);
    let returned = tokio::task::spawn_blocking(move || {
        write_all_at_offset(&file_clone, start_off, &taken[..write_len])?;
        Ok::<Vec<u8>, ErrorDetail>(taken)
    })
    .await
    .map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Disk write task panicked: {}", e),
        retryable: false,
        retry_after_ms: None,
    })??;
    let flushed = buf.restore_after_write(returned, start_off + write_len as u64);

    let mut emit_progress = None;
    let mut pending_checkpoint = None;
    {
        let mut rt = runtime.lock().unwrap();
        match commit_flushed_progress(&mut rt, worker_id, segment_id, *seg_gen, flushed) {
            Ok(()) => {}
            Err(e) if e.code == ErrorCode::RevisionConflict => {
                if rt.planner.segment_owner(segment_id) == Some(worker_id)
                    && let Some((new_gen, _, new_end)) = rt.planner.segment_bounds(segment_id)
                {
                    *seg_gen = new_gen;
                    *target_end = new_end;
                    if flushed.0 <= *target_end {
                        let _ = commit_flushed_progress(
                            &mut rt,
                            worker_id,
                            segment_id,
                            *seg_gen,
                            flushed,
                        );
                    }
                }
                *split_aborted = true;
            }
            Err(e) => return Err(e),
        }
        rt.sync_live_controls();

        let committed = rt.planner.total_committed_bytes();
        let now = Instant::now();
        if now.duration_since(rt.last_progress_emit) >= Duration::from_millis(100) {
            rt.last_progress_emit = now;
            let win_dt = now.duration_since(rt.speed_window_at).as_secs_f64();
            let speed_bps = if win_dt >= 0.25 {
                let win_bytes = committed.saturating_sub(rt.speed_window_bytes);
                let bps = ((win_bytes as f64) / win_dt) as u64;
                if win_dt >= 1.5 {
                    rt.speed_window_at = now;
                    rt.speed_window_bytes = committed;
                }
                rt.last_speed_bps = bps;
                bps
            } else if rt.last_speed_bps > 0 {
                rt.last_speed_bps
            } else {
                let elapsed = rt.started_at.elapsed().as_secs_f64().max(0.05);
                let delta = committed.saturating_sub(rt.resumed_from_bytes);
                ((delta as f64) / elapsed) as u64
            };
            emit_progress = Some(TransferProgress {
                bytes_received: committed,
                total_bytes: rt.validator.total_bytes,
                speed_bps,
                active_segments: rt.active_workers,
            });
        }
        let min_ckpt_ms = if config.checkpoint_interval_bytes >= DEFAULT_CHECKPOINT_INTERVAL_BYTES {
            PERIODIC_CHECKPOINT_MIN_INTERVAL_MS
        } else {
            0
        };
        if committed.saturating_sub(rt.last_checkpoint_bytes) >= config.checkpoint_interval_bytes
            && now.duration_since(rt.last_checkpoint_at) >= Duration::from_millis(min_ckpt_ms)
        {
            rt.generation += 1;
            rt.last_checkpoint_bytes = committed;
            rt.last_checkpoint_at = now;
            pending_checkpoint = Some((build_runtime_checkpoint(&rt), rt.state_path.clone()));
        }
    }

    if let Some((ckpt, state_path)) = pending_checkpoint {
        tokio::task::spawn_blocking(move || {
            let _ = ckpt.save_periodic_if_newer(&state_path);
        });
    }
    if let Some(p) = emit_progress {
        on_progress(p);
    }
    Ok(())
}

async fn run_segment_worker<P, F>(
    worker_id: String,
    preassigned_lease: Option<crate::planner::SegmentLease>,
    client: reqwest::Client,
    part_path: PathBuf,
    effective_url: String,
    forward_creds: bool,
    url_creds: Option<(String, String)>,
    config: TransferConfig,
    limiter: SharedRateLimiter,
    cancel_flag: Arc<AtomicBool>,
    runtime: Arc<Mutex<PlannerRuntime>>,
    on_progress: Arc<P>,
    on_dialogue: Arc<F>,
) -> Result<bool, ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync + 'static,
    F: Fn(HttpDialogueRecord) + Send + Sync + 'static,
{
    let has_proxy = config.effective_proxy_url().is_some();
    let mut downgraded_single_stream = false;
    let mut pending_lease = preassigned_lease;

    loop {
        if cancel_flag.load(Ordering::Acquire) {
            if let Some(lease) = pending_lease.take() {
                let mut rt = runtime.lock().unwrap();
                rt.planner.release_worker(lease.segment_id, &worker_id);
            }
            return Err(ErrorDetail {
                code: ErrorCode::Cancelled,
                message: "Download paused or cancelled".to_string(),
                retryable: true,
                retry_after_ms: None,
            });
        }

        let (lease, baseline_validator, has_nonzero, live_ctrl) = {
            let mut rt = runtime.lock().unwrap();
            let next_lease = match pending_lease.take() {
                Some(l) => Some(l),
                None => rt.planner.next_unassigned_segment(&worker_id),
            };
            let Some(lease) = next_lease else {
                break;
            };
            rt.active_workers += 1;
            let has_nonzero = rt.planner.has_committed_nonzero_segments();
            let live_ctrl = rt.register_live_control(lease.segment_id, &worker_id, lease.end);
            rt.sync_live_controls();
            (lease, rt.validator.clone(), has_nonzero, live_ctrl)
        };

        let mut seg_gen = lease.generation;
        let mut target_end = lease.end;
        let req_start = lease.committed_offset;

        if req_start >= target_end {
            let mut rt = runtime.lock().unwrap();
            rt.planner.release_worker(lease.segment_id, &worker_id);
            rt.active_workers = rt.active_workers.saturating_sub(1);
            continue;
        }

        let range_hdr = format!("bytes={}-{}", req_start, target_end - 1);
        let if_range = baseline_validator.if_range_header().map(str::to_string);

        let resp_res = send_with_redirects(
            &client,
            reqwest::Method::GET,
            &effective_url,
            &config.extra_headers,
            forward_creds,
            url_creds.as_ref(),
            Some(&range_hdr),
            if_range.as_deref(),
            Some(lease.segment_id),
            has_proxy,
            on_dialogue.as_ref(),
        )
        .await;

        let (mut resp, _url, _creds) = match resp_res {
            Ok(v) => v,
            Err(e) => {
                let mut rt = runtime.lock().unwrap();
                rt.planner.release_worker(lease.segment_id, &worker_id);
                rt.active_workers = rt.active_workers.saturating_sub(1);
                return Err(e);
            }
        };

        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        if matches!(status, 429 | 503) {
            let err = classify_terminal_http_status(status, &headers);
            on_dialogue(HttpDialogueRecord {
                event: "http_throttle".to_string(),
                method: Some("GET".to_string()),
                url: effective_url.clone(),
                segment_id: Some(lease.segment_id),
                status_code: Some(status),
                req_headers: BTreeMap::new(),
                resp_headers: headers_to_map(&headers),
                latency_ms: None,
                bytes_transferred: None,
                error_code: Some(format!("{:?}", err.code)),
                hint_for_ai: Some(err.message.clone()),
            });
            let mut rt = runtime.lock().unwrap();
            rt.planner.release_worker(lease.segment_id, &worker_id);
            rt.active_workers = rt.active_workers.saturating_sub(1);
            return Err(err);
        }
        let total_from_cr = header_str(&headers, "content-range")
            .and_then(|h| parse_content_range(h).ok())
            .and_then(|cr| cr.total)
            .or(baseline_validator.total_bytes);
        let resp_validator = SourceValidator::from_headers(
            header_str(&headers, "etag"),
            header_str(&headers, "last-modified"),
            total_from_cr,
            header_str(&headers, "content-encoding"),
        );

        let pre_decision = evaluate_range_response(
            status,
            req_start,
            target_end,
            header_str(&headers, "content-range"),
            // Pre-flight check validates status, Content-Range bounds, and validator before streaming;
            // exact body length is checked after stream completes.
            if status == 206 {
                header_str(&headers, "content-range")
                    .and_then(|h| parse_content_range(h).ok())
                    .and_then(|cr| match (cr.start, cr.end) {
                        (Some(s), Some(e)) => Some(e - s + 1),
                        _ => None,
                    })
                    .unwrap_or(0)
            } else {
                0
            },
            &baseline_validator,
            &resp_validator,
            has_nonzero,
            false,
        );

        let decision = match pre_decision {
            Ok(d) => d,
            Err(err) => {
                on_dialogue(HttpDialogueRecord {
                    event: "range_reject".to_string(),
                    method: Some("GET".to_string()),
                    url: effective_url.clone(),
                    segment_id: Some(lease.segment_id),
                    status_code: Some(status),
                    req_headers: BTreeMap::new(),
                    resp_headers: headers_to_map(&headers),
                    latency_ms: None,
                    bytes_transferred: None,
                    error_code: Some(format!("{:?}", err.code)),
                    hint_for_ai: Some(err.message.clone()),
                });
                let mut rt = runtime.lock().unwrap();
                rt.planner.release_worker(lease.segment_id, &worker_id);
                rt.active_workers = rt.active_workers.saturating_sub(1);
                return Err(err);
            }
        };

        let expected_resp_len = match decision {
            RangeResponseDecision::WritePartial {
                start,
                end_exclusive,
                ..
            } => Some(end_exclusive - start),
            RangeResponseDecision::DowngradeToSingleStream => {
                downgraded_single_stream = true;
                baseline_validator.total_bytes
            }
            RangeResponseDecision::TransitionToVerify => {
                let mut rt = runtime.lock().unwrap();
                rt.planner.release_worker(lease.segment_id, &worker_id);
                rt.active_workers = rt.active_workers.saturating_sub(1);
                continue;
            }
        };

        let part_file = Arc::new(
            OpenOptions::new()
                .write(true)
                .open(&part_path)
                .map_err(|e| ErrorDetail {
                    code: ErrorCode::DiskFull,
                    message: format!("Failed to open part file for segment write: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                })?,
        );

        let effective_buf_limit = SEGMENT_WRITE_BUFFER_BYTES
            .min((config.checkpoint_interval_bytes as usize).max(16 * 1024))
            .min(((config.min_block_bytes / 2) as usize).max(16 * 1024));
        let mut write_buf = SegmentWriteBuffer::new(
            req_start,
            effective_buf_limit.min(target_end.saturating_sub(req_start).max(16 * 1024) as usize),
        );
        let mut last_flush_at = Instant::now();

        let mut received_this_resp = 0u64;
        let mut split_aborted = false;

        loop {
            if cancel_flag.load(Ordering::Acquire) {
                let _ = flush_segment_buffer(
                    &mut write_buf,
                    &part_file,
                    &runtime,
                    &worker_id,
                    lease.segment_id,
                    downgraded_single_stream,
                    &config,
                    &mut seg_gen,
                    &mut target_end,
                    &mut split_aborted,
                    &on_progress,
                )
                .await;
                let mut rt = runtime.lock().unwrap();
                rt.planner.release_worker(lease.segment_id, &worker_id);
                rt.active_workers = rt.active_workers.saturating_sub(1);
                rt.sync_live_controls();
                return Err(ErrorDetail {
                    code: ErrorCode::Cancelled,
                    message: "Download paused or cancelled".to_string(),
                    retryable: true,
                    retry_after_ms: None,
                });
            }

            let maybe_chunk = resp
                .chunk()
                .await
                .map_err(|e| map_reqwest_error(e, has_proxy))?;
            let Some(chunk) = maybe_chunk else {
                break;
            };
            received_this_resp += chunk.len() as u64;

            let slice_len = if downgraded_single_stream {
                chunk.len()
            } else {
                // Lock-free per-chunk bounds & eviction check; authoritative mutex fence runs on flush.
                if live_ctrl.evicted.load(Ordering::Acquire) {
                    split_aborted = true;
                    break;
                }
                target_end = live_ctrl.target_end.load(Ordering::Acquire);
                let rem = target_end.saturating_sub(write_buf.buffered_end());
                if rem == 0 {
                    split_aborted = true;
                    break;
                }
                (chunk.len() as u64).min(rem) as usize
            };

            buffer_chunk_rate_limited(
                &mut write_buf,
                &chunk[..slice_len],
                &limiter,
                &cancel_flag,
            )
            .await?;

            let should_flush = write_buf.len() >= effective_buf_limit
                || (!downgraded_single_stream && write_buf.buffered_end() >= target_end)
                || last_flush_at.elapsed() >= Duration::from_millis(SEGMENT_FLUSH_MAX_AGE_MS);

            if should_flush {
                last_flush_at = Instant::now();
                flush_segment_buffer(
                    &mut write_buf,
                    &part_file,
                    &runtime,
                    &worker_id,
                    lease.segment_id,
                    downgraded_single_stream,
                    &config,
                    &mut seg_gen,
                    &mut target_end,
                    &mut split_aborted,
                    &on_progress,
                )
                .await?;
            }

            if split_aborted || (!downgraded_single_stream && write_buf.buffered_end() >= target_end) {
                break;
            }
        }

        flush_segment_buffer(
            &mut write_buf,
            &part_file,
            &runtime,
            &worker_id,
            lease.segment_id,
            downgraded_single_stream,
            &config,
            &mut seg_gen,
            &mut target_end,
            &mut split_aborted,
            &on_progress,
        )
        .await?;

        if !split_aborted && !downgraded_single_stream {
            if let Some(exp_len) = expected_resp_len {
                if received_this_resp < exp_len {
                    // Server returned a short 206 body: commit what we got and re-lease remaining tail
                    let mut rt = runtime.lock().unwrap();
                    rt.planner.release_worker(lease.segment_id, &worker_id);
                    rt.active_workers = rt.active_workers.saturating_sub(1);
                    continue;
                }
            }
        }

        {
            let mut rt = runtime.lock().unwrap();
            if downgraded_single_stream {
                let final_flushed = write_buf.flushed_offset().0;
                if let Some(seg) = rt.planner.segments.first_mut() {
                    seg.committed_offset = final_flushed;
                    seg.end = final_flushed;
                }
                rt.planner.total_bytes = final_flushed;
                rt.validator.total_bytes = Some(final_flushed);
            }
            rt.planner.release_worker(lease.segment_id, &worker_id);
            rt.active_workers = rt.active_workers.saturating_sub(1);
        }

        if downgraded_single_stream {
            break;
        }
    }

    Ok(downgraded_single_stream)
}

#[allow(clippy::too_many_arguments)]
async fn run_endgame_shadow_worker<P, F>(
    shadow_worker_id: String,
    lease: crate::planner::SegmentLease,
    client: reqwest::Client,
    part_path: PathBuf,
    effective_url: String,
    forward_creds: bool,
    url_creds: Option<(String, String)>,
    config: TransferConfig,
    limiter: SharedRateLimiter,
    cancel_flag: Arc<AtomicBool>,
    runtime: Arc<Mutex<PlannerRuntime>>,
    on_progress: Arc<P>,
    on_dialogue: Arc<F>,
) -> Result<bool, ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync + 'static,
    F: Fn(HttpDialogueRecord) + Send + Sync + 'static,
{
    struct ShadowGuard {
        seg_id: u32,
        wid: String,
        rt: Arc<Mutex<PlannerRuntime>>,
    }
    impl Drop for ShadowGuard {
        fn drop(&mut self) {
            if let Ok(mut rt) = self.rt.lock() {
                rt.planner.release_endgame_shadow(self.seg_id, &self.wid);
            }
        }
    }
    let _guard = ShadowGuard {
        seg_id: lease.segment_id,
        wid: shadow_worker_id.clone(),
        rt: Arc::clone(&runtime),
    };

    let req_start = lease.committed_offset;
    let target_end = lease.end;
    if req_start >= target_end {
        return Ok(false);
    }
    let expected_len = (target_end - req_start) as usize;
    let has_proxy = config.effective_proxy_url().is_some();
    let (baseline_validator, has_nonzero) = {
        let rt = runtime.lock().unwrap();
        (
            rt.validator.clone(),
            rt.planner.has_committed_nonzero_segments(),
        )
    };

    let range_hdr = format!("bytes={}-{}", req_start, target_end - 1);
    let if_range = baseline_validator.if_range_header().map(str::to_string);
    let Ok((mut resp, _url, _creds)) = send_with_redirects(
        &client,
        reqwest::Method::GET,
        &effective_url,
        &config.extra_headers,
        forward_creds,
        url_creds.as_ref(),
        Some(&range_hdr),
        if_range.as_deref(),
        Some(lease.segment_id),
        has_proxy,
        on_dialogue.as_ref(),
    )
    .await
    else {
        // Shadow failure must not abort a healthy primary worker.
        return Ok(false);
    };

    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    if status != 206 {
        return Ok(false);
    }
    let total_from_cr = header_str(&headers, "content-range")
        .and_then(|h| parse_content_range(h).ok())
        .and_then(|cr| cr.total)
        .or(baseline_validator.total_bytes);
    let resp_validator = SourceValidator::from_headers(
        header_str(&headers, "etag"),
        header_str(&headers, "last-modified"),
        total_from_cr,
        header_str(&headers, "content-encoding"),
    );
    let cr_len = header_str(&headers, "content-range")
        .and_then(|h| parse_content_range(h).ok())
        .and_then(|cr| match (cr.start, cr.end) {
            (Some(s), Some(e)) => Some(e - s + 1),
            _ => None,
        })
        .unwrap_or(0);
    if !matches!(
        evaluate_range_response(
            status,
            req_start,
            target_end,
            header_str(&headers, "content-range"),
            cr_len,
            &baseline_validator,
            &resp_validator,
            has_nonzero,
            false,
        ),
        Ok(RangeResponseDecision::WritePartial { .. })
    ) {
        return Ok(false);
    }

    let mut buf = Vec::with_capacity(expected_len);
    while buf.len() < expected_len {
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(false);
        }
        {
            let rt = runtime.lock().unwrap();
            let Some((_, committed, end)) = rt.planner.segment_bounds(lease.segment_id) else {
                return Ok(false);
            };
            if committed >= end || end != target_end {
                return Ok(false);
            }
        }
        let Ok(Some(chunk)) = resp.chunk().await else {
            break;
        };
        let remaining = expected_len - buf.len();
        let take = chunk.len().min(remaining);
        let mut pos = 0usize;
        while pos < take {
            let granted = acquire_rate_budget(&limiter, take - pos, &cancel_flag).await?;
            buf.extend_from_slice(&chunk[pos..pos + granted]);
            pos += granted;
        }
    }
    if buf.len() != expected_len {
        return Ok(false);
    }

    let emit_progress = {
        let mut rt = runtime.lock().unwrap();
        let Some(seg_idx) = rt
            .planner
            .segments
            .iter()
            .position(|s| s.segment_id == lease.segment_id)
        else {
            return Ok(false);
        };
        let (committed, end) = (
            rt.planner.segments[seg_idx].committed_offset,
            rt.planner.segments[seg_idx].end,
        );
        if committed >= end || end != target_end || committed < req_start {
            return Ok(false);
        }
        let tail_start = (committed - req_start) as usize;
        let tail = &buf[tail_start..];
        let part_file = OpenOptions::new()
            .write(true)
            .open(&part_path)
            .map_err(|e| ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to open part file for endgame commit: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
        write_all_at_offset(&part_file, committed, tail)?;

        let new_gen = rt.planner.next_generation;
        rt.planner.next_generation += 1;
        let seg = &mut rt.planner.segments[seg_idx];
        seg.generation = new_gen;
        seg.committed_offset = target_end;
        seg.active_worker = None;
        seg.endgame_shadow_worker = None;
        seg.slow_since_elapsed_ms = None;
        rt.sync_live_controls();

        let committed_total = rt.planner.total_committed_bytes();
        let now = Instant::now();
        let win_dt = now.duration_since(rt.speed_window_at).as_secs_f64();
        let speed_bps = if win_dt >= 0.25 {
            let win_bytes = committed_total.saturating_sub(rt.speed_window_bytes);
            let bps = ((win_bytes as f64) / win_dt) as u64;
            rt.last_speed_bps = bps;
            bps
        } else {
            let elapsed = rt.started_at.elapsed().as_secs_f64().max(0.05);
            let delta = committed_total.saturating_sub(rt.resumed_from_bytes);
            ((delta as f64) / elapsed) as u64
        };
        Some(TransferProgress {
            bytes_received: committed_total,
            total_bytes: rt.validator.total_bytes,
            speed_bps,
            active_segments: rt.active_workers,
        })
    };
    if let Some(p) = emit_progress {
        on_progress(p);
    }
    Ok(false)
}

async fn run_single_stream<P, F>(
    client: &reqwest::Client,
    effective_url: &str,
    forward_creds: bool,
    url_creds: Option<&(String, String)>,
    config: &TransferConfig,
    part_path: &Path,
    limiter: &SharedRateLimiter,
    cancel_flag: &AtomicBool,
    on_progress: &P,
    on_dialogue: &F,
) -> Result<(u64, Option<u64>, String), ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync,
    F: Fn(HttpDialogueRecord) + Send + Sync,
{
    let has_proxy = config.effective_proxy_url().is_some();
    let (mut resp, _url, _creds) = send_with_redirects(
        client,
        reqwest::Method::GET,
        effective_url,
        &config.extra_headers,
        forward_creds,
        url_creds,
        None,
        None,
        None,
        has_proxy,
        on_dialogue,
    )
    .await?;

    let status = resp.status().as_u16();
    if status >= 400 {
        return Err(classify_terminal_http_status(status, resp.headers()));
    }
    let total_bytes = header_str(resp.headers(), "content-length")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| resp.content_length());

    let raw_file = File::create(part_path).map_err(|e| ErrorDetail {
        code: ErrorCode::DiskFull,
        message: format!("Failed to create part file: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let mut writer = BufWriter::with_capacity(SEGMENT_WRITE_BUFFER_BYTES, raw_file);
    let do_hash = config.compute_sha256 || config.expected_sha256.is_some();
    let mut hasher = do_hash.then(Sha256::new);
    let mut written = 0u64;
    let started_at = Instant::now();
    let mut last_emit = started_at
        .checked_sub(Duration::from_millis(200))
        .unwrap_or(started_at);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| map_reqwest_error(e, has_proxy))?
    {
        let mut pos = 0usize;
        while pos < chunk.len() {
            let granted = acquire_rate_budget(limiter, chunk.len() - pos, cancel_flag).await?;
            let slice = &chunk[pos..pos + granted];
            writer.write_all(slice).map_err(|e| ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to write part file: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            if let Some(ref mut h) = hasher {
                h.update(slice);
            }
            written += granted as u64;
            pos += granted;
        }
        let now = Instant::now();
        if now.duration_since(last_emit) >= Duration::from_millis(100) {
            last_emit = now;
            let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
            on_progress(TransferProgress {
                bytes_received: written,
                total_bytes,
                speed_bps: ((written as f64) / elapsed) as u64,
                active_segments: 1,
            });
        }
    }
    writer.flush().map_err(|e| ErrorDetail {
        code: ErrorCode::DiskFull,
        message: format!("Failed to flush part file: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    writer
        .into_inner()
        .map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to finalize buffered writer: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?
        .sync_data()
        .map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to sync part file: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;

    on_progress(TransferProgress {
        bytes_received: written,
        total_bytes,
        speed_bps: ((written as f64) / started_at.elapsed().as_secs_f64().max(0.05)) as u64,
        active_segments: 0,
    });
    Ok((
        written,
        total_bytes,
        hasher.map(|h| hex::encode(h.finalize())).unwrap_or_default(),
    ))
}

/// Rejects headless DASH/fMP4 media segments (starting directly with `moof`/`styp` instead of `ftyp`)
/// masquerading as playable `.mp4`/`.m4v`/`.mov` files.
pub(crate) fn validate_mp4_not_headless_dash_fragment(
    path: &Path,
    clean_name: &str,
) -> Result<(), ErrorDetail> {
    let lower_ext = clean_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(lower_ext.as_str(), "mp4" | "m4v" | "mov") {
        return Ok(());
    }
    let Ok(mut f) = File::open(path) else {
        return Ok(());
    };
    let mut header = [0u8; 12];
    let n = f.read(&mut header).unwrap_or(0);
    if n >= 8 && (&header[4..8] == b"moof" || &header[4..8] == b"styp") {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "检测到下载内容为不完整的 DASH/fMP4 媒体分片（缺少 ftyp/moov 文件头，无法直接播放）。请打开该视频的独立详情页或分享链接后重新下载，由媒体引擎完整合并音视频。".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    Ok(())
}

pub(crate) fn stream_sha256_file(path: &Path) -> Result<String, ErrorDetail> {
    let mut f = File::open(path).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to open file for SHA-256 verification: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK_BYTES];
    loop {
        let n = f.read(&mut buf).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to read file for SHA-256 verification: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(crate) fn resolve_collision_safe_path(
    output_dir: &Path,
    clean_name: &str,
    policy: CollisionPolicy,
) -> PathBuf {
    let candidate = output_dir.join(clean_name);
    if !candidate.exists() || policy == CollisionPolicy::Overwrite {
        return candidate;
    }
    let (stem, ext) = match clean_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (clean_name, None),
    };
    for idx in 1..10_000 {
        let next_name = match ext {
            Some(e) => format!("{} ({}).{}", stem, idx, e),
            None => format!("{} ({})", stem, idx),
        };
        let p = output_dir.join(next_name);
        if !p.exists() {
            return p;
        }
    }
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    output_dir.join(format!("{}.{}", clean_name, suffix))
}

/// Executes a full native HTTP/HTTPS download with Range validation, multi-segment concurrency,
/// durable checkpoint resume, rate limiting, collision protection, and site-dialogue logging.
pub async fn execute_http_download<P, F>(
    config: TransferConfig,
    limiter: SharedRateLimiter,
    cancel_flag: Arc<AtomicBool>,
    on_progress: P,
    on_dialogue: F,
) -> Result<TransferResult, ErrorDetail>
where
    P: Fn(TransferProgress) + Send + Sync + 'static,
    F: Fn(HttpDialogueRecord) + Send + Sync + 'static,
{
    let clean_name = sanitize_file_name(&config.file_name_hint)?;
    fs::create_dir_all(&config.output_dir).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to create output dir: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;

    let has_proxy = config.effective_proxy_url().is_some();
    let client = pooled_http_client(&config.network_mode, config.effective_proxy_url())?;
    let on_progress = Arc::new(on_progress);
    let on_dialogue = Arc::new(on_dialogue);

    let probe = probe_source(&client, &config, has_proxy, on_dialogue.as_ref()).await?;

    let task_tok = sanitize_task_token(&config.task_id);
    let stem = clean_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty())
        .unwrap_or(&clean_name);
    let part_path = config
        .output_dir
        .join(format!("{}.{}.part", stem, task_tok));
    let state_path = config
        .output_dir
        .join(format!("{}.{}.rcstate", stem, task_tok));
    let final_path_hint = config.output_dir.join(&clean_name);

    let can_multi = probe.supports_range
        && probe.validator.can_resume_reliably()
        && probe.validator.total_bytes.unwrap_or(0) > 0;

    if !can_multi || (config.max_connections <= 1 && !state_path.exists()) {
        let (written, total_bytes, actual_sha) = run_single_stream(
            &client,
            &probe.effective_url,
            probe.forward_credentials,
            probe.url_credentials.as_ref(),
            &config,
            &part_path,
            &limiter,
            &cancel_flag,
            on_progress.as_ref(),
            on_dialogue.as_ref(),
        )
        .await?;
        if let Err(err) = validate_mp4_not_headless_dash_fragment(&part_path, &clean_name) {
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&state_path);
            return Err(err);
        }
        if let Some(ref exp) = config.expected_sha256 {
            if &actual_sha != exp {
                return Err(ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("SHA-256 mismatch: expected {}, got {}", exp, actual_sha),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
        }
        let final_path =
            resolve_collision_safe_path(&config.output_dir, &clean_name, config.collision_policy);
        fs::rename(&part_path, &final_path).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to commit final file: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        return Ok(TransferResult {
            final_path,
            bytes_received: written,
            total_bytes,
            sha256: actual_sha,
            resumed_from_bytes: 0,
            used_multi_segment: false,
        });
    }

    let total_bytes = probe.validator.total_bytes.unwrap();
    let mut resumed_from_bytes = 0u64;
    let mut generation = 1u64;

    let planner = if state_path.exists() {
        let ckpt = TransferCheckpoint::load_checked(&state_path)?;
        if !ckpt.source_validator.matches(&probe.validator) {
            on_dialogue(HttpDialogueRecord {
                event: "range_reject".to_string(),
                method: Some("HEAD".to_string()),
                url: probe.effective_url.clone(),
                segment_id: None,
                status_code: None,
                req_headers: BTreeMap::new(),
                resp_headers: BTreeMap::new(),
                latency_ms: None,
                bytes_transferred: None,
                error_code: Some("ResourceChanged".to_string()),
                hint_for_ai: Some(
                    "Checkpoint validator mismatched remote resource; refusing to splice"
                        .to_string(),
                ),
            });
            return Err(ErrorDetail {
                code: ErrorCode::ResourceChanged,
                message: "Remote ETag/Last-Modified/size changed since checkpoint; refusing to splice stale bytes".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        generation = ckpt.checkpoint_generation.saturating_add(1);
        if part_path.exists() {
            let valid_synced = ckpt.synced_intervals.clone();
            let built = SegmentPlanner::from_synced_intervals(
                total_bytes,
                config.max_connections,
                config.min_block_bytes,
                &valid_synced,
            );
            resumed_from_bytes = built.total_committed_bytes();
            built
        } else {
            SegmentPlanner::with_min_block(
                total_bytes,
                config.max_connections,
                config.min_block_bytes,
            )
        }
    } else {
        SegmentPlanner::with_min_block(total_bytes, config.max_connections, config.min_block_bytes)
    };

    let shared_part_file = {
        let part_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&part_path)
            .map_err(|e| ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to prepare part file: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
        try_mark_sparse_file(&part_file);
        part_file.set_len(total_bytes).map_err(|e| ErrorDetail {
            code: ErrorCode::DiskFull,
            message: format!("Failed to allocate {} bytes for part file: {}", total_bytes, e),
            retryable: false,
            retry_after_ms: None,
        })?;
        Arc::new(part_file)
    };

    let mut adaptive = AdaptiveConcurrencyController::new(
        config.max_connections,
        config.ramp_interval_ms,
        config.global_connection_budget,
        resumed_from_bytes,
    );
    let worker_count = adaptive.current_cap.min(planner.segments.len().max(1));
    let now_init = Instant::now();
    let runtime = Arc::new(Mutex::new(PlannerRuntime {
        planner,
        validator: probe.validator.clone(),
        part_path: part_path.clone(),
        state_path: state_path.clone(),
        final_path_hint,
        expected_sha256: config.expected_sha256.clone(),
        task_id: config.task_id.clone(),
        generation,
        last_checkpoint_bytes: resumed_from_bytes,
        last_checkpoint_at: now_init,
        active_workers: 0,
        resumed_from_bytes,
        started_at: now_init,
        last_progress_emit: now_init
            .checked_sub(Duration::from_millis(200))
            .unwrap_or(now_init),
        speed_window_at: now_init,
        speed_window_bytes: resumed_from_bytes,
        last_speed_bps: 0,
        live_controls: HashMap::new(),
    }));

    let mut join_set = JoinSet::new();
    let mut worker_seq = 0usize;
    let mut throttle_events = 0usize;
    let mut next_spawn_allowed_at: Option<Instant> = None;
    let spawn_segment = |js: &mut JoinSet<Result<bool, ErrorDetail>>,
                         wid: String,
                         preassigned: Option<crate::planner::SegmentLease>| {
        let c = client.clone();
        let pp = part_path.clone();
        let eff = probe.effective_url.clone();
        let cfg = config.clone();
        let lim = limiter.clone();
        let cf = Arc::clone(&cancel_flag);
        let rt = Arc::clone(&runtime);
        let prog = Arc::clone(&on_progress);
        let dlg = Arc::clone(&on_dialogue);
        let uc = probe.url_credentials.clone();
        js.spawn(async move {
            let _conn_guard = GlobalConnectionGuard::acquire();
            run_segment_worker(
                wid,
                preassigned,
                c,
                pp,
                eff,
                probe.forward_credentials,
                uc,
                cfg,
                lim,
                cf,
                rt,
                prog,
                dlg,
            )
            .await
        });
    };

    for _ in 0..worker_count {
        let wid = format!("w-{}", worker_seq);
        worker_seq += 1;
        spawn_segment(&mut join_set, wid, None);
    }

    let mut first_error: Option<ErrorDetail> = None;
    let mut used_multi = worker_count > 1;
    let tick_ms = SUPERVISOR_TICK_MS.min(config.ramp_interval_ms.max(50) / 2).max(50);
    let mut tick = tokio::time::interval(Duration::from_millis(tick_ms));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    let fill_pool_if_allowed =
        |js: &mut JoinSet<Result<bool, ErrorDetail>>,
         seq: &mut usize,
         used_multi_flag: &mut bool,
         cap: usize,
         spawn_after: Option<Instant>| {
            if !probe.supports_range {
                return;
            }
            if let Some(at) = spawn_after
                && Instant::now() < at
            {
                return;
            }
            while js.len() < cap {
                let global_active = GLOBAL_ACTIVE_HTTP_CONNECTIONS.load(Ordering::Relaxed);
                if global_active >= config.global_connection_budget {
                    break;
                }
                let can_take = {
                    let rt = runtime.lock().unwrap();
                    !rt.planner.is_complete()
                        && rt.planner.has_unassigned_or_splittable(config.min_block_bytes)
                };
                if !can_take {
                    break;
                }
                let wid = format!("ramp-{}", *seq);
                *seq += 1;
                *used_multi_flag = true;
                spawn_segment(js, wid, None);
            }
        };

    let try_spawn_rescue_or_endgame =
        |js: &mut JoinSet<Result<bool, ErrorDetail>>,
         seq: &mut usize,
         used_multi_flag: &mut bool,
         cap: usize,
         spawn_after: Option<Instant>| {
            if js.len() >= cap || !probe.supports_range {
                return;
            }
            if let Some(at) = spawn_after
                && Instant::now() < at
            {
                return;
            }
            let elapsed_ms = {
                let rt = runtime.lock().unwrap();
                rt.started_at.elapsed().as_millis() as u64
            };
            let rescue_lease = {
                let mut rt = runtime.lock().unwrap();
                if rt.planner.is_complete() {
                    return;
                }
                let wid = format!("rescue-{}", *seq);
                let res = rt
                    .planner
                    .rescue_slow_segment(
                        wid,
                        elapsed_ms,
                        config.slow_rescue_grace_ms,
                        config.min_block_bytes,
                    )
                    .map(|l| (l.active_worker.clone().unwrap(), l));
                if res.is_some() {
                    rt.sync_live_controls();
                }
                res
            };
            if let Some((wid, lease)) = rescue_lease {
                *seq += 1;
                *used_multi_flag = true;
                spawn_segment(js, wid, Some(lease));
                return;
            }
            if config.enable_endgame {
                let shadow_opt = {
                    let mut rt = runtime.lock().unwrap();
                    if rt.planner.is_complete() {
                        return;
                    }
                    let swid = format!("shadow-{}", *seq);
                    rt.planner
                        .try_acquire_endgame_shadow(
                            swid.clone(),
                            config.min_block_bytes,
                            elapsed_ms,
                            crate::planner::DEFAULT_ENDGAME_STALL_GRACE_MS,
                        )
                        .map(|l| (swid, l))
                };
                if let Some((swid, lease)) = shadow_opt {
                    *seq += 1;
                    let c = client.clone();
                    let pp = part_path.clone();
                    let eff = probe.effective_url.clone();
                    let cfg = config.clone();
                    let lim = limiter.clone();
                    let cf = Arc::clone(&cancel_flag);
                    let rt = Arc::clone(&runtime);
                    let prog = Arc::clone(&on_progress);
                    let dlg = Arc::clone(&on_dialogue);
                    let uc = probe.url_credentials.clone();
                    js.spawn(async move {
                        let _conn_guard = GlobalConnectionGuard::acquire();
                        run_endgame_shadow_worker(
                            swid,
                            lease,
                            c,
                            pp,
                            eff,
                            probe.forward_credentials,
                            uc,
                            cfg,
                            lim,
                            cf,
                            rt,
                            prog,
                            dlg,
                        )
                        .await
                    });
                }
            }
        };

    loop {
        if cancel_flag.load(Ordering::Acquire) && first_error.is_none() {
            first_error = Some(ErrorDetail {
                code: ErrorCode::Cancelled,
                message: "Download paused or cancelled".to_string(),
                retryable: true,
                retry_after_ms: None,
            });
            join_set.abort_all();
            break;
        }
        let is_done = runtime.lock().unwrap().planner.is_complete();
        if is_done {
            join_set.abort_all();
            break;
        }
        if join_set.is_empty() {
            if let Some(at) = next_spawn_allowed_at {
                let now = Instant::now();
                if now < at {
                    tokio::time::sleep(at - now).await;
                    continue;
                }
                next_spawn_allowed_at = None;
                fill_pool_if_allowed(
                    &mut join_set,
                    &mut worker_seq,
                    &mut used_multi,
                    adaptive.current_cap,
                    None,
                );
                if join_set.is_empty() {
                    break;
                }
            } else {
                break;
            }
        }

        tokio::select! {
            res = join_set.join_next() => {
                match res {
                    Some(Ok(Ok(downgraded))) => {
                        if downgraded {
                            used_multi = false;
                        }
                        if runtime.lock().unwrap().planner.is_complete() {
                            join_set.abort_all();
                            break;
                        }
                        if first_error.is_none() {
                            fill_pool_if_allowed(
                                &mut join_set,
                                &mut worker_seq,
                                &mut used_multi,
                                adaptive.current_cap,
                                next_spawn_allowed_at,
                            );
                            try_spawn_rescue_or_endgame(
                                &mut join_set,
                                &mut worker_seq,
                                &mut used_multi,
                                adaptive.current_cap,
                                next_spawn_allowed_at,
                            );
                        }
                    }
                    Some(Ok(Err(err))) => {
                        if runtime.lock().unwrap().planner.is_complete() {
                            join_set.abort_all();
                            break;
                        }
                        if probe.supports_range
                            && is_throttle_or_reset_error(&err)
                            && throttle_events < MAX_THROTTLE_EVENTS_PER_TRANSFER
                        {
                            throttle_events += 1;
                            let now = Instant::now();
                            let wait_ms = err.retry_after_ms.unwrap_or(1_000).clamp(100, 30_000);
                            adaptive.on_throttle(now, Some(wait_ms));
                            let target_at = now + Duration::from_millis(wait_ms);
                            next_spawn_allowed_at = Some(
                                next_spawn_allowed_at.map_or(target_at, |cur| cur.max(target_at)),
                            );
                        } else if first_error.is_none() {
                            first_error = Some(err);
                            join_set.abort_all();
                            break;
                        }
                    }
                    Some(Err(join_err)) => {
                        if !join_err.is_cancelled() && !runtime.lock().unwrap().planner.is_complete() && first_error.is_none() {
                            first_error = Some(ErrorDetail {
                                code: ErrorCode::InternalError,
                                message: format!("Segment worker panicked: {}", join_err),
                                retryable: false,
                                retry_after_ms: None,
                            });
                            join_set.abort_all();
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = tick.tick() => {
                let (committed, splittable) = {
                    let mut rt = runtime.lock().unwrap();
                    let ms = rt.started_at.elapsed().as_millis() as u64;
                    rt.planner.sample_segment_speeds(ms);
                    (
                        rt.planner.total_committed_bytes(),
                        rt.planner.remaining_unassigned_or_splittable_bytes(config.min_block_bytes),
                    )
                };
                if first_error.is_none() {
                    let now = Instant::now();
                    let global_active = GLOBAL_ACTIVE_HTTP_CONNECTIONS.load(Ordering::Relaxed);
                    if adaptive.on_tick(now, committed, splittable, config.min_block_bytes, global_active) {
                        fill_pool_if_allowed(
                            &mut join_set,
                            &mut worker_seq,
                            &mut used_multi,
                            adaptive.current_cap,
                            next_spawn_allowed_at,
                        );
                    }
                    try_spawn_rescue_or_endgame(
                        &mut join_set,
                        &mut worker_seq,
                        &mut used_multi,
                        adaptive.current_cap,
                        next_spawn_allowed_at,
                    );
                }
            }
        }
    }

    join_set.shutdown().await;
    if let Some(err) = first_error {
        drop(shared_part_file);
        let checkpoint = {
            let mut rt = runtime.lock().unwrap();
            rt.generation += 1;
            build_runtime_checkpoint(&rt)
        };
        let _ = checkpoint.save_durable_if_newer(&state_path);
        return Err(err);
    }

    {
        let rt = runtime.lock().unwrap();
        rt.planner.verify_complete_coverage()?;
    }
    let _ = tokio::task::spawn_blocking(move || {
        let _ = shared_part_file.sync_data();
    })
    .await;

    let final_bytes = runtime.lock().unwrap().planner.total_bytes;
    let do_hash = config.compute_sha256 || config.expected_sha256.is_some();
    let actual_sha = if do_hash {
        let hash_path = part_path.clone();
        tokio::task::spawn_blocking(move || stream_sha256_file(&hash_path))
            .await
            .map_err(|e| ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("SHA-256 verification task panicked: {}", e),
                retryable: false,
                retry_after_ms: None,
            })??
    } else {
        String::new()
    };
    if let Err(err) = validate_mp4_not_headless_dash_fragment(&part_path, &clean_name) {
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&state_path);
        return Err(err);
    }
    if let Some(ref exp) = config.expected_sha256 {
        if &actual_sha != exp {
            return Err(ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("SHA-256 mismatch: expected {}, got {}", exp, actual_sha),
                retryable: false,
                retry_after_ms: None,
            });
        }
    }

    let final_path =
        resolve_collision_safe_path(&config.output_dir, &clean_name, config.collision_policy);
    fs::rename(&part_path, &final_path).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to commit final file: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let _ = fs::remove_file(&state_path);

    on_progress(TransferProgress {
        bytes_received: final_bytes,
        total_bytes: Some(final_bytes),
        speed_bps: 0,
        active_segments: 0,
    });

    Ok(TransferResult {
        final_path,
        bytes_received: final_bytes,
        total_bytes: Some(final_bytes),
        sha256: actual_sha,
        resumed_from_bytes,
        used_multi_segment: used_multi,
    })
}

#[cfg(test)]
mod tests {
    use super::normalize_proxy_url_for_remote_dns;

    #[test]
    fn normalize_proxy_upgrades_socks5_to_socks5h_preserving_credentials_and_others() {
        assert_eq!(
            normalize_proxy_url_for_remote_dns("socks5://127.0.0.1:10808"),
            "socks5h://127.0.0.1:10808"
        );
        assert_eq!(
            normalize_proxy_url_for_remote_dns("  SOCKS5://user:pass@127.0.0.1:1080  "),
            "socks5h://user:pass@127.0.0.1:1080"
        );
        assert_eq!(
            normalize_proxy_url_for_remote_dns("socks5h://127.0.0.1:10808"),
            "socks5h://127.0.0.1:10808"
        );
        assert_eq!(
            normalize_proxy_url_for_remote_dns("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890"
        );
        assert_eq!(
            normalize_proxy_url_for_remote_dns("https://proxy.example.com:8443"),
            "https://proxy.example.com:8443"
        );
        assert_eq!(normalize_proxy_url_for_remote_dns("   "), "");
    }

    #[tokio::test]
    async fn test_network_connectivity_rejects_http_error_status_codes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for (code, reason) in [(407_u16, "Proxy Authentication Required"), (502_u16, "Bad Gateway")] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        code, reason
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            let url = format!("http://127.0.0.1:{}/probe", addr.port());
            let res = super::test_network_connectivity("direct", None, &url, 3000).await;
            let _ = server.await;
            assert!(!res.ok, "HTTP {} should not report ok=true", code);
            assert_eq!(res.status_code, Some(code));
            assert!(
                res.error.as_deref().unwrap_or("").contains(&code.to_string()),
                "error={:?}",
                res.error
            );
        }
    }

    #[test]
    fn rejects_headless_mp4_moof_or_styp_dash_fragments() {
        let tmp = std::env::temp_dir().join(format!(
            "rushdrop-mp4-guard-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);

        let moof_file = tmp.join("bad_fb.mp4");
        let mut moof_bytes = vec![0x00, 0x00, 0x05, 0x14];
        moof_bytes.extend_from_slice(b"moof");
        moof_bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x10]);
        moof_bytes.extend_from_slice(b"mfhd");
        std::fs::write(&moof_file, &moof_bytes).unwrap();
        let err = super::validate_mp4_not_headless_dash_fragment(&moof_file, "(9)_Facebook.mp4")
            .unwrap_err();
        assert_eq!(err.code, mdm_ipc::ErrorCode::FormatUnavailable);
        assert!(err.message.contains("DASH/fMP4"));

        let styp_file = tmp.join("bad_styp.m4v");
        let mut styp_bytes = vec![0x00, 0x00, 0x00, 0x18];
        styp_bytes.extend_from_slice(b"stypmsdh");
        std::fs::write(&styp_file, &styp_bytes).unwrap();
        assert!(super::validate_mp4_not_headless_dash_fragment(&styp_file, "seg.m4v").is_err());

        let ftyp_file = tmp.join("good.mp4");
        let mut ftyp_bytes = vec![0x00, 0x00, 0x00, 0x20];
        ftyp_bytes.extend_from_slice(b"ftypisom");
        std::fs::write(&ftyp_file, &ftyp_bytes).unwrap();
        assert!(super::validate_mp4_not_headless_dash_fragment(&ftyp_file, "good.mp4").is_ok());

        // Non-video extensions are never rejected by the MP4 box guard.
        assert!(super::validate_mp4_not_headless_dash_fragment(&moof_file, "archive.bin").is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
