//! Durable pure-Rust atomic JSON + WAL state store with crash recovery reconciliation.
//! Never persists ephemeral `ContextRecord` credentials/cookies to disk.

use crate::model::{HandoffRecord, TaskRecord};
use chrono::Utc;
use mdm_ipc::{CURRENT_SCHEMA_VERSION, ErrorCode, ErrorDetail, TaskState};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn default_max_connections() -> u8 {
    8
}

fn default_network_mode() -> String {
    "system".to_string()
}

fn default_true() -> bool {
    true
}

fn default_lan_drop_port() -> u16 {
    crate::lan_drop::DEFAULT_LAN_DROP_PORT
}

fn default_hf_endpoint() -> String {
    mdm_tools::DEFAULT_HF_ENDPOINT.to_string()
}

fn default_aria2_rpc_port() -> u16 {
    6800
}

fn secret_file_path(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("secrets").join(name)
}

fn save_secret_file(data_dir: &Path, name: &str, value: &str) -> Result<(), String> {
    let path = secret_file_path(data_dir, name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create secrets dir: {}", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    fs::write(&path, value.trim()).map_err(|e| format!("Failed to write secret file: {}", e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn load_secret_file(data_dir: &Path, name: &str) -> Option<String> {
    let path = secret_file_path(data_dir, name);
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn clear_secret_file(data_dir: &Path, name: &str) -> Result<(), String> {
    let path = secret_file_path(data_dir, name);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("Failed to remove secret file: {}", e))?;
    }
    Ok(())
}

pub fn save_hf_token(data_dir: &Path, token: &str) -> Result<(), String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("Hugging Face token must not be empty".to_string());
    }
    save_secret_file(data_dir, "hf_token.secret", trimmed)
}

pub fn load_hf_token(data_dir: &Path) -> Option<String> {
    load_secret_file(data_dir, "hf_token.secret")
}

pub fn clear_hf_token(data_dir: &Path) -> Result<(), String> {
    clear_secret_file(data_dir, "hf_token.secret")
}

pub fn has_hf_token(data_dir: &Path) -> bool {
    load_hf_token(data_dir).is_some()
}

pub fn save_aria2_secret(data_dir: &Path, secret: &str) -> Result<(), String> {
    let trimmed = secret.trim();
    if trimmed.len() < 16 {
        return Err("aria2 RPC secret must be at least 16 characters".to_string());
    }
    save_secret_file(data_dir, "aria2_rpc.secret", trimmed)
}

pub fn load_aria2_secret(data_dir: &Path) -> Option<String> {
    if let Ok(env_sec) = std::env::var("RUSHDROP_ARIA2_RPC_SECRET") {
        let trimmed = env_sec.trim().to_string();
        if trimmed.len() >= 16 {
            return Some(trimmed);
        }
    }
    load_secret_file(data_dir, "aria2_rpc.secret")
}

pub fn clear_aria2_secret(data_dir: &Path) -> Result<(), String> {
    clear_secret_file(data_dir, "aria2_rpc.secret")
}

pub fn generate_aria2_secret() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(uuid::Uuid::new_v4().as_bytes());
    h.update(uuid::Uuid::new_v4().as_bytes());
    h.update(chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default().to_le_bytes());
    hex::encode(h.finalize())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedState {
    pub schema_version: u32,
    pub saved_at_utc: String,
    pub next_task_counter: u64,
    pub next_attempt_counter: u64,
    pub tasks: BTreeMap<String, TaskRecord>,
    pub handoffs: Vec<HandoffRecord>,
    pub tombstones: Vec<(String, String, u64)>,
    pub add_url_history: Vec<String>,
    pub close_to_tray: bool,
    #[serde(default)]
    pub global_rate_limit_bps: u64,
    #[serde(default = "default_max_connections")]
    pub default_max_connections: u8,
    #[serde(default = "default_network_mode")]
    pub network_mode: String,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub ytdlp_cookies_file: Option<String>,
    #[serde(default)]
    pub ytdlp_cookies_from_browser: Option<String>,
    #[serde(default)]
    pub default_download_dir: Option<String>,
    #[serde(default)]
    pub use_system_cjk_font: bool,
    #[serde(default)]
    pub launch_at_startup: bool,
    #[serde(default = "crate::model::default_category_rules")]
    pub category_rules: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub completion_action: crate::scheduler::CompletionActionConfig,
    #[serde(default)]
    pub sync_subscriptions: BTreeMap<String, crate::sync::SyncSubscription>,
    #[serde(default)]
    pub grabber_history: Vec<mdm_engine::GrabberRunSummary>,
    #[serde(default = "default_true")]
    pub clipboard_monitor_enabled: bool,
    #[serde(default)]
    pub browser_auto_start_without_dialog: bool,
    #[serde(default)]
    pub browser_extension_id: Option<String>,
    #[serde(default)]
    pub lan_drop_enabled: bool,
    #[serde(default = "default_lan_drop_port")]
    pub lan_drop_port: u16,
    #[serde(default)]
    pub lan_drop_token: Option<String>,
    #[serde(default)]
    pub enable_high_concurrency_cap: bool,
    #[serde(default = "default_hf_endpoint")]
    pub hf_endpoint: String,
    #[serde(default)]
    pub aria2_rpc_enabled: bool,
    #[serde(default = "default_aria2_rpc_port")]
    pub aria2_rpc_port: u16,
    #[serde(default)]
    pub aria2_allowed_origins: Vec<String>,
    #[serde(default)]
    pub theme_mode: crate::theme::ThemeMode,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            saved_at_utc: Utc::now().to_rfc3339(),
            next_task_counter: 1,
            next_attempt_counter: 1,
            tasks: BTreeMap::new(),
            handoffs: Vec::new(),
            tombstones: Vec::new(),
            add_url_history: Vec::new(),
            close_to_tray: true,
            global_rate_limit_bps: 0,
            default_max_connections: default_max_connections(),
            network_mode: default_network_mode(),
            proxy_url: None,
            ytdlp_cookies_file: None,
            ytdlp_cookies_from_browser: None,
            default_download_dir: None,
            use_system_cjk_font: false,
            launch_at_startup: false,
            category_rules: crate::model::default_category_rules(),
            completion_action: crate::scheduler::CompletionActionConfig::default(),
            sync_subscriptions: BTreeMap::new(),
            grabber_history: Vec::new(),
            clipboard_monitor_enabled: true,
            browser_auto_start_without_dialog: false,
            browser_extension_id: None,
            lan_drop_enabled: false,
            lan_drop_port: default_lan_drop_port(),
            lan_drop_token: None,
            enable_high_concurrency_cap: false,
            hf_endpoint: default_hf_endpoint(),
            aria2_rpc_enabled: false,
            aria2_rpc_port: default_aria2_rpc_port(),
            aria2_allowed_origins: Vec::new(),
            theme_mode: crate::theme::ThemeMode::Light,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WalEntry {
    UpsertTask { task: TaskRecord },
    RemoveTask { task_id: String },
    UpdateHistory { add_url_history: Vec<String> },
}

pub trait StateRepository {
    fn load(&self) -> Result<Option<PersistedState>, ErrorDetail>;
    fn save(&self, state: &PersistedState) -> Result<(), ErrorDetail>;
    fn append_wal_event(&self, event: &WalEntry) -> Result<(), ErrorDetail>;
}

/// Resolves the default data root directory:
/// `RUSHDROP_DATA_DIR` / `RUSTCATCH_DATA_DIR` (if non-empty) -> `<exe_dir>/data` -> `./data`.
pub fn default_data_directory() -> PathBuf {
    for key in ["RUSHDROP_DATA_DIR", "RUSTCATCH_DATA_DIR"] {
        if let Ok(env_dir) = std::env::var(key) {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|parent| parent.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}

pub const WAL_COMPACT_THRESHOLD: usize = 512;

#[derive(Debug, Default)]
struct WalRuntime {
    schema_verified: bool,
    wal_file: Option<File>,
    wal_entries: usize,
}

#[derive(Debug, Clone)]
pub struct JsonWalStore {
    root_dir: PathBuf,
    runtime: Arc<Mutex<WalRuntime>>,
}

impl JsonWalStore {
    pub fn new(root_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&root_dir);
        Self {
            root_dir,
            runtime: Arc::new(Mutex::new(WalRuntime::default())),
        }
    }

    pub fn should_compact(&self) -> bool {
        self.runtime
            .lock()
            .map(|rt| rt.wal_entries >= WAL_COMPACT_THRESHOLD)
            .unwrap_or(false)
    }

    pub fn append_wal_batch(&self, events: &[WalEntry]) -> Result<(), ErrorDetail> {
        if events.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(events.len() * 1024);
        for ev in events {
            serde_json::to_writer(&mut buf, ev).map_err(|e| ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("WAL serialization failed: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            buf.push(b'\n');
        }

        let mut rt = self.runtime.lock().unwrap();
        if rt.wal_file.is_none() {
            fs::create_dir_all(&self.root_dir).map_err(|e| ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("Failed to create data directory: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.wal_path())
                .map_err(|e| ErrorDetail {
                    code: ErrorCode::DiskFull,
                    message: format!("Failed to open WAL: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                })?;
            rt.wal_file = Some(f);
        }

        let wf = rt.wal_file.as_mut().unwrap();
        wf.write_all(&buf).map_err(|e| ErrorDetail {
            code: ErrorCode::DiskFull,
            message: format!("Failed to write WAL batch: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        wf.sync_data().map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to sync WAL batch: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        rt.wal_entries += events.len();
        Ok(())
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn state_path(&self) -> PathBuf {
        self.root_dir.join("state.json")
    }

    pub fn backup_path(&self) -> PathBuf {
        self.root_dir.join("state.json.bak")
    }

    pub fn wal_path(&self) -> PathBuf {
        self.root_dir.join("wal.jsonl")
    }

    fn check_disk_schema_version(path: &Path) -> Result<(), ErrorDetail> {
        if !path.exists() {
            return Ok(());
        }
        let Ok(bytes) = fs::read(path) else {
            return Ok(());
        };
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(ver) = val.get("schema_version").and_then(|v| v.as_u64()) {
                if ver > CURRENT_SCHEMA_VERSION as u64 {
                    return Err(ErrorDetail {
                        code: ErrorCode::UnsupportedVersion,
                        message: format!(
                            "Refusing to overwrite state file schema_version {} > supported {}",
                            ver, CURRENT_SCHEMA_VERSION
                        ),
                        retryable: false,
                        retry_after_ms: None,
                    });
                }
            }
        }
        Ok(())
    }

    fn load_snapshot_file(path: &Path) -> Result<Option<PersistedState>, ErrorDetail> {
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(path).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to read {}: {}", path.display(), e),
            retryable: false,
            retry_after_ms: None,
        })?;
        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(ver) = val.get("schema_version").and_then(|v| v.as_u64()) {
                if ver > CURRENT_SCHEMA_VERSION as u64 {
                    return Err(ErrorDetail {
                        code: ErrorCode::UnsupportedVersion,
                        message: format!(
                            "State schema_version {} is newer than supported {}",
                            ver, CURRENT_SCHEMA_VERSION
                        ),
                        retryable: false,
                        retry_after_ms: None,
                    });
                }
            }
        }
        let state: PersistedState = serde_json::from_slice(&bytes).map_err(|e| ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: format!("Corrupt state JSON {}: {}", path.display(), e),
            retryable: false,
            retry_after_ms: None,
        })?;
        if state.schema_version > CURRENT_SCHEMA_VERSION {
            return Err(ErrorDetail {
                code: ErrorCode::UnsupportedVersion,
                message: format!(
                    "State schema_version {} is newer than supported {}",
                    state.schema_version, CURRENT_SCHEMA_VERSION
                ),
                retryable: false,
                retry_after_ms: None,
            });
        }
        Ok(Some(state))
    }

    fn replay_wal(&self, state: &mut PersistedState) -> Result<bool, ErrorDetail> {
        let wal = self.wal_path();
        if !wal.exists() {
            return Ok(false);
        }
        let file = File::open(&wal).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to open WAL: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        let mut applied = false;
        for line_res in BufReader::new(file).lines() {
            let Ok(line) = line_res else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Ignore a partially-written trailing WAL line caused by sudden crash
            let Ok(entry) = serde_json::from_str::<WalEntry>(trimmed) else {
                continue;
            };
            match entry {
                WalEntry::UpsertTask { task } => {
                    if let Some(num) = task
                        .task_id
                        .strip_prefix("task-")
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        state.next_task_counter = state.next_task_counter.max(num.saturating_add(1));
                    }
                    if let Some(att_num) = task
                        .attempt_id
                        .as_deref()
                        .and_then(|a| a.strip_prefix("att-"))
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        state.next_attempt_counter =
                            state.next_attempt_counter.max(att_num.saturating_add(1));
                    }
                    state.tasks.insert(task.task_id.clone(), task);
                    applied = true;
                }
                WalEntry::RemoveTask { task_id } => {
                    state.tasks.remove(&task_id);
                    applied = true;
                }
                WalEntry::UpdateHistory { add_url_history } => {
                    state.add_url_history = add_url_history;
                    applied = true;
                }
            }
        }
        Ok(applied)
    }

    fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
        let mut last_err = None;
        for attempt in 0..3 {
            match fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == ErrorKind::PermissionDenied && attempt < 2 => {
                    last_err = Some(err);
                    thread::sleep(Duration::from_millis(15));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(ErrorKind::PermissionDenied, "rename retry exhausted")
        }))
    }
}

impl StateRepository for JsonWalStore {
    fn load(&self) -> Result<Option<PersistedState>, ErrorDetail> {
        let main_path = self.state_path();
        let bak_path = self.backup_path();

        let mut loaded = match Self::load_snapshot_file(&main_path) {
            Ok(Some(state)) => Some(state),
            Ok(None) => Self::load_snapshot_file(&bak_path)?,
            Err(err) if err.code == ErrorCode::UnsupportedVersion => return Err(err),
            Err(_) => Self::load_snapshot_file(&bak_path)?,
        };

        let wal_exists = self.wal_path().exists();
        if loaded.is_none() && wal_exists {
            let mut empty = PersistedState::default();
            if self.replay_wal(&mut empty)? {
                loaded = Some(empty);
            }
        } else if let Some(ref mut state) = loaded {
            let _ = self.replay_wal(state)?;
        }

        if let Ok(mut rt) = self.runtime.lock() {
            rt.schema_verified = true;
        }
        Ok(loaded)
    }

    fn save(&self, state: &PersistedState) -> Result<(), ErrorDetail> {
        if state.schema_version > CURRENT_SCHEMA_VERSION {
            return Err(ErrorDetail {
                code: ErrorCode::UnsupportedVersion,
                message: format!(
                    "Refusing to write unsupported schema_version {}",
                    state.schema_version
                ),
                retryable: false,
                retry_after_ms: None,
            });
        }
        fs::create_dir_all(&self.root_dir).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to create data directory: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;

        let main_path = self.state_path();
        let need_schema_check = self
            .runtime
            .lock()
            .map(|rt| !rt.schema_verified)
            .unwrap_or(true);
        if need_schema_check {
            Self::check_disk_schema_version(&main_path)?;
            if let Ok(mut rt) = self.runtime.lock() {
                rt.schema_verified = true;
            }
        }

        let tmp_path = self.root_dir.join("state.json.tmp");
        let serialized = serde_json::to_vec(state).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("State serialization failed: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;

        {
            let mut tf = File::create(&tmp_path).map_err(|e| ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to create temp state file: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            tf.write_all(&serialized).map_err(|e| ErrorDetail {
                code: ErrorCode::DiskFull,
                message: format!("Failed to write temp state file: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            tf.sync_data().map_err(|e| ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("Failed to fsync temp state file: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
        }

        if main_path.exists() {
            let _ = Self::rename_with_retry(&main_path, &self.backup_path());
        }

        Self::rename_with_retry(&tmp_path, &main_path).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed to replace state.json atomically: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;

        if let Ok(dir) = File::open(&self.root_dir) {
            let _ = dir.sync_all();
        }

        if let Ok(mut rt) = self.runtime.lock() {
            if let Some(ref mut wf) = rt.wal_file {
                let _ = wf.set_len(0);
            } else {
                let wal = self.wal_path();
                if wal.exists() {
                    let _ = File::create(&wal);
                }
            }
            rt.wal_entries = 0;
        }

        Ok(())
    }

    fn append_wal_event(&self, event: &WalEntry) -> Result<(), ErrorDetail> {
        self.append_wal_batch(std::slice::from_ref(event))
    }
}

/// Reconciles in-flight task states recovered after an unclean exit or crash.
/// Returns the number of reconciled tasks.
pub fn reconcile_recovered_state(state: &mut PersistedState) -> usize {
    let mut reconciled = 0usize;
    for task in state.tasks.values_mut() {
        match task.state {
            TaskState::Running
            | TaskState::Resolving
            | TaskState::Finishing
            | TaskState::Pausing => {
                task.state = TaskState::Paused;
                task.attempt_id = None;
                task.phase = None;
                task.reason = Some("已从上次中断状态恢复，点击恢复继续".to_string());
                task.revision += 1;
                reconciled += 1;
            }
            TaskState::Cancelling => {
                task.state = TaskState::Cancelled;
                task.attempt_id = None;
                task.phase = None;
                task.revision += 1;
                reconciled += 1;
            }
            _ => {}
        }
    }
    reconciled
}
