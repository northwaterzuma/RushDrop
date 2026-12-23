use mdm_ipc::{default_data_directory, default_log_directory};
use rushdrop_nmhost::{
    NativeHostSession, load_allowed_origins_from_manifest, resolve_caller_origin_from_args,
};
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
        mdm_ipc::autostart::OFFICIAL_CHROME_EXTENSION_ID
    ));
    set.insert(format!(
        "moz-addon://{}/",
        mdm_ipc::autostart::OFFICIAL_FIREFOX_EXTENSION_ID
    ));
    for store_id in mdm_ipc::autostart::OFFICIAL_STORE_CHROME_IDS {
        if let Some(canon) = mdm_ipc::autostart::canonical_extension_origin(store_id) {
            set.insert(canon);
        }
    }
    set.insert("chrome-extension://rustcatchdevid000000000000000000/".to_string());
    set.insert("chrome-extension://rustcatchprodid00000000000000000/".to_string());

    let manifest_names = [
        mdm_ipc::autostart::NMH_MANIFEST_FILENAME,
        mdm_ipc::autostart::NMH_FIREFOX_MANIFEST_FILENAME,
    ];
    for name in manifest_names {
        for origin in load_allowed_origins_from_manifest(&data_dir.join(name)) {
            set.insert(origin);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        for name in manifest_names {
            for origin in load_allowed_origins_from_manifest(&parent.join(name)) {
                set.insert(origin);
            }
        }
    }
    if let Ok(env_list) = std::env::var("RUSHDROP_ALLOWED_ORIGINS")
        .or_else(|_| std::env::var("RUSTCATCH_ALLOWED_ORIGINS"))
    {
        for raw in env_list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(canon) = mdm_ipc::autostart::canonical_extension_origin(raw) {
                set.insert(canon);
            } else {
                set.insert(raw.to_string());
            }
        }
    }
    set.into_iter().collect()
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let origin = resolve_caller_origin_from_args(&args)
        .or_else(|| args.get(1).cloned())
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
