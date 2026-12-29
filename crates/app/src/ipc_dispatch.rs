//! Unified IPC command dispatcher and headless daemon event loop.
//! Binds every CLI/external operation to the single authoritative `RustCatchDesktopApp` state.

use crate::batch::{export_redacted_tasks, parse_batch_urls};
use crate::control_ipc::{ControlIpcServer, IpcRequest, IpcResponse, PendingIpcCall};
use crate::model::TaskRecord;
use crate::runner::{DownloadEngineMode, StartRequest, select_download_engine};
use crate::site_log::{SiteDialogueEvent, SiteIndexEntry};
use crate::ui::{
    AppAction, RustCatchDesktopApp, UiDialog, default_media_intent, now_epoch_ms, safe_file_stem,
    task_matches_category,
};
use mdm_ipc::{
    CallerOriginKind, CallerScope, CapabilityScope, CollisionPolicy, ControlOp, DirectoryPolicy,
    ErrorCode, ErrorDetail, OutputPolicy, Replayability, SourceSpec, TaskState,
    sanitize_file_name,
};
use mdm_tools::ComponentLockManifest;
use mdm_tools::video::{
    canonicalize_media_page_url, extract_douyin_video_id, extract_youtube_identity,
};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

fn cli_caller() -> CallerScope {
    CallerScope {
        os_user: "local-cli-user".to_string(),
        origin_kind: CallerOriginKind::LocalCli,
        instance_id: "rushdrop-cli".to_string(),
        profile_id: "default".to_string(),
        capabilities: vec![
            CapabilityScope::Read,
            CapabilityScope::Add,
            CapabilityScope::Control,
            CapabilityScope::DeleteFiles,
            CapabilityScope::InspectNetwork,
            CapabilityScope::ManageQueue,
            CapabilityScope::ManageLimits,
        ],
    }
}

fn exit_code_for_error(code: ErrorCode) -> i32 {
    match code {
        ErrorCode::InvalidRequest | ErrorCode::UnsupportedVersion | ErrorCode::TooLarge => 2,
        ErrorCode::PermissionDenied
        | ErrorCode::ContextExpired
        | ErrorCode::AuthRequired
        | ErrorCode::AuthRejected => 4,
        ErrorCode::InvalidState
        | ErrorCode::IdempotencyConflict
        | ErrorCode::RevisionConflict
        | ErrorCode::LeaseExpired
        | ErrorCode::AlreadyCommitted => 5,
        _ => 10,
    }
}

fn err_response(err: ErrorDetail) -> IpcResponse {
    IpcResponse {
        ok: false,
        exit_code: exit_code_for_error(err.code),
        data: None,
        error: Some(err),
    }
}

fn infer_filename_for_url(
    parsed: &url::Url,
    media_id: Option<&str>,
    is_media_site: bool,
) -> String {
    if let Some(id) = media_id {
        return format!("youtube_{}.mp4", safe_file_stem(id));
    }
    if let Some(dy_id) = extract_douyin_video_id(parsed.as_str()) {
        return format!("douyin_{}.mp4", safe_file_stem(&dy_id));
    }
    let last_segment = parsed
        .path_segments()
        .and_then(|segments| segments.last().map(str::to_string))
        .filter(|segment| !segment.is_empty())
        .unwrap_or_else(|| "download.bin".to_string());
    let stem = safe_file_stem(&last_segment);
    if stem.contains('.') {
        stem
    } else if is_media_site {
        format!("{}.mp4", stem)
    } else {
        format!("{}.bin", stem)
    }
}

fn parse_optional_http_url(args: &serde_json::Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string)
}

fn parse_engine_mode(raw: Option<&str>) -> Result<DownloadEngineMode, IpcResponse> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("") | Some("auto") => Ok(DownloadEngineMode::Auto),
        Some("native") | Some("native_http") => Ok(DownloadEngineMode::NativeHttp),
        Some("ftp") | Some("native_ftp") => Ok(DownloadEngineMode::NativeFtp),
        Some("ytdlp") | Some("yt-dlp") => Ok(DownloadEngineMode::YtDlp),
        Some(other) => Err(IpcResponse::err(
            2,
            ErrorCode::InvalidRequest,
            format!("Unsupported engine '{}'; expected auto|native|ftp|ytdlp", other),
        )),
    }
}

impl RustCatchDesktopApp {
    fn active_task_count(&self) -> usize {
        self.coordinator
            .tasks
            .values()
            .filter(|t| {
                matches!(
                    t.state,
                    TaskState::Running | TaskState::Resolving | TaskState::Finishing
                )
            })
            .count()
    }

    pub fn sync_fast_ipc_snapshot(&self) {
        if let Some(ref srv) = self.ipc_server {
            srv.update_fast_snapshot(crate::control_ipc::FastReadSnapshot {
                pid: std::process::id(),
                task_count: self.coordinator.tasks.len(),
                active_tasks: self.active_task_count(),
                queue_running: self.queue_running,
                has_gui_frontend: self.has_gui_frontend,
            });
        }
    }

    pub fn attach_ipc_server(
        &mut self,
        data_dir: &Path,
        log_dir: &Path,
        on_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> std::io::Result<()> {
        self.ipc_wake_cb = on_wake.clone();
        let (server, rx) = ControlIpcServer::start(data_dir, log_dir, on_wake)?;
        self.ipc_server = Some(server);
        self.ipc_rx = Some(rx);
        self.sync_fast_ipc_snapshot();
        if self.lan_drop_enabled {
            let _ = self.apply_lan_drop_state(true, self.lan_drop_port, None);
        }
        Ok(())
    }

    fn try_spawn_async_ipc(&self, call: PendingIpcCall) -> Option<PendingIpcCall> {
        match call.request.command.as_str() {
            "media.formats" => {
                let Some(url) = call
                    .request
                    .args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Missing 'url'",
                    ));
                    return None;
                };
                let referer = call
                    .request
                    .args
                    .get("referer")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let worker = self.worker.clone();
                let net_mode = self.network_mode.clone();
                let proxy = self.proxy_url.clone();
                let cookies = self.ytdlp_cookies_file.clone();
                let cookies_browser = self.ytdlp_cookies_from_browser.clone();
                std::thread::spawn(move || {
                    let resp = match worker.probe_media_formats_blocking(
                        &url,
                        &net_mode,
                        proxy.as_deref(),
                        cookies.as_deref(),
                        cookies_browser.as_deref(),
                        referer.as_deref(),
                    ) {
                        Ok(res) => IpcResponse::ok(serde_json::to_value(res).unwrap_or_default()),
                        Err(err) => IpcResponse::err(10, ErrorCode::NetworkError, err),
                    };
                    let _ = call.reply_tx.send(resp);
                });
                None
            }
            "hf.inspect" => {
                let (target, inc, exc) = match self.resolve_hf_target_from_args(&call.request.args)
                {
                    Ok(v) => v,
                    Err(resp) => {
                        let _ = call.reply_tx.send(resp);
                        return None;
                    }
                };
                let token = self
                    .state_store
                    .as_ref()
                    .and_then(|s| crate::store::load_hf_token(s.root_dir()));
                let worker = self.worker.clone();
                let net_mode = self.network_mode.clone();
                let proxy = self.proxy_url.clone();
                std::thread::spawn(move || {
                    let resp = match worker.run_hf_inspect_blocking(
                        &target,
                        token.as_deref(),
                        &net_mode,
                        proxy.as_deref(),
                    ) {
                        Ok(list) => {
                            let files = mdm_tools::filter_hf_files(list, &inc, &exc);
                            let total_bytes: u64 = files.iter().map(|f| f.size_bytes).sum();
                            IpcResponse::ok(serde_json::json!({
                                "repo_id": target.repo_id,
                                "repo_type": target.repo_type.as_str(),
                                "revision": target.revision,
                                "endpoint": target.endpoint,
                                "file_count": files.len(),
                                "total_bytes": total_bytes,
                                "files": files,
                            }))
                        }
                        Err(err) => err_response(err),
                    };
                    let _ = call.reply_tx.send(resp);
                });
                None
            }
            "network.test" => {
                let args = &call.request.args;
                let mode_raw = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or(self.network_mode.as_str());
                if !matches!(mode_raw.trim(), "system" | "manual" | "direct" | "proxy") {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Invalid mode: expected system|manual|direct",
                    ));
                    return None;
                }
                let mode = mdm_engine::normalize_network_mode(mode_raw);
                let proxy = args
                    .get("proxy")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| self.proxy_url.clone());
                if mode == "manual" && proxy.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Manual network mode requires --proxy <url>",
                    ));
                    return None;
                }
                let target_url = args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(mdm_engine::DEFAULT_CONNECTIVITY_TEST_URL);
                let Ok(parsed_url) = url::Url::parse(target_url) else {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        format!(
                            "Invalid test URL '{}'",
                            mdm_ipc::redact_sensitive_url(target_url)
                        ),
                    ));
                    return None;
                };
                if !matches!(parsed_url.scheme(), "http" | "https") {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Invalid test URL (only http/https supported)",
                    ));
                    return None;
                }
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(5000)
                    .clamp(100, 15_000);
                let url_owned = parsed_url.to_string();
                let worker = self.worker.clone();
                let log_store = Arc::clone(&self.log_store);
                std::thread::spawn(move || {
                    let result = worker.run_network_test_blocking(
                        &mode,
                        proxy.as_deref(),
                        &url_owned,
                        timeout_ms,
                    );
                    log_store.append_daemon(
                        if result.ok { "info" } else { "error" },
                        "network_test",
                        &format!(
                            "mode={} proxy={} target={} ok={} status={:?} latency_ms={} err={:?}",
                            result.effective_mode,
                            result.redacted_proxy.as_deref().unwrap_or("none"),
                            result.target_url,
                            result.ok,
                            result.status_code,
                            result.latency_ms,
                            result.error
                        ),
                    );
                    let data = serde_json::to_value(&result).unwrap_or_default();
                    let resp = if result.ok {
                        IpcResponse::ok(data)
                    } else {
                        IpcResponse {
                            ok: false,
                            exit_code: 10,
                            data: Some(data),
                            error: Some(ErrorDetail {
                                code: ErrorCode::NetworkError,
                                message: result
                                    .error
                                    .unwrap_or_else(|| "Network connectivity test failed".to_string()),
                                retryable: true,
                                retry_after_ms: None,
                            }),
                        }
                    };
                    let _ = call.reply_tx.send(resp);
                });
                None
            }
            "zip.preview" => {
                let args = &call.request.args;
                let Some(raw_url) = args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .map(str::to_string)
                else {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Missing 'url'",
                    ));
                    return None;
                };
                let (mode, proxy) = match self.resolve_network_override(args) {
                    Ok(v) => v,
                    Err(r) => {
                        let _ = call.reply_tx.send(r);
                        return None;
                    }
                };
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(15_000)
                    .clamp(100, 60_000);
                let worker = self.worker.clone();
                let log_store = Arc::clone(&self.log_store);
                std::thread::spawn(move || {
                    let resp = match worker.run_zip_preview_blocking(
                        &raw_url,
                        &mode,
                        proxy.as_deref(),
                        timeout_ms,
                    ) {
                        Ok(preview) => {
                            log_store.append_daemon(
                                "info",
                                "zip_preview",
                                &format!(
                                    "url={} total={} fetched={} entries={} zip64={}",
                                    preview.url_redacted,
                                    preview.total_archive_bytes,
                                    preview.bytes_fetched,
                                    preview.entry_count,
                                    preview.is_zip64
                                ),
                            );
                            IpcResponse::ok(serde_json::to_value(preview).unwrap_or_default())
                        }
                        Err(err) => {
                            log_store.append_daemon(
                                "error",
                                "zip_preview",
                                &format!("{:?}: {}", err.code, err.message),
                            );
                            err_response(err)
                        }
                    };
                    let _ = call.reply_tx.send(resp);
                });
                None
            }
            "zip.extract" => {
                let args = &call.request.args;
                let Some(raw_url) = args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .map(str::to_string)
                else {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Missing 'url'",
                    ));
                    return None;
                };
                let Some(entry_name) = args
                    .get("entry")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    let _ = call.reply_tx.send(IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Missing 'entry'",
                    ));
                    return None;
                };
                let (mode, proxy) = match self.resolve_network_override(args) {
                    Ok(v) => v,
                    Err(r) => {
                        let _ = call.reply_tx.send(r);
                        return None;
                    }
                };
                let out_dir = args
                    .get("out_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(self.effective_download_dir()));
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30_000)
                    .clamp(100, 120_000);
                let worker = self.worker.clone();
                let log_store = Arc::clone(&self.log_store);
                std::thread::spawn(move || {
                    let resp = match worker.run_zip_extract_blocking(
                        &raw_url,
                        &entry_name,
                        &out_dir,
                        &mode,
                        proxy.as_deref(),
                        timeout_ms,
                    ) {
                        Ok(extracted) => {
                            log_store.append_daemon(
                                "info",
                                "zip_extract",
                                &format!(
                                    "url={} entry={} fetched={} out={} sha256={}",
                                    extracted.url_redacted,
                                    extracted.entry_name,
                                    extracted.compressed_bytes_fetched,
                                    extracted.output_path,
                                    extracted.sha256
                                ),
                            );
                            IpcResponse::ok(serde_json::to_value(extracted).unwrap_or_default())
                        }
                        Err(err) => {
                            log_store.append_daemon(
                                "error",
                                "zip_extract",
                                &format!("{:?}: {}", err.code, err.message),
                            );
                            err_response(err)
                        }
                    };
                    let _ = call.reply_tx.send(resp);
                });
                None
            }
            _ => Some(call),
        }
    }

    pub fn drain_ipc_requests(&mut self) -> bool {
        self.drain_aria2_rpc_calls();
        let calls: Vec<PendingIpcCall> = self
            .ipc_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for call in calls {
            let Some(call) = self.try_spawn_async_ipc(call) else {
                continue;
            };
            let (resp, should_shutdown) = self.handle_ipc_request(&call.request);
            let _ = call.reply_tx.send(resp);
            if should_shutdown {
                self.pending_shutdown = true;
            }
        }
        let lan_calls: Vec<PendingIpcCall> = self
            .lan_drop_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for call in lan_calls {
            let cmd = call.request.command.as_str();
            let base_allowed = matches!(
                cmd,
                "task.add"
                    | "task.list"
                    | "task.pause"
                    | "task.resume"
                    | "task.retry"
                    | "task.remove"
                    | "daemon.status"
            );
            let nas_allowed = self.lan_drop_nas_mode
                && matches!(
                    cmd,
                    "config.get"
                        | "network.set"
                        | "network.test"
                        | "cookies.sync"
                        | "cookies.clear"
                        | "doctor"
                );
            if !(base_allowed || nas_allowed) {
                let _ = call.reply_tx.send(IpcResponse::err(
                    4,
                    ErrorCode::PermissionDenied,
                    "Command is not permitted via LAN Web Drop",
                ));
                continue;
            }
            let Some(call) = self.try_spawn_async_ipc(call) else {
                continue;
            };
            let resp = self.handle_ipc_request(&call.request).0;
            let _ = call.reply_tx.send(resp);
        }
        self.sync_fast_ipc_snapshot();
        self.pending_shutdown
    }

    pub fn handle_ipc_request(&mut self, req: &IpcRequest) -> (IpcResponse, bool) {
        self.drain_worker_events();
        let args = &req.args;
        match req.command.as_str() {
            "task.add" => (self.ipc_task_add(args), false),
            "task.list" => (self.ipc_task_list(args), false),
            "task.show" => (self.ipc_task_show(args), false),
            "task.pause" => (self.ipc_task_control_op(args, ControlOp::Pause, "pause"), false),
            "task.resume" => (self.ipc_task_control_op(args, ControlOp::Resume, "resume"), false),
            "task.retry" => (self.ipc_task_control_op(args, ControlOp::Retry, "retry"), false),
            "task.cancel" => (self.ipc_task_control_op(args, ControlOp::Cancel, "cancel"), false),
            "task.edit" => (self.ipc_task_edit(args), false),
            "task.remove" => (self.ipc_task_remove(args), false),
            "task.delete_files" => (self.ipc_task_delete_files(args), false),
            "media.inspect" => (self.ipc_media_inspect(args), false),
            "media.formats" => (self.ipc_media_formats(args), false),
            "batch.add" => (self.ipc_batch_add(args), false),
            "batch.export" => {
                let tasks: Vec<TaskRecord> = self.coordinator.tasks.values().cloned().collect();
                let bundle = export_redacted_tasks(&tasks);
                (
                    IpcResponse::ok(serde_json::to_value(bundle).unwrap_or_default()),
                    false,
                )
            }
            "batch.import" => (self.ipc_batch_import(args), false),
            "queue.list" => (
                IpcResponse::ok(serde_json::json!({
                    "queue_running": self.queue_running,
                    "queues": ["main", "sync"],
                    "task_count": self.coordinator.tasks.len(),
                })),
                false,
            ),
            "queue.start" => {
                self.set_queue_running(true);
                (
                    IpcResponse::ok(serde_json::json!({ "queue_running": true })),
                    false,
                )
            }
            "queue.stop" => {
                self.set_queue_running(false);
                (
                    IpcResponse::ok(serde_json::json!({ "queue_running": false })),
                    false,
                )
            }
            "config.get" => (self.ipc_config_get(args), false),
            "config.set" => (self.ipc_config_set(args), false),
            "cookies.sync" => (self.ipc_cookies_sync(args), false),
            "cookies.clear" => (self.ipc_cookies_clear(), false),
            "lan_drop.status" => {
                let show_token = args
                    .get("show_token")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                (IpcResponse::ok(self.lan_drop_status_json(show_token)), false)
            }
            "lan_drop.enable" => {
                let port = match args.get("port") {
                    None | Some(serde_json::Value::Null) => self.lan_drop_port,
                    Some(v) => match v.as_u64() {
                        Some(p) if p <= u16::MAX as u64 => p as u16,
                        _ => {
                            return (
                                IpcResponse::err(
                                    2,
                                    ErrorCode::InvalidRequest,
                                    "Invalid port (expected 0..=65535)",
                                ),
                                false,
                            );
                        }
                    },
                };
                let bind_host = args
                    .get("bind_host")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Err(err) = self.apply_lan_drop_state(true, port, bind_host) {
                    (IpcResponse::err(10, ErrorCode::InternalError, err), false)
                } else {
                    (IpcResponse::ok(self.lan_drop_status_json(true)), false)
                }
            }
            "lan_drop.disable" => {
                let _ = self.apply_lan_drop_state(false, self.lan_drop_port, None);
                (IpcResponse::ok(self.lan_drop_status_json(false)), false)
            }
            "lan_drop.rotate_token" => match self.rotate_lan_drop_token() {
                Ok(_) => (IpcResponse::ok(self.lan_drop_status_json(true)), false),
                Err(err) => (IpcResponse::err(10, ErrorCode::InternalError, err), false),
            },
            "hf.inspect" => (self.ipc_hf_inspect(&req.args), false),
            "hf.add" => (self.ipc_hf_add(&req.args), false),
            "hf.token.set" => (self.ipc_hf_token_set(&req.args), false),
            "hf.token.clear" => (self.ipc_hf_token_clear(), false),
            "hf.token.status" => (self.ipc_hf_token_status(), false),
            "aria2.status" => (IpcResponse::ok(self.aria2_rpc_status_json()), false),
            "aria2.enable" => {
                let port = args
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.min(u16::MAX as u64) as u16)
                    .unwrap_or(self.aria2_rpc_port);
                let origins = args.get("allow_origin").and_then(|v| v.as_array()).map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                });
                match self.apply_aria2_rpc_state(true, port, origins) {
                    Ok(()) => {
                        let mut status = self.aria2_rpc_status_json();
                        if let Some(ref store) = self.state_store
                            && let Some(sec) = crate::store::load_aria2_secret(store.root_dir())
                            && let Some(map) = status.as_object_mut()
                        {
                            map.insert("secret".to_string(), serde_json::Value::String(sec));
                        }
                        (IpcResponse::ok(status), false)
                    }
                    Err(e) => (IpcResponse::err(10, ErrorCode::InternalError, e), false),
                }
            }
            "aria2.disable" => {
                let _ = self.apply_aria2_rpc_state(false, self.aria2_rpc_port, None);
                (IpcResponse::ok(self.aria2_rpc_status_json()), false)
            }
            "aria2.rotate_secret" => match self.rotate_aria2_rpc_secret() {
                Ok(new_sec) => {
                    let mut status = self.aria2_rpc_status_json();
                    if let Some(map) = status.as_object_mut() {
                        map.insert("secret".to_string(), serde_json::Value::String(new_sec));
                    }
                    (IpcResponse::ok(status), false)
                }
                Err(e) => (IpcResponse::err(10, ErrorCode::InternalError, e), false),
            },
            "aria2.origins_set" => {
                let origins: Vec<String> = args
                    .get("origins")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let running = self.aria2_rpc_server.is_some();
                match self.apply_aria2_rpc_state(running, self.aria2_rpc_port, Some(origins)) {
                    Ok(()) => (IpcResponse::ok(self.aria2_rpc_status_json()), false),
                    Err(e) => (IpcResponse::err(2, ErrorCode::InvalidRequest, e), false),
                }
            }
            "limit.get" => (
                IpcResponse::ok(serde_json::json!({
                    "global_rate_limit_bps": self.worker.global_rate_limit(),
                    "default_max_connections": self.default_max_connections,
                    "enable_high_concurrency_cap": self.enable_high_concurrency_cap,
                })),
                false,
            ),
            "limit.set" => {
                let Some(bps) = args.get("global_bps").and_then(|v| v.as_u64()) else {
                    return (
                        IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing integer global_bps"),
                        false,
                    );
                };
                self.worker.set_global_rate_limit(bps);
                self.persist_state();
                (
                    IpcResponse::ok(serde_json::json!({
                        "global_rate_limit_bps": self.worker.global_rate_limit()
                    })),
                    false,
                )
            }
            "network.get" => (
                IpcResponse::ok(serde_json::json!({
                    "network_mode": self.network_mode,
                    "proxy_url": self.proxy_url,
                })),
                false,
            ),
            "network.set" => (self.ipc_network_set(args), false),
            "network.test" => (self.ipc_network_test(args), false),
            "zip.preview" => (self.ipc_zip_preview(args), false),
            "zip.extract" => (self.ipc_zip_extract(args), false),
            "completion.get" => (self.ipc_completion_get(), false),
            "completion.set" => (self.ipc_completion_set(args), false),
            "completion.cancel_shutdown" => {
                self.cancel_shutdown_countdown();
                (self.ipc_completion_get(), false)
            }
            "grabber.run" => (self.ipc_grabber_run(args), false),
            "grabber.history" => (
                IpcResponse::ok(serde_json::json!({ "runs": self.grabber_history })),
                false,
            ),
            "sync.add" => (self.ipc_sync_add(args), false),
            "sync.list" => {
                let items: Vec<_> = self.sync_subscriptions.values().cloned().collect();
                (IpcResponse::ok(serde_json::json!({ "subscriptions": items })), false)
            }
            "sync.run" => (self.ipc_sync_run(args), false),
            "sync.remove" => (self.ipc_sync_remove(args), false),
            "ui.status" => (
                IpcResponse::ok(serde_json::json!({
                    "selected_category": self.selected_category,
                    "open_dialog": self.open_dialog.map(|d| format!("{:?}", d)),
                    "queue_running": self.queue_running,
                    "status_message": self.status_message,
                    "task_count": self.coordinator.tasks.len(),
                    "hidden_to_tray": self.hidden_to_tray,
                    "tray_active": self.tray_handle.as_ref().is_some_and(|t| t.is_active()),
                })),
                false,
            ),
            "ui.show" => {
                self.pending_show_window = true;
                self.pending_hide_window = false;
                self.startup_hide_frames_remaining = 0;
                self.hidden_to_tray = false;
                (
                    IpcResponse::ok(serde_json::json!({ "hidden_to_tray": false, "shown": true })),
                    false,
                )
            }
            "ui.hide" => {
                self.pending_hide_window = true;
                self.pending_show_window = false;
                self.hidden_to_tray = true;
                (
                    IpcResponse::ok(serde_json::json!({ "hidden_to_tray": true, "hidden": true })),
                    false,
                )
            }
            "ui.select_category" => {
                let Some(cat) = args.get("category").and_then(|v| v.as_str()) else {
                    return (
                        IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing category"),
                        false,
                    );
                };
                self.apply_action(AppAction::SelectCategory(cat.to_string()));
                (
                    IpcResponse::ok(serde_json::json!({ "selected_category": self.selected_category })),
                    false,
                )
            }
            "ui.open_dialog" => (self.ipc_ui_open_dialog(args), false),
            "ui.prompt_download" => (self.ipc_ui_prompt_download(args), false),
            "ui.close_dialog" => {
                self.apply_action(AppAction::CloseDialog);
                (IpcResponse::ok(serde_json::json!({ "open_dialog": null })), false)
            }
            "logs.list" => (self.ipc_logs_list(args), false),
            "logs.tail" => (self.ipc_logs_tail(args), false),
            "logs.path" => (self.ipc_logs_path(args), false),
            "logs.cleanup" => match self.log_store.run_retention_cleanup() {
                Ok(report) => (
                    IpcResponse::ok(serde_json::to_value(report).unwrap_or_default()),
                    false,
                ),
                Err(err) => (
                    IpcResponse::err(10, ErrorCode::InternalError, err.to_string()),
                    false,
                ),
            },
            "doctor" => (self.ipc_doctor(args), false),
            "daemon.status" => (
                IpcResponse::ok(serde_json::json!({
                    "pid": std::process::id(),
                    "task_count": self.coordinator.tasks.len(),
                    "active_tasks": self.active_task_count(),
                    "queue_running": self.queue_running,
                    "has_gui_frontend": self.has_gui_frontend,
                })),
                false,
            ),
            "daemon.stop" => {
                self.lan_drop_server = None;
                self.lan_drop_rx = None;
                for id in self.coordinator.tasks.keys().cloned().collect::<Vec<_>>() {
                    self.worker.cancel(&id);
                }
                self.persist_state();
                (
                    IpcResponse::ok(serde_json::json!({ "stopping": true })),
                    true,
                )
            }
            "pool.add" => (self.ipc_pool_add(args), false),
            "pool.list" => (IpcResponse::ok(self.pool_list_status()), false),
            "pool.remove" => (self.ipc_pool_remove(args), false),
            "pool.clear" => {
                let include_failed = args
                    .get("include_failed")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match self.pool_clear(include_failed) {
                    Ok(()) => (IpcResponse::ok(self.pool_list_status()), false),
                    Err(e) => (IpcResponse::err(10, ErrorCode::InternalError, e), false),
                }
            }
            "pool.config" => (self.ipc_pool_config(args), false),
            "pool.trigger" => {
                let max_count = args
                    .get("max_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1)
                    .clamp(1, 8) as usize;
                let dispatched = self.dispatch_pool_entries(max_count, true);
                let list: Vec<serde_json::Value> = dispatched
                    .into_iter()
                    .map(|(url, task_id)| serde_json::json!({ "url": url, "task_id": task_id }))
                    .collect();
                (
                    IpcResponse::ok(serde_json::json!({
                        "dispatched": list,
                        "status": self.pool_list_status(),
                    })),
                    false,
                )
            }
            "pool.requeue_failed" => match self.pool_requeue_failed() {
                Ok(res) => (
                    IpcResponse::ok(serde_json::json!({
                        "result": res,
                        "status": self.pool_list_status(),
                    })),
                    false,
                ),
                Err(e) => (IpcResponse::err(10, ErrorCode::InternalError, e), false),
            },
            other => (
                IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    format!("Unknown IPC command '{}'", other),
                ),
                false,
            ),
        }
    }

    fn ipc_task_add(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        if Self::looks_like_concatenated_url(raw_url) {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "URL appears to contain multiple concatenated links; clear and paste a single URL",
            );
        }
        let normalized_url = canonicalize_media_page_url(raw_url);
        let raw_url = normalized_url.as_str();
        let parsed = match url::Url::parse(raw_url) {
            Ok(u) if matches!(u.scheme(), "http" | "https" | "ftp" | "ftps" | "magnet") => u,
            Ok(u) if u.scheme().eq_ignore_ascii_case("sftp") => {
                return IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    "SFTP (SSH File Transfer Protocol) is not supported; use http/https/ftp/ftps",
                );
            }
            Ok(u) => {
                return IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    format!(
                        "Unsupported URL scheme '{}' (only http/https/ftp/ftps/magnet supported)",
                        u.scheme()
                    ),
                );
            }
            Err(_) => {
                return IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    "Invalid URL (only http/https/ftp/ftps/magnet supported)",
                );
            }
        };
        let engine_mode = match parse_engine_mode(args.get("engine").and_then(|v| v.as_str())) {
            Ok(m) => m,
            Err(r) => return r,
        };

        let max_height = args
            .get("max_height")
            .and_then(|v| v.as_u64())
            .map(|h| h as u32)
            .filter(|&h| h >= 144);
        let format_id = args
            .get("format_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let audio_only = args
            .get("audio_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let referer = args
            .get("referer")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let audio_url = parse_optional_http_url(args, "audio_url");
        let to_pool = args.get("to_pool").and_then(|v| v.as_bool()).unwrap_or(false);
        let immediate = args.get("immediate").and_then(|v| v.as_bool()).unwrap_or(false);
        let is_mcp = args.get("caller_origin").and_then(|v| v.as_str()) == Some("mcp");
        if to_pool || (is_mcp && self.download_pool_config.ai_auto_pool && !immediate) {
            let entry = crate::pool::PoolEntryMeta {
                url: raw_url.to_string(),
                filename: args
                    .get("filename")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                out_dir: args
                    .get("out_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                category: args
                    .get("category")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                referer: referer.clone(),
                max_height,
                format_id: format_id.clone(),
                audio_only,
                source: if is_mcp { "mcp".to_string() } else { "cli".to_string() },
                added_at_utc: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            };
            let paths = self.pool_paths();
            return match self.pool_add_entries(vec![entry]) {
                Ok(res) => IpcResponse::ok(serde_json::json!({
                    "pooled": true,
                    "pool_file": paths.pool_file.to_string_lossy(),
                    "url": raw_url,
                    "added_count": res.added_count,
                    "skipped_duplicates": res.skipped_duplicates,
                    "pool_size": res.pool_size,
                    "interval_seconds": self.download_pool_config.interval_seconds,
                    "schedule_enabled": self.download_pool_config.enabled,
                })),
                Err(e) => IpcResponse::err(10, ErrorCode::InternalError, e),
            };
        }

        let yt_identity = extract_youtube_identity(raw_url);
        let media_id = yt_identity.as_ref().map(|(_, id)| id.clone());
        let has_explicit_quality =
            max_height.is_some() || format_id.is_some() || audio_only;
        let prelim_routed = select_download_engine(raw_url, None, engine_mode);
        let media_intent = if audio_url.is_some() {
            if audio_only {
                Some(crate::ui::build_media_intent_from_selection(None, None, true))
            } else {
                None
            }
        } else if media_id.is_some() || has_explicit_quality || prelim_routed == "ytdlp" {
            Some(crate::ui::build_media_intent_from_selection(
                max_height,
                format_id.as_deref(),
                audio_only,
            ))
        } else {
            None
        };
        let routed_engine = if audio_url.is_some() {
            "native_dash"
        } else {
            select_download_engine(raw_url, media_intent.as_ref(), engine_mode)
        };
        let is_media_site = media_id.is_some() || routed_engine == "ytdlp" || routed_engine == "native_dash";

        let file_name = args
            .get("filename")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if parsed.scheme().eq_ignore_ascii_case("magnet") {
                    return "magnet_download.torrent".to_string();
                }
                let mut base =
                    infer_filename_for_url(&parsed, media_id.as_deref(), is_media_site);
                if audio_only && let Some((stem, _)) = base.rsplit_once('.') {
                    base = format!("{}.m4a", stem);
                }
                base
            });

        if let Err(err) = sanitize_file_name(&file_name) {
            return err_response(err);
        }

        let directory_ref = args
            .get("out_dir")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| Some(self.effective_download_dir()));

        let queue_id = args
            .get("queue")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("main")
            .to_string();

        let source = if routed_engine == "bittorrent" {
            SourceSpec::BitTorrent {
                source: raw_url.to_string(),
                seed_ratio_limit: Some(0.0),
                max_upload_bps: Some(0),
            }
        } else if routed_engine == "huggingface" {
            let Some(target) = mdm_tools::parse_hf_target(raw_url, &self.hf_endpoint) else {
                return IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    format!("Invalid Hugging Face URL/repo: {}", raw_url),
                );
            };
            SourceSpec::HuggingFace {
                repo_id: target.repo_id,
                repo_type: target.repo_type.as_str().to_string(),
                revision: target.revision,
                endpoint: target.endpoint,
                include_globs: Vec::new(),
                exclude_globs: Vec::new(),
            }
        } else if matches!(routed_engine, "native_http" | "native_ftp" | "native_dash") {
            SourceSpec::DirectHttp {
                url: raw_url.to_string(),
                page_url: None,
                method: "GET".to_string(),
                replayability: Replayability::KnownReplayable,
                replayability_evidence_ref: Some("cli_manual_add".to_string()),
            }
        } else {
            SourceSpec::PageUrl {
                url: raw_url.to_string(),
                page_url: Some(raw_url.to_string()),
                platform_media_id: media_id,
            }
        };

        let output = OutputPolicy {
            directory_policy: DirectoryPolicy::UserSelected,
            file_name_hint: file_name.clone(),
            directory_ref,
            queue_id: Some(queue_id),
            collision: CollisionPolicy::Rename,
        };

        let caller = cli_caller();
        let request_id = format!("cli-add-{}", Uuid::new_v4());
        let idempotency_key = args
            .get("idempotency_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("cli-add:{}", request_id));

        let resp = self.coordinator.add_task(
            &caller,
            &request_id,
            &idempotency_key,
            &source,
            output,
            None,
            self.network_mode.clone(),
            media_intent,
        );
        if let Some(err) = resp.error {
            return err_response(err);
        }
        let task_id = resp.task_id.unwrap_or_default();
        if let Some(rec) = self.coordinator.tasks.get_mut(&task_id) {
            rec.referer = referer;
            rec.audio_url = audio_url.clone();
            if let Some(cat) = args
                .get("category")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                rec.category = cat.to_string();
            } else {
                rec.category = crate::model::infer_category_with_rules(
                    &file_name,
                    is_media_site && !audio_only,
                    &self.category_rules,
                );
            }
        }

        let start_now = args
            .get("start_now")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let max_conns = args
            .get("connections")
            .and_then(|v| v.as_u64())
            .map(|n| (n as u8).clamp(1, 32))
            .unwrap_or_else(|| self.default_max_connections.clamp(1, 32));

        if start_now {
            let rev = self
                .coordinator
                .tasks
                .get(&task_id)
                .map(|t| t.revision)
                .unwrap_or(1);
            let ctrl_req = format!("cli-start-{}", Uuid::new_v4());
            let ctrl = self.coordinator.control_task(
                &caller,
                &ctrl_req,
                &task_id,
                rev,
                ControlOp::Resume,
                now_epoch_ms(),
            );
            if let Some(err) = ctrl.error {
                return err_response(err);
            }
            if let Some(task) = self.coordinator.tasks.get(&task_id) {
                if let Some(attempt_id) = task.attempt_id.clone() {
                    self.worker.start(StartRequest {
                        task_id: task.task_id.clone(),
                        attempt_id,
                        page_url: task.worker_source_url.clone(),
                        file_name_hint: task.output.file_name_hint.clone(),
                        output_dir: task.output.directory_ref.clone(),
                        media_intent: task.media_intent.clone(),
                        engine_mode: if task.source_kind == "huggingface" {
                            DownloadEngineMode::HuggingFace
                        } else {
                            engine_mode
                        },
                        max_connections: max_conns,
                        network_mode: self.network_mode.clone(),
                        proxy_url: self.proxy_url.clone(),
                        ytdlp_cookies_file: self.ytdlp_cookies_file.clone(),
                        ytdlp_cookies_from_browser: self.ytdlp_cookies_from_browser.clone(),
                        referer: task.referer.clone(),
                        audio_url: task.audio_url.clone(),
                        hf_source: task.hf_source.clone(),
                        hf_sub_files: task.hf_sub_files.clone(),
                        hf_token: if task.source_kind == "huggingface" {
                            self.state_store
                                .as_ref()
                                .and_then(|s| crate::store::load_hf_token(s.root_dir()))
                        } else {
                            None
                        },
                    });
                }
            }
            self.queue_running = true;
        }
        self.persist_task_upsert(&task_id);

        let (snap, resolved_cat) = match self.coordinator.tasks.get(&task_id) {
            Some(t) => (Some(t.to_snapshot()), Some(t.category.clone())),
            None => (None, None),
        };
        IpcResponse::ok(serde_json::json!({
            "task_id": task_id,
            "engine": routed_engine,
            "category": resolved_cat,
            "snapshot": snap,
        }))
    }

    fn ipc_task_list(&self, args: &serde_json::Value) -> IpcResponse {
        let category = args.get("category").and_then(|v| v.as_str());
        let state_filter = args
            .get("state")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase());
        let queue_filter = args.get("queue").and_then(|v| v.as_str());
        let search = args
            .get("search")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase());
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(200)
            .clamp(1, 2000) as usize;

        let mut items = Vec::new();
        for task in self.coordinator.tasks.values() {
            if let Some(cat) = category {
                if !task_matches_category(task, cat) {
                    continue;
                }
            }
            if let Some(ref st) = state_filter {
                let actual = format!("{:?}", task.state).to_ascii_lowercase();
                if &actual != st {
                    continue;
                }
            }
            if let Some(q) = queue_filter {
                if task.queue_id != q {
                    continue;
                }
            }
            if let Some(ref q) = search {
                let hay = format!(
                    "{} {} {}",
                    task.task_id, task.output.file_name_hint, task.source_display
                )
                .to_ascii_lowercase();
                if !hay.contains(q) {
                    continue;
                }
            }
            items.push(serde_json::json!({
                "snapshot": task.to_snapshot(),
                "category": task.category,
                "queue_id": task.queue_id,
                "speed_bps": task.speed_bps,
                "output_dir": task.output.directory_ref,
                "created_at_utc": task.created_at_utc,
            }));
            if items.len() >= limit {
                break;
            }
        }
        IpcResponse::ok(serde_json::json!({
            "items": items,
            "total": self.coordinator.tasks.len(),
        }))
    }

    fn ipc_task_show(&self, args: &serde_json::Value) -> IpcResponse {
        let Some(task_id) = args.get("task_id").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'task_id'");
        };
        let Some(task) = self.coordinator.tasks.get(task_id) else {
            return IpcResponse::err(10, ErrorCode::NotFound, format!("Task not found: {}", task_id));
        };
        IpcResponse::ok(serde_json::json!({
            "snapshot": task.to_snapshot(),
            "category": task.category,
            "queue_id": task.queue_id,
            "output_dir": task.output.directory_ref,
            "speed_bps": task.speed_bps,
            "owned_artifact_paths": task.owned_artifact_paths,
            "created_at_utc": task.created_at_utc,
            "error_code": task.error_code,
            "reason": task.reason,
        }))
    }

    fn ipc_task_control_op(
        &mut self,
        args: &serde_json::Value,
        op: ControlOp,
        label: &str,
    ) -> IpcResponse {
        let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
        let ids: Vec<String> = if all {
            self.coordinator
                .tasks
                .values()
                .filter(|t| match op {
                    ControlOp::Pause => matches!(
                        t.state,
                        TaskState::Running | TaskState::Resolving | TaskState::Finishing
                    ),
                    ControlOp::Resume => {
                        matches!(t.state, TaskState::Paused | TaskState::Queued | TaskState::Failed)
                    }
                    _ => !t.state.is_terminal(),
                })
                .map(|t| t.task_id.clone())
                .collect()
        } else if let Some(tid) = args.get("task_id").and_then(|v| v.as_str()) {
            if !self.coordinator.tasks.contains_key(tid) {
                return IpcResponse::err(10, ErrorCode::NotFound, format!("Task not found: {}", tid));
            }
            vec![tid.to_string()]
        } else {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                format!("'{}' requires <task_id> or --all", label),
            );
        };

        let caller = cli_caller();
        let now = now_epoch_ms();
        let mut updated = Vec::new();
        for id in ids {
            let Some(rev) = self.coordinator.tasks.get(&id).map(|t| t.revision) else {
                continue;
            };
            let req_id = format!("cli-{}-{}", label, Uuid::new_v4());
            let resp = self
                .coordinator
                .control_task(&caller, &req_id, &id, rev, op, now);
            if let Some(err) = resp.error {
                if !all {
                    return err_response(err);
                }
                continue;
            }
            if matches!(op, ControlOp::Pause | ControlOp::Cancel) {
                self.worker.cancel(&id);
            } else if matches!(op, ControlOp::Resume | ControlOp::Retry) {
                self.start_task_worker(&id);
            }
            if let Some(task) = self.coordinator.tasks.get(&id) {
                updated.push(task.to_snapshot());
            }
        }
        let changed_ids: Vec<String> = updated.iter().map(|s| s.task_id.clone()).collect();
        self.persist_tasks_upsert(&changed_ids);
        IpcResponse::ok(serde_json::json!({
            "operation": label,
            "updated": updated,
        }))
    }

    fn ipc_task_edit(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(task_id) = args.get("task_id").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'task_id'");
        };
        if let Some(fname) = args.get("filename").and_then(|v| v.as_str()) {
            if let Err(err) = sanitize_file_name(fname) {
                return err_response(err);
            }
        }
        let Some(task) = self.coordinator.tasks.get_mut(task_id) else {
            return IpcResponse::err(10, ErrorCode::NotFound, format!("Task not found: {}", task_id));
        };
        if let Some(fname) = args.get("filename").and_then(|v| v.as_str()) {
            let trimmed = fname.trim().to_string();
            task.category = crate::model::infer_category_with_rules(
                &trimmed,
                task.media_intent.is_some(),
                &self.category_rules,
            );
            task.output.file_name_hint = trimmed;
        }
        if let Some(dir) = args.get("out_dir").and_then(|v| v.as_str()) {
            task.output.directory_ref = Some(dir.trim().to_string());
        }
        if let Some(q) = args.get("queue").and_then(|v| v.as_str()) {
            task.queue_id = q.trim().to_string();
            task.output.queue_id = Some(q.trim().to_string());
        }
        task.revision += 1;
        let tid_owned = task.task_id.clone();
        let snap = task.to_snapshot();
        self.persist_task_upsert(&tid_owned);
        IpcResponse::ok(serde_json::json!({ "snapshot": snap }))
    }

    fn ipc_task_remove(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(task_id) = args.get("task_id").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'task_id'");
        };
        let Some(rev) = self.coordinator.tasks.get(task_id).map(|t| t.revision) else {
            return IpcResponse::err(10, ErrorCode::NotFound, format!("Task not found: {}", task_id));
        };
        self.worker.cancel(task_id);
        let caller = cli_caller();
        let req_id = format!("cli-rm-{}", Uuid::new_v4());
        let resp = self.coordinator.control_task(
            &caller,
            &req_id,
            task_id,
            rev,
            ControlOp::RemoveRecord,
            now_epoch_ms(),
        );
        if let Some(err) = resp.error {
            return err_response(err);
        }
        self.selected_task_ids.retain(|id| id != task_id);
        self.persist_task_remove(task_id);
        IpcResponse::ok(serde_json::json!({
            "removed_task_id": task_id,
            "files_deleted": false,
        }))
    }

    fn ipc_task_delete_files(&mut self, args: &serde_json::Value) -> IpcResponse {
        let confirmed = args
            .get("confirm_delete_files")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !confirmed {
            return IpcResponse::err(
                4,
                ErrorCode::PermissionDenied,
                "Refusing physical file deletion: pass --confirm-delete-files explicitly",
            );
        }
        let Some(task_id) = args.get("task_id").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'task_id'");
        };
        let Some(task) = self.coordinator.tasks.get(task_id) else {
            return IpcResponse::err(10, ErrorCode::NotFound, format!("Task not found: {}", task_id));
        };
        let rev = task.revision;
        let deleted_paths = task.owned_artifact_paths.clone();
        self.worker.cancel(task_id);
        let caller = cli_caller();
        let del_resp = self.coordinator.control_task(
            &caller,
            &format!("cli-delfiles-{}", Uuid::new_v4()),
            task_id,
            rev,
            ControlOp::DeleteFiles,
            now_epoch_ms(),
        );
        if let Some(err) = del_resp.error {
            return err_response(err);
        }
        let next_rev = self
            .coordinator
            .tasks
            .get(task_id)
            .map(|t| t.revision)
            .unwrap_or(rev + 1);
        let rm_resp = self.coordinator.control_task(
            &caller,
            &format!("cli-rmrec-{}", Uuid::new_v4()),
            task_id,
            next_rev,
            ControlOp::RemoveRecord,
            now_epoch_ms(),
        );
        if let Some(err) = rm_resp.error {
            return err_response(err);
        }
        self.selected_task_ids.retain(|id| id != task_id);
        self.persist_task_remove(task_id);
        IpcResponse::ok(serde_json::json!({
            "removed_task_id": task_id,
            "deleted_paths": deleted_paths,
        }))
    }

    fn ipc_media_inspect(&self, args: &serde_json::Value) -> IpcResponse {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        let Ok(parsed) = url::Url::parse(raw_url) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Invalid URL");
        };
        let yt = extract_youtube_identity(raw_url);
        let media_id = yt.as_ref().map(|(_, id)| id.clone());
        let intent = media_id.as_ref().map(|_| default_media_intent());
        let engine = select_download_engine(raw_url, intent.as_ref(), DownloadEngineMode::Auto);
        let suggested =
            infer_filename_for_url(&parsed, media_id.as_deref(), media_id.is_some() || engine == "ytdlp");
        IpcResponse::ok(serde_json::json!({
            "url_redacted": crate::site_log::LogRedactor::redact_url(raw_url),
            "routed_engine": engine,
            "youtube_identity": yt,
            "suggested_filename": suggested,
            "media_intent": intent,
        }))
    }

    fn ipc_media_formats(&self, args: &serde_json::Value) -> IpcResponse {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        if raw_url.is_empty() {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        }
        let referer = args
            .get("referer")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match self.worker.probe_media_formats_blocking(
            raw_url,
            &self.network_mode,
            self.proxy_url.as_deref(),
            self.ytdlp_cookies_file.as_deref(),
            self.ytdlp_cookies_from_browser.as_deref(),
            referer,
        ) {
            Ok(res) => IpcResponse::ok(serde_json::to_value(res).unwrap_or_default()),
            Err(err) => IpcResponse::err(10, ErrorCode::NetworkError, err),
        }
    }

    fn ipc_batch_add(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(arr) = args.get("urls").and_then(|v| v.as_array()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'urls' array");
        };
        let lines: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        let parsed = match parse_batch_urls(&lines, 500) {
            Ok(p) => p,
            Err(err) => return err_response(err),
        };
        let queue = args
            .get("queue")
            .and_then(|v| v.as_str())
            .unwrap_or("main")
            .to_string();
        let start_now = args
            .get("start_now")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut added_ids = Vec::new();
        for item in &parsed {
            if let Some(ref url) = item.valid_url {
                let req_args = serde_json::json!({
                    "url": url,
                    "queue": queue,
                    "start_now": start_now,
                });
                let resp = self.ipc_task_add(&req_args);
                if resp.ok {
                    if let Some(tid) = resp
                        .data
                        .as_ref()
                        .and_then(|d| d.get("task_id"))
                        .and_then(|v| v.as_str())
                    {
                        added_ids.push(tid.to_string());
                    }
                }
            }
        }
        IpcResponse::ok(serde_json::json!({
            "validated": parsed,
            "added_task_ids": added_ids,
        }))
    }

    fn ipc_batch_import(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(tasks_val) = args.get("tasks") else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'tasks' array");
        };
        let Ok(records) = serde_json::from_value::<Vec<TaskRecord>>(tasks_val.clone()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Invalid TaskRecord array");
        };
        let mut imported = 0usize;
        for mut rec in records {
            if self.coordinator.tasks.contains_key(&rec.task_id) {
                continue;
            }
            if !rec.state.is_terminal() {
                rec.state = TaskState::Queued;
                rec.attempt_id = None;
            }
            rec.context_ref = None;
            self.coordinator.tasks.insert(rec.task_id.clone(), rec);
            imported += 1;
        }
        self.persist_state();
        IpcResponse::ok(serde_json::json!({ "imported": imported }))
    }

    fn ipc_hf_token_status(&self) -> IpcResponse {
        let configured = self
            .state_store
            .as_ref()
            .is_some_and(|s| crate::store::has_hf_token(s.root_dir()));
        IpcResponse::ok(serde_json::json!({
            "configured": configured,
            "endpoint": self.hf_endpoint,
        }))
    }

    fn ipc_hf_token_set(&self, args: &serde_json::Value) -> IpcResponse {
        let Some(ref store) = self.state_store else {
            return IpcResponse::err(10, ErrorCode::InternalError, "State store unavailable");
        };
        let Some(tok) = args
            .get("token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing non-empty token");
        };
        match crate::store::save_hf_token(store.root_dir(), tok) {
            Ok(()) => IpcResponse::ok(serde_json::json!({ "configured": true })),
            Err(e) => IpcResponse::err(10, ErrorCode::InternalError, e),
        }
    }

    fn ipc_hf_token_clear(&self) -> IpcResponse {
        let Some(ref store) = self.state_store else {
            return IpcResponse::err(10, ErrorCode::InternalError, "State store unavailable");
        };
        match crate::store::clear_hf_token(store.root_dir()) {
            Ok(()) => IpcResponse::ok(serde_json::json!({ "configured": false })),
            Err(e) => IpcResponse::err(10, ErrorCode::InternalError, e),
        }
    }

    fn resolve_hf_target_from_args(
        &self,
        args: &serde_json::Value,
    ) -> Result<(mdm_tools::HfTarget, Vec<String>, Vec<String>), IpcResponse> {
        let raw = args
            .get("repo_or_url")
            .or_else(|| args.get("url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing repo_or_url")
            })?;
        let endpoint_override = args
            .get("endpoint")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let default_ep = endpoint_override.unwrap_or(&self.hf_endpoint);
        let mut target = mdm_tools::parse_hf_target(raw, default_ep).ok_or_else(|| {
            IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                format!("Invalid Hugging Face target '{}'", raw),
            )
        })?;
        if let Some(ep) = endpoint_override {
            target.endpoint = mdm_tools::validate_hf_endpoint(ep)
                .map_err(|e| IpcResponse::err(2, e.code, e.message))?;
        }
        if let Some(rt) = args.get("repo_type").and_then(|v| v.as_str())
            && !rt.trim().is_empty()
        {
            target.repo_type = mdm_tools::HfRepoType::parse_str(rt);
        }
        if let Some(rev) = args.get("rev").or_else(|| args.get("revision")).and_then(|v| v.as_str())
            && !rev.trim().is_empty()
        {
            target.revision = rev.trim().to_string();
        }
        let read_globs = |key: &str| -> Vec<String> {
            args.get(key)
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok((target, read_globs("include"), read_globs("exclude")))
    }

    fn ipc_hf_inspect(&self, args: &serde_json::Value) -> IpcResponse {
        let (target, inc, exc) = match self.resolve_hf_target_from_args(args) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let token = self
            .state_store
            .as_ref()
            .and_then(|s| crate::store::load_hf_token(s.root_dir()));
        let fetched = self.worker.run_hf_inspect_blocking(
            &target,
            token.as_deref(),
            &self.network_mode,
            self.proxy_url.as_deref(),
        );
        let files = match fetched {
            Ok(list) => mdm_tools::filter_hf_files(list, &inc, &exc),
            Err(err) => return err_response(err),
        };
        let total_bytes: u64 = files.iter().map(|f| f.size_bytes).sum();
        IpcResponse::ok(serde_json::json!({
            "repo_id": target.repo_id,
            "repo_type": target.repo_type.as_str(),
            "revision": target.revision,
            "endpoint": target.endpoint,
            "file_count": files.len(),
            "total_bytes": total_bytes,
            "files": files,
        }))
    }

    fn ipc_hf_add(&mut self, args: &serde_json::Value) -> IpcResponse {
        let (target, inc, exc) = match self.resolve_hf_target_from_args(args) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let to_pool = args.get("to_pool").and_then(|v| v.as_bool()).unwrap_or(false);
        let immediate = args.get("immediate").and_then(|v| v.as_bool()).unwrap_or(false);
        let is_mcp = args.get("caller_origin").and_then(|v| v.as_str()) == Some("mcp");
        if to_pool || (is_mcp && self.download_pool_config.ai_auto_pool && !immediate) {
            let hf_url = format!("hf://{}", target.repo_id);
            let entry = crate::pool::PoolEntryMeta {
                url: hf_url.clone(),
                out_dir: args
                    .get("out_dir")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                source: if is_mcp { "mcp".to_string() } else { "cli".to_string() },
                added_at_utc: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            };
            let paths = self.pool_paths();
            return match self.pool_add_entries(vec![entry]) {
                Ok(res) => IpcResponse::ok(serde_json::json!({
                    "pooled": true,
                    "pool_file": paths.pool_file.to_string_lossy(),
                    "url": hf_url,
                    "added_count": res.added_count,
                    "skipped_duplicates": res.skipped_duplicates,
                    "pool_size": res.pool_size,
                    "interval_seconds": self.download_pool_config.interval_seconds,
                    "schedule_enabled": self.download_pool_config.enabled,
                })),
                Err(e) => IpcResponse::err(10, ErrorCode::InternalError, e),
            };
        }
        let caller = cli_caller();
        let req_id = format!("hf-add-{}", Uuid::new_v4());
        let idem_key = args
            .get("idempotency_key")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("hf-{}-{}", target.repo_id, Uuid::new_v4()));
        let dir_ref = args
            .get("out_dir")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| Some(self.effective_download_dir()));
        let queue_id = args
            .get("queue")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("main")
            .to_string();
        let hint = target.repo_id.replace('/', "__");
        let source = SourceSpec::HuggingFace {
            repo_id: target.repo_id.clone(),
            repo_type: target.repo_type.as_str().to_string(),
            revision: target.revision.clone(),
            endpoint: target.endpoint.clone(),
            include_globs: inc,
            exclude_globs: exc,
        };
        let output = OutputPolicy {
            directory_policy: DirectoryPolicy::UserSelected,
            file_name_hint: hint,
            directory_ref: dir_ref,
            queue_id: Some(queue_id),
            collision: CollisionPolicy::Overwrite,
        };
        let resp = self.coordinator.add_task(
            &caller,
            &req_id,
            &idem_key,
            &source,
            output,
            None,
            format!("{}-profile", self.network_mode),
            None,
        );
        if let Some(err) = resp.error {
            return err_response(err);
        }
        let Some(task_id) = resp.task_id else {
            return IpcResponse::err(10, ErrorCode::InternalError, "Missing task_id");
        };
        let start_now = args
            .get("start_now")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let max_conns = args
            .get("connections")
            .and_then(|v| v.as_u64())
            .map(|n| (n as u8).clamp(1, 32))
            .unwrap_or_else(|| self.default_max_connections.clamp(1, 32));
        if start_now {
            let rev = self
                .coordinator
                .tasks
                .get(&task_id)
                .map(|t| t.revision)
                .unwrap_or(1);
            let ctrl = self.coordinator.control_task(
                &caller,
                &format!("hf-start-{}", Uuid::new_v4()),
                &task_id,
                rev,
                ControlOp::Resume,
                now_epoch_ms(),
            );
            if let Some(err) = ctrl.error {
                return err_response(err);
            }
            if let Some(task) = self.coordinator.tasks.get(&task_id)
                && let Some(attempt_id) = task.attempt_id.clone()
            {
                let token = self
                    .state_store
                    .as_ref()
                    .and_then(|s| crate::store::load_hf_token(s.root_dir()));
                self.worker.start(StartRequest {
                    task_id: task.task_id.clone(),
                    attempt_id,
                    page_url: task.worker_source_url.clone(),
                    file_name_hint: task.output.file_name_hint.clone(),
                    output_dir: task.output.directory_ref.clone(),
                    media_intent: None,
                    engine_mode: DownloadEngineMode::HuggingFace,
                    max_connections: max_conns,
                    network_mode: self.network_mode.clone(),
                    proxy_url: self.proxy_url.clone(),
                    ytdlp_cookies_file: None,
                    ytdlp_cookies_from_browser: None,
                    referer: None,
                    audio_url: None,
                    hf_source: task.hf_source.clone(),
                    hf_sub_files: task.hf_sub_files.clone(),
                    hf_token: token,
                });
            }
            self.queue_running = true;
        }
        self.persist_state();
        let snap = self.coordinator.tasks.get(&task_id).map(|t| t.to_snapshot());
        IpcResponse::ok(serde_json::json!({
            "task_id": task_id,
            "engine": "huggingface",
            "snapshot": snap,
        }))
    }

    fn ipc_config_get(&self, args: &serde_json::Value) -> IpcResponse {
        let full = serde_json::json!({
            "close_to_tray": self.close_to_tray,
            "default_download_dir": self.effective_download_dir(),
            "default_max_connections": self.default_max_connections,
            "enable_high_concurrency_cap": self.enable_high_concurrency_cap,
            "hf_endpoint": self.hf_endpoint,
            "network_mode": self.network_mode,
            "proxy_url": self.proxy_url,
            "ytdlp_cookies_file": self.ytdlp_cookies_file,
            "ytdlp_cookies_from_browser": self.ytdlp_cookies_from_browser,
            "global_rate_limit_bps": self.worker.global_rate_limit(),
            "use_system_cjk_font": self.use_system_cjk_font,
            "theme_mode": self.theme_mode.as_str(),
            "launch_at_startup": self.launch_at_startup,
            "clipboard_monitor_enabled": self.clipboard_monitor_enabled,
            "browser_auto_start_without_dialog": self.browser_auto_start_without_dialog,
            "lan_drop_enabled": self.lan_drop_enabled,
            "lan_drop_port": self.lan_drop_port,
            "category_rules": self.category_rules,
        });
        if let Some(key) = args.get("key").and_then(|v| v.as_str()) {
            if let Some(suffix) = key.strip_prefix("category_rules.") {
                let Some(canonical) = crate::model::resolve_category_rule_alias(suffix) else {
                    return IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        format!("Unknown category rule '{}'", suffix),
                    );
                };
                let val = self.category_rules.get(canonical).cloned().unwrap_or_default();
                return IpcResponse::ok(serde_json::json!({ "key": key, "value": val }));
            }
            let Some(val) = full.get(key) else {
                return IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    format!("Unknown config key '{}'", key),
                );
            };
            IpcResponse::ok(serde_json::json!({ "key": key, "value": val }))
        } else {
            IpcResponse::ok(full)
        }
    }

    fn ipc_config_set(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(key) = args.get("key").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'key'");
        };
        let Some(raw_val) = args.get("value").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'value'");
        };
        match key {
            "close_to_tray" => match raw_val.parse::<bool>() {
                Ok(b) => self.close_to_tray = b,
                Err(_) => {
                    return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected true|false")
                }
            },
            "default_download_dir" => {
                self.default_download_dir = if raw_val.trim().is_empty() {
                    None
                } else {
                    Some(raw_val.trim().to_string())
                };
            }
            "default_max_connections" => match raw_val.parse::<u8>() {
                Ok(n) => self.default_max_connections = n.clamp(1, 32),
                Err(_) => return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected 1..32"),
            },
            "enable_high_concurrency_cap" => match raw_val {
                "true" | "1" => self.enable_high_concurrency_cap = true,
                "false" | "0" => {
                    self.enable_high_concurrency_cap = false;
                    self.default_max_connections = self.default_max_connections.clamp(1, 16);
                }
                _ => {
                    return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected true|false")
                }
            },
            "global_rate_limit_bps" => match raw_val.parse::<u64>() {
                Ok(bps) => self.worker.set_global_rate_limit(bps),
                Err(_) => return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected u64"),
            },
            "network_mode" => match raw_val {
                "system" | "manual" | "direct" => self.network_mode = raw_val.to_string(),
                _ => {
                    return IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Expected system|manual|direct",
                    )
                }
            },
            "proxy_url" => {
                self.proxy_url = if raw_val.trim().is_empty() {
                    None
                } else {
                    Some(mdm_engine::normalize_proxy_url_for_remote_dns(raw_val))
                };
            }
            "hf_endpoint" => match mdm_tools::validate_hf_endpoint(raw_val) {
                Ok(ep) => {
                    self.hf_endpoint = ep.clone();
                    self.options_hf_endpoint = ep;
                }
                Err(err) => return IpcResponse::err(2, err.code, err.message),
            },
            "ytdlp_cookies_file" => {
                let cleaned = raw_val.trim();
                self.ytdlp_cookies_file = if cleaned.is_empty()
                    || cleaned.eq_ignore_ascii_case("clear")
                    || cleaned.eq_ignore_ascii_case("none")
                {
                    None
                } else {
                    Some(cleaned.to_string())
                };
                self.options_ytdlp_cookies_file =
                    self.ytdlp_cookies_file.clone().unwrap_or_default();
                self.worker.clear_format_probe_cache();
            }
            "ytdlp_cookies_from_browser" => {
                let cleaned = raw_val.trim();
                if cleaned.is_empty()
                    || cleaned.eq_ignore_ascii_case("clear")
                    || cleaned.eq_ignore_ascii_case("none")
                {
                    self.ytdlp_cookies_from_browser = None;
                } else {
                    let Some(browser) = mdm_tools::validate_cookies_browser(cleaned) else {
                        return IpcResponse::err(
                            2,
                            ErrorCode::InvalidRequest,
                            "Expected one of chrome|edge|firefox|brave|chromium|opera|vivaldi|safari|clear",
                        );
                    };
                    self.ytdlp_cookies_from_browser = Some(browser.to_string());
                }
                self.options_ytdlp_cookies_from_browser =
                    self.ytdlp_cookies_from_browser.clone().unwrap_or_default();
                self.worker.clear_format_probe_cache();
            }
            "use_system_cjk_font" => match raw_val.parse::<bool>() {
                Ok(b) => self.use_system_cjk_font = b,
                Err(_) => {
                    return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected true|false")
                }
            },
            "theme_mode" => match crate::theme::ThemeMode::parse_str(raw_val) {
                Some(mode) => {
                    self.theme_mode = mode;
                    self.options_theme_mode = mode;
                }
                None => {
                    return IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        "Expected light|dark|system",
                    )
                }
            },
            "launch_at_startup" => match raw_val.parse::<bool>() {
                Ok(b) => {
                    self.launch_at_startup = b;
                    self.options_launch_at_startup = b;
                    if let Err(err) = crate::autostart::apply_os_autostart(b) {
                        return IpcResponse::err(10, ErrorCode::InternalError, err);
                    }
                }
                Err(_) => {
                    return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected true|false")
                }
            },
            "clipboard_monitor_enabled" => match raw_val.parse::<bool>() {
                Ok(b) => {
                    self.clipboard_monitor_enabled = b;
                    self.options_clipboard_monitor_enabled = b;
                }
                Err(_) => {
                    return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected true|false")
                }
            },
            "browser_auto_start_without_dialog" => match raw_val.parse::<bool>() {
                Ok(b) => {
                    self.browser_auto_start_without_dialog = b;
                    self.options_browser_auto_start_without_dialog = b;
                }
                Err(_) => {
                    return IpcResponse::err(2, ErrorCode::InvalidRequest, "Expected true|false")
                }
            },
            "category_rules" => {
                if raw_val.trim().eq_ignore_ascii_case("default") {
                    self.category_rules = crate::model::default_category_rules();
                } else {
                    let Ok(parsed_rules) =
                        serde_json::from_str::<std::collections::BTreeMap<String, Vec<String>>>(
                            raw_val,
                        )
                    else {
                        return IpcResponse::err(
                            2,
                            ErrorCode::InvalidRequest,
                            "Expected JSON map or 'default'",
                        );
                    };
                    self.category_rules = crate::model::normalize_category_rules(&parsed_rules);
                }
                self.sync_options_draft();
            }
            other if other.starts_with("category_rules.") => {
                let suffix = &other["category_rules.".len()..];
                let Some(canonical) = crate::model::resolve_category_rule_alias(suffix) else {
                    return IpcResponse::err(
                        2,
                        ErrorCode::InvalidRequest,
                        format!("Unknown category rule '{}'", suffix),
                    );
                };
                let exts = crate::model::normalize_extension_list(raw_val);
                self.category_rules.insert(canonical.to_string(), exts);
                self.category_rules = crate::model::normalize_category_rules(&self.category_rules);
                self.sync_options_draft();
            }
            _ => {
                return IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    format!("Unknown config key '{}'", key),
                );
            }
        }
        self.persist_state();
        self.ipc_config_get(&serde_json::json!({ "key": key }))
    }

    fn ipc_cookies_sync(&mut self, args: &serde_json::Value) -> IpcResponse {
        const MAX_COOKIES_BYTES: usize = 200_000;
        let Some(domain) = args
            .get("domain")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 253 && !s.contains(['\r', '\n', '\t', ' ']))
        else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing or invalid 'domain'");
        };
        let Some(content) = args.get("netscape_content").and_then(|v| v.as_str()) else {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Missing 'netscape_content'",
            );
        };
        if content.len() > MAX_COOKIES_BYTES {
            return IpcResponse::err(
                2,
                ErrorCode::TooLarge,
                format!("Cookies payload exceeds {} bytes limit", MAX_COOKIES_BYTES),
            );
        }
        if !content.contains("# Netscape HTTP Cookie File") {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Expected Netscape HTTP Cookie File header",
            );
        }
        let Some(target_path) = self.synced_cookies_path() else {
            return IpcResponse::err(
                10,
                ErrorCode::InternalError,
                "Persistent data directory is not configured for cookie sync",
            );
        };

        let parse_netscape_row = |line: &str| -> Option<((String, String, String), String)> {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.starts_with('#') && !trimmed.starts_with("#HttpOnly_") {
                return None;
            }
            let cols: Vec<&str> = trimmed.split('\t').collect();
            if cols.len() != 7 {
                return None;
            }
            let raw_dom = cols[0].trim();
            let norm_dom = raw_dom
                .strip_prefix("#HttpOnly_")
                .unwrap_or(raw_dom)
                .to_ascii_lowercase();
            let path = cols[2].to_string();
            let name = cols[5].to_string();
            if norm_dom.is_empty() || name.is_empty() {
                return None;
            }
            Some(((norm_dom, path, name), trimmed.to_string()))
        };

        let mut merged: std::collections::BTreeMap<(String, String, String), String> =
            std::collections::BTreeMap::new();
        if let Ok(existing) = std::fs::read_to_string(&target_path) {
            for line in existing.lines() {
                if let Some((k, row)) = parse_netscape_row(line) {
                    merged.insert(k, row);
                }
            }
        }
        let mut synced_count = 0usize;
        for line in content.lines() {
            if let Some((k, row)) = parse_netscape_row(line) {
                merged.insert(k, row);
                synced_count += 1;
            }
        }
        if synced_count == 0 {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "No valid Netscape cookie rows found for sync",
            );
        }

        if let Some(parent) = target_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut out_buf = String::from("# Netscape HTTP Cookie File\n# Managed by RushDrop local browser sync (do not log or share)\n");
        for row in merged.values() {
            out_buf.push_str(row);
            out_buf.push('\n');
        }
        let tmp_path = target_path.with_extension("txt.tmp");
        let write_res = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp_path)?;
            f.write_all(out_buf.as_bytes())?;
            f.sync_all()?;
            drop(f);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
            }
            if target_path.exists() {
                let _ = std::fs::remove_file(&target_path);
            }
            std::fs::rename(&tmp_path, &target_path)?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return IpcResponse::err(
                10,
                ErrorCode::InternalError,
                format!("Failed to persist synced cookies: {}", err),
            );
        }

        let path_str = target_path.to_string_lossy().to_string();
        self.ytdlp_cookies_file = Some(path_str.clone());
        self.options_ytdlp_cookies_file = path_str.clone();
        self.worker.clear_format_probe_cache();
        self.persist_state();
        self.log_store.append_daemon(
            "info",
            "cookies_sync",
            &format!(
                "Synced {} cookies for domain {} (total stored: {})",
                synced_count,
                domain,
                merged.len()
            ),
        );
        IpcResponse::ok(serde_json::json!({
            "path": path_str,
            "domain": domain,
            "synced_count": synced_count,
            "total_count": merged.len(),
        }))
    }

    fn ipc_cookies_clear(&mut self) -> IpcResponse {
        match self.clear_synced_cookies() {
            Ok(()) => IpcResponse::ok(serde_json::json!({ "cleared": true })),
            Err(err) => IpcResponse::err(10, ErrorCode::InternalError, err),
        }
    }

    fn ipc_network_set(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(mode) = args.get("mode").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'mode'");
        };
        if !matches!(mode, "system" | "manual" | "direct") {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Invalid mode: expected system|manual|direct",
            );
        }
        let proxy = args
            .get("proxy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if mode == "manual" && proxy.is_none() {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Manual network mode requires --proxy <url>",
            );
        }
        self.network_mode = mode.to_string();
        self.proxy_url = proxy;
        self.sync_options_draft();
        self.persist_state();
        IpcResponse::ok(serde_json::json!({
            "network_mode": self.network_mode,
            "proxy_url": self.proxy_url,
        }))
    }

    fn ipc_network_test(&self, args: &serde_json::Value) -> IpcResponse {
        let mode_raw = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or(self.network_mode.as_str());
        if !matches!(mode_raw.trim(), "system" | "manual" | "direct" | "proxy") {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Invalid mode: expected system|manual|direct",
            );
        }
        let mode = mdm_engine::normalize_network_mode(mode_raw);
        let proxy = args
            .get("proxy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.proxy_url.clone());
        if mode == "manual" && proxy.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Manual network mode requires --proxy <url>",
            );
        }
        let target_url = args
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(mdm_engine::DEFAULT_CONNECTIVITY_TEST_URL);
        let Ok(parsed_url) = url::Url::parse(target_url) else {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                format!("Invalid test URL '{}'", mdm_ipc::redact_sensitive_url(target_url)),
            );
        };
        if !matches!(parsed_url.scheme(), "http" | "https") {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Invalid test URL (only http/https supported)",
            );
        }
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(5000)
            .clamp(100, 15_000);

        let result = self.worker.run_network_test_blocking(
            &mode,
            proxy.as_deref(),
            parsed_url.as_str(),
            timeout_ms,
        );
        self.log_store.append_daemon(
            if result.ok { "info" } else { "error" },
            "network_test",
            &format!(
                "mode={} proxy={} target={} ok={} status={:?} latency_ms={} err={:?}",
                result.effective_mode,
                result.redacted_proxy.as_deref().unwrap_or("none"),
                result.target_url,
                result.ok,
                result.status_code,
                result.latency_ms,
                result.error
            ),
        );
        let data = serde_json::to_value(&result).unwrap_or_default();
        if result.ok {
            IpcResponse::ok(data)
        } else {
            IpcResponse {
                ok: false,
                exit_code: 10,
                data: Some(data),
                error: Some(ErrorDetail {
                    code: ErrorCode::NetworkError,
                    message: result
                        .error
                        .unwrap_or_else(|| "Network connectivity test failed".to_string()),
                    retryable: true,
                    retry_after_ms: None,
                }),
            }
        }
    }

    fn resolve_network_override(
        &self,
        args: &serde_json::Value,
    ) -> Result<(String, Option<String>), IpcResponse> {
        let mode_raw = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or(self.network_mode.as_str());
        if !matches!(mode_raw.trim(), "system" | "manual" | "direct" | "proxy") {
            return Err(IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Invalid mode: expected system|manual|direct",
            ));
        }
        let mode = mdm_engine::normalize_network_mode(mode_raw);
        let proxy = args
            .get("proxy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.proxy_url.clone());
        if mode == "manual" && proxy.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return Err(IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Manual network mode requires --proxy <url>",
            ));
        }
        Ok((mode, proxy))
    }

    fn ipc_zip_preview(&self, args: &serde_json::Value) -> IpcResponse {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        let (mode, proxy) = match self.resolve_network_override(args) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(15_000)
            .clamp(100, 60_000);
        match self
            .worker
            .run_zip_preview_blocking(raw_url, &mode, proxy.as_deref(), timeout_ms)
        {
            Ok(preview) => {
                self.log_store.append_daemon(
                    "info",
                    "zip_preview",
                    &format!(
                        "url={} total={} fetched={} entries={} zip64={}",
                        preview.url_redacted,
                        preview.total_archive_bytes,
                        preview.bytes_fetched,
                        preview.entry_count,
                        preview.is_zip64
                    ),
                );
                IpcResponse::ok(serde_json::to_value(preview).unwrap_or_default())
            }
            Err(err) => {
                self.log_store.append_daemon(
                    "error",
                    "zip_preview",
                    &format!("{:?}: {}", err.code, err.message),
                );
                err_response(err)
            }
        }
    }

    fn ipc_zip_extract(&self, args: &serde_json::Value) -> IpcResponse {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        let Some(entry_name) = args
            .get("entry")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'entry'");
        };
        let (mode, proxy) = match self.resolve_network_override(args) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let out_dir = args
            .get("out_dir")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(self.effective_download_dir()));
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(30_000)
            .clamp(100, 120_000);
        match self.worker.run_zip_extract_blocking(
            raw_url,
            entry_name,
            &out_dir,
            &mode,
            proxy.as_deref(),
            timeout_ms,
        ) {
            Ok(extracted) => {
                self.log_store.append_daemon(
                    "info",
                    "zip_extract",
                    &format!(
                        "url={} entry={} fetched={} out={} sha256={}",
                        extracted.url_redacted,
                        extracted.entry_name,
                        extracted.compressed_bytes_fetched,
                        extracted.output_path,
                        extracted.sha256
                    ),
                );
                IpcResponse::ok(serde_json::to_value(extracted).unwrap_or_default())
            }
            Err(err) => {
                self.log_store.append_daemon(
                    "error",
                    "zip_extract",
                    &format!("{:?}: {}", err.code, err.message),
                );
                err_response(err)
            }
        }
    }

    fn ipc_completion_get(&self) -> IpcResponse {
        IpcResponse::ok(serde_json::json!({
            "config": self.completion_action,
            "shutdown_countdown": self.shutdown_countdown,
        }))
    }

    fn ipc_completion_set(&mut self, args: &serde_json::Value) -> IpcResponse {
        if let Some(v) = args.get("notify_desktop").and_then(|v| v.as_bool()) {
            self.completion_action.notify_desktop = v;
        }
        if let Some(v) = args.get("open_folder").and_then(|v| v.as_bool()) {
            self.completion_action.open_folder_on_complete = v;
        }
        if let Some(v) = args.get("shutdown_on_complete").and_then(|v| v.as_bool()) {
            self.completion_action.shutdown_on_queue_complete = v;
        }
        if let Some(v) = args.get("shutdown_countdown").and_then(|v| v.as_u64()) {
            self.completion_action.shutdown_countdown_seconds = (v as u32).clamp(30, 86_400);
        }
        self.sync_options_draft();
        self.persist_state();
        self.ipc_completion_get()
    }

    fn ipc_grabber_run(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        let allow_lan = args
            .get("allow_lan")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if let Err(err) = mdm_engine::validate_grabber_url(raw_url, allow_lan) {
            return err_response(err);
        }
        let (mode, proxy) = match self.resolve_network_override(args) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let out_dir = args
            .get("out_dir")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(self.effective_download_dir()));
        let max_depth = args
            .get("depth")
            .and_then(|v| v.as_u64())
            .unwrap_or(2)
            .min(5) as u8;
        let max_pages = args
            .get("max_pages")
            .and_then(|v| v.as_u64())
            .unwrap_or(100)
            .clamp(1, 500) as usize;
        let same_site = args
            .get("same_site")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let rewrite_offline = args
            .get("rewrite_offline")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let allowed_extensions = args
            .get("extensions")
            .and_then(|v| v.as_str())
            .map(crate::model::normalize_extension_list)
            .unwrap_or_else(|| {
                crate::model::normalize_extension_list(
                    "html, htm, css, js, png, jpg, jpeg, gif, svg, pdf, zip",
                )
            });
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(30_000)
            .clamp(200, 120_000);
        let project_id = format!("grab-{}", self.grabber_history.len() + 1);
        let req = mdm_engine::GrabberRequest {
            project_id,
            start_url: raw_url.to_string(),
            output_dir: out_dir,
            same_site_only: same_site,
            max_depth,
            max_pages,
            max_total_bytes: mdm_engine::MAX_GRABBER_TOTAL_BYTES,
            allowed_extensions,
            allow_explicit_lan: allow_lan,
            rewrite_offline_links: rewrite_offline,
            network_mode: mode,
            proxy_url: proxy,
            timeout_ms,
        };
        match self.worker.run_site_grab_blocking(req) {
            Ok(summary) => {
                self.log_store.append_daemon(
                    "info",
                    "grabber",
                    &format!(
                        "url={} pages={} files={} bytes={} truncated={}",
                        summary.start_url_redacted,
                        summary.pages_crawled,
                        summary.files_saved,
                        summary.total_bytes,
                        summary.truncated_by_limit
                    ),
                );
                self.record_grabber_summary(summary.clone());
                IpcResponse::ok(serde_json::to_value(summary).unwrap_or_default())
            }
            Err(err) => {
                self.log_store.append_daemon(
                    "error",
                    "grabber",
                    &format!("{:?}: {}", err.code, err.message),
                );
                err_response(err)
            }
        }
    }

    fn ipc_sync_add(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        let Some(target) = args.get("target").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'target'");
        };
        let interval_min = args
            .get("interval_min")
            .and_then(|v| v.as_u64())
            .unwrap_or(60)
            .clamp(1, 10_080) as u32;
        match self.add_sync_subscription(raw_url, target, interval_min) {
            Ok(sub) => IpcResponse::ok(serde_json::to_value(sub).unwrap_or_default()),
            Err(msg) => IpcResponse::err(2, ErrorCode::InvalidRequest, msg),
        }
    }

    fn ipc_sync_run(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(sync_id) = args
            .get("sync_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'sync_id'");
        };
        let Some(sub) = self.sync_subscriptions.get(sync_id).cloned() else {
            return IpcResponse::err(
                10,
                ErrorCode::NotFound,
                format!("Sync subscription not found: {}", sync_id),
            );
        };
        let (mode, proxy) = match self.resolve_network_override(args) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(15_000)
            .clamp(200, 120_000);
        let req = mdm_engine::PeriodicSyncRequest {
            sync_id: sub.sync_id,
            url: sub.url,
            target_path: PathBuf::from(&sub.target_path),
            last_validator: sub.last_validator,
            last_sha256: sub.last_sha256,
            network_mode: mode,
            proxy_url: proxy,
            timeout_ms,
        };
        match self.worker.run_periodic_sync_blocking(req) {
            Ok(outcome) => {
                self.log_store.append_daemon(
                    "info",
                    "sync",
                    &format!(
                        "id={} action={:?} status={} bytes={} backup={:?}",
                        outcome.sync_id,
                        outcome.action,
                        outcome.remote_status,
                        outcome.bytes_transferred,
                        outcome.backup_path
                    ),
                );
                self.apply_sync_outcome(&outcome);
                IpcResponse::ok(serde_json::to_value(outcome).unwrap_or_default())
            }
            Err(err) => {
                self.log_store.append_daemon(
                    "error",
                    "sync",
                    &format!("id={} {:?}: {}", sync_id, err.code, err.message),
                );
                err_response(err)
            }
        }
    }

    fn ipc_sync_remove(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(sync_id) = args
            .get("sync_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'sync_id'");
        };
        if self.sync_subscriptions.remove(sync_id).is_none() {
            return IpcResponse::err(
                10,
                ErrorCode::NotFound,
                format!("Sync subscription not found: {}", sync_id),
            );
        }
        self.persist_state();
        IpcResponse::ok(serde_json::json!({
            "removed_sync_id": sync_id,
            "local_file_deleted": false,
        }))
    }

    fn ipc_pool_add(&mut self, args: &serde_json::Value) -> IpcResponse {
        let source = args
            .get("source")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("cli");
        let mut items = Vec::new();
        let mut invalid_pre = 0usize;
        if let Some(u) = args.get("url").and_then(|v| v.as_str()).map(str::trim)
            && !u.is_empty()
        {
            items.push(crate::pool::PoolEntryMeta {
                url: u.to_string(),
                filename: args.get("filename").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                out_dir: args.get("out_dir").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                category: args.get("category").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                referer: args.get("referer").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                max_height: args.get("max_height").and_then(|v| v.as_u64()).map(|h| h as u32),
                format_id: args.get("format_id").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                audio_only: args.get("audio_only").and_then(|v| v.as_bool()).unwrap_or(false),
                source: source.to_string(),
                added_at_utc: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            });
        }
        if let Some(arr) = args.get("urls").and_then(|v| v.as_array()) {
            for val in arr {
                if let Some(u) = val.as_str().map(str::trim)
                    && !u.is_empty()
                {
                    items.push(crate::pool::PoolEntryMeta {
                        url: u.to_string(),
                        out_dir: args.get("out_dir").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                        category: args.get("category").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                        source: source.to_string(),
                        added_at_utc: chrono::Utc::now().to_rfc3339(),
                        ..Default::default()
                    });
                }
            }
        }
        if let Some(raw_text) = args.get("text").and_then(|v| v.as_str()) {
            let (parsed, inv) = crate::pool::parse_bulk_pool_text(raw_text, source);
            items.extend(parsed);
            invalid_pre += inv;
        }
        if items.is_empty() {
            return IpcResponse::err(
                2,
                ErrorCode::InvalidRequest,
                "Missing 'url', 'urls', or 'text' with valid download links",
            );
        }
        match self.pool_add_entries(items) {
            Ok(mut res) => {
                res.invalid_count += invalid_pre;
                let paths = self.pool_paths();
                IpcResponse::ok(serde_json::json!({
                    "pool_file": paths.pool_file.to_string_lossy(),
                    "added_count": res.added_count,
                    "skipped_duplicates": res.skipped_duplicates,
                    "invalid_count": res.invalid_count,
                    "pool_size": res.pool_size,
                }))
            }
            Err(e) => IpcResponse::err(10, ErrorCode::InternalError, e),
        }
    }

    fn ipc_pool_remove(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(url) = args
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        match self.pool_remove_url(url) {
            Ok(removed) => IpcResponse::ok(serde_json::json!({
                "removed": removed,
                "url": url,
                "status": self.pool_list_status(),
            })),
            Err(e) => IpcResponse::err(10, ErrorCode::InternalError, e),
        }
    }

    fn ipc_pool_config(&mut self, args: &serde_json::Value) -> IpcResponse {
        let mut changed = false;
        if let Some(v) = args.get("enabled").and_then(|v| v.as_bool()) {
            self.download_pool_config.enabled = v;
            changed = true;
        }
        if let Some(v) = args.get("ai_auto_pool").and_then(|v| v.as_bool()) {
            self.download_pool_config.ai_auto_pool = v;
            changed = true;
        }
        if let Some(v) = args.get("interval_seconds").and_then(|v| v.as_u64()) {
            self.download_pool_config.interval_seconds = v;
            changed = true;
        }
        if let Some(v) = args.get("max_active").and_then(|v| v.as_u64()) {
            self.download_pool_config.max_active = (v as u8).clamp(1, 8);
            changed = true;
        }
        if let Some(v) = args.get("window_enabled").and_then(|v| v.as_bool()) {
            self.download_pool_config.window_enabled = v;
            changed = true;
        }
        if let Some(s) = args.get("window_start").and_then(|v| v.as_str()).map(str::trim) {
            if crate::pool::parse_hhmm_minutes(s).is_none() {
                return IpcResponse::err(2, ErrorCode::InvalidRequest, "Invalid 'window_start' (expected HH:MM)");
            }
            self.download_pool_config.window_start_hhmm = s.to_string();
            changed = true;
        }
        if let Some(s) = args.get("window_end").and_then(|v| v.as_str()).map(str::trim) {
            if crate::pool::parse_hhmm_minutes(s).is_none() {
                return IpcResponse::err(2, ErrorCode::InvalidRequest, "Invalid 'window_end' (expected HH:MM)");
            }
            self.download_pool_config.window_end_hhmm = s.to_string();
            changed = true;
        }
        if let Some(v) = args.get("max_retries").and_then(|v| v.as_u64()) {
            self.download_pool_config.max_retries = (v as u8).clamp(1, 20);
            changed = true;
        }
        if let Some(v) = args.get("pool_file") {
            if v.is_null() {
                self.download_pool_config.pool_file_override = None;
                changed = true;
            } else if let Some(s) = v.as_str().map(str::trim) {
                self.download_pool_config.pool_file_override = if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                };
                changed = true;
            }
        }
        if changed {
            self.sync_pool_draft_from_config();
            let paths = self.pool_paths();
            let _ = crate::pool::ensure_pool_files_exist(&paths);
            self.persist_state();
            self.refresh_pool_status_cache();
        }
        IpcResponse::ok(serde_json::to_value(&self.download_pool_config).unwrap_or_default())
    }

    fn ipc_ui_open_dialog(&mut self, args: &serde_json::Value) -> IpcResponse {
        let Some(name) = args.get("dialog").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'dialog'");
        };
        let action = match name {
            "add" => AppAction::OpenAddUrl,
            "info" => AppAction::OpenDownloadInfo,
            "options" => AppAction::OpenOptions,
            "scheduler" => AppAction::OpenScheduler,
            "grabber" => AppAction::OpenGrabber,
            "zip" => AppAction::OpenZipPreview,
            "browser" => AppAction::OpenBrowserIntegration,
            "pool" | "download_pool" => AppAction::OpenDownloadPool,
            "lan_drop" | "LanDrop" => AppAction::OpenLanDrop,
            "log" => AppAction::OpenTaskLog,
            "about" => AppAction::OpenAbout,
            _ => {
                return IpcResponse::err(
                    2,
                    ErrorCode::InvalidRequest,
                    format!(
                        "Unknown dialog '{}'; expected add|info|options|scheduler|grabber|zip|browser|pool|lan_drop|log|about",
                        name
                    ),
                );
            }
        };
        self.apply_action(action);
        IpcResponse::ok(serde_json::json!({
            "open_dialog": self.open_dialog.map(|d| format!("{:?}", d))
        }))
    }

    fn ipc_ui_prompt_download(&mut self, args: &serde_json::Value) -> IpcResponse {
        let force_dialog = args
            .get("force_dialog")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if self.browser_auto_start_without_dialog && !force_dialog {
            return self.ipc_task_add(args);
        }
        if !self.has_gui_frontend {
            return IpcResponse::err(
                3,
                ErrorCode::ToolUnavailable,
                "HEADLESS_NO_GUI: Core service is running headless without GUI window",
            );
        }
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()).map(str::trim) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'url'");
        };
        let filename_override = args.get("filename").and_then(|v| v.as_str());
        let out_dir_override = args.get("out_dir").and_then(|v| v.as_str());
        let source_label = args
            .get("source")
            .and_then(|v| v.as_str())
            .or(Some("外部调起"));
        let max_height = args
            .get("max_height")
            .and_then(|v| v.as_u64())
            .map(|h| h as u32)
            .filter(|&h| h >= 144);
        let format_id = args.get("format_id").and_then(|v| v.as_str());
        let audio_only = args
            .get("audio_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let quality_label = args.get("quality_label").and_then(|v| v.as_str());
        let referer = args
            .get("referer")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let audio_url = parse_optional_http_url(args, "audio_url");
        match self.prompt_download_dialog_with_quality(
            raw_url,
            filename_override,
            out_dir_override,
            source_label,
            max_height,
            format_id,
            audio_only,
            quality_label,
            referer,
        ) {
            Ok(data) => {
                self.set_pending_audio_url(audio_url.as_deref());
                IpcResponse::ok(data)
            }
            Err(err) => err_response(err),
        }
    }

    fn ipc_logs_list(&self, args: &serde_json::Value) -> IpcResponse {
        let task_id = args.get("task_id").and_then(|v| v.as_str());
        let host = args
            .get("host")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase());
        let failed_only = args
            .get("failed_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(50)
            .clamp(1, 500) as usize;

        let index_path = self.log_store.root_dir().join("index.jsonl");
        let mut entries = Vec::new();
        if let Ok(file) = File::open(&index_path) {
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                if let Ok(item) = serde_json::from_str::<SiteIndexEntry>(&line) {
                    if let Some(tid) = task_id {
                        if item.task_id != tid {
                            continue;
                        }
                    }
                    if let Some(ref h) = host {
                        if !item.host.to_ascii_lowercase().contains(h) {
                            continue;
                        }
                    }
                    if failed_only && item.outcome != "failed" {
                        continue;
                    }
                    entries.push(item);
                }
            }
        }
        let start = entries.len().saturating_sub(limit);
        IpcResponse::ok(serde_json::json!({
            "log_root": self.log_store.root_dir(),
            "site_dialogue_dir": self.log_store.site_dialogue_dir(),
            "items": &entries[start..],
        }))
    }

    fn find_latest_log_for_task(&self, task_id: &str) -> Option<PathBuf> {
        let index_path = self.log_store.root_dir().join("index.jsonl");
        if let Ok(file) = File::open(&index_path) {
            let mut matched_rel = None;
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                if let Ok(item) = serde_json::from_str::<SiteIndexEntry>(&line) {
                    if item.task_id == task_id {
                        matched_rel = Some(item.log_file_rel);
                    }
                }
            }
            if let Some(rel) = matched_rel {
                let candidate = self.log_store.root_dir().join(rel);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
        // Fallback: scan site-dialogue directories for `<task_id>__`
        let prefix = format!("{}__", task_id);
        let mut candidates = Vec::new();
        if let Ok(days) = std::fs::read_dir(self.log_store.site_dialogue_dir()) {
            for day in days.flatten() {
                if let Ok(files) = std::fs::read_dir(day.path()) {
                    for f in files.flatten() {
                        if f.file_name().to_string_lossy().starts_with(&prefix) {
                            candidates.push(f.path());
                        }
                    }
                }
            }
        }
        candidates.sort();
        candidates.pop()
    }

    fn ipc_logs_tail(&self, args: &serde_json::Value) -> IpcResponse {
        let Some(task_id) = args.get("task_id").and_then(|v| v.as_str()) else {
            return IpcResponse::err(2, ErrorCode::InvalidRequest, "Missing 'task_id'");
        };
        let lines_limit = args
            .get("lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(50)
            .clamp(1, 1000) as usize;

        let Some(path) = self.find_latest_log_for_task(task_id) else {
            return IpcResponse::err(
                10,
                ErrorCode::NotFound,
                format!("No site-dialogue log found for task '{}'", task_id),
            );
        };
        let Ok(file) = File::open(&path) else {
            return IpcResponse::err(10, ErrorCode::InternalError, "Failed to open log file");
        };
        let mut events = Vec::new();
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if let Ok(evt) = serde_json::from_str::<SiteDialogueEvent>(&line) {
                events.push(evt);
            }
        }
        let start = events.len().saturating_sub(lines_limit);
        IpcResponse::ok(serde_json::json!({
            "task_id": task_id,
            "log_file": path,
            "events": &events[start..],
        }))
    }

    fn ipc_logs_path(&self, args: &serde_json::Value) -> IpcResponse {
        let task_log_file = args
            .get("task_id")
            .and_then(|v| v.as_str())
            .and_then(|tid| self.find_latest_log_for_task(tid));
        IpcResponse::ok(serde_json::json!({
            "log_root": self.log_store.root_dir(),
            "site_dialogue_dir": self.log_store.site_dialogue_dir(),
            "index_file": self.log_store.root_dir().join("index.jsonl"),
            "task_log_file": task_log_file,
        }))
    }

    fn ipc_doctor(&self, args: &serde_json::Value) -> IpcResponse {
        let verify_components = args
            .get("verify_components")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let root = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let runtime_lock = root.join("COMPONENT_LOCK.json");
        let raw_lock = std::fs::read_to_string(&runtime_lock)
            .unwrap_or_else(|_| include_str!("../../../COMPONENT_LOCK.json").to_string());
        let parsed_lock: Result<ComponentLockManifest, _> = serde_json::from_str(&raw_lock);
        let (lock_status, verify_error) = match parsed_lock {
            Ok(m) => {
                let err = if verify_components {
                    m.verify_ready_for_execution(&root)
                        .err()
                        .map(|e| e.message)
                } else {
                    None
                };
                (m.status, err)
            }
            Err(e) => ("invalid_manifest".to_string(), Some(e.to_string())),
        };
        IpcResponse::ok(serde_json::json!({
            "project": "RushDrop",
            "protocol_version": 1,
            "pid": std::process::id(),
            "native_host": "com.rushdrop.bridge",
            "extension_dir": self.extension_dir_path(),
            "stable_extension_sync_dir": crate::autostart::stable_extension_sync_dir(),
            "component_lock_status": lock_status,
            "component_verify_error": verify_error,
            "data_dir": self.state_store.as_ref().map(|s| s.root_dir().to_path_buf()),
            "log_dir": self.log_store.root_dir(),
            "site_dialogue_dir": self.log_store.site_dialogue_dir(),
            "task_count": self.coordinator.tasks.len(),
            "global_rate_limit_bps": self.worker.global_rate_limit(),
            "platform": crate::autostart::detect_platform_capabilities(),
            "compiled_features": {
                "bittorrent": cfg!(feature = "bittorrent"),
            },
            "secrets_redacted": true,
        }))
    }

    pub fn ui_dialog_count_hint(&self) -> usize {
        let _ = UiDialog::About;
        self.coordinator.tasks.len()
    }
}

fn env_flag_enabled(key: &str) -> bool {
    std::env::var(key)
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
}

/// Runs the core service without a GUI window, serving IPC requests until `daemon.stop`.
pub fn run_headless_daemon(data_dir: PathBuf, log_dir: PathBuf) -> std::io::Result<()> {
    let nas_mode = env_flag_enabled("RUSHDROP_NAS_MODE");
    run_headless_daemon_with_options(data_dir, log_dir, nas_mode)
}

/// Runs the headless core service with optional NAS Web Drop mode and env-driven bootstrap.
pub fn run_headless_daemon_with_options(
    data_dir: PathBuf,
    log_dir: PathBuf,
    nas_mode: bool,
) -> std::io::Result<()> {
    let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
    app.has_gui_frontend = false;
    app.lan_drop_nas_mode = nas_mode;

    if let Ok(dl_dir) = std::env::var("RUSHDROP_DOWNLOAD_DIR") {
        let trimmed = dl_dir.trim();
        if !trimmed.is_empty() {
            let _ = std::fs::create_dir_all(trimmed);
            app.default_download_dir = Some(trimmed.to_string());
        }
    }
    if let Ok(proxy) = std::env::var("RUSHDROP_PROXY_URL") {
        let trimmed = proxy.trim();
        if !trimmed.is_empty() {
            app.network_mode = "manual".to_string();
            app.proxy_url = Some(mdm_engine::normalize_proxy_url_for_remote_dns(trimmed));
        }
    }
    if let Ok(tok) = std::env::var("RUSHDROP_LAN_DROP_TOKEN") {
        let trimmed = tok.trim();
        if !trimmed.is_empty() {
            app.lan_drop_token = trimmed.to_string();
        }
    }
    if let Ok(port_raw) = std::env::var("RUSHDROP_LAN_DROP_PORT") {
        if let Ok(p) = port_raw.trim().parse::<u16>() {
            app.lan_drop_port = p;
            app.lan_drop_port_input = p.to_string();
        }
    }
    let enable_lan = nas_mode || env_flag_enabled("RUSHDROP_LAN_DROP_ENABLED");
    if enable_lan {
        app.lan_drop_enabled = true;
    }

    let (reactor_tx, reactor_rx) = std::sync::mpsc::channel::<()>();
    let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = reactor_tx.send(());
    });
    app.worker.set_wake_callback(Arc::clone(&wake_cb));
    app.attach_ipc_server(&data_dir, &log_dir, Some(Arc::clone(&wake_cb)))?;
    if enable_lan {
        let bind_host = std::env::var("RUSHDROP_LAN_DROP_BIND")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let port = app.lan_drop_port;
        if let Err(err) = app.apply_lan_drop_state(true, port, bind_host.as_deref()) {
            app.log_store
                .append_daemon("error", "lan_drop", &format!("Failed to start LAN Web Drop: {}", err));
        } else {
            let tok_ok = !app.lan_drop_token.trim().is_empty();
            app.log_store.append_daemon(
                "info",
                "lan_drop",
                &format!(
                    "NAS Web Drop ready (nas_mode={}, port={}, token_configured={})",
                    nas_mode, app.lan_drop_port, tok_ok
                ),
            );
        }
    }
    if env_flag_enabled("RUSHDROP_ARIA2_RPC_ENABLED") || app.aria2_rpc_enabled {
        let port = std::env::var("RUSHDROP_ARIA2_RPC_PORT")
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .unwrap_or(app.aria2_rpc_port);
        let origins = std::env::var("RUSHDROP_ARIA2_ALLOWED_ORIGINS")
            .ok()
            .map(|csv| {
                csv.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            });
        if let Err(err) = app.apply_aria2_rpc_state(true, port, origins) {
            app.log_store
                .append_daemon("error", "aria2_rpc", &format!("Failed to start aria2 RPC: {}", err));
        } else {
            app.log_store.append_daemon(
                "info",
                "aria2_rpc",
                &format!("aria2 JSON-RPC ready (port={})", app.aria2_rpc_port),
            );
        }
    }
    app.log_store
        .append_daemon("info", "daemon", "Started headless RushDrop core service");

    while !app.pending_shutdown {
        app.drain_worker_events();
        app.tick_download_pool();
        if app.drain_ipc_requests() {
            break;
        }
        app.sync_fast_ipc_snapshot();
        let pool_wait = app.next_download_pool_wakeup();
        if app.shutdown_countdown.active {
            let _ = app.tick_shutdown_countdown();
            let wait = pool_wait
                .map(|d| d.min(Duration::from_secs(1)))
                .unwrap_or_else(|| Duration::from_secs(1));
            let _ = reactor_rx.recv_timeout(wait);
        } else if let Some(wait) = pool_wait {
            match reactor_rx.recv_timeout(wait) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if reactor_rx.recv().is_err() {
            break;
        }
        while reactor_rx.try_recv().is_ok() {}
    }

    app.lan_drop_server = None;
    app.lan_drop_rx = None;
    app.log_store
        .append_daemon("info", "daemon", "Headless RushDrop core service stopped cleanly");
    Ok(())
}
