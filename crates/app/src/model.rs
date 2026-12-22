use mdm_ipc::{
    CURRENT_SCHEMA_VERSION, DecimalU64, MediaIntent, OutputPolicy, SizeKind, SourceSpec, TaskPhase,
    TaskSnapshot, TaskState,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const CATEGORY_VIDEO: &str = "视频 (Video)";
pub const CATEGORY_MUSIC: &str = "音乐 (Music)";
pub const CATEGORY_COMPRESSED: &str = "压缩包 (Compressed)";
pub const CATEGORY_PROGRAMS: &str = "程序 (Programs)";
pub const CATEGORY_DOCUMENTS: &str = "文档 (Documents)";
pub const CATEGORY_GENERAL: &str = "常规 (General)";

pub const EDITABLE_CATEGORIES: [&str; 5] = [
    CATEGORY_VIDEO,
    CATEGORY_MUSIC,
    CATEGORY_COMPRESSED,
    CATEGORY_PROGRAMS,
    CATEGORY_DOCUMENTS,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HfSubFileRecord {
    pub rel_path: String,
    pub size_bytes: u64,
    pub lfs_sha256: Option<String>,
    pub completed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HfSourceMeta {
    pub repo_id: String,
    pub repo_type: String,
    pub revision: String,
    pub endpoint: String,
    #[serde(default)]
    pub include_globs: Vec<String>,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub schema_version: u32,
    pub task_id: String,
    pub caller_key: String,
    pub idempotency_key: String,
    pub creation_digest: String,
    pub source_kind: String,
    pub source_display: String,
    /// Raw page URL kept out of snapshots and logs; only the worker uses it.
    pub worker_source_url: String,
    pub protected_source_ref: String,
    pub output: OutputPolicy,
    pub queue_id: String,
    pub category: String,
    pub state: TaskState,
    pub phase: Option<TaskPhase>,
    pub reason: Option<String>,
    pub attempt_id: Option<String>,
    pub revision: u64,
    pub last_seq: u64,
    pub bytes_received: u64,
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub speed_bps: u64,
    pub size_kind: SizeKind,
    pub media_intent: Option<MediaIntent>,
    pub context_ref: Option<String>,
    pub network_profile_id: String,
    pub component_set_id: Option<String>,
    pub retry_count: u32,
    pub max_retries: u32,
    pub not_before_epoch_ms: Option<u64>,
    pub created_at_utc: String,
    pub error_code: Option<String>,
    pub owned_artifact_paths: Vec<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub hf_sub_files: Vec<HfSubFileRecord>,
    #[serde(default)]
    pub hf_source: Option<HfSourceMeta>,
    #[serde(default)]
    pub aria2_gid: Option<String>,
}

impl TaskRecord {
    pub fn to_snapshot(&self) -> TaskSnapshot {
        let (total_bytes, progress_ratio) = match (self.size_kind, self.total_bytes) {
            (SizeKind::Unknown, _) | (_, None) => (None, None),
            (_, Some(0)) => (Some(DecimalU64(0)), Some(0.0)),
            (_, Some(tot)) => {
                let ratio = (self.bytes_received as f64 / tot as f64).clamp(0.0, 1.0);
                (Some(DecimalU64(tot)), Some(ratio))
            }
        };
        TaskSnapshot {
            task_id: self.task_id.clone(),
            revision: DecimalU64(self.revision),
            attempt_id: self.attempt_id.clone(),
            state: self.state,
            phase: self.phase,
            reason: self.reason.clone(),
            display_name: self.output.file_name_hint.clone(),
            source_display: self.source_display.clone(),
            bytes_received: DecimalU64(self.bytes_received),
            total_bytes,
            size_kind: self.size_kind,
            progress_ratio,
            component_set_id: self.component_set_id.clone(),
            error_code: self.error_code.clone(),
        }
    }

    pub fn new_queued(
        task_id: String,
        caller_key: String,
        idempotency_key: String,
        creation_digest: String,
        source: &SourceSpec,
        output: OutputPolicy,
        context_ref: Option<String>,
        network_profile_id: String,
        media_intent: Option<MediaIntent>,
        initial_state: TaskState,
    ) -> Self {
        let (source_kind, raw_url, hf_source) = match source {
            SourceSpec::DirectHttp { url, .. } => ("direct_http", url.as_str(), None),
            SourceSpec::PageUrl { url, .. } => ("page_url", url.as_str(), None),
            SourceSpec::Hls { url, .. } => ("hls", url.as_str(), None),
            SourceSpec::Dash { url, .. } => ("dash", url.as_str(), None),
            SourceSpec::CapturedFile { url, .. } => ("captured_file", url.as_str(), None),
            SourceSpec::HuggingFace {
                repo_id,
                repo_type,
                revision,
                endpoint,
                include_globs,
                exclude_globs,
            } => (
                "huggingface",
                repo_id.as_str(),
                Some(HfSourceMeta {
                    repo_id: repo_id.clone(),
                    repo_type: repo_type.clone(),
                    revision: revision.clone(),
                    endpoint: endpoint.clone(),
                    include_globs: include_globs.clone(),
                    exclude_globs: exclude_globs.clone(),
                }),
            ),
            SourceSpec::BitTorrent { source, .. } => ("bittorrent", source.as_str(), None),
        };
        let redacted = if source_kind == "huggingface" {
            format!("hf://{}", raw_url)
        } else if source_kind == "bittorrent" {
            raw_url.to_string()
        } else {
            mdm_ipc::redact_sensitive_url(raw_url)
        };
        let category = infer_category(&output.file_name_hint, media_intent.is_some());
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            task_id: task_id.clone(),
            caller_key,
            idempotency_key,
            creation_digest,
            source_kind: source_kind.to_string(),
            source_display: redacted,
            worker_source_url: raw_url.to_string(),
            protected_source_ref: format!("src-ref:{}", task_id),
            queue_id: output
                .queue_id
                .clone()
                .unwrap_or_else(|| "main".to_string()),
            output,
            category,
            state: initial_state,
            phase: if initial_state == TaskState::HandoffPending {
                None
            } else {
                Some(TaskPhase::Resolve)
            },
            reason: None,
            attempt_id: None,
            revision: 1,
            last_seq: 0,
            bytes_received: 0,
            total_bytes: None,
            speed_bps: 0,
            size_kind: SizeKind::Unknown,
            media_intent,
            context_ref,
            network_profile_id,
            component_set_id: None,
            retry_count: 0,
            max_retries: 3,
            not_before_epoch_ms: None,
            created_at_utc: chrono::Utc::now().to_rfc3339(),
            error_code: None,
            owned_artifact_paths: Vec::new(),
            referer: None,
            hf_sub_files: Vec::new(),
            hf_source,
            aria2_gid: None,
        }
    }
}

/// Returns the built-in extension-to-category mapping used when no custom rules exist.
pub fn default_category_rules() -> BTreeMap<String, Vec<String>> {
    let mut rules = BTreeMap::new();
    rules.insert(
        CATEGORY_VIDEO.to_string(),
        vec!["mp4", "mkv", "webm", "mov", "avi", "ts"]
            .into_iter()
            .map(str::to_string)
            .collect(),
    );
    rules.insert(
        CATEGORY_MUSIC.to_string(),
        vec!["mp3", "m4a", "flac", "wav", "opus", "ogg"]
            .into_iter()
            .map(str::to_string)
            .collect(),
    );
    rules.insert(
        CATEGORY_COMPRESSED.to_string(),
        vec!["zip", "rar", "7z", "tar", "gz", "xz"]
            .into_iter()
            .map(str::to_string)
            .collect(),
    );
    rules.insert(
        CATEGORY_PROGRAMS.to_string(),
        vec!["exe", "msi", "dmg", "deb", "rpm", "appimage"]
            .into_iter()
            .map(str::to_string)
            .collect(),
    );
    rules.insert(
        CATEGORY_DOCUMENTS.to_string(),
        vec![
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
    );
    rules
}

/// Parses comma/semicolon/whitespace-separated extensions into lowercase normalized tokens without leading dots.
pub fn normalize_extension_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let cleaned = token.trim().trim_start_matches('.').to_ascii_lowercase();
        if cleaned.is_empty()
            || !cleaned
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            continue;
        }
        if !out.contains(&cleaned) {
            out.push(cleaned);
        }
    }
    out
}

pub fn format_extension_list(exts: &[String]) -> String {
    exts.join(", ")
}

/// Normalizes persisted or imported rules, ensuring all 5 standard categories exist.
pub fn normalize_category_rules(
    input: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    let defaults = default_category_rules();
    let mut out = BTreeMap::new();
    for &cat in &EDITABLE_CATEGORIES {
        if let Some(list) = input.get(cat) {
            let mut deduped = Vec::new();
            for ext in list {
                for normalized in normalize_extension_list(ext) {
                    if !deduped.contains(&normalized) {
                        deduped.push(normalized);
                    }
                }
            }
            out.insert(cat.to_string(), deduped);
        } else if let Some(def) = defaults.get(cat) {
            out.insert(cat.to_string(), def.clone());
        }
    }
    for (k, list) in input {
        if !out.contains_key(k) {
            let mut deduped = Vec::new();
            for ext in list {
                for normalized in normalize_extension_list(ext) {
                    if !deduped.contains(&normalized) {
                        deduped.push(normalized);
                    }
                }
            }
            out.insert(k.clone(), deduped);
        }
    }
    out
}

/// Resolves short English CLI keys (`video`, `music`, etc.) or full UI category labels.
pub fn resolve_category_rule_alias(alias: &str) -> Option<&'static str> {
    let trimmed = alias.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "video" => return Some(CATEGORY_VIDEO),
        "music" | "audio" => return Some(CATEGORY_MUSIC),
        "compressed" | "archive" => return Some(CATEGORY_COMPRESSED),
        "programs" | "program" | "apps" => return Some(CATEGORY_PROGRAMS),
        "documents" | "document" | "docs" => return Some(CATEGORY_DOCUMENTS),
        _ => {}
    }
    EDITABLE_CATEGORIES
        .iter()
        .copied()
        .find(|&cat| cat == trimmed)
}

/// Infers task category using custom extension rules (`is_media` always maps to Video).
pub fn infer_category_with_rules(
    file_name: &str,
    is_media: bool,
    rules: &BTreeMap<String, Vec<String>>,
) -> String {
    if is_media {
        return CATEGORY_VIDEO.to_string();
    }
    let Some((_, raw_ext)) = file_name.trim().rsplit_once('.') else {
        return CATEGORY_GENERAL.to_string();
    };
    let ext = raw_ext.to_ascii_lowercase();
    if ext.is_empty() {
        return CATEGORY_GENERAL.to_string();
    }
    for &cat in &EDITABLE_CATEGORIES {
        if let Some(exts) = rules.get(cat) {
            if exts.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
                return cat.to_string();
            }
        }
    }
    for (cat, exts) in rules {
        if EDITABLE_CATEGORIES.contains(&cat.as_str()) {
            continue;
        }
        if exts.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
            return cat.clone();
        }
    }
    CATEGORY_GENERAL.to_string()
}

pub fn infer_category(file_name: &str, is_media: bool) -> String {
    infer_category_with_rules(file_name, is_media, &default_category_rules())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffState {
    Pending,
    Committed,
    Aborted,
    Expired,
    AwaitingUser,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffRecord {
    pub caller_key: String,
    pub idempotency_key: String,
    pub creation_digest: String,
    pub task_id: String,
    pub state: HandoffState,
    pub handoff_token_hash: String,
    pub expires_at_epoch_ms: u64,
    pub browser_download_id: u64,
    pub committed_revision: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextRecord {
    pub context_ref: String,
    pub owner_instance_id: String,
    pub owner_profile_id: String,
    pub page_origin: String,
    pub allowed_hosts: Vec<String>,
    pub context_revision: u64,
    pub expires_at_utc: String,
    pub materials_digest: String,
    pub revoked: bool,
}
