use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};
use url::Url;

pub const DEFAULT_MAX_LOG_AGE_DAYS: u64 = 14;
pub const DEFAULT_MAX_LOG_TOTAL_BYTES: u64 = 200 * 1024 * 1024; // 200 MiB
pub const DEFAULT_BODY_PREVIEW_MAX_BYTES: usize = 2048;

#[derive(Debug, Clone)]
pub struct SiteLogConfig {
    pub root_dir: PathBuf,
    pub max_age_days: u64,
    pub max_total_bytes: u64,
}

impl Default for SiteLogConfig {
    fn default() -> Self {
        Self {
            root_dir: default_log_directory(),
            max_age_days: DEFAULT_MAX_LOG_AGE_DAYS,
            max_total_bytes: DEFAULT_MAX_LOG_TOTAL_BYTES,
        }
    }
}

pub use mdm_ipc::client::default_log_directory;

pub struct LogRedactor;

impl LogRedactor {
    const SENSITIVE_QUERY_KEYS: &'static [&'static str] = &[
        "sig",
        "signature",
        "token",
        "expire",
        "key",
        "auth",
        "hdnea",
        "policy",
        "cookie",
        "access_token",
        "refresh_token",
        "x-amz-signature",
        "x-amz-credential",
        "x-amz-security-token",
        "password",
        "passwd",
        "pwd",
        "secret",
        "session",
        "sessionid",
        "sid",
    ];

    const SENSITIVE_HEADER_KEYS: &'static [&'static str] = &[
        "cookie",
        "set-cookie",
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "x-auth-token",
    ];

    /// Redacts userinfo and sensitive query parameters from a URL.
    pub fn redact_url(raw_url: &str) -> String {
        let Ok(mut parsed) = Url::parse(raw_url.trim()) else {
            return "[redacted-invalid-url]".to_string();
        };
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                let is_sensitive = Self::SENSITIVE_QUERY_KEYS
                    .iter()
                    .any(|sk| k.eq_ignore_ascii_case(sk));
                if is_sensitive {
                    (k.into_owned(), "REDACTED".to_string())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        if !pairs.is_empty() {
            parsed.query_pairs_mut().clear().extend_pairs(pairs);
        }
        parsed.to_string()
    }

    /// Redacts sensitive HTTP header values while preserving header names.
    pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        headers
            .iter()
            .map(|(k, v)| {
                let is_sensitive = Self::SENSITIVE_HEADER_KEYS
                    .iter()
                    .any(|sk| k.eq_ignore_ascii_case(sk));
                if is_sensitive {
                    (k.clone(), "REDACTED".to_string())
                } else {
                    (k.clone(), Self::redact_free_text(v))
                }
            })
            .collect()
    }

    /// Redacts embedded URLs, sensitive header lines, and Bearer tokens inside free-form log text.
    pub fn redact_free_text(text: &str) -> String {
        let mut out_lines = Vec::new();
        for line in text.split_inclusive('\n') {
            let (body, newline) = if let Some(stripped) = line.strip_suffix("\r\n") {
                (stripped, "\r\n")
            } else if let Some(stripped) = line.strip_suffix('\n') {
                (stripped, "\n")
            } else {
                (line, "")
            };
            let redacted_line = Self::redact_single_line(body);
            out_lines.push(redacted_line);
            if !newline.is_empty() {
                out_lines.push(newline.to_string());
            }
        }
        if text.is_empty() {
            String::new()
        } else {
            out_lines.concat()
        }
    }

    fn redact_single_line(line: &str) -> String {
        let mut current = Self::redact_urls_in_text(line);
        let lower = current.to_ascii_lowercase();

        for header in Self::SENSITIVE_HEADER_KEYS {
            let needle = format!("{}:", header);
            if let Some(idx) = lower.find(&needle) {
                let prefix_end = idx + needle.len();
                let prefix = &current[..prefix_end];
                return format!("{} REDACTED", prefix);
            }
        }

        // Also redact inline `Bearer <token>` occurrences
        let mut result = String::with_capacity(current.len());
        let mut rest = current.as_str();
        while let Some(pos) = rest.to_ascii_lowercase().find("bearer ") {
            result.push_str(&rest[..pos + 7]);
            let after = &rest[pos + 7..];
            let trimmed_start = after.trim_start();
            let spaces = after.len() - trimmed_start.len();
            result.push_str(&after[..spaces]);
            let tok_end = trimmed_start
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
                .unwrap_or(trimmed_start.len());
            if tok_end > 0 {
                result.push_str("REDACTED");
            }
            rest = &trimmed_start[tok_end..];
        }
        result.push_str(rest);
        current = result;

        // Redact Hugging Face tokens (`hf_<20+ alnum>`) and aria2 RPC `token:<secret>` occurrences.
        current = Self::redact_prefixed_token(&current, "hf_", 20, "hf_[REDACTED]", true);
        current = Self::redact_prefixed_token(&current, "token:", 1, "token:REDACTED", false);
        current
    }

    fn redact_prefixed_token(
        input: &str,
        prefix: &str,
        min_body_len: usize,
        replacement: &str,
        strict_alnum: bool,
    ) -> String {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;
        while let Some(pos) = rest.find(prefix) {
            out.push_str(&rest[..pos]);
            let after = &rest[pos + prefix.len()..];
            let end = after
                .find(|c: char| {
                    if strict_alnum {
                        !c.is_ascii_alphanumeric() && c != '_'
                    } else {
                        c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '}' | ']')
                    }
                })
                .unwrap_or(after.len());
            if end >= min_body_len {
                out.push_str(replacement);
                rest = &after[end..];
            } else {
                out.push_str(prefix);
                rest = after;
            }
        }
        out.push_str(rest);
        out
    }

    fn redact_urls_in_text(line: &str) -> String {
        let mut result = String::with_capacity(line.len());
        let mut cursor = 0usize;
        while cursor < line.len() {
            let slice = &line[cursor..];
            let next_http = slice.find("http://");
            let next_https = slice.find("https://");
            let rel_start = match (next_http, next_https) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => {
                    result.push_str(slice);
                    break;
                }
            };
            result.push_str(&slice[..rel_start]);
            let url_slice = &slice[rel_start..];
            let url_end = url_slice
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '[' | ']' | ')' | ',')
                })
                .unwrap_or(url_slice.len());
            let raw_url = &url_slice[..url_end];
            result.push_str(&Self::redact_url(raw_url));
            cursor += rel_start + url_end;
        }
        result
    }

    /// Redacts and safely truncates body previews along UTF-8 boundaries.
    pub fn truncate_body_preview(raw: &str, max_bytes: usize) -> String {
        let redacted = Self::redact_free_text(raw);
        if redacted.len() <= max_bytes {
            return redacted;
        }
        let mut end = max_bytes;
        while end > 0 && !redacted.is_char_boundary(end) {
            end -= 1;
        }
        redacted[..end].to_string()
    }

    /// Extracts a filesystem-safe host label from a URL for log file naming.
    pub fn sanitize_host_for_filename(raw_url: &str) -> String {
        let host = Url::parse(raw_url.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default();
        let cleaned: String = host
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            .take(64)
            .collect();
        let trimmed = cleaned.trim_matches(|c| c == '.' || c == '-');
        if trimmed.is_empty() {
            "unknown-host".to_string()
        } else {
            trimmed.to_ascii_lowercase()
        }
    }
}

fn sanitize_id_token(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteDialogueEvent {
    pub ts_utc: String,
    pub seq: u64,
    pub task_id: String,
    pub attempt_id: String,
    pub engine: String,
    pub event: String,
    pub method: Option<String>,
    pub url_redacted: String,
    pub host: String,
    pub segment_id: Option<u32>,
    pub status_code: Option<u16>,
    pub req_headers_redacted: BTreeMap<String, String>,
    pub resp_headers_redacted: BTreeMap<String, String>,
    pub latency_ms: Option<u64>,
    pub bytes_transferred: Option<u64>,
    pub body_preview_redacted: Option<String>,
    pub error_code: Option<String>,
    pub hint_for_ai: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteIndexEntry {
    pub ts_utc: String,
    pub task_id: String,
    pub attempt_id: String,
    pub host: String,
    pub engine: String,
    pub outcome: String,
    pub error_code: Option<String>,
    pub log_file_rel: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonLogEvent {
    pub ts_utc: String,
    pub level: String,
    pub category: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionReport {
    pub last_cleanup_utc: String,
    pub removed_dirs: usize,
    pub removed_files: usize,
    pub remaining_bytes: u64,
}

const MAX_CACHED_LOG_HANDLES: usize = 16;

#[derive(Debug)]
pub struct SiteLogStore {
    config: SiteLogConfig,
    write_handles: Mutex<HashMap<PathBuf, File>>,
}

impl SiteLogStore {
    pub fn new(config: SiteLogConfig) -> Self {
        let _ = fs::create_dir_all(config.root_dir.join("site-dialogue"));
        let _ = fs::create_dir_all(config.root_dir.join("daemon"));
        Self {
            config,
            write_handles: Mutex::new(HashMap::new()),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.config.root_dir
    }

    pub fn site_dialogue_dir(&self) -> PathBuf {
        self.config.root_dir.join("site-dialogue")
    }

    pub fn open_attempt(
        self: &Arc<Self>,
        task_id: &str,
        attempt_id: &str,
        raw_url: &str,
        engine: &str,
    ) -> SiteDialogueHandle {
        let date_dir = Utc::now().format("%Y-%m-%d").to_string();
        let host = LogRedactor::sanitize_host_for_filename(raw_url);
        let rel_path = format!(
            "site-dialogue/{}/{}__{}__{}.jsonl",
            date_dir,
            sanitize_id_token(task_id),
            sanitize_id_token(attempt_id),
            host
        );
        let abs_path = self.config.root_dir.join(&rel_path);
        if let Some(parent) = abs_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        SiteDialogueHandle {
            store: Arc::clone(self),
            task_id: task_id.to_string(),
            attempt_id: attempt_id.to_string(),
            engine: engine.to_string(),
            host,
            url_redacted: LogRedactor::redact_url(raw_url),
            rel_path,
            abs_path,
            seq: AtomicU64::new(1),
            started_at: Instant::now(),
        }
    }

    pub fn append_daemon(&self, level: &str, category: &str, message: &str) {
        let date = Utc::now().format("%Y-%m-%d").to_string();
        let path = self
            .config
            .root_dir
            .join("daemon")
            .join(format!("daemon-{}.jsonl", date));
        let event = DaemonLogEvent {
            ts_utc: Utc::now().to_rfc3339(),
            level: level.to_string(),
            category: category.to_string(),
            message: LogRedactor::redact_free_text(message),
        };
        let _ = self.append_json_line(&path, &event);
    }

    pub fn close_handle(&self, path: &Path) {
        if let Ok(mut handles) = self.write_handles.lock() {
            handles.remove(path);
        }
    }

    fn append_json_line<T: Serialize>(&self, path: &Path, value: &T) -> std::io::Result<()> {
        let mut line = serde_json::to_string(value)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        let bytes = line.as_bytes();

        let mut handles = self
            .write_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = handles.get_mut(path) {
            if existing.write_all(bytes).is_ok() {
                return Ok(());
            }
            handles.remove(path);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(bytes)?;
        if handles.len() >= MAX_CACHED_LOG_HANDLES
            && let Some(evict_key) = handles.keys().next().cloned()
        {
            handles.remove(&evict_key);
        }
        handles.insert(path.to_path_buf(), file);
        Ok(())
    }

    /// Removes dated `site-dialogue/YYYY-MM-DD` folders older than `max_age_days`
    /// and evicts oldest log files until total size <= `max_total_bytes`.
    pub fn run_retention_cleanup(&self) -> std::io::Result<RetentionReport> {
        let mut handles = self
            .write_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Release all cached file handles so Windows does not reject deletions with sharing violations.
        handles.clear();
        let mut removed_dirs = 0usize;
        let mut removed_files = 0usize;

        let today = Utc::now().date_naive();
        let dialogue_root = self.config.root_dir.join("site-dialogue");
        if dialogue_root.exists() {
            for entry in fs::read_dir(&dialogue_root)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if let Ok(dir_date) = NaiveDate::parse_from_str(&name, "%Y-%m-%d") {
                    let age_days = (today - dir_date).num_days();
                    if age_days > self.config.max_age_days as i64 {
                        if fs::remove_dir_all(entry.path()).is_ok() {
                            removed_dirs += 1;
                        }
                    }
                }
            }
        }

        let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        for sub in ["site-dialogue", "daemon"] {
            let root = self.config.root_dir.join(sub);
            if root.exists() {
                collect_log_files(&root, &mut files)?;
            }
        }
        let mut total_bytes: u64 = files.iter().map(|(_, len, _)| *len).sum();
        if total_bytes > self.config.max_total_bytes {
            files.sort_by_key(|(_, _, mtime)| *mtime);
            for (path, len, _) in files {
                if total_bytes <= self.config.max_total_bytes {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total_bytes = total_bytes.saturating_sub(len);
                    removed_files += 1;
                }
            }
        }

        let report = RetentionReport {
            last_cleanup_utc: Utc::now().to_rfc3339(),
            removed_dirs,
            removed_files,
            remaining_bytes: total_bytes,
        };
        let retention_path = self.config.root_dir.join("retention.json");
        let tmp_path = self.config.root_dir.join("retention.json.tmp");
        let bytes = serde_json::to_vec_pretty(&report)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::create_dir_all(&self.config.root_dir)?;
        fs::write(&tmp_path, bytes)?;
        let _ = fs::rename(&tmp_path, &retention_path);

        Ok(report)
    }
}

fn collect_log_files(
    dir: &Path,
    out: &mut Vec<(PathBuf, u64, SystemTime)>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_log_files(&path, out)?;
        } else if meta.is_file() {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            out.push((path, meta.len(), mtime));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SiteDialogueDetails {
    pub method: Option<String>,
    pub url: Option<String>,
    pub segment_id: Option<u32>,
    pub status_code: Option<u16>,
    pub req_headers: BTreeMap<String, String>,
    pub resp_headers: BTreeMap<String, String>,
    pub latency_ms: Option<u64>,
    pub bytes_transferred: Option<u64>,
    pub body_preview: Option<String>,
    pub error_code: Option<String>,
    pub hint_for_ai: Option<String>,
}

impl Default for SiteDialogueDetails {
    fn default() -> Self {
        Self {
            method: None,
            url: None,
            segment_id: None,
            status_code: None,
            req_headers: BTreeMap::new(),
            resp_headers: BTreeMap::new(),
            latency_ms: None,
            bytes_transferred: None,
            body_preview: None,
            error_code: None,
            hint_for_ai: None,
        }
    }
}

pub struct SiteDialogueHandle {
    store: Arc<SiteLogStore>,
    task_id: String,
    attempt_id: String,
    engine: String,
    host: String,
    url_redacted: String,
    rel_path: String,
    abs_path: PathBuf,
    seq: AtomicU64,
    started_at: Instant,
}

impl SiteDialogueHandle {
    pub fn log_path(&self) -> &Path {
        &self.abs_path
    }

    pub fn rel_path(&self) -> &str {
        &self.rel_path
    }

    pub fn record(&self, event: &str, details: SiteDialogueDetails) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let url_redacted = details
            .url
            .as_deref()
            .map(LogRedactor::redact_url)
            .unwrap_or_else(|| self.url_redacted.clone());
        let evt = SiteDialogueEvent {
            ts_utc: Utc::now().to_rfc3339(),
            seq,
            task_id: self.task_id.clone(),
            attempt_id: self.attempt_id.clone(),
            engine: self.engine.clone(),
            event: event.to_string(),
            method: details.method,
            url_redacted,
            host: self.host.clone(),
            segment_id: details.segment_id,
            status_code: details.status_code,
            req_headers_redacted: LogRedactor::redact_headers(&details.req_headers),
            resp_headers_redacted: LogRedactor::redact_headers(&details.resp_headers),
            latency_ms: details.latency_ms,
            bytes_transferred: details.bytes_transferred,
            body_preview_redacted: details
                .body_preview
                .as_deref()
                .map(|raw| LogRedactor::truncate_body_preview(raw, DEFAULT_BODY_PREVIEW_MAX_BYTES)),
            error_code: details.error_code,
            hint_for_ai: details
                .hint_for_ai
                .as_deref()
                .map(LogRedactor::redact_free_text),
        };
        let _ = self.store.append_json_line(&self.abs_path, &evt);
    }

    pub fn finish(&self, outcome: &str, error_code: Option<&str>, hint: Option<&str>) {
        let duration_ms = self.started_at.elapsed().as_millis() as u64;
        self.record(
            "attempt_finished",
            SiteDialogueDetails {
                latency_ms: Some(duration_ms),
                error_code: error_code.map(str::to_string),
                hint_for_ai: hint.map(str::to_string),
                ..Default::default()
            },
        );
        let index_entry = SiteIndexEntry {
            ts_utc: Utc::now().to_rfc3339(),
            task_id: self.task_id.clone(),
            attempt_id: self.attempt_id.clone(),
            host: self.host.clone(),
            engine: self.engine.clone(),
            outcome: outcome.to_string(),
            error_code: error_code.map(str::to_string),
            log_file_rel: self.rel_path.clone(),
            duration_ms,
        };
        let index_path = self.store.config.root_dir.join("index.jsonl");
        let _ = self.store.append_json_line(&index_path, &index_entry);
        self.store.close_handle(&self.abs_path);
    }
}
