//! Zero-process pure-Rust media container track inspection (ISOBMFF/MP4/MOV, MKV/WebM, audio magic)
//! and lightweight HLS Master / Bilibili DASH format probing (eliminating 1.4-1.9s PyInstaller
//! `yt-dlp.exe` and `ffprobe.exe` cold spawns on hot paths).

use crate::streams::resolve_and_validate_media_uri;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeTrackSummary {
    pub has_video: bool,
    pub has_audio: bool,
    pub container: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeFormatCandidate {
    pub label: String,
    pub format_id: String,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub ext: String,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub filesize_bytes: Option<u64>,
    pub has_audio: bool,
    pub is_audio_only: bool,
    pub resolved_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeProbeOutput {
    pub title: Option<String>,
    pub duration_sec: Option<u64>,
    pub formats: Vec<NativeFormatCandidate>,
}

/// Inspects an audio/video container file in pure Rust without spawning `ffprobe`.
/// Returns `None` if the container format is unrecognized so callers may fall back to `ffprobe`.
pub fn inspect_container_tracks(path: &Path) -> Option<NativeTrackSummary> {
    let mut f = File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 12 {
        return None;
    }

    let mut head = [0u8; 16];
    let n = f.read(&mut head).ok()?;
    if n < 12 {
        return None;
    }

    // 1. Pure audio containers by magic bytes
    if &head[0..3] == b"ID3" || (head[0] == 0xFF && (head[1] & 0xE0) == 0xE0) {
        return Some(NativeTrackSummary {
            has_video: false,
            has_audio: true,
            container: "mp3",
        });
    }
    if &head[0..4] == b"fLaC" {
        return Some(NativeTrackSummary {
            has_video: false,
            has_audio: true,
            container: "flac",
        });
    }
    if &head[0..4] == b"OggS" {
        return Some(NativeTrackSummary {
            has_video: false,
            has_audio: true,
            container: "ogg",
        });
    }
    if &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return Some(NativeTrackSummary {
            has_video: false,
            has_audio: true,
            container: "wav",
        });
    }

    // 2. ISOBMFF (MP4 / M4A / MOV / M4V): top-level box walk seeking over `mdat` in O(1)
    if &head[4..8] == b"ftyp" {
        return inspect_isobmff_tracks(&mut f, file_len);
    }

    // 3. Matroska / WebM (EBML header 0x1A45DFA3)
    if head[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return inspect_ebml_tracks(&mut f, file_len);
    }

    None
}

fn read_box_header(f: &mut File, offset: u64, limit: u64) -> Option<([u8; 4], u64, u64)> {
    if offset + 8 > limit {
        return None;
    }
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut hdr = [0u8; 8];
    f.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (box_size, header_len) = if size32 == 1 {
        if offset + 16 > limit {
            return None;
        }
        let mut ext = [0u8; 8];
        f.read_exact(&mut ext).ok()?;
        (u64::from_be_bytes(ext), 16u64)
    } else if size32 == 0 {
        (limit.saturating_sub(offset), 8u64)
    } else {
        (size32, 8u64)
    };
    if box_size < header_len || offset.saturating_add(box_size) > limit {
        return None;
    }
    Some((fourcc, offset + header_len, offset + box_size))
}

fn scan_isobmff_container(
    f: &mut File,
    start: u64,
    end: u64,
    depth: u8,
    has_video: &mut bool,
    has_audio: &mut bool,
) {
    if depth > 6 {
        return;
    }
    let mut pos = start;
    while pos + 8 <= end {
        let Some((fourcc, body_start, box_end)) = read_box_header(f, pos, end) else {
            break;
        };
        match &fourcc {
            b"moov" | b"trak" | b"mdia" => {
                scan_isobmff_container(f, body_start, box_end, depth + 1, has_video, has_audio);
            }
            b"hdlr" => {
                // FullBox: 4 bytes version/flags + 4 bytes pre_defined + 4 bytes handler_type
                if body_start + 12 <= box_end && f.seek(SeekFrom::Start(body_start + 8)).is_ok() {
                    let mut htype = [0u8; 4];
                    if f.read_exact(&mut htype).is_ok() {
                        if &htype == b"vide" {
                            *has_video = true;
                        } else if &htype == b"soun" {
                            *has_audio = true;
                        }
                    }
                }
            }
            _ => {}
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
}

fn inspect_isobmff_tracks(f: &mut File, file_len: u64) -> Option<NativeTrackSummary> {
    let mut has_video = false;
    let mut has_audio = false;
    scan_isobmff_container(f, 0, file_len, 0, &mut has_video, &mut has_audio);
    if has_video || has_audio {
        Some(NativeTrackSummary {
            has_video,
            has_audio,
            container: "isobmff",
        })
    } else {
        None
    }
}

fn inspect_ebml_tracks(f: &mut File, file_len: u64) -> Option<NativeTrackSummary> {
    let scan_len = file_len.min(256 * 1024) as usize;
    f.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = vec![0u8; scan_len];
    let n = f.read(&mut buf).ok()?;
    let slice = &buf[..n];
    // Locate Matroska Tracks element ID (0x16 0x54 0xAE 0x6B)
    let tracks_pos = slice.windows(4).position(|w| w == [0x16, 0x54, 0xAE, 0x6B])?;
    let sub = &slice[tracks_pos..];
    // TrackType element: ID 0x83, size VINT 0x81 (len=1), value 0x01 (video) or 0x02 (audio)
    let has_video = sub.windows(3).any(|w| w == [0x83, 0x81, 0x01]);
    let has_audio = sub.windows(3).any(|w| w == [0x83, 0x81, 0x02]);
    if has_video || has_audio {
        Some(NativeTrackSummary {
            has_video,
            has_audio,
            container: "matroska",
        })
    } else {
        None
    }
}

/// Returns `true` if `url` looks like an HLS `.m3u8` playlist URL (ignoring query strings).
pub fn is_hls_manifest_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.path().to_ascii_lowercase().ends_with(".m3u8")
}

/// Parses an HLS Master Playlist (`#EXT-X-STREAM-INF`) into selectable resolution variants.
/// Returns `Ok(None)` if the playlist is a media playlist (no `#EXT-X-STREAM-INF` variants).
pub fn parse_hls_master_variants(
    base_url: &str,
    content: &str,
) -> Result<Option<NativeProbeOutput>, String> {
    if !content.trim_start().starts_with("#EXTM3U") {
        return Ok(None);
    }
    let has_audio_group = content
        .lines()
        .any(|l| l.trim_start().starts_with("#EXT-X-MEDIA:") && l.contains("TYPE=AUDIO"));
    let mut formats = Vec::new();
    let mut pending_inf: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_inf = Some(rest.to_string());
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(attrs) = pending_inf.take() {
            let resolved = resolve_and_validate_media_uri(base_url, line)
                .map_err(|e| e.message)?;
            let (width, height) = parse_hls_resolution(&attrs).unwrap_or((0, 0));
            let bandwidth = parse_hls_attr_u64(&attrs, "BANDWIDTH");
            let fps = parse_hls_attr_f64(&attrs, "FRAME-RATE").map(|v| v.round() as u32);
            let codecs = parse_hls_quoted_attr(&attrs, "CODECS");
            let mut label_parts = Vec::new();
            if height > 0 {
                if fps.is_some_and(|f| f >= 50) {
                    label_parts.push(format!("{}p{}", height, fps.unwrap()));
                } else {
                    label_parts.push(format!("{}p", height));
                }
            } else if width > 0 {
                label_parts.push(format!("{}w", width));
            } else if let Some(bw) = bandwidth {
                label_parts.push(format!("{} kbps", bw / 1000));
            } else {
                label_parts.push(format!("HLS #{}", formats.len() + 1));
            }
            label_parts.push("HLS".to_string());
            if let Some(bw) = bandwidth {
                label_parts.push(format!("{:.1} Mbps", bw as f64 / 1_000_000.0));
            }
            let format_id = if height > 0 {
                format!("hls-{}p-{}", height, formats.len())
            } else {
                format!("hls-{}", formats.len())
            };
            formats.push(NativeFormatCandidate {
                label: label_parts.join(" · "),
                format_id,
                height: (height > 0).then_some(height),
                fps,
                ext: "mp4".to_string(),
                vcodec: codecs,
                acodec: if has_audio_group {
                    Some("aac".to_string())
                } else {
                    None
                },
                filesize_bytes: None,
                has_audio: true,
                is_audio_only: false,
                resolved_url: Some(resolved),
            });
        }
    }

    if formats.is_empty() {
        return Ok(None);
    }
    formats.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
    });
    Ok(Some(NativeProbeOutput {
        title: None,
        duration_sec: None,
        formats,
    }))
}

fn parse_hls_resolution(attrs: &str) -> Option<(u32, u32)> {
    let idx = attrs.find("RESOLUTION=")?;
    let rest = &attrs[idx + "RESOLUTION=".len()..];
    let token = rest.split(',').next()?.trim();
    let (w, h) = token.split_once('x').or_else(|| token.split_once('X'))?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

fn parse_hls_attr_u64(attrs: &str, key: &str) -> Option<u64> {
    let pat = format!("{}=", key);
    let idx = attrs.find(&pat)?;
    let rest = &attrs[idx + pat.len()..];
    rest.split(',').next()?.trim().trim_matches('"').parse().ok()
}

fn parse_hls_attr_f64(attrs: &str, key: &str) -> Option<f64> {
    let pat = format!("{}=", key);
    let idx = attrs.find(&pat)?;
    let rest = &attrs[idx + pat.len()..];
    rest.split(',').next()?.trim().trim_matches('"').parse().ok()
}

fn parse_hls_quoted_attr(attrs: &str, key: &str) -> Option<String> {
    let pat = format!("{}=\"", key);
    let idx = attrs.find(&pat)?;
    let rest = &attrs[idx + pat.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Extracts a Bilibili `BV...` video ID from standard watch URLs (`https://www.bilibili.com/video/BV...`).
pub fn extract_bilibili_bvid(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !(host == "bilibili.com" || host.ends_with(".bilibili.com")) {
        return None;
    }
    for seg in parsed.path_segments()? {
        if seg.starts_with("BV")
            && seg.len() >= 10
            && seg.len() <= 20
            && seg.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Some(seg.to_string());
        }
    }
    None
}

/// Extracts a `Cookie` header string for `target_domain` from a Netscape `cookies.txt` file.
pub fn extract_cookie_header_for_domain(cookies_path: &Path, target_domain: &str) -> Option<String> {
    let raw = std::fs::read_to_string(cookies_path).ok()?;
    let domain_lower = target_domain.to_ascii_lowercase();
    let mut pairs = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('\t').collect();
        if cols.len() < 7 {
            continue;
        }
        let cookie_domain = cols[0].trim_start_matches('.').to_ascii_lowercase();
        if domain_lower == cookie_domain || domain_lower.ends_with(&format!(".{}", cookie_domain)) {
            let name = cols[5].trim();
            let val = cols[6].trim();
            if !name.is_empty() {
                pairs.push(format!("{}={}", name, val));
            }
        }
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// Parses Bilibili `x/player/playurl` JSON (`dash.video` + `dash.audio`) into `NativeProbeOutput`.
pub fn parse_bilibili_playurl_formats(
    title: Option<String>,
    duration_sec: Option<u64>,
    playurl_json: &serde_json::Value,
) -> Option<NativeProbeOutput> {
    if playurl_json.get("code").and_then(|v| v.as_i64()) != Some(0) {
        return None;
    }
    let dash = playurl_json.get("data")?.get("dash")?;
    let videos = dash.get("video")?.as_array()?;
    let mut best_by_tier: std::collections::BTreeMap<(u32, bool), (u64, NativeFormatCandidate)> =
        std::collections::BTreeMap::new();

    for v in videos {
        let height = v.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        if height == 0 {
            continue;
        }
        let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
        let codecid = v.get("codecid").and_then(|x| x.as_u64()).unwrap_or(0);
        let codecs = v
            .get("codecs")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        let fps = v
            .get("frameRate")
            .or_else(|| v.get("frame_rate"))
            .and_then(|x| x.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .map(|f| f.round() as u32);
        let bw = v.get("bandwidth").and_then(|x| x.as_u64()).unwrap_or(0);
        let high_fps = fps.is_some_and(|f| f >= 50);
        // Prefer H.264 (codecid=7) for universal MP4 playback, then HEVC (12), then AV1 (13)
        let codec_bonus: u64 = match codecid {
            7 => 1_000_000_000,
            12 => 500_000_000,
            _ => 0,
        };
        let score = codec_bonus.saturating_add(bw);
        let codec_short = match codecid {
            7 => "H.264",
            12 => "HEVC",
            13 => "AV1",
            _ => "MP4",
        };
        let res_label = if high_fps {
            format!("{}p{}", height, fps.unwrap())
        } else {
            format!("{}p", height)
        };
        let cand = NativeFormatCandidate {
            label: format!("{} · {}", res_label, codec_short),
            format_id: format!("bili-{}-{}", id, codecid),
            height: Some(height),
            fps,
            ext: "mp4".to_string(),
            vcodec: codecs,
            acodec: Some("aac".to_string()),
            filesize_bytes: None,
            has_audio: true,
            is_audio_only: false,
            resolved_url: v
                .get("baseUrl")
                .or_else(|| v.get("base_url"))
                .and_then(|x| x.as_str())
                .map(str::to_string),
        };
        best_by_tier
            .entry((height, high_fps))
            .and_modify(|cur| {
                if score > cur.0 {
                    *cur = (score, cand.clone());
                }
            })
            .or_insert((score, cand));
    }

    let mut out: Vec<NativeFormatCandidate> = best_by_tier.into_values().map(|(_, c)| c).collect();
    out.sort_by(|a, b| {
        b.height
            .unwrap_or(0)
            .cmp(&a.height.unwrap_or(0))
            .then_with(|| b.fps.unwrap_or(0).cmp(&a.fps.unwrap_or(0)))
    });

    if let Some(audios) = dash.get("audio").and_then(|a| a.as_array())
        && let Some(best_a) = audios
            .iter()
            .max_by_key(|a| a.get("bandwidth").and_then(|x| x.as_u64()).unwrap_or(0))
    {
        let aid = best_a.get("id").and_then(|x| x.as_u64()).unwrap_or(30280);
        out.push(NativeFormatCandidate {
            label: "仅音频 · AAC".to_string(),
            format_id: format!("bili-audio-{}", aid),
            height: None,
            fps: None,
            ext: "m4a".to_string(),
            vcodec: None,
            acodec: best_a
                .get("codecs")
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .or_else(|| Some("mp4a.40.2".to_string())),
            filesize_bytes: None,
            has_audio: true,
            is_audio_only: true,
            resolved_url: best_a
                .get("baseUrl")
                .or_else(|| best_a.get("base_url"))
                .and_then(|x| x.as_str())
                .map(str::to_string),
        });
    }

    if out.is_empty() {
        return None;
    }
    Some(NativeProbeOutput {
        title,
        duration_sec,
        formats: out,
    })
}

fn normalize_proxy_for_remote_dns(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://")
        && scheme.eq_ignore_ascii_case("socks5")
    {
        return format!("socks5h://{}", rest);
    }
    trimmed.to_string()
}

fn build_native_probe_client(
    normalized_net_mode: &str,
    proxy_url: Option<&str>,
) -> Option<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(6))
        .timeout(std::time::Duration::from_secs(10))
        .tcp_nodelay(true)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36");
    match normalized_net_mode {
        "direct" => {
            builder = builder.no_proxy();
        }
        "manual" => {
            let raw = proxy_url.map(str::trim).filter(|s| !s.is_empty())?;
            let eff = normalize_proxy_for_remote_dns(raw);
            let proxy = reqwest::Proxy::all(&eff).ok()?;
            builder = builder.proxy(proxy);
        }
        _ => {}
    }
    builder.build().ok()
}

/// Zero-process async format probe fast-path for HLS Master `.m3u8` and Bilibili `BV...` URLs.
/// Returns `None` on unsupported URLs or upstream errors so callers seamlessly fall back to `yt-dlp`.
pub async fn probe_media_formats_native_async(
    page_url: &str,
    normalized_net_mode: &str,
    proxy_url: Option<&str>,
    cookies_file: Option<&str>,
    referer: Option<&str>,
) -> Option<NativeProbeOutput> {
    if is_hls_manifest_url(page_url) {
        let client = build_native_probe_client(normalized_net_mode, proxy_url)?;
        let mut req = client.get(page_url);
        if let Some(r) = referer.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.header("Referer", r);
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let text = resp.text().await.ok()?;
        if text.len() > 4 * 1024 * 1024 {
            return None;
        }
        return parse_hls_master_variants(page_url, &text).ok()?;
    }

    if let Some(bvid) = extract_bilibili_bvid(page_url) {
        let client = build_native_probe_client(normalized_net_mode, proxy_url)?;
        let cookie_hdr = cookies_file
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|p| extract_cookie_header_for_domain(Path::new(p), "bilibili.com"));

        let view_url = format!(
            "https://api.bilibili.com/x/web-interface/view?bvid={}",
            bvid
        );
        let mut vreq = client
            .get(&view_url)
            .header("Referer", "https://www.bilibili.com/");
        if let Some(ref c) = cookie_hdr {
            vreq = vreq.header("Cookie", c);
        }
        let vresp = vreq.send().await.ok()?;
        if !vresp.status().is_success() {
            return None;
        }
        let vjson: serde_json::Value = vresp.json().await.ok()?;
        if vjson.get("code").and_then(|v| v.as_i64()) != Some(0) {
            return None;
        }
        let data = vjson.get("data")?;
        let cid = data.get("cid").and_then(|v| v.as_u64())?;
        let title = data
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let duration_sec = data.get("duration").and_then(|v| v.as_u64());

        let play_url = format!(
            "https://api.bilibili.com/x/player/playurl?bvid={}&cid={}&fnval=4048&fourk=1",
            bvid, cid
        );
        let mut preq = client
            .get(&play_url)
            .header("Referer", "https://www.bilibili.com/");
        if let Some(ref c) = cookie_hdr {
            preq = preq.header("Cookie", c);
        }
        let presp = preq.send().await.ok()?;
        if !presp.status().is_success() {
            return None;
        }
        let pjson: serde_json::Value = presp.json().await.ok()?;
        return parse_bilibili_playurl_formats(title, duration_sec, &pjson);
    }

    None
}
