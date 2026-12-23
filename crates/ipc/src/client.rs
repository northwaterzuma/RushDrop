//! Lightweight pure-`std` loopback TCP control client, persistent keep-alive session,
//! directory discovery helpers, and detached headless daemon spawner.

use crate::{ErrorCode, ErrorDetail, PROTOCOL_VERSION_V1};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const ENDPOINT_FILE_NAME: &str = "control.endpoint.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointInfo {
    pub protocol_version: u16,
    pub addr: String,
    pub token: String,
    pub pid: u32,
    pub data_dir: String,
    pub log_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcRequest {
    pub version: u16,
    pub token: String,
    pub command: String,
    #[serde(default)]
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    pub exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorDetail>,
}

impl IpcResponse {
    pub fn ok(data: serde_json::Value) -> Self {
        Self {
            ok: true,
            exit_code: 0,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(exit_code: i32, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            exit_code,
            data: None,
            error: Some(ErrorDetail {
                code,
                message: message.into(),
                retryable: false,
                retry_after_ms: None,
            }),
        }
    }
}

pub fn endpoint_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ENDPOINT_FILE_NAME)
}

/// Resolves the default data root directory:
/// `RUSHDROP_DATA_DIR` / `RUSTCATCH_DATA_DIR` (if non-empty) -> `<exe_dir>/data` -> `./data`.
pub fn default_data_directory() -> PathBuf {
    for key in ["RUSHDROP_DATA_DIR", "RUSTCATCH_DATA_DIR"] {
        if let Ok(env_dir) = std::env::var(key) {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|parent| parent.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}

/// Resolves the default log root directory:
/// `RUSHDROP_LOG_DIR` / `RUSTCATCH_LOG_DIR` (if non-empty) -> `<exe_dir>/logs` -> `./logs`.
pub fn default_log_directory() -> PathBuf {
    for key in ["RUSHDROP_LOG_DIR", "RUSTCATCH_LOG_DIR"] {
        if let Ok(env_dir) = std::env::var(key) {
            let trimmed = env_dir.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|parent| parent.join("logs")))
        .unwrap_or_else(|| PathBuf::from("logs"))
}

#[derive(Debug, Clone)]
pub enum IpcClientError {
    ServiceUnreachable(String),
    ProtocolError(String),
}

pub struct ControlIpcClient;

impl ControlIpcClient {
    pub fn load_endpoint(data_dir: &Path) -> Option<EndpointInfo> {
        let bytes = fs::read(endpoint_file_path(data_dir)).ok()?;
        serde_json::from_slice::<EndpointInfo>(&bytes).ok()
    }

    pub fn send_request(
        data_dir: &Path,
        command: &str,
        args: serde_json::Value,
        timeout_ms: u64,
    ) -> Result<IpcResponse, IpcClientError> {
        let endpoint = Self::load_endpoint(data_dir).ok_or_else(|| {
            IpcClientError::ServiceUnreachable(format!(
                "No active RushDrop endpoint at {}",
                endpoint_file_path(data_dir).display()
            ))
        })?;
        let addr: SocketAddr = endpoint.addr.parse().map_err(|e| {
            IpcClientError::ServiceUnreachable(format!("Invalid endpoint address: {}", e))
        })?;
        let timeout = Duration::from_millis(timeout_ms.max(200));
        let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| {
            IpcClientError::ServiceUnreachable(format!("Failed to connect to {}: {}", addr, e))
        })?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        let req = IpcRequest {
            version: PROTOCOL_VERSION_V1,
            token: endpoint.token,
            command: command.to_string(),
            args,
        };
        let mut encoded = serde_json::to_string(&req)
            .map_err(|e| IpcClientError::ProtocolError(e.to_string()))?;
        encoded.push('\n');
        stream
            .write_all(encoded.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|e| IpcClientError::ServiceUnreachable(e.to_string()))?;

        let mut resp_line = String::new();
        BufReader::new(stream)
            .read_line(&mut resp_line)
            .map_err(|e| IpcClientError::ProtocolError(format!("Failed to read IPC response: {}", e)))?;
        serde_json::from_str::<IpcResponse>(resp_line.trim())
            .map_err(|e| IpcClientError::ProtocolError(format!("Invalid IPC response JSON: {}", e)))
    }
}

struct CachedConn {
    addr: SocketAddr,
    token: String,
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

/// Persistent keep-alive IPC session for long-lived bridge processes (`rushdrop-mcp`, `rushdrop-nmhost`)
/// and multi-poll wait loops (`rushdrop-cli task wait`). Reuses one `TCP_NODELAY` socket and transparently
/// reconnects if the daemon restarts.
#[derive(Default)]
pub struct ControlIpcSession {
    conn: Option<CachedConn>,
}

impl ControlIpcSession {
    pub fn new() -> Self {
        Self { conn: None }
    }

    pub fn reset(&mut self) {
        self.conn = None;
    }

    fn connect_fresh(&mut self, data_dir: &Path, timeout: Duration) -> Result<(), IpcClientError> {
        let endpoint = ControlIpcClient::load_endpoint(data_dir).ok_or_else(|| {
            IpcClientError::ServiceUnreachable(format!(
                "No active RushDrop endpoint at {}",
                endpoint_file_path(data_dir).display()
            ))
        })?;
        let addr: SocketAddr = endpoint.addr.parse().map_err(|e| {
            IpcClientError::ServiceUnreachable(format!("Invalid endpoint address: {}", e))
        })?;
        let stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| {
            IpcClientError::ServiceUnreachable(format!("Failed to connect to {}: {}", addr, e))
        })?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let writer = stream.try_clone().map_err(|e| {
            IpcClientError::ServiceUnreachable(format!("Failed to clone IPC socket: {}", e))
        })?;
        self.conn = Some(CachedConn {
            addr,
            token: endpoint.token,
            writer,
            reader: BufReader::new(stream),
        });
        Ok(())
    }

    fn try_send_on_cached(
        &mut self,
        command: &str,
        args: &serde_json::Value,
        timeout: Duration,
    ) -> Result<IpcResponse, IpcClientError> {
        let Some(ref mut c) = self.conn else {
            return Err(IpcClientError::ServiceUnreachable("not connected".to_string()));
        };
        let _ = c.writer.set_write_timeout(Some(timeout));
        let _ = c.reader.get_ref().set_read_timeout(Some(timeout));
        let req = IpcRequest {
            version: PROTOCOL_VERSION_V1,
            token: c.token.clone(),
            command: command.to_string(),
            args: args.clone(),
        };
        let mut encoded = serde_json::to_string(&req)
            .map_err(|e| IpcClientError::ProtocolError(e.to_string()))?;
        encoded.push('\n');
        if let Err(e) = c.writer.write_all(encoded.as_bytes()).and_then(|_| c.writer.flush()) {
            return Err(IpcClientError::ServiceUnreachable(e.to_string()));
        }
        let mut resp_line = String::new();
        match c.reader.read_line(&mut resp_line) {
            Ok(0) => Err(IpcClientError::ServiceUnreachable(format!(
                "IPC connection to {} closed by peer",
                c.addr
            ))),
            Ok(_) => serde_json::from_str::<IpcResponse>(resp_line.trim()).map_err(|e| {
                IpcClientError::ProtocolError(format!("Invalid IPC response JSON: {}", e))
            }),
            Err(e) => Err(IpcClientError::ServiceUnreachable(format!(
                "Failed to read IPC response: {}",
                e
            ))),
        }
    }

    pub fn send_request(
        &mut self,
        data_dir: &Path,
        command: &str,
        args: serde_json::Value,
        timeout_ms: u64,
    ) -> Result<IpcResponse, IpcClientError> {
        let timeout = Duration::from_millis(timeout_ms.max(200));
        if self.conn.is_some() {
            match self.try_send_on_cached(command, &args, timeout) {
                Ok(resp) => return Ok(resp),
                Err(IpcClientError::ProtocolError(e)) => {
                    self.conn = None;
                    return Err(IpcClientError::ProtocolError(e));
                }
                Err(IpcClientError::ServiceUnreachable(_)) => {
                    self.conn = None;
                }
            }
        }
        self.connect_fresh(data_dir, timeout)?;
        let res = self.try_send_on_cached(command, &args, timeout);
        if res.is_err() {
            self.conn = None;
        }
        res
    }

    pub fn send_with_autostart(
        &mut self,
        data_dir: &Path,
        log_dir: &Path,
        command: &str,
        args: serde_json::Value,
        timeout_ms: u64,
        allow_autostart: bool,
    ) -> Result<IpcResponse, IpcClientError> {
        match self.send_request(data_dir, command, args.clone(), timeout_ms) {
            Ok(resp) => return Ok(resp),
            Err(IpcClientError::ProtocolError(e)) => {
                return Err(IpcClientError::ProtocolError(e));
            }
            Err(IpcClientError::ServiceUnreachable(e)) => {
                if !allow_autostart {
                    return Err(IpcClientError::ServiceUnreachable(e));
                }
            }
        }

        let daemon_bin = resolve_sibling_daemon_binary();
        spawn_detached_daemon(&daemon_bin, data_dir, log_dir, false).map_err(|e| {
            IpcClientError::ServiceUnreachable(format!(
                "Failed to autostart headless daemon '{}': {}",
                daemon_bin.display(),
                e
            ))
        })?;

        let deadline = Instant::now() + Duration::from_millis(3500);
        while Instant::now() < deadline {
            if ControlIpcClient::load_endpoint(data_dir).is_some()
                && let Ok(resp) = self.send_request(data_dir, command, args.clone(), timeout_ms)
            {
                return Ok(resp);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        Err(IpcClientError::ServiceUnreachable(
            "Timed out waiting for headless daemon IPC endpoint".to_string(),
        ))
    }
}

/// Quotes one argument using standard Windows MSVC `CommandLineToArgvW` escaping rules.
pub fn quote_windows_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            out.push(ch);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn resolve_sibling_daemon_binary() -> PathBuf {
    for key in ["RUSHDROP_DAEMON_BIN", "RUSTCATCH_DAEMON_BIN"] {
        if let Ok(custom) = std::env::var(key) {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    let bin_name = if cfg!(windows) {
        "rushdrop.exe"
    } else {
        "rushdrop"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from(bin_name)
}

#[cfg(windows)]
pub fn spawn_detached_daemon(
    daemon_bin: &Path,
    data_dir: &Path,
    log_dir: &Path,
    gui_mode: bool,
) -> std::io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    type Handle = *mut c_void;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: Handle,
        h_std_output: Handle,
        h_std_error: Handle,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: Handle,
        h_thread: Handle,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateProcessW(
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *const c_void,
            lp_thread_attributes: *const c_void,
            b_inherit_handles: i32,
            dw_creation_flags: u32,
            lp_environment: *const c_void,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let app_wide: Vec<u16> = daemon_bin
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mode_flag = if gui_mode { "" } else { " --headless" };
    let cmdline = format!(
        "{}{} --data-dir {} --log-dir {}",
        quote_windows_arg(&daemon_bin.to_string_lossy()),
        mode_flag,
        quote_windows_arg(&data_dir.to_string_lossy()),
        quote_windows_arg(&log_dir.to_string_lossy()),
    );
    let mut cmd_wide: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();

    let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<StartupInfoW>() as u32;
    let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };

    let flags = if gui_mode {
        CREATE_NEW_PROCESS_GROUP
    } else {
        CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    };

    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            flags,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        let _ = CloseHandle(pi.h_thread);
        let _ = CloseHandle(pi.h_process);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn spawn_detached_daemon(
    daemon_bin: &Path,
    data_dir: &Path,
    log_dir: &Path,
    gui_mode: bool,
) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(daemon_bin);
    if !gui_mode {
        cmd.arg("--headless");
    }
    cmd.arg("--data-dir")
        .arg(data_dir)
        .arg("--log-dir")
        .arg(log_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}
