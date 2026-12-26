use mdm_app::{
    AppAction, RustCatchDesktopApp, TaskRecord, UiDialog, WorkerEvent, default_download_directory,
    task_matches_category,
};
use mdm_ipc::{ErrorCode, ErrorDetail, TaskState};

#[test]
fn add_url_prepares_download_info_for_youtube_and_creates_task() {
    let mut app = RustCatchDesktopApp::default();

    assert!(app.prepare_add_url("https://youtu.be/SampleVid01"));
    assert!(matches!(app.open_dialog, Some(UiDialog::DownloadInfo)));
    assert_eq!(app.pending_media_id.as_deref(), Some("SampleVid01"));
    assert_eq!(app.pending_file_name, "youtube_SampleVid01.mp4");

    app.pending_start_now = false;
    assert!(app.confirm_pending_download());
    assert_eq!(app.coordinator.tasks.len(), 1);

    let task = app
        .coordinator
        .tasks
        .values()
        .next()
        .expect("task must exist");
    assert_eq!(task.source_kind, "page_url");
    assert_eq!(task.state, TaskState::Queued);
    assert!(task.media_intent.is_some());
    assert_eq!(
        app.add_url_history,
        vec!["https://youtu.be/SampleVid01".to_string()]
    );
    assert!(app.open_dialog.is_none());
}

#[test]
fn empty_url_reports_error_and_does_not_create_task() {
    let mut app = RustCatchDesktopApp::default();

    assert!(!app.prepare_add_url("   "));
    assert!(app.dialog_error.is_some());
    assert!(app.coordinator.tasks.is_empty());
}

#[test]
fn prepare_add_url_action_skips_the_extra_click_when_address_is_present() {
    let mut app = RustCatchDesktopApp::default();

    app.apply_action(AppAction::PrepareAddUrl(
        "https://youtu.be/SampleVid01".to_string(),
    ));

    assert!(matches!(app.open_dialog, Some(UiDialog::DownloadInfo)));
    assert_eq!(app.add_url_input, "https://youtu.be/SampleVid01");
}

#[test]
fn worker_failure_marks_task_failed_and_writes_log() {
    let mut app = RustCatchDesktopApp::default();
    assert!(app.prepare_add_url("https://youtu.be/SampleVid01"));
    assert!(app.confirm_pending_download());

    let (task_id, attempt_id) = app
        .coordinator
        .tasks
        .values()
        .next()
        .map(|task| {
            (
                task.task_id.clone(),
                task.attempt_id.clone().expect("attempt id"),
            )
        })
        .expect("task must exist");

    app.record_worker_event(WorkerEvent::Failed {
        task_id: task_id.clone(),
        attempt_id,
        error: ErrorDetail {
            code: ErrorCode::ToolUnavailable,
            message: "组件未解析".to_string(),
            retryable: false,
            retry_after_ms: None,
        },
    });

    let task = app
        .coordinator
        .tasks
        .get(&task_id)
        .expect("task must exist");
    assert_eq!(task.state, TaskState::Failed);
    assert_eq!(task.error_code.as_deref(), Some("ToolUnavailable"));
    assert!(
        app.log_lines
            .iter()
            .any(|line| line.message.contains("组件未解析"))
    );
}

#[test]
fn default_directory_is_downloads_and_prefills_download_info() {
    let dir = default_download_directory();
    assert!(
        dir.ends_with("Downloads") || dir == "Downloads",
        "default directory should be a Downloads folder, got {}",
        dir
    );

    let mut app = RustCatchDesktopApp::default();
    assert!(app.prepare_add_url("https://youtu.be/SampleVid01"));
    assert_eq!(app.pending_directory, dir);

    app.pending_start_now = false;
    assert!(app.confirm_pending_download());
    let task = app.coordinator.tasks.values().next().expect("task exists");
    assert_eq!(task.output.directory_ref.as_deref(), Some(dir.as_str()));
}

#[test]
fn category_filter_splits_finished_and_unfinished_tasks() {
    let mut app = RustCatchDesktopApp::default();
    assert!(app.prepare_add_url("https://youtu.be/SampleVid01"));
    app.pending_start_now = false;
    assert!(app.confirm_pending_download());
    let id = app.coordinator.tasks.keys().next().cloned().expect("task id");

    let all: Vec<&TaskRecord> = app.coordinator.tasks.values().collect();
    assert_eq!(all.iter().filter(|t| task_matches_category(t, "所有下载 (All Downloads)")).count(), 1);
    assert_eq!(all.iter().filter(|t| task_matches_category(t, "未完成 (Unfinished)")).count(), 1);
    assert_eq!(all.iter().filter(|t| task_matches_category(t, "已完成 (Finished)")).count(), 0);
    assert_eq!(all.iter().filter(|t| task_matches_category(t, "视频 (Video)")).count(), 1);
    assert_eq!(all.iter().filter(|t| task_matches_category(t, "主队列 (Main Queue)")).count(), 1);

    if let Some(task) = app.coordinator.tasks.get_mut(&id) {
        task.state = TaskState::Completed;
    }
    let all: Vec<&TaskRecord> = app.coordinator.tasks.values().collect();
    assert_eq!(all.iter().filter(|t| task_matches_category(t, "已完成 (Finished)")).count(), 1);
    assert_eq!(all.iter().filter(|t| task_matches_category(t, "未完成 (Unfinished)")).count(), 0);
}

#[test]
fn menu_actions_open_visible_dialogs() {
    let mut app = RustCatchDesktopApp::default();

    app.apply_action(AppAction::OpenAddUrl);
    assert!(matches!(app.open_dialog, Some(UiDialog::AddUrl)));

    app.apply_action(AppAction::OpenOptions);
    assert!(matches!(app.open_dialog, Some(UiDialog::Options)));

    app.apply_action(AppAction::OpenAbout);
    assert!(matches!(app.open_dialog, Some(UiDialog::About)));

    app.apply_action(AppAction::OpenTaskLog);
    assert!(matches!(app.open_dialog, Some(UiDialog::TaskLog)));

    app.apply_action(AppAction::CloseDialog);
    assert!(app.open_dialog.is_none());
}

#[test]
fn custom_default_download_dir_is_used_by_prepare_add_url_and_prompt_download_and_persists() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "rustcatch-ui-default-dir-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let custom_dir = tmp_dir.join("MyCustomVideos").to_string_lossy().to_string();

    {
        let mut app = RustCatchDesktopApp::new_persistent(
            tmp_dir.join("data"),
            tmp_dir.join("logs"),
        );
        app.apply_options(
            Some(custom_dir.clone()),
            8,
            0,
            "system".to_string(),
            None,
            false,
            false,
            false,
        );
        assert_eq!(app.effective_download_dir(), custom_dir);
        assert!(app.prepare_add_url("https://example.com/archive.zip"));
        assert_eq!(app.pending_directory, custom_dir);

        let prompted = app
            .prompt_download_dialog("https://example.com/report.pdf", None, None, Some("测试"))
            .expect("prompt should succeed");
        assert_eq!(prompted["directory"].as_str(), Some(custom_dir.as_str()));
        assert_eq!(app.pending_directory, custom_dir);
        assert_eq!(app.grabber_out_dir_input, custom_dir);
    }

    {
        let mut reloaded = RustCatchDesktopApp::new_persistent(
            tmp_dir.join("data"),
            tmp_dir.join("logs"),
        );
        assert_eq!(reloaded.effective_download_dir(), custom_dir);
        assert!(reloaded.prepare_add_url("https://example.com/next.zip"));
        assert_eq!(reloaded.pending_directory, custom_dir);
        let prompted = reloaded
            .prompt_download_dialog("https://example.com/next.pdf", None, None, Some("重启测试"))
            .expect("prompt should succeed after restart");
        assert_eq!(prompted["directory"].as_str(), Some(custom_dir.as_str()));
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn apply_options_normalizes_socks5_proxy_to_socks5h_for_remote_dns() {
    let mut app = RustCatchDesktopApp::default();
    app.apply_options(
        None,
        8,
        0,
        "manual".to_string(),
        Some("socks5://127.0.0.1:10808".to_string()),
        false,
        false,
        false,
    );
    assert_eq!(app.network_mode, "manual");
    assert_eq!(app.proxy_url.as_deref(), Some("socks5h://127.0.0.1:10808"));
    assert_eq!(app.options_proxy_input, "socks5h://127.0.0.1:10808");
}

#[test]
fn apply_options_auto_creates_missing_default_download_directory() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "rushdrop-ui-autocreate-dir-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let nested_dir = tmp_dir.join("level1").join("MyDownloads");
    assert!(!nested_dir.exists());
    let nested_str = nested_dir.to_string_lossy().to_string();

    let mut app = RustCatchDesktopApp::new_persistent(tmp_dir.join("data"), tmp_dir.join("logs"));
    app.apply_options(
        Some(nested_str.clone()),
        8,
        0,
        "system".to_string(),
        None,
        false,
        false,
        false,
    );
    assert!(app.dialog_error.is_none(), "unexpected error: {:?}", app.dialog_error);
    assert!(nested_dir.is_dir(), "expected apply_options to create {}", nested_dir.display());
    assert!(app.status_message.contains("已自动创建目录"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn all_modal_dialogs_render_above_modal_backdrop() {
    let app_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/app.rs"))
        .expect("read crates/app/src/app.rs");
    let show_dialogs_start = app_rs
        .find("fn show_dialogs(")
        .expect("show_dialogs must exist");
    let body = &app_rs[show_dialogs_start..];
    let mut found = 0usize;
    let mut search_from = 0usize;
    while let Some(rel) = body[search_from..].find("egui::Window::new(") {
        found += 1;
        let start = search_from + rel;
        let window_builder = body[start..]
            .split(".show(ctx")
            .next()
            .unwrap_or(&body[start..]);
        assert!(
            window_builder.contains(".order(egui::Order::Foreground)"),
            "Dialog #{} missing .order(egui::Order::Foreground) and would be trapped under modal_backdrop:\n{}",
            found,
            window_builder
        );
        search_from = start + "egui::Window::new(".len();
    }
    assert!(found >= 10, "expected at least 10 modal dialogs, found {}", found);
}

#[test]
fn download_info_dialog_stays_within_compact_viewport_with_long_probe_error() {
    use eframe::egui;

    let mut app = RustCatchDesktopApp::default();
    let long_url = format!(
        "https://www.youtube.com/watch?v=SampleVid99&{}",
        "param=value1234567890&".repeat(12)
    );
    assert!(app.prepare_add_url(&long_url));
    assert_eq!(app.open_dialog, Some(UiDialog::DownloadInfo));
    app.pending_format_probe_error = Some((0..12).map(|i| format!("stderr line {}: failed to probe format details", i)).collect::<Vec<_>>().join("\n"));

    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(900.0, 540.0));
    let mut raw = egui::RawInput::default();
    raw.screen_rect = Some(screen);

    let mut win_rect = None;
    for _ in 0..3 {
        let out = ctx.run(raw.clone(), |ctx| {
            app.show_dialogs(ctx);
        });
        let _ = out;
        let id = egui::Id::new("下载信息 (Download Info)");
        win_rect = ctx.memory(|m| m.area_rect(id));
    }
    let rect = win_rect.expect("DownloadInfo window rect must be recorded");
    assert!(
        rect.top() <= 40.0,
        "DownloadInfo dialog should anchor near the top (got top={})",
        rect.top()
    );
    assert!(
        rect.bottom() <= screen.bottom(),
        "DownloadInfo dialog bottom ({}) must fit inside viewport bottom ({}) so OK/Cancel remain visible",
        rect.bottom(),
        screen.bottom()
    );
}
