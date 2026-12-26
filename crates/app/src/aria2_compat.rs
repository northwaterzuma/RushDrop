//! Default-OFF, secret-authenticated `aria2` JSON-RPC 2.0 compatibility server.
//!
//! Security boundaries:
//! 1. Desktop mode binds strictly to `127.0.0.1:<port>`. Only `--nas` with explicit
//!    `RUSHDROP_ARIA2_RPC_BIND` may bind another interface.
//! 2. `Host` header validation defends against DNS rebinding in desktop mode.
//! 3. `Origin` allowlist strictly matches configured exact origins (never `*` or `"null"`).
//!    Unlisted origins receive HTTP 403 without any `Access-Control-Allow-*` headers.
//! 4. Constant-time `token:<secret>` verification is enforced on every method except
//!    `system.listMethods`, including every sub-call inside `system.multicall` (max 64 items).
//! 5. Caller scope never includes `DeleteFiles`: `aria2.remove` / `removeDownloadResult` /
//!    `purgeDownloadResult` only remove records and never delete downloaded files.

use crate::model::TaskRecord;
use crate::runner::{DownloadEngineMode, StartRequest, select_download_engine};
use crate::ui::{RustCatchDesktopApp, now_epoch_ms};
use mdm_ipc::{
    CallerOriginKind, CallerScope, CapabilityScope, CollisionPolicy, ControlOp, DirectoryPolicy,
    OutputPolicy, Replayability, SourceSpec, TaskState, sanitize_file_name,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use url::Url;
use uuid::Uuid;

pub const DEFAULT_ARIA2_RPC_PORT: u16 = 6800;
pub const MAX_ARIA2_BODY_BYTES: usize = 262_144;
pub const MAX_MULTICALL_ITEMS: usize = 64;

const ARIA2_METHODS: &[&str] = &[
    "aria2.addUri",
    "aria2.tellStatus",
    "aria2.tellActive",
    "aria2.tellWaiting",
    "aria2.tellStopped",
    "aria2.pause",
    "aria2.forcePause",
    "aria2.pauseAll",
    "aria2.unpause",
    "aria2.unpauseAll",
    "aria2.remove",
    "aria2.forceRemove",
    "aria2.removeDownloadResult",
    "aria2.purgeDownloadResult",
    "aria2.getGlobalStat",
    "aria2.getVersion",
    "aria2.getGlobalOption",
    "aria2.changeGlobalOption",
    "system.multicall",
    "system.listMethods",
];

pub struct PendingAria2Call {
    pub method: String,
    pub params: Vec<Value>,
    pub reply: Sender<Result<Value, (i32, String)>>,
}

pub struct Aria2RpcServer {
    port: u16,
    bind_host: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Aria2RpcServer {
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn bind_host(&self) -> &str {
        &self.bind_host
    }

    pub fn start(
        bind_host: &str,
        port: u16,
        secret: String,
        allowed_origins: Vec<String>,
        nas_mode: bool,
        wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<(Self, Receiver<PendingAria2Call>), String> {
        if secret.trim().len() < 16 {
            return Err("aria2 RPC secret must be at least 16 characters".to_string());
        }
        let effective_host = if nas_mode {
            bind_host.trim().to_string()
        } else {
            "127.0.0.1".to_string()
        };
        let sanitized_origins: Vec<String> = allowed_origins
            .into_iter()
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty() && o != "*" && !o.eq_ignore_ascii_case("null"))
            .collect();

        let listener = TcpListener::bind(format!("{}:{}", effective_host, port))
            .map_err(|e| format!("Failed to bind aria2 RPC on {}:{}: {}", effective_host, port, e))?;
        let bound_port = listener
            .local_addr()
            .map_err(|e| format!("Failed to read aria2 RPC local_addr: {}", e))?
            .port();

        let (tx, rx) = mpsc::channel::<PendingAria2Call>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let secret_arc = Arc::new(Mutex::new(secret.trim().to_string()));
        let origins_arc = Arc::new(sanitized_origins);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let _ = stream.set_nodelay(true);
                        let tx_c = tx.clone();
                        let sec_c = Arc::clone(&secret_arc);
                        let orig_c = Arc::clone(&origins_arc);
                        let wake_c = wake_cb.clone();
                        thread::spawn(move || {
                            handle_aria2_connection(
                                stream,
                                bound_port,
                                nas_mode,
                                &sec_c,
                                &orig_c,
                                &tx_c,
                                wake_c.as_deref(),
                            );
                        });
                    }
                    Err(_) => {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
            }
        });

        Ok((
            Self {
                port: bound_port,
                bind_host: effective_host,
                stop,
                handle: Some(handle),
            },
            rx,
        ))
    }
}

impl Drop for Aria2RpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let wake_host = match self.bind_host.as_str() {
            "0.0.0.0" | "" => "127.0.0.1",
            "::" | "[::]" => "[::1]",
            other => other,
        };
        if let Ok(addr) = format!("{}:{}", wake_host, self.port).parse() {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(50));
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub fn derive_aria2_gid(task_id: &str) -> String {
    let digest = Sha256::digest(task_id.as_bytes());
    hex::encode(&digest[..8])
}

pub fn ensure_aria2_gid(task: &mut TaskRecord) -> String {
    if let Some(ref gid) = task.aria2_gid
        && gid.len() == 16
        && gid.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return gid.clone();
    }
    let gid = derive_aria2_gid(&task.task_id);
    task.aria2_gid = Some(gid.clone());
    gid
}

fn ct_eq_secret(expected: &str, provided: &str) -> bool {
    let a = Sha256::digest(expected.as_bytes());
    let b = Sha256::digest(provided.as_bytes());
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0 && expected.len() == provided.len()
}

fn verify_rpc_token(expected_secret: &str, params: &[Value]) -> bool {
    let Some(first) = params.first().and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(provided) = first.strip_prefix("token:") else {
        return false;
    };
    ct_eq_secret(expected_secret, provided)
}

fn is_allowed_desktop_host(host_hdr: &str, port: u16) -> bool {
    let h = host_hdr.trim().to_ascii_lowercase();
    let allowed = [
        format!("127.0.0.1:{}", port),
        format!("localhost:{}", port),
        format!("[::1]:{}", port),
        "127.0.0.1".to_string(),
        "localhost".to_string(),
        "[::1]".to_string(),
    ];
    allowed.iter().any(|a| h == *a)
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, BTreeMap<String, String>, Vec<u8>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 16_384 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_len > MAX_ARIA2_BODY_BYTES {
        return None;
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
        if body.len() > MAX_ARIA2_BODY_BYTES {
            return None;
        }
    }
    body.truncate(content_len);
    Some((method, path, headers, body))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    cors_origin: Option<&str>,
    content_type: &str,
    body: &[u8],
) {
    let mut hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n",
        status,
        content_type,
        body.len()
    );
    if let Some(origin) = cors_origin {
        hdr.push_str(&format!(
            "Access-Control-Allow-Origin: {}\r\nVary: Origin\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\n",
            origin
        ));
    }
    hdr.push_str("\r\n");
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn handle_aria2_connection(
    mut stream: TcpStream,
    port: u16,
    nas_mode: bool,
    secret_arc: &Arc<Mutex<String>>,
    allowed_origins: &[String],
    tx: &Sender<PendingAria2Call>,
    wake_cb: Option<&(dyn Fn() + Send + Sync)>,
) {
    let Some((method, path, headers, body)) = read_http_request(&mut stream) else {
        write_http_response(
            &mut stream,
            "400 Bad Request",
            None,
            "text/plain",
            b"Bad Request or payload exceeds 256 KiB",
        );
        return;
    };

    // Gate 2: Host header DNS rebinding check (desktop mode).
    if !nas_mode {
        let host_hdr = headers.get("host").map(String::as_str).unwrap_or("");
        if !is_allowed_desktop_host(host_hdr, port) {
            write_http_response(
                &mut stream,
                "403 Forbidden",
                None,
                "text/plain",
                b"Forbidden Host",
            );
            return;
        }
    }

    // Gate 3: Strict Origin allowlist (never `*`, never `"null"`).
    let cors_origin = if let Some(origin) = headers.get("origin") {
        let trimmed = origin.trim();
        if trimmed == "*"
            || trimmed.eq_ignore_ascii_case("null")
            || !allowed_origins.iter().any(|o| o == trimmed)
        {
            write_http_response(
                &mut stream,
                "403 Forbidden",
                None,
                "text/plain",
                b"Origin not allowed",
            );
            return;
        }
        Some(trimmed.to_string())
    } else {
        None
    };

    if path.split('?').next() != Some("/jsonrpc") {
        write_http_response(
            &mut stream,
            "404 Not Found",
            cors_origin.as_deref(),
            "text/plain",
            b"Not Found",
        );
        return;
    }

    if method.eq_ignore_ascii_case("OPTIONS") {
        write_http_response(&mut stream, "204 No Content", cors_origin.as_deref(), "text/plain", b"");
        return;
    }
    if !method.eq_ignore_ascii_case("POST") {
        write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            cors_origin.as_deref(),
            "text/plain",
            b"Method Not Allowed",
        );
        return;
    }

    let Ok(parsed): Result<Value, _> = serde_json::from_slice(&body) else {
        let err = json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32700, "message": "Parse error" }
        });
        write_http_response(
            &mut stream,
            "200 OK",
            cors_origin.as_deref(),
            "application/json",
            &serde_json::to_vec(&err).unwrap_or_default(),
        );
        return;
    };

    let secret = secret_arc.lock().unwrap().clone();
    let response_json = if let Some(arr) = parsed.as_array() {
        if arr.len() > MAX_MULTICALL_ITEMS {
            json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": 1, "message": "Batch exceeds 64 requests" }
            })
        } else {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(dispatch_single_rpc(item, &secret, tx, wake_cb));
            }
            Value::Array(out)
        }
    } else {
        dispatch_single_rpc(&parsed, &secret, tx, wake_cb)
    };

    write_http_response(
        &mut stream,
        "200 OK",
        cors_origin.as_deref(),
        "application/json",
        &serde_json::to_vec(&response_json).unwrap_or_default(),
    );
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn jsonrpc_err(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn invoke_app_method(
    method: &str,
    params: &[Value],
    secret: &str,
    tx: &Sender<PendingAria2Call>,
    wake_cb: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<Value, (i32, String)> {
    if method == "system.listMethods" {
        return Ok(json!(ARIA2_METHODS));
    }
    // Gate 4: Every non-listMethods call (including inside multicall) requires constant-time token:<secret>.
    if !verify_rpc_token(secret, params) {
        return Err((1, "Unauthorized".to_string()));
    }
    let (rtx, rrx) = mpsc::channel();
    tx.send(PendingAria2Call {
        method: method.to_string(),
        params: params[1..].to_vec(), // strip verified token
        reply: rtx,
    })
    .map_err(|_| (1, "Core service unavailable".to_string()))?;
    if let Some(cb) = wake_cb {
        cb();
    }
    rrx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| (1, "Core service timed out".to_string()))?
}

fn dispatch_single_rpc(
    req: &Value,
    secret: &str,
    tx: &Sender<PendingAria2Call>,
    wake_cb: Option<&(dyn Fn() + Send + Sync)>,
) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = req.get("method").and_then(|v| v.as_str()) else {
        return jsonrpc_err(id, -32600, "Invalid Request");
    };
    let params = req
        .get("params")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    if method == "system.multicall" {
        let Some(calls) = params.first().and_then(|v| v.as_array()) else {
            return jsonrpc_err(id, -32602, "system.multicall expects array parameter");
        };
        if calls.len() > MAX_MULTICALL_ITEMS {
            return jsonrpc_err(id, 1, "system.multicall exceeds 64 sub-calls");
        }
        let mut results = Vec::with_capacity(calls.len());
        for entry in calls {
            let Some(sub_method) = entry.get("methodName").and_then(|v| v.as_str()) else {
                results.push(json!({ "code": -32600, "message": "Missing methodName" }));
                continue;
            };
            let sub_params = entry
                .get("params")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            match invoke_app_method(sub_method, &sub_params, secret, tx, wake_cb) {
                Ok(val) => results.push(json!([val])),
                Err((code, message)) => {
                    results.push(json!({ "code": code, "message": message }));
                }
            }
        }
        return jsonrpc_ok(id, Value::Array(results));
    }

    match invoke_app_method(method, &params, secret, tx, wake_cb) {
        Ok(val) => jsonrpc_ok(id, val),
        Err((code, message)) => jsonrpc_err(id, code, message),
    }
}

fn aria2_caller() -> CallerScope {
    CallerScope {
        os_user: "aria2-rpc-user".to_string(),
        origin_kind: CallerOriginKind::LocalCli,
        instance_id: "aria2-rpc".to_string(),
        profile_id: "default".to_string(),
        // Strictly capped: NEVER grant DeleteFiles!
        capabilities: vec![
            CapabilityScope::Read,
            CapabilityScope::Add,
            CapabilityScope::Control,
            CapabilityScope::ManageLimits,
        ],
    }
}

fn aria2_state_str(state: TaskState) -> &'static str {
    match state {
        TaskState::Running | TaskState::Resolving | TaskState::Finishing => "active",
        TaskState::Queued | TaskState::HandoffPending | TaskState::AwaitingUser => "waiting",
        TaskState::Paused | TaskState::Pausing => "paused",
        TaskState::Completed => "complete",
        TaskState::Failed => "error",
        TaskState::Cancelled | TaskState::Cancelling => "removed",
    }
}

fn parse_size_limit(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() || s == "0" {
        return Ok(0);
    }
    if let Some(num) = s.strip_suffix('M') {
        let v = num.trim().parse::<u64>().map_err(|_| "Invalid M speed limit")?;
        return Ok(v.saturating_mul(1024 * 1024));
    }
    if let Some(num) = s.strip_suffix('K') {
        let v = num.trim().parse::<u64>().map_err(|_| "Invalid K speed limit")?;
        return Ok(v.saturating_mul(1024));
    }
    s.parse::<u64>()
        .map_err(|_| "Invalid byte speed limit".to_string())
}

fn validate_aria2_dir(requested: &str, allowed_root: &Path) -> Result<PathBuf, (i32, String)> {
    let trimmed = requested.trim();
    let cand = PathBuf::from(trimmed);
    if cand
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err((1, "Directory outside allowed download root".to_string()));
    }
    let resolved = if cand.is_absolute() {
        cand
    } else {
        allowed_root.join(cand)
    };
    let root_canon = std::fs::canonicalize(allowed_root).unwrap_or_else(|_| allowed_root.to_path_buf());
    let resolved_canon = if resolved.exists() {
        std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone())
    } else {
        // Walk up to deepest existing ancestor to normalize symlinks cleanly.
        let mut cur = resolved.as_path();
        let mut tail = Vec::new();
        while !cur.exists() {
            if let Some(name) = cur.file_name() {
                tail.push(name.to_os_string());
            } else {
                break;
            }
            match cur.parent() {
                Some(p) => cur = p,
                None => break,
            }
        }
        let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
        for part in tail.into_iter().rev() {
            base.push(part);
        }
        base
    };
    if !resolved_canon.starts_with(&root_canon) {
        return Err((1, "Directory outside allowed download root".to_string()));
    }
    Ok(resolved_canon)
}

fn is_allowed_aria2_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    if cfg!(feature = "bittorrent") && trimmed.starts_with("magnet:?") {
        return true;
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps") {
        return false;
    }
    if let Some(host) = parsed.host_str()
        && let Ok(ip) = host.parse::<IpAddr>()
        && match ip {
            IpAddr::V4(v4) => v4.is_link_local(), // block 169.254.* cloud metadata
            IpAddr::V6(_) => false,
        }
    {
        return false;
    }
    true
}

fn task_to_aria2_status(task: &TaskRecord, default_dir: &str, keys: Option<&[String]>) -> Value {
    let gid = task
        .aria2_gid
        .clone()
        .unwrap_or_else(|| derive_aria2_gid(&task.task_id));
    let dir = task
        .output
        .directory_ref
        .clone()
        .unwrap_or_else(|| default_dir.to_string());
    let file_path = Path::new(&dir)
        .join(&task.output.file_name_hint)
        .to_string_lossy()
        .to_string();
    let total = task.total_bytes.unwrap_or(task.bytes_received);
    let mut map = Map::new();
    map.insert("gid".to_string(), json!(gid));
    map.insert("status".to_string(), json!(aria2_state_str(task.state)));
    map.insert("totalLength".to_string(), json!(total.to_string()));
    map.insert(
        "completedLength".to_string(),
        json!(task.bytes_received.to_string()),
    );
    map.insert("uploadLength".to_string(), json!("0"));
    map.insert(
        "downloadSpeed".to_string(),
        json!(task.speed_bps.to_string()),
    );
    map.insert("uploadSpeed".to_string(), json!("0"));
    map.insert(
        "connections".to_string(),
        json!(if task.state == TaskState::Running { "1" } else { "0" }),
    );
    map.insert("dir".to_string(), json!(dir));
    map.insert(
        "files".to_string(),
        json!([{
            "index": "1",
            "path": file_path,
            "length": total.to_string(),
            "completedLength": task.bytes_received.to_string(),
            "selected": "true",
            "uris": [{ "uri": task.source_display, "status": "used" }]
        }]),
    );
    map.insert(
        "errorCode".to_string(),
        json!(if task.state == TaskState::Failed { "1" } else { "0" }),
    );
    map.insert(
        "errorMessage".to_string(),
        json!(task.reason.clone().unwrap_or_default()),
    );

    if let Some(filter_keys) = keys
        && !filter_keys.is_empty()
    {
        let mut filtered = Map::new();
        for k in filter_keys {
            if let Some(v) = map.get(k) {
                filtered.insert(k.clone(), v.clone());
            }
        }
        Value::Object(filtered)
    } else {
        Value::Object(map)
    }
}

fn parse_keys_param(val: Option<&Value>) -> Option<Vec<String>> {
    val.and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect()
    })
}

fn infer_aria2_filename(raw_uri: &str) -> String {
    Url::parse(raw_uri)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|segs| segs.last())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "download.bin".to_string())
}

fn find_task_id_by_gid(app: &RustCatchDesktopApp, gid: &str) -> Option<String> {
    app.coordinator
        .tasks
        .values()
        .find(|t| {
            t.aria2_gid.as_deref() == Some(gid) || derive_aria2_gid(&t.task_id) == gid
        })
        .map(|t| t.task_id.clone())
}

impl RustCatchDesktopApp {
    pub fn handle_aria2_rpc_call(
        &mut self,
        method: &str,
        params: &[Value],
    ) -> Result<Value, (i32, String)> {
        let default_dir = self.effective_download_dir();
        match method {
            "aria2.getVersion" => Ok(json!({
                "version": "1.37.0",
                "enabledFeatures": ["Async DNS", "HTTPS", "Message Digest"]
            })),
            "aria2.getGlobalStat" => {
                let mut speed = 0u64;
                let mut active = 0usize;
                let mut waiting = 0usize;
                let mut stopped = 0usize;
                for t in self.coordinator.tasks.values() {
                    match aria2_state_str(t.state) {
                        "active" => {
                            active += 1;
                            speed = speed.saturating_add(t.speed_bps);
                        }
                        "waiting" => waiting += 1,
                        _ => stopped += 1,
                    }
                }
                Ok(json!({
                    "downloadSpeed": speed.to_string(),
                    "uploadSpeed": "0",
                    "numActive": active.to_string(),
                    "numWaiting": waiting.to_string(),
                    "numStopped": stopped.to_string(),
                    "numStoppedTotal": stopped.to_string(),
                }))
            }
            "aria2.getGlobalOption" => Ok(json!({
                "max-overall-download-limit": self.worker.global_rate_limit().to_string(),
                "max-concurrent-downloads": "3",
                "dir": default_dir,
            })),
            "aria2.changeGlobalOption" => {
                let Some(opts) = params.first().and_then(|v| v.as_object()) else {
                    return Err((-32602, "Expected options object".to_string()));
                };
                if let Some(lim_str) = opts.get("max-overall-download-limit").and_then(|v| v.as_str()) {
                    let bps = parse_size_limit(lim_str).map_err(|e| (1, e))?;
                    self.worker.set_global_rate_limit(bps);
                    self.persist_state();
                }
                Ok(json!("OK"))
            }
            "aria2.tellStatus" => {
                let gid = params.first().and_then(|v| v.as_str()).unwrap_or("");
                let keys = parse_keys_param(params.get(1));
                let Some(tid) = find_task_id_by_gid(self, gid) else {
                    return Err((1, format!("GID {} is not found", gid)));
                };
                let task = self.coordinator.tasks.get(&tid).unwrap();
                Ok(task_to_aria2_status(task, &default_dir, keys.as_deref()))
            }
            "aria2.tellActive" => {
                let keys = parse_keys_param(params.first());
                let items: Vec<Value> = self
                    .coordinator
                    .tasks
                    .values()
                    .filter(|t| aria2_state_str(t.state) == "active")
                    .map(|t| task_to_aria2_status(t, &default_dir, keys.as_deref()))
                    .collect();
                Ok(Value::Array(items))
            }
            "aria2.tellWaiting" => {
                let offset = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                let num = params.get(1).and_then(|v| v.as_i64()).unwrap_or(50).clamp(0, 1000) as usize;
                let keys = parse_keys_param(params.get(2));
                let items: Vec<Value> = self
                    .coordinator
                    .tasks
                    .values()
                    .filter(|t| matches!(aria2_state_str(t.state), "waiting" | "paused"))
                    .skip(offset)
                    .take(num)
                    .map(|t| task_to_aria2_status(t, &default_dir, keys.as_deref()))
                    .collect();
                Ok(Value::Array(items))
            }
            "aria2.tellStopped" => {
                let offset = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                let num = params.get(1).and_then(|v| v.as_i64()).unwrap_or(50).clamp(0, 1000) as usize;
                let keys = parse_keys_param(params.get(2));
                let items: Vec<Value> = self
                    .coordinator
                    .tasks
                    .values()
                    .filter(|t| matches!(aria2_state_str(t.state), "complete" | "error" | "removed"))
                    .skip(offset)
                    .take(num)
                    .map(|t| task_to_aria2_status(t, &default_dir, keys.as_deref()))
                    .collect();
                Ok(Value::Array(items))
            }
            "aria2.addUri" => {
                let uris = params
                    .first()
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| (-32602, "Missing uris array".to_string()))?;
                let raw_uri = uris
                    .first()
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (-32602, "Empty URI".to_string()))?;
                if !is_allowed_aria2_uri(raw_uri) {
                    return Err((1, format!("Unsupported or blocked URI scheme: {}", raw_uri)));
                }
                let opts = params.get(1).and_then(|v| v.as_object());
                let out_name = opts
                    .and_then(|o| o.get("out"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.rsplit(['/', '\\']).next().unwrap_or(s).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| infer_aria2_filename(raw_uri));
                let clean_name = sanitize_file_name(&out_name).map_err(|e| (1, e.message))?;
                let target_dir = if let Some(req_dir) = opts.and_then(|o| o.get("dir")).and_then(|v| v.as_str()) {
                    validate_aria2_dir(req_dir, Path::new(&default_dir))?
                        .to_string_lossy()
                        .to_string()
                } else {
                    default_dir.clone()
                };
                let mut referer = opts
                    .and_then(|o| o.get("referer"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if referer.is_none()
                    && let Some(hval) = opts.and_then(|o| o.get("header"))
                {
                    let lines: Vec<&str> = match hval {
                        Value::String(s) => vec![s.as_str()],
                        Value::Array(arr) => arr.iter().filter_map(|x| x.as_str()).collect(),
                        _ => Vec::new(),
                    };
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("referer")
                        {
                            referer = Some(v.trim().to_string());
                        }
                    }
                }
                let max_conns = opts
                    .and_then(|o| o.get("split").or_else(|| o.get("max-connection-per-server")))
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                    })
                    .map(|n| (n as u8).clamp(1, 32))
                    .unwrap_or_else(|| self.default_max_connections.clamp(1, 32));

                let routed = select_download_engine(raw_uri, None, DownloadEngineMode::Auto);
                let source = if matches!(routed, "native_http" | "native_ftp") {
                    SourceSpec::DirectHttp {
                        url: raw_uri.to_string(),
                        page_url: None,
                        method: "GET".to_string(),
                        replayability: Replayability::KnownReplayable,
                        replayability_evidence_ref: Some("aria2_rpc".to_string()),
                    }
                } else {
                    SourceSpec::PageUrl {
                        url: raw_uri.to_string(),
                        page_url: Some(raw_uri.to_string()),
                        platform_media_id: None,
                    }
                };
                let output = OutputPolicy {
                    directory_policy: DirectoryPolicy::UserSelected,
                    file_name_hint: clean_name,
                    directory_ref: Some(target_dir),
                    queue_id: Some("main".to_string()),
                    collision: CollisionPolicy::Rename,
                };
                let caller = aria2_caller();
                let req_id = format!("aria2-add-{}", Uuid::new_v4());
                let resp = self.coordinator.add_task(
                    &caller,
                    &req_id,
                    &req_id,
                    &source,
                    output,
                    None,
                    format!("{}-profile", self.network_mode),
                    None,
                );
                if let Some(err) = resp.error {
                    return Err((1, err.message));
                }
                let task_id = resp.task_id.ok_or_else(|| (1, "Missing task_id".to_string()))?;
                let gid = {
                    let task = self.coordinator.tasks.get_mut(&task_id).unwrap();
                    task.referer = referer;
                    ensure_aria2_gid(task)
                };
                let rev = self.coordinator.tasks.get(&task_id).unwrap().revision;
                let ctrl = self.coordinator.control_task(
                    &caller,
                    &format!("aria2-start-{}", Uuid::new_v4()),
                    &task_id,
                    rev,
                    ControlOp::Resume,
                    now_epoch_ms(),
                );
                if let Some(err) = ctrl.error {
                    return Err((1, err.message));
                }
                if let Some(task) = self.coordinator.tasks.get(&task_id)
                    && let Some(attempt_id) = task.attempt_id.clone()
                {
                    self.worker.start(StartRequest {
                        task_id: task.task_id.clone(),
                        attempt_id,
                        page_url: task.worker_source_url.clone(),
                        file_name_hint: task.output.file_name_hint.clone(),
                        output_dir: task.output.directory_ref.clone(),
                        media_intent: task.media_intent.clone(),
                        engine_mode: DownloadEngineMode::Auto,
                        max_connections: max_conns,
                        network_mode: self.network_mode.clone(),
                        proxy_url: self.proxy_url.clone(),
                        ytdlp_cookies_file: self.ytdlp_cookies_file.clone(),
                        ytdlp_cookies_from_browser: self.ytdlp_cookies_from_browser.clone(),
                        referer: task.referer.clone(),
                        audio_url: task.audio_url.clone(),
                        hf_source: task.hf_source.clone(),
                        hf_sub_files: task.hf_sub_files.clone(),
                        hf_token: None,
                    });
                }
                self.queue_running = true;
                self.persist_task_upsert(&task_id);
                Ok(json!(gid))
            }
            "aria2.pause" | "aria2.forcePause" => {
                let gid = params.first().and_then(|v| v.as_str()).unwrap_or("");
                let Some(tid) = find_task_id_by_gid(self, gid) else {
                    return Err((1, format!("GID {} is not found", gid)));
                };
                self.aria2_control_task(&tid, ControlOp::Pause);
                Ok(json!(gid))
            }
            "aria2.pauseAll" => {
                let ids: Vec<String> = self
                    .coordinator
                    .tasks
                    .values()
                    .filter(|t| aria2_state_str(t.state) == "active")
                    .map(|t| t.task_id.clone())
                    .collect();
                for tid in ids {
                    self.aria2_control_task(&tid, ControlOp::Pause);
                }
                Ok(json!("OK"))
            }
            "aria2.unpause" => {
                let gid = params.first().and_then(|v| v.as_str()).unwrap_or("");
                let Some(tid) = find_task_id_by_gid(self, gid) else {
                    return Err((1, format!("GID {} is not found", gid)));
                };
                let state = self.coordinator.tasks.get(&tid).unwrap().state;
                if state == TaskState::Failed {
                    self.aria2_control_task(&tid, ControlOp::Retry);
                } else {
                    self.aria2_control_task(&tid, ControlOp::Resume);
                }
                Ok(json!(gid))
            }
            "aria2.unpauseAll" => {
                let ids: Vec<String> = self
                    .coordinator
                    .tasks
                    .values()
                    .filter(|t| matches!(t.state, TaskState::Paused | TaskState::Queued))
                    .map(|t| t.task_id.clone())
                    .collect();
                for tid in ids {
                    self.aria2_control_task(&tid, ControlOp::Resume);
                }
                Ok(json!("OK"))
            }
            "aria2.remove" | "aria2.forceRemove" | "aria2.removeDownloadResult" => {
                let gid = params.first().and_then(|v| v.as_str()).unwrap_or("");
                let Some(tid) = find_task_id_by_gid(self, gid) else {
                    return Err((1, format!("GID {} is not found", gid)));
                };
                // Cancel active attempt first, then remove record ONLY (never delete disk files!).
                let _ = self.worker.cancel(&tid);
                self.coordinator.tasks.remove(&tid);
                self.persist_task_remove(&tid);
                Ok(json!(gid))
            }
            "aria2.purgeDownloadResult" => {
                let ids: Vec<String> = self
                    .coordinator
                    .tasks
                    .values()
                    .filter(|t| {
                        matches!(
                            t.state,
                            TaskState::Completed | TaskState::Failed | TaskState::Cancelled
                        )
                    })
                    .map(|t| t.task_id.clone())
                    .collect();
                for tid in &ids {
                    self.coordinator.tasks.remove(tid);
                }
                self.persist_tasks_removed(&ids);
                Ok(json!("OK"))
            }
            _ => Err((-32601, format!("Method '{}' not found", method))),
        }
    }

    fn aria2_control_task(&mut self, task_id: &str, op: ControlOp) {
        let Some(rev) = self.coordinator.tasks.get(task_id).map(|t| t.revision) else {
            return;
        };
        let caller = aria2_caller();
        let req_id = format!("aria2-ctrl-{}", Uuid::new_v4());
        if matches!(op, ControlOp::Pause | ControlOp::Cancel) {
            let _ = self.worker.cancel(task_id);
        }
        let resp = self.coordinator.control_task(
            &caller,
            &req_id,
            task_id,
            rev,
            op,
            now_epoch_ms(),
        );
        if resp.error.is_none() && matches!(op, ControlOp::Resume | ControlOp::Retry) {
            let _ = self.start_task_worker(task_id);
        }
        self.persist_task_upsert(task_id);
    }

    pub fn drain_aria2_rpc_calls(&mut self) {
        let calls: Vec<PendingAria2Call> = self
            .aria2_rpc_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for call in calls {
            let res = self.handle_aria2_rpc_call(&call.method, &call.params);
            let _ = call.reply.send(res);
        }
    }

    pub fn ensure_aria2_rpc_secret(&self) -> Result<String, String> {
        let Some(ref store) = self.state_store else {
            return Ok(crate::store::generate_aria2_secret());
        };
        if let Some(existing) = crate::store::load_aria2_secret(store.root_dir()) {
            return Ok(existing);
        }
        let generated = crate::store::generate_aria2_secret();
        crate::store::save_aria2_secret(store.root_dir(), &generated)?;
        Ok(generated)
    }

    pub fn apply_aria2_rpc_state(
        &mut self,
        enabled: bool,
        port: u16,
        origins: Option<Vec<String>>,
    ) -> Result<(), String> {
        self.aria2_rpc_server = None;
        self.aria2_rpc_rx = None;
        if let Some(list) = origins {
            self.aria2_allowed_origins = list
                .into_iter()
                .map(|o| o.trim().to_string())
                .filter(|o| !o.is_empty() && o != "*" && !o.eq_ignore_ascii_case("null"))
                .collect();
        }
        if !enabled {
            self.aria2_rpc_enabled = false;
            self.persist_state();
            return Ok(());
        }
        let secret = self.ensure_aria2_rpc_secret()?;
        let nas_mode = self.lan_drop_nas_mode;
        let bind_host = if nas_mode {
            std::env::var("RUSHDROP_ARIA2_RPC_BIND")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "0.0.0.0".to_string())
        } else {
            "127.0.0.1".to_string()
        };
        let target_port = if port == 0 && !nas_mode {
            0
        } else if port == 0 {
            DEFAULT_ARIA2_RPC_PORT
        } else {
            port
        };
        let (server, rx) = Aria2RpcServer::start(
            &bind_host,
            target_port,
            secret,
            self.aria2_allowed_origins.clone(),
            nas_mode,
            self.ipc_wake_cb.clone(),
        )?;
        let bound_port = server.port();
        self.aria2_rpc_server = Some(server);
        self.aria2_rpc_rx = Some(rx);
        self.aria2_rpc_enabled = true;
        self.aria2_rpc_port = if port == 0 { bound_port } else { port };
        self.persist_state();
        Ok(())
    }

    pub fn rotate_aria2_rpc_secret(&mut self) -> Result<String, String> {
        let new_sec = crate::store::generate_aria2_secret();
        if let Some(ref store) = self.state_store {
            crate::store::save_aria2_secret(store.root_dir(), &new_sec)?;
        }
        if self.aria2_rpc_server.is_some() {
            let port = self.aria2_rpc_server.as_ref().unwrap().port();
            self.apply_aria2_rpc_state(true, port, None)?;
        }
        Ok(new_sec)
    }

    pub fn aria2_rpc_status_json(&self) -> Value {
        let running = self.aria2_rpc_server.is_some();
        let port = self
            .aria2_rpc_server
            .as_ref()
            .map(|s| s.port())
            .unwrap_or(self.aria2_rpc_port);
        let secret_configured = self
            .state_store
            .as_ref()
            .is_some_and(|s| crate::store::load_aria2_secret(s.root_dir()).is_some());
        json!({
            "enabled": self.aria2_rpc_enabled,
            "running": running,
            "port": port,
            "endpoint": format!("http://127.0.0.1:{}/jsonrpc", port),
            "secret_configured": secret_configured,
            "allowed_origins": self.aria2_allowed_origins,
        })
    }
}
