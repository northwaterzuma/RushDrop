use eframe::egui::{self, FontFamily};
use mdm_app::fonts::build_font_definitions;
use mdm_app::table_view::{
    SortDirection, TaskSortColumn, build_sorted_visible_ids, compute_category_counts,
    show_task_table,
};
use mdm_app::theme::{apply_idm_light_theme, format_bytes, format_eta, format_speed, snap_px};
use mdm_app::{RustCatchDesktopApp, TaskRecord};
use mdm_ipc::{
    CollisionPolicy, DirectoryPolicy, OutputPolicy, Replayability, SourceSpec, TaskState,
};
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
fn font_definitions_keep_monospace_digits_and_cjk_fallback() {
    let defs = build_font_definitions(false);
    let prop = defs
        .families
        .get(&FontFamily::Proportional)
        .expect("Proportional font family");
    assert_eq!(prop.first().map(String::as_str), Some("NotoSansSC"));

    let mono = defs
        .families
        .get(&FontFamily::Monospace)
        .expect("Monospace font family");
    assert!(mono.len() >= 2, "Monospace should retain native mono font + CJK fallback");
    assert_ne!(
        mono.first().map(String::as_str),
        Some("NotoSansSC"),
        "Monospace index 0 must stay fixed-width for aligned speeds/sizes"
    );
    assert!(mono.iter().any(|name| name == "NotoSansSC"));
}

#[test]
fn theme_formatters_and_pixel_snap_are_deterministic() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1536), "1.5 KB");
    assert_eq!(format_bytes(5 * 1024 * 1024), "5.00 MB");
    assert_eq!(format_speed(0), "0 B/s");
    assert_eq!(format_speed(2 * 1024 * 1024), "2.00 MB/s");
    assert_eq!(format_eta(500, Some(1500), 100), "10s");
    assert_eq!(format_eta(0, None, 100), "--");
    assert_eq!(snap_px(10.4, 2.0), 10.5);
}

#[test]
fn virtual_table_handles_5000_tasks_within_frame_budget() {
    let mut app = RustCatchDesktopApp::default();
    for i in 0..5000usize {
        let task_id = format!("task-{:04}", i);
        let file_name = format!("dataset_archive_{:04}.tar.gz", i);
        let mut rec = TaskRecord::new_queued(
            task_id.clone(),
            "perf-test".to_string(),
            format!("idem-{}", i),
            format!("digest-{}", i),
            &SourceSpec::DirectHttp {
                url: format!("https://cdn.example.com/files/{}", file_name),
                page_url: None,
                method: "GET".to_string(),
                replayability: Replayability::KnownReplayable,
                replayability_evidence_ref: None,
            },
            OutputPolicy {
                directory_ref: Some("Downloads".to_string()),
                file_name_hint: file_name,
                directory_policy: DirectoryPolicy::UserSelected,
                collision: CollisionPolicy::Rename,
                queue_id: Some(if i % 5 == 0 {
                    "sync".to_string()
                } else {
                    "main".to_string()
                }),
            },
            None,
            "default".to_string(),
            None,
            match i % 4 {
                0 => TaskState::Completed,
                1 => TaskState::Running,
                2 => TaskState::Paused,
                _ => TaskState::Queued,
            },
        );
        rec.queue_id = rec
            .output
            .queue_id
            .clone()
            .unwrap_or_else(|| "main".to_string());
        rec.total_bytes = Some(10_485_760);
        rec.bytes_received = match rec.state {
            TaskState::Completed => 10_485_760,
            TaskState::Running | TaskState::Paused => 4_194_304,
            _ => 0,
        };
        rec.speed_bps = if rec.state == TaskState::Running {
            2_048_000
        } else {
            0
        };
        app.coordinator.tasks.insert(task_id, rec);
    }

    let counts = compute_category_counts(&app.coordinator.tasks);
    assert_eq!(counts.all, 5000);
    assert_eq!(counts.finished, 1250);
    assert_eq!(counts.unfinished, 3750);
    assert_eq!(counts.sync_queue, 1000);
    assert_eq!(counts.main_queue, 4000);

    let filtered = build_sorted_visible_ids(
        &app.coordinator.tasks,
        "所有下载 (All Downloads)",
        "archive_4999",
        TaskSortColumn::Name,
        SortDirection::Asc,
    );
    assert_eq!(filtered, vec!["task-4999".to_string()]);

    let ctx = egui::Context::default();
    ctx.set_fonts(build_font_definitions(false));
    apply_idm_light_theme(&ctx);

    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1280.0, 800.0),
        )),
        ..Default::default()
    };

    // Warm up font atlas and first layout pass
    let _ = ctx.run(raw_input.clone(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let _ = show_task_table(
                ui,
                &app.coordinator.tasks,
                &app.selected_category,
                &mut app.selected_task_ids,
                &mut app.table_state,
            );
        });
    });

    let t0 = Instant::now();
    for _ in 0..10 {
        let _ = ctx.run(raw_input.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = show_task_table(
                    ui,
                    &app.coordinator.tasks,
                    &app.selected_category,
                    &mut app.selected_task_ids,
                    &mut app.table_state,
                );
            });
        });
    }
    let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
    println!("Phase4 5000-task virtual table avg frame = {:.3} ms", avg_ms);
    assert!(
        avg_ms < 50.0,
        "virtual table should render 5000 tasks within 50ms avg frame budget, got {:.3} ms",
        avg_ms
    );
}

#[test]
fn options_changes_persist_and_reload_cleanly() {
    let root = temp_dir("rc-p4-opts");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let custom_out = root.join("custom-downloads");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::create_dir_all(&custom_out).unwrap();
    let custom_out_str = custom_out.to_string_lossy().to_string();

    {
        let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
        assert!(!app.use_system_cjk_font);
        app.apply_options(
            Some(custom_out_str.clone()),
            12,
            2_097_152,
            "proxy".to_string(),
            Some("http://127.0.0.1:7890".to_string()),
            false,
            true,
            false,
        );
    }

    let reloaded = RustCatchDesktopApp::new_persistent(data_dir, log_dir);
    assert_eq!(
        reloaded.default_download_dir.as_deref(),
        Some(custom_out_str.as_str())
    );
    assert_eq!(reloaded.default_max_connections, 12);
    assert_eq!(reloaded.worker.global_rate_limit(), 2_097_152);
    assert_eq!(reloaded.network_mode, "manual");
    assert_eq!(
        reloaded.proxy_url.as_deref(),
        Some("http://127.0.0.1:7890")
    );
    assert!(!reloaded.close_to_tray);
    assert!(reloaded.use_system_cjk_font);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn task_table_cache_updates_on_sort_and_search_changes() {
    let mut app = RustCatchDesktopApp::default();
    for (id, name) in [("task-1", "Zulu.bin"), ("task-2", "alpha.bin"), ("task-3", "Beta.bin")] {
        let mut rec = TaskRecord::new_queued(
            id.to_string(),
            "cache-test".to_string(),
            format!("idem-{}", id),
            format!("dig-{}", id),
            &SourceSpec::DirectHttp {
                url: format!("https://example.com/{}", name),
                page_url: None,
                method: "GET".to_string(),
                replayability: Replayability::KnownReplayable,
                replayability_evidence_ref: None,
            },
            OutputPolicy {
                directory_ref: Some("Downloads".to_string()),
                file_name_hint: name.to_string(),
                directory_policy: DirectoryPolicy::UserSelected,
                collision: CollisionPolicy::Rename,
                queue_id: Some("main".to_string()),
            },
            None,
            "default".to_string(),
            None,
            TaskState::Queued,
        );
        rec.queue_id = "main".to_string();
        app.coordinator.tasks.insert(id.to_string(), rec);
    }
    let sorted = build_sorted_visible_ids(
        &app.coordinator.tasks,
        "所有下载 (All Downloads)",
        "",
        TaskSortColumn::Name,
        SortDirection::Asc,
    );
    assert_eq!(sorted, vec!["task-2", "task-3", "task-1"]);

    let ctx = egui::Context::default();
    ctx.set_fonts(build_font_definitions(false));
    apply_idm_light_theme(&ctx);
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1024.0, 600.0),
        )),
        ..Default::default()
    };
    app.table_state.sort_column = TaskSortColumn::Name;
    app.table_state.sort_direction = SortDirection::Asc;
    // Two consecutive frames exercise cache miss then cache hit.
    for _ in 0..2 {
        let _ = ctx.run(raw_input.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = show_task_table(
                    ui,
                    &app.coordinator.tasks,
                    &app.selected_category,
                    &mut app.selected_task_ids,
                    &mut app.table_state,
                );
            });
        });
    }
    app.table_state.search_query = "zulu".to_string();
    let _ = ctx.run(raw_input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let _ = show_task_table(
                ui,
                &app.coordinator.tasks,
                &app.selected_category,
                &mut app.selected_task_ids,
                &mut app.table_state,
            );
        });
    });
}
