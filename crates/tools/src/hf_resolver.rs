//! Pure-Rust Hugging Face Hub URL parser, Tree API resolver, path-safety validator, and glob filter.
//! Zero external Python / `huggingface-cli` dependency.

use mdm_ipc::{ErrorCode, ErrorDetail};
use serde::{Deserialize, Serialize};
use url::Url;

pub const DEFAULT_HF_ENDPOINT: &str = "https://huggingface.co";
pub const HF_MIRROR_ENDPOINT: &str = "https://hf-mirror.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HfRepoType {
    Model,
    Dataset,
    Space,
}

impl HfRepoType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Dataset => "dataset",
            Self::Space => "space",
        }
    }

    pub fn api_segment(self) -> &'static str {
        match self {
            Self::Model => "models",
            Self::Dataset => "datasets",
            Self::Space => "spaces",
        }
    }

    pub fn resolve_prefix(self) -> &'static str {
        match self {
            Self::Model => "",
            Self::Dataset => "datasets/",
            Self::Space => "spaces/",
        }
    }

    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dataset" | "datasets" => Self::Dataset,
            "space" | "spaces" => Self::Space,
            _ => Self::Model,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HfTarget {
    pub repo_id: String,
    pub repo_type: HfRepoType,
    pub revision: String,
    pub endpoint: String,
    pub subpath: Option<String>,
    pub single_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HfRemoteFile {
    pub path: String,
    pub size_bytes: u64,
    pub lfs_sha256: Option<String>,
    pub download_url: String,
}

/// Validates a repository-relative path returned by the Hub API to prevent path traversal.
pub fn validate_hf_rel_path(rel_path: &str) -> Result<(), ErrorDetail> {
    let bad = |msg: &str| ErrorDetail {
        code: ErrorCode::InvalidRequest,
        message: format!("Unsafe Hugging Face file path '{}': {}", rel_path, msg),
        retryable: false,
        retry_after_ms: None,
    };
    if rel_path.is_empty() {
        return Err(bad("empty path"));
    }
    if rel_path.starts_with('/') || rel_path.starts_with('\\') {
        return Err(bad("absolute path forbidden"));
    }
    if rel_path.chars().any(|c| c.is_control() || c == ':') {
        return Err(bad("control char or drive letter forbidden"));
    }
    for part in rel_path.split(['/', '\\']) {
        if part == ".." {
            return Err(bad("parent directory traversal forbidden"));
        }
    }
    Ok(())
}

/// Validates an HF endpoint URL (`https://...`, or `http://127.0.0.1:...` / `http://localhost:...` for local tests).
pub fn validate_hf_endpoint(raw: &str) -> Result<String, ErrorDetail> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed).map_err(|e| ErrorDetail {
        code: ErrorCode::InvalidRequest,
        message: format!("Invalid Hugging Face endpoint URL: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let is_loopback_http = parsed.scheme() == "http"
        && matches!(
            parsed.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("::1")
        );
    if parsed.scheme() != "https" && !is_loopback_http {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Hugging Face endpoint must use https:// (http:// only permitted on loopback)"
                .to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    Ok(trimmed.to_string())
}

/// Returns true if `url` points to a Hugging Face shorthand or known Hub host.
pub fn is_huggingface_url(raw: &str) -> bool {
    let s = raw.trim();
    if s.starts_with("hf://") {
        return true;
    }
    let Ok(parsed) = Url::parse(s) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    host == "huggingface.co"
        || host.ends_with(".huggingface.co")
        || host == "hf-mirror.com"
        || host.ends_with(".hf-mirror.com")
}

/// Parses `hf://` shorthands and `https://huggingface.co` / `https://hf-mirror.com` URLs.
pub fn parse_hf_target(input: &str, default_endpoint: &str) -> Option<HfTarget> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let fallback_ep = default_endpoint.trim().trim_end_matches('/');
    let fallback_ep = if fallback_ep.is_empty() {
        DEFAULT_HF_ENDPOINT
    } else {
        fallback_ep
    };

    if let Some(rest) = trimmed.strip_prefix("hf://") {
        let (path_part, rev_part) = match rest.split_once('@') {
            Some((p, r)) => (p.trim_matches('/'), r.trim()),
            None => (rest.trim_matches('/'), "main"),
        };
        let rev = if rev_part.is_empty() {
            "main".to_string()
        } else {
            rev_part.to_string()
        };
        let segs: Vec<&str> = path_part.split('/').filter(|s| !s.is_empty()).collect();
        let (repo_type, idx) = match segs.first().copied() {
            Some("datasets") => (HfRepoType::Dataset, 1),
            Some("spaces") => (HfRepoType::Space, 1),
            Some("models") => (HfRepoType::Model, 1),
            _ => (HfRepoType::Model, 0),
        };
        if segs.len() < idx + 2 {
            return None;
        }
        let repo_id = format!("{}/{}", segs[idx], segs[idx + 1]);
        let subpath = if segs.len() > idx + 2 {
            Some(segs[idx + 2..].join("/"))
        } else {
            None
        };
        return Some(HfTarget {
            repo_id,
            repo_type,
            revision: rev,
            endpoint: fallback_ep.to_string(),
            subpath,
            single_file: false,
        });
    }

    if let Ok(parsed) = Url::parse(trimmed) {
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let is_known_hub = host == "huggingface.co"
            || host == "www.huggingface.co"
            || host == "hf-mirror.com"
            || host == "www.hf-mirror.com";
        if !is_known_hub {
            return None;
        }
        let endpoint = format!(
            "{}://{}{}",
            parsed.scheme(),
            host,
            parsed.port().map(|p| format!(":{}", p)).unwrap_or_default()
        );
        let segs: Vec<&str> = parsed
            .path_segments()
            .map(|it| it.filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let (repo_type, idx) = match segs.first().copied() {
            Some("datasets") => (HfRepoType::Dataset, 1),
            Some("spaces") => (HfRepoType::Space, 1),
            _ => (HfRepoType::Model, 0),
        };
        if segs.len() < idx + 2 {
            return None;
        }
        let repo_id = format!("{}/{}", segs[idx], segs[idx + 1]);
        let (revision, subpath, single_file) = match segs.get(idx + 2).copied() {
            Some("tree") if segs.len() >= idx + 4 => {
                let rev = segs[idx + 3].to_string();
                let sp = if segs.len() > idx + 4 {
                    Some(segs[idx + 4..].join("/"))
                } else {
                    None
                };
                (rev, sp, false)
            }
            Some("blob") | Some("resolve") if segs.len() >= idx + 5 => {
                let rev = segs[idx + 3].to_string();
                let sp = Some(segs[idx + 4..].join("/"));
                (rev, sp, true)
            }
            _ => ("main".to_string(), None, false),
        };
        return Some(HfTarget {
            repo_id,
            repo_type,
            revision,
            endpoint,
            subpath,
            single_file,
        });
    }

    // Bare `org/repo` shorthand (used by `rushdrop-cli hf inspect Qwen/Model`)
    let segs: Vec<&str> = trimmed.trim_matches('/').split('/').collect();
    if segs.len() == 2 && !segs[0].is_empty() && !segs[1].is_empty() && !trimmed.contains(' ') {
        return Some(HfTarget {
            repo_id: format!("{}/{}", segs[0], segs[1]),
            repo_type: HfRepoType::Model,
            revision: "main".to_string(),
            endpoint: fallback_ep.to_string(),
            subpath: None,
            single_file: false,
        });
    }
    None
}

/// Builds a direct download URL for a file inside an HF repository.
pub fn build_hf_resolve_url(
    endpoint: &str,
    repo_type: HfRepoType,
    repo_id: &str,
    revision: &str,
    rel_path: &str,
) -> String {
    let ep = endpoint.trim().trim_end_matches('/');
    let encoded_path = rel_path
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let encoded_rev = encode_path_segment(revision);
    format!(
        "{}/{}{}/resolve/{}/{}?download=true",
        ep,
        repo_type.resolve_prefix(),
        repo_id,
        encoded_rev,
        encoded_path
    )
}

fn encode_path_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Case-insensitive wildcard matcher supporting `*` and `?`.
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Filters HF files using include/exclude globs (matching basename or full relative path).
/// Always excludes `.gitattributes` unless explicitly matched by `include_globs`.
pub fn filter_hf_files(
    files: Vec<HfRemoteFile>,
    include_globs: &[String],
    exclude_globs: &[String],
) -> Vec<HfRemoteFile> {
    files
        .into_iter()
        .filter(|f| {
            let basename = f.path.rsplit('/').next().unwrap_or(f.path.as_str());
            if include_globs.is_empty() && basename.eq_ignore_ascii_case(".gitattributes") {
                return false;
            }
            if !include_globs.is_empty()
                && !include_globs
                    .iter()
                    .any(|g| glob_match_ci(g, basename) || glob_match_ci(g, &f.path))
            {
                return false;
            }
            if exclude_globs
                .iter()
                .any(|g| glob_match_ci(g, basename) || glob_match_ci(g, &f.path))
            {
                return false;
            }
            true
        })
        .collect()
}

/// Queries the Hugging Face Hub Tree API and validates every returned relative path.
pub async fn fetch_hf_repo_files(
    target: &HfTarget,
    hf_token: Option<&str>,
    network_mode: &str,
    proxy_url: Option<&str>,
) -> Result<Vec<HfRemoteFile>, ErrorDetail> {
    let endpoint = validate_hf_endpoint(&target.endpoint)?;
    let mut api_url = format!(
        "{}/api/{}/{}/tree/{}",
        endpoint,
        target.repo_type.api_segment(),
        target.repo_id,
        encode_path_segment(&target.revision)
    );
    if !target.single_file
        && let Some(ref sp) = target.subpath
        && !sp.trim().is_empty()
    {
        let enc = sp
            .trim_matches('/')
            .split('/')
            .map(encode_path_segment)
            .collect::<Vec<_>>()
            .join("/");
        api_url.push('/');
        api_url.push_str(&enc);
    }
    api_url.push_str("?recursive=1");

    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(30));
    match network_mode.trim().to_ascii_lowercase().as_str() {
        "direct" => builder = builder.no_proxy(),
        "manual" | "proxy" => {
            let Some(p) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: "Manual network mode requires a valid proxy URL".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                });
            };
            let norm = mdm_engine::normalize_proxy_url_for_remote_dns(p);
            let proxy = reqwest::Proxy::all(&norm).map_err(|e| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("Invalid proxy URL: {}", e),
                retryable: false,
                retry_after_ms: None,
            })?;
            builder = builder.no_proxy().proxy(proxy);
        }
        _ => {}
    }
    let client = builder.build().map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to build HF HTTP client: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;

    let mut req = client.get(&api_url).header("User-Agent", "RushDrop/0.7");
    if let Some(tok) = hf_token.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("Authorization", format!("Bearer {}", tok));
    }
    let resp = req.send().await.map_err(|e| ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Hugging Face Tree API request failed: {}", e),
        retryable: true,
        retry_after_ms: Some(2000),
    })?;
    let status = resp.status().as_u16();
    match status {
        401 => {
            return Err(ErrorDetail {
                code: ErrorCode::AuthRequired,
                message: "该模型需要 Hugging Face 访问令牌，请在设置或 `rushdrop-cli hf token set` 中配置"
                    .to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        403 => {
            return Err(ErrorDetail {
                code: ErrorCode::AuthRejected,
                message: "访问被拒（Gated 模型需先在 Hugging Face 网页同意许可协议，或当前 Token 权限不足）"
                    .to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        404 => {
            return Err(ErrorDetail {
                code: ErrorCode::NotFound,
                message: format!(
                    "Hugging Face 仓库或版本不存在: {}@{}",
                    target.repo_id, target.revision
                ),
                retryable: false,
                retry_after_ms: None,
            });
        }
        s if s >= 400 => {
            return Err(ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("Hugging Face Tree API returned HTTP {}", s),
                retryable: s >= 500 || s == 429,
                retry_after_ms: Some(2000),
            });
        }
        _ => {}
    }

    let entries: Vec<serde_json::Value> = resp.json().await.map_err(|e| ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Failed to parse Hugging Face Tree API JSON: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;

    let mut files = Vec::new();
    for entry in entries {
        if entry.get("type").and_then(|v| v.as_str()) != Some("file") {
            continue;
        }
        let Some(rel_path) = entry.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        validate_hf_rel_path(rel_path)?;
        if target.single_file
            && let Some(ref want) = target.subpath
            && rel_path != want
        {
            continue;
        }
        let lfs = entry.get("lfs");
        let size_bytes = lfs
            .and_then(|l| l.get("size"))
            .and_then(|v| v.as_u64())
            .or_else(|| entry.get("size").and_then(|v| v.as_u64()))
            .unwrap_or(0);
        let lfs_sha256 = lfs
            .and_then(|l| l.get("oid"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        let download_url = build_hf_resolve_url(
            &endpoint,
            target.repo_type,
            &target.repo_id,
            &target.revision,
            rel_path,
        );
        files.push(HfRemoteFile {
            path: rel_path.to_string(),
            size_bytes,
            lfs_sha256,
            download_url,
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hf_shorthands_and_urls() {
        let t1 = parse_hf_target("hf://Qwen/Qwen2.5-7B-Instruct-GGUF@v1", HF_MIRROR_ENDPOINT)
            .unwrap();
        assert_eq!(t1.repo_id, "Qwen/Qwen2.5-7B-Instruct-GGUF");
        assert_eq!(t1.repo_type, HfRepoType::Model);
        assert_eq!(t1.revision, "v1");
        assert_eq!(t1.endpoint, HF_MIRROR_ENDPOINT);

        let t2 = parse_hf_target(
            "https://huggingface.co/datasets/org/ds/tree/main/sub",
            DEFAULT_HF_ENDPOINT,
        )
        .unwrap();
        assert_eq!(t2.repo_type, HfRepoType::Dataset);
        assert_eq!(t2.repo_id, "org/ds");
        assert_eq!(t2.subpath.as_deref(), Some("sub"));
        assert!(!t2.single_file);

        let t3 = parse_hf_target(
            "https://hf-mirror.com/org/model/blob/main/model-Q4_K_M.gguf",
            DEFAULT_HF_ENDPOINT,
        )
        .unwrap();
        assert_eq!(t3.endpoint, "https://hf-mirror.com");
        assert!(t3.single_file);
        assert_eq!(t3.subpath.as_deref(), Some("model-Q4_K_M.gguf"));
    }

    #[test]
    fn rejects_traversal_paths_and_filters_globs() {
        assert!(validate_hf_rel_path("../evil.bin").is_err());
        assert!(validate_hf_rel_path("/etc/passwd").is_err());
        assert!(validate_hf_rel_path("C:\\evil.bin").is_err());
        assert!(validate_hf_rel_path("weights/model.safetensors").is_ok());

        let sample = vec![
            HfRemoteFile {
                path: ".gitattributes".to_string(),
                size_bytes: 100,
                lfs_sha256: None,
                download_url: "u0".to_string(),
            },
            HfRemoteFile {
                path: "qwen-Q4_K_M.gguf".to_string(),
                size_bytes: 1024,
                lfs_sha256: None,
                download_url: "u1".to_string(),
            },
            HfRemoteFile {
                path: "qwen-F16.gguf".to_string(),
                size_bytes: 4096,
                lfs_sha256: None,
                download_url: "u2".to_string(),
            },
        ];
        let filtered = filter_hf_files(sample.clone(), &["*Q4_K_M*.gguf".to_string()], &[]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].path, "qwen-Q4_K_M.gguf");

        let default_filtered = filter_hf_files(sample, &[], &[]);
        assert_eq!(default_filtered.len(), 2);
    }
}
