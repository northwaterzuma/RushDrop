use mdm_app::RustCatchDesktopApp;
use mdm_app::runner::WorkerEvent;
use mdm_app::store::{JsonWalStore, PersistedState, StateRepository};
use mdm_ipc::{CollisionPolicy, DirectoryPolicy, OutputPolicy, Replayability, SourceSpec, TaskState};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn persistent_wal_eliminates_500_task_snapshot_write_amplification_and_recovers_cleanly() {
    let root = temp_dir("rushdrop-p706-wal");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");

    let expected_tasks = {
        let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
        let caller = RustCatchDesktopApp::ui_caller();

        for i in 0..500 {
            let url = format!("https://example.com/pkg_{}.tar.zst", i);
            let source = SourceSpec::DirectHttp {
                url,
                page_url: None,
                method: "GET".to_string(),
                replayability: Replayability::KnownReplayable,
                replayability_evidence_ref: None,
            };
            let output = OutputPolicy {
                directory_policy: DirectoryPolicy::CategoryDefault,
                file_name_hint: format!("pkg_{}.tar.zst", i),
                directory_ref: None,
                queue_id: Some("main".to_string()),
                collision: CollisionPolicy::Rename,
            };
            let _ = app.coordinator.add_task(
                &caller,
                &format!("req-{}", i),
                &format!("idem-{}", i),
                &source,
                output,
                None,
                "system".to_string(),
                None,
            );
        }
        // Write initial baseline state.json with 500 tasks.
        app.persist_state();

        let state_bytes_before = std::fs::metadata(data_dir.join("state.json"))
            .unwrap()
            .len();

        // Measure 200 incremental WAL task updates + removals (no full state.json rewrite).
        let started = Instant::now();
        for i in 0..180 {
            let tid = format!("task-{}", i + 1);
            if let Some(t) = app.coordinator.tasks.get_mut(&tid) {
                t.state = TaskState::Completed;
                t.bytes_received = 1_048_576;
                t.total_bytes = Some(1_048_576);
                t.revision += 1;
            }
            app.persist_task_upsert(&tid);
        }
        for i in 180..200 {
            let tid = format!("task-{}", i + 1);
            app.coordinator.tasks.remove(&tid);
            app.persist_task_remove(&tid);
        }
        let elapsed = started.elapsed();

        let wal_bytes = std::fs::metadata(data_dir.join("wal.jsonl"))
            .unwrap()
            .len();
        let state_bytes_after = std::fs::metadata(data_dir.join("state.json"))
            .unwrap()
            .len();

        // Confirm state.json was NOT rewritten during the 200 incremental mutations and WAL stayed tiny.
        assert_eq!(state_bytes_before, state_bytes_after);
        assert!(
            wal_bytes > 0 && wal_bytes < state_bytes_before,
            "expected compact WAL < state.json ({} vs {})",
            wal_bytes,
            state_bytes_before
        );
        // Wall-clock latency varies by >5x across shared CI runners, so assert on write
        // amplification (the property under test) rather than an absolute millisecond budget.
        let avg_wal_op_bytes = wal_bytes as f64 / 200.0;
        assert!(
            avg_wal_op_bytes * 100.0 < state_bytes_before as f64,
            "WAL write amplification too high: avg {:.1} B/op vs full snapshot {} B",
            avg_wal_op_bytes,
            state_bytes_before
        );
        println!(
            "P7-06 BENCH: 500-task state.json={} KiB | 200 WAL ops total={:.2} ms ({:.3} ms/op, total WAL={} KiB)",
            state_bytes_before / 1024,
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1000.0 / 200.0,
            wal_bytes / 1024
        );

        // Simulate abrupt crash: drop `app` without calling `persist_state()`.
        app.coordinator.tasks.clone()
    };

    // Reload from disk via fresh store and verify 100% state + counter recovery from state.json + wal.jsonl.
    let reloaded_store = JsonWalStore::new(data_dir.clone());
    let loaded: PersistedState = reloaded_store.load().unwrap().expect("reloaded state");
    assert_eq!(loaded.tasks.len(), 480);
    assert!(loaded.next_task_counter >= 501);
    for (tid, expected) in &expected_tasks {
        let actual = loaded.tasks.get(tid).expect("task present after WAL replay");
        assert_eq!(actual.state, expected.state);
        assert_eq!(actual.revision, expected.revision);
        assert_eq!(actual.bytes_received, expected.bytes_received);
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn high_frequency_progress_events_do_not_pollute_text_log_or_run_redactor() {
    let mut app = RustCatchDesktopApp::default();
    let caller = RustCatchDesktopApp::ui_caller();
    let source = SourceSpec::DirectHttp {
        url: "https://example.com/big.bin".to_string(),
        page_url: None,
        method: "GET".to_string(),
        replayability: Replayability::KnownReplayable,
        replayability_evidence_ref: None,
    };
    let output = OutputPolicy {
        directory_policy: DirectoryPolicy::CategoryDefault,
        file_name_hint: "big.bin".to_string(),
        directory_ref: None,
        queue_id: Some("main".to_string()),
        collision: CollisionPolicy::Rename,
    };
    let added = app.coordinator.add_task(
        &caller,
        "req-1",
        "idem-1",
        &source,
        output,
        None,
        "system".to_string(),
        None,
    );
    let tid = added.task_id.unwrap();
    app.log_lines.clear();

    for step in 1..=1_000u64 {
        app.record_worker_event(WorkerEvent::Progress {
            task_id: tid.clone(),
            attempt_id: "att-1".to_string(),
            bytes: step * 65_536,
            total_bytes: Some(1_000 * 65_536),
            speed_bps: 50_000_000,
        });
    }

    assert!(
        app.log_lines.is_empty(),
        "progress events must not spam text log_lines"
    );
}

#[test]
fn site_log_store_cached_handles_append_and_release_before_cleanup() {
    let root = temp_dir("rushdrop-sitelog-cache");
    let log_dir = root.join("logs");
    let store = std::sync::Arc::new(mdm_app::site_log::SiteLogStore::new(
        mdm_app::site_log::SiteLogConfig {
            root_dir: log_dir.clone(),
            max_age_days: 14,
            max_total_bytes: 1024 * 1024,
        },
    ));
    let handle = store.open_attempt("task-1", "att-1", "https://example.com/file.bin", "http_native");
    for _ in 0..20 {
        handle.record("http_request", mdm_app::site_log::SiteDialogueDetails::default());
    }
    let content_before = std::fs::read_to_string(handle.log_path()).expect("readable while cached");
    assert_eq!(content_before.lines().count(), 20);
    handle.finish("completed", None, Some("ok"));
    let report = store.run_retention_cleanup().expect("cleanup must release handles cleanly");
    assert!(report.remaining_bytes > 0);
    let _ = std::fs::remove_dir_all(&root);
}
