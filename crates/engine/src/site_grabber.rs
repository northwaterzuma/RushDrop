use crate::transfer::pooled_general_http_client;
use mdm_ipc::{ErrorCode, ErrorDetail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

pub const MAX_GRABBER_DEPTH: u8 = 5;
pub const MAX_GRABBER_PAGES: usize = 500;
pub const MAX_GRABBER_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
const MAX_REDIRECTS_PER_URL: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrabberRequest {
    pub project_id: String,
    pub start_url: String,
    pub output_dir: PathBuf,
    pub same_site_only: bool,
    pub max_depth: u8,
    pub max_pages: usize,
    pub max_total_bytes: u64,
    pub allowed_extensions: Vec<String>,
    pub allow_explicit_lan: bool,
    pub rewrite_offline_links: bool,
    pub network_mode: String,
    pub proxy_url: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabbedAssetRecord {
    pub url_redacted: String,
    pub local_rel_path: String,
    pub local_abs_path: String,
    pub depth: u8,
    pub status_code: u16,
    pub bytes: u64,
    pub content_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrabberRunSummary {
    pub project_id: String,
    pub start_url_redacted: String,
    pub output_dir: String,
    pub pages_crawled: usize,
    pub files_saved: usize,
    pub skipped_urls: usize,
    pub total_bytes: u64,
    pub truncated_by_limit: bool,
    pub assets: Vec<GrabbedAssetRecord>,
    pub errors: Vec<String>,
}

/// Enforces http/https only, blocks cloud metadata endpoints unconditionally, and blocks loopback unless `allow_explicit_lan` is set.
pub fn validate_grabber_url(raw_url: &str, allow_explicit_lan: bool) -> Result<Url, ErrorDetail> {
    let parsed = Url::parse(raw_url.trim()).map_err(|_| ErrorDetail {
        code: ErrorCode::InvalidRequest,
        message: format!("Invalid URL: {}", mdm_ipc::redact_sensitive_url(raw_url)),
        retryable: false,
        retry_after_ms: None,
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ErrorDetail {
            code: ErrorCode::PermissionDenied,
            message: format!("Disallowed scheme in grabber: {}", parsed.scheme()),
            retryable: false,
            retry_after_ms: None,
        });
    }
    let host_raw = parsed.host_str().unwrap_or("");
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Missing host in URL".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if host == "metadata.google.internal"
        || host == "169.254.169.254"
        || host.starts_with("169.254.")
        || host.starts_with("fe80:")
    {
        return Err(ErrorDetail {
            code: ErrorCode::PermissionDenied,
            message: format!("Blocked link-local/metadata host in site grabber: {}", host),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if !allow_explicit_lan {
        let is_loopback_ip = host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback() || ip.is_unspecified())
            .unwrap_or(false);
        if is_loopback_ip
            || host == "localhost"
            || host.starts_with("127.")
            || host == "0.0.0.0"
            || host == "::1"
        {
            return Err(ErrorDetail {
                code: ErrorCode::PermissionDenied,
                message: format!(
                    "Blocked loopback/unspecified host in site grabber: {}",
                    host
                ),
                retryable: false,
                retry_after_ms: None,
            });
        }
    }
    Ok(parsed)
}

/// Extracts `href` and `src` attribute values from static HTML without running scripts.
pub fn extract_html_links(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rem = &html[i..];
        let matched_len = if rem.len() >= 4 && rem[..4].eq_ignore_ascii_case("href") {
            Some(4)
        } else if rem.len() >= 3 && rem[..3].eq_ignore_ascii_case("src") {
            Some(3)
        } else {
            None
        };
        if let Some(attr_len) = matched_len {
            let boundary_ok = i == 0
                || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_' && bytes[i - 1] != b'-';
            if boundary_ok {
                let mut j = i + attr_len;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let quote = bytes[j];
                        let val_start = j + 1;
                        if let Some(rel_end) = bytes[val_start..].iter().position(|&b| b == quote) {
                            let raw_val = html[val_start..val_start + rel_end].trim();
                            if !raw_val.is_empty() {
                                out.push(raw_val.to_string());
                            }
                            i = val_start + rel_end + 1;
                            continue;
                        }
                    }
                }
            }
        }
        i += html[i..].chars().next().map(char::len_utf8).unwrap_or(1);
    }
    out
}

fn sanitize_path_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Maps a crawled URL + Content-Type into a traversal-free relative POSIX path beneath `output_dir`.
pub fn url_to_safe_local_rel_path(url: &Url, content_type: &str) -> String {
    let raw_path = url.path();
    let mut parts: Vec<String> = raw_path
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .map(sanitize_path_segment)
        .collect();
    if parts.is_empty() || raw_path.ends_with('/') {
        parts.push("index.html".to_string());
    }
    let is_html = content_type.to_ascii_lowercase().contains("text/html")
        || content_type
            .to_ascii_lowercase()
            .contains("application/xhtml+xml");
    if let Some(last) = parts.last_mut() {
        if let Some(q) = url.query().filter(|q| !q.is_empty()) {
            let hash8: String = hex::encode(Sha256::digest(q.as_bytes()))
                .chars()
                .take(8)
                .collect();
            match last.rsplit_once('.') {
                Some((stem, ext)) => *last = format!("{}_{}.{}", stem, hash8, ext),
                None => *last = format!("{}_{}", last, hash8),
            }
        }
        if is_html && !last.contains('.') {
            last.push_str(".html");
        }
    }
    parts.join("/")
}

pub fn compute_relative_link(from_html_rel: &str, to_asset_rel: &str) -> String {
    let from_dir_parts: Vec<&str> = match from_html_rel.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir.split('/').collect(),
        _ => Vec::new(),
    };
    let to_parts: Vec<&str> = to_asset_rel.split('/').filter(|s| !s.is_empty()).collect();
    let mut common = 0usize;
    while common < from_dir_parts.len()
        && common < to_parts.len()
        && from_dir_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut rel_parts = Vec::new();
    for _ in common..from_dir_parts.len() {
        rel_parts.push("..");
    }
    for part in &to_parts[common..] {
        rel_parts.push(*part);
    }
    if rel_parts.is_empty() {
        to_asset_rel.to_string()
    } else {
        rel_parts.join("/")
    }
}

fn extension_allowed(url: &Url, content_type: &str, allowed_extensions: &[String]) -> bool {
    if allowed_extensions.is_empty() {
        return true;
    }
    let lower_ct = content_type.to_ascii_lowercase();
    if lower_ct.contains("text/html") || lower_ct.contains("application/xhtml+xml") {
        return true;
    }
    let ext = url
        .path()
        .rsplit('/')
        .next()
        .and_then(|seg| seg.rsplit_once('.'))
        .map(|(_, e)| e.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if ext.is_empty() {
        return false;
    }
    allowed_extensions
        .iter()
        .any(|allowed| allowed.trim().trim_start_matches('.').eq_ignore_ascii_case(&ext))
}

fn write_atomic_bytes(dest_path: &Path, data: &[u8]) -> Result<(), ErrorDetail> {
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed creating grabber directory {}: {}", parent.display(), e),
            retryable: false,
            retry_after_ms: None,
        })?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = dest_path.with_extension(format!("grab.{}.{}.part", std::process::id(), stamp));
    {
        let mut f = File::create(&temp).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed creating staged asset: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
        f.write_all(data).map_err(|e| ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed writing staged asset: {}", e),
            retryable: false,
            retry_after_ms: None,
        })?;
    }
    fs::rename(&temp, dest_path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed committing grabbed asset: {}", e),
            retryable: false,
            retry_after_ms: None,
        }
    })?;
    Ok(())
}

struct PendingHtmlRewrite {
    abs_path: PathBuf,
    rel_path: String,
    html_text: String,
    discovered: Vec<(String, String)>, // (raw_attr_value, resolved_url)
}

/// Crawls static HTML links using bounded BFS depth/page/byte limits, atomic file writes,
/// SSRF checks, proxy policy enforcement, and optional offline relative link rewriting.
pub async fn execute_site_grab(req: GrabberRequest) -> Result<GrabberRunSummary, ErrorDetail> {
    let root_url = validate_grabber_url(&req.start_url, req.allow_explicit_lan)?;
    let max_depth = req.max_depth.min(MAX_GRABBER_DEPTH);
    let max_pages = req.max_pages.clamp(1, MAX_GRABBER_PAGES);
    let max_total_bytes = if req.max_total_bytes == 0 {
        MAX_GRABBER_TOTAL_BYTES
    } else {
        req.max_total_bytes.min(MAX_GRABBER_TOTAL_BYTES)
    };
    let timeout = Duration::from_millis(req.timeout_ms.clamp(200, 120_000));
    let client = pooled_general_http_client(
        &req.network_mode,
        req.proxy_url.as_deref(),
        Some(timeout.as_millis() as u64),
        false,
    )?;

    fs::create_dir_all(&req.output_dir).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to create grabber output dir: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;

    let mut summary = GrabberRunSummary {
        project_id: req.project_id.clone(),
        start_url_redacted: mdm_ipc::redact_sensitive_url(root_url.as_str()),
        output_dir: req.output_dir.to_string_lossy().to_string(),
        pages_crawled: 0,
        files_saved: 0,
        skipped_urls: 0,
        total_bytes: 0,
        truncated_by_limit: false,
        assets: Vec::new(),
        errors: Vec::new(),
    };

    let mut visited: HashSet<String> = HashSet::new();
    let mut queued_set: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(Url, u8)> = VecDeque::new();
    let mut start_norm = root_url.clone();
    start_norm.set_fragment(None);
    queued_set.insert(start_norm.to_string());
    queue.push_back((start_norm, 0));

    const MAX_CONCURRENT_GRAB: usize = 8;

    let mut url_to_local_rel: HashMap<String, String> = HashMap::new();
    let mut html_pages: Vec<PendingHtmlRewrite> = Vec::new();
    let mut in_flight = tokio::task::JoinSet::new();

    enum GrabFetchOutcome {
        Saved {
            key: String,
            canonical: Url,
            depth: u8,
            status: u16,
            content_type: String,
            body_bytes: Vec<u8>,
            skipped_redirects: usize,
        },
        Skipped {
            skipped_redirects: usize,
        },
        Failed {
            err: String,
        },
    }

    let spawn_fetch = |js: &mut tokio::task::JoinSet<GrabFetchOutcome>,
                       client: reqwest::Client,
                       root_host: Option<String>,
                       same_site_only: bool,
                       allow_lan: bool,
                       allowed_extensions: Vec<String>,
                       url: Url,
                       depth: u8| {
        js.spawn(async move {
            let key = url.to_string();
            let mut current = url;
            let mut final_resp = None;
            let mut skipped_redirects = 0usize;
            for _ in 0..=MAX_REDIRECTS_PER_URL {
                match client.get(current.as_str()).send().await {
                    Ok(resp) => {
                        let st = resp.status().as_u16();
                        if matches!(st, 301 | 302 | 303 | 307 | 308) {
                            let Some(loc) = resp
                                .headers()
                                .get(reqwest::header::LOCATION)
                                .and_then(|v| v.to_str().ok())
                            else {
                                break;
                            };
                            let Ok(mut next) = current.join(loc) else {
                                break;
                            };
                            next.set_fragment(None);
                            if validate_grabber_url(next.as_str(), allow_lan).is_err()
                                || (same_site_only && next.host_str() != root_host.as_deref())
                            {
                                skipped_redirects += 1;
                                final_resp = None;
                                break;
                            }
                            current = next;
                            continue;
                        }
                        final_resp = Some(resp);
                        break;
                    }
                    Err(e) => {
                        return GrabFetchOutcome::Failed {
                            err: format!(
                                "{}: {}",
                                mdm_ipc::redact_sensitive_url(current.as_str()),
                                e
                            ),
                        };
                    }
                }
            }

            let Some(resp) = final_resp else {
                return GrabFetchOutcome::Skipped { skipped_redirects };
            };
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .split(';')
                .next()
                .unwrap_or("application/octet-stream")
                .trim()
                .to_string();

            if status != 200 {
                return GrabFetchOutcome::Failed {
                    err: format!(
                        "HTTP {} for {}",
                        status,
                        mdm_ipc::redact_sensitive_url(current.as_str())
                    ),
                };
            }
            if !extension_allowed(&current, &content_type, &allowed_extensions) {
                return GrabFetchOutcome::Skipped {
                    skipped_redirects: skipped_redirects + 1,
                };
            }
            let Ok(body_bytes) = resp.bytes().await else {
                return GrabFetchOutcome::Failed {
                    err: format!(
                        "Failed reading response body for {}",
                        mdm_ipc::redact_sensitive_url(current.as_str())
                    ),
                };
            };
            GrabFetchOutcome::Saved {
                key,
                canonical: current,
                depth,
                status,
                content_type,
                body_bytes: body_bytes.to_vec(),
                skipped_redirects,
            }
        });
    };

    let root_host = root_url.host_str().map(str::to_string);
    while !queue.is_empty() || !in_flight.is_empty() {
        while in_flight.len() < MAX_CONCURRENT_GRAB
            && summary.files_saved + in_flight.len() < max_pages
            && summary.total_bytes < max_total_bytes
        {
            let Some((url, depth)) = queue.pop_front() else {
                break;
            };
            if !visited.insert(url.to_string()) {
                continue;
            }
            spawn_fetch(
                &mut in_flight,
                client.clone(),
                root_host.clone(),
                req.same_site_only,
                req.allow_explicit_lan,
                req.allowed_extensions.clone(),
                url,
                depth,
            );
        }

        if summary.files_saved >= max_pages || summary.total_bytes >= max_total_bytes {
            summary.truncated_by_limit = true;
            if in_flight.is_empty() {
                break;
            }
        }

        let Some(joined) = in_flight.join_next().await else {
            break;
        };
        let outcome = match joined {
            Ok(o) => o,
            Err(e) => {
                summary.errors.push(format!("Grabber task failed: {}", e));
                continue;
            }
        };
        match outcome {
            GrabFetchOutcome::Skipped { skipped_redirects } => {
                summary.skipped_urls += skipped_redirects;
            }
            GrabFetchOutcome::Failed { err } => {
                summary.errors.push(err);
            }
            GrabFetchOutcome::Saved {
                key,
                canonical: current,
                depth,
                status,
                content_type,
                body_bytes,
                skipped_redirects,
            } => {
                summary.skipped_urls += skipped_redirects;
                if summary.files_saved >= max_pages {
                    summary.truncated_by_limit = true;
                    continue;
                }
                let body_len = body_bytes.len() as u64;
                if summary.total_bytes.saturating_add(body_len) > max_total_bytes {
                    summary.truncated_by_limit = true;
                    summary.skipped_urls += 1;
                    continue;
                }

                let local_rel = url_to_safe_local_rel_path(&current, &content_type);
                let mut local_abs = req.output_dir.clone();
                for seg in local_rel.split('/') {
                    local_abs.push(seg);
                }
                write_atomic_bytes(&local_abs, &body_bytes)?;

                let is_html = content_type.eq_ignore_ascii_case("text/html")
                    || content_type.eq_ignore_ascii_case("application/xhtml+xml");
                if is_html {
                    summary.pages_crawled += 1;
                }
                summary.files_saved += 1;
                summary.total_bytes += body_len;

                let canonical_str = current.to_string();
                url_to_local_rel.insert(key, local_rel.clone());
                url_to_local_rel.insert(canonical_str.clone(), local_rel.clone());

                summary.assets.push(GrabbedAssetRecord {
                    url_redacted: mdm_ipc::redact_sensitive_url(&canonical_str),
                    local_rel_path: local_rel.clone(),
                    local_abs_path: local_abs.to_string_lossy().to_string(),
                    depth,
                    status_code: status,
                    bytes: body_len,
                    content_type: content_type.clone(),
                });

                if is_html {
                    let html_text = String::from_utf8_lossy(&body_bytes).to_string();
                    let raw_links = extract_html_links(&html_text);
                    let mut discovered = Vec::new();
                    for raw_href in raw_links {
                        let Ok(mut resolved) = current.join(&raw_href) else {
                            continue;
                        };
                        resolved.set_fragment(None);
                        let resolved_str = resolved.to_string();
                        if validate_grabber_url(&resolved_str, req.allow_explicit_lan).is_err() {
                            summary.skipped_urls += 1;
                            continue;
                        }
                        if req.same_site_only && resolved.host_str() != root_url.host_str() {
                            summary.skipped_urls += 1;
                            continue;
                        }
                        discovered.push((raw_href, resolved_str.clone()));
                        if depth < max_depth
                            && !visited.contains(&resolved_str)
                            && !queued_set.contains(&resolved_str)
                            && visited.len() + queue.len() < max_pages * 4
                        {
                            queued_set.insert(resolved_str);
                            queue.push_back((resolved, depth + 1));
                        }
                    }
                    if req.rewrite_offline_links {
                        html_pages.push(PendingHtmlRewrite {
                            abs_path: local_abs,
                            rel_path: local_rel,
                            html_text,
                            discovered,
                        });
                    }
                }
            }
        }
    }

    if req.rewrite_offline_links {
        for page in html_pages {
            let mut rewritten = page.html_text.clone();
            for (raw_attr, resolved_url) in page.discovered {
                if let Some(target_rel) = url_to_local_rel.get(&resolved_url) {
                    let rel_href = compute_relative_link(&page.rel_path, target_rel);
                    for attr in ["href", "src"] {
                        rewritten = rewritten.replace(
                            &format!("{}=\"{}\"", attr, raw_attr),
                            &format!("{}=\"{}\"", attr, rel_href),
                        );
                        rewritten = rewritten.replace(
                            &format!("{}='{}'", attr, raw_attr),
                            &format!("{}='{}'", attr, rel_href),
                        );
                    }
                }
            }
            if rewritten != page.html_text {
                let bytes = rewritten.into_bytes();
                let new_len = bytes.len() as u64;
                write_atomic_bytes(&page.abs_path, &bytes)?;
                if let Some(asset) = summary
                    .assets
                    .iter_mut()
                    .find(|a| a.local_rel_path == page.rel_path)
                {
                    summary.total_bytes = summary.total_bytes - asset.bytes + new_len;
                    asset.bytes = new_len;
                }
            }
        }
    }

    Ok(summary)
}
