use crate::auth::should_forward_credentials_on_redirect;
use crate::http_validator::SourceValidator;
use crate::transfer::pooled_general_http_client;
use mdm_ipc::{ErrorCode, ErrorDetail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeriodicSyncRequest {
    pub sync_id: String,
    pub url: String,
    pub target_path: PathBuf,
    pub last_validator: Option<SourceValidator>,
    pub last_sha256: Option<String>,
    pub network_mode: String,
    pub proxy_url: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodicSyncAction {
    InitialDownloaded,
    UnchangedSkip,
    UpdatedWithBackup,
    ConflictPreservedLocal,
    RemoteDeletedKeepLocal,
    SkippedWeakValidator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodicSyncOutcome {
    pub sync_id: String,
    pub url_redacted: String,
    pub target_path: String,
    pub action: PeriodicSyncAction,
    pub remote_status: u16,
    pub new_validator: Option<SourceValidator>,
    pub new_sha256: Option<String>,
    pub backup_path: Option<String>,
    pub bytes_transferred: u64,
    pub message: String,
}

fn hash_file_streaming(path: &Path) -> Result<String, ErrorDetail> {
    let mut f = File::open(path).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed opening local sync target {}: {}", path.display(), e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed hashing local sync target {}: {}", path.display(), e),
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

async fn resolve_head(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<(String, reqwest::Response), ErrorDetail> {
    let mut current = raw_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let resp = client.head(&current).send().await.map_err(|e| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!(
                "Sync HEAD failed for '{}': {}",
                mdm_ipc::redact_sensitive_url(&current),
                e
            ),
            retryable: true,
            retry_after_ms: None,
        })?;
        let st = resp.status().as_u16();
        if matches!(st, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: "Sync redirect missing Location header".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                })?;
            let next = Url::parse(&current)
                .and_then(|b| b.join(loc))
                .map_err(|e| ErrorDetail {
                    code: ErrorCode::InvalidRequest,
                    message: format!("Invalid sync redirect target: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                })?
                .to_string();
            let _ = should_forward_credentials_on_redirect(&current, &next);
            current = next;
            continue;
        }
        return Ok((current, resp));
    }
    Err(ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Exceeded {} redirects during periodic sync", MAX_REDIRECTS),
        retryable: false,
        retry_after_ms: None,
    })
}

fn validator_from_response(resp: &reqwest::Response) -> SourceValidator {
    let hdrs = resp.headers();
    let get = |name: &str| {
        hdrs.get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let len = get("content-length")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| resp.content_length());
    SourceValidator::from_headers(
        get("etag").as_deref(),
        get("last-modified").as_deref(),
        len,
        get("content-encoding").as_deref(),
    )
}

async fn download_to_stage_file(
    client: &reqwest::Client,
    url: &str,
    stage_path: &Path,
) -> Result<(u64, String), ErrorDetail> {
    if let Some(parent) = stage_path.parent() {
        fs::create_dir_all(parent).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed creating sync parent directory: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
    }
    let mut resp = client.get(url).send().await.map_err(|e| ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Sync GET failed: {}", e),
        retryable: true,
        retry_after_ms: None,
    })?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Sync GET returned HTTP {}", status),
            retryable: matches!(status, 429 | 500 | 502 | 503 | 504),
            retry_after_ms: None,
        });
    }
    let mut f = File::create(stage_path).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed creating sync staging file: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        let _ = fs::remove_file(stage_path);
        ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Failed reading sync stream: {}", e),
            retryable: true,
            retry_after_ms: None,
        }
    })? {
        f.write_all(&chunk).map_err(|e| {
            let _ = fs::remove_file(stage_path);
            ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("Failed writing sync staging file: {}", e),
                retryable: false,
                retry_after_ms: None,
            }
        })?;
        hasher.update(&chunk);
        total += chunk.len() as u64;
    }
    let _ = f.sync_all();
    Ok((total, hex::encode(hasher.finalize())))
}

/// Runs one periodic sync check/update cycle against a remote HTTP/HTTPS target.
/// Guarantees staging-before-replace, backup on local user edits (`*.conflict.bak`) or updates (`*.prev.bak`),
/// and preserves local files when remote responds 404/410.
pub async fn execute_periodic_sync(
    req: PeriodicSyncRequest,
) -> Result<PeriodicSyncOutcome, ErrorDetail> {
    let parsed = Url::parse(req.url.trim()).map_err(|_| ErrorDetail {
        code: ErrorCode::InvalidRequest,
        message: "Invalid sync URL".to_string(),
        retryable: false,
        retry_after_ms: None,
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Only http/https URLs are supported for periodic sync".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let url_redacted = mdm_ipc::redact_sensitive_url(parsed.as_str());
    let target_str = req.target_path.to_string_lossy().to_string();
    let timeout = Duration::from_millis(req.timeout_ms.clamp(200, 120_000));
    let client = pooled_general_http_client(
        &req.network_mode,
        req.proxy_url.as_deref(),
        Some(timeout.as_millis() as u64),
        false,
    )?;

    let (eff_url, head_resp) = resolve_head(&client, parsed.as_str()).await?;
    let remote_status = head_resp.status().as_u16();
    if remote_status == 404 || remote_status == 410 {
        return Ok(PeriodicSyncOutcome {
            sync_id: req.sync_id,
            url_redacted,
            target_path: target_str,
            action: PeriodicSyncAction::RemoteDeletedKeepLocal,
            remote_status,
            new_validator: None,
            new_sha256: None,
            backup_path: None,
            bytes_transferred: 0,
            message: format!(
                "Remote returned HTTP {} (deleted/gone); kept local file untouched",
                remote_status
            ),
        });
    }
    if remote_status != 200 {
        return Err(ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Sync HEAD returned unexpected HTTP {}", remote_status),
            retryable: matches!(remote_status, 429 | 500 | 502 | 503 | 504),
            retry_after_ms: None,
        });
    }

    let remote_validator = validator_from_response(&head_resp);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stage_path = req
        .target_path
        .with_extension(format!("sync.{}.{}.stage", std::process::id(), stamp));

    if !req.target_path.exists() {
        let (bytes, new_sha) = download_to_stage_file(&client, &eff_url, &stage_path).await?;
        fs::rename(&stage_path, &req.target_path).map_err(|e| {
            let _ = fs::remove_file(&stage_path);
            ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("Failed committing initial sync file: {}", e),
                retryable: false,
                retry_after_ms: None,
            }
        })?;
        return Ok(PeriodicSyncOutcome {
            sync_id: req.sync_id,
            url_redacted,
            target_path: target_str,
            action: PeriodicSyncAction::InitialDownloaded,
            remote_status,
            new_validator: Some(remote_validator),
            new_sha256: Some(new_sha),
            backup_path: None,
            bytes_transferred: bytes,
            message: format!("Initial sync downloaded ({} B)", bytes),
        });
    }

    if !remote_validator.can_resume_reliably() {
        return Ok(PeriodicSyncOutcome {
            sync_id: req.sync_id,
            url_redacted,
            target_path: target_str,
            action: PeriodicSyncAction::SkippedWeakValidator,
            remote_status,
            new_validator: Some(remote_validator),
            new_sha256: None,
            backup_path: None,
            bytes_transferred: 0,
            message: "Remote lacks strong ETag/Length validator; skipped overwriting local file"
                .to_string(),
        });
    }

    if req
        .last_validator
        .as_ref()
        .is_some_and(|lv| lv.matches(&remote_validator))
    {
        return Ok(PeriodicSyncOutcome {
            sync_id: req.sync_id,
            url_redacted,
            target_path: target_str,
            action: PeriodicSyncAction::UnchangedSkip,
            remote_status,
            new_validator: Some(remote_validator),
            new_sha256: req.last_sha256,
            backup_path: None,
            bytes_transferred: 0,
            message: "Remote validator unchanged; skipped transfer".to_string(),
        });
    }

    let current_local_sha = hash_file_streaming(&req.target_path)?;
    let (bytes, new_sha) = download_to_stage_file(&client, &eff_url, &stage_path).await?;
    let local_modified = req
        .last_sha256
        .as_deref()
        .is_some_and(|prev| prev != current_local_sha);

    if local_modified {
        let conflict_path = PathBuf::from(format!("{}.conflict.bak", target_str));
        let _ = fs::remove_file(&conflict_path);
        fs::rename(&stage_path, &conflict_path).map_err(|e| {
            let _ = fs::remove_file(&stage_path);
            ErrorDetail {
                code: ErrorCode::InternalError,
                message: format!("Failed saving conflict backup: {}", e),
                retryable: false,
                retry_after_ms: None,
            }
        })?;
        return Ok(PeriodicSyncOutcome {
            sync_id: req.sync_id,
            url_redacted,
            target_path: target_str,
            action: PeriodicSyncAction::ConflictPreservedLocal,
            remote_status,
            new_validator: Some(remote_validator),
            new_sha256: Some(new_sha),
            backup_path: Some(conflict_path.to_string_lossy().to_string()),
            bytes_transferred: bytes,
            message: "Local edits detected; preserved local file and saved remote update to .conflict.bak".to_string(),
        });
    }

    let prev_backup = PathBuf::from(format!("{}.prev.bak", target_str));
    fs::copy(&req.target_path, &prev_backup).map_err(|e| {
        let _ = fs::remove_file(&stage_path);
        ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed creating .prev.bak backup before replace: {}", e),
            retryable: false,
            retry_after_ms: None,
        }
    })?;
    fs::rename(&stage_path, &req.target_path).map_err(|e| {
        let _ = fs::remove_file(&stage_path);
        ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed committing updated sync file: {}", e),
            retryable: false,
            retry_after_ms: None,
        }
    })?;

    Ok(PeriodicSyncOutcome {
        sync_id: req.sync_id,
        url_redacted,
        target_path: target_str,
        action: PeriodicSyncAction::UpdatedWithBackup,
        remote_status,
        new_validator: Some(remote_validator),
        new_sha256: Some(new_sha),
        backup_path: Some(prev_backup.to_string_lossy().to_string()),
        bytes_transferred: bytes,
        message: format!("Updated local file from remote ({} B) with .prev.bak", bytes),
    })
}
