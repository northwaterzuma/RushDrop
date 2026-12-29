//! IDM Classic Light UI View-Model and egui/eframe Window Bindings (UI-01 .. UI-12).

use crate::control_ipc::{ControlIpcServer, PendingIpcCall};
use crate::model::{
    EDITABLE_CATEGORIES, default_category_rules, format_extension_list,
    infer_category_with_rules, normalize_category_rules, normalize_extension_list,
};
use crate::pool::{
    DownloadPoolConfig, PoolAddResult, PoolEntryMeta, PoolFailedEntry, PoolPaths,
    add_urls_to_pool, clear_pool, cooldown_remaining_secs, current_local_minutes,
    ensure_pool_files_exist, is_within_window, load_pool_meta, parse_bulk_pool_text,
    read_pending_urls, record_failed_to_file, remove_url_from_pool, resolve_pool_paths,
    save_pool_meta,
};
use crate::runner::{
    DownloadEngineMode, StartRequest, WorkerEvent, WorkerHandle, select_download_engine,
    spawn_worker_with_config,
};
use crate::scheduler::{
    CompletionActionConfig, ShutdownCountdownState, trigger_os_shutdown_if_allowed,
};
use crate::sync::SyncSubscription;
use mdm_engine::{GrabberRequest, GrabberRunSummary, PeriodicSyncAction, PeriodicSyncOutcome, PeriodicSyncRequest};
use crate::site_log::{LogRedactor, SiteLogConfig, SiteLogStore};
use crate::store::{
    JsonWalStore, PersistedState, StateRepository, WalEntry, reconcile_recovered_state,
};
use crate::task_coordinator::TaskCoordinator;
use mdm_ipc::{
    CURRENT_SCHEMA_VERSION, CallerOriginKind, CallerScope, CapabilityScope, CollisionPolicy,
    ControlOp, DirectoryPolicy, ErrorDetail, MediaIntent, MediaKind, MediaPreset, OutputPolicy,
    Replayability, ResponseStatus, SourceSpec, SubtitlePolicy, TaskSnapshot, TaskState,
    sanitize_file_name,
};
use mdm_tools::video::{
    canonicalize_media_page_url, extract_douyin_video_id, extract_youtube_identity,
};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdmWindowId {
    Ui01Main,
    Ui02AddUrl,
    Ui03DownloadInfo,
    Ui04Progress,
    Ui05VideoSelector,
    Ui06CompletionProperties,
    Ui07Options,
    Ui08QueueScheduler,
    Ui09BrowserFloatingBar,
    Ui10BatchGrabberWizard,
    Ui11RecoveryDiagnostics,
    Ui12DesktopTrayBasket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiDialog {
    AddUrl,
    DownloadInfo,
    Options,
    QueueScheduler,
    SiteGrabber,
    ZipPreview,
    BrowserIntegration,
    LanDrop,
    DownloadPool,
    TaskLog,
    About,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    OpenAddUrl,
    PrepareAddUrl(String),
    OpenDownloadInfo,
    StartQueue,
    StopQueue,
    ResumeSelected,
    StopSelected,
    RemoveSelected,
    DeleteSelectedFiles,
    OpenSelectedFile,
    RevealSelectedFile,
    OpenOptions,
    OpenScheduler,
    OpenGrabber,
    OpenZipPreview,
    OpenBrowserIntegration,
    OpenDownloadPool,
    OpenLanDrop,
    OpenTaskLog,
    ClearLog,
    OpenAbout,
    CloseDialog,
    SelectCategory(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Progress,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub time: String,
    pub level: LogLevel,
    pub task_id: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarButtonStates {
    pub can_add: bool,
    pub can_resume: bool,
    pub can_stop: bool,
    pub can_stop_all: bool,
    pub can_delete_record: bool,
    pub can_open_options: bool,
    pub can_open_scheduler: bool,
    pub can_start_queue: bool,
    pub can_stop_queue: bool,
    pub can_open_grabber: bool,
}

/// Computes IDM classic toolbar button enable/disable states based on current selection.
pub fn compute_toolbar_states(selected: &[TaskSnapshot], any_running: bool) -> ToolbarButtonStates {
    let can_resume = selected.iter().any(|t| {
        matches!(
            t.state,
            TaskState::Paused | TaskState::Failed | TaskState::Queued
        )
    });
    let can_stop = selected.iter().any(|t| {
        matches!(
            t.state,
            TaskState::Running | TaskState::Resolving | TaskState::Finishing
        )
    });
    let can_delete_record = !selected.is_empty();

    ToolbarButtonStates {
        can_add: true,
        can_resume,
        can_stop,
        can_stop_all: any_running,
        can_delete_record,
        can_open_options: true,
        can_open_scheduler: true,
        can_start_queue: true,
        can_stop_queue: true,
        can_open_grabber: true,
    }
}

pub struct RustCatchDesktopApp {
    pub coordinator: TaskCoordinator,
    pub selected_category: String,
    pub selected_task_ids: Vec<String>,
    pub add_url_input: String,
    pub close_to_tray: bool,
    pub status_message: String,
    pub open_dialog: Option<UiDialog>,
    pub pending_task_id: Option<String>,
    pub pending_url: String,
    pub pending_file_name: String,
    pub pending_directory: String,
    pub pending_category: String,
    pub pending_queue_id: String,
    pub pending_media_id: Option<String>,
    pub pending_start_now: bool,
    pub dialog_error: Option<String>,
    pub queue_running: bool,
    pub add_url_history: Vec<String>,
    pub last_task_id: Option<String>,
    pub worker: WorkerHandle,
    pub worker_events: Receiver<WorkerEvent>,
    pub log_lines: VecDeque<LogLine>,
    pub state_store: Option<JsonWalStore>,
    pub log_store: Arc<SiteLogStore>,
    pub default_max_connections: u8,
    pub enable_high_concurrency_cap: bool,
    pub network_mode: String,
    pub proxy_url: Option<String>,
    pub default_download_dir: Option<String>,
    pub hf_endpoint: String,
    pub ipc_rx: Option<Receiver<PendingIpcCall>>,
    pub ipc_server: Option<ControlIpcServer>,
    pub pending_shutdown: bool,
    pub table_state: crate::table_view::TaskTableState,
    pub options_dir_input: String,
    pub options_rate_limit_kbs: String,
    pub options_proxy_input: String,
    pub options_hf_endpoint: String,
    pub options_hf_token_input: String,
    pub pending_hf_include_globs: String,
    pub ytdlp_cookies_file: Option<String>,
    pub options_ytdlp_cookies_file: String,
    pub ytdlp_cookies_from_browser: Option<String>,
    pub options_ytdlp_cookies_from_browser: String,
    pub use_system_cjk_font: bool,
    pub fonts_applied_system_cjk: bool,
    pub options_use_system_cjk_font: bool,
    pub theme_mode: crate::theme::ThemeMode,
    pub options_theme_mode: crate::theme::ThemeMode,
    pub applied_theme_mode: Option<(crate::theme::ThemeMode, Option<bool>)>,
    pub options_max_connections: u8,
    pub options_enable_high_concurrency_cap: bool,
    pub options_network_mode: String,
    pub options_close_to_tray: bool,
    pub launch_at_startup: bool,
    pub options_launch_at_startup: bool,
    pub hidden_to_tray: bool,
    pub has_gui_frontend: bool,
    pub force_quit: bool,
    pub pending_show_window: bool,
    pub pending_hide_window: bool,
    pub startup_hide_frames_remaining: u8,
    pub tray_handle: Option<crate::tray::SystemTrayHandle>,
    pub tray_rx: Option<Receiver<crate::tray::TrayEvent>>,
    pub last_tray_tip: String,
    pub last_tray_tip_at: Option<Instant>,
    pub last_tray_active_nonzero: bool,
    pub category_rules: BTreeMap<String, Vec<String>>,
    pub options_category_rules: BTreeMap<String, String>,
    pub options_proxy_test_url: String,
    pub proxy_test_in_flight: bool,
    pub proxy_test_status: Option<(bool, String)>,
    pub proxy_test_rx: Option<Receiver<mdm_engine::NetworkTestResult>>,
    pub completion_action: CompletionActionConfig,
    pub shutdown_countdown: ShutdownCountdownState,
    pub last_countdown_tick: Option<Instant>,
    pub options_notify_desktop: bool,
    pub options_open_folder_on_complete: bool,
    pub options_shutdown_on_queue_complete: bool,
    pub options_shutdown_countdown_secs: String,
    pub zip_preview_url_input: String,
    pub zip_preview_in_flight: bool,
    pub zip_preview_result: Option<mdm_engine::ZipPreviewResult>,
    pub zip_preview_error: Option<String>,
    pub zip_preview_rx: Option<Receiver<Result<mdm_engine::ZipPreviewResult, ErrorDetail>>>,
    pub zip_extract_in_flight: bool,
    pub zip_extract_status: Option<(bool, String)>,
    pub zip_extract_rx: Option<Receiver<Result<mdm_engine::ZipExtractResult, ErrorDetail>>>,
    pub sync_subscriptions: BTreeMap<String, SyncSubscription>,
    pub grabber_history: Vec<GrabberRunSummary>,
    pub grabber_wizard_step: u8,
    pub grabber_url_input: String,
    pub grabber_out_dir_input: String,
    pub grabber_same_site: bool,
    pub grabber_max_depth: u8,
    pub grabber_max_pages: String,
    pub grabber_extensions_input: String,
    pub grabber_rewrite_offline: bool,
    pub grabber_allow_lan: bool,
    pub grabber_in_flight: bool,
    pub grabber_last_summary: Option<GrabberRunSummary>,
    pub grabber_error: Option<String>,
    pub grabber_rx: Option<Receiver<Result<GrabberRunSummary, ErrorDetail>>>,
    pub sync_url_input: String,
    pub sync_target_input: String,
    pub sync_interval_input: String,
    pub sync_in_flight: bool,
    pub sync_status: Option<(bool, String)>,
    pub sync_rx: Option<Receiver<Result<PeriodicSyncOutcome, ErrorDetail>>>,
    pub clipboard_monitor_enabled: bool,
    pub options_clipboard_monitor_enabled: bool,
    pub browser_auto_start_without_dialog: bool,
    pub options_browser_auto_start_without_dialog: bool,
    pub browser_extension_id: String,
    pub browser_integration_status: Option<(bool, String)>,
    pub last_clipboard_prompt_url: Option<String>,
    pub pending_prompt_source: Option<String>,
    pub pending_referer: Option<String>,
    pub pending_audio_url: Option<String>,
    pub pending_quality_mode: String,
    pub pending_quality_label: String,
    pub pending_probed_formats: Vec<crate::runner::MediaFormatOption>,
    pub pending_format_probe_in_flight: bool,
    pub pending_format_probe_error: Option<String>,
    pub pending_format_probe_rx:
        Option<Receiver<Result<crate::runner::MediaProbeResult, String>>>,
    pub lan_drop_enabled: bool,
    pub lan_drop_nas_mode: bool,
    pub lan_drop_port: u16,
    pub lan_drop_token: String,
    pub lan_drop_port_input: String,
    pub lan_drop_status_error: Option<String>,
    pub lan_drop_copy_notice: Option<String>,
    pub lan_drop_server: Option<crate::lan_drop::LanDropServer>,
    pub lan_drop_rx: Option<Receiver<PendingIpcCall>>,
    pub aria2_rpc_enabled: bool,
    pub aria2_rpc_port: u16,
    pub aria2_allowed_origins: Vec<String>,
    pub aria2_rpc_server: Option<crate::aria2_compat::Aria2RpcServer>,
    pub aria2_rpc_rx: Option<Receiver<crate::aria2_compat::PendingAria2Call>>,
    pub ipc_wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    pub download_pool_config: DownloadPoolConfig,
    pub pool_input_text: String,
    pub pool_interval_value: String,
    pub pool_interval_unit: u8,
    pub pool_max_active_input: String,
    pub pool_window_start_input: String,
    pub pool_window_end_input: String,
    pub pool_max_retries_input: String,
    pub pool_file_override_input: String,
    pub pool_cached_pending_count: usize,
    pub pool_cached_failed_count: usize,
    pub pool_cached_status: Option<serde_json::Value>,
    pub pool_last_tick_at: Option<Instant>,
    pub pool_status_notice: Option<String>,
}

impl Default for RustCatchDesktopApp {
    fn default() -> Self {
        let log_store = Arc::new(SiteLogStore::new(SiteLogConfig {
            root_dir: std::env::temp_dir().join("rustcatch-test-logs"),
            ..Default::default()
        }));
        let (worker, worker_events) = spawn_worker_with_config(Arc::clone(&log_store), 3);
        Self {
            coordinator: TaskCoordinator::new(),
            selected_category: "所有下载 (All Downloads)".to_string(),
            selected_task_ids: Vec::new(),
            add_url_input: String::new(),
            close_to_tray: true,
            status_message: "就绪 (Ready) | 全局速度: 0 B/s".to_string(),
            open_dialog: None,
            pending_task_id: None,
            pending_url: String::new(),
            pending_file_name: String::new(),
            pending_directory: String::new(),
            pending_category: "视频 (Video)".to_string(),
            pending_queue_id: "main".to_string(),
            pending_media_id: None,
            pending_start_now: true,
            dialog_error: None,
            queue_running: false,
            add_url_history: Vec::new(),
            last_task_id: None,
            worker,
            worker_events,
            log_lines: VecDeque::new(),
            state_store: None,
            log_store,
            default_max_connections: 8,
            enable_high_concurrency_cap: false,
            network_mode: "system".to_string(),
            proxy_url: None,
            default_download_dir: None,
            hf_endpoint: mdm_tools::DEFAULT_HF_ENDPOINT.to_string(),
            ipc_rx: None,
            ipc_server: None,
            pending_shutdown: false,
            table_state: crate::table_view::TaskTableState::default(),
            options_dir_input: default_download_directory(),
            options_rate_limit_kbs: "0".to_string(),
            options_proxy_input: String::new(),
            options_hf_endpoint: mdm_tools::DEFAULT_HF_ENDPOINT.to_string(),
            options_hf_token_input: String::new(),
            pending_hf_include_globs: String::new(),
            ytdlp_cookies_file: None,
            options_ytdlp_cookies_file: String::new(),
            ytdlp_cookies_from_browser: None,
            options_ytdlp_cookies_from_browser: String::new(),
            use_system_cjk_font: false,
            fonts_applied_system_cjk: false,
            options_use_system_cjk_font: false,
            theme_mode: crate::theme::ThemeMode::Light,
            options_theme_mode: crate::theme::ThemeMode::Light,
            applied_theme_mode: None,
            options_max_connections: 8,
            options_enable_high_concurrency_cap: false,
            options_network_mode: "system".to_string(),
            options_close_to_tray: true,
            launch_at_startup: false,
            options_launch_at_startup: false,
            hidden_to_tray: false,
            has_gui_frontend: true,
            force_quit: false,
            pending_show_window: false,
            pending_hide_window: false,
            startup_hide_frames_remaining: 0,
            tray_handle: None,
            tray_rx: None,
            last_tray_tip: String::new(),
            last_tray_tip_at: None,
            last_tray_active_nonzero: false,
            category_rules: default_category_rules(),
            options_category_rules: default_category_rules()
                .into_iter()
                .map(|(k, v)| (k, format_extension_list(&v)))
                .collect(),
            options_proxy_test_url: mdm_engine::DEFAULT_CONNECTIVITY_TEST_URL.to_string(),
            proxy_test_in_flight: false,
            proxy_test_status: None,
            proxy_test_rx: None,
            completion_action: CompletionActionConfig::default(),
            shutdown_countdown: ShutdownCountdownState::default(),
            last_countdown_tick: None,
            options_notify_desktop: true,
            options_open_folder_on_complete: false,
            options_shutdown_on_queue_complete: false,
            options_shutdown_countdown_secs: "60".to_string(),
            zip_preview_url_input: String::new(),
            zip_preview_in_flight: false,
            zip_preview_result: None,
            zip_preview_error: None,
            zip_preview_rx: None,
            zip_extract_in_flight: false,
            zip_extract_status: None,
            zip_extract_rx: None,
            sync_subscriptions: BTreeMap::new(),
            grabber_history: Vec::new(),
            grabber_wizard_step: 1,
            grabber_url_input: String::new(),
            grabber_out_dir_input: default_download_directory(),
            grabber_same_site: true,
            grabber_max_depth: 2,
            grabber_max_pages: "100".to_string(),
            grabber_extensions_input: "html, htm, css, js, png, jpg, jpeg, gif, svg, pdf, zip".to_string(),
            grabber_rewrite_offline: true,
            grabber_allow_lan: false,
            grabber_in_flight: false,
            grabber_last_summary: None,
            grabber_error: None,
            grabber_rx: None,
            sync_url_input: String::new(),
            sync_target_input: String::new(),
            sync_interval_input: "60".to_string(),
            sync_in_flight: false,
            sync_status: None,
            sync_rx: None,
            clipboard_monitor_enabled: true,
            options_clipboard_monitor_enabled: true,
            browser_auto_start_without_dialog: false,
            options_browser_auto_start_without_dialog: false,
            browser_extension_id: String::new(),
            browser_integration_status: None,
            last_clipboard_prompt_url: None,
            pending_prompt_source: None,
            pending_referer: None,
            pending_audio_url: None,
            pending_quality_mode: "best".to_string(),
            pending_quality_label: "最高画质 (自动最佳)".to_string(),
            pending_probed_formats: Vec::new(),
            pending_format_probe_in_flight: false,
            pending_format_probe_error: None,
            pending_format_probe_rx: None,
            lan_drop_enabled: false,
            lan_drop_nas_mode: false,
            lan_drop_port: crate::lan_drop::DEFAULT_LAN_DROP_PORT,
            lan_drop_token: String::new(),
            lan_drop_port_input: crate::lan_drop::DEFAULT_LAN_DROP_PORT.to_string(),
            lan_drop_status_error: None,
            lan_drop_copy_notice: None,
            lan_drop_server: None,
            lan_drop_rx: None,
            aria2_rpc_enabled: false,
            aria2_rpc_port: crate::aria2_compat::DEFAULT_ARIA2_RPC_PORT,
            aria2_allowed_origins: Vec::new(),
            aria2_rpc_server: None,
            aria2_rpc_rx: None,
            ipc_wake_cb: None,
            download_pool_config: DownloadPoolConfig::default(),
            pool_input_text: String::new(),
            pool_interval_value: "60".to_string(),
            pool_interval_unit: 0,
            pool_max_active_input: "1".to_string(),
            pool_window_start_input: "02:00".to_string(),
            pool_window_end_input: "07:00".to_string(),
            pool_max_retries_input: "3".to_string(),
            pool_file_override_input: String::new(),
            pool_cached_pending_count: 0,
            pool_cached_failed_count: 0,
            pool_cached_status: None,
            pool_last_tick_at: None,
            pool_status_notice: None,
        }
    }
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn safe_file_stem(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == '_');
    if cleaned.is_empty() {
        "download".to_string()
    } else {
        cleaned.to_string()
    }
}

/// Default save directory shown in UI-03: `Downloads` next to the running executable.
pub fn default_download_directory() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join("Downloads")))
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|| "Downloads".to_string())
}

/// Maps a category-tree label to a predicate over task records.
/// Status categories use `state`; type categories use the inferred file category;
/// queue categories use `queue_id`.
pub fn task_matches_category(
    task: &crate::model::TaskRecord,
    category: &str,
) -> bool {
    if category.starts_with("所有下载") {
        return true;
    }
    if category.starts_with("未完成") {
        return !matches!(task.state, TaskState::Completed | TaskState::Cancelled);
    }
    if category.starts_with("已完成") {
        return task.state == TaskState::Completed;
    }
    if category.starts_with("主队列") {
        return task.queue_id == "main";
    }
    if category.starts_with("同步队列") {
        return task.queue_id == "sync";
    }
    task.category == category
}

pub(crate) fn default_media_intent() -> MediaIntent {
    MediaIntent {
        version: 1,
        kind: MediaKind::VideoAudio,
        preset: MediaPreset::HighestQuality,
        max_height: None,
        codec_preference: vec!["av1".into(), "vp9".into(), "h264".into()],
        container: "auto".into(),
        hdr: "preserve".into(),
        audio_language: "original".into(),
        subtitles: SubtitlePolicy {
            languages: vec![],
            source: "manual_preferred".into(),
            mode: "sidecar".into(),
            required: false,
        },
        allow_quality_downgrade: false,
        allow_transcode: false,
        require_exact_format: false,
        selected_format_ids: vec![],
    }
}

pub fn build_media_intent_from_selection(
    max_height: Option<u32>,
    format_id: Option<&str>,
    audio_only: bool,
) -> MediaIntent {
    let mut intent = default_media_intent();
    if audio_only {
        intent.kind = MediaKind::AudioOnly;
        intent.preset = MediaPreset::AudioOnly;
    }
    if let Some(fid) = format_id.map(str::trim).filter(|s| !s.is_empty()) {
        intent.selected_format_ids = vec![fid.to_string()];
        if !audio_only {
            intent.preset = MediaPreset::Custom;
        }
    }
    if let Some(h) = max_height.filter(|&h| h >= 144) {
        intent.max_height = Some(h);
        if !audio_only {
            intent.preset = MediaPreset::Custom;
        }
        intent.allow_quality_downgrade = true;
    }
    intent
}

impl RustCatchDesktopApp {
    /// Production constructor enabling durable JSON+WAL state persistence,
    /// crash reconciliation on startup, and dedicated site-dialogue logging.
    pub fn new_persistent(data_dir: PathBuf, log_dir: PathBuf) -> Self {
        let log_store = Arc::new(SiteLogStore::new(SiteLogConfig {
            root_dir: log_dir,
            ..Default::default()
        }));
        let _ = log_store.run_retention_cleanup();

        let state_store = JsonWalStore::new(data_dir);
        let (worker, worker_events) = spawn_worker_with_config(Arc::clone(&log_store), 3);

        let mut app = Self {
            coordinator: TaskCoordinator::new(),
            selected_category: "所有下载 (All Downloads)".to_string(),
            selected_task_ids: Vec::new(),
            add_url_input: String::new(),
            close_to_tray: true,
            status_message: "就绪 (Ready) | 全局速度: 0 B/s".to_string(),
            open_dialog: None,
            pending_task_id: None,
            pending_url: String::new(),
            pending_file_name: String::new(),
            pending_directory: String::new(),
            pending_category: "视频 (Video)".to_string(),
            pending_queue_id: "main".to_string(),
            pending_media_id: None,
            pending_start_now: true,
            dialog_error: None,
            queue_running: false,
            add_url_history: Vec::new(),
            last_task_id: None,
            worker,
            worker_events,
            log_lines: VecDeque::new(),
            state_store: Some(state_store.clone()),
            log_store: Arc::clone(&log_store),
            default_max_connections: 8,
            enable_high_concurrency_cap: false,
            network_mode: "system".to_string(),
            proxy_url: None,
            default_download_dir: None,
            hf_endpoint: mdm_tools::DEFAULT_HF_ENDPOINT.to_string(),
            ipc_rx: None,
            ipc_server: None,
            pending_shutdown: false,
            table_state: crate::table_view::TaskTableState::default(),
            options_dir_input: default_download_directory(),
            options_rate_limit_kbs: "0".to_string(),
            options_proxy_input: String::new(),
            options_hf_endpoint: mdm_tools::DEFAULT_HF_ENDPOINT.to_string(),
            options_hf_token_input: String::new(),
            pending_hf_include_globs: String::new(),
            ytdlp_cookies_file: None,
            options_ytdlp_cookies_file: String::new(),
            ytdlp_cookies_from_browser: None,
            options_ytdlp_cookies_from_browser: String::new(),
            use_system_cjk_font: false,
            fonts_applied_system_cjk: false,
            options_use_system_cjk_font: false,
            theme_mode: crate::theme::ThemeMode::Light,
            options_theme_mode: crate::theme::ThemeMode::Light,
            applied_theme_mode: None,
            options_max_connections: 8,
            options_enable_high_concurrency_cap: false,
            options_network_mode: "system".to_string(),
            options_close_to_tray: true,
            launch_at_startup: false,
            options_launch_at_startup: false,
            hidden_to_tray: false,
            has_gui_frontend: true,
            force_quit: false,
            pending_show_window: false,
            pending_hide_window: false,
            startup_hide_frames_remaining: 0,
            tray_handle: None,
            tray_rx: None,
            last_tray_tip: String::new(),
            last_tray_tip_at: None,
            last_tray_active_nonzero: false,
            category_rules: default_category_rules(),
            options_category_rules: default_category_rules()
                .into_iter()
                .map(|(k, v)| (k, format_extension_list(&v)))
                .collect(),
            options_proxy_test_url: mdm_engine::DEFAULT_CONNECTIVITY_TEST_URL.to_string(),
            proxy_test_in_flight: false,
            proxy_test_status: None,
            proxy_test_rx: None,
            completion_action: CompletionActionConfig::default(),
            shutdown_countdown: ShutdownCountdownState::default(),
            last_countdown_tick: None,
            options_notify_desktop: true,
            options_open_folder_on_complete: false,
            options_shutdown_on_queue_complete: false,
            options_shutdown_countdown_secs: "60".to_string(),
            zip_preview_url_input: String::new(),
            zip_preview_in_flight: false,
            zip_preview_result: None,
            zip_preview_error: None,
            zip_preview_rx: None,
            zip_extract_in_flight: false,
            zip_extract_status: None,
            zip_extract_rx: None,
            sync_subscriptions: BTreeMap::new(),
            grabber_history: Vec::new(),
            grabber_wizard_step: 1,
            grabber_url_input: String::new(),
            grabber_out_dir_input: default_download_directory(),
            grabber_same_site: true,
            grabber_max_depth: 2,
            grabber_max_pages: "100".to_string(),
            grabber_extensions_input: "html, htm, css, js, png, jpg, jpeg, gif, svg, pdf, zip".to_string(),
            grabber_rewrite_offline: true,
            grabber_allow_lan: false,
            grabber_in_flight: false,
            grabber_last_summary: None,
            grabber_error: None,
            grabber_rx: None,
            sync_url_input: String::new(),
            sync_target_input: String::new(),
            sync_interval_input: "60".to_string(),
            sync_in_flight: false,
            sync_status: None,
            sync_rx: None,
            clipboard_monitor_enabled: true,
            options_clipboard_monitor_enabled: true,
            browser_auto_start_without_dialog: false,
            options_browser_auto_start_without_dialog: false,
            browser_extension_id: String::new(),
            browser_integration_status: None,
            last_clipboard_prompt_url: None,
            pending_prompt_source: None,
            pending_referer: None,
            pending_audio_url: None,
            pending_quality_mode: "best".to_string(),
            pending_quality_label: "最高画质 (自动最佳)".to_string(),
            pending_probed_formats: Vec::new(),
            pending_format_probe_in_flight: false,
            pending_format_probe_error: None,
            pending_format_probe_rx: None,
            lan_drop_enabled: false,
            lan_drop_nas_mode: false,
            lan_drop_port: crate::lan_drop::DEFAULT_LAN_DROP_PORT,
            lan_drop_token: String::new(),
            lan_drop_port_input: crate::lan_drop::DEFAULT_LAN_DROP_PORT.to_string(),
            lan_drop_status_error: None,
            lan_drop_copy_notice: None,
            lan_drop_server: None,
            lan_drop_rx: None,
            aria2_rpc_enabled: false,
            aria2_rpc_port: crate::aria2_compat::DEFAULT_ARIA2_RPC_PORT,
            aria2_allowed_origins: Vec::new(),
            aria2_rpc_server: None,
            aria2_rpc_rx: None,
            ipc_wake_cb: None,
            download_pool_config: DownloadPoolConfig::default(),
            pool_input_text: String::new(),
            pool_interval_value: "60".to_string(),
            pool_interval_unit: 0,
            pool_max_active_input: "1".to_string(),
            pool_window_start_input: "02:00".to_string(),
            pool_window_end_input: "07:00".to_string(),
            pool_max_retries_input: "3".to_string(),
            pool_file_override_input: String::new(),
            pool_cached_pending_count: 0,
            pool_cached_failed_count: 0,
            pool_cached_status: None,
            pool_last_tick_at: None,
            pool_status_notice: None,
        };

        match state_store.load() {
            Ok(Some(mut persisted)) => {
                let reconciled = reconcile_recovered_state(&mut persisted);
                app.coordinator.restore_persisted_fields(
                    persisted.next_task_counter,
                    persisted.next_attempt_counter,
                    persisted.tasks.clone(),
                    persisted.handoffs.clone(),
                    persisted.tombstones.clone(),
                );
                app.add_url_history = persisted.add_url_history.clone();
                app.close_to_tray = persisted.close_to_tray;
                app.default_max_connections = persisted.default_max_connections.clamp(1, 32);
                app.enable_high_concurrency_cap = persisted.enable_high_concurrency_cap;
                app.network_mode = persisted.network_mode.clone();
                app.proxy_url = persisted.proxy_url.clone();
                app.ytdlp_cookies_file = persisted.ytdlp_cookies_file.clone();
                app.ytdlp_cookies_from_browser = persisted
                    .ytdlp_cookies_from_browser
                    .as_deref()
                    .and_then(mdm_tools::validate_cookies_browser)
                    .map(str::to_string);
                app.default_download_dir = persisted.default_download_dir.clone();
                app.hf_endpoint = persisted.hf_endpoint.clone();
                app.options_hf_endpoint = persisted.hf_endpoint.clone();
                app.aria2_rpc_enabled = persisted.aria2_rpc_enabled;
                app.aria2_rpc_port = persisted.aria2_rpc_port;
                app.aria2_allowed_origins = persisted.aria2_allowed_origins.clone();
                app.use_system_cjk_font = persisted.use_system_cjk_font;
                app.theme_mode = persisted.theme_mode;
                app.options_theme_mode = persisted.theme_mode;
                app.launch_at_startup = persisted.launch_at_startup;
                app.category_rules = normalize_category_rules(&persisted.category_rules);
                app.completion_action = persisted.completion_action.clone();
                app.completion_action.shutdown_countdown_seconds =
                    app.completion_action.shutdown_countdown_seconds.max(30);
                app.sync_subscriptions = persisted.sync_subscriptions.clone();
                app.grabber_history = persisted.grabber_history.clone();
                app.clipboard_monitor_enabled = persisted.clipboard_monitor_enabled;
                app.browser_auto_start_without_dialog = persisted.browser_auto_start_without_dialog;
                app.browser_extension_id = persisted.browser_extension_id.clone().unwrap_or_default();
                app.lan_drop_enabled = persisted.lan_drop_enabled;
                app.lan_drop_port = if persisted.lan_drop_port == 0 {
                    crate::lan_drop::DEFAULT_LAN_DROP_PORT
                } else {
                    persisted.lan_drop_port
                };
                app.lan_drop_port_input = app.lan_drop_port.to_string();
                app.lan_drop_token = persisted.lan_drop_token.clone().unwrap_or_default();
                app.download_pool_config = persisted.download_pool.clone();
                app.download_pool_config.max_active = app.download_pool_config.max_active.clamp(1, 8);
                app.download_pool_config.max_retries = app.download_pool_config.max_retries.clamp(1, 20);
                app.sync_pool_draft_from_config();
                app.refresh_pool_status_cache();
                app.worker
                    .set_global_rate_limit(persisted.global_rate_limit_bps);
                app.sync_options_draft();
                if reconciled > 0 {
                    let _ = state_store.save(&persisted);
                    let msg = format!(
                        "已恢复 {} 个任务（其中 {} 个从上次中断转为暂停）",
                        app.coordinator.tasks.len(),
                        reconciled
                    );
                    log_store.append_daemon("info", "recovery", &msg);
                    app.status_message = msg;
                } else {
                    let msg = format!("已加载 {} 个历史任务", app.coordinator.tasks.len());
                    log_store.append_daemon("info", "startup", &msg);
                }
            }
            Ok(None) => {
                log_store.append_daemon("info", "startup", "Initialized fresh state store");
            }
            Err(err) => {
                let msg = format!("状态恢复失败: {:?}: {}", err.code, err.message);
                log_store.append_daemon("error", "startup", &msg);
                app.status_message = msg;
            }
        }
        app
    }

    pub fn persist_state(&mut self) {
        let Some(ref store) = self.state_store else {
            return;
        };
        let (next_task_counter, next_attempt_counter, tasks, handoffs, tombstones) =
            self.coordinator.export_persisted_fields();
        let state = PersistedState {
            schema_version: CURRENT_SCHEMA_VERSION,
            saved_at_utc: chrono::Utc::now().to_rfc3339(),
            next_task_counter,
            next_attempt_counter,
            tasks,
            handoffs,
            tombstones,
            add_url_history: self.add_url_history.clone(),
            close_to_tray: self.close_to_tray,
            global_rate_limit_bps: self.worker.global_rate_limit(),
            default_max_connections: self.default_max_connections,
            enable_high_concurrency_cap: self.enable_high_concurrency_cap,
            network_mode: self.network_mode.clone(),
            proxy_url: self.proxy_url.clone(),
            ytdlp_cookies_file: self.ytdlp_cookies_file.clone(),
            ytdlp_cookies_from_browser: self.ytdlp_cookies_from_browser.clone(),
            default_download_dir: self.default_download_dir.clone(),
            hf_endpoint: self.hf_endpoint.clone(),
            aria2_rpc_enabled: self.aria2_rpc_enabled,
            aria2_rpc_port: self.aria2_rpc_port,
            aria2_allowed_origins: self.aria2_allowed_origins.clone(),
            theme_mode: self.theme_mode,
            use_system_cjk_font: self.use_system_cjk_font,
            launch_at_startup: self.launch_at_startup,
            category_rules: self.category_rules.clone(),
            completion_action: self.completion_action.clone(),
            sync_subscriptions: self.sync_subscriptions.clone(),
            grabber_history: self.grabber_history.clone(),
            clipboard_monitor_enabled: self.clipboard_monitor_enabled,
            browser_auto_start_without_dialog: self.browser_auto_start_without_dialog,
            browser_extension_id: if self.browser_extension_id.trim().is_empty() {
                None
            } else {
                Some(self.browser_extension_id.trim().to_string())
            },
            lan_drop_enabled: self.lan_drop_enabled,
            lan_drop_port: self.lan_drop_port,
            lan_drop_token: if self.lan_drop_token.trim().is_empty() {
                None
            } else {
                Some(self.lan_drop_token.trim().to_string())
            },
            download_pool: self.download_pool_config.clone(),
        };
        if let Err(err) = store.save(&state) {
            let msg = format!("状态持久化失败: {:?}: {}", err.code, err.message);
            self.log_store.append_daemon("error", "persistence", &msg);
            self.log_lines.push_back(LogLine {
                time: chrono::Local::now().format("%H:%M:%S").to_string(),
                level: LogLevel::Error,
                task_id: "store".to_string(),
                message: msg,
            });
        }
    }

    pub fn persist_tasks_upsert(&mut self, task_ids: &[String]) {
        let Some(ref store) = self.state_store else {
            return;
        };
        if !store.state_path().exists() || store.should_compact() {
            self.persist_state();
            return;
        }
        let entries: Vec<WalEntry> = task_ids
            .iter()
            .filter_map(|id| self.coordinator.tasks.get(id).cloned())
            .map(|task| WalEntry::UpsertTask { task })
            .collect();
        if entries.is_empty() {
            return;
        }
        if store.append_wal_batch(&entries).is_err() {
            self.persist_state();
        }
    }

    pub fn persist_task_upsert(&mut self, task_id: &str) {
        self.persist_tasks_upsert(&[task_id.to_string()]);
    }

    pub fn persist_tasks_removed(&mut self, task_ids: &[String]) {
        let Some(ref store) = self.state_store else {
            return;
        };
        if !store.state_path().exists() || store.should_compact() {
            self.persist_state();
            return;
        }
        let entries: Vec<WalEntry> = task_ids
            .iter()
            .map(|id| WalEntry::RemoveTask {
                task_id: id.clone(),
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        if store.append_wal_batch(&entries).is_err() {
            self.persist_state();
        }
    }

    pub fn persist_task_remove(&mut self, task_id: &str) {
        self.persist_tasks_removed(&[task_id.to_string()]);
    }

    pub fn push_log(&mut self, level: LogLevel, task_id: &str, message: impl Into<String>) {
        let message = LogRedactor::redact_free_text(&message.into());
        if self.log_lines.len() >= 500 {
            self.log_lines.pop_front();
        }
        self.log_lines.push_back(LogLine {
            time: chrono::Local::now().format("%H:%M:%S").to_string(),
            level,
            task_id: task_id.to_string(),
            message: message.clone(),
        });
        if level != LogLevel::Progress {
            self.status_message = message;
        }
    }

    pub fn start_task_worker(&mut self, task_id: &str) -> bool {
        let Some(task) = self.coordinator.tasks.get(task_id) else {
            self.push_log(LogLevel::Error, task_id, "任务不存在，无法启动 worker");
            return false;
        };
        let Some(attempt_id) = task.attempt_id.clone() else {
            self.push_log(
                LogLevel::Error,
                task_id,
                "任务没有 attempt_id，无法启动 worker",
            );
            return false;
        };
        if task.worker_source_url.trim().is_empty() {
            self.push_log(
                LogLevel::Error,
                task_id,
                "任务缺少可执行的源地址，无法启动 worker",
            );
            return false;
        }
        let hf_token = if task.source_kind == "huggingface" {
            self.state_store
                .as_ref()
                .and_then(|s| crate::store::load_hf_token(s.root_dir()))
        } else {
            None
        };
        let engine_mode = if task.source_kind == "huggingface" {
            DownloadEngineMode::HuggingFace
        } else {
            DownloadEngineMode::Auto
        };
        self.worker.start(StartRequest {
            task_id: task.task_id.clone(),
            attempt_id,
            page_url: task.worker_source_url.clone(),
            file_name_hint: task.output.file_name_hint.clone(),
            output_dir: task.output.directory_ref.clone(),
            media_intent: task.media_intent.clone(),
            engine_mode,
            max_connections: self.default_max_connections.clamp(1, 32),
            network_mode: self.network_mode.clone(),
            proxy_url: self.proxy_url.clone(),
            ytdlp_cookies_file: self.ytdlp_cookies_file.clone(),
            ytdlp_cookies_from_browser: self.ytdlp_cookies_from_browser.clone(),
            referer: task.referer.clone(),
            audio_url: task.audio_url.clone(),
            hf_source: task.hf_source.clone(),
            hf_sub_files: task.hf_sub_files.clone(),
            hf_token,
        });
        self.push_log(LogLevel::Info, task_id, "已提交下载任务到后台 worker");
        true
    }

    pub fn drain_worker_events(&mut self) {
        while let Ok(event) = self.worker_events.try_recv() {
            self.record_worker_event(event);
        }
        let finished_probe = self
            .proxy_test_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some(res) = finished_probe {
            self.proxy_test_in_flight = false;
            self.proxy_test_rx = None;
            let mode_label = match res.redacted_proxy.as_deref() {
                Some(p) if !p.is_empty() => format!("{} · {}", res.effective_mode, p),
                _ => res.effective_mode.clone(),
            };
            let summary = if res.ok {
                format!(
                    "连通成功: HTTP {} ({} ms) [{}]",
                    res.status_code.unwrap_or(0),
                    res.latency_ms,
                    mode_label
                )
            } else {
                format!(
                    "连通失败 ({} ms) [{}]: {}",
                    res.latency_ms,
                    mode_label,
                    res.error.as_deref().unwrap_or("未知网络错误")
                )
            };
            self.log_store.append_daemon(
                if res.ok { "info" } else { "error" },
                "network_test",
                &summary,
            );
            self.proxy_test_status = Some((res.ok, summary));
        }

        let finished_preview = self
            .zip_preview_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some(res) = finished_preview {
            self.zip_preview_in_flight = false;
            self.zip_preview_rx = None;
            match res {
                Ok(preview) => {
                    self.zip_preview_error = None;
                    self.status_message = format!(
                        "ZIP 预览成功: {} 个条目 (仅拉取 {} B / 总 {} B)",
                        preview.entry_count, preview.bytes_fetched, preview.total_archive_bytes
                    );
                    self.zip_preview_result = Some(preview);
                }
                Err(err) => {
                    self.zip_preview_error = Some(format!("{:?}: {}", err.code, err.message));
                    self.status_message = format!("ZIP 预览失败: {}", err.message);
                }
            }
        }

        let finished_extract = self
            .zip_extract_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some(res) = finished_extract {
            self.zip_extract_in_flight = false;
            self.zip_extract_rx = None;
            match res {
                Ok(ext) => {
                    let msg = format!(
                        "已提取 {} -> {} ({} B, CRC32={})",
                        ext.entry_name, ext.output_path, ext.uncompressed_bytes, ext.crc32_hex
                    );
                    self.push_log(LogLevel::Info, "zip_extract", msg.clone());
                    self.zip_extract_status = Some((true, msg));
                }
                Err(err) => {
                    let msg = format!("提取失败 {:?}: {}", err.code, err.message);
                    self.push_log(LogLevel::Error, "zip_extract", msg.clone());
                    self.zip_extract_status = Some((false, msg));
                }
            }
        }

        let finished_grab = self.grabber_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(res) = finished_grab {
            self.grabber_in_flight = false;
            self.grabber_rx = None;
            match res {
                Ok(summary) => {
                    self.grabber_error = None;
                    let msg = format!(
                        "站点抓取完成: {} 页, {} 文件 ({} B) -> {}",
                        summary.pages_crawled,
                        summary.files_saved,
                        summary.total_bytes,
                        summary.output_dir
                    );
                    self.push_log(LogLevel::Info, &summary.project_id, msg);
                    self.record_grabber_summary(summary.clone());
                    self.grabber_last_summary = Some(summary);
                }
                Err(err) => {
                    let msg = format!("{:?}: {}", err.code, err.message);
                    self.grabber_error = Some(msg.clone());
                    self.push_log(LogLevel::Error, "grabber", msg);
                }
            }
        }

        let finished_sync = self.sync_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(res) = finished_sync {
            self.sync_in_flight = false;
            self.sync_rx = None;
            match res {
                Ok(outcome) => {
                    let msg = format!("[{}] {}", outcome.sync_id, outcome.message);
                    self.push_log(LogLevel::Info, &outcome.sync_id, msg.clone());
                    self.apply_sync_outcome(&outcome);
                    self.sync_status = Some((true, msg));
                }
                Err(err) => {
                    let msg = format!("同步失败 {:?}: {}", err.code, err.message);
                    self.push_log(LogLevel::Error, "sync", msg.clone());
                    self.sync_status = Some((false, msg));
                }
            }
        }
        self.sync_fast_ipc_snapshot();
    }

    pub fn record_worker_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::Log { task_id, message } => {
                let level = if message.contains("stderr")
                    || message.contains("失败")
                    || message.contains("拒绝执行")
                {
                    LogLevel::Error
                } else {
                    LogLevel::Info
                };
                self.push_log(level, &task_id, message);
            }
            WorkerEvent::HfSubFilesUpdated {
                task_id,
                attempt_id,
                sub_files,
                total_bytes,
                completed_paths,
            } => {
                let mut changed = false;
                if let Some(task) = self.coordinator.tasks.get_mut(&task_id)
                    && task.attempt_id.as_deref() == Some(attempt_id.as_str())
                {
                    task.hf_sub_files = sub_files;
                    task.total_bytes = Some(total_bytes);
                    task.size_kind = mdm_ipc::SizeKind::Exact;
                    for p in completed_paths {
                        if !task.owned_artifact_paths.iter().any(|x| x == &p) {
                            task.owned_artifact_paths.push(p);
                        }
                    }
                    task.revision += 1;
                    changed = true;
                }
                if changed {
                    self.persist_task_upsert(&task_id);
                }
            }
            WorkerEvent::Progress {
                task_id,
                attempt_id,
                bytes,
                total_bytes,
                speed_bps,
            } => {
                let _ = self.coordinator.apply_worker_progress_meta(
                    &task_id,
                    &attempt_id,
                    bytes,
                    total_bytes,
                    speed_bps,
                );
                self.table_state.record_speed(&task_id, speed_bps);
                let total_speed: u64 = self
                    .coordinator
                    .tasks
                    .values()
                    .filter(|t| matches!(t.state, TaskState::Running | TaskState::Resolving))
                    .map(|t| t.speed_bps)
                    .sum();
                self.status_message = format!(
                    "下载中 | 全局速度: {}",
                    crate::theme::format_speed(total_speed)
                );
            }
            WorkerEvent::Completed {
                task_id,
                attempt_id,
                final_path,
            } => {
                let bytes = self
                    .coordinator
                    .tasks
                    .get(&task_id)
                    .map(|task| task.bytes_received)
                    .unwrap_or(0);
                match self.coordinator.mark_task_completed_with_artifact(
                    &task_id,
                    &attempt_id,
                    bytes,
                    final_path.as_deref(),
                ) {
                    Ok(_) => {
                        self.push_log(LogLevel::Info, &task_id, "下载完成");
                        if self.completion_action.open_folder_on_complete
                            && std::env::var("RUSHDROP_DISABLE_COMPLETION_OS_ACTIONS").is_err()
                            && std::env::var("RUSTCATCH_DISABLE_COMPLETION_OS_ACTIONS").is_err()
                        {
                            if let Some(ref p) = final_path {
                                let pb = PathBuf::from(p);
                                if pb.exists() {
                                    let _ = Self::spawn_os_open_path(&pb, true, pb.is_file());
                                }
                            }
                        }
                        let pending_active = self.coordinator.tasks.values().any(|t| {
                            matches!(
                                t.state,
                                TaskState::Queued
                                    | TaskState::Resolving
                                    | TaskState::Running
                                    | TaskState::Finishing
                                    | TaskState::Pausing
                                    | TaskState::Cancelling
                            )
                        });
                        let any_failed = self
                            .coordinator
                            .tasks
                            .values()
                            .any(|t| t.state == TaskState::Failed);
                        if self.completion_action.shutdown_on_queue_complete
                            && !pending_active
                            && !any_failed
                        {
                            self.shutdown_countdown = ShutdownCountdownState::start_if_eligible(
                                &self.completion_action,
                                true,
                            );
                            self.last_countdown_tick = Some(Instant::now());
                            if self.shutdown_countdown.active {
                                self.push_log(
                                    LogLevel::Info,
                                    "scheduler",
                                    format!(
                                        "全部任务已完成，将在 {} 秒后自动关机（可点击取消关机）",
                                        self.shutdown_countdown.remaining_seconds
                                    ),
                                );
                            }
                        }
                        self.on_pool_task_completed(&task_id);
                        self.persist_task_upsert(&task_id);
                    }
                    Err(error) => self.push_log(
                        LogLevel::Error,
                        &task_id,
                        format!("完成事件被拒绝: {}", error.message),
                    ),
                }
            }
            WorkerEvent::Cancelled {
                task_id,
                attempt_id,
            } => {
                self.push_log(
                    LogLevel::Info,
                    &task_id,
                    format!("后台进程树已终止 (attempt={})", attempt_id),
                );
                self.on_pool_task_cancelled(&task_id);
                self.persist_task_upsert(&task_id);
            }
            WorkerEvent::Failed {
                task_id,
                attempt_id,
                error,
            } => {
                let message = format!("{:?}: {}", error.code, error.message);
                if let Err(reject) =
                    self.coordinator
                        .mark_task_failed(&task_id, &attempt_id, &error, now_epoch_ms())
                {
                    self.push_log(
                        LogLevel::Error,
                        &task_id,
                        format!("失败事件被拒绝: {}", reject.message),
                    );
                }
                self.push_log(LogLevel::Error, &task_id, &message);
                self.on_pool_task_failed(&task_id, &message);
                self.persist_task_upsert(&task_id);
            }
        }
    }

    pub fn ui_caller() -> CallerScope {
        CallerScope {
            os_user: "local-desktop-user".to_string(),
            origin_kind: CallerOriginKind::DesktopUi,
            instance_id: "desktop-ui".to_string(),
            profile_id: "default".to_string(),
            capabilities: vec![
                CapabilityScope::Read,
                CapabilityScope::Add,
                CapabilityScope::Control,
                CapabilityScope::DeleteFiles,
                CapabilityScope::InspectNetwork,
                CapabilityScope::ManageQueue,
                CapabilityScope::ManageLimits,
            ],
        }
    }

    pub(crate) fn looks_like_concatenated_url(trimmed: &str) -> bool {
        let lower = trimmed.to_ascii_lowercase();
        let rest = lower.get(8..).unwrap_or("");
        ["http://", "https://", "http//", "https//", "ftp://", "ftps://"]
            .iter()
            .any(|marker| rest.contains(marker))
    }

    /// Validates the address bar and opens the UI-03 download-info dialog.
    /// No task is created before the user confirms the download info.
    pub fn prepare_add_url(&mut self, raw_url: &str) -> bool {
        self.prepare_add_url_with_referer(raw_url, None)
    }

    pub fn prepare_add_url_with_referer(&mut self, raw_url: &str, referer: Option<&str>) -> bool {
        let trimmed = raw_url.trim();
        self.dialog_error = None;
        if trimmed.is_empty() {
            self.dialog_error = Some("请输入 HTTP/HTTPS/FTP/FTPS 直链或视频页面地址".to_string());
            return false;
        }
        if Self::looks_like_concatenated_url(trimmed) {
            self.dialog_error =
                Some("地址栏疑似拼接了多个网址，请先清空输入框再重新粘贴单个链接".to_string());
            return false;
        }
        let normalized = canonicalize_media_page_url(trimmed);
        let parsed = match url::Url::parse(&normalized) {
            Ok(parsed) => parsed,
            Err(_) => {
                self.dialog_error = Some(format!("地址格式无效: {}", trimmed));
                return false;
            }
        };
        if parsed.scheme().eq_ignore_ascii_case("sftp") {
            self.dialog_error = Some(
                "不支持 SFTP (SSH 文件传输协议)；请使用 http/https/ftp/ftps".to_string(),
            );
            return false;
        }
        if !matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps") {
            self.dialog_error = Some(format!(
                "不支持的协议: {}（仅支持 http/https/ftp/ftps）",
                parsed.scheme()
            ));
            return false;
        }

        let identity = extract_youtube_identity(&normalized);
        let douyin_id = extract_douyin_video_id(&normalized);
        let is_media_site = identity.is_some()
            || douyin_id.is_some()
            || select_download_engine(&normalized, None, DownloadEngineMode::Auto) == "ytdlp";
        let file_name = if let Some((_, media_id)) = &identity {
            format!("youtube_{}.mp4", safe_file_stem(media_id))
        } else if let Some(dy_id) = &douyin_id {
            format!("douyin_{}.mp4", safe_file_stem(dy_id))
        } else {
            let last_segment = parsed
                .path_segments()
                .and_then(|segments| segments.last().map(str::to_string))
                .filter(|segment| !segment.is_empty())
                .unwrap_or_else(|| "download.bin".to_string());
            let stem = safe_file_stem(&last_segment);
            if stem.contains('.') {
                stem
            } else if is_media_site {
                format!("{}.mp4", stem)
            } else {
                format!("{}.bin", stem)
            }
        };
        if let Err(err) = sanitize_file_name(&file_name) {
            self.dialog_error = Some(format!("{:?}: {}", err.code, err.message));
            return false;
        }

        self.add_url_input = normalized.clone();
        self.pending_task_id = None;
        self.pending_prompt_source = None;
        self.pending_referer = referer
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.pending_audio_url = None;
        self.pending_url = normalized;
        self.pending_category =
            infer_category_with_rules(&file_name, is_media_site, &self.category_rules);
        self.pending_file_name = file_name;
        self.pending_directory = self.effective_download_dir();
        self.pending_queue_id = "main".to_string();
        self.pending_media_id = identity.map(|(_, media_id)| media_id);
        self.pending_start_now = true;
        self.pending_quality_mode = "best".to_string();
        self.pending_quality_label = "最高画质 (自动最佳)".to_string();
        self.pending_probed_formats.clear();
        self.pending_format_probe_in_flight = false;
        self.pending_format_probe_error = None;
        self.pending_format_probe_rx = None;
        if is_media_site {
            self.start_pending_format_probe();
        }
        self.open_dialog = Some(UiDialog::DownloadInfo);
        self.status_message = format!("地址已解析，等待确认: {}", trimmed);
        true
    }

    pub fn start_pending_format_probe(&mut self) {
        if self.pending_url.trim().is_empty() || self.pending_format_probe_in_flight {
            return;
        }
        self.pending_format_probe_error = None;
        self.pending_format_probe_in_flight = true;
        self.pending_format_probe_rx = Some(self.worker.spawn_media_formats_probe(
            self.pending_url.clone(),
            self.network_mode.clone(),
            self.proxy_url.clone(),
            self.ytdlp_cookies_file.clone(),
            self.ytdlp_cookies_from_browser.clone(),
            self.pending_referer.clone(),
        ));
    }

    pub fn poll_pending_format_probe(&mut self) {
        let Some(ref rx) = self.pending_format_probe_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(res)) => {
                self.pending_format_probe_in_flight = false;
                self.pending_format_probe_rx = None;
                self.pending_probed_formats = res.formats;
                self.pending_format_probe_error = None;
                if let Some(fid) = self.pending_quality_mode.strip_prefix("fmt:")
                    && let Some(found) = self
                        .pending_probed_formats
                        .iter()
                        .find(|opt| opt.format_id == fid)
                {
                    self.pending_quality_label = found.label.clone();
                }
            }
            Ok(Err(err)) => {
                self.pending_format_probe_in_flight = false;
                self.pending_format_probe_rx = None;
                self.pending_format_probe_error = Some(err);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending_format_probe_in_flight = false;
                self.pending_format_probe_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    pub fn set_pending_quality_mode(&mut self, mode: String, label: String) {
        self.pending_quality_mode = mode.clone();
        self.pending_quality_label = label;
        let is_audio = mode == "audio"
            || mode
                .strip_prefix("fmt:")
                .and_then(|fid| {
                    self.pending_probed_formats
                        .iter()
                        .find(|f| f.format_id == fid)
                })
                .is_some_and(|f| f.is_audio_only);
        if is_audio {
            if let Some((stem, _)) = self.pending_file_name.rsplit_once('.') {
                self.pending_file_name = format!("{}.m4a", stem);
            }
            self.pending_category = "音乐 (Music)".to_string();
        } else if select_download_engine(&self.pending_url, None, DownloadEngineMode::Auto)
            == "ytdlp"
        {
            if let Some((stem, ext)) = self.pending_file_name.rsplit_once('.')
                && matches!(ext.to_ascii_lowercase().as_str(), "m4a" | "mp3" | "opus" | "bin")
            {
                self.pending_file_name = format!("{}.mp4", stem);
            }
            self.pending_category = "视频 (Video)".to_string();
        }
    }

    pub fn apply_pending_quality(
        &mut self,
        max_height: Option<u32>,
        format_id: Option<&str>,
        audio_only: bool,
        label_override: Option<&str>,
    ) {
        let fid = format_id.map(str::trim).filter(|s| !s.is_empty());
        let (mode, default_label) = if audio_only {
            ("audio".to_string(), "仅音频 (最佳音质)".to_string())
        } else if let Some(id) = fid {
            (format!("fmt:{}", id), format!("格式 #{}", id))
        } else if let Some(h) = max_height.filter(|&h| h >= 144) {
            (h.to_string(), format!("{}p", h))
        } else {
            ("best".to_string(), "最高画质 (自动最佳)".to_string())
        };
        let label = label_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(default_label);
        self.set_pending_quality_mode(mode, label);
    }

    pub(crate) fn pending_media_intent(&self) -> Option<MediaIntent> {
        let has_audio_url = self
            .pending_audio_url
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| s.starts_with("http://") || s.starts_with("https://"));
        if has_audio_url {
            return if self.pending_quality_mode == "audio" {
                Some(build_media_intent_from_selection(None, None, true))
            } else {
                None
            };
        }
        let is_ytdlp = self.pending_media_id.is_some()
            || select_download_engine(&self.pending_url, None, DownloadEngineMode::Auto) == "ytdlp";
        if !is_ytdlp {
            return None;
        }
        let mode = self.pending_quality_mode.as_str();
        if mode == "audio" {
            return Some(build_media_intent_from_selection(None, None, true));
        }
        if let Some(fid) = mode.strip_prefix("fmt:") {
            let is_audio = self
                .pending_probed_formats
                .iter()
                .find(|f| f.format_id == fid)
                .is_some_and(|f| f.is_audio_only);
            return Some(build_media_intent_from_selection(None, Some(fid), is_audio));
        }
        if let Ok(h) = mode.parse::<u32>() {
            return Some(build_media_intent_from_selection(Some(h), None, false));
        }
        Some(default_media_intent())
    }

    /// Confirms the download-info dialog. Creates a new task, or saves edits to an existing task.
    pub fn confirm_pending_download(&mut self) -> bool {
        self.dialog_error = None;
        if self.pending_url.trim().is_empty() && self.pending_task_id.is_none() {
            self.dialog_error = Some("下载地址为空，无法创建任务".to_string());
            return false;
        }
        if let Err(err) = sanitize_file_name(&self.pending_file_name) {
            self.dialog_error = Some(format!("{:?}: {}", err.code, err.message));
            return false;
        }
        let directory_ref = if self.pending_directory.trim().is_empty() {
            None
        } else {
            Some(self.pending_directory.trim().to_string())
        };

        if let Some(task_id) = self.pending_task_id.clone() {
            let Some(task) = self.coordinator.tasks.get_mut(&task_id) else {
                self.dialog_error = Some(format!("任务不存在: {}", task_id));
                return false;
            };
            task.output.file_name_hint = self.pending_file_name.clone();
            task.output.directory_ref = directory_ref;
            task.output.queue_id = Some(self.pending_queue_id.clone());
            task.category = infer_category_with_rules(
                &self.pending_file_name,
                task.media_intent.is_some(),
                &self.category_rules,
            );
            task.revision += 1;
            self.status_message = format!("下载信息已保存: {}", task_id);
            self.open_dialog = None;
            self.persist_state();
            return true;
        }

        let has_audio_url = self
            .pending_audio_url
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| s.starts_with("http://") || s.starts_with("https://"));
        let media_intent = self.pending_media_intent();
        let routed_engine = if has_audio_url {
            "native_dash"
        } else {
            select_download_engine(
                &self.pending_url,
                media_intent.as_ref(),
                DownloadEngineMode::Auto,
            )
        };
        let source = if routed_engine == "huggingface" {
            let Some(target) = mdm_tools::parse_hf_target(&self.pending_url, &self.hf_endpoint)
            else {
                self.dialog_error = Some(format!("无效的 Hugging Face 地址: {}", self.pending_url));
                return false;
            };
            let include_globs: Vec<String> = self
                .pending_hf_include_globs
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            SourceSpec::HuggingFace {
                repo_id: target.repo_id,
                repo_type: target.repo_type.as_str().to_string(),
                revision: target.revision,
                endpoint: target.endpoint,
                include_globs,
                exclude_globs: Vec::new(),
            }
        } else if matches!(routed_engine, "native_http" | "native_ftp" | "native_dash") {
            SourceSpec::DirectHttp {
                url: self.pending_url.clone(),
                page_url: None,
                method: "GET".to_string(),
                replayability: Replayability::KnownReplayable,
                replayability_evidence_ref: Some("user_manual_add".to_string()),
            }
        } else {
            SourceSpec::PageUrl {
                url: self.pending_url.clone(),
                page_url: Some(self.pending_url.clone()),
                platform_media_id: self.pending_media_id.clone(),
            }
        };
        let output = OutputPolicy {
            directory_policy: if directory_ref.is_some() {
                DirectoryPolicy::UserSelected
            } else {
                DirectoryPolicy::CategoryDefault
            },
            file_name_hint: self.pending_file_name.clone(),
            directory_ref,
            queue_id: Some(self.pending_queue_id.clone()),
            collision: CollisionPolicy::Rename,
        };
        let caller = Self::ui_caller();
        let request_id = format!("ui-add-{}", Uuid::new_v4());
        let idempotency_key = format!("ui-add-url:{}", request_id);
        let response = self.coordinator.add_task(
            &caller,
            &request_id,
            &idempotency_key,
            &source,
            output,
            None,
            "default".to_string(),
            media_intent,
        );
        if let Some(err) = response.error {
            self.dialog_error = Some(format!("{:?}: {}", err.code, err.message));
            return false;
        }
        let task_id = response.task_id.unwrap_or_default();
        if let Some(rec) = self.coordinator.tasks.get_mut(&task_id) {
            let is_audio_only = rec
                .media_intent
                .as_ref()
                .is_some_and(|m| m.kind == MediaKind::AudioOnly);
            let is_video_cat = !is_audio_only && (rec.media_intent.is_some() || has_audio_url);
            rec.category = infer_category_with_rules(
                &self.pending_file_name,
                is_video_cat,
                &self.category_rules,
            );
            rec.referer = self.pending_referer.clone();
            rec.audio_url = if has_audio_url {
                self.pending_audio_url.clone()
            } else {
                None
            };
        }
        self.selected_task_ids = vec![task_id.clone()];
        self.last_task_id = Some(task_id.clone());
        self.push_log(
            LogLevel::Info,
            &task_id,
            format!("任务已创建: {}，引擎={}", self.pending_file_name, routed_engine),
        );
        if !self.add_url_history.contains(&self.pending_url) {
            self.add_url_history.push(self.pending_url.clone());
            if self.add_url_history.len() > 20 {
                self.add_url_history.remove(0);
            }
        }
        self.add_url_input.clear();

        if self.pending_start_now {
            let rev = self
                .coordinator
                .tasks
                .get(&task_id)
                .map(|task| task.revision)
                .unwrap_or(1);
            let request_id = format!("ui-start-{}", Uuid::new_v4());
            let start_response = self.coordinator.control_task(
                &caller,
                &request_id,
                &task_id,
                rev,
                ControlOp::Resume,
                now_epoch_ms(),
            );
            if let Some(error) = start_response.error {
                self.push_log(
                    LogLevel::Error,
                    &task_id,
                    format!("启动失败: {:?}: {}", error.code, error.message),
                );
            } else {
                self.queue_running = true;
                self.start_task_worker(&task_id);
                self.status_message = format!(
                    "任务已提交后台 worker: {} | {}",
                    task_id, self.pending_file_name
                );
            }
        } else {
            self.status_message =
                format!("任务已加入队列: {} | {}", task_id, self.pending_file_name);
        }
        self.open_dialog = None;
        self.persist_state();
        true
    }

    pub fn open_download_info_for_selected(&mut self) {
        let task_id = self
            .selected_task_ids
            .first()
            .cloned()
            .or_else(|| self.last_task_id.clone());
        let Some(task_id) = task_id else {
            self.status_message = "请先选择一个任务，再打开下载信息".to_string();
            return;
        };
        let Some(task) = self.coordinator.tasks.get(&task_id) else {
            self.status_message = format!("任务不存在: {}", task_id);
            return;
        };
        self.pending_task_id = Some(task_id.clone());
        self.pending_url = task.source_display.clone();
        self.pending_file_name = task.output.file_name_hint.clone();
        self.pending_directory = task.output.directory_ref.clone().unwrap_or_default();
        self.pending_queue_id = task
            .output
            .queue_id
            .clone()
            .unwrap_or_else(|| "main".to_string());
        self.pending_media_id = task.media_intent.as_ref().map(|_| task.task_id.clone());
        self.pending_start_now = false;
        self.dialog_error = None;
        self.open_dialog = Some(UiDialog::DownloadInfo);
        self.status_message = format!("已打开下载信息: {}", task_id);
    }

    pub fn control_selected(&mut self, op: ControlOp, label: &str) {
        if self.selected_task_ids.is_empty() {
            self.status_message = format!("请先选择任务，再执行“{}”", label);
            return;
        }
        if op == ControlOp::RemoveRecord {
            self.handle_delete_key(false, now_epoch_ms());
            return;
        }
        let caller = Self::ui_caller();
        let now = now_epoch_ms();
        let ids = self.selected_task_ids.clone();
        let mut changed = 0usize;
        for id in ids {
            let Some(rev) = self.coordinator.tasks.get(&id).map(|task| task.revision) else {
                continue;
            };
            let request_id = format!("ui-{}-{}", label, Uuid::new_v4());
            let response = self
                .coordinator
                .control_task(&caller, &request_id, &id, rev, op, now);
            if response.status != ResponseStatus::Error {
                changed += 1;
                if op == ControlOp::Resume || op == ControlOp::Retry {
                    self.start_task_worker(&id);
                } else if matches!(op, ControlOp::Pause | ControlOp::Cancel) {
                    self.worker.cancel(&id);
                }
            }
        }
        if changed > 0 {
            self.persist_state();
        }
        self.status_message = format!("{}: {} 个任务状态已更新", label, changed);
    }

    pub fn set_queue_running(&mut self, running: bool) {
        let caller = Self::ui_caller();
        let now = now_epoch_ms();
        let ids: Vec<String> = self
            .coordinator
            .tasks
            .values()
            .filter(|task| {
                if running {
                    task.state == TaskState::Queued
                } else {
                    matches!(
                        task.state,
                        TaskState::Running | TaskState::Resolving | TaskState::Finishing
                    )
                }
            })
            .map(|task| task.task_id.clone())
            .collect();
        let op = if running {
            ControlOp::Resume
        } else {
            ControlOp::Pause
        };
        let mut changed = 0usize;
        for id in ids {
            let Some(rev) = self.coordinator.tasks.get(&id).map(|task| task.revision) else {
                continue;
            };
            let request_id = format!("ui-queue-{}-{}", running, Uuid::new_v4());
            let response = self
                .coordinator
                .control_task(&caller, &request_id, &id, rev, op, now);
            if response.status != ResponseStatus::Error {
                changed += 1;
                if running {
                    self.start_task_worker(&id);
                } else {
                    self.worker.cancel(&id);
                }
            }
        }
        self.queue_running = running;
        if changed > 0 {
            self.persist_state();
        }
        self.status_message = format!(
            "{}: {} 个任务状态已更新",
            if running {
                "开始队列"
            } else {
                "停止队列"
            },
            changed
        );
    }

    /// Keyboard Delete triggers `RemoveRecord` only (never `DeleteFiles` unless explicitly confirmed with Shift+Delete).
    pub fn handle_delete_key(&mut self, shift_delete_files: bool, now_epoch_ms: u64) {
        let caller = Self::ui_caller();
        let ids = self.selected_task_ids.clone();
        let mut removed = 0usize;
        for id in ids {
            self.worker.cancel(&id);
            if let Some(rec) = self.coordinator.tasks.get(&id) {
                let rev = rec.revision;
                if shift_delete_files {
                    let _ = self.coordinator.control_task(
                        &caller,
                        "ui-del-files",
                        &id,
                        rev,
                        ControlOp::DeleteFiles,
                        now_epoch_ms,
                    );
                }
                let next_rev = self
                    .coordinator
                    .tasks
                    .get(&id)
                    .map(|r| r.revision)
                    .unwrap_or(rev);
                let response = self.coordinator.control_task(
                    &caller,
                    "ui-rm-rec",
                    &id,
                    next_rev,
                    ControlOp::RemoveRecord,
                    now_epoch_ms,
                );
                if response.status != ResponseStatus::Error {
                    removed += 1;
                }
            }
        }
        self.selected_task_ids.clear();
        if self
            .last_task_id
            .as_deref()
            .map(|id| !self.coordinator.tasks.contains_key(id))
            .unwrap_or(false)
        {
            self.last_task_id = None;
        }
        self.status_message = format!("已移除 {} 条任务记录（未删除下载文件）", removed);
        if removed > 0 {
            self.persist_state();
        }
    }

    /// Returns the user-configured default download directory when non-empty,
    /// falling back to the portable `Downloads` folder beside the executable.
    pub fn effective_download_dir(&self) -> String {
        self.default_download_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(default_download_directory)
    }

    pub fn sync_options_draft(&mut self) {
        let effective_dir = self.effective_download_dir();
        self.options_dir_input = effective_dir.clone();
        if self.grabber_out_dir_input.trim().is_empty()
            || self.grabber_out_dir_input == default_download_directory()
        {
            self.grabber_out_dir_input = effective_dir;
        }
        let kbps = self.worker.global_rate_limit() / 1024;
        self.options_rate_limit_kbs = kbps.to_string();
        self.options_proxy_input = self.proxy_url.clone().unwrap_or_default();
        self.options_hf_endpoint = self.hf_endpoint.clone();
        self.options_ytdlp_cookies_file = self.ytdlp_cookies_file.clone().unwrap_or_default();
        self.options_ytdlp_cookies_from_browser =
            self.ytdlp_cookies_from_browser.clone().unwrap_or_default();
        self.options_use_system_cjk_font = self.use_system_cjk_font;
        self.options_theme_mode = self.theme_mode;
        self.options_max_connections = self.default_max_connections.clamp(1, 32);
        self.options_enable_high_concurrency_cap = self.enable_high_concurrency_cap;
        self.options_network_mode = if self.network_mode == "proxy" {
            "manual".to_string()
        } else {
            self.network_mode.clone()
        };
        self.options_close_to_tray = self.close_to_tray;
        self.options_launch_at_startup = self.launch_at_startup;
        let normalized = normalize_category_rules(&self.category_rules);
        self.options_category_rules = EDITABLE_CATEGORIES
            .iter()
            .map(|&cat| {
                let list = normalized.get(cat).map(Vec::as_slice).unwrap_or(&[]);
                (cat.to_string(), format_extension_list(list))
            })
            .collect();
        self.options_notify_desktop = self.completion_action.notify_desktop;
        self.options_open_folder_on_complete = self.completion_action.open_folder_on_complete;
        self.options_shutdown_on_queue_complete = self.completion_action.shutdown_on_queue_complete;
        self.options_shutdown_countdown_secs =
            self.completion_action.shutdown_countdown_seconds.max(30).to_string();
        self.options_clipboard_monitor_enabled = self.clipboard_monitor_enabled;
        self.options_browser_auto_start_without_dialog = self.browser_auto_start_without_dialog;
    }

    pub fn set_clipboard_and_browser_options(
        &mut self,
        clipboard_monitor: bool,
        browser_auto_start: bool,
    ) {
        self.clipboard_monitor_enabled = clipboard_monitor;
        self.options_clipboard_monitor_enabled = clipboard_monitor;
        self.browser_auto_start_without_dialog = browser_auto_start;
        self.options_browser_auto_start_without_dialog = browser_auto_start;
        self.persist_state();
    }

    /// Brings the desktop window forward and pops up the DownloadInfo dialog pre-filled with `raw_url`.
    pub fn prompt_download_dialog(
        &mut self,
        raw_url: &str,
        filename_override: Option<&str>,
        out_dir_override: Option<&str>,
        source_label: Option<&str>,
    ) -> Result<serde_json::Value, ErrorDetail> {
        self.prompt_download_dialog_with_quality(
            raw_url,
            filename_override,
            out_dir_override,
            source_label,
            None,
            None,
            false,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn prompt_download_dialog_with_quality(
        &mut self,
        raw_url: &str,
        filename_override: Option<&str>,
        out_dir_override: Option<&str>,
        source_label: Option<&str>,
        max_height: Option<u32>,
        format_id: Option<&str>,
        audio_only: bool,
        quality_label: Option<&str>,
        referer: Option<&str>,
    ) -> Result<serde_json::Value, ErrorDetail> {
        if !self.prepare_add_url_with_referer(raw_url, referer) {
            return Err(ErrorDetail {
                code: mdm_ipc::ErrorCode::InvalidRequest,
                message: self
                    .dialog_error
                    .clone()
                    .unwrap_or_else(|| "Invalid URL".to_string()),
                retryable: false,
                retry_after_ms: None,
            });
        }
        if let Some(name) = filename_override
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "download.bin")
        {
            sanitize_file_name(name)?;
            self.pending_file_name = name.to_string();
            let is_media = select_download_engine(raw_url, None, DownloadEngineMode::Auto) == "ytdlp";
            self.pending_category = infer_category_with_rules(
                name,
                is_media,
                &self.category_rules,
            );
        }
        if let Some(dir) = out_dir_override.map(str::trim).filter(|s| !s.is_empty()) {
            self.pending_directory = dir.to_string();
        }
        if max_height.is_some()
            || format_id.is_some_and(|s| !s.trim().is_empty())
            || audio_only
        {
            self.apply_pending_quality(max_height, format_id, audio_only, quality_label);
        }
        self.pending_prompt_source = source_label.map(str::to_string);
        self.pending_show_window = true;
        self.pending_hide_window = false;
        self.startup_hide_frames_remaining = 0;
        self.hidden_to_tray = false;
        self.status_message = format!(
            "已从{}捕获下载请求，请确认信息",
            self.pending_prompt_source.as_deref().unwrap_or("外部")
        );
        Ok(serde_json::json!({
            "prompted": true,
            "open_dialog": "DownloadInfo",
            "url_redacted": LogRedactor::redact_url(&self.pending_url),
            "filename": self.pending_file_name,
            "directory": self.pending_directory,
            "category": self.pending_category,
            "quality_mode": self.pending_quality_mode,
            "quality_label": self.pending_quality_label,
            "hidden_to_tray": false,
        }))
    }

    pub fn set_pending_audio_url(&mut self, audio_url: Option<&str>) {
        self.pending_audio_url = audio_url
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .map(str::to_string);
    }

    pub fn is_browser_bridge_registered(&self) -> bool {
        if cfg!(windows) {
            matches!(
                crate::autostart::query_native_host_registry_at(crate::autostart::CHROME_NMH_SUBKEY),
                Ok(Some(_))
            ) || matches!(
                crate::autostart::query_native_host_registry_at(crate::autostart::EDGE_NMH_SUBKEY),
                Ok(Some(_))
            )
        } else if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
            crate::autostart::native_host_manifest_paths(
                crate::autostart::TargetOs::current(),
                "chrome",
                &home,
                xdg.as_deref(),
            )
            .into_iter()
            .any(|(_, p)| p.is_file())
        } else {
            false
        }
    }

    /// Returns the bundled `extension/` folder shipped next to the running executable.
    pub fn bundled_extension_dir_path(&self) -> PathBuf {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let sibling = exe_dir.join("extension");
        if sibling.is_dir() {
            sibling
        } else {
            PathBuf::from("extension")
        }
    }

    /// Synchronizes the bundled `extension/` folder into the cross-version stable directory
    /// so users only load the unpacked extension once and just click refresh after upgrades.
    pub fn sync_bundled_extension_to_stable_dir(&mut self) -> Result<PathBuf, String> {
        let bundled = self.bundled_extension_dir_path();
        let has_override = std::env::var("RUSHDROP_EXTENSION_SYNC_DIR")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if crate::autostart::registry_writes_disabled() && !has_override {
            return Ok(bundled);
        }
        if !bundled.join("manifest.json").is_file() {
            return Ok(bundled);
        }
        let Some(stable_dir) = crate::autostart::stable_extension_sync_dir() else {
            return Ok(bundled);
        };
        match crate::autostart::sync_extension_directory(&bundled, &stable_dir) {
            Ok(count) => {
                self.log_store.append_daemon(
                    "info",
                    "extension_sync",
                    &format!(
                        "Synced {} extension files from {} to {}",
                        count,
                        bundled.display(),
                        stable_dir.display()
                    ),
                );
                Ok(stable_dir)
            }
            Err(err) => {
                self.log_store
                    .append_daemon("error", "extension_sync", &err);
                Err(err)
            }
        }
    }

    pub fn extension_dir_path(&self) -> PathBuf {
        if let Some(stable) = crate::autostart::stable_extension_sync_dir()
            && stable.join("manifest.json").is_file()
        {
            return crate::autostart::strip_windows_verbatim_prefix(&stable);
        }
        self.bundled_extension_dir_path()
    }

    pub fn open_extension_folder(&mut self) {
        let _ = self.sync_bundled_extension_to_stable_dir();
        let path = self.extension_dir_path();
        if let Err(err) = Self::spawn_os_open_path(&path, false, false) {
            self.browser_integration_status = Some((false, format!("打开扩展目录失败: {}", err)));
        } else {
            self.browser_integration_status =
                Some((true, format!("已打开固定扩展目录: {}", path.display())));
        }
    }

    /// Configures `--start-minimized` startup state so the root window stays hidden in the
    /// system tray even after `eframe 0.29`'s unconditional `post_rendering -> set_visible(true)`
    /// at the end of frame 1.
    pub fn configure_start_minimized(&mut self, minimized: bool) {
        if minimized {
            self.hidden_to_tray = true;
            self.pending_show_window = false;
            self.pending_hide_window = true;
            self.startup_hide_frames_remaining = 2;
        } else {
            self.hidden_to_tray = false;
            self.pending_hide_window = false;
            self.startup_hide_frames_remaining = 0;
        }
    }

    /// Reconciles show/hide viewport commands on each `egui` pass.
    pub fn sync_viewport_visibility(&mut self, ctx: &eframe::egui::Context) {
        if self.pending_show_window {
            self.pending_show_window = false;
            self.pending_hide_window = false;
            self.startup_hide_frames_remaining = 0;
            self.hidden_to_tray = false;
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
        } else if self.startup_hide_frames_remaining > 0 {
            self.startup_hide_frames_remaining -= 1;
            self.pending_hide_window = false;
            self.hidden_to_tray = true;
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(false));
            if self.startup_hide_frames_remaining > 0 {
                ctx.request_repaint();
            }
        } else if self.pending_hide_window {
            self.pending_hide_window = false;
            self.hidden_to_tray = true;
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(false));
        }
    }

    /// Idempotently refreshes the OS autostart entry (`"<current_exe>" --start-minimized`)
    /// when `launch_at_startup` is persisted, self-healing portable folder moves/upgrades.
    pub fn ensure_autostart_registered_if_enabled(&mut self) {
        if !self.launch_at_startup || crate::autostart::registry_writes_disabled() {
            return;
        }
        if let Err(err) = crate::autostart::apply_os_autostart(true) {
            self.log_store.append_daemon("error", "autostart", &err);
        }
    }

    /// Opens an `https://` URL in the user's default system browser without shell interpolation.
    pub fn open_external_https_url(url: &str) -> Result<(), String> {
        let trimmed = url.trim();
        if !trimmed.starts_with("https://")
            || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("仅允许打开安全的 https:// 链接".to_string());
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            std::process::Command::new("rundll32.exe")
                .args(["url.dll,FileProtocolHandler", trimmed])
                .creation_flags(0x0800_0000)
                .spawn()
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .arg(trimmed)
                .spawn()
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            std::process::Command::new("xdg-open")
                .arg(trimmed)
                .spawn()
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
    }

    /// Updates the OS tray tooltip immediately on idle<->active transitions and at most once per second while active.
    pub fn maybe_update_tray_tooltip(&mut self, active_count: usize, total_speed: u64) {
        let is_active = active_count > 0;
        let state_flipped = is_active != self.last_tray_active_nonzero;
        let throttled = !state_flipped
            && is_active
            && self
                .last_tray_tip_at
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1));
        if throttled {
            return;
        }
        let tip = if is_active {
            format!(
                "RushDrop - 活跃: {} | 速度: {}",
                active_count,
                crate::theme::format_speed(total_speed)
            )
        } else {
            format!("RushDrop - 就绪 ({} 个任务)", self.coordinator.tasks.len())
        };
        if state_flipped || tip != self.last_tray_tip {
            self.last_tray_tip = tip.clone();
            self.last_tray_tip_at = Some(Instant::now());
            self.last_tray_active_nonzero = is_active;
            if let Some(ref tray) = self.tray_handle {
                tray.update_tooltip(&tip);
            }
        }
    }

    /// Automatically registers the built-in fixed Chrome/Edge Extension ID on startup
    /// when `RUSHDROP_DISABLE_REGISTRY_WRITES=1` is not set and `rushdrop-nmhost` sits
    /// beside the GUI executable.
    pub fn ensure_official_browser_bridge_registered(&mut self) {
        if crate::autostart::registry_writes_disabled() {
            return;
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let nmhost_name = if cfg!(windows) {
            "rushdrop-nmhost.exe"
        } else {
            "rushdrop-nmhost"
        };
        if !exe_dir.join(nmhost_name).is_file() {
            return;
        }
        let extra = self.browser_extension_id.clone();
        if self.is_official_browser_bridge_up_to_date(&extra) {
            return;
        }
        self.install_browser_bridge_from_ui(&extra);
    }

    fn is_official_browser_bridge_up_to_date(&self, extension_id_raw: &str) -> bool {
        let extra_ext_id = extension_id_raw.trim().trim_matches('/');
        let chromium_body =
            serde_json::to_string_pretty(&self.build_browser_bridge_manifest(extra_ext_id))
                .unwrap_or_default();
        let firefox_body =
            serde_json::to_string_pretty(&self.build_firefox_bridge_manifest(extra_ext_id))
                .unwrap_or_default();
        let data_dir = self
            .state_store
            .as_ref()
            .map(|s| s.root_dir().to_path_buf())
            .unwrap_or_else(crate::store::default_data_directory);
        let manifest_path = data_dir.join(crate::autostart::NMH_MANIFEST_FILENAME);
        let firefox_manifest_path = data_dir.join(crate::autostart::NMH_FIREFOX_MANIFEST_FILENAME);
        let file_matches = |p: &std::path::Path, expected: &str| -> bool {
            std::fs::read_to_string(p)
                .ok()
                .is_some_and(|cur| cur == expected)
        };
        if !file_matches(&manifest_path, &chromium_body)
            || !file_matches(&firefox_manifest_path, &firefox_body)
        {
            return false;
        }
        if cfg!(windows) {
            let abs_manifest = crate::autostart::strip_windows_verbatim_prefix(
                &std::fs::canonicalize(&manifest_path).unwrap_or(manifest_path),
            );
            let abs_firefox_manifest = crate::autostart::strip_windows_verbatim_prefix(
                &std::fs::canonicalize(&firefox_manifest_path).unwrap_or(firefox_manifest_path),
            );
            let exp_c = abs_manifest.to_string_lossy().to_string();
            let exp_f = abs_firefox_manifest.to_string_lossy().to_string();
            for subkey in [
                crate::autostart::CHROME_NMH_SUBKEY,
                crate::autostart::EDGE_NMH_SUBKEY,
                crate::autostart::CHROMIUM_NMH_SUBKEY,
            ] {
                if crate::autostart::query_native_host_registry_at(subkey)
                    .ok()
                    .flatten()
                    .as_deref()
                    != Some(exp_c.as_str())
                {
                    return false;
                }
            }
            if crate::autostart::query_native_host_registry_at(
                crate::autostart::FIREFOX_NMH_SUBKEY,
            )
            .ok()
            .flatten()
            .as_deref()
                != Some(exp_f.as_str())
            {
                return false;
            }
        } else if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
            for (browser, target) in crate::autostart::native_host_manifest_paths(
                crate::autostart::TargetOs::current(),
                "all",
                &home,
                xdg.as_deref(),
            ) {
                let expected = if browser == "firefox" {
                    &firefox_body
                } else {
                    &chromium_body
                };
                if !file_matches(&target, expected) {
                    return false;
                }
            }
        }
        true
    }

    fn resolve_nmhost_exe_path() -> String {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let nmhost_name = if cfg!(windows) {
            "rushdrop-nmhost.exe"
        } else {
            "rushdrop-nmhost"
        };
        crate::autostart::strip_windows_verbatim_prefix(&exe_dir.join(nmhost_name))
            .to_string_lossy()
            .to_string()
    }

    pub fn build_browser_bridge_manifest(&self, extension_id_raw: &str) -> serde_json::Value {
        let (chromium_ids, _) = crate::autostart::partition_extension_ids(extension_id_raw);
        let nmhost_path = Self::resolve_nmhost_exe_path();
        crate::autostart::generate_chromium_native_host_manifest(&nmhost_path, &chromium_ids)
    }

    pub fn build_firefox_bridge_manifest(&self, extension_id_raw: &str) -> serde_json::Value {
        let (_, firefox_ids) = crate::autostart::partition_extension_ids(extension_id_raw);
        let nmhost_path = Self::resolve_nmhost_exe_path();
        crate::autostart::generate_firefox_native_host_manifest(&nmhost_path, &firefox_ids)
    }

    pub fn install_browser_bridge_from_ui(&mut self, extension_id_raw: &str) {
        let extra_ext_id = extension_id_raw.trim().trim_matches('/');
        let chromium_json = self.build_browser_bridge_manifest(extra_ext_id);
        let firefox_json = self.build_firefox_bridge_manifest(extra_ext_id);
        let data_dir = self
            .state_store
            .as_ref()
            .map(|s| s.root_dir().to_path_buf())
            .unwrap_or_else(crate::store::default_data_directory);
        if let Err(err) = std::fs::create_dir_all(&data_dir) {
            self.browser_integration_status = Some((false, format!("创建目录失败: {}", err)));
            return;
        }
        let manifest_path = data_dir.join(crate::autostart::NMH_MANIFEST_FILENAME);
        let firefox_manifest_path = data_dir.join(crate::autostart::NMH_FIREFOX_MANIFEST_FILENAME);
        let chromium_body = serde_json::to_string_pretty(&chromium_json).unwrap_or_default();
        let firefox_body = serde_json::to_string_pretty(&firefox_json).unwrap_or_default();
        if let Err(err) = std::fs::write(&manifest_path, &chromium_body) {
            self.browser_integration_status = Some((false, format!("写入清单失败: {}", err)));
            return;
        }
        if let Err(err) = std::fs::write(&firefox_manifest_path, &firefox_body) {
            self.browser_integration_status =
                Some((false, format!("写入 Firefox 清单失败: {}", err)));
            return;
        }
        let abs_manifest = crate::autostart::strip_windows_verbatim_prefix(
            &std::fs::canonicalize(&manifest_path).unwrap_or(manifest_path),
        );
        let abs_firefox_manifest = crate::autostart::strip_windows_verbatim_prefix(
            &std::fs::canonicalize(&firefox_manifest_path).unwrap_or(firefox_manifest_path),
        );

        if cfg!(windows) {
            for subkey in [
                crate::autostart::CHROME_NMH_SUBKEY,
                crate::autostart::EDGE_NMH_SUBKEY,
                crate::autostart::CHROMIUM_NMH_SUBKEY,
            ] {
                if let Err(err) =
                    crate::autostart::set_native_host_registry_at(subkey, Some(&abs_manifest))
                {
                    self.browser_integration_status =
                        Some((false, format!("注册表写入失败: {}", err)));
                    return;
                }
            }
            if let Err(err) = crate::autostart::set_native_host_registry_at(
                crate::autostart::FIREFOX_NMH_SUBKEY,
                Some(&abs_firefox_manifest),
            ) {
                self.browser_integration_status =
                    Some((false, format!("Firefox 注册表写入失败: {}", err)));
                return;
            }
        } else if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
            for (browser, target) in crate::autostart::native_host_manifest_paths(
                crate::autostart::TargetOs::current(),
                "all",
                &home,
                xdg.as_deref(),
            ) {
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let content = if browser == "firefox" {
                    &firefox_body
                } else {
                    &chromium_body
                };
                if let Err(err) = std::fs::write(&target, content) {
                    self.browser_integration_status =
                        Some((false, format!("写入 {} 清单失败: {}", browser, err)));
                    return;
                }
            }
        }

        self.browser_extension_id = extra_ext_id.to_string();
        self.persist_state();
        self.browser_integration_status = Some((
            true,
            format!(
                "Chrome / Edge / Chromium / Firefox 桥接已自动注册（Chromium ID: {}，Firefox ID: {}，清单: {}）",
                crate::autostart::OFFICIAL_CHROME_EXTENSION_ID,
                crate::autostart::OFFICIAL_FIREFOX_EXTENSION_ID,
                abs_manifest.display()
            ),
        ));
    }

    pub fn uninstall_browser_bridge_from_ui(&mut self) {
        if cfg!(windows) {
            for subkey in [
                crate::autostart::CHROME_NMH_SUBKEY,
                crate::autostart::EDGE_NMH_SUBKEY,
            ] {
                if let Err(err) = crate::autostart::set_native_host_registry_at(subkey, None) {
                    self.browser_integration_status =
                        Some((false, format!("卸载失败: {}", err)));
                    return;
                }
            }
        }
        self.browser_integration_status = Some((true, "已移除 Chrome & Edge 桥接注册".to_string()));
    }

    pub fn pool_data_dir(&self) -> PathBuf {
        self.state_store
            .as_ref()
            .map(|s| s.root_dir().to_path_buf())
            .unwrap_or_else(crate::store::default_data_directory)
    }

    pub fn pool_paths(&self) -> PoolPaths {
        resolve_pool_paths(&self.pool_data_dir(), &self.download_pool_config)
    }

    pub fn sync_pool_draft_from_config(&mut self) {
        let secs = self.download_pool_config.interval_seconds;
        if secs > 0 && secs % 3600 == 0 {
            self.pool_interval_value = (secs / 3600).to_string();
            self.pool_interval_unit = 2;
        } else if secs > 0 && secs % 60 == 0 {
            self.pool_interval_value = (secs / 60).to_string();
            self.pool_interval_unit = 1;
        } else {
            self.pool_interval_value = secs.to_string();
            self.pool_interval_unit = 0;
        }
        self.pool_max_active_input = self.download_pool_config.max_active.clamp(1, 8).to_string();
        self.pool_window_start_input = self.download_pool_config.window_start_hhmm.clone();
        self.pool_window_end_input = self.download_pool_config.window_end_hhmm.clone();
        self.pool_max_retries_input = self.download_pool_config.max_retries.clamp(1, 20).to_string();
        self.pool_file_override_input = self
            .download_pool_config
            .pool_file_override
            .clone()
            .unwrap_or_default();
    }

    pub fn apply_pool_config_draft(&mut self) -> Result<(), String> {
        let val: u64 = self
            .pool_interval_value
            .trim()
            .parse()
            .map_err(|_| "任务间隔时长必须为非负整数".to_string())?;
        let mult = match self.pool_interval_unit {
            1 => 60u64,
            2 => 3600u64,
            _ => 1u64,
        };
        self.download_pool_config.interval_seconds = val.saturating_mul(mult);
        let max_active = self
            .pool_max_active_input
            .trim()
            .parse::<u8>()
            .map_err(|_| "最大并行数必须为 1～8".to_string())?
            .clamp(1, 8);
        self.download_pool_config.max_active = max_active;
        let max_retries = self
            .pool_max_retries_input
            .trim()
            .parse::<u8>()
            .map_err(|_| "最大重试次数必须为 1～20".to_string())?
            .clamp(1, 20);
        self.download_pool_config.max_retries = max_retries;
        let start = self.pool_window_start_input.trim().to_string();
        let end = self.pool_window_end_input.trim().to_string();
        if self.download_pool_config.window_enabled
            && (crate::pool::parse_hhmm_minutes(&start).is_none()
                || crate::pool::parse_hhmm_minutes(&end).is_none())
        {
            return Err("定时时间窗格式必须为 HH:MM（例如 02:00 / 07:00）".to_string());
        }
        self.download_pool_config.window_start_hhmm = start;
        self.download_pool_config.window_end_hhmm = end;
        let ov = self.pool_file_override_input.trim();
        self.download_pool_config.pool_file_override = if ov.is_empty() {
            None
        } else {
            Some(ov.to_string())
        };
        let paths = self.pool_paths();
        let _ = ensure_pool_files_exist(&paths);
        self.persist_state();
        self.refresh_pool_status_cache();
        self.pool_status_notice = Some("缓冲下载池配置已保存".to_string());
        Ok(())
    }

    pub fn open_pool_directory(&mut self) {
        let paths = self.pool_paths();
        if let Err(err) = ensure_pool_files_exist(&paths) {
            self.pool_status_notice = Some(format!("创建缓冲池目录失败: {}", err));
            return;
        }
        if let Err(err) = Self::spawn_os_open_path(&paths.pool_dir, true, false) {
            self.pool_status_notice = Some(format!("打开缓冲池目录失败: {}", err));
        } else {
            self.pool_status_notice = Some(format!("已打开缓冲池目录: {}", paths.pool_dir.display()));
        }
    }

    pub fn pool_add_entries(&mut self, items: Vec<PoolEntryMeta>) -> Result<PoolAddResult, String> {
        let paths = self.pool_paths();
        ensure_pool_files_exist(&paths)
            .map_err(|e| format!("初始化缓冲池文件失败: {}", e))?;
        let res = add_urls_to_pool(&paths.pool_file, &paths.meta_file, items)
            .map_err(|e| format!("写入缓冲池失败: {}", e))?;
        self.refresh_pool_status_cache();
        if res.added_count > 0 {
            self.push_log(
                LogLevel::Info,
                "pool",
                format!(
                    "已加入缓冲下载池 {} 条（跳过重复 {} 条，无效 {} 条，当前共 {} 条）",
                    res.added_count, res.skipped_duplicates, res.invalid_count, res.pool_size
                ),
            );
            if let Some(ref wake) = self.ipc_wake_cb {
                wake();
            }
        }
        Ok(res)
    }

    pub fn pool_add_bulk_text(&mut self, raw: &str, source: &str) -> Result<PoolAddResult, String> {
        let (items, invalid_pre) = parse_bulk_pool_text(raw, source);
        let mut res = self.pool_add_entries(items)?;
        res.invalid_count += invalid_pre;
        Ok(res)
    }

    pub fn pool_remove_url(&mut self, url: &str) -> Result<bool, String> {
        let paths = self.pool_paths();
        let removed = remove_url_from_pool(&paths.pool_file, &paths.meta_file, url)
            .map_err(|e| format!("移除缓冲池链接失败: {}", e))?;
        self.refresh_pool_status_cache();
        Ok(removed)
    }

    pub fn pool_clear(&mut self, include_failed: bool) -> Result<(), String> {
        let paths = self.pool_paths();
        clear_pool(&paths.pool_file, &paths.meta_file, &paths.failed_file, include_failed)
            .map_err(|e| format!("清空缓冲池失败: {}", e))?;
        self.refresh_pool_status_cache();
        self.push_log(LogLevel::Info, "pool", "缓冲下载池已清空");
        Ok(())
    }

    pub fn pool_requeue_failed(&mut self) -> Result<PoolAddResult, String> {
        let paths = self.pool_paths();
        let mut meta = load_pool_meta(&paths.meta_file);
        if meta.failed.is_empty() {
            return Ok(PoolAddResult {
                added_count: 0,
                skipped_duplicates: 0,
                invalid_count: 0,
                pool_size: read_pending_urls(&paths.pool_file).len(),
            });
        }
        let items: Vec<PoolEntryMeta> = meta
            .failed
            .drain(..)
            .map(|f| PoolEntryMeta {
                url: f.url,
                source: "requeue".to_string(),
                ..Default::default()
            })
            .collect();
        let _ = save_pool_meta(&paths.meta_file, &meta);
        if paths.failed_file.exists() {
            let _ = std::fs::remove_file(&paths.failed_file);
        }
        self.pool_add_entries(items)
    }

    pub fn pool_list_status(&mut self) -> serde_json::Value {
        let paths = self.pool_paths();
        let urls = read_pending_urls(&paths.pool_file);
        let meta = load_pool_meta(&paths.meta_file);
        let now_ms = now_epoch_ms();
        let cooldown = cooldown_remaining_secs(&self.download_pool_config, &meta, now_ms);
        let in_window = is_within_window(&self.download_pool_config, current_local_minutes());

        let mut active_count = 0usize;
        let items: Vec<serde_json::Value> = urls
            .iter()
            .map(|u| {
                let em = meta.entries.get(u);
                let active_tid = em.and_then(|e| e.active_task_id.clone());
                let task_state = active_tid
                    .as_deref()
                    .and_then(|tid| self.coordinator.tasks.get(tid))
                    .map(|t| t.state);
                let is_active = matches!(
                    task_state,
                    Some(
                        TaskState::Queued
                            | TaskState::Resolving
                            | TaskState::Running
                            | TaskState::Finishing
                            | TaskState::Pausing
                            | TaskState::Cancelling
                    )
                );
                if is_active {
                    active_count += 1;
                }
                let pool_state = if is_active {
                    "downloading"
                } else if !in_window && self.download_pool_config.window_enabled {
                    "waiting_window"
                } else if cooldown > 0 {
                    "cooldown"
                } else {
                    "waiting"
                };
                serde_json::json!({
                    "url": u,
                    "source": em.map(|e| e.source.as_str()).unwrap_or("file"),
                    "filename": em.and_then(|e| e.filename.clone()),
                    "out_dir": em.and_then(|e| e.out_dir.clone()),
                    "retry_count": em.map(|e| e.retry_count).unwrap_or(0),
                    "last_error": em.and_then(|e| e.last_error.clone()),
                    "active_task_id": if is_active { active_tid } else { None },
                    "pool_state": pool_state,
                })
            })
            .collect();

        let status = serde_json::json!({
            "pool_file": paths.pool_file.to_string_lossy(),
            "pool_dir": paths.pool_dir.to_string_lossy(),
            "failed_file": paths.failed_file.to_string_lossy(),
            "config": self.download_pool_config,
            "pending_count": items.len(),
            "active_count": active_count,
            "failed_count": meta.failed.len(),
            "cooldown_remaining_secs": cooldown,
            "in_window": in_window,
            "last_dispatch_epoch_ms": meta.last_dispatch_epoch_ms,
            "last_completed_epoch_ms": meta.last_completed_epoch_ms,
            "items": items,
            "failed": meta.failed,
        });
        self.pool_cached_pending_count = urls.len();
        self.pool_cached_failed_count = meta.failed.len();
        self.pool_cached_status = Some(status.clone());
        status
    }

    pub fn refresh_pool_status_cache(&mut self) {
        let _ = self.pool_list_status();
    }

    fn start_task_from_pool_entry(&mut self, entry: &PoolEntryMeta) -> Result<String, String> {
        let raw_url = canonicalize_media_page_url(&entry.url);
        if raw_url.to_ascii_lowercase().starts_with("hf://")
            || mdm_tools::is_huggingface_url(&raw_url)
        {
            let target = mdm_tools::parse_hf_target(&raw_url, &self.hf_endpoint)
                .ok_or_else(|| format!("无效的 Hugging Face 链接: {}", raw_url))?;
            let dir_ref = entry
                .out_dir
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| Some(self.effective_download_dir()));
            let hint = entry
                .filename
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| target.repo_id.replace('/', "__"));
            let source = SourceSpec::HuggingFace {
                repo_id: target.repo_id,
                repo_type: target.repo_type.as_str().to_string(),
                revision: target.revision,
                endpoint: target.endpoint,
                include_globs: Vec::new(),
                exclude_globs: Vec::new(),
            };
            let output = OutputPolicy {
                directory_policy: DirectoryPolicy::UserSelected,
                file_name_hint: hint,
                directory_ref: dir_ref,
                queue_id: Some("pool".to_string()),
                collision: CollisionPolicy::Overwrite,
            };
            let caller = Self::ui_caller();
            let req_id = format!("pool-hf-{}", Uuid::new_v4());
            let resp = self.coordinator.add_task(
                &caller,
                &req_id,
                &format!("pool-hf:{}", req_id),
                &source,
                output,
                None,
                self.network_mode.clone(),
                None,
            );
            if let Some(err) = resp.error {
                return Err(format!("{:?}: {}", err.code, err.message));
            }
            let tid = resp.task_id.unwrap_or_default();
            let rev = self.coordinator.tasks.get(&tid).map(|t| t.revision).unwrap_or(1);
            let ctrl = self.coordinator.control_task(
                &caller,
                &format!("pool-start-{}", Uuid::new_v4()),
                &tid,
                rev,
                ControlOp::Resume,
                now_epoch_ms(),
            );
            if let Some(err) = ctrl.error {
                return Err(format!("{:?}: {}", err.code, err.message));
            }
            self.queue_running = true;
            self.start_task_worker(&tid);
            self.persist_task_upsert(&tid);
            return Ok(tid);
        }

        let parsed = url::Url::parse(&raw_url)
            .map_err(|_| format!("无效的下载链接: {}", raw_url))?;
        let identity = extract_youtube_identity(&raw_url);
        let douyin_id = extract_douyin_video_id(&raw_url);
        let has_explicit_quality =
            entry.max_height.is_some() || entry.format_id.is_some() || entry.audio_only;
        let prelim = select_download_engine(&raw_url, None, DownloadEngineMode::Auto);
        let media_intent = if identity.is_some() || has_explicit_quality || prelim == "ytdlp" {
            Some(build_media_intent_from_selection(
                entry.max_height,
                entry.format_id.as_deref(),
                entry.audio_only,
            ))
        } else {
            None
        };
        let routed_engine =
            select_download_engine(&raw_url, media_intent.as_ref(), DownloadEngineMode::Auto);
        let is_media_site = identity.is_some() || douyin_id.is_some() || routed_engine == "ytdlp";
        let file_name = entry
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if parsed.scheme().eq_ignore_ascii_case("magnet") {
                    return "magnet_download.torrent".to_string();
                }
                if let Some((_, media_id)) = &identity {
                    return format!("youtube_{}.mp4", safe_file_stem(media_id));
                }
                if let Some(dy_id) = &douyin_id {
                    return format!("douyin_{}.mp4", safe_file_stem(dy_id));
                }
                let last_segment = parsed
                    .path_segments()
                    .and_then(|s| s.last().map(str::to_string))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "download.bin".to_string());
                let stem = safe_file_stem(&last_segment);
                if stem.contains('.') {
                    stem
                } else if is_media_site {
                    format!("{}.mp4", stem)
                } else {
                    format!("{}.bin", stem)
                }
            });
        sanitize_file_name(&file_name).map_err(|e| format!("{:?}: {}", e.code, e.message))?;

        let source = if routed_engine == "bittorrent" {
            SourceSpec::BitTorrent {
                source: raw_url.clone(),
                seed_ratio_limit: Some(0.0),
                max_upload_bps: Some(0),
            }
        } else if matches!(routed_engine, "native_http" | "native_ftp") {
            SourceSpec::DirectHttp {
                url: raw_url.clone(),
                page_url: None,
                method: "GET".to_string(),
                replayability: Replayability::KnownReplayable,
                replayability_evidence_ref: Some("download_pool".to_string()),
            }
        } else {
            SourceSpec::PageUrl {
                url: raw_url.clone(),
                page_url: Some(raw_url.clone()),
                platform_media_id: identity.map(|(_, id)| id),
            }
        };
        let dir_ref = entry
            .out_dir
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| Some(self.effective_download_dir()));
        let output = OutputPolicy {
            directory_policy: DirectoryPolicy::UserSelected,
            file_name_hint: file_name.clone(),
            directory_ref: dir_ref,
            queue_id: Some("pool".to_string()),
            collision: CollisionPolicy::Rename,
        };
        let caller = Self::ui_caller();
        let req_id = format!("pool-add-{}", Uuid::new_v4());
        let resp = self.coordinator.add_task(
            &caller,
            &req_id,
            &format!("pool-add:{}", req_id),
            &source,
            output,
            None,
            self.network_mode.clone(),
            media_intent,
        );
        if let Some(err) = resp.error {
            return Err(format!("{:?}: {}", err.code, err.message));
        }
        let tid = resp.task_id.unwrap_or_default();
        if let Some(rec) = self.coordinator.tasks.get_mut(&tid) {
            rec.referer = entry.referer.clone();
            rec.category = entry
                .category
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    infer_category_with_rules(
                        &file_name,
                        is_media_site && !entry.audio_only,
                        &self.category_rules,
                    )
                });
        }
        let rev = self.coordinator.tasks.get(&tid).map(|t| t.revision).unwrap_or(1);
        let ctrl = self.coordinator.control_task(
            &caller,
            &format!("pool-start-{}", Uuid::new_v4()),
            &tid,
            rev,
            ControlOp::Resume,
            now_epoch_ms(),
        );
        if let Some(err) = ctrl.error {
            return Err(format!("{:?}: {}", err.code, err.message));
        }
        self.queue_running = true;
        self.start_task_worker(&tid);
        self.persist_task_upsert(&tid);
        Ok(tid)
    }

    pub fn dispatch_pool_entries(&mut self, max_count: usize, force: bool) -> Vec<(String, String)> {
        let mut dispatched = Vec::new();
        let paths = self.pool_paths();
        let urls = read_pending_urls(&paths.pool_file);
        if urls.is_empty() {
            self.pool_cached_pending_count = 0;
            return dispatched;
        }
        let mut meta = load_pool_meta(&paths.meta_file);
        let mut meta_dirty = false;
        let mut active_count = 0usize;

        for u in &urls {
            let Some(em) = meta.entries.get_mut(u) else {
                continue;
            };
            let Some(tid) = em.active_task_id.clone() else {
                continue;
            };
            match self.coordinator.tasks.get(&tid).map(|t| t.state) {
                Some(TaskState::Completed) => {
                    let _ = remove_url_from_pool(&paths.pool_file, &paths.meta_file, u);
                    meta = load_pool_meta(&paths.meta_file);
                    meta_dirty = false;
                }
                Some(
                    TaskState::Queued
                    | TaskState::Resolving
                    | TaskState::Running
                    | TaskState::Finishing
                    | TaskState::Pausing
                    | TaskState::Cancelling,
                ) => {
                    active_count += 1;
                }
                _ => {
                    em.active_task_id = None;
                    meta_dirty = true;
                }
            }
        }
        if meta_dirty {
            let _ = save_pool_meta(&paths.meta_file, &meta);
        }

        let urls = read_pending_urls(&paths.pool_file);
        if urls.is_empty() {
            self.refresh_pool_status_cache();
            return dispatched;
        }

        let cfg = self.download_pool_config.clone();
        if !force {
            if !cfg.enabled {
                return dispatched;
            }
            if !is_within_window(&cfg, current_local_minutes()) {
                return dispatched;
            }
            if cooldown_remaining_secs(&cfg, &meta, now_epoch_ms()) > 0 {
                return dispatched;
            }
            if active_count >= cfg.max_active.max(1) as usize {
                return dispatched;
            }
        }

        let budget = if force {
            max_count.max(1)
        } else {
            max_count.min((cfg.max_active.max(1) as usize).saturating_sub(active_count))
        };
        if budget == 0 {
            return dispatched;
        }

        for u in urls {
            if dispatched.len() >= budget {
                break;
            }
            let entry = meta.entries.get(&u).cloned().unwrap_or_else(|| PoolEntryMeta {
                url: u.clone(),
                source: "file".to_string(),
                added_at_utc: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            });
            if let Some(ref tid) = entry.active_task_id {
                if self.coordinator.tasks.get(tid).is_some_and(|t| {
                    matches!(
                        t.state,
                        TaskState::Queued
                            | TaskState::Resolving
                            | TaskState::Running
                            | TaskState::Finishing
                            | TaskState::Pausing
                            | TaskState::Cancelling
                    )
                }) {
                    continue;
                }
            }
            match self.start_task_from_pool_entry(&entry) {
                Ok(tid) => {
                    let mut updated = entry.clone();
                    updated.active_task_id = Some(tid.clone());
                    meta.entries.insert(u.clone(), updated);
                    meta.last_dispatch_epoch_ms = now_epoch_ms();
                    let _ = save_pool_meta(&paths.meta_file, &meta);
                    self.push_log(
                        LogLevel::Info,
                        &tid,
                        format!(
                            "缓冲下载池已放行任务: {}（间隔 {} 秒，完成后自动移除链接）",
                            LogRedactor::redact_url(&u),
                            cfg.interval_seconds
                        ),
                    );
                    dispatched.push((u, tid));
                }
                Err(err) => {
                    let mut updated = entry.clone();
                    updated.retry_count = updated.retry_count.saturating_add(1);
                    updated.last_error = Some(err.clone());
                    updated.active_task_id = None;
                    if updated.retry_count >= cfg.max_retries.max(1) {
                        meta.entries.remove(&u);
                        meta.failed.push(PoolFailedEntry {
                            url: u.clone(),
                            failed_at_utc: chrono::Utc::now().to_rfc3339(),
                            retry_count: updated.retry_count,
                            last_error: err.clone(),
                        });
                        let _ = record_failed_to_file(&paths.failed_file, &u, updated.retry_count, &err);
                        let _ = save_pool_meta(&paths.meta_file, &meta);
                        let _ = remove_url_from_pool(&paths.pool_file, &paths.meta_file, &u);
                    } else {
                        meta.entries.insert(u.clone(), updated);
                        meta.last_dispatch_epoch_ms = now_epoch_ms();
                        let _ = save_pool_meta(&paths.meta_file, &meta);
                    }
                    self.push_log(LogLevel::Error, "pool", format!("缓冲池放行失败: {}", err));
                }
            }
        }
        self.refresh_pool_status_cache();
        dispatched
    }

    pub fn tick_download_pool(&mut self) {
        let now = Instant::now();
        if let Some(prev) = self.pool_last_tick_at
            && now.duration_since(prev) < Duration::from_secs(1)
        {
            return;
        }
        self.pool_last_tick_at = Some(now);
        if !self.download_pool_config.enabled {
            return;
        }
        let _ = self.dispatch_pool_entries(1, false);
    }

    pub fn next_download_pool_wakeup(&self) -> Option<Duration> {
        if !self.download_pool_config.enabled {
            return None;
        }
        let paths = self.pool_paths();
        if !paths.pool_file.exists() {
            return Some(Duration::from_secs(10));
        }
        let urls = read_pending_urls(&paths.pool_file);
        if urls.is_empty() {
            return Some(Duration::from_secs(10));
        }
        if !is_within_window(&self.download_pool_config, current_local_minutes()) {
            return Some(Duration::from_secs(30));
        }
        let meta = load_pool_meta(&paths.meta_file);
        let rem = cooldown_remaining_secs(&self.download_pool_config, &meta, now_epoch_ms());
        if rem > 0 {
            Some(Duration::from_secs(rem.clamp(1, 30)))
        } else {
            Some(Duration::from_secs(1))
        }
    }

    fn find_pool_url_for_task(&self, task_id: &str) -> Option<(PoolPaths, crate::pool::PoolMetaFile, String)> {
        let paths = self.pool_paths();
        if !paths.meta_file.exists() {
            return None;
        }
        let meta = load_pool_meta(&paths.meta_file);
        let url = meta
            .entries
            .iter()
            .find(|(_, em)| em.active_task_id.as_deref() == Some(task_id))
            .map(|(u, _)| u.clone())?;
        Some((paths, meta, url))
    }

    pub fn on_pool_task_completed(&mut self, task_id: &str) {
        let Some((paths, mut meta, url)) = self.find_pool_url_for_task(task_id) else {
            return;
        };
        meta.last_completed_epoch_ms = now_epoch_ms();
        let _ = save_pool_meta(&paths.meta_file, &meta);
        if let Err(err) = remove_url_from_pool(&paths.pool_file, &paths.meta_file, &url) {
            self.push_log(
                LogLevel::Error,
                task_id,
                format!("下载已完成，但自动清理缓冲池链接失败: {}", err),
            );
        } else {
            self.push_log(
                LogLevel::Info,
                task_id,
                format!(
                    "缓冲池链接已完成并自动清理: {}",
                    LogRedactor::redact_url(&url)
                ),
            );
        }
        self.refresh_pool_status_cache();
    }

    pub fn on_pool_task_cancelled(&mut self, task_id: &str) {
        let Some((paths, mut meta, url)) = self.find_pool_url_for_task(task_id) else {
            return;
        };
        if let Some(em) = meta.entries.get_mut(&url) {
            em.active_task_id = None;
            let _ = save_pool_meta(&paths.meta_file, &meta);
        }
        self.refresh_pool_status_cache();
    }

    pub fn on_pool_task_failed(&mut self, task_id: &str, reason: &str) {
        let Some((paths, mut meta, url)) = self.find_pool_url_for_task(task_id) else {
            return;
        };
        meta.last_completed_epoch_ms = now_epoch_ms();
        let max_retries = self.download_pool_config.max_retries.max(1);
        let mut moved_to_failed = false;
        let mut retries = 0u8;
        if let Some(em) = meta.entries.get_mut(&url) {
            em.active_task_id = None;
            em.retry_count = em.retry_count.saturating_add(1);
            em.last_error = Some(reason.to_string());
            retries = em.retry_count;
            if em.retry_count >= max_retries {
                moved_to_failed = true;
            }
        }
        if moved_to_failed {
            meta.entries.remove(&url);
            meta.failed.push(PoolFailedEntry {
                url: url.clone(),
                failed_at_utc: chrono::Utc::now().to_rfc3339(),
                retry_count: retries,
                last_error: reason.to_string(),
            });
            let _ = save_pool_meta(&paths.meta_file, &meta);
            let _ = record_failed_to_file(&paths.failed_file, &url, retries, reason);
            let _ = remove_url_from_pool(&paths.pool_file, &paths.meta_file, &url);
            self.push_log(
                LogLevel::Error,
                task_id,
                format!("缓冲池链接已达重试上限 ({})，移入 failed_urls.txt", max_retries),
            );
        } else {
            let _ = save_pool_meta(&paths.meta_file, &meta);
        }
        self.refresh_pool_status_cache();
    }

    pub fn apply_completion_action_draft(&mut self) {
        self.completion_action.notify_desktop = self.options_notify_desktop;
        self.completion_action.open_folder_on_complete = self.options_open_folder_on_complete;
        self.completion_action.shutdown_on_queue_complete =
            self.options_shutdown_on_queue_complete;
        let secs = self
            .options_shutdown_countdown_secs
            .trim()
            .parse::<u32>()
            .unwrap_or(60)
            .max(30);
        self.completion_action.shutdown_countdown_seconds = secs;
    }

    pub fn trigger_zip_preview(&mut self, url: String) {
        let trimmed = url.trim().to_string();
        if trimmed.is_empty() {
            self.zip_preview_error = Some("请输入远程 ZIP 文件 URL".to_string());
            return;
        }
        self.zip_preview_url_input = trimmed.clone();
        self.zip_preview_in_flight = true;
        self.zip_preview_error = None;
        self.zip_extract_status = None;
        self.zip_preview_rx = Some(self.worker.spawn_zip_preview(
            trimmed,
            self.network_mode.clone(),
            self.proxy_url.clone(),
            15_000,
        ));
    }

    pub fn trigger_zip_extract(&mut self, entry_name: String) {
        let url = self.zip_preview_url_input.trim().to_string();
        if url.is_empty() {
            self.zip_extract_status = Some((false, "请先预览远程 ZIP URL".to_string()));
            return;
        }
        let out_dir = PathBuf::from(self.effective_download_dir());
        self.zip_extract_in_flight = true;
        self.zip_extract_status = Some((true, format!("正在仅拉取条目 {} ...", entry_name)));
        self.zip_extract_rx = Some(self.worker.spawn_zip_extract(
            url,
            entry_name,
            out_dir,
            self.network_mode.clone(),
            self.proxy_url.clone(),
            30_000,
        ));
    }

    pub fn tick_shutdown_countdown(&mut self) -> bool {
        if !self.shutdown_countdown.active {
            return false;
        }
        let now = Instant::now();
        let should_step = self
            .last_countdown_tick
            .map(|prev| now.duration_since(prev) >= std::time::Duration::from_secs(1))
            .unwrap_or(true);
        if !should_step {
            return false;
        }
        self.last_countdown_tick = Some(now);
        if self.shutdown_countdown.tick_second() {
            match trigger_os_shutdown_if_allowed() {
                Ok(true) => {
                    self.push_log(LogLevel::Info, "scheduler", "倒计时结束，已执行系统关机");
                }
                Ok(false) => {
                    self.push_log(
                        LogLevel::Info,
                        "scheduler",
                        "倒计时结束（RUSHDROP_DISABLE_SYSTEM_SHUTDOWN 已阻断真实关机）",
                    );
                }
                Err(err) => {
                    self.push_log(LogLevel::Error, "scheduler", err);
                }
            }
            return true;
        }
        false
    }

    pub fn cancel_shutdown_countdown(&mut self) {
        self.shutdown_countdown.cancel();
        self.last_countdown_tick = None;
        self.status_message = "已取消队列完成自动关机倒计时".to_string();
    }

    pub fn record_grabber_summary(&mut self, summary: GrabberRunSummary) {
        self.grabber_history.push(summary);
        if self.grabber_history.len() > 20 {
            let drain = self.grabber_history.len() - 20;
            self.grabber_history.drain(0..drain);
        }
        self.persist_state();
    }

    pub fn trigger_site_grab_from_wizard(&mut self) {
        let start_url = self.grabber_url_input.trim().to_string();
        if let Err(err) = mdm_engine::validate_grabber_url(&start_url, self.grabber_allow_lan) {
            self.grabber_error = Some(format!("{:?}: {}", err.code, err.message));
            return;
        }
        let out_dir = PathBuf::from(if self.grabber_out_dir_input.trim().is_empty() {
            self.effective_download_dir()
        } else {
            self.grabber_out_dir_input.trim().to_string()
        });
        let max_pages = self
            .grabber_max_pages
            .trim()
            .parse::<usize>()
            .unwrap_or(100)
            .clamp(1, 500);
        let allowed_extensions = normalize_extension_list(&self.grabber_extensions_input);
        let project_id = format!("grab-{}", self.grabber_history.len() + 1);
        let req = GrabberRequest {
            project_id,
            start_url,
            output_dir: out_dir,
            same_site_only: self.grabber_same_site,
            max_depth: self.grabber_max_depth.min(5),
            max_pages,
            max_total_bytes: mdm_engine::MAX_GRABBER_TOTAL_BYTES,
            allowed_extensions,
            allow_explicit_lan: self.grabber_allow_lan,
            rewrite_offline_links: self.grabber_rewrite_offline,
            network_mode: self.network_mode.clone(),
            proxy_url: self.proxy_url.clone(),
            timeout_ms: 15_000,
        };
        self.grabber_in_flight = true;
        self.grabber_error = None;
        self.grabber_rx = Some(self.worker.spawn_site_grab(req));
    }

    pub fn add_sync_subscription(
        &mut self,
        raw_url: &str,
        target_path: &str,
        interval_minutes: u32,
    ) -> Result<SyncSubscription, String> {
        let trimmed_url = raw_url.trim();
        let parsed = url::Url::parse(trimmed_url).map_err(|_| "URL 格式无效".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("仅支持 http/https 周期同步地址".to_string());
        }
        let trimmed_target = target_path.trim();
        if trimmed_target.is_empty() {
            return Err("目标保存路径不能为空".to_string());
        }
        let mut idx = self.sync_subscriptions.len() + 1;
        let sync_id = loop {
            let candidate = format!("sync-{}", idx);
            if !self.sync_subscriptions.contains_key(&candidate) {
                break candidate;
            }
            idx += 1;
        };
        let sub = SyncSubscription {
            sync_id: sync_id.clone(),
            url: trimmed_url.to_string(),
            target_path: trimmed_target.to_string(),
            interval_minutes: interval_minutes.clamp(1, 10_080),
            enabled: true,
            last_validator: None,
            last_sha256: None,
            last_run_utc: None,
            last_outcome: None,
        };
        self.sync_subscriptions.insert(sync_id, sub.clone());
        self.persist_state();
        Ok(sub)
    }

    pub fn apply_sync_outcome(&mut self, outcome: &PeriodicSyncOutcome) {
        if let Some(sub) = self.sync_subscriptions.get_mut(&outcome.sync_id) {
            sub.last_run_utc = Some(chrono::Utc::now().to_rfc3339());
            sub.last_outcome = Some(format!("{:?}", outcome.action));
            if matches!(
                outcome.action,
                PeriodicSyncAction::InitialDownloaded | PeriodicSyncAction::UpdatedWithBackup
            ) {
                if outcome.new_validator.is_some() {
                    sub.last_validator = outcome.new_validator.clone();
                }
                if outcome.new_sha256.is_some() {
                    sub.last_sha256 = outcome.new_sha256.clone();
                }
            }
        }
        self.persist_state();
    }

    pub fn trigger_sync_run(&mut self, sync_id: String) {
        let Some(sub) = self.sync_subscriptions.get(&sync_id).cloned() else {
            self.sync_status = Some((false, format!("未找到同步订阅: {}", sync_id)));
            return;
        };
        self.sync_in_flight = true;
        self.sync_status = Some((true, format!("正在执行同步 {} ...", sync_id)));
        let req = PeriodicSyncRequest {
            sync_id: sub.sync_id,
            url: sub.url,
            target_path: PathBuf::from(&sub.target_path),
            last_validator: sub.last_validator,
            last_sha256: sub.last_sha256,
            network_mode: self.network_mode.clone(),
            proxy_url: self.proxy_url.clone(),
            timeout_ms: 15_000,
        };
        self.sync_rx = Some(self.worker.spawn_periodic_sync(req));
    }

    pub fn apply_category_rules_draft(&mut self) {
        let mut updated = BTreeMap::new();
        for &cat in &EDITABLE_CATEGORIES {
            let raw = self
                .options_category_rules
                .get(cat)
                .map(String::as_str)
                .unwrap_or("");
            updated.insert(cat.to_string(), normalize_extension_list(raw));
        }
        self.category_rules = normalize_category_rules(&updated);
    }

    pub fn reset_category_rules_draft_to_default(&mut self) {
        let defaults = default_category_rules();
        for &cat in &EDITABLE_CATEGORIES {
            let list = defaults.get(cat).map(Vec::as_slice).unwrap_or(&[]);
            self.options_category_rules
                .insert(cat.to_string(), format_extension_list(list));
        }
    }

    pub fn trigger_proxy_connectivity_test(
        &mut self,
        mode: String,
        proxy_url: Option<String>,
        target_url: String,
    ) {
        self.proxy_test_in_flight = true;
        self.proxy_test_status = Some((true, "正在测试连通性...".to_string()));
        let cleaned_proxy = proxy_url
            .map(|p| p.trim().to_string())
            .filter(|s| !s.is_empty());
        let cleaned_target = if target_url.trim().is_empty() {
            mdm_engine::DEFAULT_CONNECTIVITY_TEST_URL.to_string()
        } else {
            target_url.trim().to_string()
        };
        self.proxy_test_rx = Some(self.worker.spawn_network_test(
            mode,
            cleaned_proxy,
            cleaned_target,
            5000,
        ));
    }

    /// Ensures `dir` exists on disk, creating missing parent directories when needed.
    /// Returns `Ok(true)` if newly created, `Ok(false)` if already present.
    pub fn ensure_download_dir_exists(dir: &str) -> Result<bool, String> {
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let path = PathBuf::from(trimmed);
        if path.is_dir() {
            return Ok(false);
        }
        if path.exists() && !path.is_dir() {
            return Err(format!("路径已存在但不是文件夹: {}", path.display()));
        }
        std::fs::create_dir_all(&path)
            .map_err(|e| format!("无法创建下载目录 {}: {}", path.display(), e))?;
        Ok(true)
    }

    pub fn apply_options(
        &mut self,
        default_download_dir: Option<String>,
        default_max_connections: u8,
        global_rate_limit_bps: u64,
        network_mode: String,
        proxy_url: Option<String>,
        close_to_tray: bool,
        use_system_cjk_font: bool,
        launch_at_startup: bool,
    ) {
        self.dialog_error = None;
        let normalized_dir = default_download_dir.and_then(|d| {
            let trimmed = d.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        let mut created_dir = false;
        if let Some(ref dir) = normalized_dir
            && self.state_store.is_some()
        {
            match Self::ensure_download_dir_exists(dir) {
                Ok(created) => created_dir = created,
                Err(err) => {
                    self.log_store.append_daemon("error", "options", &err);
                    self.dialog_error = Some(err.clone());
                    self.status_message = err;
                    return;
                }
            }
        }
        self.default_download_dir = normalized_dir;
        let cap = if self.enable_high_concurrency_cap { 32 } else { 16 };
        self.default_max_connections = default_max_connections.clamp(1, cap);
        self.worker.set_global_rate_limit(global_rate_limit_bps);
        self.network_mode = match network_mode.trim() {
            "direct" | "manual" | "system" => network_mode.trim().to_string(),
            "proxy" => "manual".to_string(),
            _ => "system".to_string(),
        };
        self.proxy_url = proxy_url.and_then(|p| {
            let trimmed = p.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(mdm_engine::normalize_proxy_url_for_remote_dns(trimmed))
            }
        });
        self.close_to_tray = close_to_tray;
        self.use_system_cjk_font = use_system_cjk_font;
        let startup_changed = self.launch_at_startup != launch_at_startup;
        self.launch_at_startup = launch_at_startup;
        let mut startup_err: Option<String> = None;
        if self.state_store.is_some() && startup_changed {
            if let Err(err) = crate::autostart::apply_os_autostart(launch_at_startup) {
                self.log_store.append_daemon("error", "autostart", &err);
                startup_err = Some(err);
            }
        }
        self.sync_options_draft();
        self.persist_state();
        if let Some(err) = startup_err {
            self.status_message = format!("部分设置已保存，但开机自启配置失败: {}", err);
        } else {
            self.status_message = format!(
                "设置已保存{}：连接数={}, 全局限速={}, 模式={}, 生僻字回退={}, 开机自启={}",
                if created_dir { "（已自动创建目录）" } else { "" },
                self.default_max_connections,
                if global_rate_limit_bps == 0 {
                    "不限".to_string()
                } else {
                    crate::theme::format_speed(global_rate_limit_bps)
                },
                self.network_mode,
                if self.use_system_cjk_font { "开" } else { "关" },
                if self.launch_at_startup { "开" } else { "关" }
            );
        }
    }

    pub fn set_ytdlp_cookies_file(&mut self, raw: Option<String>) {
        self.ytdlp_cookies_file = raw.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        self.options_ytdlp_cookies_file = self.ytdlp_cookies_file.clone().unwrap_or_default();
        self.worker.clear_format_probe_cache();
        self.persist_state();
    }

    pub fn set_ytdlp_cookies_from_browser(&mut self, raw: Option<String>) -> Result<(), String> {
        let cleaned = raw.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("none")
                || trimmed.eq_ignore_ascii_case("clear")
            {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        let validated = match cleaned {
            None => None,
            Some(ref val) => match mdm_tools::validate_cookies_browser(val) {
                Some(b) => Some(b.to_string()),
                None => {
                    return Err(format!(
                        "不支持的浏览器 '{}'; 允许: chrome, edge, firefox, brave, chromium, opera, vivaldi, safari",
                        val
                    ));
                }
            },
        };
        self.ytdlp_cookies_from_browser = validated;
        self.options_ytdlp_cookies_from_browser =
            self.ytdlp_cookies_from_browser.clone().unwrap_or_default();
        self.worker.clear_format_probe_cache();
        self.persist_state();
        Ok(())
    }

    pub fn synced_cookies_path(&self) -> Option<std::path::PathBuf> {
        self.state_store
            .as_ref()
            .map(|store| store.root_dir().join("synced_cookies.txt"))
    }

    pub fn clear_synced_cookies(&mut self) -> Result<(), String> {
        if let Some(path) = self.synced_cookies_path() {
            if path.exists() {
                std::fs::remove_file(&path)
                    .map_err(|e| format!("删除已同步 Cookies 文件失败: {}", e))?;
            }
            if self
                .ytdlp_cookies_file
                .as_deref()
                .is_some_and(|cur| std::path::Path::new(cur) == path.as_path())
            {
                self.ytdlp_cookies_file = None;
                self.options_ytdlp_cookies_file.clear();
            }
        }
        self.worker.clear_format_probe_cache();
        self.persist_state();
        Ok(())
    }

    pub fn attach_system_tray(&mut self, wake_cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        if self.tray_handle.is_some() {
            return;
        }
        match crate::tray::SystemTrayHandle::start(wake_cb) {
            Ok((handle, rx)) => {
                self.log_store
                    .append_daemon("info", "tray", handle.status_note());
                self.tray_handle = Some(handle);
                self.tray_rx = Some(rx);
            }
            Err(err) => {
                self.log_store.append_daemon("error", "tray", &err);
            }
        }
    }

    pub fn drain_tray_events(&mut self) -> Vec<crate::tray::TrayEvent> {
        let Some(ref rx) = self.tray_rx else {
            return Vec::new();
        };
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        events
    }

    pub fn open_selected_task_file(&mut self, reveal: bool) {
        let Some(task_id) = self.selected_task_ids.first().cloned() else {
            self.status_message = "请先选择一个任务".to_string();
            return;
        };
        let Some(task) = self.coordinator.tasks.get(&task_id) else {
            return;
        };
        let artifact = task.owned_artifact_paths.last().map(PathBuf::from);
        let fallback_dir = task.output.directory_ref.as_deref().map(PathBuf::from);

        let target = if let Some(ref file_path) = artifact {
            if file_path.exists() {
                Some((file_path.clone(), true))
            } else if reveal {
                fallback_dir.filter(|d| d.exists()).map(|d| (d, false))
            } else {
                None
            }
        } else if reveal {
            fallback_dir.filter(|d| d.exists()).map(|d| (d, false))
        } else {
            None
        };

        let Some((path, is_file)) = target else {
            self.status_message = "目标文件或目录不存在（可能尚未下载完成或已被移动）".to_string();
            return;
        };

        if let Err(err) = Self::spawn_os_open_path(&path, reveal, is_file) {
            self.status_message = format!("打开失败: {}", err);
        }
    }

    pub(crate) fn spawn_os_open_path(
        path: &std::path::Path,
        reveal: bool,
        is_file: bool,
    ) -> std::io::Result<std::process::Child> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            if reveal && is_file {
                std::process::Command::new("explorer")
                    .raw_arg(crate::autostart::format_windows_explorer_select_arg(path))
                    .spawn()
            } else if reveal || !is_file {
                std::process::Command::new("explorer")
                    .arg(crate::autostart::normalize_windows_shell_path(path))
                    .spawn()
            } else {
                std::process::Command::new("cmd")
                    .args(["/C", "start", ""])
                    .arg(crate::autostart::normalize_windows_shell_path(path))
                    .creation_flags(0x0800_0000)
                    .spawn()
            }
        }
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("open");
            if reveal && is_file {
                cmd.arg("-R");
            }
            cmd.arg(path).spawn()
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let open_path = if reveal && is_file {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            std::process::Command::new("xdg-open").arg(open_path).spawn()
        }
    }

    pub fn apply_action(&mut self, action: AppAction) {
        match action {
            AppAction::OpenAddUrl => {
                self.dialog_error = None;
                self.open_dialog = Some(UiDialog::AddUrl);
                self.status_message = "已打开“添加地址”窗口".to_string();
            }
            AppAction::PrepareAddUrl(url) => {
                if !self.prepare_add_url(&url) {
                    self.open_dialog = Some(UiDialog::AddUrl);
                }
            }
            AppAction::OpenDownloadInfo => self.open_download_info_for_selected(),
            AppAction::StartQueue => self.set_queue_running(true),
            AppAction::StopQueue => self.set_queue_running(false),
            AppAction::ResumeSelected => self.control_selected(ControlOp::Resume, "恢复"),
            AppAction::StopSelected => self.control_selected(ControlOp::Pause, "停止"),
            AppAction::RemoveSelected => self.control_selected(ControlOp::RemoveRecord, "移除记录"),
            AppAction::DeleteSelectedFiles => {
                self.status_message = "删除文件需要显式二次确认；此入口不直接删除文件".to_string();
            }
            AppAction::OpenSelectedFile => self.open_selected_task_file(false),
            AppAction::RevealSelectedFile => self.open_selected_task_file(true),
            AppAction::OpenOptions => {
                self.sync_options_draft();
                self.open_dialog = Some(UiDialog::Options);
                self.status_message = "已打开“选项”窗口".to_string();
            }
            AppAction::OpenScheduler => {
                self.open_dialog = Some(UiDialog::QueueScheduler);
                self.status_message = "已打开“计划任务/队列”窗口".to_string();
            }
            AppAction::OpenGrabber => {
                self.open_dialog = Some(UiDialog::SiteGrabber);
                self.status_message = "已打开“站点抓取”窗口".to_string();
            }
            AppAction::OpenZipPreview => {
                self.zip_preview_error = None;
                self.open_dialog = Some(UiDialog::ZipPreview);
                self.status_message = "已打开“远程 ZIP 预览”窗口".to_string();
            }
            AppAction::OpenBrowserIntegration => {
                self.open_dialog = Some(UiDialog::BrowserIntegration);
                self.status_message = "已打开“浏览器集成”向导窗口".to_string();
            }
            AppAction::OpenDownloadPool => {
                self.sync_pool_draft_from_config();
                self.refresh_pool_status_cache();
                self.pool_status_notice = None;
                self.open_dialog = Some(UiDialog::DownloadPool);
                self.status_message = "已打开“缓冲下载池”窗口".to_string();
            }
            AppAction::OpenLanDrop => {
                self.lan_drop_copy_notice = None;
                self.open_dialog = Some(UiDialog::LanDrop);
                self.status_message = "已打开“手机局域网投递”窗口".to_string();
            }
            AppAction::OpenTaskLog => {
                self.open_dialog = Some(UiDialog::TaskLog);
                self.status_message = format!("已打开任务日志，共 {} 行", self.log_lines.len());
            }
            AppAction::ClearLog => {
                self.log_lines.clear();
                self.status_message = "任务日志已清空".to_string();
            }
            AppAction::OpenAbout => {
                self.open_dialog = Some(UiDialog::About);
                self.status_message = "已打开“关于”窗口".to_string();
            }
            AppAction::CloseDialog => {
                self.open_dialog = None;
                self.dialog_error = None;
            }
            AppAction::SelectCategory(category) => {
                self.selected_category = category.clone();
                self.status_message = format!("当前分类: {}", category);
            }
        }
    }

    pub fn ensure_lan_drop_token(&mut self) -> String {
        if self.lan_drop_token.trim().is_empty() {
            self.lan_drop_token = crate::lan_drop::generate_lan_drop_token();
        }
        self.lan_drop_token.clone()
    }

    pub fn apply_lan_drop_state(
        &mut self,
        enabled: bool,
        port: u16,
        bind_host: Option<&str>,
    ) -> Result<(), String> {
        self.lan_drop_server = None;
        self.lan_drop_rx = None;
        self.lan_drop_status_error = None;

        if !enabled {
            self.lan_drop_enabled = false;
            self.persist_state();
            self.log_store
                .append_daemon("info", "lan_drop", "LAN Web Drop disabled");
            self.status_message = "手机局域网投递已关闭".to_string();
            return Ok(());
        }

        let target_port = if port == 0 {
            match bind_host {
                Some("127.0.0.1") | Some("::1") => 0,
                _ => crate::lan_drop::DEFAULT_LAN_DROP_PORT,
            }
        } else {
            port
        };
        let token = self.ensure_lan_drop_token();
        let host = bind_host.unwrap_or("0.0.0.0");
        match crate::lan_drop::LanDropServer::start(
            host,
            target_port,
            token,
            self.lan_drop_nas_mode,
            self.ipc_wake_cb.clone(),
        ) {
            Ok((server, rx)) => {
                let bound_port = server.port();
                self.lan_drop_server = Some(server);
                self.lan_drop_rx = Some(rx);
                self.lan_drop_enabled = true;
                self.lan_drop_port = if port == 0 { bound_port } else { port };
                self.lan_drop_port_input = self.lan_drop_port.to_string();
                self.persist_state();
                let msg = format!(
                    "LAN Web Drop listening on {}:{}",
                    host, bound_port
                );
                self.log_store.append_daemon("info", "lan_drop", &msg);
                self.status_message = format!("手机局域网投递已开启 (端口 {})", bound_port);
                Ok(())
            }
            Err(err) => {
                let msg = format!("启动局域网投递服务失败 ({}:{}): {}", host, target_port, err);
                self.lan_drop_enabled = false;
                self.lan_drop_status_error = Some(msg.clone());
                self.persist_state();
                self.log_store.append_daemon("error", "lan_drop", &msg);
                Err(msg)
            }
        }
    }

    pub fn rotate_lan_drop_token(&mut self) -> Result<String, String> {
        let new_token = crate::lan_drop::generate_lan_drop_token();
        self.lan_drop_token = new_token.clone();
        self.lan_drop_copy_notice = None;
        if let Some(ref srv) = self.lan_drop_server {
            let bind_host = srv.actual_addr().ip().to_string();
            let port = srv.port();
            self.apply_lan_drop_state(true, port, Some(&bind_host))?;
        } else {
            self.persist_state();
        }
        self.log_store
            .append_daemon("info", "lan_drop", "LAN Web Drop access token rotated");
        Ok(new_token)
    }

    pub fn lan_drop_url(&self, include_token: bool) -> String {
        let host = self
            .lan_drop_server
            .as_ref()
            .map(|s| {
                let ip = s.actual_addr().ip();
                if ip.is_unspecified() {
                    crate::lan_drop::detect_lan_ipv4()
                } else {
                    ip.to_string()
                }
            })
            .unwrap_or_else(crate::lan_drop::detect_lan_ipv4);
        let port = self
            .lan_drop_server
            .as_ref()
            .map(|s| s.port())
            .unwrap_or(self.lan_drop_port);
        if include_token && !self.lan_drop_token.trim().is_empty() {
            format!("http://{}:{}/?token={}", host, port, self.lan_drop_token)
        } else {
            format!("http://{}:{}/", host, port)
        }
    }

    pub fn lan_drop_status_json(&self, include_token: bool) -> serde_json::Value {
        let running = self.lan_drop_server.is_some();
        let port = self
            .lan_drop_server
            .as_ref()
            .map(|s| s.port())
            .unwrap_or(self.lan_drop_port);
        let mut obj = serde_json::json!({
            "enabled": self.lan_drop_enabled,
            "running": running,
            "nas_mode": self.lan_drop_nas_mode,
            "port": port,
            "url": self.lan_drop_url(include_token),
            "token_configured": !self.lan_drop_token.trim().is_empty(),
            "error": self.lan_drop_status_error,
        });
        if include_token
            && !self.lan_drop_token.trim().is_empty()
            && let Some(map) = obj.as_object_mut()
        {
            map.insert(
                "token".to_string(),
                serde_json::Value::String(self.lan_drop_token.clone()),
            );
        }
        obj
    }
}
