use mdm_app::RustCatchDesktopApp;
use rushdrop_cli::{build_cli_command, run_cli_from_args};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_sync_http_server(payload: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let payload = Arc::new(payload);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let p = Arc::clone(&payload);
            thread::spawn(move || {
                let mut sock = stream;
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf) else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let is_head = req.lines().next().unwrap_or("").starts_with("HEAD ");
                let range_hdr = req.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("range") {
                        Some(v.trim().to_string())
                    } else {
                        None
                    }
                });
                let total = p.len();
                if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string)) {
                    if let Some((s, e)) = r.split_once('-') {
                        let start = s.parse::<usize>().unwrap_or(0);
                        let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"cli-e2e\"\r\nConnection: close\r\n\r\n",
                            end - start + 1,
                            start,
                            end,
                            total
                        );
                        let _ = sock.write_all(hdr.as_bytes());
                        if !is_head {
                            let _ = sock.write_all(&p[start..=end]);
                        }
                        let _ = sock.flush();
                        return;
                    }
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"cli-e2e\"\r\nConnection: close\r\n\r\n",
                    total
                );
                let _ = sock.write_all(hdr.as_bytes());
                if !is_head {
                    let _ = sock.write_all(&p);
                }
                let _ = sock.flush();
            });
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn collect_subcommands(cmd: &clap::Command, out: &mut BTreeSet<String>) {
    for sub in cmd.get_subcommands() {
        let name = sub.get_name();
        if name != "help" {
            out.insert(name.to_string());
            collect_subcommands(sub, out);
        }
    }
}

#[test]
fn test_every_cli_subcommand_is_documented_in_agent_md() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let agent_md_path = manifest_dir.join("..").join("..").join("agent.md");
    let agent_md = std::fs::read_to_string(&agent_md_path)
        .expect("agent.md must exist at workspace root");

    let cmd = build_cli_command();
    let mut subcommands = BTreeSet::new();
    collect_subcommands(&cmd, &mut subcommands);
    assert!(!subcommands.is_empty());

    for sub in &subcommands {
        assert!(
            agent_md.contains(sub),
            "CLI subcommand '{}' is missing from agent.md (drift detected!)",
            sub
        );
    }
    for required_flag in [
        "--json",
        "--quiet",
        "--data-dir",
        "--log-dir",
        "--timeout-ms",
        "--no-autostart",
        "--confirm-delete-files",
        "--global-bps",
        "--wait",
        "--verify-components",
    ] {
        assert!(
            agent_md.contains(required_flag),
            "Required CLI flag '{}' is missing from agent.md",
            required_flag
        );
    }
}

#[test]
fn test_cli_returns_exit_code_3_when_no_autostart_and_service_down() {
    let root = temp_dir("rustcatch-cli-down");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");

    let args = vec![
        "rushdrop-cli".to_string(),
        "--data-dir".to_string(),
        data_dir.to_string_lossy().to_string(),
        "--log-dir".to_string(),
        log_dir.to_string_lossy().to_string(),
        "--no-autostart".to_string(),
        "--json".to_string(),
        "task".to_string(),
        "list".to_string(),
    ];
    let (code, out) = run_cli_from_args(&args);
    assert_eq!(code, 3, "expected exit code 3, got {} out={}", code, out);
    assert!(out.contains("ServiceUnreachable"), "out={}", out);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_cli_ipc_e2e_download_logs_limits_and_ui_sync() {
    let payload: Vec<u8> = (0..(64 * 1024)).map(|i| ((i * 17 + 3) % 251) as u8).collect();
    let base_url = spawn_sync_http_server(payload.clone());

    let root = temp_dir("rustcatch-cli-e2e");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let d_clone = data_dir.clone();
    let l_clone = log_dir.clone();
    let server_thread = thread::spawn(move || {
        mdm_app::run_headless_daemon(d_clone, l_clone).unwrap();
    });

    // Wait briefly until control.endpoint.json is published
    let endpoint_file = data_dir.join("control.endpoint.json");
    for _ in 0..50 {
        if endpoint_file.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(endpoint_file.exists(), "headless IPC endpoint must exist");

    let run = |extra: &[&str]| -> (i32, serde_json::Value) {
        let mut args = vec![
            "rushdrop-cli".to_string(),
            "--data-dir".to_string(),
            data_dir.to_string_lossy().to_string(),
            "--log-dir".to_string(),
            log_dir.to_string_lossy().to_string(),
            "--no-autostart".to_string(),
            "--json".to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        let (code, text) = run_cli_from_args(&args);
        let json: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({ "raw": text }));
        (code, json)
    };

    // 1. doctor
    let (code, doc) = run(&["doctor"]);
    assert_eq!(code, 0, "doctor failed: {}", doc);
    assert_eq!(doc["protocol_version"], 1);

    // 2. limit set / get
    let (code, lim) = run(&["limit", "set", "--global-bps", "10485760"]);
    assert_eq!(code, 0);
    assert_eq!(lim["global_rate_limit_bps"], 10485760);
    let (code, lim_get) = run(&["limit", "get"]);
    assert_eq!(code, 0);
    assert_eq!(lim_get["global_rate_limit_bps"], 10485760);

    // 3. task add --wait
    let url = format!("{}/cli_e2e.bin?sig=CLI_SECRET_999&id=7", base_url);
    let out_dir_str = out_dir.to_string_lossy().to_string();
    let (code, added) = run(&[
        "task",
        "add",
        &url,
        "--filename",
        "cli_e2e.bin",
        "--out-dir",
        &out_dir_str,
        "--wait",
    ]);
    assert_eq!(code, 0, "task add --wait failed: {}", added);
    assert_eq!(added["snapshot"]["state"], "Completed");
    let final_file = out_dir.join("cli_e2e.bin");
    assert!(final_file.exists());
    assert_eq!(std::fs::read(&final_file).unwrap(), payload);

    // 4. task list & show
    let (code, list_val) = run(&["task", "list"]);
    assert_eq!(code, 0);
    assert_eq!(list_val["total"], 1);

    // 5. logs list & tail (verify zero secret leakage)
    let (code, logs_idx) = run(&["logs", "list"]);
    assert_eq!(code, 0);
    assert!(!logs_idx["items"].as_array().unwrap().is_empty());
    let (code, tail_val) = run(&["logs", "tail", "task-1"]);
    assert_eq!(code, 0, "logs tail failed: {}", tail_val);
    let tail_str = tail_val.to_string();
    assert!(tail_str.contains("http_request"));
    assert!(tail_str.contains("http_response"));
    assert!(!tail_str.contains("CLI_SECRET_999"));
    assert!(tail_str.contains("REDACTED"));

    // 6. delete-files without confirmation must be rejected (exit 4) and preserve disk file
    let (code, del_rej) = run(&["task", "delete-files", "task-1"]);
    assert_eq!(code, 4, "expected exit 4, got {} val={}", code, del_rej);
    assert!(final_file.exists());

    // 7. ui select-category sync
    let (code, ui_sel) = run(&["ui", "select-category", "已完成 (Finished)"]);
    assert_eq!(code, 0);
    assert_eq!(ui_sel["selected_category"], "已完成 (Finished)");

    // 8. daemon stop
    let (code, stop_val) = run(&["daemon", "stop"]);
    assert_eq!(code, 0, "daemon stop failed: {}", stop_val);

    server_thread.join().unwrap();
    assert!(
        !endpoint_file.exists(),
        "endpoint discovery file must be cleaned up on daemon exit"
    );

    // Verify unused import check stays clean if RustCatchDesktopApp is referenced
    let _ = std::mem::size_of::<RustCatchDesktopApp>();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn windows_arg_quoting_handles_spaces_quotes_and_trailing_slashes() {
    use rushdrop_cli::quote_windows_arg;

    assert_eq!(quote_windows_arg("--headless"), "--headless");
    assert_eq!(quote_windows_arg(""), "\"\"");
    assert_eq!(
        quote_windows_arg(r"C:\Program Files\RustCatch\data\"),
        r#""C:\Program Files\RustCatch\data\\""#
    );
    assert_eq!(
        quote_windows_arg(r#"say "hello"\"#),
        r#""say \"hello\"\\""#
    );
}

#[test]
fn firefox_native_host_manifest_and_cross_platform_browser_flags() {
    use rushdrop_cli::generate_firefox_native_host_manifest;

    let manifest = generate_firefox_native_host_manifest(
        "/usr/local/bin/rushdrop-nmhost",
        &["rushdrop@example.org".to_string()],
    );
    assert_eq!(manifest["name"], "com.rushdrop.bridge");
    assert_eq!(manifest["type"], "stdio");
    assert_eq!(manifest["path"], "/usr/local/bin/rushdrop-nmhost");
    assert_eq!(
        manifest["allowed_extensions"],
        serde_json::json!(["rushdrop@example.org"])
    );
    assert!(manifest.get("allowed_origins").is_none());

    let cmd = build_cli_command();
    let reg = cmd
        .find_subcommand("register-host")
        .expect("register-host subcommand");
    let browser_arg = reg
        .get_arguments()
        .find(|a| a.get_id() == "browser")
        .expect("browser arg");
    let vals: Vec<String> = browser_arg
        .get_possible_values()
        .into_iter()
        .map(|pv| pv.get_name().to_string())
        .collect();
    assert!(vals.iter().any(|v| v == "chromium"));
    assert!(vals.iter().any(|v| v == "firefox"));
}
