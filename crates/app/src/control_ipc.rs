//! Local single-core JSON-RPC control plane over loopback TCP with per-instance HMAC/token
//! discovery file (`<data_dir>/control.endpoint.json`), bounded 256 KiB frames, and constant-time auth.

pub use mdm_ipc::client::{
    ControlIpcClient, ControlIpcSession, ENDPOINT_FILE_NAME, EndpointInfo, IpcClientError,
    IpcRequest, IpcResponse, endpoint_file_path,
};

use mdm_ipc::{ErrorCode, MAX_FRAME_BYTES, PROTOCOL_VERSION_V1, validate_raw_frame};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use uuid::Uuid;

pub struct PendingIpcCall {
    pub request: IpcRequest,
    pub reply_tx: Sender<IpcResponse>,
}

fn generate_secret_token() -> String {
    let mut hasher = Sha256::new();
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hex::encode(hasher.finalize())
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_endpoint_file(path: &Path, info: &EndpointInfo) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(info)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
    fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct FastReadSnapshot {
    pub pid: u32,
    pub task_count: usize,
    pub active_tasks: usize,
    pub queue_running: bool,
    pub has_gui_frontend: bool,
}

pub struct ControlIpcServer {
    endpoint_path: PathBuf,
    token: String,
    pid: u32,
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    fast_read: Arc<RwLock<Option<FastReadSnapshot>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ControlIpcServer {
    pub fn start(
        data_dir: &Path,
        log_dir: &Path,
        on_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> std::io::Result<(Self, Receiver<PendingIpcCall>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;

        let token = generate_secret_token();
        let pid = std::process::id();
        let endpoint_path = endpoint_file_path(data_dir);
        let info = EndpointInfo {
            protocol_version: PROTOCOL_VERSION_V1,
            addr: addr.to_string(),
            token: token.clone(),
            pid,
            data_dir: data_dir.to_string_lossy().to_string(),
            log_dir: log_dir.to_string_lossy().to_string(),
        };
        write_endpoint_file(&endpoint_path, &info)?;

        let (call_tx, call_rx) = mpsc::channel::<PendingIpcCall>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let fast_read = Arc::new(RwLock::new(None));

        let srv_shutdown = Arc::clone(&shutdown);
        let srv_fast = Arc::clone(&fast_read);
        let srv_token = token.clone();
        let accept_thread = thread::spawn(move || {
            while !srv_shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if srv_shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        let _ = stream.set_nodelay(true);
                        let tx = call_tx.clone();
                        let tok = srv_token.clone();
                        let wake = on_wake.clone();
                        let fast = Arc::clone(&srv_fast);
                        thread::spawn(move || {
                            handle_connection(stream, &tok, &tx, wake, &fast);
                        });
                    }
                    Err(_) => {
                        if srv_shutdown.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
            }
        });

        Ok((
            Self {
                endpoint_path,
                token,
                pid,
                addr,
                shutdown,
                fast_read,
                accept_thread: Some(accept_thread),
            },
            call_rx,
        ))
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn update_fast_snapshot(&self, snap: FastReadSnapshot) {
        if let Ok(mut guard) = self.fast_read.write() {
            *guard = Some(snap);
        }
    }
}

impl Drop for ControlIpcServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Ok(bytes) = fs::read(&self.endpoint_path)
            && let Ok(info) = serde_json::from_slice::<EndpointInfo>(&bytes)
            && info.pid == self.pid
            && info.token == self.token
        {
            let _ = fs::remove_file(&self.endpoint_path);
        }
    }
}

fn handle_connection(
    stream: TcpStream,
    expected_token: &str,
    call_tx: &Sender<PendingIpcCall>,
    on_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    fast_read: &RwLock<Option<FastReadSnapshot>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let mut writer = write_half;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    loop {
        line.clear();
        let read_res = (&mut reader)
            .take((MAX_FRAME_BYTES + 2) as u64)
            .read_line(&mut line);
        match read_res {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                if line.is_empty() {
                    break;
                }
                let err_resp = IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    format!("Failed to read IPC frame: {}", e),
                );
                if let Ok(mut json) = serde_json::to_string(&err_resp) {
                    json.push('\n');
                    let _ = writer.write_all(json.as_bytes());
                    let _ = writer.flush();
                }
                break;
            }
        }
        let resp = match dispatch_frame_line(&line, expected_token, call_tx, on_wake.clone(), fast_read) {
            Ok(r) => r,
            Err(r) => r,
        };
        if let Ok(mut json) = serde_json::to_string(&resp) {
            json.push('\n');
            if writer.write_all(json.as_bytes()).is_err() || writer.flush().is_err() {
                break;
            }
        } else {
            break;
        }
    }
}

fn dispatch_frame_line(
    line: &str,
    expected_token: &str,
    call_tx: &Sender<PendingIpcCall>,
    on_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    fast_read: &RwLock<Option<FastReadSnapshot>>,
) -> Result<IpcResponse, IpcResponse> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(IpcResponse::err(2, ErrorCode::InvalidRequest, "Empty IPC request"));
    }

    validate_raw_frame(trimmed.as_bytes()).map_err(|e| IpcResponse::err(2, e.code, e.message))?;

    let req: IpcRequest = serde_json::from_str(trimmed).map_err(|e| {
        IpcResponse::err(2, ErrorCode::InvalidRequest, format!("Invalid IpcRequest JSON: {}", e))
    })?;

    if req.version != PROTOCOL_VERSION_V1 {
        return Err(IpcResponse::err(
            2,
            ErrorCode::UnsupportedVersion,
            format!("Unsupported IPC protocol version {}", req.version),
        ));
    }
    if !constant_time_eq(&req.token, expected_token) {
        return Err(IpcResponse::err(
            4,
            ErrorCode::PermissionDenied,
            "Invalid IPC control token",
        ));
    }

    if req.command == "daemon.status"
        && let Ok(guard) = fast_read.read()
        && let Some(ref snap) = *guard
    {
        return Ok(IpcResponse::ok(serde_json::json!({
            "pid": snap.pid,
            "task_count": snap.task_count,
            "active_tasks": snap.active_tasks,
            "queue_running": snap.queue_running,
            "has_gui_frontend": snap.has_gui_frontend,
        })));
    }

    let (reply_tx, reply_rx) = mpsc::channel();
    call_tx
        .send(PendingIpcCall {
            request: req,
            reply_tx,
        })
        .map_err(|_| IpcResponse::err(3, ErrorCode::InternalError, "Core service channel closed"))?;
    if let Some(wake) = on_wake {
        wake();
    }

    reply_rx
        .recv_timeout(Duration::from_secs(30))
        .map_err(|_| IpcResponse::err(10, ErrorCode::InternalError, "Core service request timed out"))
}
