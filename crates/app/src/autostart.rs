//! 跨平台开机自启与浏览器 Native Messaging Host 注册/路径管理。
//! - Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 与 Chrome/Edge/Chromium/Firefox `HKCU` 注册表；
//! - macOS: `~/Library/LaunchAgents/com.rushdrop.app.plist` 与 `~/Library/Application Support/.../NativeMessagingHosts/`；
//! - Linux: `$XDG_CONFIG_HOME/autostart/rushdrop.desktop` 与 `.config/.../NativeMessagingHosts/` / `~/.mozilla/native-messaging-hosts/`。

use std::path::{Path, PathBuf};

pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const AUTOSTART_VALUE_NAME: &str = "RushDrop";
pub const CHROME_NMH_SUBKEY: &str =
    r"Software\Google\Chrome\NativeMessagingHosts\com.rushdrop.bridge";
pub const EDGE_NMH_SUBKEY: &str =
    r"Software\Microsoft\Edge\NativeMessagingHosts\com.rushdrop.bridge";
pub const CHROMIUM_NMH_SUBKEY: &str =
    r"Software\Chromium\NativeMessagingHosts\com.rushdrop.bridge";
pub const FIREFOX_NMH_SUBKEY: &str =
    r"Software\Mozilla\NativeMessagingHosts\com.rushdrop.bridge";
/// Built-in fixed 32-char Chrome/Edge extension ID derived from `extension/manifest.json` `"key"`.
pub const OFFICIAL_CHROME_EXTENSION_ID: &str = "dhijcoaeibjnahlopghmegilfdcebbef";
/// Official Gecko add-on ID used for Firefox AMO packages.
pub const OFFICIAL_FIREFOX_EXTENSION_ID: &str = "extension@rushdrop.app";
/// Store-assigned 32-char Chromium extension IDs (populated after Web Store / Edge Add-ons approval).
pub const OFFICIAL_STORE_CHROME_IDS: &[&str] = &[];
pub const NMH_FIREFOX_MANIFEST_FILENAME: &str = "com.rushdrop.bridge.firefox.json";

/// Normalizes a raw extension ID or origin string into canonical form:
/// - Chromium: `chrome-extension://<32-char-a..p>/`
/// - Firefox:  `moz-addon://<user@domain|{uuid}>/`
pub fn canonical_extension_origin(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches('/');
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix("chrome-extension://") {
        let id = rest.trim_matches('/');
        return (!id.is_empty()).then(|| format!("chrome-extension://{}/", id));
    }
    if let Some(rest) = s.strip_prefix("moz-addon://") {
        let id = rest.trim_matches('/');
        return (!id.is_empty()).then(|| format!("moz-addon://{}/", id));
    }
    if s.contains('@') || (s.starts_with('{') && s.ends_with('}')) {
        return Some(format!("moz-addon://{}/", s));
    }
    if s.len() == 32 && s.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
        return Some(format!("chrome-extension://{}/", s));
    }
    None
}

/// Builds Chromium `com.rushdrop.bridge.json` manifest JSON (`allowed_origins`).
pub fn generate_chromium_native_host_manifest(
    host_exe_abs_path: &str,
    allowed_extension_ids: &[String],
) -> serde_json::Value {
    let mut origins: Vec<String> = Vec::new();
    for raw in allowed_extension_ids {
        let origin = canonical_extension_origin(raw)
            .unwrap_or_else(|| format!("chrome-extension://{}/", raw.trim().trim_matches('/')));
        if !origins.iter().any(|o| o == &origin) {
            origins.push(origin);
        }
    }
    serde_json::json!({
        "name": "com.rushdrop.bridge",
        "description": "RushDrop Native Messaging Host Bridge",
        "path": host_exe_abs_path,
        "type": "stdio",
        "allowed_origins": origins
    })
}

/// Builds Firefox `com.rushdrop.bridge.firefox.json` manifest JSON (`allowed_extensions`).
pub fn generate_firefox_native_host_manifest(
    host_exe_abs_path: &str,
    allowed_extensions: &[String],
) -> serde_json::Value {
    let mut exts: Vec<String> = Vec::new();
    for raw in allowed_extensions {
        let trimmed = raw
            .trim()
            .trim_matches('/')
            .strip_prefix("moz-addon://")
            .unwrap_or(raw.trim().trim_matches('/'))
            .trim_matches('/');
        if !trimmed.is_empty() && !exts.iter().any(|e| e == trimmed) {
            exts.push(trimmed.to_string());
        }
    }
    serde_json::json!({
        "name": "com.rushdrop.bridge",
        "description": "RushDrop Native Messaging Host Bridge",
        "path": host_exe_abs_path,
        "type": "stdio",
        "allowed_extensions": exts
    })
}

/// Splits comma-separated extension IDs into `(chromium_ids, firefox_ids)`, always including
/// built-in official IDs.
pub fn partition_extension_ids(extra_csv: &str) -> (Vec<String>, Vec<String>) {
    let mut chromium = vec![OFFICIAL_CHROME_EXTENSION_ID.to_string()];
    for id in OFFICIAL_STORE_CHROME_IDS {
        if !id.is_empty() && !chromium.iter().any(|x| x == id) {
            chromium.push((*id).to_string());
        }
    }
    let mut firefox = vec![OFFICIAL_FIREFOX_EXTENSION_ID.to_string()];
    for token in extra_csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let cleaned = token.trim_matches('/');
        if let Some(rest) = cleaned.strip_prefix("moz-addon://") {
            let id = rest.trim_matches('/');
            if !id.is_empty() && !firefox.iter().any(|x| x == id) {
                firefox.push(id.to_string());
            }
        } else if cleaned.contains('@') || (cleaned.starts_with('{') && cleaned.ends_with('}')) {
            if !firefox.iter().any(|x| x == cleaned) {
                firefox.push(cleaned.to_string());
            }
        } else {
            let id = cleaned
                .strip_prefix("chrome-extension://")
                .unwrap_or(cleaned)
                .trim_matches('/');
            if !id.is_empty() && !chromium.iter().any(|x| x == id) {
                chromium.push(id.to_string());
            }
        }
    }
    (chromium, firefox)
}

fn decode_base64_standard(input: &str) -> Option<Vec<u8>> {
    let mut cleaned = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        cleaned.push(b);
    }
    if cleaned.is_empty() || cleaned.len() % 4 != 0 {
        return None;
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for chunk in cleaned.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let pad1 = chunk[2] == b'=';
        let pad2 = chunk[3] == b'=';
        if pad1 && !pad2 {
            return None;
        }
        let c = if pad1 { 0 } else { val(chunk[2])? };
        let d = if pad2 { 0 } else { val(chunk[3])? };
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push(((n >> 16) & 0xff) as u8);
        if !pad1 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if !pad2 {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}

/// Derives Chromium's 32-char `a..p` extension ID from a base64 DER SPKI `"key"`.
pub fn derive_chrome_extension_id_from_base64_spki(key_b64: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let der = decode_base64_standard(key_b64)?;
    let hash = Sha256::digest(&der);
    let mut id = String::with_capacity(32);
    for &byte in &hash[..16] {
        id.push((b'a' + (byte >> 4)) as char);
        id.push((b'a' + (byte & 0x0f)) as char);
    }
    Some(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    Windows,
    MacOs,
    Linux,
}

impl TargetOs {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
        }
    }
}

pub const MACOS_LAUNCH_AGENT_LABEL: &str = "com.rushdrop.app";
pub const LINUX_AUTOSTART_DESKTOP_FILE: &str = "rushdrop.desktop";
pub const NMH_MANIFEST_FILENAME: &str = "com.rushdrop.bridge.json";

/// Strips the Windows `\\?\` or `\\?\UNC\` verbatim path prefix produced by `std::fs::canonicalize`
/// because Chrome/Edge Native Messaging rejects `\\?\` paths in registry values and host manifests.
pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc_tail) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", unc_tail))
    } else if let Some(drive_tail) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(drive_tail)
    } else {
        path.to_path_buf()
    }
}

/// Normalizes a path for Windows Explorer / shell commands (no `\\?\` prefix, backslashes only).
pub fn normalize_windows_shell_path(path: &Path) -> String {
    strip_windows_verbatim_prefix(path)
        .to_string_lossy()
        .replace('/', "\\")
}

/// Formats `/select,"<path>"` for `explorer.exe` so paths containing spaces are not misparsed into Documents.
pub fn format_windows_explorer_select_arg(path: &Path) -> String {
    format!("/select,\"{}\"", normalize_windows_shell_path(path))
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Returns the macOS user LaunchAgent plist path under `$HOME`.
pub fn macos_launch_agent_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", MACOS_LAUNCH_AGENT_LABEL))
}

/// Renders a valid macOS LaunchAgent XML property list for RustCatch.
pub fn render_macos_launch_agent_plist(exe_path: &Path, start_minimized: bool) -> String {
    let exe_escaped = xml_escape(&exe_path.to_string_lossy());
    let min_arg = if start_minimized {
        "\n        <string>--start-minimized</string>"
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>Label</key>\n\
    <string>{}</string>\n\
    <key>ProgramArguments</key>\n\
    <array>\n\
        <string>{}</string>{}\n\
    </array>\n\
    <key>RunAtLoad</key>\n\
    <true/>\n\
</dict>\n\
</plist>\n",
        MACOS_LAUNCH_AGENT_LABEL, exe_escaped, min_arg
    )
}

/// Writes or removes a macOS LaunchAgent plist at `plist_path`.
pub fn set_macos_autostart_at(
    plist_path: &Path,
    enabled: bool,
    exe_path: Option<&Path>,
) -> Result<bool, String> {
    if enabled {
        let exe = match exe_path {
            Some(p) => p.to_path_buf(),
            None => std::env::current_exe()
                .map_err(|e| format!("无法获取当前可执行文件路径: {}", e))?,
        };
        if let Some(parent) = plist_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 LaunchAgents 目录失败: {}", e))?;
        }
        let xml = render_macos_launch_agent_plist(&exe, true);
        std::fs::write(plist_path, xml)
            .map_err(|e| format!("写入 LaunchAgent plist 失败: {}", e))?;
        Ok(true)
    } else {
        if plist_path.exists() {
            std::fs::remove_file(plist_path)
                .map_err(|e| format!("移除 LaunchAgent plist 失败: {}", e))?;
        }
        Ok(false)
    }
}

/// Queries an existing macOS LaunchAgent plist and returns its primary executable `<string>`.
pub fn query_macos_autostart_at(plist_path: &Path) -> Result<Option<String>, String> {
    if !plist_path.exists() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(plist_path)
        .map_err(|e| format!("读取 LaunchAgent plist 失败: {}", e))?;
    if !content.contains("<key>RunAtLoad</key>") || !content.contains("<true/>") {
        return Ok(None);
    }
    if let Some(arr_idx) = content.find("<array>") {
        let tail = &content[arr_idx..];
        if let Some(s_start) = tail.find("<string>") {
            let after = &tail[s_start + "<string>".len()..];
            if let Some(s_end) = after.find("</string>") {
                return Ok(Some(
                    after[..s_end]
                        .replace("&amp;", "&")
                        .replace("&lt;", "<")
                        .replace("&gt;", ">")
                        .replace("&quot;", "\"")
                        .replace("&apos;", "'"),
                ));
            }
        }
    }
    Ok(Some(MACOS_LAUNCH_AGENT_LABEL.to_string()))
}

/// Returns the Linux XDG autostart `.desktop` path.
pub fn linux_autostart_desktop_path(xdg_config_home: Option<&Path>, home: &Path) -> PathBuf {
    let base = xdg_config_home
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".config"));
    base.join("autostart").join(LINUX_AUTOSTART_DESKTOP_FILE)
}

/// Renders an XDG Desktop Entry for Linux autostart.
pub fn render_linux_autostart_desktop(exe_path: &Path, start_minimized: bool) -> String {
    let cmd = format_autostart_command(exe_path, start_minimized);
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Version=1.0\n\
Name=RushDrop\n\
Comment=RushDrop Download Manager\n\
Exec={}\n\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n",
        cmd
    )
}

/// Writes or removes a Linux XDG `.desktop` autostart entry at `desktop_path`.
pub fn set_linux_autostart_at(
    desktop_path: &Path,
    enabled: bool,
    exe_path: Option<&Path>,
) -> Result<bool, String> {
    if enabled {
        let exe = match exe_path {
            Some(p) => p.to_path_buf(),
            None => std::env::current_exe()
                .map_err(|e| format!("无法获取当前可执行文件路径: {}", e))?,
        };
        if let Some(parent) = desktop_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 XDG autostart 目录失败: {}", e))?;
        }
        let content = render_linux_autostart_desktop(&exe, true);
        std::fs::write(desktop_path, content)
            .map_err(|e| format!("写入 XDG autostart 文件失败: {}", e))?;
        Ok(true)
    } else {
        if desktop_path.exists() {
            std::fs::remove_file(desktop_path)
                .map_err(|e| format!("移除 XDG autostart 文件失败: {}", e))?;
        }
        Ok(false)
    }
}

/// Queries an existing Linux `.desktop` autostart entry and returns its `Exec=` command.
pub fn query_linux_autostart_at(desktop_path: &Path) -> Result<Option<String>, String> {
    if !desktop_path.exists() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(desktop_path)
        .map_err(|e| format!("读取 XDG autostart 文件失败: {}", e))?;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("Exec=") {
            return Ok(Some(val.trim().to_string()));
        }
    }
    Ok(None)
}

/// Resolves per-OS Native Messaging Host manifest file paths for Chrome/Edge/Chromium/Firefox.
/// On Windows, Native Messaging registration uses HKCU registry subkeys pointing to one manifest,
/// so this returns filesystem locations specifically for `MacOs` and `Linux`.
pub fn native_host_manifest_paths(
    os: TargetOs,
    browser: &str,
    home: &Path,
    xdg_config_home: Option<&Path>,
) -> Vec<(&'static str, PathBuf)> {
    let want = |name: &str| browser == "all" || browser == name;
    match os {
        TargetOs::Windows => Vec::new(),
        TargetOs::MacOs => {
            let support = home.join("Library").join("Application Support");
            let mut out = Vec::new();
            if want("chrome") {
                out.push((
                    "chrome",
                    support
                        .join("Google")
                        .join("Chrome")
                        .join("NativeMessagingHosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            if want("edge") {
                out.push((
                    "edge",
                    support
                        .join("Microsoft Edge")
                        .join("NativeMessagingHosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            if want("chromium") {
                out.push((
                    "chromium",
                    support
                        .join("Chromium")
                        .join("NativeMessagingHosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            if want("firefox") {
                out.push((
                    "firefox",
                    support
                        .join("Mozilla")
                        .join("NativeMessagingHosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            out
        }
        TargetOs::Linux => {
            let cfg_root = xdg_config_home
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".config"));
            let mut out = Vec::new();
            if want("chrome") {
                out.push((
                    "chrome",
                    cfg_root
                        .join("google-chrome")
                        .join("NativeMessagingHosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            if want("edge") {
                out.push((
                    "edge",
                    cfg_root
                        .join("microsoft-edge")
                        .join("NativeMessagingHosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            if want("chromium") {
                out.push((
                    "chromium",
                    cfg_root
                        .join("chromium")
                        .join("NativeMessagingHosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            if want("firefox") {
                out.push((
                    "firefox",
                    home.join(".mozilla")
                        .join("native-messaging-hosts")
                        .join(NMH_MANIFEST_FILENAME),
                ));
            }
            out
        }
    }
}

/// Reports truthful current-OS desktop capability adapters for `doctor` and verification.
pub fn detect_platform_capabilities() -> serde_json::Value {
    let os = TargetOs::current();
    let (autostart_backend, nmh_backend, tray_backend, open_reveal_backend, process_tree_backend) =
        match os {
            TargetOs::Windows => (
                "windows_hkcu_run",
                "windows_hkcu_native_messaging_hosts",
                "win32_shell_notify_icon",
                "windows_explorer_start",
                "windows_job_object_kill_tree",
            ),
            TargetOs::MacOs => (
                "macos_launch_agent_plist",
                "macos_application_support_json",
                "unimplemented_non_windows",
                "macos_open_finder",
                "unix_process_group_sigterm_sigkill",
            ),
            TargetOs::Linux => (
                "linux_xdg_autostart_desktop",
                "linux_xdg_config_and_mozilla_json",
                "unimplemented_non_windows",
                "linux_xdg_open",
                "unix_process_group_sigterm_sigkill",
            ),
        };
    serde_json::json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "autostart_backend": autostart_backend,
        "nmh_backend": nmh_backend,
        "tray_backend": tray_backend,
        "tray_supported": cfg!(windows),
        "open_reveal_backend": open_reveal_backend,
        "process_tree_backend": process_tree_backend,
        "credential_redaction": true,
        "cjk_font_bundled": true,
    })
}

/// 构造开机自启命令行（引号包裹可执行路径，可附带 `--start-minimized`）。
pub fn format_autostart_command(exe_path: &Path, start_minimized: bool) -> String {
    let raw = exe_path.to_string_lossy();
    let escaped = raw.replace('"', "\\\"");
    if start_minimized {
        format!("\"{}\" --start-minimized", escaped)
    } else {
        format!("\"{}\"", escaped)
    }
}

/// 检查当前测试/运行环境是否禁用了真实注册表写入。
pub fn registry_writes_disabled() -> bool {
    [
        "RUSHDROP_DISABLE_REGISTRY_WRITES",
        "RUSHDROP_DISABLE_AUTOSTART_REG",
        "RUSTCATCH_DISABLE_REGISTRY_WRITES",
        "RUSTCATCH_DISABLE_AUTOSTART_REG",
    ]
    .iter()
    .any(|key| {
        std::env::var(key)
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false)
    })
}

#[cfg(windows)]
mod win_reg {
    use super::format_autostart_command;
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr;

    type HKey = *mut c_void;
    type LStatus = i32;

    const HKEY_CURRENT_USER: HKey = (0x8000_0001_u32 as i32) as isize as HKey;
    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WRITE: u32 = 0x0002_0006;
    const REG_OPTION_NON_VOLATILE: u32 = 0;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: LStatus = 0;
    const ERROR_FILE_NOT_FOUND: LStatus = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            h_key: HKey,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut HKey,
            lpdw_disposition: *mut u32,
        ) -> LStatus;
        fn RegOpenKeyExW(
            h_key: HKey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut HKey,
        ) -> LStatus;
        fn RegSetValueExW(
            h_key: HKey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> LStatus;
        fn RegDeleteValueW(h_key: HKey, lp_value_name: *const u16) -> LStatus;
        fn RegDeleteKeyW(h_key: HKey, lp_sub_key: *const u16) -> LStatus;
        fn RegQueryValueExW(
            h_key: HKey,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> LStatus;
        fn RegCloseKey(h_key: HKey) -> LStatus;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn set_registry_autostart_at(
        subkey: &str,
        value_name: &str,
        enabled: bool,
        exe_path: Option<&Path>,
    ) -> Result<bool, String> {
        let subkey_w = to_wide_nul(subkey);
        let name_w = to_wide_nul(value_name);
        let mut hkey: HKey = ptr::null_mut();

        if enabled {
            let exe = match exe_path {
                Some(p) => p.to_path_buf(),
                None => std::env::current_exe()
                    .map_err(|e| format!("无法获取当前可执行文件路径: {}", e))?,
            };
            let cmd = format_autostart_command(&exe, true);
            let data_w = to_wide_nul(&cmd);
            let byte_len = (data_w.len() * std::mem::size_of::<u16>()) as u32;
            let status = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    ptr::null(),
                    &mut hkey,
                    ptr::null_mut(),
                )
            };
            if status != ERROR_SUCCESS {
                return Err(format!("RegCreateKeyExW 失败 (code={})", status));
            }
            let set_status = unsafe {
                RegSetValueExW(
                    hkey,
                    name_w.as_ptr(),
                    0,
                    REG_SZ,
                    data_w.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            if set_status != ERROR_SUCCESS {
                return Err(format!("RegSetValueExW 失败 (code={})", set_status));
            }
            Ok(true)
        } else {
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    KEY_WRITE,
                    &mut hkey,
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(false);
            }
            if status != ERROR_SUCCESS {
                return Err(format!("RegOpenKeyExW 失败 (code={})", status));
            }
            let del_status = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
                return Err(format!("RegDeleteValueW 失败 (code={})", del_status));
            }
            Ok(false)
        }
    }

    pub fn query_registry_autostart_at(
        subkey: &str,
        value_name: &str,
    ) -> Result<Option<String>, String> {
        let subkey_w = to_wide_nul(subkey);
        let name_w = to_wide_nul(value_name);
        let mut hkey: HKey = ptr::null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW 查询失败 (code={})", status));
        }

        let mut val_type: u32 = 0;
        let mut cb_data: u32 = 0;
        let probe = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut val_type,
                ptr::null_mut(),
                &mut cb_data,
            )
        };
        if probe == ERROR_FILE_NOT_FOUND {
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            return Ok(None);
        }
        if probe != ERROR_SUCCESS {
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            return Err(format!("RegQueryValueExW 探测失败 (code={})", probe));
        }

        let word_len = (cb_data as usize).div_ceil(2);
        let mut buf = vec![0u16; word_len.max(1)];
        let mut actual_bytes = cb_data;
        let read_status = unsafe {
            RegQueryValueExW(
                hkey,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut val_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_bytes,
            )
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if read_status != ERROR_SUCCESS {
            return Err(format!("RegQueryValueExW 读取失败 (code={})", read_status));
        }
        let valid_words = (actual_bytes as usize / 2).min(buf.len());
        let trimmed = buf[..valid_words]
            .split(|&ch| ch == 0)
            .next()
            .unwrap_or(&[]);
        Ok(Some(String::from_utf16_lossy(trimmed)))
    }

    pub fn set_native_host_registry_at(
        subkey: &str,
        manifest_path: Option<&Path>,
    ) -> Result<bool, String> {
        let subkey_w = to_wide_nul(subkey);
        let default_name_w = to_wide_nul("");
        if let Some(path) = manifest_path {
            let mut hkey: HKey = ptr::null_mut();
            let status = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey_w.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    ptr::null(),
                    &mut hkey,
                    ptr::null_mut(),
                )
            };
            if status != ERROR_SUCCESS {
                return Err(format!("RegCreateKeyExW 失败 (code={})", status));
            }
            let clean_path = super::strip_windows_verbatim_prefix(path);
            let val_str = clean_path.to_string_lossy();
            let data_w = to_wide_nul(&val_str);
            let byte_len = (data_w.len() * std::mem::size_of::<u16>()) as u32;
            let set_status = unsafe {
                RegSetValueExW(
                    hkey,
                    default_name_w.as_ptr(),
                    0,
                    REG_SZ,
                    data_w.as_ptr().cast::<u8>(),
                    byte_len,
                )
            };
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            if set_status != ERROR_SUCCESS {
                return Err(format!("RegSetValueExW 失败 (code={})", set_status));
            }
            Ok(true)
        } else {
            let status = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, subkey_w.as_ptr()) };
            if status == ERROR_FILE_NOT_FOUND || status == ERROR_SUCCESS {
                Ok(false)
            } else {
                Err(format!("RegDeleteKeyW 失败 (code={})", status))
            }
        }
    }

    pub fn query_native_host_registry_at(subkey: &str) -> Result<Option<String>, String> {
        query_registry_autostart_at(subkey, "")
    }
}

#[cfg(not(windows))]
mod win_reg {
    use std::path::Path;

    pub fn set_registry_autostart_at(
        _subkey: &str,
        _value_name: &str,
        enabled: bool,
        _exe_path: Option<&Path>,
    ) -> Result<bool, String> {
        Ok(enabled)
    }

    pub fn query_registry_autostart_at(
        _subkey: &str,
        _value_name: &str,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }

    pub fn set_native_host_registry_at(
        _subkey: &str,
        manifest_path: Option<&Path>,
    ) -> Result<bool, String> {
        Ok(manifest_path.is_some())
    }

    pub fn query_native_host_registry_at(_subkey: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

pub use win_reg::{
    query_native_host_registry_at, query_registry_autostart_at, set_native_host_registry_at,
    set_registry_autostart_at,
};

/// Cross-platform OS autostart toggle (`HKCU\...\Run` on Windows, LaunchAgent on macOS, XDG `.desktop` on Linux).
pub fn apply_os_autostart(enabled: bool) -> Result<bool, String> {
    if registry_writes_disabled() {
        return Ok(enabled);
    }
    #[cfg(windows)]
    {
        return set_registry_autostart_at(WINDOWS_RUN_SUBKEY, AUTOSTART_VALUE_NAME, enabled, None);
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "Missing HOME environment variable for macOS LaunchAgent".to_string())?;
        let plist = macos_launch_agent_path(&home);
        return set_macos_autostart_at(&plist, enabled, None);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "Missing HOME environment variable for Linux XDG autostart".to_string())?;
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let desktop = linux_autostart_desktop_path(xdg.as_deref(), &home);
        set_linux_autostart_at(&desktop, enabled, None)
    }
}

/// Queries whether OS autostart is currently registered on the running OS.
pub fn is_os_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        return matches!(
            query_registry_autostart_at(WINDOWS_RUN_SUBKEY, AUTOSTART_VALUE_NAME),
            Ok(Some(_))
        );
    }
    #[cfg(target_os = "macos")]
    {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return false;
        };
        return matches!(
            query_macos_autostart_at(&macos_launch_agent_path(&home)),
            Ok(Some(_))
        );
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return false;
        };
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        matches!(
            query_linux_autostart_at(&linux_autostart_desktop_path(xdg.as_deref(), &home)),
            Ok(Some(_))
        )
    }
}

/// 将 RustCatch 开机自启配置写入或移除系统启动项（保留旧函数名兼容调用方）。
pub fn apply_windows_autostart(enabled: bool) -> Result<bool, String> {
    apply_os_autostart(enabled)
}

/// 查询当前系统开机自启是否已开启（保留旧函数名兼容调用方）。
pub fn is_windows_autostart_enabled() -> bool {
    is_os_autostart_enabled()
}

/// Returns the cross-version stable directory where the unpacked browser extension is synced.
/// Override with `RUSHDROP_EXTENSION_SYNC_DIR` for tests or custom portable setups.
pub fn stable_extension_sync_dir() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("RUSHDROP_EXTENSION_SYNC_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(strip_windows_verbatim_prefix(Path::new(trimmed)));
        }
    }
    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
        {
            return Some(strip_windows_verbatim_prefix(
                &local_app_data.join("RushDrop").join("extension"),
            ));
        }
        return std::env::var_os("USERPROFILE")
            .filter(|s| !s.is_empty())
            .map(|p| {
                strip_windows_verbatim_prefix(
                    &PathBuf::from(p)
                        .join("AppData")
                        .join("Local")
                        .join("RushDrop")
                        .join("extension"),
                )
            });
    }
    #[cfg(target_os = "macos")]
    {
        return std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(|h| {
                PathBuf::from(h)
                    .join("Library")
                    .join("Application Support")
                    .join("RushDrop")
                    .join("extension")
            });
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
        {
            return Some(xdg.join("rushdrop").join("extension"));
        }
        std::env::var_os("HOME")
            .filter(|s| !s.is_empty())
            .map(|h| {
                PathBuf::from(h)
                    .join(".local")
                    .join("share")
                    .join("rushdrop")
                    .join("extension")
            })
    }
}

fn collect_relative_files(root: &Path, current: &Path, out: &mut std::collections::BTreeSet<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(current)
        .map_err(|e| format!("Failed to read directory {}: {}", current.display(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read dir entry in {}: {}", current.display(), e))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| format!("Failed to stat {}: {}", path.display(), e))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_relative_files(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("Failed to compute relative path for {}: {}", path.display(), e))?;
            out.insert(rel.to_path_buf());
        }
    }
    Ok(())
}

fn prune_stale_entries(dst_dir: &Path, valid_files: &std::collections::BTreeSet<PathBuf>) -> Result<(), String> {
    let mut existing_files = std::collections::BTreeSet::new();
    if dst_dir.is_dir() {
        collect_relative_files(dst_dir, dst_dir, &mut existing_files)?;
    }
    for rel in existing_files {
        if !valid_files.contains(&rel) {
            let target = dst_dir.join(&rel);
            std::fs::remove_file(&target)
                .map_err(|e| format!("Failed to remove stale extension file {}: {}", target.display(), e))?;
        }
    }
    // Remove empty subdirectories bottom-up.
    let mut dirs = Vec::new();
    fn gather_dirs(current: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let entries = std::fs::read_dir(current)
            .map_err(|e| format!("Failed to read dir {}: {}", current.display(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read entry in {}: {}", current.display(), e))?;
            let path = entry.path();
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                gather_dirs(&path, out)?;
                out.push(path);
            }
        }
        Ok(())
    }
    gather_dirs(dst_dir, &mut dirs)?;
    for dir in dirs {
        if std::fs::read_dir(&dir)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_dir(&dir);
        }
    }
    Ok(())
}

/// Synchronizes an unpacked extension directory to `dst_dir`, writing only changed files
/// and pruning stale files from older versions. Returns the total file count in `dst_dir`.
pub fn sync_extension_directory(src_dir: &Path, dst_dir: &Path) -> Result<usize, String> {
    if !src_dir.join("manifest.json").is_file() {
        return Err(format!(
            "Extension source is missing manifest.json: {}",
            src_dir.display()
        ));
    }
    std::fs::create_dir_all(dst_dir)
        .map_err(|e| format!("Failed to create extension sync dir {}: {}", dst_dir.display(), e))?;
    if let (Ok(src_canon), Ok(dst_canon)) = (std::fs::canonicalize(src_dir), std::fs::canonicalize(dst_dir))
        && src_canon == dst_canon
    {
        return Ok(0);
    }

    let mut src_files = std::collections::BTreeSet::new();
    collect_relative_files(src_dir, src_dir, &mut src_files)?;
    for rel in &src_files {
        let src_path = src_dir.join(rel);
        let dst_path = dst_dir.join(rel);
        if let Some(parent) = dst_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create directory {}: {}", parent.display(), e))?;
        }
        let src_bytes = std::fs::read(&src_path)
            .map_err(|e| format!("Failed to read {}: {}", src_path.display(), e))?;
        let unchanged = std::fs::read(&dst_path)
            .map(|dst_bytes| dst_bytes == src_bytes)
            .unwrap_or(false);
        if !unchanged {
            std::fs::write(&dst_path, &src_bytes)
                .map_err(|e| format!("Failed to write {}: {}", dst_path.display(), e))?;
        }
    }
    prune_stale_entries(dst_dir, &src_files)?;
    Ok(src_files.len())
}
