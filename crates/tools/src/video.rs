use crate::media_policy::{FormatChoice, FormatSelectionResult};
use crate::streams::DrmStatus;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetIdentity {
    pub extractor: String,
    pub platform_media_id: String,
    pub canonical_page_url: String,
    pub track_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaCheckpoint {
    pub schema_version: u32,
    pub task_id: String,
    pub plan_revision: u64,
    pub asset: AssetIdentity,
    pub component_set_id: String,
    pub selected: FormatSelectionResult,
    pub drm: DrmStatus,
    pub video_track_completed: bool,
    pub audio_track_completed: bool,
    pub subtitles_completed: bool,
    pub merge_completed: bool,
    pub temporary_paths: Vec<String>,
}

impl MediaCheckpoint {
    /// Checks whether a refreshed media extraction matches the existing checkpoint's asset and track fingerprint.
    /// Never splices a different stream merely because the video title or format_id looks similar.
    pub fn can_reuse_completed_tracks(&self, refreshed_asset: &AssetIdentity, new_selection: &FormatSelectionResult) -> bool {
        self.asset.extractor == refreshed_asset.extractor
            && self.asset.platform_media_id == refreshed_asset.platform_media_id
            && self.asset.track_fingerprint == refreshed_asset.track_fingerprint
            && self.selected.selected_video == new_selection.selected_video
            && self.selected.selected_audio == new_selection.selected_audio
    }
}

/// Filters out YouTube playback range chunks (`googlevideo.com/videoplayback`) from creating standalone capture tasks,
/// requiring full canonical watch/shorts URL resolution instead.
pub fn is_ephemeral_playback_chunk(url: &str) -> bool {
    url.contains("googlevideo.com/videoplayback") && (url.contains("&range=") || url.contains("?range=") || url.contains("&rn="))
}

/// Recovers a clean media page URL from a yt-dlp "Following redirect to" line
/// that landed on a Weibo visitor/passport gate. The gate URL carries the real
/// target in its `url=` query parameter, which yt-dlp's generic extractor cannot
/// handle but the dedicated WeiboVideo extractor can.
///
/// Never follows network redirects itself: it only parses text yt-dlp already saw.
pub fn extract_weibo_visitor_target(line: &str) -> Option<String> {
    const MARKER: &str = "Following redirect to ";
    let redirected = line.split_once(MARKER)?.1.trim();
    let parsed = url::Url::parse(redirected).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_gate = host == "passport.weibo.com"
        || host == "weibo.com" && parsed.path().starts_with("/visitor/");
    if !is_gate {
        return None;
    }
    let target = parsed
        .query_pairs()
        .find(|(key, _)| key == "url")?
        .1
        .into_owned();
    let target_url = url::Url::parse(&target).ok()?;
    let target_host = target_url.host_str()?.to_ascii_lowercase();
    if !(target_host == "weibo.com" || target_host.ends_with(".weibo.com")) {
        return None;
    }
    if target_url.path().trim_matches('/').is_empty() {
        return None;
    }
    Some(target)
}

/// Normalizes YouTube Watch and Shorts URLs into `(extractor, platform_media_id)`.
pub fn extract_youtube_identity(page_url: &str) -> Option<(String, String)> {
    let parsed = url::Url::parse(page_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        let id = parsed.path().trim_matches('/');
        if !id.is_empty() {
            return Some(("youtube".to_string(), id.to_string()));
        }
    }
    if host.ends_with("youtube.com") {
        if parsed.path() == "/watch" {
            for (k, v) in parsed.query_pairs() {
                if k == "v" && !v.is_empty() {
                    return Some(("youtube".to_string(), v.into_owned()));
                }
            }
        } else if let Some(rest) = parsed.path().strip_prefix("/shorts/") {
            let id = rest.split('/').next().unwrap_or("");
            if !id.is_empty() {
                return Some(("youtube".to_string(), id.to_string()));
            }
        }
    }
    None
}

fn is_valid_douyin_id(raw: &str) -> bool {
    raw.len() >= 10 && raw.bytes().all(|b| b.is_ascii_digit())
}

/// Extracts a numeric Douyin video/note ID from `/video/<id>`, `/note/<id>`, or `?modal_id=<id>`.
/// Excludes `live.douyin.com` live rooms.
pub fn extract_douyin_video_id(page_url: &str) -> Option<String> {
    let parsed = url::Url::parse(page_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !(host == "douyin.com" || host.ends_with(".douyin.com")) || host == "live.douyin.com" {
        return None;
    }
    let path = parsed.path();
    for prefix in ["/video/", "/note/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            let id = rest.split('/').next().unwrap_or("").trim();
            if is_valid_douyin_id(id) {
                return Some(id.to_string());
            }
        }
    }
    for (k, v) in parsed.query_pairs() {
        if k == "modal_id" {
            let id = v.trim();
            if is_valid_douyin_id(id) {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// Rewrites non-canonical media URLs that yt-dlp's dedicated extractor rejects into their canonical form.
/// Currently converts Douyin feed/profile/search `?modal_id=<digits>` URLs to `https://www.douyin.com/video/<digits>`.
pub fn canonicalize_media_page_url(page_url: &str) -> String {
    let trimmed = page_url.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return trimmed.to_string();
    };
    if (host == "douyin.com" || host.ends_with(".douyin.com")) && host != "live.douyin.com" {
        let path = parsed.path();
        if !path.starts_with("/video/") && !path.starts_with("/note/") {
            if let Some(modal_id) = parsed
                .query_pairs()
                .find(|(k, _)| k == "modal_id")
                .map(|(_, v)| v.trim().to_string())
                .filter(|id| is_valid_douyin_id(id))
            {
                return format!("https://www.douyin.com/video/{}", modal_id);
            }
        }
    }
    trimmed.to_string()
}

pub fn compute_track_fingerprint(video: Option<&FormatChoice>, audio: Option<&FormatChoice>) -> String {
    let v_str = video
        .map(|v| format!("{}:{}:{:?}:{:?}", v.format_id, v.container, v.video_codec, v.size_bytes))
        .unwrap_or_else(|| "none".to_string());
    let a_str = audio
        .map(|a| format!("{}:{}:{:?}:{:?}", a.format_id, a.container, a.audio_codec, a.size_bytes))
        .unwrap_or_else(|| "none".to_string());
    format!("{}|{}", v_str, a_str)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YtdlpProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
}

fn parse_opt_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("na") || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    if let Ok(v) = trimmed.parse::<u64>() {
        return Some(v);
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u64)
}

/// Parses structured progress output produced by `--progress-template`:
/// `RCPROG|<downloaded_bytes>|<total_bytes>|<total_bytes_estimate>|<speed>`
pub fn parse_ytdlp_progress_line(line: &str) -> Option<YtdlpProgress> {
    let rest = line.trim().strip_prefix("RCPROG|")?;
    let fields: Vec<&str> = rest.split('|').collect();
    if fields.len() < 4 {
        return None;
    }
    let dl = parse_opt_u64(fields[0])?;
    let total_resolved = parse_opt_u64(fields[1]).or_else(|| parse_opt_u64(fields[2]));
    let speed_bps = parse_opt_u64(fields[3]).unwrap_or(0);
    Some(YtdlpProgress {
        downloaded_bytes: dl,
        total_bytes: total_resolved,
        speed_bps,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct FfmpegProgress {
    pub size_bytes: u64,
    pub bitrate_bps: u64,
    pub speed_x: Option<f64>,
    pub time_str: Option<String>,
}

fn extract_kv_token<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let bytes = line.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = line[search_from..].find(key) {
        let idx = search_from + rel;
        let boundary_ok = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        let after = idx + key.len();
        if boundary_ok && bytes.get(after) == Some(&b'=') {
            let val = line[after + 1..].trim_start();
            let token = val.split_whitespace().next()?;
            return Some(token);
        }
        search_from = after;
    }
    None
}

fn parse_size_bytes(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let split = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let num: f64 = trimmed[..split].parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    let mult = match trimmed[split..].trim() {
        "" | "B" | "b" => 1.0,
        "kB" | "KB" => 1_000.0,
        "KiB" | "kib" => 1_024.0,
        "MB" | "mB" => 1_000_000.0,
        "MiB" | "mib" => 1_048_576.0,
        "GB" | "gB" => 1_000_000_000.0,
        "GiB" | "gib" => 1_073_741_824.0,
        _ => return None,
    };
    Some((num * mult).round() as u64)
}

fn parse_bitrate_bytes_per_sec(raw: &str) -> u64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("n/a") {
        return 0;
    }
    let split = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let Ok(num) = trimmed[..split].parse::<f64>() else {
        return 0;
    };
    if !num.is_finite() || num < 0.0 {
        return 0;
    }
    let bits_mult = match trimmed[split..].trim() {
        "bits/s" => 1.0,
        "kbits/s" => 1_000.0,
        "Mbits/s" => 1_000_000.0,
        "Gbits/s" => 1_000_000_000.0,
        _ => return 0,
    };
    ((num * bits_mult) / 8.0).round() as u64
}

/// Parses FFmpeg stderr progress segments (emitted with `\r`) into bytes downloaded and bytes/sec speed.
pub fn parse_ffmpeg_progress_line(line: &str) -> Option<FfmpegProgress> {
    let time_raw = extract_kv_token(line, "time")?;
    let size_raw = extract_kv_token(line, "size").or_else(|| extract_kv_token(line, "Lsize"))?;
    let size_bytes = parse_size_bytes(size_raw)?;
    let bitrate_bps = extract_kv_token(line, "bitrate")
        .map(parse_bitrate_bytes_per_sec)
        .unwrap_or(0);
    let speed_x = extract_kv_token(line, "speed").and_then(|raw| {
        let s = raw.trim().strip_suffix('x')?;
        let v = s.parse::<f64>().ok()?;
        (v.is_finite() && v >= 0.0).then_some(v)
    });
    let time_str = (!time_raw.eq_ignore_ascii_case("n/a")).then(|| time_raw.to_string());
    Some(FfmpegProgress {
        size_bytes,
        bitrate_bps,
        speed_x,
        time_str,
    })
}
