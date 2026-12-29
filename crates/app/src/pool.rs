//! Download buffer pool (`pending_urls.txt` + `pool_meta.json` + `failed_urls.txt`).
//! Uses a plain-text line-per-URL file as the single source of truth so users can inspect or edit
//! queued links directly in any editor while RushDrop atomically manages dispatch, cooldown
//! intervals, daily time windows, completion cleanup, and retry limits.

use chrono::{Local, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

fn default_interval_seconds() -> u64 {
    60
}

fn default_max_active() -> u8 {
    1
}

fn default_window_start() -> String {
    "02:00".to_string()
}

fn default_window_end() -> String {
    "07:00".to_string()
}

fn default_max_retries() -> u8 {
    3
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadPoolConfig {
    pub enabled: bool,
    pub ai_auto_pool: bool,
    /// Minimum cooldown interval (in seconds) between dispatches/completions to avoid blocking or rate limits.
    pub interval_seconds: u64,
    /// Maximum concurrent active tasks dispatched from the pool (defaults to 1 = strict serial).
    pub max_active: u8,
    pub window_enabled: bool,
    pub window_start_hhmm: String,
    pub window_end_hhmm: String,
    pub max_retries: u8,
    pub pool_file_override: Option<String>,
}

impl Default for DownloadPoolConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ai_auto_pool: true,
            interval_seconds: default_interval_seconds(),
            max_active: default_max_active(),
            window_enabled: false,
            window_start_hhmm: default_window_start(),
            window_end_hhmm: default_window_end(),
            max_retries: default_max_retries(),
            pool_file_override: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PoolEntryMeta {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub out_dir: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub max_height: Option<u32>,
    #[serde(default)]
    pub format_id: Option<String>,
    #[serde(default)]
    pub audio_only: bool,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub added_at_utc: String,
    #[serde(default)]
    pub retry_count: u8,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub active_task_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolFailedEntry {
    pub url: String,
    pub failed_at_utc: String,
    pub retry_count: u8,
    pub last_error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PoolMetaFile {
    pub entries: BTreeMap<String, PoolEntryMeta>,
    pub failed: Vec<PoolFailedEntry>,
    pub last_dispatch_epoch_ms: u64,
    pub last_completed_epoch_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolAddResult {
    pub added_count: usize,
    pub skipped_duplicates: usize,
    pub invalid_count: usize,
    pub pool_size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolPaths {
    pub pool_file: PathBuf,
    pub meta_file: PathBuf,
    pub failed_file: PathBuf,
    pub pool_dir: PathBuf,
}

pub fn resolve_pool_paths(data_dir: &Path, cfg: &DownloadPoolConfig) -> PoolPaths {
    let pool_file = cfg
        .pool_file_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("pool").join("pending_urls.txt"));
    let pool_dir = pool_file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| data_dir.join("pool"));
    let meta_file = pool_dir.join("pool_meta.json");
    let failed_file = pool_dir.join("failed_urls.txt");
    PoolPaths {
        pool_file,
        meta_file,
        failed_file,
        pool_dir,
    }
}

pub fn is_valid_pool_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.contains(char::is_whitespace) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    ["http://", "https://", "ftp://", "ftps://", "magnet:", "hf://"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

pub fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "pool.tmp".to_string());
    let tmp_path = path.with_file_name(format!("{}.tmp", file_name));
    let mut f = File::create(&tmp_path)?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    drop(f);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp_path, path)
}

pub fn ensure_pool_files_exist(paths: &PoolPaths) -> std::io::Result<()> {
    fs::create_dir_all(&paths.pool_dir)?;
    if !paths.pool_file.exists() {
        let header = "# RushDrop 缓冲下载池 (每行一个待下载链接，# 开头为注释)\n\
                      # 下载完成后对应行会被自动清除，也可直接用记事本编辑本文件\n";
        write_atomic(&paths.pool_file, header)?;
    }
    Ok(())
}

pub fn read_pending_urls(path: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if is_valid_pool_url(trimmed) && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn load_pool_meta(meta_file: &Path) -> PoolMetaFile {
    let Ok(raw) = fs::read_to_string(meta_file) else {
        return PoolMetaFile::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_pool_meta(meta_file: &Path, meta: &PoolMetaFile) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_atomic(meta_file, &format!("{}\n", json))
}

pub fn add_urls_to_pool(
    pool_file: &Path,
    meta_file: &Path,
    items: Vec<PoolEntryMeta>,
) -> std::io::Result<PoolAddResult> {
    let existing_raw = fs::read_to_string(pool_file).unwrap_or_else(|_| {
        "# RushDrop 缓冲下载池 (每行一个待下载链接，# 开头为注释)\n\
         # 下载完成后对应行会被自动清除，也可直接用记事本编辑本文件\n"
            .to_string()
    });
    let mut existing_set: HashSet<String> = HashSet::new();
    for line in existing_raw.lines() {
        let t = line.trim();
        if !t.is_empty() && !t.starts_with('#') {
            existing_set.insert(t.to_string());
        }
    }

    let mut meta = load_pool_meta(meta_file);
    let mut out_buf = existing_raw;
    if !out_buf.is_empty() && !out_buf.ends_with('\n') {
        out_buf.push('\n');
    }

    let mut added_count = 0usize;
    let mut skipped_duplicates = 0usize;
    let mut invalid_count = 0usize;
    let now_utc = Utc::now().to_rfc3339();

    for mut item in items {
        let url = item.url.trim().to_string();
        if !is_valid_pool_url(&url) {
            invalid_count += 1;
            continue;
        }
        item.url = url.clone();
        if item.added_at_utc.is_empty() {
            item.added_at_utc = now_utc.clone();
        }
        if item.source.is_empty() {
            item.source = "manual".to_string();
        }
        if existing_set.contains(&url) {
            skipped_duplicates += 1;
            meta.entries.entry(url).or_insert(item);
            continue;
        }
        existing_set.insert(url.clone());
        out_buf.push_str(&url);
        out_buf.push('\n');
        meta.entries.insert(url, item);
        added_count += 1;
    }

    if added_count > 0 || !pool_file.exists() {
        write_atomic(pool_file, &out_buf)?;
    }
    save_pool_meta(meta_file, &meta)?;

    Ok(PoolAddResult {
        added_count,
        skipped_duplicates,
        invalid_count,
        pool_size: existing_set.len(),
    })
}

/// Removes `target_url` from `pending_urls.txt` while preserving comments and other entries,
/// and removes its entry from `pool_meta.json`.
pub fn remove_url_from_pool(
    pool_file: &Path,
    meta_file: &Path,
    target_url: &str,
) -> std::io::Result<bool> {
    let needle = target_url.trim();
    let mut removed = false;
    if let Ok(raw) = fs::read_to_string(pool_file) {
        let mut out_lines = Vec::new();
        for line in raw.lines() {
            let t = line.trim();
            if !t.is_empty() && !t.starts_with('#') && t == needle {
                removed = true;
                continue;
            }
            out_lines.push(line);
        }
        if removed {
            let mut content = out_lines.join("\n");
            if !content.is_empty() {
                content.push('\n');
            }
            write_atomic(pool_file, &content)?;
        }
    }
    let mut meta = load_pool_meta(meta_file);
    let meta_removed = meta.entries.remove(needle).is_some();
    if meta_removed || removed {
        save_pool_meta(meta_file, &meta)?;
    }
    Ok(removed || meta_removed)
}

pub fn clear_pool(
    pool_file: &Path,
    meta_file: &Path,
    failed_file: &Path,
    include_failed: bool,
) -> std::io::Result<()> {
    let header = "# RushDrop 缓冲下载池 (每行一个待下载链接，# 开头为注释)\n\
                  # 下载完成后对应行会被自动清除，也可直接用记事本编辑本文件\n";
    write_atomic(pool_file, header)?;
    let mut meta = load_pool_meta(meta_file);
    meta.entries.clear();
    if include_failed {
        meta.failed.clear();
        if failed_file.exists() {
            let _ = fs::remove_file(failed_file);
        }
    }
    save_pool_meta(meta_file, &meta)
}

pub fn record_failed_to_file(
    failed_file: &Path,
    url: &str,
    retries: u8,
    reason: &str,
) -> std::io::Result<()> {
    let mut existing = fs::read_to_string(failed_file).unwrap_or_else(|_| {
        "# RushDrop 缓冲下载池失败记录（达到重试上限后从 pending_urls.txt 移至此文件）\n".to_string()
    });
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    let clean_reason = reason.replace(['\r', '\n'], " ");
    existing.push_str(&format!(
        "# [{}] retries={} error={}\n{}\n",
        Utc::now().to_rfc3339(),
        retries,
        clean_reason,
        url.trim()
    ));
    write_atomic(failed_file, &existing)
}

pub fn parse_hhmm_minutes(s: &str) -> Option<u16> {
    let (hh, mm) = s.trim().split_once(':')?;
    let h: u16 = hh.trim().parse().ok()?;
    let m: u16 = mm.trim().parse().ok()?;
    if h <= 23 && m <= 59 {
        Some(h * 60 + m)
    } else {
        None
    }
}

pub fn current_local_minutes() -> u16 {
    let now = Local::now();
    (now.hour() * 60 + now.minute()) as u16
}

/// Evaluates whether `now_local_minutes` falls inside `[start, end)`.
/// Handles overnight windows such as `23:00` -> `06:00`.
pub fn is_within_window(cfg: &DownloadPoolConfig, now_local_minutes: u16) -> bool {
    if !cfg.window_enabled {
        return true;
    }
    let (Some(start), Some(end)) = (
        parse_hhmm_minutes(&cfg.window_start_hhmm),
        parse_hhmm_minutes(&cfg.window_end_hhmm),
    ) else {
        return true;
    };
    if start == end {
        return true;
    }
    if start < end {
        now_local_minutes >= start && now_local_minutes < end
    } else {
        now_local_minutes >= start || now_local_minutes < end
    }
}

pub fn cooldown_remaining_secs(
    cfg: &DownloadPoolConfig,
    meta: &PoolMetaFile,
    now_epoch_ms: u64,
) -> u64 {
    if cfg.interval_seconds == 0 {
        return 0;
    }
    let anchor_ms = meta.last_completed_epoch_ms.max(meta.last_dispatch_epoch_ms);
    if anchor_ms == 0 {
        return 0;
    }
    let interval_ms = cfg.interval_seconds.saturating_mul(1000);
    let ready_at = anchor_ms.saturating_add(interval_ms);
    if now_epoch_ms >= ready_at {
        0
    } else {
        ready_at.saturating_sub(now_epoch_ms).div_ceil(1000)
    }
}

/// Parses pasted multi-line text into valid `PoolEntryMeta` items (ignoring blank lines & `#` comments).
pub fn parse_bulk_pool_text(raw: &str, source: &str) -> (Vec<PoolEntryMeta>, usize) {
    let mut items = Vec::new();
    let mut invalid = 0usize;
    let now_utc = Utc::now().to_rfc3339();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if is_valid_pool_url(t) {
            items.push(PoolEntryMeta {
                url: t.to_string(),
                source: source.to_string(),
                added_at_utc: now_utc.clone(),
                ..Default::default()
            });
        } else {
            invalid += 1;
        }
    }
    (items, invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_pool_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_pool_file_add_dedup_preserve_comments_and_remove() {
        let dir = tmp_pool_dir("rushdrop-pool-unit");
        let pool_file = dir.join("pending_urls.txt");
        let meta_file = dir.join("pool_meta.json");
        let failed_file = dir.join("failed_urls.txt");
        fs::write(&pool_file, "# user note\nhttps://example.com/a.bin\n").unwrap();

        let res = add_urls_to_pool(
            &pool_file,
            &meta_file,
            vec![
                PoolEntryMeta {
                    url: "https://example.com/a.bin".to_string(),
                    source: "mcp".to_string(),
                    ..Default::default()
                },
                PoolEntryMeta {
                    url: "https://example.com/b.bin".to_string(),
                    source: "manual".to_string(),
                    ..Default::default()
                },
                PoolEntryMeta {
                    url: "not-a-url".to_string(),
                    source: "manual".to_string(),
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        assert_eq!(res.added_count, 1);
        assert_eq!(res.skipped_duplicates, 1);
        assert_eq!(res.invalid_count, 1);
        assert_eq!(res.pool_size, 2);

        assert!(remove_url_from_pool(&pool_file, &meta_file, "https://example.com/a.bin").unwrap());
        let text = fs::read_to_string(&pool_file).unwrap();
        assert!(text.contains("# user note"));
        assert!(!text.contains("https://example.com/a.bin"));
        assert!(text.contains("https://example.com/b.bin"));

        record_failed_to_file(&failed_file, "https://example.com/c.bin", 3, "HTTP 500").unwrap();
        assert!(fs::read_to_string(&failed_file).unwrap().contains("https://example.com/c.bin"));

        clear_pool(&pool_file, &meta_file, &failed_file, true).unwrap();
        assert!(read_pending_urls(&pool_file).is_empty());
        assert!(!failed_file.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_window_and_cooldown_calculations() {
        let mut cfg = DownloadPoolConfig {
            window_enabled: true,
            window_start_hhmm: "23:00".to_string(),
            window_end_hhmm: "06:00".to_string(),
            interval_seconds: 1800,
            ..Default::default()
        };
        assert!(is_within_window(&cfg, 23 * 60 + 30));
        assert!(is_within_window(&cfg, 2 * 60));
        assert!(!is_within_window(&cfg, 12 * 60));

        cfg.window_start_hhmm = "02:00".to_string();
        cfg.window_end_hhmm = "07:00".to_string();
        assert!(is_within_window(&cfg, 3 * 60));
        assert!(!is_within_window(&cfg, 8 * 60));

        let mut meta = PoolMetaFile::default();
        assert_eq!(cooldown_remaining_secs(&cfg, &meta, 100_000), 0);
        meta.last_completed_epoch_ms = 100_000;
        assert_eq!(cooldown_remaining_secs(&cfg, &meta, 100_000 + 600_000), 1200);
        assert_eq!(cooldown_remaining_secs(&cfg, &meta, 100_000 + 1_800_000), 0);
    }
}
