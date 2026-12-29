//! `rushdrop-cli`: full 1:1 command-line controller for RushDrop core service & GUI.
//! Standard exit codes:
//! 0 = Ok, 2 = Invalid Arguments, 3 = Service Unreachable,
//! 4 = Permission/Context Error, 5 = State/Revision Conflict, 10 = Execution Failed.

use clap::{Args, CommandFactory, Parser, Subcommand};
use mdm_ipc::{
    ControlIpcClient, ControlIpcSession, ErrorCode, IpcClientError, IpcResponse,
    default_data_directory, default_log_directory, resolve_sibling_daemon_binary,
    spawn_detached_daemon,
};
pub use mdm_ipc::quote_windows_arg;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub fn map_error_to_exit_code(code: ErrorCode) -> i32 {
    match code {
        ErrorCode::InvalidRequest | ErrorCode::UnsupportedVersion | ErrorCode::TooLarge => 2,
        ErrorCode::PermissionDenied
        | ErrorCode::ContextExpired
        | ErrorCode::AuthRequired
        | ErrorCode::AuthRejected => 4,
        ErrorCode::InvalidState
        | ErrorCode::IdempotencyConflict
        | ErrorCode::RevisionConflict
        | ErrorCode::LeaseExpired
        | ErrorCode::AlreadyCommitted => 5,
        _ => 10,
    }
}

/// Generates platform-specific Native Messaging host manifest JSON (`com.rushdrop.bridge.json`).
pub fn generate_native_host_manifest(
    host_exe_abs_path: &str,
    allowed_extension_ids: &[String],
) -> serde_json::Value {
    mdm_ipc::autostart::generate_chromium_native_host_manifest(
        host_exe_abs_path,
        allowed_extension_ids,
    )
}

/// Generates a Firefox Native Messaging host manifest (`allowed_extensions`).
pub fn generate_firefox_native_host_manifest(
    host_exe_abs_path: &str,
    allowed_extensions: &[String],
) -> serde_json::Value {
    mdm_ipc::autostart::generate_firefox_native_host_manifest(host_exe_abs_path, allowed_extensions)
}

#[derive(Debug, Parser)]
#[command(
    name = "rushdrop-cli",
    version,
    about = "RushDrop Download Manager CLI (1:1 control for GUI, headless daemon, and AI agents)"
)]
pub struct Cli {
    /// Emit compact machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    /// Suppress informational output
    #[arg(long, global = true)]
    pub quiet: bool,

    /// Override data directory (default: RUSHDROP_DATA_DIR or <exe_dir>/data)
    #[arg(long, global = true)]
    pub data_dir: Option<PathBuf>,

    /// Override log directory (default: RUSHDROP_LOG_DIR or <exe_dir>/logs)
    #[arg(long, global = true)]
    pub log_dir: Option<PathBuf>,

    /// IPC request timeout in milliseconds
    #[arg(long, global = true, default_value_t = 5000)]
    pub timeout_ms: u64,

    /// Do not auto-start headless daemon if no running instance is found
    #[arg(long, global = true)]
    pub no_autostart: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Manage download tasks
    Task(TaskCmd),
    /// Inspect media URL routing and metadata
    Media(MediaCmd),
    /// Batch URL ingestion and redacted import/export
    Batch(BatchCmd),
    /// Queue status and batch start/stop
    Queue(QueueCmd),
    /// Read and update persisted configuration
    Config(ConfigCmd),
    /// Read and update global bandwidth limits
    Limit(LimitCmd),
    /// Read and update network/proxy mode
    Network(NetworkCmd),
    /// Inspect or inspect-extract remote ZIP/ZIP64 archives over HTTP Range
    Zip(ZipCmd),
    /// Manage post-completion actions and shutdown countdown
    Completion(CompletionCmd),
    /// Crawl static HTML websites via Site Grabber
    Grabber(GrabberCmd),
    /// Manage periodic synchronization subscriptions
    Sync(SyncCmd),
    /// Inspect or download Hugging Face model/dataset/space repositories
    Hf(HfCmd),
    /// Control and inspect live GUI state
    Ui(UiCmd),
    /// Query redacted site-dialogue logs and run retention cleanup
    Logs(LogsCmd),
    /// Inspect or stop the background core daemon
    Daemon(DaemonCmd),
    /// Run health and component lock diagnostics
    Doctor(DoctorArgs),
    /// Manage the optional token-protected LAN Web Drop server for phones/tablets
    LanDrop(LanDropCmd),
    /// Manage the default-OFF, secret-protected aria2 JSON-RPC compatibility server
    Aria2(Aria2Cmd),
    /// Manage the plain-text download buffer pool with spaced scheduling and AI auto-pooling
    Pool(PoolCmd),
    /// Generate Chrome/Edge Native Messaging host manifest
    RegisterHost(RegisterHostArgs),
}

#[derive(Debug, Args)]
pub struct TaskCmd {
    #[command(subcommand)]
    pub action: TaskSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum TaskSubcmd {
    /// Add a new HTTP/HTTPS/FTP/FTPS or video URL download task
    Add {
        url: String,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        connections: Option<u8>,
        #[arg(long, value_parser = ["auto", "native", "ftp", "ytdlp"])]
        engine: Option<String>,
        #[arg(long)]
        max_height: Option<u32>,
        #[arg(long)]
        format_id: Option<String>,
        #[arg(long)]
        audio_only: bool,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        queued: bool,
        #[arg(long)]
        pool: bool,
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 300)]
        timeout_sec: u64,
    },
    /// List tasks with optional filters
    List {
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long, default_value_t = 200)]
        limit: u64,
    },
    /// Show detailed task status and artifact paths
    Show { task_id: String },
    /// Pause one task or all active tasks
    Pause {
        task_id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Resume one task or all paused/queued/failed tasks
    Resume {
        task_id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Retry a failed/paused task
    Retry { task_id: String },
    /// Cancel a task
    Cancel { task_id: String },
    /// Edit task filename, output directory, or queue
    Edit {
        task_id: String,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        queue: Option<String>,
    },
    /// Remove task record without deleting downloaded disk files
    Remove { task_id: String },
    /// Remove task record AND delete owned disk files (requires --confirm-delete-files)
    DeleteFiles {
        task_id: String,
        #[arg(long)]
        confirm_delete_files: bool,
    },
    /// Wait until a task reaches Completed, Failed, or Cancelled
    Wait {
        task_id: String,
        #[arg(long, default_value_t = 300)]
        timeout_sec: u64,
    },
    /// Open completed artifact with system default application
    Open { task_id: String },
    /// Reveal completed artifact in OS file manager
    Reveal { task_id: String },
}

#[derive(Debug, Args)]
pub struct MediaCmd {
    #[command(subcommand)]
    pub action: MediaSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum MediaSubcmd {
    /// Inspect URL routing and suggested media metadata
    Inspect { url: String },
    /// Probe available video resolutions and audio-only streams via yt-dlp
    Formats {
        url: String,
        #[arg(long)]
        referer: Option<String>,
    },
}

#[derive(Debug, Args)]
pub struct BatchCmd {
    #[command(subcommand)]
    pub action: BatchSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum BatchSubcmd {
    /// Add multiple URLs from a text file (one URL per line)
    Add {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        start_now: bool,
    },
    /// Export redacted task bundle to a JSON file
    Export {
        #[arg(long)]
        out: PathBuf,
    },
    /// Import task bundle from a JSON file (queued, not auto-started)
    Import {
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Debug, Args)]
pub struct QueueCmd {
    #[command(subcommand)]
    pub action: QueueSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum QueueSubcmd {
    /// Show queue status and task count
    List,
    /// Start all queued tasks
    Start,
    /// Pause all running tasks
    Stop,
}

#[derive(Debug, Args)]
pub struct ConfigCmd {
    #[command(subcommand)]
    pub action: ConfigSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum ConfigSubcmd {
    /// Get one or all configuration values
    Get { key: Option<String> },
    /// Update a configuration value
    Set { key: String, value: String },
}

#[derive(Debug, Args)]
pub struct LimitCmd {
    #[command(subcommand)]
    pub action: LimitSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum LimitSubcmd {
    /// Get current global speed limit (bytes/sec)
    Get,
    /// Set global speed limit in bytes/sec (0 = unlimited)
    Set {
        #[arg(long)]
        global_bps: u64,
    },
}

#[derive(Debug, Args)]
pub struct NetworkCmd {
    #[command(subcommand)]
    pub action: NetworkSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum NetworkSubcmd {
    /// Get current network/proxy mode
    Get,
    /// Set network mode (system|manual|direct) and optional proxy URL
    Set {
        #[arg(long, value_parser = ["system", "manual", "direct"])]
        mode: String,
        #[arg(long)]
        proxy: Option<String>,
    },
    /// Probe HTTP/proxy connectivity against a target URL
    Test {
        #[arg(long)]
        url: Option<String>,
        #[arg(long, value_parser = ["system", "manual", "direct"])]
        mode: Option<String>,
        #[arg(long)]
        proxy: Option<String>,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
    },
}

#[derive(Debug, Args)]
pub struct ZipCmd {
    #[command(subcommand)]
    pub action: ZipSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum ZipSubcmd {
    /// Preview entries of a remote HTTP/HTTPS ZIP archive via tail Range without full download
    Preview {
        url: String,
        #[arg(long, value_parser = ["system", "manual", "direct"])]
        mode: Option<String>,
        #[arg(long)]
        proxy: Option<String>,
        #[arg(long, default_value_t = 15_000)]
        timeout_ms: u64,
    },
    /// Extract a single file from a remote HTTP/HTTPS ZIP archive via Range
    Extract {
        url: String,
        #[arg(long)]
        entry: String,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long, value_parser = ["system", "manual", "direct"])]
        mode: Option<String>,
        #[arg(long)]
        proxy: Option<String>,
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,
    },
}

#[derive(Debug, Args)]
pub struct CompletionCmd {
    #[command(subcommand)]
    pub action: CompletionSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum CompletionSubcmd {
    /// Get current post-completion actions and shutdown countdown state
    Get,
    /// Update post-completion action settings
    Set {
        #[arg(long)]
        notify_desktop: Option<bool>,
        #[arg(long)]
        open_folder: Option<bool>,
        #[arg(long)]
        shutdown_on_complete: Option<bool>,
        #[arg(long)]
        shutdown_countdown: Option<u32>,
    },
    /// Cancel an active auto-shutdown countdown immediately
    CancelShutdown,
}

#[derive(Debug, Args)]
pub struct GrabberCmd {
    #[command(subcommand)]
    pub action: GrabberSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum GrabberSubcmd {
    /// Run static HTML site grabber crawl (does not execute page JavaScript)
    Run {
        url: String,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 2)]
        depth: u8,
        #[arg(long, default_value_t = 100)]
        max_pages: usize,
        #[arg(long)]
        extensions: Option<String>,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        same_site: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        rewrite_offline: bool,
        #[arg(long)]
        allow_lan: bool,
        #[arg(long, value_parser = ["system", "manual", "direct"])]
        mode: Option<String>,
        #[arg(long)]
        proxy: Option<String>,
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,
    },
    /// Show recent site grabber run summaries
    History,
}

#[derive(Debug, Args)]
pub struct SyncCmd {
    #[command(subcommand)]
    pub action: SyncSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum SyncSubcmd {
    /// Register a periodic file sync subscription
    Add {
        url: String,
        #[arg(long)]
        target: PathBuf,
        #[arg(long, default_value_t = 60)]
        interval_min: u32,
    },
    /// List registered periodic sync subscriptions
    List,
    /// Run a periodic sync check/update cycle immediately
    Run {
        sync_id: String,
        #[arg(long, value_parser = ["system", "manual", "direct"])]
        mode: Option<String>,
        #[arg(long)]
        proxy: Option<String>,
        #[arg(long, default_value_t = 15_000)]
        timeout_ms: u64,
    },
    /// Remove a periodic sync subscription (preserves local file)
    Remove { sync_id: String },
}

#[derive(Debug, Args)]
pub struct HfCmd {
    #[command(subcommand)]
    pub action: HfSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum HfSubcmd {
    /// List and filter files in a Hugging Face repository via Tree API
    Inspect {
        repo_or_url: String,
        #[arg(long, value_parser = ["model", "dataset", "space"])]
        repo_type: Option<String>,
        #[arg(long, default_value = "main")]
        rev: String,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        include: Vec<String>,
        #[arg(long)]
        exclude: Vec<String>,
    },
    /// Queue and download a Hugging Face repository as a single task with sub-files
    Add {
        repo_or_url: String,
        #[arg(long, value_parser = ["model", "dataset", "space"])]
        repo_type: Option<String>,
        #[arg(long, default_value = "main")]
        rev: String,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        include: Vec<String>,
        #[arg(long)]
        exclude: Vec<String>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        connections: Option<u8>,
        #[arg(long)]
        queued: bool,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 600)]
        timeout_sec: u64,
    },
    /// Manage Hugging Face access token stored outside state/logs
    Token(HfTokenCmd),
}

#[derive(Debug, Args)]
pub struct HfTokenCmd {
    #[command(subcommand)]
    pub action: HfTokenSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum HfTokenSubcmd {
    /// Store Hugging Face token (prefer --token-stdin to avoid shell history)
    Set {
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        token_stdin: bool,
    },
    /// Remove stored Hugging Face token
    Clear,
    /// Show whether a Hugging Face token is configured (never prints token)
    Status,
}

#[derive(Debug, Args)]
pub struct UiCmd {
    #[command(subcommand)]
    pub action: UiSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum UiSubcmd {
    /// Inspect live GUI selection and open dialog state
    Status,
    /// Switch active category filter in GUI
    SelectCategory { category: String },
    /// Open a GUI dialog (add|info|options|scheduler|grabber|zip|browser|log|about)
    OpenDialog { dialog: String },
    /// Bring RushDrop to front and pop up the Download Info confirmation dialog for a URL
    PromptDownload {
        url: String,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        max_height: Option<u32>,
        #[arg(long)]
        format_id: Option<String>,
        #[arg(long)]
        audio_only: bool,
        #[arg(long)]
        referer: Option<String>,
    },
    /// Close any currently open GUI dialog
    CloseDialog,
    /// Show and restore the GUI main window from tray
    Show,
    /// Hide the GUI main window to system tray
    Hide,
}

#[derive(Debug, Args)]
pub struct LogsCmd {
    #[command(subcommand)]
    pub action: LogsSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum LogsSubcmd {
    /// List indexed site-dialogue runs
    List {
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        failed_only: bool,
        #[arg(long, default_value_t = 50)]
        limit: u64,
    },
    /// Show the last N JSONL site-dialogue events for a task
    Tail {
        task_id: String,
        #[arg(long, default_value_t = 50)]
        lines: u64,
    },
    /// Print absolute paths for log root, site-dialogue dir, and optional task log
    Path {
        #[arg(long)]
        task: Option<String>,
    },
    /// Trigger log retention cleanup (14d / 200 MiB cap)
    Cleanup,
}

#[derive(Debug, Args)]
pub struct DaemonCmd {
    #[command(subcommand)]
    pub action: DaemonSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum DaemonSubcmd {
    /// Show core service PID and status
    Status,
    /// Gracefully stop the background core daemon
    Stop,
}

#[derive(Debug, Args)]
pub struct LanDropCmd {
    #[command(subcommand)]
    pub action: LanDropSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum LanDropSubcmd {
    /// Inspect LAN Web Drop status (token redacted unless --show-token)
    Status {
        #[arg(long)]
        show_token: bool,
    },
    /// Enable LAN Web Drop HTTP server
    Enable {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        bind_host: Option<String>,
    },
    /// Disable LAN Web Drop HTTP server
    Disable,
    /// Rotate LAN Web Drop access token (immediately invalidates old QR/links)
    RotateToken,
}

#[derive(Debug, Args)]
pub struct Aria2Cmd {
    #[command(subcommand)]
    pub action: Aria2Subcmd,
}

#[derive(Debug, Subcommand)]
pub enum Aria2Subcmd {
    /// Show aria2 JSON-RPC server status (never prints secret)
    Status,
    /// Enable aria2 JSON-RPC compatibility server on 127.0.0.1:<port>
    Enable {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        allow_origin: Vec<String>,
    },
    /// Disable aria2 JSON-RPC compatibility server
    Disable,
    /// Rotate aria2 RPC secret and hot-reload server
    RotateSecret,
}

#[derive(Debug, Args)]
pub struct PoolCmd {
    #[command(subcommand)]
    pub action: PoolSubcmd,
}

#[derive(Debug, Subcommand)]
pub enum PoolSubcmd {
    /// Add one or more URLs (or a text file) into the download buffer pool
    Add {
        urls: Vec<String>,
        #[arg(long)]
        text_file: Option<PathBuf>,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        referer: Option<String>,
    },
    /// Inspect pending URLs, cooldown, schedule config, and failed records
    List,
    /// Remove a single URL from the download buffer pool
    Remove { url: String },
    /// Clear pending URLs from the download buffer pool
    Clear {
        #[arg(long)]
        include_failed: bool,
    },
    /// Configure download buffer pool scheduling, cooldown interval, and AI auto-pool
    Config {
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        ai_auto_pool: Option<bool>,
        #[arg(long)]
        interval_seconds: Option<u64>,
        #[arg(long)]
        max_active: Option<u8>,
        #[arg(long)]
        window_enabled: Option<bool>,
        #[arg(long)]
        window_start: Option<String>,
        #[arg(long)]
        window_end: Option<String>,
        #[arg(long)]
        max_retries: Option<u8>,
        #[arg(long)]
        pool_file: Option<String>,
    },
    /// Immediately dispatch pending URL(s) from the buffer pool bypassing cooldown/window
    Trigger {
        #[arg(long, default_value_t = 1)]
        max_count: u8,
    },
    /// Re-queue failed URLs back into pending_urls.txt
    RequeueFailed,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Verify component binaries against COMPONENT_LOCK.json SHA-256 digests
    #[arg(long)]
    pub verify_components: bool,
}

#[derive(Debug, Args)]
pub struct RegisterHostArgs {
    /// Path to rushdrop-nmhost binary (defaults to sibling rushdrop-nmhost executable)
    #[arg(long)]
    pub exe: Option<String>,
    /// Chrome/Edge extension ID allowed to connect via Native Messaging
    #[arg(long, default_value = mdm_ipc::autostart::OFFICIAL_CHROME_EXTENSION_ID)]
    pub extension_id: String,
    /// Additional comma-separated store/custom extension IDs (Chromium 32-char or Firefox user@domain)
    #[arg(long, default_value = "")]
    pub extra_extension_id: String,
    /// Write com.rushdrop.bridge.json manifest file to this path
    #[arg(long)]
    pub manifest_out: Option<PathBuf>,
    /// Target browser registry hives or manifest paths when installing/uninstalling
    #[arg(long, default_value = "all", value_parser = ["all", "chrome", "edge", "chromium", "firefox"])]
    pub browser: String,
    /// Write manifest and register native host (Windows HKCU or macOS/Linux per-browser JSON paths)
    #[arg(long)]
    pub install: bool,
    /// Remove native host registration and manifest files
    #[arg(long)]
    pub uninstall: bool,
}

/// Exposes the complete `clap::Command` tree for documentation drift verification tests.
pub fn build_cli_command() -> clap::Command {
    Cli::command()
}

pub fn run_cli_from_env() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let (code, output) = run_cli_from_args(&args);
    if !output.is_empty() {
        if code == 0 {
            println!("{}", output);
        } else {
            eprintln!("{}", output);
        }
    }
    code
}

pub fn run_cli_from_args(args: &[String]) -> (i32, String) {
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(err) => {
            use clap::error::ErrorKind;
            let code = match err.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
                _ => 2,
            };
            return (code, err.to_string().trim_end().to_string());
        }
    };

    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_directory);
    let log_dir = cli.log_dir.clone().unwrap_or_else(default_log_directory);

    if let Commands::RegisterHost(ref host_args) = cli.command {
        return handle_register_host(host_args, &data_dir, cli.quiet, cli.json);
    }

    let (code, val) = dispatch_command(&cli, &data_dir, &log_dir);
    let rendered = if cli.quiet && code == 0 {
        String::new()
    } else if cli.json {
        serde_json::to_string(&val).unwrap_or_default()
    } else {
        serde_json::to_string_pretty(&val).unwrap_or_default()
    };
    (code, rendered)
}

fn resolve_default_nmhost_exe() -> String {
    let bin_name = if cfg!(windows) {
        "rushdrop-nmhost.exe"
    } else {
        "rushdrop-nmhost"
    };
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join(bin_name);
        if sibling.exists() {
            return sibling.to_string_lossy().to_string();
        }
    }
    bin_name.to_string()
}

fn handle_register_host(
    host_args: &RegisterHostArgs,
    data_dir: &Path,
    quiet: bool,
    json: bool,
) -> (i32, String) {
    use mdm_ipc::autostart::{
        CHROME_NMH_SUBKEY, CHROMIUM_NMH_SUBKEY, EDGE_NMH_SUBKEY, FIREFOX_NMH_SUBKEY, TargetOs,
        native_host_manifest_paths, set_native_host_registry_at,
    };

    let manifest_path = host_args
        .manifest_out
        .clone()
        .unwrap_or_else(|| data_dir.join("com.rushdrop.bridge.json"));

    let win_targets: Vec<(&str, &str)> = match host_args.browser.as_str() {
        "chrome" => vec![("chrome", CHROME_NMH_SUBKEY)],
        "edge" => vec![("edge", EDGE_NMH_SUBKEY)],
        "chromium" => vec![("chromium", CHROMIUM_NMH_SUBKEY)],
        "firefox" => vec![("firefox", FIREFOX_NMH_SUBKEY)],
        _ => vec![
            ("chrome", CHROME_NMH_SUBKEY),
            ("edge", EDGE_NMH_SUBKEY),
            ("chromium", CHROMIUM_NMH_SUBKEY),
            ("firefox", FIREFOX_NMH_SUBKEY),
        ],
    };

    let target_os = TargetOs::current();

    if host_args.uninstall {
        let mut results = serde_json::Map::new();
        let mut removed_paths = Vec::new();
        if target_os == TargetOs::Windows {
            for (name, subkey) in &win_targets {
                if let Err(err) = set_native_host_registry_at(subkey, None) {
                    let err_val = serde_json::json!({
                        "ok": false,
                        "exit_code": 10,
                        "error": { "code": "InternalError", "message": err }
                    });
                    return (10, serde_json::to_string(&err_val).unwrap_or_default());
                }
                results.insert((*name).to_string(), serde_json::Value::String("removed".to_string()));
            }
        } else if let Some(home) = std::env::var_os("RUSHDROP_NMH_BASE_DIR")
            .or_else(|| std::env::var_os("RUSTCATCH_NMH_BASE_DIR"))
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
        {
            let xdg = if std::env::var_os("RUSHDROP_NMH_BASE_DIR").is_some()
                || std::env::var_os("RUSTCATCH_NMH_BASE_DIR").is_some()
            {
                Some(home.join(".config"))
            } else {
                std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
            };
            for (name, path) in
                native_host_manifest_paths(target_os, host_args.browser.as_str(), &home, xdg.as_deref())
            {
                if path.exists() {
                    if let Err(err) = std::fs::remove_file(&path) {
                        let err_val = serde_json::json!({
                            "ok": false,
                            "exit_code": 10,
                            "error": { "code": "InternalError", "message": err.to_string() }
                        });
                        return (10, serde_json::to_string(&err_val).unwrap_or_default());
                    }
                    removed_paths.push(path);
                }
                results.insert(name.to_string(), serde_json::Value::String("removed".to_string()));
            }
        }
        let removed_file = if manifest_path.exists() {
            std::fs::remove_file(&manifest_path).is_ok()
        } else {
            false
        };
        let payload = serde_json::json!({
            "ok": true,
            "os": target_os.as_str(),
            "action": "uninstall",
            "manifest_path": manifest_path,
            "manifest_removed": removed_file,
            "removed_paths": removed_paths,
            "browsers": results,
        });
        let rendered = if quiet {
            String::new()
        } else if json {
            serde_json::to_string(&payload).unwrap_or_default()
        } else {
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        };
        return (0, rendered);
    }

    let exe_path = mdm_ipc::autostart::strip_windows_verbatim_prefix(&PathBuf::from(
        host_args
            .exe
            .clone()
            .unwrap_or_else(resolve_default_nmhost_exe),
    ))
    .to_string_lossy()
    .to_string();
    let mut combined_ids = vec![host_args.extension_id.trim().to_string()];
    if !host_args.extra_extension_id.trim().is_empty() {
        combined_ids.push(host_args.extra_extension_id.trim().to_string());
    }
    let (chromium_ids, firefox_ids) =
        mdm_ipc::autostart::partition_extension_ids(&combined_ids.join(","));
    let chromium_manifest = generate_native_host_manifest(&exe_path, &chromium_ids);
    let firefox_manifest = generate_firefox_native_host_manifest(&exe_path, &firefox_ids);
    let primary_manifest = if host_args.browser == "firefox" {
        firefox_manifest.clone()
    } else {
        chromium_manifest.clone()
    };
    let firefox_manifest_path = manifest_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(mdm_ipc::autostart::NMH_FIREFOX_MANIFEST_FILENAME);

    if host_args.manifest_out.is_some() || (host_args.install && target_os == TargetOs::Windows) {
        if let Some(parent) = manifest_path.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            let err_val = serde_json::json!({
                "ok": false,
                "exit_code": 10,
                "error": { "code": "InternalError", "message": err.to_string() }
            });
            return (10, serde_json::to_string(&err_val).unwrap_or_default());
        }
        let pretty = serde_json::to_string_pretty(&primary_manifest).unwrap_or_default();
        if let Err(err) = std::fs::write(&manifest_path, pretty) {
            let err_val = serde_json::json!({
                "ok": false,
                "exit_code": 10,
                "error": { "code": "InternalError", "message": err.to_string() }
            });
            return (10, serde_json::to_string(&err_val).unwrap_or_default());
        }
        if host_args.install
            && target_os == TargetOs::Windows
            && matches!(host_args.browser.as_str(), "all" | "firefox")
        {
            let ff_pretty = serde_json::to_string_pretty(&firefox_manifest).unwrap_or_default();
            if let Err(err) = std::fs::write(&firefox_manifest_path, ff_pretty) {
                let err_val = serde_json::json!({
                    "ok": false,
                    "exit_code": 10,
                    "error": { "code": "InternalError", "message": err.to_string() }
                });
                return (10, serde_json::to_string(&err_val).unwrap_or_default());
            }
        }
    }

    let payload = if host_args.install {
        if target_os == TargetOs::Windows {
            let abs_manifest = mdm_ipc::autostart::strip_windows_verbatim_prefix(
                &std::fs::canonicalize(&manifest_path).unwrap_or_else(|_| manifest_path.clone()),
            );
            let abs_ff_manifest = mdm_ipc::autostart::strip_windows_verbatim_prefix(
                &std::fs::canonicalize(&firefox_manifest_path)
                    .unwrap_or_else(|_| firefox_manifest_path.clone()),
            );
            let mut results = serde_json::Map::new();
            for (name, subkey) in &win_targets {
                let target_manifest = if *name == "firefox" {
                    &abs_ff_manifest
                } else {
                    &abs_manifest
                };
                if let Err(err) = set_native_host_registry_at(subkey, Some(target_manifest)) {
                    let err_val = serde_json::json!({
                        "ok": false,
                        "exit_code": 10,
                        "error": { "code": "InternalError", "message": err }
                    });
                    return (10, serde_json::to_string(&err_val).unwrap_or_default());
                }
                results.insert(
                    (*name).to_string(),
                    serde_json::Value::String("installed".to_string()),
                );
            }
            serde_json::json!({
                "ok": true,
                "os": target_os.as_str(),
                "action": "install",
                "manifest_path": abs_manifest,
                "firefox_manifest_path": abs_ff_manifest,
                "browsers": results,
                "manifest": primary_manifest,
            })
        } else {
            let Some(home) = std::env::var_os("RUSHDROP_NMH_BASE_DIR")
                .or_else(|| std::env::var_os("RUSTCATCH_NMH_BASE_DIR"))
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
            else {
                let err_val = serde_json::json!({
                    "ok": false,
                    "exit_code": 10,
                    "error": { "code": "InternalError", "message": "Missing HOME environment variable for Native Messaging Host install" }
                });
                return (10, serde_json::to_string(&err_val).unwrap_or_default());
            };
            let xdg = if std::env::var_os("RUSHDROP_NMH_BASE_DIR").is_some()
                || std::env::var_os("RUSTCATCH_NMH_BASE_DIR").is_some()
            {
                Some(home.join(".config"))
            } else {
                std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
            };
            let targets =
                native_host_manifest_paths(target_os, host_args.browser.as_str(), &home, xdg.as_deref());
            let mut results = serde_json::Map::new();
            let mut installed_paths = Vec::new();
            for (name, target_path) in targets {
                if let Some(parent) = target_path.parent()
                    && let Err(err) = std::fs::create_dir_all(parent)
                {
                    let err_val = serde_json::json!({
                        "ok": false,
                        "exit_code": 10,
                        "error": { "code": "InternalError", "message": err.to_string() }
                    });
                    return (10, serde_json::to_string(&err_val).unwrap_or_default());
                }
                let body = if name == "firefox" {
                    serde_json::to_string_pretty(&firefox_manifest).unwrap_or_default()
                } else {
                    serde_json::to_string_pretty(&chromium_manifest).unwrap_or_default()
                };
                if let Err(err) = std::fs::write(&target_path, body) {
                    let err_val = serde_json::json!({
                        "ok": false,
                        "exit_code": 10,
                        "error": { "code": "InternalError", "message": err.to_string() }
                    });
                    return (10, serde_json::to_string(&err_val).unwrap_or_default());
                }
                installed_paths.push(target_path);
                results.insert(
                    name.to_string(),
                    serde_json::Value::String("installed".to_string()),
                );
            }
            serde_json::json!({
                "ok": true,
                "os": target_os.as_str(),
                "action": "install",
                "installed_paths": installed_paths,
                "browsers": results,
                "manifest": primary_manifest,
            })
        }
    } else if host_args.manifest_out.is_some() {
        serde_json::json!({
            "ok": true,
            "os": target_os.as_str(),
            "action": "write_manifest",
            "manifest_path": manifest_path,
            "manifest": primary_manifest,
        })
    } else {
        primary_manifest
    };

    let rendered = if quiet {
        String::new()
    } else if json {
        serde_json::to_string(&payload).unwrap_or_default()
    } else {
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    };
    (0, rendered)
}

fn format_ipc_response(resp: IpcResponse) -> (i32, serde_json::Value) {
    if resp.ok {
        (0, resp.data.unwrap_or_else(|| serde_json::json!({"ok": true})))
    } else {
        let mut obj = serde_json::json!({
            "ok": false,
            "exit_code": resp.exit_code,
            "error": resp.error,
        });
        if let Some(details) = resp.data {
            obj["details"] = details;
        }
        (resp.exit_code, obj)
    }
}

fn ensure_service_and_send(
    data_dir: &Path,
    log_dir: &Path,
    command: &str,
    args: serde_json::Value,
    timeout_ms: u64,
    no_autostart: bool,
) -> (i32, serde_json::Value) {
    match ControlIpcClient::send_request(data_dir, command, args.clone(), timeout_ms) {
        Ok(resp) => return format_ipc_response(resp),
        Err(IpcClientError::ProtocolError(msg)) => {
            return (
                2,
                serde_json::json!({
                    "ok": false,
                    "exit_code": 2,
                    "error": { "code": "InvalidRequest", "message": msg }
                }),
            );
        }
        Err(IpcClientError::ServiceUnreachable(msg)) => {
            if no_autostart {
                return (
                    3,
                    serde_json::json!({
                        "ok": false,
                        "exit_code": 3,
                        "error": { "code": "ServiceUnreachable", "message": msg }
                    }),
                );
            }
        }
    }

    let daemon_bin = resolve_sibling_daemon_binary();
    if let Err(err) = spawn_detached_daemon(&daemon_bin, data_dir, log_dir, false) {
        return (
            3,
            serde_json::json!({
                "ok": false,
                "exit_code": 3,
                "error": {
                    "code": "ServiceUnreachable",
                    "message": format!("Failed to autostart headless daemon '{}': {}", daemon_bin.display(), err)
                }
            }),
        );
    }

    let deadline = Instant::now() + Duration::from_millis(3500);
    while Instant::now() < deadline {
        if ControlIpcClient::load_endpoint(data_dir).is_some() {
            if let Ok(resp) = ControlIpcClient::send_request(data_dir, command, args.clone(), timeout_ms) {
                return format_ipc_response(resp);
            }
        }
        thread::sleep(Duration::from_millis(40));
    }

    (
        3,
        serde_json::json!({
            "ok": false,
            "exit_code": 3,
            "error": {
                "code": "ServiceUnreachable",
                "message": "Timed out waiting for headless daemon IPC endpoint"
            }
        }),
    )
}

fn wait_for_task(
    data_dir: &Path,
    log_dir: &Path,
    task_id: &str,
    timeout_sec: u64,
    timeout_ms: u64,
    no_autostart: bool,
) -> (i32, serde_json::Value) {
    let deadline = Instant::now() + Duration::from_secs(timeout_sec.max(1));
    let mut session = ControlIpcSession::new();
    loop {
        let (code, val) = match session.send_with_autostart(
            data_dir,
            log_dir,
            "task.show",
            serde_json::json!({ "task_id": task_id }),
            timeout_ms,
            !no_autostart,
        ) {
            Ok(resp) => format_ipc_response(resp),
            Err(IpcClientError::ProtocolError(msg)) => (
                2,
                serde_json::json!({
                    "ok": false,
                    "exit_code": 2,
                    "error": { "code": "InvalidRequest", "message": msg }
                }),
            ),
            Err(IpcClientError::ServiceUnreachable(msg)) => (
                3,
                serde_json::json!({
                    "ok": false,
                    "exit_code": 3,
                    "error": { "code": "ServiceUnreachable", "message": msg }
                }),
            ),
        };
        if code != 0 {
            return (code, val);
        }
        let state = val
            .get("snapshot")
            .and_then(|s| s.get("state"))
            .and_then(|s| s.as_str())
            .unwrap_or("");
        if state == "Completed" {
            return (0, val);
        }
        if state == "Failed" || state == "Cancelled" {
            return (10, val);
        }
        if Instant::now() >= deadline {
            return (
                10,
                serde_json::json!({
                    "ok": false,
                    "exit_code": 10,
                    "error": {
                        "code": "InternalError",
                        "message": format!("Timed out waiting for task '{}' (last state={})", task_id, state)
                    },
                    "last_task": val,
                }),
            );
        }
        thread::sleep(Duration::from_millis(120));
    }
}

fn open_or_reveal_artifact(path: &Path, reveal: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if reveal {
            if path.is_dir() {
                Command::new("explorer")
                    .arg(mdm_ipc::autostart::normalize_windows_shell_path(path))
                    .spawn()?;
            } else {
                Command::new("explorer")
                    .raw_arg(mdm_ipc::autostart::format_windows_explorer_select_arg(path))
                    .spawn()?;
            }
        } else {
            Command::new("cmd")
                .args(["/C", "start", ""])
                .arg(mdm_ipc::autostart::normalize_windows_shell_path(path))
                .creation_flags(0x0800_0000)
                .spawn()?;
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        if reveal {
            cmd.arg("-R");
        }
        cmd.arg(path).spawn()?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if reveal {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        Command::new("xdg-open").arg(target).spawn()?;
        return Ok(());
    }
}

pub fn effective_remote_probe_ipc_timeout_ms(
    cli_timeout_ms: u64,
    probe_timeout_ms: u64,
    max_probe_ms: u64,
    headroom_ms: u64,
) -> u64 {
    cli_timeout_ms.max(
        probe_timeout_ms
            .clamp(100, max_probe_ms)
            .saturating_add(headroom_ms),
    )
}

pub fn effective_network_test_ipc_timeout_ms(cli_timeout_ms: u64, probe_timeout_ms: u64) -> u64 {
    effective_remote_probe_ipc_timeout_ms(cli_timeout_ms, probe_timeout_ms, 15_000, 3000)
}

fn dispatch_command(cli: &Cli, data_dir: &Path, log_dir: &Path) -> (i32, serde_json::Value) {
    let call = |cmd: &str, args: serde_json::Value| {
        ensure_service_and_send(data_dir, log_dir, cmd, args, cli.timeout_ms, cli.no_autostart)
    };

    match &cli.command {
        Commands::Task(task_cmd) => match &task_cmd.action {
            TaskSubcmd::Add {
                url,
                filename,
                out_dir,
                category,
                queue,
                connections,
                engine,
                max_height,
                format_id,
                audio_only,
                referer,
                queued,
                pool,
                idempotency_key,
                wait,
                timeout_sec,
            } => {
                let (code, val) = call(
                    "task.add",
                    serde_json::json!({
                        "url": url,
                        "filename": filename,
                        "out_dir": out_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                        "category": category,
                        "queue": queue,
                        "connections": connections,
                        "engine": engine,
                        "max_height": max_height,
                        "format_id": format_id,
                        "audio_only": audio_only,
                        "referer": referer,
                        "start_now": !queued,
                        "to_pool": pool,
                        "idempotency_key": idempotency_key,
                    }),
                );
                if code != 0 || !wait || *pool {
                    return (code, val);
                }
                let Some(task_id) = val.get("task_id").and_then(|v| v.as_str()) else {
                    return (10, val);
                };
                wait_for_task(
                    data_dir,
                    log_dir,
                    task_id,
                    *timeout_sec,
                    cli.timeout_ms,
                    cli.no_autostart,
                )
            }
            TaskSubcmd::List {
                category,
                state,
                queue,
                search,
                limit,
            } => call(
                "task.list",
                serde_json::json!({
                    "category": category,
                    "state": state,
                    "queue": queue,
                    "search": search,
                    "limit": limit,
                }),
            ),
            TaskSubcmd::Show { task_id } => call("task.show", serde_json::json!({ "task_id": task_id })),
            TaskSubcmd::Pause { task_id, all } => call(
                "task.pause",
                serde_json::json!({ "task_id": task_id, "all": all }),
            ),
            TaskSubcmd::Resume { task_id, all } => call(
                "task.resume",
                serde_json::json!({ "task_id": task_id, "all": all }),
            ),
            TaskSubcmd::Retry { task_id } => call("task.retry", serde_json::json!({ "task_id": task_id })),
            TaskSubcmd::Cancel { task_id } => call("task.cancel", serde_json::json!({ "task_id": task_id })),
            TaskSubcmd::Edit {
                task_id,
                filename,
                out_dir,
                queue,
            } => call(
                "task.edit",
                serde_json::json!({
                    "task_id": task_id,
                    "filename": filename,
                    "out_dir": out_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                    "queue": queue,
                }),
            ),
            TaskSubcmd::Remove { task_id } => {
                call("task.remove", serde_json::json!({ "task_id": task_id }))
            }
            TaskSubcmd::DeleteFiles {
                task_id,
                confirm_delete_files,
            } => call(
                "task.delete_files",
                serde_json::json!({
                    "task_id": task_id,
                    "confirm_delete_files": confirm_delete_files,
                }),
            ),
            TaskSubcmd::Wait {
                task_id,
                timeout_sec,
            } => wait_for_task(
                data_dir,
                log_dir,
                task_id,
                *timeout_sec,
                cli.timeout_ms,
                cli.no_autostart,
            ),
            TaskSubcmd::Open { task_id } | TaskSubcmd::Reveal { task_id } => {
                let reveal = matches!(task_cmd.action, TaskSubcmd::Reveal { .. });
                let (code, val) = call("task.show", serde_json::json!({ "task_id": task_id }));
                if code != 0 {
                    return (code, val);
                }
                let path_opt = val
                    .get("owned_artifact_paths")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|v| v.as_str());
                let Some(path_str) = path_opt else {
                    return (
                        10,
                        serde_json::json!({
                            "ok": false,
                            "exit_code": 10,
                            "error": { "code": "NotFound", "message": "Task has no completed artifact path yet" }
                        }),
                    );
                };
                let p = Path::new(path_str);
                if !p.exists() {
                    return (
                        10,
                        serde_json::json!({
                            "ok": false,
                            "exit_code": 10,
                            "error": { "code": "NotFound", "message": format!("Artifact missing on disk: {}", path_str) }
                        }),
                    );
                }
                match open_or_reveal_artifact(p, reveal) {
                    Ok(()) => (0, serde_json::json!({ "path": path_str, "revealed": reveal })),
                    Err(e) => (
                        10,
                        serde_json::json!({
                            "ok": false,
                            "exit_code": 10,
                            "error": { "code": "InternalError", "message": e.to_string() }
                        }),
                    ),
                }
            }
        },
        Commands::Media(m) => match &m.action {
            MediaSubcmd::Inspect { url } => call("media.inspect", serde_json::json!({ "url": url })),
            MediaSubcmd::Formats { url, referer } => ensure_service_and_send(
                data_dir,
                log_dir,
                "media.formats",
                serde_json::json!({ "url": url, "referer": referer }),
                cli.timeout_ms.max(30_000),
                cli.no_autostart,
            ),
        },
        Commands::Batch(b) => match &b.action {
            BatchSubcmd::Add {
                file,
                queue,
                start_now,
            } => {
                let Ok(content) = std::fs::read_to_string(file) else {
                    return (
                        2,
                        serde_json::json!({
                            "ok": false,
                            "exit_code": 2,
                            "error": { "code": "InvalidRequest", "message": format!("Failed to read batch file: {}", file.display()) }
                        }),
                    );
                };
                let urls: Vec<String> = content.lines().map(str::to_string).collect();
                call(
                    "batch.add",
                    serde_json::json!({
                        "urls": urls,
                        "queue": queue,
                        "start_now": start_now,
                    }),
                )
            }
            BatchSubcmd::Export { out } => {
                let (code, val) = call("batch.export", serde_json::json!({}));
                if code != 0 {
                    return (code, val);
                }
                let text = serde_json::to_string_pretty(&val).unwrap_or_default();
                if let Err(e) = std::fs::write(out, text) {
                    return (
                        10,
                        serde_json::json!({
                            "ok": false,
                            "exit_code": 10,
                            "error": { "code": "InternalError", "message": e.to_string() }
                        }),
                    );
                }
                (0, serde_json::json!({ "exported_to": out, "bundle": val }))
            }
            BatchSubcmd::Import { file } => {
                let Ok(content) = std::fs::read_to_string(file) else {
                    return (
                        2,
                        serde_json::json!({
                            "ok": false,
                            "exit_code": 2,
                            "error": { "code": "InvalidRequest", "message": format!("Failed to read import file: {}", file.display()) }
                        }),
                    );
                };
                let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) else {
                    return (
                        2,
                        serde_json::json!({
                            "ok": false,
                            "exit_code": 2,
                            "error": { "code": "InvalidRequest", "message": "Invalid JSON in import file" }
                        }),
                    );
                };
                let tasks = parsed
                    .get("tasks")
                    .cloned()
                    .unwrap_or(parsed);
                call("batch.import", serde_json::json!({ "tasks": tasks }))
            }
        },
        Commands::Queue(q) => match &q.action {
            QueueSubcmd::List => call("queue.list", serde_json::json!({})),
            QueueSubcmd::Start => call("queue.start", serde_json::json!({})),
            QueueSubcmd::Stop => call("queue.stop", serde_json::json!({})),
        },
        Commands::Config(c) => match &c.action {
            ConfigSubcmd::Get { key } => call("config.get", serde_json::json!({ "key": key })),
            ConfigSubcmd::Set { key, value } => call(
                "config.set",
                serde_json::json!({ "key": key, "value": value }),
            ),
        },
        Commands::Limit(l) => match &l.action {
            LimitSubcmd::Get => call("limit.get", serde_json::json!({})),
            LimitSubcmd::Set { global_bps } => {
                call("limit.set", serde_json::json!({ "global_bps": global_bps }))
            }
        },
        Commands::Network(n) => match &n.action {
            NetworkSubcmd::Get => call("network.get", serde_json::json!({})),
            NetworkSubcmd::Set { mode, proxy } => call(
                "network.set",
                serde_json::json!({ "mode": mode, "proxy": proxy }),
            ),
            NetworkSubcmd::Test {
                url,
                mode,
                proxy,
                timeout_ms,
            } => ensure_service_and_send(
                data_dir,
                log_dir,
                "network.test",
                serde_json::json!({
                    "url": url,
                    "mode": mode,
                    "proxy": proxy,
                    "timeout_ms": timeout_ms,
                }),
                effective_network_test_ipc_timeout_ms(cli.timeout_ms, *timeout_ms),
                cli.no_autostart,
            ),
        },
        Commands::Zip(z) => match &z.action {
            ZipSubcmd::Preview {
                url,
                mode,
                proxy,
                timeout_ms,
            } => ensure_service_and_send(
                data_dir,
                log_dir,
                "zip.preview",
                serde_json::json!({
                    "url": url,
                    "mode": mode,
                    "proxy": proxy,
                    "timeout_ms": timeout_ms,
                }),
                effective_remote_probe_ipc_timeout_ms(cli.timeout_ms, *timeout_ms, 60_000, 5000),
                cli.no_autostart,
            ),
            ZipSubcmd::Extract {
                url,
                entry,
                out_dir,
                mode,
                proxy,
                timeout_ms,
            } => ensure_service_and_send(
                data_dir,
                log_dir,
                "zip.extract",
                serde_json::json!({
                    "url": url,
                    "entry": entry,
                    "out_dir": out_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                    "mode": mode,
                    "proxy": proxy,
                    "timeout_ms": timeout_ms,
                }),
                effective_remote_probe_ipc_timeout_ms(cli.timeout_ms, *timeout_ms, 120_000, 5000),
                cli.no_autostart,
            ),
        },
        Commands::Completion(c) => match &c.action {
            CompletionSubcmd::Get => call("completion.get", serde_json::json!({})),
            CompletionSubcmd::Set {
                notify_desktop,
                open_folder,
                shutdown_on_complete,
                shutdown_countdown,
            } => call(
                "completion.set",
                serde_json::json!({
                    "notify_desktop": notify_desktop,
                    "open_folder": open_folder,
                    "shutdown_on_complete": shutdown_on_complete,
                    "shutdown_countdown": shutdown_countdown,
                }),
            ),
            CompletionSubcmd::CancelShutdown => {
                call("completion.cancel_shutdown", serde_json::json!({}))
            }
        },
        Commands::Grabber(g) => match &g.action {
            GrabberSubcmd::Run {
                url,
                out_dir,
                depth,
                max_pages,
                extensions,
                same_site,
                rewrite_offline,
                allow_lan,
                mode,
                proxy,
                timeout_ms,
            } => ensure_service_and_send(
                data_dir,
                log_dir,
                "grabber.run",
                serde_json::json!({
                    "url": url,
                    "out_dir": out_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                    "depth": depth,
                    "max_pages": max_pages,
                    "extensions": extensions,
                    "same_site": same_site,
                    "rewrite_offline": rewrite_offline,
                    "allow_lan": allow_lan,
                    "mode": mode,
                    "proxy": proxy,
                    "timeout_ms": timeout_ms,
                }),
                effective_remote_probe_ipc_timeout_ms(cli.timeout_ms, *timeout_ms, 120_000, 5000),
                cli.no_autostart,
            ),
            GrabberSubcmd::History => call("grabber.history", serde_json::json!({})),
        },
        Commands::Sync(s) => match &s.action {
            SyncSubcmd::Add {
                url,
                target,
                interval_min,
            } => call(
                "sync.add",
                serde_json::json!({
                    "url": url,
                    "target": target.to_string_lossy().to_string(),
                    "interval_min": interval_min,
                }),
            ),
            SyncSubcmd::List => call("sync.list", serde_json::json!({})),
            SyncSubcmd::Run {
                sync_id,
                mode,
                proxy,
                timeout_ms,
            } => ensure_service_and_send(
                data_dir,
                log_dir,
                "sync.run",
                serde_json::json!({
                    "sync_id": sync_id,
                    "mode": mode,
                    "proxy": proxy,
                    "timeout_ms": timeout_ms,
                }),
                effective_remote_probe_ipc_timeout_ms(cli.timeout_ms, *timeout_ms, 120_000, 5000),
                cli.no_autostart,
            ),
            SyncSubcmd::Remove { sync_id } => {
                call("sync.remove", serde_json::json!({ "sync_id": sync_id }))
            }
        },
        Commands::Hf(h) => match &h.action {
            HfSubcmd::Inspect {
                repo_or_url,
                repo_type,
                rev,
                endpoint,
                include,
                exclude,
            } => ensure_service_and_send(
                data_dir,
                log_dir,
                "hf.inspect",
                serde_json::json!({
                    "repo_or_url": repo_or_url,
                    "repo_type": repo_type,
                    "rev": rev,
                    "endpoint": endpoint,
                    "include": include,
                    "exclude": exclude,
                }),
                cli.timeout_ms.max(30_000),
                cli.no_autostart,
            ),
            HfSubcmd::Add {
                repo_or_url,
                repo_type,
                rev,
                endpoint,
                include,
                exclude,
                out_dir,
                connections,
                queued,
                wait,
                timeout_sec,
            } => {
                let (code, val) = call(
                    "hf.add",
                    serde_json::json!({
                        "repo_or_url": repo_or_url,
                        "repo_type": repo_type,
                        "rev": rev,
                        "endpoint": endpoint,
                        "include": include,
                        "exclude": exclude,
                        "out_dir": out_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                        "connections": connections,
                        "start_now": !queued,
                    }),
                );
                if code != 0 || !wait {
                    (code, val)
                } else if let Some(tid) = val
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                {
                    wait_for_task(
                        data_dir,
                        log_dir,
                        &tid,
                        *timeout_sec,
                        cli.timeout_ms,
                        cli.no_autostart,
                    )
                } else {
                    (code, val)
                }
            }
            HfSubcmd::Token(t) => match &t.action {
                HfTokenSubcmd::Set { token, token_stdin } => {
                    let resolved = if *token_stdin {
                        use std::io::Read;
                        let mut buf = String::new();
                        let _ = std::io::stdin().read_to_string(&mut buf);
                        buf.trim().to_string()
                    } else {
                        token.clone().unwrap_or_default().trim().to_string()
                    };
                    if resolved.is_empty() {
                        (
                            2,
                            serde_json::json!({
                                "ok": false,
                                "exit_code": 2,
                                "error": { "code": "InvalidRequest", "message": "Provide --token <val> or pipe token with --token-stdin" }
                            }),
                        )
                    } else {
                        call("hf.token.set", serde_json::json!({ "token": resolved }))
                    }
                }
                HfTokenSubcmd::Clear => call("hf.token.clear", serde_json::json!({})),
                HfTokenSubcmd::Status => call("hf.token.status", serde_json::json!({})),
            },
        },
        Commands::Ui(u) => match &u.action {
            UiSubcmd::Status => call("ui.status", serde_json::json!({})),
            UiSubcmd::SelectCategory { category } => call(
                "ui.select_category",
                serde_json::json!({ "category": category }),
            ),
            UiSubcmd::OpenDialog { dialog } => {
                call("ui.open_dialog", serde_json::json!({ "dialog": dialog }))
            }
            UiSubcmd::PromptDownload {
                url,
                filename,
                out_dir,
                max_height,
                format_id,
                audio_only,
                referer,
            } => call(
                "ui.prompt_download",
                serde_json::json!({
                    "url": url,
                    "filename": filename,
                    "out_dir": out_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                    "max_height": max_height,
                    "format_id": format_id,
                    "audio_only": audio_only,
                    "referer": referer,
                    "source": "cli",
                    "force_dialog": true,
                }),
            ),
            UiSubcmd::CloseDialog => call("ui.close_dialog", serde_json::json!({})),
            UiSubcmd::Show => call("ui.show", serde_json::json!({})),
            UiSubcmd::Hide => call("ui.hide", serde_json::json!({})),
        },
        Commands::Logs(l) => match &l.action {
            LogsSubcmd::List {
                task,
                host,
                failed_only,
                limit,
            } => call(
                "logs.list",
                serde_json::json!({
                    "task_id": task,
                    "host": host,
                    "failed_only": failed_only,
                    "limit": limit,
                }),
            ),
            LogsSubcmd::Tail { task_id, lines } => call(
                "logs.tail",
                serde_json::json!({ "task_id": task_id, "lines": lines }),
            ),
            LogsSubcmd::Path { task } => call("logs.path", serde_json::json!({ "task_id": task })),
            LogsSubcmd::Cleanup => call("logs.cleanup", serde_json::json!({})),
        },
        Commands::Daemon(d) => match &d.action {
            DaemonSubcmd::Status => call("daemon.status", serde_json::json!({})),
            DaemonSubcmd::Stop => call("daemon.stop", serde_json::json!({})),
        },
        Commands::Doctor(d) => call(
            "doctor",
            serde_json::json!({ "verify_components": d.verify_components }),
        ),
        Commands::LanDrop(l) => match &l.action {
            LanDropSubcmd::Status { show_token } => call(
                "lan_drop.status",
                serde_json::json!({ "show_token": show_token }),
            ),
            LanDropSubcmd::Enable { port, bind_host } => call(
                "lan_drop.enable",
                serde_json::json!({ "port": port, "bind_host": bind_host }),
            ),
            LanDropSubcmd::Disable => call("lan_drop.disable", serde_json::json!({})),
            LanDropSubcmd::RotateToken => call("lan_drop.rotate_token", serde_json::json!({})),
        },
        Commands::Aria2(a) => match &a.action {
            Aria2Subcmd::Status => call("aria2.status", serde_json::json!({})),
            Aria2Subcmd::Enable { port, allow_origin } => call(
                "aria2.enable",
                serde_json::json!({ "port": port, "allow_origin": allow_origin }),
            ),
            Aria2Subcmd::Disable => call("aria2.disable", serde_json::json!({})),
            Aria2Subcmd::RotateSecret => call("aria2.rotate_secret", serde_json::json!({})),
        },
        Commands::Pool(p) => match &p.action {
            PoolSubcmd::Add {
                urls,
                text_file,
                filename,
                out_dir,
                category,
                referer,
            } => {
                let mut payload = serde_json::json!({
                    "urls": urls,
                    "filename": filename,
                    "out_dir": out_dir.as_ref().map(|p| p.to_string_lossy().to_string()),
                    "category": category,
                    "referer": referer,
                    "source": "cli",
                });
                if let Some(tf) = text_file {
                    match std::fs::read_to_string(tf) {
                        Ok(raw) => {
                            if let Some(obj) = payload.as_object_mut() {
                                obj.insert("text".to_string(), serde_json::json!(raw));
                            }
                        }
                        Err(e) => {
                            return (
                                2,
                                serde_json::json!({
                                    "ok": false,
                                    "exit_code": 2,
                                    "error": { "code": "InvalidRequest", "message": format!("Failed to read text file: {}", e) }
                                }),
                            );
                        }
                    }
                }
                call("pool.add", payload)
            }
            PoolSubcmd::List => call("pool.list", serde_json::json!({})),
            PoolSubcmd::Remove { url } => call("pool.remove", serde_json::json!({ "url": url })),
            PoolSubcmd::Clear { include_failed } => call(
                "pool.clear",
                serde_json::json!({ "include_failed": include_failed }),
            ),
            PoolSubcmd::Config {
                enabled,
                ai_auto_pool,
                interval_seconds,
                max_active,
                window_enabled,
                window_start,
                window_end,
                max_retries,
                pool_file,
            } => call(
                "pool.config",
                serde_json::json!({
                    "enabled": enabled,
                    "ai_auto_pool": ai_auto_pool,
                    "interval_seconds": interval_seconds,
                    "max_active": max_active,
                    "window_enabled": window_enabled,
                    "window_start": window_start,
                    "window_end": window_end,
                    "max_retries": max_retries,
                    "pool_file": pool_file,
                }),
            ),
            PoolSubcmd::Trigger { max_count } => call(
                "pool.trigger",
                serde_json::json!({ "max_count": max_count }),
            ),
            PoolSubcmd::RequeueFailed => call("pool.requeue_failed", serde_json::json!({})),
        },
        Commands::RegisterHost(_) => unreachable!("handled prior to IPC dispatch"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_test_ipc_timeout_allows_probe_to_finish_before_socket_deadline() {
        let parsed = Cli::try_parse_from([
            "rushdrop-cli",
            "network",
            "test",
            "--mode",
            "manual",
            "--proxy",
            "http://127.0.0.1:9999",
            "--timeout-ms",
            "1500",
        ])
        .expect("parse network test");
        let Commands::Network(net) = parsed.command else {
            panic!("expected Network command");
        };
        let NetworkSubcmd::Test { timeout_ms, .. } = net.action else {
            panic!("expected NetworkSubcmd::Test");
        };
        assert_eq!(timeout_ms, 1500);
        assert!(effective_network_test_ipc_timeout_ms(parsed.timeout_ms, timeout_ms) >= 4500);
        assert_eq!(effective_network_test_ipc_timeout_ms(5000, 10_000), 13_000);
    }
}
