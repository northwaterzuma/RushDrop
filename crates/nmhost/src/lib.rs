//! Native Messaging Host (`com.rushdrop.bridge`) framing and 4-stage `hello` authentication.

use mdm_ipc::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MIN_EXTENSION_VERSION: &str = "1.4.0";

/// Loads `allowed_origins` and `allowed_extensions` from a Native Messaging manifest file,
/// normalizing each entry through `canonical_extension_origin`.
pub fn load_allowed_origins_from_manifest(manifest_path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(manifest_path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["allowed_origins", "allowed_extensions"] {
        if let Some(arr) = json.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if let Some(canon) = mdm_ipc::autostart::canonical_extension_origin(s)
                    && !out.iter().any(|x| x == &canon)
                {
                    out.push(canon);
                }
            }
        }
    }
    out
}

/// Extracts and canonicalizes the caller extension origin from process argv:
/// - Chromium: `[exe, "chrome-extension://<id>/", "--parent-window=..."]`
/// - Firefox:  `[exe, "/path/to/com.rushdrop.bridge.firefox.json", "extension@rushdrop.app"]`
pub fn resolve_caller_origin_from_args(args: &[String]) -> Option<String> {
    for arg in args.iter().skip(1) {
        let trimmed = arg.trim();
        if trimmed.starts_with("--") || trimmed.to_ascii_lowercase().ends_with(".json") {
            continue;
        }
        if let Some(canon) = mdm_ipc::autostart::canonical_extension_origin(trimmed) {
            return Some(canon);
        }
    }
    None
}

pub struct NativeHostSession {
    pub allowed_extension_origins: Vec<String>,
    pub caller_origin: String,
    pub authenticated_session: Option<(String, String)>, // (instance_id, session_ref)
    pub session_profile_id: Option<String>, // profile_id bound at first authenticated data op
    pub enrolled_secrets: BTreeMap<String, Vec<u8>>,
    pub active_challenges: BTreeMap<String, (String, String, u64)>, // challenge_id -> (instance_id, nonce, expires_at_ms)
    pub coordinator: TaskCoordinator,
    pub capture_registry: CaptureRegistry,
    pub core_data_dir: Option<PathBuf>,
    pub core_log_dir: Option<PathBuf>,
    ipc_session: Mutex<ControlIpcSession>,
}

impl NativeHostSession {
    pub fn new(allowed_extension_origins: Vec<String>, caller_origin: String) -> Self {
        Self {
            allowed_extension_origins,
            caller_origin,
            authenticated_session: None,
            session_profile_id: None,
            enrolled_secrets: BTreeMap::new(),
            active_challenges: BTreeMap::new(),
            coordinator: TaskCoordinator::new(),
            capture_registry: CaptureRegistry::new(),
            core_data_dir: None,
            core_log_dir: None,
            ipc_session: Mutex::new(ControlIpcSession::new()),
        }
    }

    pub fn set_core_forward_dirs(&mut self, data_dir: PathBuf, log_dir: PathBuf) {
        self.core_data_dir = Some(data_dir);
        self.core_log_dir = Some(log_dir);
    }

    fn should_autostart_core() -> bool {
        ![
            "RUSHDROP_DISABLE_NMHOST_AUTOSTART",
            "RUSTCATCH_DISABLE_NMHOST_AUTOSTART",
        ]
        .iter()
        .any(|key| {
            std::env::var(key)
                .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
                .unwrap_or(false)
        })
    }

    fn ensure_core_running(
        data_dir: &Path,
        log_dir: Option<&Path>,
        gui_mode: bool,
        start_minimized: bool,
    ) -> bool {
        let Ok(cur_exe) = std::env::current_exe() else {
            return false;
        };
        let Some(bin_dir) = cur_exe.parent() else {
            return false;
        };
        let core_name = if cfg!(windows) {
            "rushdrop.exe"
        } else {
            "rushdrop"
        };
        let core_exe = bin_dir.join(core_name);
        if !core_exe.is_file() {
            return false;
        }
        let mut cmd = std::process::Command::new(&core_exe);
        if !gui_mode {
            cmd.arg("--headless");
        } else if start_minimized {
            cmd.arg("--start-minimized");
        }
        cmd.arg("--data-dir").arg(data_dir);
        if let Some(ld) = log_dir {
            cmd.arg("--log-dir").arg(ld);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if cmd.spawn().is_err() {
            return false;
        }
        let ep = data_dir.join("control.endpoint.json");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if ep.is_file() {
                std::thread::sleep(std::time::Duration::from_millis(120));
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        false
    }

    fn try_replace_idle_headless_with_gui(&self, timeout_ms: u64) -> Result<(), String> {
        let Some(ref data_dir) = self.core_data_dir else {
            return Err("Core IPC forwarding is not configured".to_string());
        };
        let mut session = self.ipc_session.lock().unwrap_or_else(|e| e.into_inner());
        let status = session
            .send_request(data_dir, "daemon.status", serde_json::json!({}), timeout_ms)
            .map_err(|e| format!("{:?}", e))?;
        let active_tasks = status
            .data
            .as_ref()
            .and_then(|d| d.get("active_tasks"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if active_tasks > 0 {
            return Err(format!(
                "RushDrop 后台无头服务正在执行 {} 个活跃下载，请先手动打开 RushDrop 主窗口",
                active_tasks
            ));
        }
        let _ = session.send_request(data_dir, "daemon.stop", serde_json::json!({}), 2000);
        session.reset();
        drop(session);

        let ep = data_dir.join("control.endpoint.json");
        let stop_deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while ep.is_file() && std::time::Instant::now() < stop_deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if !Self::ensure_core_running(data_dir, self.core_log_dir.as_deref(), true, false) {
            return Err("未能启动 RushDrop GUI 窗口，请确认 rushdrop.exe 位于同目录".to_string());
        }
        Ok(())
    }

    fn send_core_ipc(
        &self,
        cmd: &str,
        args: serde_json::Value,
        gui_mode_on_autostart: bool,
        start_minimized_on_autostart: bool,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, String> {
        let Some(ref data_dir) = self.core_data_dir else {
            return Err("Core IPC forwarding is not configured".to_string());
        };
        let mut session = self
            .ipc_session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let resp = match session.send_request(data_dir, cmd, args.clone(), timeout_ms) {
            Ok(r) => r,
            Err(err) => {
                if Self::should_autostart_core()
                    && Self::ensure_core_running(
                        data_dir,
                        self.core_log_dir.as_deref(),
                        gui_mode_on_autostart,
                        start_minimized_on_autostart,
                    )
                {
                    session
                        .send_request(data_dir, cmd, args.clone(), timeout_ms)
                        .map_err(|e| format!("{:?}", e))?
                } else {
                    return Err(format!("{:?}", err));
                }
            }
        };
        if resp.ok {
            return Ok(resp.data.unwrap_or_else(|| serde_json::json!({})));
        }
        let msg = resp
            .error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_else(|| "Core IPC request rejected".to_string());
        if cmd == "ui.prompt_download"
            && gui_mode_on_autostart
            && msg.contains("HEADLESS_NO_GUI")
            && Self::should_autostart_core()
        {
            drop(session);
            self.try_replace_idle_headless_with_gui(timeout_ms)?;
            let mut retry_session = self.ipc_session.lock().unwrap_or_else(|e| e.into_inner());
            let retry_resp = retry_session
                .send_request(data_dir, cmd, args, timeout_ms)
                .map_err(|e| format!("{:?}", e))?;
            if retry_resp.ok {
                return Ok(retry_resp.data.unwrap_or_else(|| serde_json::json!({})));
            }
            return Err(retry_resp
                .error
                .as_ref()
                .map(|e| e.message.clone())
                .unwrap_or_else(|| "Core IPC request rejected after GUI launch".to_string()));
        }
        Err(msg)
    }

    fn forward_task_to_core(
        &self,
        task_id: &str,
        prompt_dialog: bool,
        payload: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let Some(task) = self.coordinator.tasks.get(task_id) else {
            return Err(format!("Local bridge task '{}' not found", task_id));
        };
        let mut args = serde_json::Map::new();
        args.insert(
            "url".to_string(),
            serde_json::Value::String(task.worker_source_url.clone()),
        );
        if !task.output.file_name_hint.trim().is_empty()
            && task.output.file_name_hint.trim() != "download.bin"
        {
            args.insert(
                "filename".to_string(),
                serde_json::Value::String(task.output.file_name_hint.clone()),
            );
        }
        if let Some(ref dir) = task.output.directory_ref {
            args.insert(
                "out_dir".to_string(),
                serde_json::Value::String(dir.clone()),
            );
        }
        args.insert(
            "queue".to_string(),
            serde_json::Value::String(task.queue_id.clone()),
        );
        args.insert(
            "idempotency_key".to_string(),
            serde_json::Value::String(task.idempotency_key.clone()),
        );
        if let Some(p) = payload {
            for key in ["max_height", "format_id", "audio_only", "quality_label"] {
                if let Some(val) = p.get(key)
                    && !val.is_null()
                {
                    args.insert(key.to_string(), val.clone());
                }
            }
            if let Some(audio_url) = p
                .get("audio_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            {
                args.insert(
                    "audio_url".to_string(),
                    serde_json::Value::String(audio_url.to_string()),
                );
            }
            let referer = p
                .get("referer")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    p.get("source")
                        .and_then(|s| s.get("page_url"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != task.worker_source_url.trim())
                });
            if let Some(r) = referer {
                args.insert("referer".to_string(), serde_json::Value::String(r.to_string()));
            }
        }
        if prompt_dialog {
            args.insert(
                "source".to_string(),
                serde_json::Value::String("浏览器扩展".to_string()),
            );
        }

        let ipc_cmd = if prompt_dialog {
            "ui.prompt_download"
        } else {
            "task.add"
        };
        self.send_core_ipc(ipc_cmd, serde_json::Value::Object(args), prompt_dialog, false, 5000)
    }

    fn maybe_attach_core_forward(
        &self,
        resp: &mut BrowserBridgeResponse,
        prompt_dialog: bool,
        payload: Option<&serde_json::Value>,
    ) {
        if self.core_data_dir.is_none() {
            return;
        }
        let Some(ref local_task_id) = resp.task_id else {
            return;
        };
        let outcome = self.forward_task_to_core(local_task_id, prompt_dialog, payload);
        let obj = resp
            .data
            .get_or_insert_with(|| serde_json::json!({}));
        if let Some(map) = obj.as_object_mut() {
            match outcome {
                Ok(core_val) => {
                    map.insert("forwarded_to_core".to_string(), serde_json::Value::Bool(true));
                    if core_val.get("prompted").and_then(|v| v.as_bool()) == Some(true) {
                        map.insert("prompted_dialog".to_string(), serde_json::Value::Bool(true));
                    }
                    if let Some(cid) = core_val
                        .get("snapshot")
                        .and_then(|s| s.get("task_id"))
                        .and_then(|v| v.as_str())
                        .or_else(|| core_val.get("task_id").and_then(|v| v.as_str()))
                    {
                        map.insert(
                            "core_task_id".to_string(),
                            serde_json::Value::String(cid.to_string()),
                        );
                    }
                }
                Err(err) => {
                    map.insert("forwarded_to_core".to_string(), serde_json::Value::Bool(false));
                    map.insert(
                        "forward_error".to_string(),
                        serde_json::Value::String(err),
                    );
                }
            }
        }
    }

    /// Reads a single 4-byte native-endian length-prefixed frame, enforcing 256 KiB BEFORE allocation.
    pub fn read_native_frame<R: Read>(reader: &mut R) -> io::Result<Option< Result<Vec<u8>, ErrorDetail> >> {
        let mut len_buf = [0u8; 4];
        match reader.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let frame_len = u32::from_ne_bytes(len_buf) as usize;
        if frame_len == 0 || frame_len > MAX_FRAME_BYTES {
            return Ok(Some(Err(ErrorDetail {
                code: ErrorCode::TooLarge,
                message: format!("Native frame length {} violates 1..={} byte bound", frame_len, MAX_FRAME_BYTES),
                retryable: false,
                retry_after_ms: None,
            })));
        }
        let mut payload = vec![0u8; frame_len];
        reader.read_exact(&mut payload)?;
        Ok(Some(Ok(payload)))
    }

    /// Writes a 4-byte native-endian length-prefixed JSON response to stdout.
    pub fn write_native_frame<W: Write>(writer: &mut W, resp: &BrowserBridgeResponse) -> io::Result<()> {
        let bytes = serde_json::to_vec(resp).expect("response serializes");
        let len_bytes = (bytes.len() as u32).to_ne_bytes();
        writer.write_all(&len_bytes)?;
        writer.write_all(&bytes)?;
        writer.flush()
    }

    pub fn handle_raw_frame(&mut self, raw: &[u8], now_epoch_ms: u64) -> BrowserBridgeResponse {
        if !self.allowed_extension_origins.contains(&self.caller_origin) {
            return BrowserBridgeResponse::error(
                "untrusted-origin",
                ErrorCode::PermissionDenied,
                "Extension origin is not in allowed_origins",
                false,
                None,
            );
        }
        let val = match validate_raw_frame(raw) {
            Ok(v) => v,
            Err(err) => return BrowserBridgeResponse::error("invalid-frame", err.code, err.message, false, None),
        };
        let req: BrowserBridgeRequest = match serde_json::from_value(val) {
            Ok(r) => r,
            Err(e) => return BrowserBridgeResponse::error("invalid-envelope", ErrorCode::InvalidRequest, e.to_string(), false, None),
        };
        if req.version != PROTOCOL_VERSION_V1 {
            return BrowserBridgeResponse::error(req.request_id, ErrorCode::UnsupportedVersion, "Only protocol version 1 is supported", false, None);
        }

        if req.op == "hello" {
            return self.handle_hello(&req, now_epoch_ms);
        }

        // All non-hello operations require an authenticated session on this connection
        let Some((authed_instance_id, authed_session_ref)) = &self.authenticated_session else {
            return BrowserBridgeResponse::error(
                req.request_id,
                ErrorCode::PermissionDenied,
                "Connection must complete hello.prove authentication before invoking data/control ops",
                false,
                None,
            );
        };
        let authed_instance_id = authed_instance_id.clone();
        let authed_session_ref = authed_session_ref.clone();
        // Profile id is bound to this authenticated session on the first data op
        // and never changed afterwards. Page payload alone cannot switch profiles.
        let requested_profile = req.payload["browser"]["profile_id"].as_str().unwrap_or("").to_string();
        let authed_profile_id = if let Some(bound) = &self.session_profile_id {
            if !requested_profile.is_empty() && requested_profile != *bound {
                return BrowserBridgeResponse::error(
                    &req.request_id,
                    ErrorCode::PermissionDenied,
                    "profile_id differs from the profile bound to this authenticated session",
                    false,
                    None,
                );
            }
            bound.clone()
        } else if !requested_profile.is_empty() {
            self.session_profile_id = Some(requested_profile.clone());
            requested_profile
        } else {
            // Fallback for ops that carry no browser block (task.add/handoff.status).
            format!("profile-{}", authed_session_ref)
        };

        match req.op.as_str() {
            "capture.publish" => {
                let browser: BrowserMeta = serde_json::from_value(req.payload["browser"].clone()).unwrap();
                if browser.installation_id != authed_instance_id {
                    return BrowserBridgeResponse::error(req.request_id, ErrorCode::PermissionDenied, "installation_id mismatch", false, None);
                }
                let candidates: Vec<CaptureCandidate> = serde_json::from_value(req.payload["candidates"].clone()).unwrap_or_default();
                match self.capture_registry.publish_batch(&browser, candidates) {
                    Ok(count) => BrowserBridgeResponse {
                        version: 1,
                        request_id: req.request_id,
                        status: ResponseStatus::Ok,
                        task_id: None,
                        task_state: None,
                        revision: None,
                        durable: None,
                        handoff_token: None,
                        expires_at: None,
                        data: Some(serde_json::json!({ "stored_count": count })),
                        error: None,
                    },
                    Err(e) => BrowserBridgeResponse::error(req.request_id, e.code, e.message, e.retryable, e.retry_after_ms),
                }
            }
            "context.put" => {
                let raw_materials = serde_json::to_vec(&req.payload["materials"]).unwrap_or_default();
                if raw_materials.len() > MAX_CONTEXT_BYTES {
                    return BrowserBridgeResponse::error(req.request_id, ErrorCode::TooLarge, "Context materials exceed 32768 bytes", false, None);
                }
                let browser: BrowserMeta = serde_json::from_value(req.payload["browser"].clone()).unwrap();
                if browser.installation_id != authed_instance_id {
                    return BrowserBridgeResponse::error(req.request_id, ErrorCode::PermissionDenied, "Cross-instance context.put denied", false, None);
                }
                let cref = format!("ctx-{}", self.coordinator.contexts.len() + 1);
                let digest = hex::encode(Sha256::digest(&raw_materials));
                self.coordinator.contexts.insert(
                    cref.clone(),
                    ContextRecord {
                        context_ref: cref.clone(),
                        owner_instance_id: browser.installation_id,
                        owner_profile_id: browser.profile_id,
                        page_origin: req.payload["page_origin"].as_str().unwrap_or_default().to_string(),
                        allowed_hosts: serde_json::from_value(req.payload["allowed_hosts"].clone()).unwrap_or_default(),
                        context_revision: 1,
                        expires_at_utc: req.payload["expires_at"].as_str().unwrap_or("2026-11-16T08:15:00Z").to_string(),
                        materials_digest: digest,
                        revoked: false,
                    },
                );
                BrowserBridgeResponse {
                    version: 1,
                    request_id: req.request_id,
                    status: ResponseStatus::Ok,
                    task_id: None,
                    task_state: None,
                    revision: None,
                    durable: None,
                    handoff_token: None,
                    expires_at: None,
                    data: Some(serde_json::json!({
                        "context_ref": cref,
                        "context_revision": "1",
                        "expires_at": "2026-11-16T08:15:00Z",
                        "material_changed": true
                    })),
                    error: None,
                }
            }
            "handoff.prepare" => {
                let browser: BrowserMeta = match serde_json::from_value(req.payload["browser"].clone()) {
                    Ok(v) => v,
                    Err(e) => return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, format!("Invalid browser: {}", e), false, None),
                };
                if browser.installation_id != authed_instance_id {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::PermissionDenied, "installation_id mismatch", false, None);
                }
                let source: SourceSpec = match serde_json::from_value(req.payload["source"].clone()) {
                    Ok(v) => v,
                    Err(e) => return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, format!("Invalid source: {}", e), false, None),
                };
                let output: OutputPolicy = match serde_json::from_value(req.payload["output"].clone()) {
                    Ok(v) => v,
                    Err(e) => return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, format!("Invalid output: {}", e), false, None),
                };
                let context_ref = req.payload["context_ref"].as_str().map(str::to_string);
                let network_profile_id = req.payload["network_profile_id"].as_str().unwrap_or("system-default").to_string();
                let media_intent: Option<MediaIntent> = serde_json::from_value(req.payload["media_intent"].clone()).ok();
                let caller = self.bridge_caller(&authed_instance_id, &authed_profile_id);
                self.coordinator.prepare_handoff(&caller, &req.request_id, &req.idempotency_key,
                    &browser, &source, output, context_ref, network_profile_id, media_intent, now_epoch_ms)
            }
            "handoff.commit" => {
                let task_id = req.payload["task_id"].as_str().unwrap_or_default().to_string();
                let expected_revision = req.payload["expected_revision"].as_str()
                    .and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let token = req.payload["handoff_token"].as_str().unwrap_or_default().to_string();
                let dl_id = req.payload["browser_download_id"].as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .or_else(|| req.payload["browser_download_id"].as_u64()).unwrap_or(0);
                // Only a trusted native-extension caller may assert browser cancellation.
                let cancelled = req.payload["browser_cancel_confirmed"].as_bool().unwrap_or(false);
                let caller = self.bridge_caller(&authed_instance_id, &authed_profile_id);
                let mut resp = self.coordinator.commit_handoff(&caller, &req.request_id, &req.idempotency_key,
                    &task_id, expected_revision, &token, dl_id, cancelled, now_epoch_ms);
                let prompt_dialog = req.payload["prompt_dialog"].as_bool().unwrap_or(false);
                if resp.status == ResponseStatus::Queued {
                    self.maybe_attach_core_forward(&mut resp, prompt_dialog, Some(&req.payload));
                }
                resp
            }
            "handoff.status" => {
                let caller = self.bridge_caller(&authed_instance_id, &authed_profile_id);
                self.coordinator.query_handoff_status(&caller, &req.request_id, &req.idempotency_key)
            }
            "handoff.abort" => {
                let task_id = req.payload["task_id"].as_str().unwrap_or_default().to_string();
                let expected_revision = req.payload["expected_revision"].as_str()
                    .and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let token = req.payload["handoff_token"].as_str().unwrap_or_default().to_string();
                let caller = self.bridge_caller(&authed_instance_id, &authed_profile_id);
                self.coordinator.abort_handoff(&caller, &req.request_id, &req.idempotency_key,
                    &task_id, expected_revision, &token, now_epoch_ms)
            }
            "task.add" => {
                let source: SourceSpec = match serde_json::from_value(req.payload["source"].clone()) {
                    Ok(v) => v,
                    Err(e) => return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, format!("Invalid source: {}", e), false, None),
                };
                let output: OutputPolicy = match serde_json::from_value(req.payload["output"].clone()) {
                    Ok(v) => v,
                    Err(e) => return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, format!("Invalid output: {}", e), false, None),
                };
                let context_ref = req.payload["context_ref"].as_str().map(str::to_string);
                let network_profile_id = req.payload["network_profile_id"].as_str().unwrap_or("system-default").to_string();
                let media_intent: Option<MediaIntent> = serde_json::from_value(req.payload["media_intent"].clone()).ok();
                let caller = self.bridge_caller(&authed_instance_id, &authed_profile_id);
                let mut resp = self.coordinator.add_task(&caller, &req.request_id, &req.idempotency_key,
                    &source, output, context_ref, network_profile_id, media_intent);
                let prompt_dialog = req.payload["prompt_dialog"].as_bool().unwrap_or(false);
                if matches!(
                    resp.status,
                    ResponseStatus::Accepted | ResponseStatus::Ok | ResponseStatus::Queued
                ) {
                    self.maybe_attach_core_forward(&mut resp, prompt_dialog, Some(&req.payload));
                }
                resp
            }
            "media.formats" => {
                let Some(url) = req.payload["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, "Missing url for media.formats", false, None);
                };
                let referer = req.payload["referer"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                // Spawn minimized GUI (not --headless) so subsequent floating-bar clicks can immediately pop DownloadInfo.
                match self.send_core_ipc(
                    "media.formats",
                    serde_json::json!({ "url": url, "referer": referer }),
                    true,
                    true,
                    28_000,
                ) {
                    Ok(data) => BrowserBridgeResponse {
                        version: PROTOCOL_VERSION_V1,
                        request_id: req.request_id,
                        status: ResponseStatus::Ok,
                        task_id: None,
                        task_state: None,
                        revision: None,
                        durable: None,
                        handoff_token: None,
                        expires_at: None,
                        data: Some(data),
                        error: None,
                    },
                    Err(err) => BrowserBridgeResponse::error(
                        &req.request_id,
                        ErrorCode::NetworkError,
                        err,
                        true,
                        Some(2000),
                    ),
                }
            }
            "cookies.sync" => {
                let Some(domain) = req.payload["domain"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, "Missing domain for cookies.sync", false, None);
                };
                let Some(content) = req.payload["netscape_content"].as_str() else {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, "Missing netscape_content for cookies.sync", false, None);
                };
                if content.len() > 200_000 {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::TooLarge, "Cookies payload exceeds 200000 bytes", false, None);
                }
                if !content.contains("# Netscape HTTP Cookie File") {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, "Expected Netscape HTTP Cookie File header", false, None);
                }
                match self.send_core_ipc(
                    "cookies.sync",
                    serde_json::json!({
                        "domain": domain,
                        "netscape_content": content,
                    }),
                    false,
                    false,
                    5_000,
                ) {
                    Ok(data) => BrowserBridgeResponse {
                        version: PROTOCOL_VERSION_V1,
                        request_id: req.request_id,
                        status: ResponseStatus::Ok,
                        task_id: None,
                        task_state: None,
                        revision: None,
                        durable: None,
                        handoff_token: None,
                        expires_at: None,
                        data: Some(data),
                        error: None,
                    },
                    Err(err) => BrowserBridgeResponse::error(
                        &req.request_id,
                        ErrorCode::InternalError,
                        err,
                        false,
                        None,
                    ),
                }
            }
            "task.get" => {
                let task_id = req.payload["task_id"].as_str().unwrap_or_default();
                let caller = self.bridge_caller(&authed_instance_id, &authed_profile_id);
                match self.coordinator.tasks.get(task_id) {
                    Some(task) if task.caller_key == format!("{}:{}:{}", caller.os_user, caller.instance_id, caller.profile_id) => BrowserBridgeResponse {
                        version: PROTOCOL_VERSION_V1,
                        request_id: req.request_id.clone(),
                        status: ResponseStatus::Ok,
                        task_id: Some(task.task_id.clone()),
                        task_state: Some(task.state),
                        revision: Some(DecimalU64(task.revision)),
                        durable: Some(true),
                        handoff_token: None,
                        expires_at: None,
                        data: Some(serde_json::to_value(task.to_snapshot()).unwrap_or_default()),
                        error: None,
                    },
                    Some(_) => BrowserBridgeResponse::error(&req.request_id, ErrorCode::PermissionDenied, "Task belongs to another caller", false, None),
                    None => BrowserBridgeResponse::error(&req.request_id, ErrorCode::NotFound, "Task not found", false, None),
                }
            }
            "task.control" => {
                let task_id = req.payload["task_id"].as_str().unwrap_or_default().to_string();
                let expected_revision = req.payload["expected_revision"].as_str()
                    .and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let action = req.payload["action"].as_str().unwrap_or_default();
                let op = match action {
                    "pause" => ControlOp::Pause,
                    "resume" => ControlOp::Resume,
                    "cancel" => ControlOp::Cancel,
                    "retry" => ControlOp::Retry,
                    "remove_record" => ControlOp::RemoveRecord,
                    "delete_files" => ControlOp::DeleteFiles,
                    _ => return BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, "Unknown control action", false, None),
                };
                let caller = self.bridge_caller(&authed_instance_id, &authed_profile_id);
                self.coordinator.control_task(&caller, &req.request_id, &task_id, expected_revision, op, now_epoch_ms)
            }
            _ => BrowserBridgeResponse::error(req.request_id, ErrorCode::InvalidRequest, "Unsupported op in dispatch", false, None),
        }
    }

    /// Builds a least-privilege CallerScope for an authenticated native-extension session.
    /// Browser data/control ops receive no DeleteFiles capability.
    fn bridge_caller(&self, instance_id: &str, profile_id: &str) -> CallerScope {
        CallerScope {
            os_user: "native-extension-session".to_string(),
            origin_kind: CallerOriginKind::NativeExtension,
            instance_id: instance_id.to_string(),
            profile_id: profile_id.to_string(),
            capabilities: vec![CapabilityScope::Read, CapabilityScope::Add, CapabilityScope::Control],
        }
    }

    fn handle_hello(&mut self, req: &BrowserBridgeRequest, now_epoch_ms: u64) -> BrowserBridgeResponse {
        let versions: Vec<u16> = serde_json::from_value(req.payload["supported_versions"].clone()).unwrap_or_default();
        if !versions.contains(&PROTOCOL_VERSION_V1) {
            return BrowserBridgeResponse::error(&req.request_id, ErrorCode::UnsupportedVersion, "No common protocol version", false, None);
        }
        let stage = req.payload["stage"].as_str().unwrap_or("");
        match stage {
            "negotiate" => BrowserBridgeResponse {
                version: 1,
                request_id: req.request_id.clone(),
                status: ResponseStatus::Ok,
                task_id: None,
                task_state: None,
                revision: None,
                durable: None,
                handoff_token: None,
                expires_at: None,
                data: Some(serde_json::json!({
                    "stage": "negotiated",
                    "selected_version": 1,
                    "host_version": env!("CARGO_PKG_VERSION"),
                    "min_extension_version": MIN_EXTENSION_VERSION,
                    "capabilities": ["handoff_v1", "capture_v1", "context_v1", "media_v1", "cookies_sync_v1"],
                    "max_frame_bytes": MAX_FRAME_BYTES
                })),
                error: None,
            },
            "enroll" => {
                let instance_id = format!("inst-{}", self.enrolled_secrets.len() + 1);
                let secret = format!("sec-{}-{}", instance_id, now_epoch_ms).into_bytes();
                let secret_hex = hex::encode(&secret);
                self.enrolled_secrets.insert(instance_id.clone(), secret);
                BrowserBridgeResponse {
                    version: 1,
                    request_id: req.request_id.clone(),
                    status: ResponseStatus::Ok,
                    task_id: None,
                    task_state: None,
                    revision: None,
                    durable: None,
                    handoff_token: None,
                    expires_at: None,
                    data: Some(serde_json::json!({
                        "stage": "enrolled",
                        "selected_version": 1,
                        "capabilities": ["handoff_v1", "capture_v1", "context_v1"],
                        "max_frame_bytes": MAX_FRAME_BYTES,
                        "registered_instance_id": instance_id,
                        "enrollment_secret": secret_hex
                    })),
                    error: None,
                }
            }
            "challenge" => {
                let inst_id = req.payload["registered_instance_id"].as_str().unwrap_or("");
                if !self.enrolled_secrets.contains_key(inst_id) {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::PermissionDenied, "Unknown registered_instance_id", false, None);
                }
                let challenge_id = format!("chal-{}", self.active_challenges.len() + 1);
                let nonce = format!("nonce-{}-{}", challenge_id, now_epoch_ms);
                self.active_challenges.insert(challenge_id.clone(), (inst_id.to_string(), nonce.clone(), now_epoch_ms + 60_000));
                BrowserBridgeResponse {
                    version: 1,
                    request_id: req.request_id.clone(),
                    status: ResponseStatus::Ok,
                    task_id: None,
                    task_state: None,
                    revision: None,
                    durable: None,
                    handoff_token: None,
                    expires_at: None,
                    data: Some(serde_json::json!({
                        "stage": "challenge",
                        "selected_version": 1,
                        "capabilities": ["handoff_v1", "capture_v1", "context_v1"],
                        "max_frame_bytes": MAX_FRAME_BYTES,
                        "registered_instance_id": inst_id,
                        "challenge_id": challenge_id,
                        "challenge": nonce,
                        "expires_at": "2026-11-16T08:01:00Z"
                    })),
                    error: None,
                }
            }
            "prove" => {
                let inst_id = req.payload["registered_instance_id"].as_str().unwrap_or("");
                let chal_id = req.payload["challenge_id"].as_str().unwrap_or("");
                let proof = req.payload["auth_proof"].as_str().unwrap_or("");
                // Single-use challenge: remove immediately on prove attempt
                let Some((expected_inst, nonce, exp_ms)) = self.active_challenges.remove(chal_id) else {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::PermissionDenied, "Challenge not found or already consumed", false, None);
                };
                if now_epoch_ms > exp_ms || expected_inst != inst_id {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::PermissionDenied, "Challenge expired or instance mismatch", false, None);
                }
                let secret = self.enrolled_secrets.get(inst_id).unwrap();
                if !verify_hello_hmac(secret, 1, chal_id, &nonce, &self.caller_origin, inst_id, proof) {
                    return BrowserBridgeResponse::error(&req.request_id, ErrorCode::PermissionDenied, "Invalid HMAC auth_proof", false, None);
                }
                let session_ref = format!("sess-{}-{}", inst_id, now_epoch_ms);
                self.authenticated_session = Some((inst_id.to_string(), session_ref.clone()));
                BrowserBridgeResponse {
                    version: 1,
                    request_id: req.request_id.clone(),
                    status: ResponseStatus::Ok,
                    task_id: None,
                    task_state: None,
                    revision: None,
                    durable: None,
                    handoff_token: None,
                    expires_at: None,
                    data: Some(serde_json::json!({
                        "stage": "authenticated",
                        "selected_version": 1,
                        "capabilities": ["handoff_v1", "capture_v1", "context_v1", "cookies_sync_v1"],
                        "max_frame_bytes": MAX_FRAME_BYTES,
                        "registered_instance_id": inst_id,
                        "session_ref": session_ref
                    })),
                    error: None,
                }
            }
            _ => BrowserBridgeResponse::error(&req.request_id, ErrorCode::InvalidRequest, "Unknown hello.stage", false, None),
        }
    }
}
