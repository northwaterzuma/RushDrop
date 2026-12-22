use mdm_app::ControlIpcClient;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
fn event_driven_ipc_eliminates_sleep_polling_latency_and_stops_promptly() {
    let root = temp_dir("rushdrop-p701-ipc");
    let data_dir = root.join("data");
    let log_dir = root.join("logs");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&log_dir).unwrap();

    let d_clone = data_dir.clone();
    let l_clone = log_dir.clone();
    let daemon = thread::spawn(move || {
        mdm_app::run_headless_daemon_with_options(d_clone, l_clone, false).unwrap();
    });

    let wait_start = Instant::now();
    while ControlIpcClient::load_endpoint(&data_dir).is_none() {
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "daemon endpoint did not appear within 5s"
        );
        thread::sleep(Duration::from_millis(5));
    }

    // Warm up once, then measure 10 fast-path (`daemon.status`) and 10 reactor-dispatched (`task.list`) calls.
    let _ = ControlIpcClient::send_request(&data_dir, "daemon.status", serde_json::json!({}), 2000)
        .unwrap();

    let mut status_samples_ms = Vec::with_capacity(10);
    for _ in 0..10 {
        let t0 = Instant::now();
        let resp =
            ControlIpcClient::send_request(&data_dir, "daemon.status", serde_json::json!({}), 2000)
                .unwrap();
        status_samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(resp.ok);
    }

    let mut list_samples_ms = Vec::with_capacity(10);
    for _ in 0..10 {
        let t0 = Instant::now();
        let resp =
            ControlIpcClient::send_request(&data_dir, "task.list", serde_json::json!({}), 2000)
                .unwrap();
        list_samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(resp.ok);
    }

    status_samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    list_samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50_status = status_samples_ms[5];
    let p50_list = list_samples_ms[5];

    // Previously P50 was 20.5-41.0 ms due to chained 15ms + 20ms sleep-polling loops.
    assert!(
        p50_status < 5.0,
        "expected fast-read daemon.status P50 < 5.0ms, got {:.3}ms ({:?})",
        p50_status,
        status_samples_ms
    );
    assert!(
        p50_list < 5.0,
        "expected event-woken task.list P50 < 5.0ms, got {:.3}ms ({:?})",
        p50_list,
        list_samples_ms
    );

    let stop_start = Instant::now();
    let stop_resp =
        ControlIpcClient::send_request(&data_dir, "daemon.stop", serde_json::json!({}), 2000)
            .unwrap();
    assert!(stop_resp.ok);
    daemon.join().expect("daemon thread cleanly joined");
    assert!(
        stop_start.elapsed() < Duration::from_millis(500),
        "daemon stop took {:?}",
        stop_start.elapsed()
    );

    let _ = std::fs::remove_dir_all(&root);
}
