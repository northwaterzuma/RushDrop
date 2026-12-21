//! Controlled ComponentSet manager for yt-dlp, yt-dlp-ejs, Deno, FFmpeg, and ffprobe.

use mdm_ipc::{ErrorCode, ErrorDetail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

const STREAM_HASH_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentEntry {
    pub id: String,
    pub role: String,
    pub version: Option<String>,
    pub sha256: Option<String>,
    pub relative_executable: Option<String>,
    pub compatibility_verified: bool,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentLockManifest {
    pub schema_version: u32,
    pub project: String,
    pub component_set_id: Option<String>,
    pub status: String,
    pub platform_triple: String,
    pub components: Vec<ComponentEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedFileDigest {
    len: u64,
    modified_ns: u128,
    sha256: String,
}

/// Process-lifetime metadata cache avoiding repeated 200 MB full-file SHA-256 reads
/// on every download start while still invalidating whenever file length or mtime changes.
#[derive(Debug, Default)]
pub struct ComponentVerificationCache {
    entries: Mutex<HashMap<PathBuf, CachedFileDigest>>,
    hash_computations: AtomicU64,
}

impl ComponentVerificationCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hash_computations(&self) -> u64 {
        self.hash_computations.load(Ordering::Relaxed)
    }

    fn verify_file_digest(&self, path: &Path) -> Result<String, ErrorDetail> {
        let meta = fs::metadata(path).map_err(|_| ErrorDetail {
            code: ErrorCode::ToolUnavailable,
            message: format!("Component binary not found at locked path: {}", path.display()),
            retryable: false,
            retry_after_ms: None,
        })?;
        let len = meta.len();
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        if modified_ns > 0 {
            let guard = self.entries.lock().unwrap();
            if let Some(cached) = guard.get(path) {
                if cached.len == len && cached.modified_ns == modified_ns {
                    return Ok(cached.sha256.clone());
                }
            }
        }

        let actual_sha = hash_file_streaming(path).map_err(|_| ErrorDetail {
            code: ErrorCode::ToolUnavailable,
            message: format!("Component binary not found at locked path: {}", path.display()),
            retryable: false,
            retry_after_ms: None,
        })?;
        self.hash_computations.fetch_add(1, Ordering::Relaxed);

        if modified_ns > 0 {
            let mut guard = self.entries.lock().unwrap();
            guard.insert(
                path.to_path_buf(),
                CachedFileDigest {
                    len,
                    modified_ns,
                    sha256: actual_sha.clone(),
                },
            );
        }
        Ok(actual_sha)
    }
}

/// Computes SHA-256 in bounded 64 KiB streaming chunks without loading entire binaries into RAM.
pub fn hash_file_streaming(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_HASH_BUFFER_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

impl ComponentLockManifest {
    /// Verifies that all required media components have non-null version and SHA-256 and match on-disk digests.
    /// Never falls back to system PATH and never executes unverified or null-hash binaries.
    pub fn verify_ready_for_execution(&self, install_root: &Path) -> Result<String, ErrorDetail> {
        let fresh_cache = ComponentVerificationCache::new();
        self.verify_ready_for_execution_cached(install_root, &fresh_cache)
    }

    /// Cached version of component verification using `(len, modified_ns)` metadata checks
    /// before falling back to 64 KiB streaming SHA-256 computation.
    pub fn verify_ready_for_execution_cached(
        &self,
        install_root: &Path,
        cache: &ComponentVerificationCache,
    ) -> Result<String, ErrorDetail> {
        if self.status == "unresolved_do_not_execute" {
            return Err(ErrorDetail {
                code: ErrorCode::ToolUnavailable,
                message: "COMPONENT_LOCK status is unresolved_do_not_execute; refusing to execute unverified external tools".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        let set_id = self.component_set_id.as_ref().ok_or_else(|| ErrorDetail {
            code: ErrorCode::ToolUnavailable,
            message: "Missing component_set_id in COMPONENT_LOCK".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?;

        for comp in &self.components {
            let (Some(ver), Some(exp_sha), Some(rel_path)) = (&comp.version, &comp.sha256, &comp.relative_executable) else {
                return Err(ErrorDetail {
                    code: ErrorCode::ToolUnavailable,
                    message: format!("Component '{}' is missing version, sha256, or executable path", comp.id),
                    retryable: false,
                    retry_after_ms: None,
                });
            };
            if ver.is_empty() || exp_sha.len() != 64 {
                return Err(ErrorDetail {
                    code: ErrorCode::ToolUnavailable,
                    message: format!("Component '{}' has invalid version or SHA-256 digest", comp.id),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
            if rel_path.contains("..") {
                return Err(ErrorDetail {
                    code: ErrorCode::PermissionDenied,
                    message: format!("Path traversal detected in component relative path: {}", rel_path),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
            let bin_path = install_root.join(rel_path);
            let actual_sha = cache.verify_file_digest(&bin_path)?;
            if &actual_sha != exp_sha {
                return Err(ErrorDetail {
                    code: ErrorCode::ToolUnavailable,
                    message: format!("SHA-256 mismatch for component '{}': expected {}, got {}", comp.id, exp_sha, actual_sha),
                    retryable: false,
                    retry_after_ms: None,
                });
            }
        }
        Ok(set_id.clone())
    }
}
