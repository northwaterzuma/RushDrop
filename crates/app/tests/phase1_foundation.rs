use mdm_app::{
    DownloadEngineMode, JsonWalStore, ManagedChild, PersistedState, RustCatchDesktopApp,
    SiteDialogueDetails, SiteLogConfig, SiteLogStore, StartRequest, StateRepository, WorkerEvent,
    reconcile_recovered_state, spawn_worker_with_config,
};
use mdm_ipc::{ErrorCode, TaskPhase, TaskState};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn temp_root(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{}-{}", prefix, uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_all_files_text(dir: &Path) -> String {
    let mut out = String::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.push_str(&read_all_files_text(&p));
            } else if let Ok(text) = std::fs::read_to_string(&p) {
                out.push_str(&text);
                out.push('\n');
            }
        }
    }
    out
}

#[test]
fn test_persistence_roundtrip_and_crash_reconciliation() {
    let root = temp_root("rustcatch-p1-persist");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");

    {
        let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
        for idx in 1..=4 {
            let url = format!("https://example.com/file{}.zip", idx);
            assert!(app.prepare_add_url(&url));
            app.pending_start_now = false;
            assert!(app.confirm_pending_download());
        }
        assert_eq!(app.coordinator.tasks.len(), 4);
        assert_eq!(app.add_url_history.len(), 4);

        if let Some(t1) = app.coordinator.tasks.get_mut("task-1") {
            t1.state = TaskState::Running;
            t1.attempt_id = Some("att-1".to_string());
            t1.phase = Some(TaskPhase::Transfer);
            t1.bytes_received = 4096;
        }
        if let Some(t2) = app.coordinator.tasks.get_mut("task-2") {
            t2.state = TaskState::Completed;
            t2.bytes_received = 8192;
        }
        if let Some(t3) = app.coordinator.tasks.get_mut("task-3") {
            t3.state = TaskState::Paused;
            t3.bytes_received = 1024;
        }
        if let Some(t4) = app.coordinator.tasks.get_mut("task-4") {
            t4.state = TaskState::Cancelling;
            t4.attempt_id = Some("att-4".to_string());
        }
        app.persist_state();
    }

    // Re-open after simulated crash
    let recovered = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    assert_eq!(recovered.coordinator.tasks.len(), 4);
    assert_eq!(recovered.add_url_history.len(), 4);

    let t1 = recovered.coordinator.tasks.get("task-1").unwrap();
    assert_eq!(t1.state, TaskState::Paused);
    assert_eq!(t1.attempt_id, None);
    assert_eq!(t1.bytes_received, 4096);

    let t2 = recovered.coordinator.tasks.get("task-2").unwrap();
    assert_eq!(t2.state, TaskState::Completed);

    let t3 = recovered.coordinator.tasks.get("task-3").unwrap();
    assert_eq!(t3.state, TaskState::Paused);

    let t4 = recovered.coordinator.tasks.get("task-4").unwrap();
    assert_eq!(t4.state, TaskState::Cancelled);
    assert_eq!(t4.attempt_id, None);

    // Direct reconcile helper sanity check
    let mut dummy = PersistedState::default();
    assert_eq!(reconcile_recovered_state(&mut dummy), 0);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_persistence_refuses_overwrite_higher_schema_version() {
    let root = temp_root("rustcatch-p1-schema");
    let store = JsonWalStore::new(root.clone());
    let future_json = r#"{"schema_version": 999, "future_field": "preserve-me"}"#;
    std::fs::write(store.state_path(), future_json).unwrap();

    let err = store.save(&PersistedState::default()).unwrap_err();
    assert_eq!(err.code, ErrorCode::UnsupportedVersion);

    let on_disk = std::fs::read_to_string(store.state_path()).unwrap();
    assert!(on_disk.contains("999"));
    assert!(on_disk.contains("preserve-me"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_site_dialogue_log_and_zero_secret_leakage() {
    let root = temp_root("rustcatch-p1-sitelog");
    let store = Arc::new(SiteLogStore::new(SiteLogConfig {
        root_dir: root.clone(),
        ..Default::default()
    }));

    let secret_url = "https://cdn.example.com/file.mp4?sig=SIGN999&token=TOK888&id=42";
    let handle = store.open_attempt("task-77", "att-3", secret_url, "http_native");

    let mut req_headers = BTreeMap::new();
    req_headers.insert("Cookie".to_string(), "session=SUPERSECRET".to_string());
    req_headers.insert("Authorization".to_string(), "Bearer SECRET_JWT".to_string());
    req_headers.insert("User-Agent".to_string(), "RustCatch/0.2".to_string());

    handle.record(
        "http_request",
        SiteDialogueDetails {
            method: Some("GET".to_string()),
            url: Some(secret_url.to_string()),
            req_headers,
            body_preview: Some(format!(
                "Cookie: session=SUPERSECRET\nAuthorization: Bearer SECRET_JWT\nGET {}",
                secret_url
            )),
            hint_for_ai: Some("Bearer SECRET_JWT rejected at edge".to_string()),
            ..Default::default()
        },
    );
    handle.finish("failed", Some("AuthRequired"), Some("Cookie: session=SUPERSECRET"));

    assert!(handle.log_path().exists());
    let file_name = handle.log_path().file_name().unwrap().to_string_lossy();
    assert!(file_name.ends_with("__cdn.example.com.jsonl"));
    assert!(root.join("index.jsonl").exists());

    let all_text = read_all_files_text(&root);
    for secret in ["SUPERSECRET", "SECRET_JWT", "SIGN999", "TOK888"] {
        assert!(
            !all_text.contains(secret),
            "Secret '{}' leaked into log directory!",
            secret
        );
    }
    assert!(all_text.contains("id=42"));
    assert!(all_text.contains("REDACTED"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_site_log_retention_cleanup_enforces_age_and_size_caps() {
    let root = temp_root("rustcatch-p1-retention");
    let store = SiteLogStore::new(SiteLogConfig {
        root_dir: root.clone(),
        max_age_days: 7,
        max_total_bytes: 512,
    });

    let old_dir = root.join("site-dialogue").join("2020-01-01");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(old_dir.join("old.jsonl"), vec![b'a'; 120]).unwrap();

    let recent_dir = root.join("site-dialogue").join("2099-01-01");
    std::fs::create_dir_all(&recent_dir).unwrap();
    std::fs::write(recent_dir.join("first.jsonl"), vec![b'b'; 400]).unwrap();
    thread::sleep(Duration::from_millis(30));
    std::fs::write(recent_dir.join("second.jsonl"), vec![b'c'; 400]).unwrap();

    let report = store.run_retention_cleanup().unwrap();
    assert!(!old_dir.exists(), "expired date directory must be removed");
    assert!(report.removed_dirs >= 1);
    assert!(report.remaining_bytes <= 512);
    assert!(root.join("retention.json").exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_process_tree_kill_completes_under_500ms() {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "ping -n 20 127.0.0.1 >nul"]);
        c
    };
    #[cfg(unix)]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 20"]);
        c
    };
    cmd.stdout(Stdio::null()).stderr(Stdio::null());

    let mut managed = ManagedChild::spawn(&mut cmd).expect("spawn child");
    thread::sleep(Duration::from_millis(80));

    let started = Instant::now();
    managed.kill_tree();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(500),
        "process tree termination took {:?} (>= 500ms)",
        elapsed
    );
    assert!(
        managed.try_wait().unwrap().is_some(),
        "root child must have exited after kill_tree"
    );
}

#[test]
fn test_concurrent_worker_pool_and_cancel_do_not_deadlock() {
    let root = temp_root("rustcatch-p1-worker");
    let log_store = Arc::new(SiteLogStore::new(SiteLogConfig {
        root_dir: root.clone(),
        ..Default::default()
    }));
    let (handle, events) = spawn_worker_with_config(Arc::clone(&log_store), 2);

    for i in 1..=3 {
        handle.start(StartRequest {
            task_id: format!("task-{}", i),
            attempt_id: format!("att-{}", i),
            page_url: format!("https://youtu.be/test_{}", i),
            file_name_hint: format!("video_{}.mp4", i),
            output_dir: None,
            media_intent: None,
            engine_mode: DownloadEngineMode::Auto,
            max_connections: 8,
            network_mode: "system".to_string(),
            proxy_url: None,
            ytdlp_cookies_file: None,
            ytdlp_cookies_from_browser: None,
            referer: None,
            audio_url: None,
            hf_source: None,
            hf_sub_files: Vec::new(),
            hf_token: None,
        });
    }
    let _ = handle.cancel("task-3");

    let mut terminal_count = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while terminal_count < 3 && Instant::now() < deadline {
        if let Ok(evt) = events.recv_timeout(Duration::from_millis(200)) {
            if matches!(
                evt,
                WorkerEvent::Failed { .. }
                    | WorkerEvent::Completed { .. }
                    | WorkerEvent::Cancelled { .. }
            ) {
                terminal_count += 1;
            }
        }
    }
    assert_eq!(terminal_count, 3, "all 3 tasks must reach terminal event");
    assert!(root.join("index.jsonl").exists());

    let _ = std::fs::remove_dir_all(&root);
}
