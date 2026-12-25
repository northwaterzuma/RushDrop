#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use mdm_app::RustCatchDesktopApp;
use mdm_app::clipboard::{
    ClipboardWatcher, extract_downloadable_clipboard_url, spawn_clipboard_listener,
};
use mdm_app::theme::format_speed;
use mdm_app::tray::{
    TrayEvent, find_current_thread_window_by_title, find_process_window_by_title,
    native_hide_window, native_post_close_window, native_show_and_focus_window,
};
use mdm_app::ui::AppAction;
use mdm_ipc::TaskState;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

const MAIN_WINDOW_TITLE: &str = "RushDrop Download Manager";
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icons/icon-256.png");

struct StartupArgs {
    headless: bool,
    nas_mode: bool,
    start_minimized: bool,
    data_dir: Option<PathBuf>,
    log_dir: Option<PathBuf>,
}

fn parse_startup_args() -> StartupArgs {
    let mut out = StartupArgs {
        headless: false,
        nas_mode: false,
        start_minimized: false,
        data_dir: None,
        log_dir: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--headless" => out.headless = true,
            "--nas" => {
                out.headless = true;
                out.nas_mode = true;
            }
            "--start-minimized" => out.start_minimized = true,
            "--data-dir" => {
                if let Some(val) = args.next() {
                    out.data_dir = Some(PathBuf::from(val));
                }
            }
            "--log-dir" => {
                if let Some(val) = args.next() {
                    out.log_dir = Some(PathBuf::from(val));
                }
            }
            _ => {}
        }
    }
    out
}

struct SharedDesktopApp {
    inner: Arc<Mutex<RustCatchDesktopApp>>,
    main_hwnd: Arc<AtomicUsize>,
}

impl eframe::App for SharedDesktopApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let mut hwnd = self.main_hwnd.load(Ordering::Acquire);
        if hwnd == 0 {
            hwnd = find_current_thread_window_by_title(MAIN_WINDOW_TITLE);
            if hwnd != 0 {
                self.main_hwnd.store(hwnd, Ordering::Release);
            }
        }
        let (enforce_native_hide, enforce_native_show) = {
            let mut guard = self.inner.lock().unwrap();
            let had_startup_hide = guard.startup_hide_frames_remaining > 0;
            let was_pending_show = guard.pending_show_window;
            guard.update(ctx, frame);
            (had_startup_hide && guard.hidden_to_tray, was_pending_show)
        };
        if enforce_native_show && hwnd != 0 {
            native_show_and_focus_window(hwnd);
        } else if enforce_native_hide && hwnd != 0 {
            native_hide_window(hwnd);
        }
    }
}

fn spawn_background_reactor(
    shared: Arc<Mutex<RustCatchDesktopApp>>,
    reactor_rx: mpsc::Receiver<()>,
    wake_cb: Arc<dyn Fn() + Send + Sync>,
    main_hwnd: Arc<AtomicUsize>,
    egui_ctx: egui::Context,
) {
    thread::Builder::new()
        .name("rushdrop-reactor".to_string())
        .spawn(move || {
            let mut clipboard = ClipboardWatcher::new();
            let clip_listener = spawn_clipboard_listener(wake_cb);
            let has_event_clip = clip_listener.is_some();
            let mut countdown_active = false;

            loop {
                if countdown_active {
                    match reactor_rx.recv_timeout(std::time::Duration::from_secs(1)) {
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                } else if !has_event_clip {
                    // Fallback on platforms without OS clipboard push notifications.
                    match reactor_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                } else if reactor_rx.recv().is_err() {
                    break;
                }
                while reactor_rx.try_recv().is_ok() {}

                let (should_quit, should_show, should_hide, needs_ui_repaint) = {
                    let mut app = shared.lock().unwrap();
                    app.drain_worker_events();
                    let ipc_stop = app.drain_ipc_requests();

                    if app.clipboard_monitor_enabled
                        && let Some(raw_clip) = clipboard.poll_new_text()
                        && let Some(dl_url) =
                            extract_downloadable_clipboard_url(&raw_clip, &app.category_rules)
                        && app.last_clipboard_prompt_url.as_deref() != Some(dl_url.as_str())
                    {
                        app.last_clipboard_prompt_url = Some(dl_url.clone());
                        let _ = app.prompt_download_dialog(&dl_url, None, None, Some("剪贴板"));
                    }

                    for ev in app.drain_tray_events() {
                        match ev {
                            TrayEvent::ShowWindow => {
                                app.pending_show_window = true;
                                app.pending_hide_window = false;
                                app.startup_hide_frames_remaining = 0;
                                app.hidden_to_tray = false;
                            }
                            TrayEvent::StartQueue => app.apply_action(AppAction::StartQueue),
                            TrayEvent::StopQueue => app.apply_action(AppAction::StopQueue),
                            TrayEvent::Quit => app.force_quit = true,
                        }
                    }

                    let (active_count, total_speed) = app.coordinator.tasks.values().fold(
                        (0usize, 0u64),
                        |(cnt, spd), task| {
                            if matches!(
                                task.state,
                                TaskState::Running | TaskState::Resolving | TaskState::Finishing
                            ) {
                                (cnt + 1, spd.saturating_add(task.speed_bps))
                            } else {
                                (cnt, spd)
                            }
                        },
                    );
                    let tip = if active_count > 0 {
                        format!(
                            "RushDrop - 活跃: {} | 速度: {}",
                            active_count,
                            format_speed(total_speed)
                        )
                    } else {
                        format!("RushDrop - 就绪 ({} 个任务)", app.coordinator.tasks.len())
                    };
                    if tip != app.last_tray_tip {
                        app.last_tray_tip = tip.clone();
                        if let Some(ref tray) = app.tray_handle {
                            tray.update_tooltip(&tip);
                        }
                    }

                    app.sync_fast_ipc_snapshot();
                    countdown_active = app.shutdown_countdown.active;

                    let should_quit = ipc_stop || app.force_quit;
                    let should_show = app.pending_show_window;
                    let should_hide = std::mem::take(&mut app.pending_hide_window);
                    let visible = !app.hidden_to_tray || app.open_dialog.is_some();
                    if should_quit {
                        for id in app.coordinator.tasks.keys().cloned().collect::<Vec<_>>() {
                            app.worker.cancel(&id);
                        }
                        app.force_quit = true;
                        app.persist_state();
                        if let Some(ref mut tray) = app.tray_handle {
                            tray.shutdown();
                        }
                        app.lan_drop_server = None;
                        app.lan_drop_rx = None;
                        app.ipc_server = None;
                    }
                    (should_quit, should_show, should_hide, visible)
                };

                let mut hwnd = main_hwnd.load(Ordering::Acquire);
                if hwnd == 0 && (should_show || should_hide || should_quit) {
                    hwnd = find_process_window_by_title(MAIN_WINDOW_TITLE);
                    if hwnd != 0 {
                        main_hwnd.store(hwnd, Ordering::Release);
                    }
                }
                if should_quit {
                    native_post_close_window(hwnd);
                    egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    egui_ctx.request_repaint();
                    thread::sleep(std::time::Duration::from_millis(50));
                    std::process::exit(0);
                }
                if should_show {
                    if hwnd != 0 {
                        native_show_and_focus_window(hwnd);
                        let mut app = shared.lock().unwrap();
                        app.pending_show_window = false;
                    }
                    egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    egui_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    egui_ctx.request_repaint();
                } else if should_hide {
                    native_hide_window(hwnd);
                    egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                } else if needs_ui_repaint {
                    egui_ctx.request_repaint();
                }
            }
        })
        .expect("spawn rushdrop-reactor thread");
}

fn main() -> eframe::Result<()> {
    let startup = parse_startup_args();
    let data_dir = startup
        .data_dir
        .unwrap_or_else(mdm_app::default_data_directory);
    let log_dir = startup
        .log_dir
        .unwrap_or_else(mdm_app::default_log_directory);

    if startup.headless {
        let env_nas = std::env::var("RUSHDROP_NAS_MODE")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false);
        if let Err(err) =
            mdm_app::run_headless_daemon_with_options(data_dir, log_dir, startup.nas_mode || env_nas)
        {
            eprintln!("RushDrop headless daemon failed: {}", err);
            std::process::exit(10);
        }
        return Ok(());
    }

    let start_minimized = startup.start_minimized;
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(MAIN_WINDOW_TITLE)
        .with_inner_size([1024.0, 640.0])
        .with_min_inner_size([720.0, 420.0])
        .with_visible(!start_minimized);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "RushDrop",
        native_options,
        Box::new(move |cc| {
            let mut app = RustCatchDesktopApp::new_persistent(data_dir.clone(), log_dir.clone());
            app.ensure_official_browser_bridge_registered();
            app.ensure_autostart_registered_if_enabled();
            let _ = app.sync_bundled_extension_to_stable_dir();
            let effective_cjk =
                app.use_system_cjk_font || mdm_app::fonts::env_requests_system_cjk_font();
            mdm_app::fonts::install_chinese_font_with_option(&cc.egui_ctx, effective_cjk);
            app.fonts_applied_system_cjk = effective_cjk;
            let sys_dark = cc
                .egui_ctx
                .system_theme()
                .map(|t| t == egui::Theme::Dark);
            mdm_app::theme::apply_idm_theme(&cc.egui_ctx, app.theme_mode, sys_dark);
            app.applied_theme_mode = Some((app.theme_mode, sys_dark));

            let (reactor_tx, reactor_rx) = mpsc::channel::<()>();
            let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let _ = reactor_tx.send(());
            });

            app.worker.set_wake_callback(Arc::clone(&wake_cb));
            app.attach_system_tray(Some(Arc::clone(&wake_cb)));
            app.configure_start_minimized(start_minimized);
            if let Err(err) =
                app.attach_ipc_server(&data_dir, &log_dir, Some(Arc::clone(&wake_cb)))
            {
                app.log_store.append_daemon(
                    "error",
                    "ipc",
                    &format!("Failed to start local control IPC server: {}", err),
                );
            }

            let main_hwnd = Arc::new(AtomicUsize::new(find_current_thread_window_by_title(
                MAIN_WINDOW_TITLE,
            )));
            let shared = Arc::new(Mutex::new(app));
            spawn_background_reactor(
                Arc::clone(&shared),
                reactor_rx,
                wake_cb,
                Arc::clone(&main_hwnd),
                cc.egui_ctx.clone(),
            );

            Ok(Box::new(SharedDesktopApp {
                inner: shared,
                main_hwnd,
            }))
        }),
    )
}
