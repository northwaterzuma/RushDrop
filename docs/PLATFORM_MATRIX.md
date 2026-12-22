# RustCatch 跨平台能力矩阵（Windows / macOS / Linux）

> 本文档按实测证据严格区分 `[已验证]` 与 `[未验证]` / `needs_env`，绝不把 Windows 单平台实机验证结论直接外推为 macOS/Linux 真机通过。

---

## 1. 桌面能力与底层后端对比

| 能力项 | Windows (`x86_64-pc-windows-msvc`) | macOS (`macos-latest`) | Linux (`x86_64-unknown-linux-gnu`) | 状态判据 |
|---|---|---|---|---|
| **核心引擎与 CLI 编译测试** | Win32 MSVC CI 构建通过 + 真机 `.exe` E2E | macOS GitHub CI 编译通过 | Ubuntu CI 构建通过 + UDS IPC/进程组 | Windows/Ubuntu `[已验证]`；macOS `P5-T04` CI 待跑 |
| **开机自启（Autostart）** | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\RustCatch` (`advapi32` Win32 API) | `~/Library/LaunchAgents/com.rustcatch.app.plist` (`RunAtLoad=true` XML) | `$XDG_CONFIG_HOME/autostart/rustcatch.desktop` (XDG Desktop Entry) | 逻辑/文件往返单测全平台 `[已验证]`；macOS/Linux 真机重启自启 `needs_env` |
| **Native Messaging 注册 (`register-host`)** | `HKCU\Software\{Google\Chrome,Microsoft\Edge,Chromium,Mozilla}\NativeMessagingHosts\com.rustcatch.bridge` | `~/Library/Application Support/{Google/Chrome,Microsoft Edge,Chromium,Mozilla}/NativeMessagingHosts/com.rustcatch.bridge.json` | `$XDG_CONFIG_HOME/{google-chrome,microsoft-edge,chromium}/NativeMessagingHosts/` + `~/.mozilla/native-messaging-hosts/com.rustcatch.bridge.json` | Windows `manifest-out` 与路径解析测试 `[已验证]`；macOS/Linux 真实浏览器点击 `[未验证]` |
| **Firefox 清单格式兼容** | `allowed_extensions` 格式输出 | `allowed_extensions` 格式输出 | `allowed_extensions` 格式输出 | 单测 + CLI 实测 `[已验证]` |
| **系统托盘（Tray）** | Win32 `Shell_NotifyIconW` + 后台无阻塞消息泵（含 `--start-minimized` 与关闭隐藏） | 显式声明 `tray_supported=false`（`unimplemented_non_windows`），关闭主窗直接优雅退出 | 显式声明 `tray_supported=false`（`unimplemented_non_windows`），关闭主窗直接优雅退出 | Windows `[已验证]`；macOS/Linux 如实保留未实现差距，无伪装实现 |
| **文件打开与文件夹定位** | `explorer /select,<path>` / `cmd /C start` | `open` / `open -R`（代码已接入） | `xdg-open`（打开文件或所在目录，代码已接入） | Windows `[已验证]`；macOS/Linux 真机桌面会话 `needs_env` |
| **控制通道 IPC** | 本地 `127.0.0.1` Ephemeral TCP + 32B Random Token (`control.endpoint.json`) | Unix Domain Socket / Ephemeral TCP (`control_ipc.rs`) | Unix Domain Socket / Ephemeral TCP (`control_ipc.rs`) | CI 集成测试 `[已验证]` |
| **子进程树隔离终止** | Win32 Job Object (`AssignProcessToJobObject` / `TerminateJobObject`) | POSIX 进程组 (`setsid` + `SIGTERM`/`SIGKILL`) | POSIX 进程组 (`setsid` + `SIGTERM`/`SIGKILL`) | CI 集成测试 `[已验证]` |
| **字体与 DPI / 生僻字策略** | 内置 `NotoSansSC-subset.ttf`（空闲 ~112 MB）+ 可选 `C:\Windows\Fonts\msyh.ttc` | 内置子集 + 可选 `/System/Library/Fonts/PingFang.ttc` | 内置子集 + 可选 `NotoSansCJK-Regular.ttc` | Windows `[已验证]`；macOS/Linux HiDPI GUI 真机 `needs_env` |
| **关机后动作** | `shutdown /s /t 0`（支持 >=30s 可取消倒计时，`RUSTCATCH_DISABLE_SYSTEM_SHUTDOWN=1` 护栏） | `shutdown -h now`（需特权/桌面环境，`RUSTCATCH_DISABLE_SYSTEM_SHUTDOWN=1` 护栏） | `shutdown -h now`（需特权/polkit，`RUSTCATCH_DISABLE_SYSTEM_SHUTDOWN=1` 护栏） | Windows 倒计时取消 `[已验证]`；真实物理关机 `needs_env` |
| **发行形态** | `rustcatch-win64-portable.zip`（含校验锁定 `yt-dlp`/`deno`/`ffmpeg`） | CI Tar/Zip 二进制调试包 | CI Tar/Zip 二进制调试包 | Windows Release `v0.3.0` `[已验证]`；`.dmg`/`.AppImage`/`.deb` 安装包待独立签名机 `needs_env` |

---

## 2. `doctor --json` 平台诊断契约

运行 `rustcatch-cli doctor --json` 时，`data.platform` 必须按真实运行宿主返回以下字段（与当前构建 OS 一致）：
- `os`：`windows` / `macos` / `linux`
- `arch`：如 `x86_64` / `aarch64`
- `autostart_backend`：`windows_hkcu_run` / `macos_launch_agent_plist` / `linux_xdg_autostart_desktop`
- `nmh_backend`：`windows_hkcu_native_messaging_hosts` / `macos_application_support_json` / `linux_xdg_config_and_mozilla_json`
- `tray_backend` & `tray_supported`：仅 Windows 返回 `win32_shell_notify_icon` 与 `true`；macOS/Linux 如实返回 `unimplemented_non_windows` 与 `false`
- `open_reveal_backend` / `process_tree_backend` / `credential_redaction` / `cjk_font_bundled`

---

## 3. NAS Docker 多架构说明（fnOS / 群晖 DSM 7）

- **目标架构**：`linux/amd64` 与 `linux/arm64`（通过 `docker buildx build --platform linux/amd64,linux/arm64 -f docker/Dockerfile.nas` 构建，或直接导入 Release 离线镜像包）。
- **群晖 DSM 7 Container Manager + AriaNg 对接**：使用 [docker/synology/docker-compose.yml](file:///docker/synology/docker-compose.yml)，按需开启 `RUSHDROP_ARIA2_RPC_ENABLED=1` 并设置 `>= 16` 字符的 `RUSHDROP_ARIA2_RPC_SECRET` 与精确 `RUSHDROP_ARIA2_ALLOWED_ORIGINS`。
- **安全边界**：禁止关闭 Secret 鉴权或使用 `*` 通配 CORS；`aria2.remove` / `removeDownloadResult` 仅删记录不删磁盘文件。
