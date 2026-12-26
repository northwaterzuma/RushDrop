use crate::auth::should_forward_credentials_on_redirect;
use crate::http_validator::parse_content_range;
use crate::transfer::pooled_general_http_client;
use flate2::write::DeflateDecoder;
use mdm_ipc::{ErrorCode, ErrorDetail, sanitize_file_name};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

pub const MAX_CENTRAL_DIR_BYTES: u64 = 8 * 1024 * 1024; // 8 MiB
pub const MAX_PREVIEW_ENTRIES: usize = 10_000;
pub const MAX_COMPRESSION_RATIO: u64 = 200; // Zip bomb guard
pub const MAX_SELECTIVE_EXTRACT_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB cap for single-entry RAM/disk extraction

const TAIL_PROBE_BYTES: u64 = 65_557; // Max EOCD comment (65535) + EOCD (22)
const MAX_REDIRECTS: usize = 10;
const SIG_EOCD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const SIG_ZIP64_LOCATOR: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];
const SIG_ZIP64_EOCD: [u8; 4] = [0x50, 0x4b, 0x06, 0x06];
const SIG_CD_HEADER: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const SIG_LOCAL_HEADER: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipEntryPreview {
    pub name: String,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub is_encrypted: bool,
    pub compression_method: u16,
    #[serde(default)]
    pub crc32: u32,
    #[serde(default)]
    pub local_header_offset: u64,
    #[serde(default)]
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipPreviewResult {
    pub url_redacted: String,
    pub total_archive_bytes: u64,
    pub bytes_fetched: u64,
    pub is_zip64: bool,
    pub entry_count: usize,
    pub entries: Vec<ZipEntryPreview>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZipExtractResult {
    pub url_redacted: String,
    pub entry_name: String,
    pub output_path: String,
    pub compressed_bytes_fetched: u64,
    pub uncompressed_bytes: u64,
    pub crc32_hex: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy)]
struct ZipDirectoryLocation {
    entry_count: usize,
    cd_size: u64,
    cd_offset: u64,
    is_zip64: bool,
}

fn find_eocd_index(tail_bytes: &[u8]) -> Option<usize> {
    if tail_bytes.len() < 22 {
        return None;
    }
    let mut fallback = None;
    for i in (0..=tail_bytes.len() - 22).rev() {
        if tail_bytes[i..i + 4] == SIG_EOCD {
            let comment_len = u16::from_le_bytes([tail_bytes[i + 20], tail_bytes[i + 21]]) as usize;
            if i + 22 + comment_len == tail_bytes.len() {
                return Some(i);
            }
            if fallback.is_none() {
                fallback = Some(i);
            }
        }
    }
    fallback
}

fn locate_zip_directory(
    tail_bytes: &[u8],
    total_archive_size: u64,
) -> Result<ZipDirectoryLocation, ErrorDetail> {
    if tail_bytes.len() < 22 {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Buffer too small to contain ZIP EOCD record".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let eocd_idx = find_eocd_index(tail_bytes).ok_or_else(|| ErrorDetail {
        code: ErrorCode::FormatUnavailable,
        message: "ZIP End of Central Directory (EOCD) not found in Range tail".to_string(),
        retryable: false,
        retry_after_ms: None,
    })?;

    let mut disk_num = u16::from_le_bytes([tail_bytes[eocd_idx + 4], tail_bytes[eocd_idx + 5]]) as u32;
    let mut cd_disk = u16::from_le_bytes([tail_bytes[eocd_idx + 6], tail_bytes[eocd_idx + 7]]) as u32;
    let mut entry_count =
        u16::from_le_bytes([tail_bytes[eocd_idx + 10], tail_bytes[eocd_idx + 11]]) as u64;
    let mut cd_size = u32::from_le_bytes([
        tail_bytes[eocd_idx + 12],
        tail_bytes[eocd_idx + 13],
        tail_bytes[eocd_idx + 14],
        tail_bytes[eocd_idx + 15],
    ]) as u64;
    let mut cd_offset = u32::from_le_bytes([
        tail_bytes[eocd_idx + 16],
        tail_bytes[eocd_idx + 17],
        tail_bytes[eocd_idx + 18],
        tail_bytes[eocd_idx + 19],
    ]) as u64;

    let mut is_zip64 = false;
    let tail_start_offset = total_archive_size.saturating_sub(tail_bytes.len() as u64);

    if eocd_idx >= 20 && tail_bytes[eocd_idx - 20..eocd_idx - 16] == SIG_ZIP64_LOCATOR {
        let loc_idx = eocd_idx - 20;
        let z64_disk = u32::from_le_bytes([
            tail_bytes[loc_idx + 4],
            tail_bytes[loc_idx + 5],
            tail_bytes[loc_idx + 6],
            tail_bytes[loc_idx + 7],
        ]);
        let z64_eocd_offset = u64::from_le_bytes([
            tail_bytes[loc_idx + 8],
            tail_bytes[loc_idx + 9],
            tail_bytes[loc_idx + 10],
            tail_bytes[loc_idx + 11],
            tail_bytes[loc_idx + 12],
            tail_bytes[loc_idx + 13],
            tail_bytes[loc_idx + 14],
            tail_bytes[loc_idx + 15],
        ]);
        let total_disks = u32::from_le_bytes([
            tail_bytes[loc_idx + 16],
            tail_bytes[loc_idx + 17],
            tail_bytes[loc_idx + 18],
            tail_bytes[loc_idx + 19],
        ]);
        if total_disks > 1 || z64_disk != 0 {
            return Err(ErrorDetail {
                code: ErrorCode::FormatUnavailable,
                message: "Multi-volume split ZIP64 archives are not supported for Range preview"
                    .to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        if z64_eocd_offset < tail_start_offset {
            return Err(ErrorDetail {
                code: ErrorCode::FormatUnavailable,
                message: "ZIP64 EOCD record lies outside fetched Range tail".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        let z64_rel = (z64_eocd_offset - tail_start_offset) as usize;
        if z64_rel + 56 > tail_bytes.len() || tail_bytes[z64_rel..z64_rel + 4] != SIG_ZIP64_EOCD {
            return Err(ErrorDetail {
                code: ErrorCode::FormatUnavailable,
                message: "Invalid ZIP64 EOCD record".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        disk_num = u32::from_le_bytes([
            tail_bytes[z64_rel + 16],
            tail_bytes[z64_rel + 17],
            tail_bytes[z64_rel + 18],
            tail_bytes[z64_rel + 19],
        ]);
        cd_disk = u32::from_le_bytes([
            tail_bytes[z64_rel + 20],
            tail_bytes[z64_rel + 21],
            tail_bytes[z64_rel + 22],
            tail_bytes[z64_rel + 23],
        ]);
        entry_count = u64::from_le_bytes([
            tail_bytes[z64_rel + 32],
            tail_bytes[z64_rel + 33],
            tail_bytes[z64_rel + 34],
            tail_bytes[z64_rel + 35],
            tail_bytes[z64_rel + 36],
            tail_bytes[z64_rel + 37],
            tail_bytes[z64_rel + 38],
            tail_bytes[z64_rel + 39],
        ]);
        cd_size = u64::from_le_bytes([
            tail_bytes[z64_rel + 40],
            tail_bytes[z64_rel + 41],
            tail_bytes[z64_rel + 42],
            tail_bytes[z64_rel + 43],
            tail_bytes[z64_rel + 44],
            tail_bytes[z64_rel + 45],
            tail_bytes[z64_rel + 46],
            tail_bytes[z64_rel + 47],
        ]);
        cd_offset = u64::from_le_bytes([
            tail_bytes[z64_rel + 48],
            tail_bytes[z64_rel + 49],
            tail_bytes[z64_rel + 50],
            tail_bytes[z64_rel + 51],
            tail_bytes[z64_rel + 52],
            tail_bytes[z64_rel + 53],
            tail_bytes[z64_rel + 54],
            tail_bytes[z64_rel + 55],
        ]);
        is_zip64 = true;
    }

    if disk_num != 0 || cd_disk != 0 {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "Multi-volume split ZIP archives are not supported for Range preview"
                .to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    if cd_size > MAX_CENTRAL_DIR_BYTES || entry_count > MAX_PREVIEW_ENTRIES as u64 {
        return Err(ErrorDetail {
            code: ErrorCode::TooLarge,
            message: format!(
                "ZIP Central Directory size {} or count {} exceeds safety limit",
                cd_size, entry_count
            ),
            retryable: false,
            retry_after_ms: None,
        });
    }

    if cd_offset.saturating_add(cd_size) > total_archive_size {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "ZIP Central Directory extends past declared archive size".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    Ok(ZipDirectoryLocation {
        entry_count: entry_count as usize,
        cd_size,
        cd_offset,
        is_zip64,
    })
}

fn parse_zip64_extra_fields(
    extra: &[u8],
    comp_size: &mut u64,
    uncomp_size: &mut u64,
    local_header_offset: &mut u64,
    need_uncomp_z64: bool,
    need_comp_z64: bool,
    need_offset_z64: bool,
) -> bool {
    let mut found_z64 = false;
    let mut idx = 0usize;
    while idx + 4 <= extra.len() {
        let header_id = u16::from_le_bytes([extra[idx], extra[idx + 1]]);
        let data_size = u16::from_le_bytes([extra[idx + 2], extra[idx + 3]]) as usize;
        let data_start = idx + 4;
        let Some(data_end) = data_start.checked_add(data_size) else {
            break;
        };
        if data_end > extra.len() {
            break;
        }
        if header_id == 0x0001 {
            found_z64 = true;
            let mut cursor = data_start;
            if need_uncomp_z64 && cursor + 8 <= data_end {
                *uncomp_size = u64::from_le_bytes(extra[cursor..cursor + 8].try_into().unwrap());
                cursor += 8;
            }
            if need_comp_z64 && cursor + 8 <= data_end {
                *comp_size = u64::from_le_bytes(extra[cursor..cursor + 8].try_into().unwrap());
                cursor += 8;
            }
            if need_offset_z64 && cursor + 8 <= data_end {
                *local_header_offset =
                    u64::from_le_bytes(extra[cursor..cursor + 8].try_into().unwrap());
            }
            break;
        }
        idx = data_end;
    }
    found_z64
}

fn parse_central_directory_slice(
    cd_bytes: &[u8],
    entry_count: usize,
) -> Result<(Vec<ZipEntryPreview>, bool), ErrorDetail> {
    let mut pos = 0usize;
    let mut entries = Vec::with_capacity(entry_count.min(MAX_PREVIEW_ENTRIES));
    let mut any_zip64_entry = false;

    for _ in 0..entry_count {
        if pos + 46 > cd_bytes.len() || cd_bytes[pos..pos + 4] != SIG_CD_HEADER {
            return Err(ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: "Truncated or corrupt Central Directory entry header".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        let flags = u16::from_le_bytes([cd_bytes[pos + 8], cd_bytes[pos + 9]]);
        let method = u16::from_le_bytes([cd_bytes[pos + 10], cd_bytes[pos + 11]]);
        let crc32 = u32::from_le_bytes([
            cd_bytes[pos + 16],
            cd_bytes[pos + 17],
            cd_bytes[pos + 18],
            cd_bytes[pos + 19],
        ]);
        let comp_u32 = u32::from_le_bytes([
            cd_bytes[pos + 20],
            cd_bytes[pos + 21],
            cd_bytes[pos + 22],
            cd_bytes[pos + 23],
        ]);
        let uncomp_u32 = u32::from_le_bytes([
            cd_bytes[pos + 24],
            cd_bytes[pos + 25],
            cd_bytes[pos + 26],
            cd_bytes[pos + 27],
        ]);
        let name_len = u16::from_le_bytes([cd_bytes[pos + 28], cd_bytes[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd_bytes[pos + 30], cd_bytes[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd_bytes[pos + 32], cd_bytes[pos + 33]]) as usize;
        let lfh_offset_u32 = u32::from_le_bytes([
            cd_bytes[pos + 42],
            cd_bytes[pos + 43],
            cd_bytes[pos + 44],
            cd_bytes[pos + 45],
        ]);

        let record_end = pos + 46 + name_len + extra_len + comment_len;
        if record_end > cd_bytes.len() {
            return Err(ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: "Central Directory entry extends past buffer".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }

        let name_str = String::from_utf8_lossy(&cd_bytes[pos + 46..pos + 46 + name_len]).to_string();
        if name_str.contains('\0')
            || name_str.contains("..")
            || name_str.starts_with('/')
            || name_str.starts_with('\\')
            || name_str.contains(':')
        {
            return Err(ErrorDetail {
                code: ErrorCode::PermissionDenied,
                message: format!("Unsafe ZIP entry path rejected: {}", name_str),
                retryable: false,
                retry_after_ms: None,
            });
        }

        let mut comp_size = comp_u32 as u64;
        let mut uncomp_size = uncomp_u32 as u64;
        let mut lfh_offset = lfh_offset_u32 as u64;
        let need_uncomp_z64 = uncomp_u32 == u32::MAX;
        let need_comp_z64 = comp_u32 == u32::MAX;
        let need_offset_z64 = lfh_offset_u32 == u32::MAX;
        if need_uncomp_z64 || need_comp_z64 || need_offset_z64 {
            let extra = &cd_bytes[pos + 46 + name_len..pos + 46 + name_len + extra_len];
            if parse_zip64_extra_fields(
                extra,
                &mut comp_size,
                &mut uncomp_size,
                &mut lfh_offset,
                need_uncomp_z64,
                need_comp_z64,
                need_offset_z64,
            ) {
                any_zip64_entry = true;
            }
        }

        if comp_size > 0 && uncomp_size / comp_size > MAX_COMPRESSION_RATIO {
            return Err(ErrorDetail {
                code: ErrorCode::PermissionDenied,
                message: format!("Suspected zip-bomb compression ratio in entry {}", name_str),
                retryable: false,
                retry_after_ms: None,
            });
        }

        let is_dir = name_str.ends_with('/') || name_str.ends_with('\\');
        entries.push(ZipEntryPreview {
            name: name_str,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            is_encrypted: (flags & 0x0001) != 0,
            compression_method: method,
            crc32,
            local_header_offset: lfh_offset,
            is_dir,
        });
        pos = record_end;
    }

    Ok((entries, any_zip64_entry))
}

/// Parses a tail Range buffer of a ZIP/ZIP64 archive to locate the End of Central Directory (EOCD)
/// and Central Directory entries without downloading the full archive.
pub fn parse_zip_tail_preview(
    tail_bytes: &[u8],
    total_archive_size: u64,
) -> Result<Vec<ZipEntryPreview>, ErrorDetail> {
    let loc = locate_zip_directory(tail_bytes, total_archive_size)?;
    let tail_start_offset = total_archive_size.saturating_sub(tail_bytes.len() as u64);
    if loc.cd_offset < tail_start_offset {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Central Directory starts before fetched tail buffer; fetch exact CD range"
                .to_string(),
            retryable: true,
            retry_after_ms: None,
        });
    }
    let rel = (loc.cd_offset - tail_start_offset) as usize;
    let cd_end = rel
        .checked_add(loc.cd_size as usize)
        .filter(|&end| end <= tail_bytes.len())
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Central Directory slice exceeds fetched tail buffer".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?;
    let (entries, _) = parse_central_directory_slice(&tail_bytes[rel..cd_end], loc.entry_count)?;
    Ok(entries)
}

async fn resolve_effective_url(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<(String, reqwest::Response), ErrorDetail> {
    let mut current = raw_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let resp = client
            .head(&current)
            .send()
            .await
            .map_err(|e| ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("HEAD probe failed for '{}': {}", mdm_ipc::redact_sensitive_url(&current), e),
                retryable: true,
                retry_after_ms: None,
            })?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: "HTTP redirect missing Location header".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                })?;
            let next_url = Url::parse(&current)
                .and_then(|base| base.join(loc))
                .map_err(|e| ErrorDetail {
                    code: ErrorCode::InvalidRequest,
                    message: format!("Invalid redirect target: {}", e),
                    retryable: false,
                    retry_after_ms: None,
                })?
                .to_string();
            let _ = should_forward_credentials_on_redirect(&current, &next_url);
            current = next_url;
            continue;
        }
        return Ok((current, resp));
    }
    Err(ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Exceeded {} HTTP redirects", MAX_REDIRECTS),
        retryable: false,
        retry_after_ms: None,
    })
}

async fn fetch_range_exact(
    client: &reqwest::Client,
    effective_url: &str,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, ErrorDetail> {
    let resp = client
        .get(effective_url)
        .header(reqwest::header::RANGE, format!("bytes={}-{}", start, end))
        .send()
        .await
        .map_err(|e| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Range GET failed: {}", e),
            retryable: true,
            retry_after_ms: None,
        })?;
    let status = resp.status().as_u16();
    if status == 200 {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "Remote server does not support HTTP Range requests (returned 200 OK); refusing full archive download".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if status != 206 {
        return Err(ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Expected HTTP 206 Partial Content for ZIP Range, got {}", status),
            retryable: matches!(status, 429 | 500 | 502 | 503 | 504),
            retry_after_ms: None,
        });
    }
    let bytes = resp.bytes().await.map_err(|e| ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Failed reading Range body: {}", e),
        retryable: true,
        retry_after_ms: None,
    })?;
    let expected = (end - start + 1) as usize;
    if bytes.len() < expected {
        return Err(ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!(
                "Short HTTP Range response: expected {} bytes, received {}",
                expected,
                bytes.len()
            ),
            retryable: true,
            retry_after_ms: None,
        });
    }
    Ok(bytes[..expected].to_vec())
}

async fn probe_total_archive_size(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<(String, u64, u64), ErrorDetail> {
    let parsed = Url::parse(raw_url.trim()).map_err(|_| ErrorDetail {
        code: ErrorCode::InvalidRequest,
        message: "Invalid ZIP URL".to_string(),
        retryable: false,
        retry_after_ms: None,
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Only http/https ZIP URLs are supported".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    let (eff_url, head_resp) = resolve_effective_url(client, parsed.as_str()).await?;
    let status = head_resp.status().as_u16();
    if status == 200 {
        let accept_ranges_none = head_resp
            .headers()
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("none"));
        if accept_ranges_none {
            return Err(ErrorDetail {
                code: ErrorCode::FormatUnavailable,
                message: "Remote server explicitly disabled HTTP Range (Accept-Ranges: none); refusing full archive download".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        let len = head_resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| head_resp.content_length());
        if let Some(total) = len.filter(|&n| n >= 22) {
            return Ok((eff_url, total, 0));
        }
    }

    // Fallback: 1-byte Range probe for servers that disallow HEAD or omit Content-Length on HEAD.
    let probe_resp = client
        .get(&eff_url)
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|e| ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("Range size probe failed: {}", e),
            retryable: true,
            retry_after_ms: None,
        })?;
    let p_status = probe_resp.status().as_u16();
    if p_status == 200 {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "Remote server does not support HTTP Range requests (returned 200 OK); refusing full archive download".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if p_status != 206 {
        return Err(ErrorDetail {
            code: ErrorCode::NetworkError,
            message: format!("ZIP Range probe returned unexpected HTTP {}", p_status),
            retryable: false,
            retry_after_ms: None,
        });
    }
    let cr_hdr = probe_resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: "HTTP 206 probe missing Content-Range header".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?
        .to_string();
    let parsed_cr = parse_content_range(&cr_hdr)?;
    let total = parsed_cr.total.ok_or_else(|| ErrorDetail {
        code: ErrorCode::FormatUnavailable,
        message: "Unknown total archive size in Content-Range".to_string(),
        retryable: false,
        retry_after_ms: None,
    })?;
    let bytes = probe_resp.bytes().await.map_err(|e| ErrorDetail {
        code: ErrorCode::NetworkError,
        message: format!("Failed reading 1-byte Range probe: {}", e),
        retryable: true,
        retry_after_ms: None,
    })?;
    if total < 22 {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Remote resource too small to be a valid ZIP archive".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    Ok((eff_url, total, bytes.len() as u64))
}

async fn fetch_zip_preview_with_client(
    client: &reqwest::Client,
    raw_url: &str,
) -> Result<(String, ZipPreviewResult), ErrorDetail> {
    let url_redacted = mdm_ipc::redact_sensitive_url(raw_url);
    let (eff_url, total_size, mut bytes_fetched) = probe_total_archive_size(client, raw_url).await?;

    let tail_len = total_size.min(TAIL_PROBE_BYTES);
    let tail_start = total_size - tail_len;
    let tail_bytes = fetch_range_exact(client, &eff_url, tail_start, total_size - 1).await?;
    bytes_fetched += tail_bytes.len() as u64;

    let loc = locate_zip_directory(&tail_bytes, total_size)?;
    let (entries, entry_zip64) = if loc.cd_offset >= tail_start {
        let rel = (loc.cd_offset - tail_start) as usize;
        let cd_end = rel
            .checked_add(loc.cd_size as usize)
            .filter(|&end| end <= tail_bytes.len())
            .ok_or_else(|| ErrorDetail {
                code: ErrorCode::InvalidRequest,
                message: "Central Directory slice exceeds tail buffer".to_string(),
                retryable: false,
                retry_after_ms: None,
            })?;
        parse_central_directory_slice(&tail_bytes[rel..cd_end], loc.entry_count)?
    } else if loc.cd_size == 0 {
        (Vec::new(), false)
    } else {
        let cd_end = loc.cd_offset + loc.cd_size - 1;
        let cd_bytes = fetch_range_exact(client, &eff_url, loc.cd_offset, cd_end).await?;
        bytes_fetched += cd_bytes.len() as u64;
        parse_central_directory_slice(&cd_bytes, loc.entry_count)?
    };

    let result = ZipPreviewResult {
        url_redacted,
        total_archive_bytes: total_size,
        bytes_fetched,
        is_zip64: loc.is_zip64 || entry_zip64,
        entry_count: entries.len(),
        entries,
    };
    Ok((eff_url, result))
}

/// Fetches only the EOCD + Central Directory bytes of a remote ZIP/ZIP64 archive via HTTP Range.
pub async fn fetch_remote_zip_preview(
    url: &str,
    network_mode: &str,
    proxy_url: Option<&str>,
    timeout_ms: u64,
) -> Result<ZipPreviewResult, ErrorDetail> {
    let clamped_ms = timeout_ms.clamp(100, 120_000);
    let client = pooled_general_http_client(
        network_mode,
        proxy_url,
        Some(clamped_ms),
        false,
    )?;
    let (_, result) = fetch_zip_preview_with_client(&client, url).await?;
    Ok(result)
}

fn non_clobbering_extract_path(output_dir: &Path, clean_basename: &str) -> PathBuf {
    let candidate = output_dir.join(clean_basename);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext_opt) = match clean_basename.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (clean_basename, None),
    };
    for idx in 1..=9999u32 {
        let renamed = match ext_opt {
            Some(ext) => format!("{}_{}.{}", stem, idx, ext),
            None => format!("{}_{}", stem, idx),
        };
        let next = output_dir.join(renamed);
        if !next.exists() {
            return next;
        }
    }
    output_dir.join(format!(
        "{}_{}",
        clean_basename,
        chrono::Utc::now().timestamp_millis()
    ))
}

struct HashingLimitWriter<W: Write> {
    inner: W,
    limit: u64,
    written: u64,
    crc: crc32fast::Hasher,
    sha: Sha256,
}

impl<W: Write> Write for HashingLimitWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self
            .written
            .checked_add(buf.len() as u64)
            .filter(|&n| n <= self.limit)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Decompressed entry exceeded declared Central Directory size",
                )
            })?;
        self.inner.write_all(buf)?;
        self.crc.update(buf);
        self.sha.update(buf);
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Downloads and decompresses a single file entry from a remote ZIP/ZIP64 archive via exact HTTP Ranges
/// using bounded streaming disk I/O (never buffers the full entry in RAM).
pub async fn extract_remote_zip_entry(
    url: &str,
    entry_name: &str,
    output_dir: &Path,
    network_mode: &str,
    proxy_url: Option<&str>,
    timeout_ms: u64,
) -> Result<ZipExtractResult, ErrorDetail> {
    let clamped_ms = timeout_ms.clamp(100, 120_000);
    let client = pooled_general_http_client(
        network_mode,
        proxy_url,
        Some(clamped_ms),
        false,
    )?;

    let (eff_url, preview) = fetch_zip_preview_with_client(&client, url).await?;
    let entry = preview
        .entries
        .iter()
        .find(|e| e.name == entry_name)
        .cloned()
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::NotFound,
            message: format!("ZIP entry '{}' not found", entry_name),
            retryable: false,
            retry_after_ms: None,
        })?;

    if entry.is_dir {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: format!("Cannot extract directory entry '{}'", entry.name),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if entry.is_encrypted {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: format!("Encrypted ZIP entry '{}' is not supported", entry.name),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if !matches!(entry.compression_method, 0 | 8) {
        return Err(ErrorDetail {
            code: ErrorCode::FormatUnavailable,
            message: format!(
                "Unsupported ZIP compression method {} for '{}' (supported: Stored=0, Deflate=8)",
                entry.compression_method, entry.name
            ),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if entry.uncompressed_size > MAX_SELECTIVE_EXTRACT_BYTES {
        return Err(ErrorDetail {
            code: ErrorCode::TooLarge,
            message: format!(
                "Entry '{}' uncompressed size {} exceeds selective extract cap {}",
                entry.name, entry.uncompressed_size, MAX_SELECTIVE_EXTRACT_BYTES
            ),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let raw_leaf = entry
        .name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&entry.name);
    let clean_leaf = sanitize_file_name(raw_leaf)?;

    if entry.local_header_offset + 30 > preview.total_archive_bytes {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Local file header offset exceeds archive size".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }

    let lfh = fetch_range_exact(
        &client,
        &eff_url,
        entry.local_header_offset,
        entry.local_header_offset + 29,
    )
    .await?;
    let mut total_comp_fetched = lfh.len() as u64;

    if lfh.len() < 30 || lfh[0..4] != SIG_LOCAL_HEADER {
        return Err(ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "Invalid ZIP local file header signature".to_string(),
            retryable: false,
            retry_after_ms: None,
        });
    }
    let lfh_name_len = u16::from_le_bytes([lfh[26], lfh[27]]) as u64;
    let lfh_extra_len = u16::from_le_bytes([lfh[28], lfh[29]]) as u64;
    let payload_abs_start = entry.local_header_offset + 30 + lfh_name_len + lfh_extra_len;
    let abs_payload_end = payload_abs_start
        .checked_add(entry.compressed_size)
        .filter(|&end| end <= preview.total_archive_bytes)
        .ok_or_else(|| ErrorDetail {
            code: ErrorCode::InvalidRequest,
            message: "ZIP compressed entry payload exceeds archive size".to_string(),
            retryable: false,
            retry_after_ms: None,
        })?;

    fs::create_dir_all(output_dir).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed to create output directory: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let final_path = non_clobbering_extract_path(output_dir, &clean_leaf);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp_path = output_dir.join(format!(".zipextract-{}-{}.part", std::process::id(), stamp));
    let temp_file = File::create(&temp_path).map_err(|e| ErrorDetail {
        code: ErrorCode::InternalError,
        message: format!("Failed creating extract temp file: {}", e),
        retryable: false,
        retry_after_ms: None,
    })?;
    let mut sink = HashingLimitWriter {
        inner: BufWriter::with_capacity(256 * 1024, temp_file),
        limit: entry.uncompressed_size,
        written: 0,
        crc: crc32fast::Hasher::new(),
        sha: Sha256::new(),
    };

    if entry.compressed_size > 0 {
        let mut resp = client
            .get(&eff_url)
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", payload_abs_start, abs_payload_end - 1),
            )
            .send()
            .await
            .map_err(|e| {
                let _ = fs::remove_file(&temp_path);
                ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: format!("Range GET failed: {}", e),
                    retryable: true,
                    retry_after_ms: None,
                }
            })?;
        let status = resp.status().as_u16();
        if status == 200 {
            let _ = fs::remove_file(&temp_path);
            return Err(ErrorDetail {
                code: ErrorCode::FormatUnavailable,
                message: "Remote server does not support HTTP Range requests (returned 200 OK); refusing full archive download".to_string(),
                retryable: false,
                retry_after_ms: None,
            });
        }
        if status != 206 {
            let _ = fs::remove_file(&temp_path);
            return Err(ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!("Expected HTTP 206 Partial Content for ZIP Range, got {}", status),
                retryable: matches!(status, 429 | 500 | 502 | 503 | 504),
                retry_after_ms: None,
            });
        }

        let mut comp_received = 0u64;
        if entry.compression_method == 0 {
            while let Some(chunk) = resp.chunk().await.map_err(|e| {
                let _ = fs::remove_file(&temp_path);
                ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: format!("Failed reading ZIP Range stream: {}", e),
                    retryable: true,
                    retry_after_ms: None,
                }
            })? {
                let rem = entry.compressed_size.saturating_sub(comp_received) as usize;
                let take = chunk.len().min(rem);
                if take > 0 {
                    sink.write_all(&chunk[..take]).map_err(|e| {
                        let _ = fs::remove_file(&temp_path);
                        ErrorDetail {
                            code: ErrorCode::InternalError,
                            message: format!("Stored ZIP entry write error: {}", e),
                            retryable: false,
                            retry_after_ms: None,
                        }
                    })?;
                    comp_received += take as u64;
                }
                if comp_received >= entry.compressed_size {
                    break;
                }
            }
        } else {
            let mut decoder = DeflateDecoder::new(sink);
            while let Some(chunk) = resp.chunk().await.map_err(|e| {
                let _ = fs::remove_file(&temp_path);
                ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: format!("Failed reading ZIP Range stream: {}", e),
                    retryable: true,
                    retry_after_ms: None,
                }
            })? {
                let rem = entry.compressed_size.saturating_sub(comp_received) as usize;
                let take = chunk.len().min(rem);
                if take > 0 {
                    decoder.write_all(&chunk[..take]).map_err(|e| {
                        let _ = fs::remove_file(&temp_path);
                        let code = if e.kind() == std::io::ErrorKind::InvalidData {
                            ErrorCode::PermissionDenied
                        } else {
                            ErrorCode::InternalError
                        };
                        ErrorDetail {
                            code,
                            message: format!(
                                "Deflate decompression failed for '{}': {}",
                                entry.name, e
                            ),
                            retryable: false,
                            retry_after_ms: None,
                        }
                    })?;
                    comp_received += take as u64;
                }
                if comp_received >= entry.compressed_size {
                    break;
                }
            }
            sink = decoder.finish().map_err(|e| {
                let _ = fs::remove_file(&temp_path);
                ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: format!("Deflate finalize failed for '{}': {}", entry.name, e),
                    retryable: false,
                    retry_after_ms: None,
                }
            })?;
        }
        total_comp_fetched += comp_received;
        if comp_received < entry.compressed_size {
            let _ = fs::remove_file(&temp_path);
            return Err(ErrorDetail {
                code: ErrorCode::NetworkError,
                message: format!(
                    "Short HTTP Range response: expected {} bytes, received {}",
                    entry.compressed_size, comp_received
                ),
                retryable: true,
                retry_after_ms: None,
            });
        }
    }

    sink.flush().map_err(|e| {
        let _ = fs::remove_file(&temp_path);
        ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed flushing extracted file: {}", e),
            retryable: false,
            retry_after_ms: None,
        }
    })?;
    let HashingLimitWriter {
        inner,
        written,
        crc,
        sha,
        ..
    } = sink;
    drop(inner);
    let actual_crc = crc.finalize();
    let sha256 = hex::encode(sha.finalize());

    if written != entry.uncompressed_size {
        let _ = fs::remove_file(&temp_path);
        return Err(ErrorDetail {
            code: ErrorCode::PermissionDenied,
            message: format!(
                "Decompressed size {} differs from Central Directory size {} for '{}'",
                written, entry.uncompressed_size, entry.name
            ),
            retryable: false,
            retry_after_ms: None,
        });
    }
    if actual_crc != entry.crc32 {
        let _ = fs::remove_file(&temp_path);
        return Err(ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!(
                "CRC-32 mismatch for '{}': expected {:08x}, got {:08x}",
                entry.name, entry.crc32, actual_crc
            ),
            retryable: false,
            retry_after_ms: None,
        });
    }

    fs::rename(&temp_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&temp_path);
        ErrorDetail {
            code: ErrorCode::InternalError,
            message: format!("Failed committing extracted file: {}", e),
            retryable: false,
            retry_after_ms: None,
        }
    })?;

    Ok(ZipExtractResult {
        url_redacted: preview.url_redacted,
        entry_name: entry.name,
        output_path: final_path.to_string_lossy().to_string(),
        compressed_bytes_fetched: total_comp_fetched,
        uncompressed_bytes: written,
        crc32_hex: format!("{:08x}", actual_crc),
        sha256,
    })
}
