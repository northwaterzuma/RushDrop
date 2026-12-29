//! MCP stdio tool dispatcher enforcing capability scopes (`read`, `add`, `control`, `inspect_network`, `manage_queue`, `manage_limits`).
//! Never exposes file deletion or arbitrary command execution, and forwards live tool calls over a persistent
//! keep-alive `ControlIpcSession` to the authoritative RushDrop core daemon.

use mdm_ipc::*;
use std::path::{Path, PathBuf};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub enum McpBackend {
    LiveDaemon {
        session: ControlIpcSession,
        data_dir: PathBuf,
        log_dir: PathBuf,
        allow_autostart: bool,
    },
    InMemory {
        coordinator: TaskCoordinator,
    },
}

pub struct McpServer {
    pub caller: CallerScope,
}

impl McpServer {
    pub fn default_stdio_read_add_control() -> Self {
        Self {
            caller: CallerScope {
                os_user: "local-mcp-user".to_string(),
                origin_kind: CallerOriginKind::McpClient,
                instance_id: "mcp-stdio".to_string(),
                profile_id: "default".to_string(),
                capabilities: vec![
                    CapabilityScope::Read,
                    CapabilityScope::Add,
                    CapabilityScope::Control,
                    CapabilityScope::InspectNetwork,
                    CapabilityScope::ManageQueue,
                    CapabilityScope::ManageLimits,
                    // Note: CapabilityScope::DeleteFiles is intentionally omitted by default!
                ],
            },
        }
    }

    pub fn tool_definitions(&self) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({
                "name": "downloads_list",
                "description": "List download tasks from RushDrop with optional category/state/queue/search filters.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "category": { "type": "string" },
                        "state": { "type": "string" },
                        "queue": { "type": "string" },
                        "search": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }
            }),
            serde_json::json!({
                "name": "downloads_get",
                "description": "Get detailed snapshot and artifact paths for a download task.",
                "inputSchema": {
                    "type": "object",
                    "required": ["task_id"],
                    "properties": {
                        "task_id": { "type": "string" }
                    }
                }
            }),
            serde_json::json!({
                "name": "diagnostics_get",
                "description": "Get task snapshot and redacted site-dialogue JSONL log events for AI troubleshooting.",
                "inputSchema": {
                    "type": "object",
                    "required": ["task_id"],
                    "properties": {
                        "task_id": { "type": "string" },
                        "lines": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }
            }),
            serde_json::json!({
                "name": "downloads_add",
                "description": "Enqueue a download task. When RushDrop's buffer pool `ai_auto_pool` is enabled (default), links are automatically queued into the buffer pool (`pending_urls.txt`) for spaced/scheduled execution; pass `immediate: true` to bypass the pool and start immediately.",
                "inputSchema": {
                    "type": "object",
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string" },
                        "file_name_hint": { "type": "string" },
                        "out_dir": { "type": "string" },
                        "category": { "type": "string" },
                        "queue": { "type": "string" },
                        "connections": { "type": "integer", "minimum": 1, "maximum": 64 },
                        "max_height": { "type": "integer" },
                        "format_id": { "type": "string" },
                        "audio_only": { "type": "boolean" },
                        "referer": { "type": "string" },
                        "idempotency_key": { "type": "string" },
                        "source_kind": { "type": "string" },
                        "repo_type": { "type": "string", "enum": ["model", "dataset", "space"] },
                        "revision": { "type": "string" },
                        "endpoint": { "type": "string" },
                        "immediate": { "type": "boolean", "description": "Set true to bypass download buffer pool and start immediately." },
                        "to_pool": { "type": "boolean", "description": "Force routing into the download buffer pool." }
                    }
                }
            }),
            serde_json::json!({
                "name": "downloads_pause",
                "description": "Pause one download task or all active tasks.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "all": { "type": "boolean" },
                        "expected_revision": { "type": ["string", "integer"] }
                    }
                }
            }),
            serde_json::json!({
                "name": "downloads_resume",
                "description": "Resume one paused/queued download task or all eligible tasks.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "all": { "type": "boolean" },
                        "expected_revision": { "type": ["string", "integer"] }
                    }
                }
            }),
            serde_json::json!({
                "name": "downloads_cancel",
                "description": "Cancel a download task without deleting completed user files.",
                "inputSchema": {
                    "type": "object",
                    "required": ["task_id"],
                    "properties": {
                        "task_id": { "type": "string" },
                        "expected_revision": { "type": ["string", "integer"] }
                    }
                }
            }),
            serde_json::json!({
                "name": "downloads_retry",
                "description": "Retry a failed or paused download task.",
                "inputSchema": {
                    "type": "object",
                    "required": ["task_id"],
                    "properties": {
                        "task_id": { "type": "string" },
                        "expected_revision": { "type": ["string", "integer"] }
                    }
                }
            }),
            serde_json::json!({
                "name": "media_inspect",
                "description": "Inspect media URL routing or probe available stream resolutions/formats.",
                "inputSchema": {
                    "type": "object",
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string" },
                        "probe_formats": { "type": "boolean" },
                        "referer": { "type": "string" }
                    }
                }
            }),
            serde_json::json!({
                "name": "queues_list",
                "description": "Inspect RushDrop queue execution status and total task count.",
                "inputSchema": { "type": "object", "properties": {} }
            }),
            serde_json::json!({
                "name": "queues_update",
                "description": "Start or stop RushDrop queue execution.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["start", "stop"] },
                        "running": { "type": "boolean" }
                    }
                }
            }),
            serde_json::json!({
                "name": "limits_get",
                "description": "Get global bandwidth rate limit (bytes/sec, 0 = unlimited).",
                "inputSchema": { "type": "object", "properties": {} }
            }),
            serde_json::json!({
                "name": "limits_set",
                "description": "Set global bandwidth rate limit in bytes/sec (0 = unlimited).",
                "inputSchema": {
                    "type": "object",
                    "required": ["global_rate_limit_bps"],
                    "properties": {
                        "global_rate_limit_bps": { "type": "integer", "minimum": 0 }
                    }
                }
            }),
            serde_json::json!({
                "name": "pool_add",
                "description": "Add one or more URLs into RushDrop's plain-text download buffer pool (`pending_urls.txt`). Completed links are automatically removed.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string" },
                        "urls": { "type": "array", "items": { "type": "string" } },
                        "text": { "type": "string" },
                        "filename": { "type": "string" },
                        "out_dir": { "type": "string" },
                        "category": { "type": "string" },
                        "referer": { "type": "string" }
                    }
                }
            }),
            serde_json::json!({
                "name": "pool_list",
                "description": "Inspect RushDrop download buffer pool file path, pending/failed items, cooldown remaining, and schedule config.",
                "inputSchema": { "type": "object", "properties": {} }
            }),
            serde_json::json!({
                "name": "pool_remove",
                "description": "Remove a single URL from the download buffer pool file.",
                "inputSchema": {
                    "type": "object",
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string" }
                    }
                }
            }),
            serde_json::json!({
                "name": "pool_clear",
                "description": "Clear pending URLs in the download buffer pool file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "include_failed": { "type": "boolean" }
                    }
                }
            }),
            serde_json::json!({
                "name": "pool_configure",
                "description": "Update download buffer pool schedule, interval cooldown, concurrency cap, daily time window, and AI auto-pool settings.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "enabled": { "type": "boolean" },
                        "ai_auto_pool": { "type": "boolean" },
                        "interval_seconds": { "type": "integer", "minimum": 0 },
                        "max_active": { "type": "integer", "minimum": 1, "maximum": 8 },
                        "window_enabled": { "type": "boolean" },
                        "window_start": { "type": "string" },
                        "window_end": { "type": "string" },
                        "max_retries": { "type": "integer", "minimum": 1, "maximum": 20 },
                        "pool_file": { "type": "string" }
                    }
                }
            }),
            serde_json::json!({
                "name": "pool_trigger",
                "description": "Immediately dispatch the next pending item(s) from the download buffer pool, bypassing cooldown/window.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "max_count": { "type": "integer", "minimum": 1, "maximum": 8 }
                    }
                }
            }),
        ]
    }

    pub fn invoke_tool(
        &self,
        coordinator: &mut TaskCoordinator,
        tool_name: &str,
        args: &serde_json::Value,
        now_epoch_ms: u64,
    ) -> Result<serde_json::Value, ErrorDetail> {
        match tool_name {
            "downloads_list" => {
                self.require_scope(CapabilityScope::Read)?;
                let limit = args["limit"].as_u64().unwrap_or(50).clamp(1, 100) as usize;
                let items: Vec<TaskSnapshot> = coordinator
                    .tasks
                    .values()
                    .take(limit)
                    .map(|t| t.to_snapshot())
                    .collect();
                Ok(serde_json::json!({ "items": items, "next_cursor": null }))
            }
            "downloads_get" | "diagnostics_get" => {
                self.require_scope(CapabilityScope::Read)?;
                let task_id = args["task_id"].as_str().unwrap_or("");
                let Some(task) = coordinator.tasks.get(task_id) else {
                    return Err(ErrorDetail {
                        code: ErrorCode::NotFound,
                        message: "Task not found".to_string(),
                        retryable: false,
                        retry_after_ms: None,
                    });
                };
                Ok(serde_json::to_value(task.to_snapshot()).unwrap())
            }
            "downloads_add" => {
                self.require_scope(CapabilityScope::Add)?;
                let url = args["url"].as_str().unwrap_or("");
                let hint = args["file_name_hint"].as_str().unwrap_or("download.bin");
                let idem = args["idempotency_key"].as_str().unwrap_or("mcp-default-key");
                let is_hf = args.get("source_kind").and_then(|v| v.as_str()) == Some("huggingface")
                    || url.starts_with("hf://")
                    || url.starts_with("https://huggingface.co/")
                    || url.starts_with("https://hf-mirror.com/");
                let source = if is_hf {
                    let ep = if url.starts_with("https://hf-mirror.com/") {
                        "https://hf-mirror.com"
                    } else {
                        "https://huggingface.co"
                    };
                    let repo = url
                        .trim_start_matches("hf://")
                        .trim_start_matches("https://huggingface.co/")
                        .trim_start_matches("https://hf-mirror.com/")
                        .trim_matches('/')
                        .to_string();
                    SourceSpec::HuggingFace {
                        repo_id: repo,
                        repo_type: args
                            .get("repo_type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("model")
                            .to_string(),
                        revision: args
                            .get("revision")
                            .and_then(|v| v.as_str())
                            .unwrap_or("main")
                            .to_string(),
                        endpoint: args
                            .get("endpoint")
                            .and_then(|v| v.as_str())
                            .unwrap_or(ep)
                            .to_string(),
                        include_globs: Vec::new(),
                        exclude_globs: Vec::new(),
                    }
                } else {
                    SourceSpec::DirectHttp {
                        url: url.to_string(),
                        page_url: None,
                        method: "GET".to_string(),
                        replayability: Replayability::Unknown,
                        replayability_evidence_ref: None,
                    }
                };
                let output = OutputPolicy {
                    directory_policy: DirectoryPolicy::CategoryDefault,
                    file_name_hint: hint.to_string(),
                    directory_ref: None,
                    queue_id: None,
                    collision: CollisionPolicy::Rename,
                };
                let resp = coordinator.add_task(
                    &self.caller,
                    "mcp-add",
                    idem,
                    &source,
                    output,
                    None,
                    "system-default".to_string(),
                    None,
                );
                if let Some(err) = resp.error {
                    Err(err)
                } else {
                    Ok(serde_json::to_value(resp).unwrap())
                }
            }
            "downloads_pause" | "downloads_resume" | "downloads_cancel" | "downloads_retry" => {
                self.require_scope(CapabilityScope::Control)?;
                let task_id = args["task_id"].as_str().unwrap_or("");
                let rev: DecimalU64 =
                    serde_json::from_value(args["expected_revision"].clone()).map_err(|e| {
                        ErrorDetail {
                            code: ErrorCode::InvalidRequest,
                            message: e.to_string(),
                            retryable: false,
                            retry_after_ms: None,
                        }
                    })?;
                let op = match tool_name {
                    "downloads_pause" => ControlOp::Pause,
                    "downloads_resume" => ControlOp::Resume,
                    "downloads_cancel" => ControlOp::Cancel,
                    _ => ControlOp::Retry,
                };
                let resp =
                    coordinator.control_task(&self.caller, "mcp-ctrl", task_id, rev.0, op, now_epoch_ms);
                if let Some(err) = resp.error {
                    Err(err)
                } else {
                    Ok(serde_json::to_value(resp).unwrap())
                }
            }
            "media_inspect" => {
                self.require_scope(CapabilityScope::InspectNetwork)?;
                Ok(serde_json::json!({ "status": "ok", "formats": [] }))
            }
            "media_select" => {
                self.require_scope(CapabilityScope::Control)?;
                Ok(serde_json::json!({ "status": "queued" }))
            }
            "queues_list" => {
                self.require_scope(CapabilityScope::Read)?;
                Ok(serde_json::json!({ "queues": ["main", "sync"] }))
            }
            "queues_update" => {
                self.require_scope(CapabilityScope::ManageQueue)?;
                Ok(serde_json::json!({ "status": "updated" }))
            }
            "limits_get" => {
                self.require_scope(CapabilityScope::Read)?;
                Ok(serde_json::json!({ "global_rate_limit_bps": 0, "max_active_tasks": 3 }))
            }
            "limits_set" => {
                self.require_scope(CapabilityScope::ManageLimits)?;
                Ok(serde_json::json!({ "status": "updated" }))
            }
            "pool_list" => {
                self.require_scope(CapabilityScope::Read)?;
                Ok(serde_json::json!({ "pending_count": 0, "items": [], "failed": [] }))
            }
            "pool_add" | "pool_remove" | "pool_clear" | "pool_configure" | "pool_trigger" => {
                self.require_scope(CapabilityScope::ManageQueue)?;
                Err(ErrorDetail {
                    code: ErrorCode::ToolUnavailable,
                    message: "Download buffer pool requires live RushDrop daemon backend".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                })
            }
            _ => Err(ErrorDetail {
                code: ErrorCode::PermissionDenied,
                message: format!(
                    "Disallowed or unknown MCP tool '{}': file deletion and arbitrary commands are forbidden",
                    tool_name
                ),
                retryable: false,
                retry_after_ms: None,
            }),
        }
    }

    pub fn invoke_tool_live(
        &self,
        session: &mut ControlIpcSession,
        data_dir: &Path,
        log_dir: &Path,
        allow_autostart: bool,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, ErrorDetail> {
        let mut call_ipc = |cmd: &str, ipc_args: serde_json::Value, timeout_ms: u64| -> Result<serde_json::Value, ErrorDetail> {
            let resp = session
                .send_with_autostart(data_dir, log_dir, cmd, ipc_args, timeout_ms, allow_autostart)
                .map_err(|e| match e {
                    IpcClientError::ServiceUnreachable(msg) => ErrorDetail {
                        code: ErrorCode::NetworkError,
                        message: format!("RushDrop daemon unreachable: {}", msg),
                        retryable: true,
                        retry_after_ms: Some(1000),
                    },
                    IpcClientError::ProtocolError(msg) => ErrorDetail {
                        code: ErrorCode::InvalidRequest,
                        message: msg,
                        retryable: false,
                        retry_after_ms: None,
                    },
                })?;
            if resp.ok {
                Ok(resp.data.unwrap_or_else(|| serde_json::json!({ "ok": true })))
            } else {
                Err(resp.error.unwrap_or(ErrorDetail {
                    code: ErrorCode::InternalError,
                    message: "Core daemon rejected IPC call".to_string(),
                    retryable: false,
                    retry_after_ms: None,
                }))
            }
        };

        match tool_name {
            "downloads_list" => {
                self.require_scope(CapabilityScope::Read)?;
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50).clamp(1, 200);
                call_ipc(
                    "task.list",
                    serde_json::json!({
                        "category": args.get("category"),
                        "state": args.get("state"),
                        "queue": args.get("queue"),
                        "search": args.get("search"),
                        "limit": limit,
                    }),
                    5_000,
                )
            }
            "downloads_get" => {
                self.require_scope(CapabilityScope::Read)?;
                let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
                call_ipc("task.show", serde_json::json!({ "task_id": task_id }), 5_000)
            }
            "diagnostics_get" => {
                self.require_scope(CapabilityScope::Read)?;
                let task_id = args.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
                let lines = args.get("lines").and_then(|v| v.as_u64()).unwrap_or(50).clamp(1, 200);
                let task_val = call_ipc("task.show", serde_json::json!({ "task_id": task_id }), 5_000)?;
                let logs_val = call_ipc(
                    "logs.tail",
                    serde_json::json!({ "task_id": task_id, "lines": lines }),
                    5_000,
                )
                .unwrap_or_else(|_| serde_json::json!({ "events": [] }));
                Ok(serde_json::json!({
                    "task": task_val,
                    "dialogue_tail": logs_val,
                }))
            }
            "downloads_add" => {
                self.require_scope(CapabilityScope::Add)?;
                let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                if url.is_empty() {
                    return Err(ErrorDetail {
                        code: ErrorCode::InvalidRequest,
                        message: "Missing 'url'".to_string(),
                        retryable: false,
                        retry_after_ms: None,
                    });
                }
                let is_hf = args.get("source_kind").and_then(|v| v.as_str()) == Some("huggingface")
                    || url.starts_with("hf://")
                    || url.starts_with("https://huggingface.co/")
                    || url.starts_with("https://hf-mirror.com/");
                if is_hf {
                    call_ipc(
                        "hf.add",
                        serde_json::json!({
                            "repo_or_url": url,
                            "repo_type": args.get("repo_type"),
                            "rev": args.get("revision").and_then(|v| v.as_str()).unwrap_or("main"),
                            "endpoint": args.get("endpoint"),
                            "include": args.get("include").cloned().unwrap_or_else(|| serde_json::json!([])),
                            "exclude": args.get("exclude").cloned().unwrap_or_else(|| serde_json::json!([])),
                            "out_dir": args.get("out_dir"),
                            "connections": args.get("connections"),
                            "start_now": args.get("start_now").and_then(|v| v.as_bool()).unwrap_or(true),
                            "caller_origin": "mcp",
                            "immediate": args.get("immediate").and_then(|v| v.as_bool()).unwrap_or(false),
                            "to_pool": args.get("to_pool").and_then(|v| v.as_bool()).unwrap_or(false),
                        }),
                        15_000,
                    )
                } else {
                    call_ipc(
                        "task.add",
                        serde_json::json!({
                            "url": url,
                            "filename": args.get("file_name_hint").or_else(|| args.get("filename")),
                            "out_dir": args.get("out_dir"),
                            "category": args.get("category"),
                            "queue": args.get("queue"),
                            "connections": args.get("connections"),
                            "max_height": args.get("max_height"),
                            "format_id": args.get("format_id"),
                            "audio_only": args.get("audio_only").and_then(|v| v.as_bool()).unwrap_or(false),
                            "referer": args.get("referer"),
                            "idempotency_key": args.get("idempotency_key"),
                            "start_now": args.get("start_now").and_then(|v| v.as_bool()).unwrap_or(true),
                            "caller_origin": "mcp",
                            "immediate": args.get("immediate").and_then(|v| v.as_bool()).unwrap_or(false),
                            "to_pool": args.get("to_pool").and_then(|v| v.as_bool()).unwrap_or(false),
                        }),
                        10_000,
                    )
                }
            }
            "downloads_pause" | "downloads_resume" | "downloads_cancel" | "downloads_retry" => {
                self.require_scope(CapabilityScope::Control)?;
                let task_id = args.get("task_id").and_then(|v| v.as_str());
                let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(exp_val) = args.get("expected_revision")
                    && !exp_val.is_null()
                    && let Some(tid) = task_id
                {
                    let expected_rev = exp_val
                        .as_u64()
                        .or_else(|| exp_val.as_str().and_then(|s| s.parse::<u64>().ok()))
                        .ok_or_else(|| ErrorDetail {
                            code: ErrorCode::InvalidRequest,
                            message: "Invalid expected_revision".to_string(),
                            retryable: false,
                            retry_after_ms: None,
                        })?;
                    let current = call_ipc("task.show", serde_json::json!({ "task_id": tid }), 5_000)?;
                    let actual_rev = current
                        .get("snapshot")
                        .and_then(|s| s.get("revision"))
                        .and_then(|r| r.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| r.as_u64()));
                    if let Some(act) = actual_rev
                        && act != expected_rev
                    {
                        return Err(ErrorDetail {
                            code: ErrorCode::RevisionConflict,
                            message: format!("Expected revision {}, actual {}", expected_rev, act),
                            retryable: false,
                            retry_after_ms: None,
                        });
                    }
                }
                let ipc_cmd = match tool_name {
                    "downloads_pause" => "task.pause",
                    "downloads_resume" => "task.resume",
                    "downloads_cancel" => "task.cancel",
                    _ => "task.retry",
                };
                call_ipc(
                    ipc_cmd,
                    serde_json::json!({
                        "task_id": task_id,
                        "all": all,
                    }),
                    5_000,
                )
            }
            "media_inspect" => {
                self.require_scope(CapabilityScope::InspectNetwork)?;
                let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
                if args.get("probe_formats").and_then(|v| v.as_bool()) == Some(true) {
                    call_ipc(
                        "media.formats",
                        serde_json::json!({
                            "url": url,
                            "referer": args.get("referer"),
                        }),
                        28_000,
                    )
                } else {
                    call_ipc("media.inspect", serde_json::json!({ "url": url }), 5_000)
                }
            }
            "media_select" => {
                self.require_scope(CapabilityScope::Control)?;
                if let Some(url) = args.get("url").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    call_ipc(
                        "task.add",
                        serde_json::json!({
                            "url": url,
                            "format_id": args.get("format_id"),
                            "max_height": args.get("max_height"),
                            "audio_only": args.get("audio_only").and_then(|v| v.as_bool()).unwrap_or(false),
                            "referer": args.get("referer"),
                            "start_now": true,
                        }),
                        10_000,
                    )
                } else {
                    Ok(serde_json::json!({ "status": "queued" }))
                }
            }
            "queues_list" => {
                self.require_scope(CapabilityScope::Read)?;
                call_ipc("queue.list", serde_json::json!({}), 5_000)
            }
            "queues_update" => {
                self.require_scope(CapabilityScope::ManageQueue)?;
                let stop = args.get("action").and_then(|v| v.as_str()) == Some("stop")
                    || args.get("running").and_then(|v| v.as_bool()) == Some(false);
                let cmd = if stop { "queue.stop" } else { "queue.start" };
                call_ipc(cmd, serde_json::json!({}), 5_000)
            }
            "limits_get" => {
                self.require_scope(CapabilityScope::Read)?;
                call_ipc("limit.get", serde_json::json!({}), 5_000)
            }
            "limits_set" => {
                self.require_scope(CapabilityScope::ManageLimits)?;
                let bps = args
                    .get("global_rate_limit_bps")
                    .or_else(|| args.get("global_bps"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                call_ipc("limit.set", serde_json::json!({ "global_bps": bps }), 5_000)
            }
            "pool_add" => {
                self.require_scope(CapabilityScope::Add)?;
                let mut payload = args.clone();
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("source".to_string(), serde_json::json!("mcp"));
                }
                call_ipc("pool.add", payload, 5_000)
            }
            "pool_list" => {
                self.require_scope(CapabilityScope::Read)?;
                call_ipc("pool.list", serde_json::json!({}), 5_000)
            }
            "pool_remove" => {
                self.require_scope(CapabilityScope::Control)?;
                call_ipc("pool.remove", args.clone(), 5_000)
            }
            "pool_clear" => {
                self.require_scope(CapabilityScope::ManageQueue)?;
                call_ipc("pool.clear", args.clone(), 5_000)
            }
            "pool_configure" => {
                self.require_scope(CapabilityScope::ManageQueue)?;
                call_ipc("pool.config", args.clone(), 5_000)
            }
            "pool_trigger" => {
                self.require_scope(CapabilityScope::ManageQueue)?;
                call_ipc("pool.trigger", args.clone(), 10_000)
            }
            _ => Err(ErrorDetail {
                code: ErrorCode::PermissionDenied,
                message: format!(
                    "Disallowed or unknown MCP tool '{}': file deletion and arbitrary commands are forbidden",
                    tool_name
                ),
                retryable: false,
                retry_after_ms: None,
            }),
        }
    }

    /// Dispatches either a standard MCP JSON-RPC 2.0 request/notification OR a legacy `{"tool","arguments"}` line.
    /// Returns `None` for JSON-RPC notifications (which must not emit a response frame).
    pub fn handle_message(
        &self,
        req: &serde_json::Value,
        backend: &mut McpBackend,
        now_epoch_ms: u64,
    ) -> Option<serde_json::Value> {
        if req.get("jsonrpc").and_then(|v| v.as_str()) == Some("2.0") {
            let id = req.get("id").cloned();
            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let params = req.get("params").unwrap_or(&serde_json::Value::Null);

            // JSON-RPC notifications carry no `id` and expect no reply.
            let id_val = id?;

            let resp = match method {
                "initialize" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": "rushdrop-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                }),
                "ping" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {}
                }),
                "tools/list" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "tools": self.tool_definitions()
                    }
                }),
                "tools/call" => {
                    let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let tool_args = params
                        .get("arguments")
                        .unwrap_or(&serde_json::Value::Null);
                    let outcome = match backend {
                        McpBackend::LiveDaemon {
                            session,
                            data_dir,
                            log_dir,
                            allow_autostart,
                        } => self.invoke_tool_live(
                            session,
                            data_dir,
                            log_dir,
                            *allow_autostart,
                            tool_name,
                            tool_args,
                        ),
                        McpBackend::InMemory { coordinator } => {
                            self.invoke_tool(coordinator, tool_name, tool_args, now_epoch_ms)
                        }
                    };
                    match outcome {
                        Ok(val) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id_val,
                            "result": {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": serde_json::to_string(&val).unwrap_or_default()
                                    }
                                ],
                                "structuredContent": val,
                                "isError": false
                            }
                        }),
                        Err(err) => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id_val,
                            "result": {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": serde_json::to_string(&err).unwrap_or_default()
                                    }
                                ],
                                "isError": true
                            }
                        }),
                    }
                }
                _ => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "error": {
                        "code": -32601,
                        "message": format!("Method not found: {}", method)
                    }
                }),
            };
            return Some(resp);
        }

        // Legacy one-line `{"tool": "...", "arguments": {...}}` framing
        let tool = req.get("tool").and_then(|v| v.as_str()).unwrap_or("");
        let args = req.get("arguments").unwrap_or(&serde_json::Value::Null);
        let outcome = match backend {
            McpBackend::LiveDaemon {
                session,
                data_dir,
                log_dir,
                allow_autostart,
            } => self.invoke_tool_live(session, data_dir, log_dir, *allow_autostart, tool, args),
            McpBackend::InMemory { coordinator } => {
                self.invoke_tool(coordinator, tool, args, now_epoch_ms)
            }
        };
        Some(match outcome {
            Ok(val) => serde_json::json!({ "status": "ok", "result": val }),
            Err(err) => serde_json::json!({ "status": "error", "error": err }),
        })
    }

    fn require_scope(&self, scope: CapabilityScope) -> Result<(), ErrorDetail> {
        if self.caller.capabilities.contains(&scope) {
            Ok(())
        } else {
            Err(ErrorDetail {
                code: ErrorCode::PermissionDenied,
                message: format!("Caller lacks required capability scope {:?}", scope),
                retryable: false,
                retry_after_ms: None,
            })
        }
    }
}
