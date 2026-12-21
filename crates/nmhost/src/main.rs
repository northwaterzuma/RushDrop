use mdm_app::{default_data_directory, default_log_directory};
use rushdrop_nmhost::{NativeHostSession, load_allowed_origins_from_manifest};
use std::collections::BTreeSet;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn collect_allowed_origins(data_dir: &std::path::Path) -> Vec<String> {
    let mut set = BTreeSet::new();
    set.insert(format!(
        "chrome-extension://{}/",
        mdm_app::autostart::OFFICIAL_CHROME_EXTENSION_ID
    ));
    set.insert("chrome-extension://rustcatchdevid000000000000000000/".to_string());
    set.insert("chrome-extension://rustcatchprodid00000000000000000/".to_string());

    for origin in load_allowed_origins_from_manifest(&data_dir.join("com.rushdrop.bridge.json")) {
        set.insert(origin);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        for origin in load_allowed_origins_from_manifest(&parent.join("com.rushdrop.bridge.json")) {
            set.insert(origin);
        }
    }
    if let Ok(env_list) = std::env::var("RUSHDROP_ALLOWED_ORIGINS")
        .or_else(|_| std::env::var("RUSTCATCH_ALLOWED_ORIGINS"))
    {
        for raw in env_list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            set.insert(raw.to_string());
        }
    }
    set.into_iter().collect()
}

fn main() -> io::Result<()> {
    let origin = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "chrome-extension://rustcatchdevid000000000000000000/".to_string());
    let data_dir = default_data_directory();
    let log_dir = default_log_directory();
    let allowed = collect_allowed_origins(&data_dir);

    let mut session = NativeHostSession::new(allowed, origin);
    session.set_core_forward_dirs(data_dir, log_dir);

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    while let Some(frame_res) = NativeHostSession::read_native_frame(&mut reader)? {
        let now_ms = current_epoch_ms();
        let resp = match frame_res {
            Ok(bytes) => session.handle_raw_frame(&bytes, now_ms),
            Err(err) => mdm_ipc::BrowserBridgeResponse::error(
                "frame-err",
                err.code,
                err.message,
                false,
                None,
            ),
        };
        NativeHostSession::write_native_frame(&mut writer, &resp)?;
    }
    Ok(())
}
