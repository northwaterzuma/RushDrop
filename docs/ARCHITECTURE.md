# RushDrop Architecture

- `crates/ipc` — V1 browser bridge schema, `DecimalU64`, 256 KiB framing, 4-stage HMAC-SHA256 handshake, URL redaction
- `crates/engine` — Native multi-segment HTTP/HTTPS engine, FTP/FTPS, RFC 7616 Digest auth, site grabber, periodic sync, remote ZIP Range preview, `socks5h://` normalization
- `crates/tools` — Controlled `yt-dlp + Deno + FFmpeg/ffprobe` runner with SHA-256 component lock and TLS/403 fallback
- `crates/app` — Authoritative `TaskCoordinator`, `egui/eframe` IDM-style UI (`rushdrop`), tray & autostart
- `crates/cli` / `crates/mcp` / `crates/nmhost` — `rushdrop-cli`, `rushdrop-mcp`, and `rushdrop-nmhost`
- `extension/` — Chrome/Edge MV3 bridge, floating video bar, quality menu, and media sniffer
