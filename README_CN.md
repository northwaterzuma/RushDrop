<p align="center">
  <img src="assets/icons/icon-256.png" width="112" height="112" alt="RushDrop icon" />
</p>

<h1 align="center">RushDrop</h1>

<p align="center">
  <strong>纯 Rust + egui 原生跨平台高速下载管理器（零 Electron，常驻约 113 MB 内存）</strong><br />
  IDM 风格经典交互 · 网页视频悬浮条与分辨率选择 · 原生支持 AI Agent 指挥（CLI + MCP）
</p>

<p align="center">
  <a href="https://github.com/northwaterzuma/RushDrop/releases/latest"><img src="https://img.shields.io/github/v/release/northwaterzuma/RushDrop?style=flat-square" alt="Latest release" /></a>
  <a href="https://github.com/northwaterzuma/RushDrop/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/northwaterzuma/RushDrop/ci.yml?style=flat-square&label=CI" alt="CI status" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-blue?style=flat-square" alt="License" /></a>
  <a href="README.md"><strong>English</strong></a>
</p>

---

## 下载（v0.9.1）

| 平台 | 便携压缩包 | 说明 |
| --- | --- | --- |
| **Windows x64** | [下载 `rushdrop-win64-portable.zip`](https://github.com/northwaterzuma/RushDrop/releases/latest) | 全能便携包：内置 GUI、CLI、MCP、Native Host、MV3 扩展及已校验的极简无损混流 FFmpeg + QuickJS-ng + 预解包 yt-dlp（另提供 ~6.6 MB 纯原生 `core` 包与 `-bt` 种子版） |
| **Linux x86_64** | [下载 `rushdrop-linux-x86_64-portable.tar.gz`](https://github.com/northwaterzuma/RushDrop/releases/latest) | 自包含便携包（极简混流 FFmpeg + QuickJS-ng + 预解包 yt-dlp，另提供 `core`、`-bt` 与飞牛 fnOS Docker 镜像） |
| **macOS ARM64** | [下载 `rushdrop-macos-arm64-portable.tar.gz`](https://github.com/northwaterzuma/RushDrop/releases/latest) | Apple Silicon 原生便携包（极简混流 FFmpeg + QuickJS-ng + 预解包 yt-dlp，另提供 `core` 与 `-bt`） |

> **Windows 11 智能应用控制（SAC）说明**：当前开源 Release 尚未进行商业代码签名。下载后可通过 Releases 页的 `SHA256SUMS.txt` 核验完整性，也可自行从源码编译。

## 包管理器一行安装

**Scoop（Windows）**

```powershell
scoop bucket add rushdrop https://github.com/northwaterzuma/RushDrop
scoop install rushdrop/rushdrop
```

**Homebrew（macOS Apple Silicon & Linux x86_64）**

```bash
brew tap northwaterzuma/rushdrop https://github.com/northwaterzuma/RushDrop
brew install northwaterzuma/rushdrop/rushdrop
```

**Winget（Windows）**

Winget v1.6.0 清单随仓维护在 [`packaging/winget/manifests/n/northwaterzuma/RushDrop/`](packaging/winget/manifests/n/northwaterzuma/RushDrop/)。可先本地测试 `winget install --manifest packaging/winget/manifests/n/northwaterzuma/RushDrop/<version>`（待提 PR 合入 `microsoft/winget-pkgs` 后即可直接使用 `winget install northwaterzuma.RushDrop`）。

## 核心特性

- **原生轻量**：纯 Rust + `egui`/`eframe`，不内嵌 Chromium / Electron，Windows 实测常驻内存约 `113 MB`，启动即开。
- **高速多段引擎**：HTTP/HTTPS `206 / 200 / 416` 严格校验、`4 MiB` 动态尾部切分、原子断点续传、全局限速、FTP/FTPS 断点下载。
- **视频悬浮条与流媒体管线**：Chrome/Edge/Firefox 扩展自动嗅探 `.m3u8`/`.mpd`/直链视频并透传 `Referer`，点击悬浮条可选分辨率；内置预解包 `yt-dlp + QuickJS-ng + 极简 FFmpeg`（仅做 `-c copy` 无损混流，不重编码），遇 SSL EOF/403 自动切换 `--impersonate chrome` 重试。
- **SOCKS5 远程 DNS 防污染**：填写 `socks5://` 时自动升级为 **`socks5h://`**，避免国内本地 DNS 污染导致测通成功但下载墙外视频失败；绝不静默回退直连（`direct_fallback=false`）。
- **远程 ZIP 预览与挑文件**：仅通过 HTTP Range 拉取远程 ZIP/ZIP64 目录结构，按需提取单个文件。
- **站点抓取与周期同步**：受限深度静态站点抓取、ETag 增量同步与完成后动作（通知/开目录/可取消关机倒计时）。
- **AI Agent 原生接入**：所有交互均提供 1:1 `rushdrop-cli` 命令（完整文档见 [`agent.md`](agent.md)）及 `rushdrop-mcp` stdio 服务；全部外部请求自动脱敏写入独立 `logs/site-dialogue/` 目录，便于 AI 排查问题。

## 快速上手

1. 解压对应平台的便携包。
2. 启动 `rushdrop`（Windows 下为 `rushdrop.exe`），程序启动时会自动为固定扩展 ID（`dhijcoaeibjnahlopghmegilfdcebbef`）注册 Chrome / Edge 宿主（`com.rushdrop.bridge`），并把包内最新 `extension/` 同步到跨版本固定目录：
   - Windows：`%LOCALAPPDATA%\RushDrop\extension`
   - macOS：`~/Library/Application Support/RushDrop/extension`
   - Linux：`$XDG_DATA_HOME/rushdrop/extension`（默认 `~/.local/share/rushdrop/extension`）
3. 打开 `chrome://extensions` 或 `edge://extensions`，开启**开发者模式**，点击**加载已解压的扩展程序**，**仅需首次**选择上述固定目录；以后升级新版 RushDrop 时，启动主程序会自动同步更新扩展文件，在扩展页点一次「刷新 ↻」或重启浏览器即可。
4. 如需代理访问 YouTube 等站点，打开顶部 **设置(S) → 选项**，填写代理地址并点击「测试代理连通性」。
5. 若 YouTube / Facebook 提示人机验证或需要登录，打开目标网站后点击浏览器工具栏的 RushDrop 扩展图标，点一次「**同步当前站点 Cookies**」即可（仅本地原子保存，日志零明文记录）；也可在 **设置 → 选项** 选择备用浏览器 Cookies 来源（Windows Chrome/Edge 127+ 推荐优先使用扩展一键同步）。
6. **手机局域网投递（鸿蒙 / iOS / 安卓 / iPad）**：打开 **设置(S) → 手机局域网投递**（默认关闭），勾选启用后用手机浏览器扫码即可直接粘贴分享文案或视频链接推送到电脑下载，100% 复用桌面端代理、已同步 Cookies 与 `yt-dlp + ffmpeg` 合并。
7. **飞牛 fnOS NAS 版（Docker / 离线镜像）**：支持在线拉取 `ghcr.io/northwaterzuma/rushdrop-nas:latest` 或在 Release 下载 `rushdrop-fnos-docker-image.tar.gz` 本地导入；使用 [`docker/fnos/docker-compose.yml`](docker/fnos/docker-compose.yml) 一键启动（详尽图文指南见 [`docker/fnos/README_FNOS.md`](docker/fnos/README_FNOS.md)），鸿蒙/iPhone/安卓/iPad 浏览器投递直下到飞牛 NAS，并自带代理与 Cookies 网页配置。

> **从旧版 `v0.6.x`（原 RustCatch）升级提示**：请在浏览器扩展页移除旧扩展后重新加载新包内的 `extension/` 目录，以切换至新的桥接名 `com.rushdrop.bridge`。

## 命令行与 AI 调用示例

```bash
# 校验内置媒体组件锁与平台能力
rushdrop-cli --json doctor --verify-components

# 添加下载任务并透传 Referer 等待完成
rushdrop-cli --json task add "https://example.com/file.zip" --out-dir "./Downloads" --wait

# 预览远程 ZIP 目录并仅提取指定文件
rushdrop-cli --json zip preview "https://example.com/big.zip"

# 启动 MCP 服务（默认禁用删文件与任意命令执行）
rushdrop-mcp
```

## 从源码构建与验证

```bash
cargo test --workspace
python3 tests/run_offline_verification.py
```

## 开源协议

基于 [GPL-3.0-or-later](LICENSE) 开源；内置第三方组件协议见 [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES)。
