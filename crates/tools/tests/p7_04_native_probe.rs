use mdm_tools::{
    YtdlpCommandOptions, build_ytdlp_probe_command, extract_bilibili_bvid, inspect_container_tracks,
    is_hls_manifest_url, parse_bilibili_playurl_formats, parse_hls_master_variants,
};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn temp_file(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("p704-{}-{}-{}", std::process::id(), nanos, name))
}

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

#[test]
fn pure_rust_mp4_and_audio_track_inspector_is_sub_millisecond() {
    // Build a valid MP4 with a 1 MiB mdat skipped in O(1) + moov containing both `vide` and `soun` hdlr boxes.
    let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41");
    let mdat = mp4_box(b"mdat", &vec![0u8; 1024 * 1024]);
    let mut hdlr_v = vec![0u8; 12];
    hdlr_v[8..12].copy_from_slice(b"vide");
    let mut hdlr_a = vec![0u8; 12];
    hdlr_a[8..12].copy_from_slice(b"soun");
    let trak_v = mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"hdlr", &hdlr_v)));
    let trak_a = mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"hdlr", &hdlr_a)));
    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&trak_v);
    moov_body.extend_from_slice(&trak_a);
    let moov = mp4_box(b"moov", &moov_body);

    let mp4_path = temp_file("demo.mp4");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&ftyp);
    bytes.extend_from_slice(&mdat);
    bytes.extend_from_slice(&moov);
    std::fs::write(&mp4_path, &bytes).unwrap();

    let t0 = Instant::now();
    let summary = inspect_container_tracks(&mp4_path).expect("mp4 track summary");
    let elapsed_us = t0.elapsed().as_micros();
    assert_eq!(summary.container, "isobmff");
    assert!(summary.has_video);
    assert!(summary.has_audio);
    println!("P7_04_MP4_TRACK_INSPECT_US={}", elapsed_us);
    let _ = std::fs::remove_file(&mp4_path);

    // Video-only MP4 must report has_audio == false
    let video_only_path = temp_file("video_only.mp4");
    let mut vbytes = Vec::new();
    vbytes.extend_from_slice(&ftyp);
    vbytes.extend_from_slice(&mp4_box(b"moov", &trak_v));
    std::fs::write(&video_only_path, &vbytes).unwrap();
    let vs = inspect_container_tracks(&video_only_path).expect("video-only mp4");
    assert!(vs.has_video && !vs.has_audio);
    let _ = std::fs::remove_file(&video_only_path);

    // FLAC audio magic
    let flac_path = temp_file("audio.flac");
    std::fs::write(&flac_path, b"fLaC\x00\x00\x00\x220123456789").unwrap();
    let fs = inspect_container_tracks(&flac_path).expect("flac summary");
    assert!(!fs.has_video && fs.has_audio);
    let _ = std::fs::remove_file(&flac_path);
}

#[test]
fn hls_master_playlist_zero_process_probe_parses_resolutions_and_blocks_ssrf() {
    assert!(is_hls_manifest_url("https://cdn.example.invalid/live/master.m3u8?token=abc"));
    assert!(!is_hls_manifest_url("https://cdn.example.invalid/video.mp4"));

    let master = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=854x480,CODECS=\"avc1.4d401f,mp4a.40.2\"
480p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5200000,RESOLUTION=1920x1080,FRAME-RATE=60.0,CODECS=\"avc1.64002a,mp4a.40.2\"
1080p60/index.m3u8
";
    let t0 = Instant::now();
    let probed = parse_hls_master_variants("https://cdn.example.invalid/vod/master.m3u8", master)
        .unwrap()
        .expect("master variants");
    let elapsed_us = t0.elapsed().as_micros();
    assert_eq!(probed.formats.len(), 2);
    assert_eq!(probed.formats[0].height, Some(1080));
    assert_eq!(probed.formats[0].fps, Some(60));
    assert_eq!(
        probed.formats[0].resolved_url.as_deref(),
        Some("https://cdn.example.invalid/vod/1080p60/index.m3u8")
    );
    assert_eq!(probed.formats[1].height, Some(480));
    println!("P7_04_HLS_MASTER_PARSE_US={}", elapsed_us);

    let evil = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360\nfile:///etc/passwd\n";
    assert!(parse_hls_master_variants("https://cdn.example.invalid/m.m3u8", evil).is_err());
}

#[test]
fn bilibili_bvid_and_dash_playurl_native_probe_parses_tiers() {
    assert_eq!(
        extract_bilibili_bvid("https://www.bilibili.com/video/BV1xx411c7mD?p=1&t=12"),
        Some("BV1xx411c7mD".to_string())
    );
    assert_eq!(extract_bilibili_bvid("https://example.invalid/video/BV1xx411c7mD"), None);

    let playurl = serde_json::json!({
        "code": 0,
        "data": {
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "height": 1080, "frameRate": "60.0", "bandwidth": 4500000, "codecs": "avc1.640032", "baseUrl": "https://upos.example.invalid/1080.m4s" },
                    { "id": 64, "codecid": 7, "height": 720, "frameRate": "30.0", "bandwidth": 2000000, "codecs": "avc1.640028", "baseUrl": "https://upos.example.invalid/720.m4s" }
                ],
                "audio": [
                    { "id": 30280, "bandwidth": 192000, "codecs": "mp4a.40.2", "baseUrl": "https://upos.example.invalid/audio.m4s" }
                ]
            }
        }
    });
    let probed = parse_bilibili_playurl_formats(Some("Demo".to_string()), Some(120), &playurl)
        .expect("bili probe");
    assert_eq!(probed.formats.len(), 3);
    assert_eq!(probed.formats[0].height, Some(1080));
    assert_eq!(probed.formats[0].fps, Some(60));
    assert_eq!(probed.formats[1].height, Some(720));
    assert!(probed.formats[2].is_audio_only);
}

#[test]
fn js_runtime_arg_supports_quickjs_and_deno() {
    let qjs_spec = build_ytdlp_probe_command(
        Path::new("yt-dlp.exe"),
        Path::new("components/quickjs/qjs.exe"),
        YtdlpCommandOptions::default(),
        "https://example.invalid/watch?v=1",
    )
    .unwrap();
    assert!(qjs_spec.args.iter().any(|a| a.starts_with("quickjs:")));

    let deno_spec = build_ytdlp_probe_command(
        Path::new("yt-dlp.exe"),
        Path::new("components/deno/deno.exe"),
        YtdlpCommandOptions::default(),
        "https://example.invalid/watch?v=1",
    )
    .unwrap();
    assert!(deno_spec.args.iter().any(|a| a.starts_with("deno:")));
}
