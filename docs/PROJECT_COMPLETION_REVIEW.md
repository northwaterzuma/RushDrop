# RustCatch 全项目完工评审报告（P0–P5 交付对照）

> 本评审基于仓库真实提交、GitHub Actions 三平台 CI 实测与 Windows Release `.exe` 端到端实测结果生成，严格按事实标注 `[已验证]`、`[未验证]` 与 `needs_env`。

---

## 1. 阶段交付总览

| 阶段 / 任务 | 范围 | 状态 | 核心证据 |
|---|---|---|---|
| **P0–P4 & v0.2.0 Release** | 架构重塑、原生多段 HTTP、yt-dlp/FFmpeg 锁、egui 虚拟滚动、CLI & `agent.md`、v0.2.0 便携包 | `[已验证]` | `main` `b01e207`、Release `v0.2.0`、`WorkingSet_MB=111.78~112.02`、`doctor --verify-components=resolved_verified` |
| **v0.3 Phase A/B/C & v0.3.0 Release** | Windows 托盘与自启、`nmhost` 4 阶段桥接与 MV3 扩展、5 类后缀规则、严格代理路由与一键测通 | `[已验证]` | `main` `c0c28a8`、Release `v0.3.0`（Run `49993120779`, `213,032,891 B`）、Win `.exe` 内存 `112.16 MB` |
| **P5-T03（full_parity）** | 远程 ZIP/ZIP64 Range 预览、单文件 Deflate/Stored 提取、完成后通知/开目录/`>=30s` 可取消关机倒计时 | `[已验证]` | `0a4464d` / `971cb0c`、CI Run `49995496605`（三平台 4/4 `success`, 105 passed）、`run_p5_t03_exe_e2e.py` 6/6 全过 |
| **P5-T02（full_parity）** | 静态 HTML 四步抓取向导 + 有界 BFS 离线改写（阻断 SSRF）+ 非破坏周期同步（`.prev.bak`/`.conflict.bak`/404 保全） | `[已验证]` | `2ec0c6f`、CI Run `50032790050`（三平台 4/4 `success`, 107 passed）、`run_p5_t02_exe_e2e.py` 5/5 全过 |
| **P5-T01（full_parity）** | 原生 FTP/FTPS 引擎（`EPSV`/`PASV`、显式 `AUTH TLS + PROT P` 拒降明文、`REST` 续传与 `MDTM` 变更重置 `.part`）、`sftp://` 显式拒绝、HTTP Basic & RFC 7616 `SHA-256` Digest | `[已验证]`（Win+Linux） | `a54881d` / `c13dda8`、CI Run `50037752847` Win/Ubuntu 115/115、Win `.exe` E2E 4/4（macOS 队列延迟未完） |
| **P5-T04（cross_platform）** | macOS LaunchAgent / Linux XDG `.desktop` 自启、Chromium/Edge/Firefox 跨平台 NMH 路径与 `allowed_extensions` 清单、`doctor.platform`、`PLATFORM_MATRIX.md` | `[已验证]`（Win+Linux） | `34bc446`、CI Run `50040630306` Win/Ubuntu 120/120、`run_p5_t04_exe_e2e.py` 3/3（Win 内存 `112.15 MB`；macOS `154261644763` 队列排队待查） |

---

## 2. 质量与安全护栏核验

1. **规格锁零漂移**：`docs/agent-spec/` 下 33 个 `CHECKSUMS.sha256` 受保护文件自始至终保持 100% 未改动，每轮 CI `Verify Agent Spec Checksums` 均为 `success`。
2. **CLI 与 `agent.md` 1:1 契约**：`test_every_cli_subcommand_is_documented_in_agent_md` 强制校验每个子命令与核心全局选项都已写入 [agent.md](../agent.md)。
3. **凭据零泄漏与零静默降级**：
   - `site-dialogue/*.jsonl` 对 HTTP `Authorization`/`Cookie`/`Proxy-Authorization`、代理密码、签名 URL 参数及 FTP `PASS`（统一记录 `PASS REDACTED`）全面脱敏。
   - 手动代理失败绝不静默直连；跨站 HTTP 重定向强制剥离凭据；FTPS 显式/隐式 TLS 握手失败拒绝降级明文；`sftp://` 明确返回退出码 `2`；ZIP `Accept-Ranges: none` / HTTP `200` 拒绝整包回退下载；抓取器永久阻断 `file://` 与云元数据 `169.254.*`。
4. **资源与稳定性门禁**：Windows 实测 `rustcatch.exe --start-minimized` 空闲内存稳定在 **111.78 ~ 115.36 MB** 区间，5,000 任务虚拟表格渲染处于单帧预算内，`daemon stop` 退出码稳定为 `0` 且清理 `control.endpoint.json`。

---

## 3. 诚实保留的 `needs_env` / `[未验证]` 边界（不伪造达标）

以下外部环境依赖项受限于当前无真实桌面外设/域控环境，均按规则如实标记为 `needs_env` / `[未验证]`，待对应实体环境就绪后即可直接复测：

1. **Active Directory / 企业 SSPI 域控认证（NTLM / Kerberos / Negotiate）**：当前 HTTP 引擎已实现 Basic 与 RFC 7616 `SHA-256` Digest，纯 `Negotiate`/`NTLM`/`Kerberos` 且无 Basic/Digest 时返回清晰 `AuthRequired` 提示；真实 Win32 SSPI token 协商需企业 AD 域控环境实测（`needs_env`）。
2. **macOS 与 Linux 真机 GUI 会话及原生托盘**：非 Windows 平台已接入 LaunchAgent、XDG `.desktop`、`open`/`xdg-open`、UDS IPC 与跨浏览器 NMH 注册路径，但在桌面面板上刻意保留 `tray_supported=false`（不伪造无实效托盘图标），且 macOS/Linux 真机桌面交互与 HiDPI GUI 需物理桌面会话验收（`needs_env`）。
3. **公网真实 Chrome/Edge/Firefox 商店签名扩展联调与公网实测 YouTube 账户/高码流样本**：`nmhost` <-> Core stdio 握手及 JS 语法已验证，浏览器商店扩展打包签名及实时页面弹窗点击需真实浏览器交互环境（`needs_env`）；YouTube 管线与 `COMPONENT_LOCK.json` 已通过脱机/门禁与 Release 校验，受控授权账号/高并发公网流需真机网络验收（`needs_env`）。
4. **macOS / Linux 安装器与代码签名**：Windows 便携包已由 CI Release 生成并解包验证；macOS `.dmg`/公证与 Linux `.deb`/`.AppImage` 签名打包需签名凭据（`needs_env`）。
