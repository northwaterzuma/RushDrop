//! Zero-dependency clipboard downloadable-URL classifier and Win32 sequence watcher.

use crate::runner::{DownloadEngineMode, select_download_engine};
use std::collections::BTreeMap;
use url::Url;

const MAX_CLIPBOARD_URL_CHARS: usize = 2048;

fn is_disabled_by_env() -> bool {
    [
        "RUSHDROP_DISABLE_CLIPBOARD_MONITOR",
        "RUSTCATCH_DISABLE_CLIPBOARD_MONITOR",
    ]
    .iter()
    .any(|key| {
        std::env::var(key)
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false)
    })
}

/// Extracts a single downloadable URL from clipboard text when it looks like a direct file,
/// FTP/FTPS file URL, or video/stream page (never triggers on plain website homepages or prose).
pub fn extract_downloadable_clipboard_url(
    raw: &str,
    category_rules: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_CLIPBOARD_URL_CHARS
        || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ftp" | "ftps") {
        return None;
    }
    if parsed.host_str().filter(|h| !h.is_empty()).is_none() {
        return None;
    }

    let path = parsed.path();
    let path_lower = path.to_ascii_lowercase();

    if matches!(scheme.as_str(), "ftp" | "ftps") {
        let has_file = path.rsplit('/').any(|seg| !seg.trim().is_empty());
        return has_file.then(|| trimmed.to_string());
    }

    if select_download_engine(trimmed, None, DownloadEngineMode::Auto) == "ytdlp" {
        let has_watch_query = parsed
            .query_pairs()
            .any(|(k, v)| k == "v" && !v.trim().is_empty());
        let has_non_root_path = !path_lower.is_empty() && path_lower != "/";
        if has_watch_query || has_non_root_path {
            return Some(trimmed.to_string());
        }
        return None;
    }

    const EXTRA_EXTS: &[&str] = &["tar.gz", "tar.xz", "tar.bz2", "apk", "dmg", "deb", "rpm", "AppImage"];
    for ext in EXTRA_EXTS {
        let suffix = format!(".{}", ext.to_ascii_lowercase());
        if path_lower.ends_with(&suffix) {
            return Some(trimmed.to_string());
        }
    }

    let last_seg = path_lower.rsplit('/').next().unwrap_or("");
    let (_, ext) = last_seg.rsplit_once('.')?;
    if ext.is_empty() {
        return None;
    }
    let matched_rule = category_rules
        .values()
        .flatten()
        .any(|configured| configured.trim().eq_ignore_ascii_case(ext));
    if matched_rule {
        Some(trimmed.to_string())
    } else {
        None
    }
}

#[cfg(windows)]
mod win_clip {
    use std::ffi::c_void;
    use std::ptr;

    type Handle = *mut c_void;
    type Bool = i32;
    const CF_UNICODETEXT: u32 = 13;
    const MAX_CLIP_U16: usize = 4096;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
        fn IsClipboardFormatAvailable(format: u32) -> Bool;
        fn OpenClipboard(h_wnd_new_owner: Handle) -> Bool;
        fn CloseClipboard() -> Bool;
        fn GetClipboardData(u_format: u32) -> Handle;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(h_mem: Handle) -> *const c_void;
        fn GlobalUnlock(h_mem: Handle) -> Bool;
    }

    pub struct ClipboardWatcher {
        last_seq: u32,
    }

    impl ClipboardWatcher {
        pub fn new() -> Self {
            let seq = unsafe { GetClipboardSequenceNumber() };
            Self { last_seq: seq }
        }

        pub fn poll_new_text(&mut self) -> Option<String> {
            if super::is_disabled_by_env() {
                return None;
            }
            let seq = unsafe { GetClipboardSequenceNumber() };
            if seq == 0 || seq == self.last_seq {
                return None;
            }
            if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
                self.last_seq = seq;
                return None;
            }
            if unsafe { OpenClipboard(ptr::null_mut()) } == 0 {
                return None;
            }
            let mut result = None;
            let h_data = unsafe { GetClipboardData(CF_UNICODETEXT) };
            if !h_data.is_null() {
                let ptr_u16 = unsafe { GlobalLock(h_data) as *const u16 };
                if !ptr_u16.is_null() {
                    let mut len = 0usize;
                    while len < MAX_CLIP_U16 {
                        if unsafe { *ptr_u16.add(len) } == 0 {
                            break;
                        }
                        len += 1;
                    }
                    let slice = unsafe { std::slice::from_raw_parts(ptr_u16, len) };
                    result = Some(String::from_utf16_lossy(slice));
                    unsafe {
                        let _ = GlobalUnlock(h_data);
                    }
                }
            }
            unsafe {
                let _ = CloseClipboard();
            }
            self.last_seq = seq;
            result
        }
    }
}

#[cfg(not(windows))]
mod win_clip {
    pub struct ClipboardWatcher;

    impl ClipboardWatcher {
        pub fn new() -> Self {
            Self
        }

        pub fn poll_new_text(&mut self) -> Option<String> {
            None
        }
    }
}

pub use win_clip::ClipboardWatcher;
