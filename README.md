<p align="center">
  <img src="assets/icons/icon-256.png" width="112" height="112" alt="RushDrop icon" />
</p>

<h1 align="center">RushDrop</h1>

<p align="center">
  <strong>Fast, native cross-platform download manager written in Rust + egui (No Electron, ~113 MB RAM)</strong><br />
  IDM-style desktop workflow · Browser video floating bar &amp; quality picker · Built for both humans and AI agents (CLI + MCP)
</p>

<p align="center">
  <a href="https://github.com/northwaterzuma/RushDrop/releases/latest"><img src="https://img.shields.io/github/v/release/northwaterzuma/RushDrop?style=flat-square" alt="Latest release" /></a>
  <a href="https://github.com/northwaterzuma/RushDrop/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/northwaterzuma/RushDrop/ci.yml?style=flat-square&label=CI" alt="CI status" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-blue?style=flat-square" alt="License" /></a>
  <a href="README_CN.md"><strong>简体中文</strong></a>
</p>

---

## Download (v0.9.2)

| Platform | Portable Bundle | Notes |
| --- | --- | --- |
| **Windows x64** | [Download `rushdrop-win64-portable.zip`](https://github.com/northwaterzuma/RushDrop/releases/latest) | Full bundle: GUI, CLI, MCP, Native Host, MV3 extension, minimal remux FFmpeg + QuickJS-ng + pre-unpacked yt-dlp (also available: lightweight `rushdrop-win64-core.zip` & `-bt` BitTorrent edition) |
| **Linux x86_64** | [Download `rushdrop-linux-x86_64-portable.tar.gz`](https://github.com/northwaterzuma/RushDrop/releases/latest) | Self-contained bundle with minimal remux FFmpeg, QuickJS-ng & pre-unpacked yt-dlp (plus `core`, `-bt`, and fnOS NAS Docker image) |
| **macOS ARM64** | [Download `rushdrop-macos-arm64-portable.tar.gz`](https://github.com/northwaterzuma/RushDrop/releases/latest) | Apple Silicon native bundle with minimal remux FFmpeg, QuickJS-ng & pre-unpacked yt-dlp (plus `core` & `-bt`) |

> **Windows 11 Smart App Control (SAC) notice**: Open-source release binaries are currently unsigned. You can inspect all SHA-256 digests in `SHA256SUMS.txt` on the Releases page or build from source.

## Package Managers

**Scoop (Windows)**

```powershell
scoop bucket add rushdrop https://github.com/northwaterzuma/RushDrop
scoop install rushdrop/rushdrop
```

**Homebrew (macOS Apple Silicon & Linux x86_64)**

```bash
brew tap northwaterzuma/rushdrop https://github.com/northwaterzuma/RushDrop
brew install northwaterzuma/rushdrop/rushdrop
```

**Winget (Windows)**

Winget v1.6.0 manifests are maintained under [`packaging/winget/manifests/n/northwaterzuma/RushDrop/`](packaging/winget/manifests/n/northwaterzuma/RushDrop/). You can test locally with `winget install --manifest packaging/winget/manifests/n/northwaterzuma/RushDrop/<version>` (official `winget install northwaterzuma.RushDrop` becomes available once submitted and merged into `microsoft/winget-pkgs`).

## Why RushDrop?

| Capability | RushDrop | Electron Downloaders | Classic Closed-Source Tools |
| --- | --- | --- | --- |
| **Runtime & Memory** | Native Rust + `egui` (**~113 MB RAM**, zero embedded browser) | Heavy Chromium runtime | Native (Windows-only) |
| **Cross-Platform** | Windows / Linux / macOS | Yes | Windows-only |
| **Multi-Segment HTTP & FTP** | RFC 9110 Range validation, 4 MiB dynamic tail-splitting, atomic checkpoints, FTP/FTPS | Often partial | Yes |
| **Video Sniffing & Muxing** | MV3 floating bar + quality picker + HLS/DASH + lossless `ffmpeg -c copy` + `socks5h://` remote DNS | Requires plugins | Partial |
| **Remote ZIP Preview** | Preview & extract single files inside remote ZIP/ZIP64 archives over HTTP Range | No | No |
| **AI-Agent Ready** | 1:1 `rushdrop-cli` + [`agent.md`](agent.md) + stdio `rushdrop-mcp` + redacted `logs/site-dialogue/` JSONL | No | No |

## Quick Start

1. Download and extract the portable archive for your platform.
2. Launch `rushdrop` (`rushdrop.exe` on Windows). On startup it automatically registers the Chrome/Edge Native Messaging Host (`com.rushdrop.bridge`) for the pinned MV3 extension ID (`dhijcoaeibjnahlopghmegilfdcebbef`) and syncs the latest `extension/` files to a cross-version stable directory:
   - Windows: `%LOCALAPPDATA%\RushDrop\extension`
   - macOS: `~/Library/Application Support/RushDrop/extension`
   - Linux: `$XDG_DATA_HOME/rushdrop/extension` (default `~/.local/share/rushdrop/extension`)
3. Open `chrome://extensions` or `edge://extensions`, enable **Developer mode**, and click **Load unpacked** on that stable folder **once**. On future RushDrop upgrades, starting the app syncs updated extension files automatically — just click the extension's refresh icon (↻) or restart the browser.
4. For proxy setups (YouTube / geo-restricted sites), open **Settings → Options**, enter your proxy (`socks5://` automatically upgrades to **`socks5h://`** for remote DNS resolution), and test connectivity.
5. If YouTube or Facebook prompts for bot verification or sign-in, click the RushDrop extension icon on that page and press **Sync current site cookies** (stored locally without logging secret values). You can also pick a fallback browser in **Settings → Options** (on Windows Chrome/Edge 127+, extension sync bypasses App-Bound Encryption).
6. **Phone / Tablet LAN Drop (HarmonyOS, iOS, Android, iPad)**: Open **Settings → LAN Web Drop** (off by default) and scan the QR code with your phone browser to paste share text or video links directly into RushDrop desktop — reusing your desktop proxy, cookies, and `yt-dlp + ffmpeg` pipeline with no mobile app required.
7. **fnOS NAS Edition (Docker)**: Deploy `ghcr.io/northwaterzuma/rushdrop-nas:latest` or import `rushdrop-fnos-docker-image.tar.gz` from Releases using [`docker/fnos/docker-compose.yml`](docker/fnos/docker-compose.yml) (guide: [`docker/fnos/README_FNOS.md`](docker/fnos/README_FNOS.md)). Push links from HarmonyOS/iOS/Android/iPad browsers straight to your NAS 24/7 with built-in proxy & Cookies management.

> Upgrading from `v0.6.x` (formerly *RustCatch*)? Remove the old unpacked extension and reload the new `extension/` folder so the native host switches to `com.rushdrop.bridge`.

## AI Agent Integration (CLI & MCP)

Every desktop action is exposed via `rushdrop-cli` and documented in [`agent.md`](agent.md):

```bash
# Inspect component verification, paths, and platform capabilities
rushdrop-cli --json doctor --verify-components

# Add a download with custom Referer and wait for completion
rushdrop-cli --json task add "https://example.com/archive.zip" --out-dir "./Downloads" --wait

# List files inside a remote ZIP without downloading the whole archive
rushdrop-cli --json zip preview "https://example.com/big.zip"

# Start the stdio MCP server (no file deletion / arbitrary shell execution by default)
rushdrop-mcp
```

All HTTP/tool exchanges are written as secret-redacted JSONL files inside `logs/site-dialogue/` so AI agents can diagnose failures directly without leaking cookies, tokens, or proxy passwords.

## Architecture

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the crate layout.

## Build & Test

```bash
# Rust workspace tests
cargo test --workspace

# Offline deterministic contract verification (25 suites)
python3 tests/run_offline_verification.py
```

## License

RushDrop is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE) for the full text and [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES) for bundled media component licenses.

## Code signing policy

Windows release binaries are built from this repository's source by GitHub Actions (`.github/workflows/release.yml`) and are currently **unsigned**. Verify downloads against `SHA256SUMS.txt` on the Releases page, or build from source.

- Only binaries built from this repository's own source code in GitHub Actions are published as releases.
- The maintainer (northwaterzuma) uses multi-factor authentication on GitHub.
