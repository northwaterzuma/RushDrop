# Privacy Policy — RushDrop Download & Media Bridge

**Last updated:** 2026-12-29  
**Project repository:** https://github.com/northwaterzuma/RushDrop  
**License:** GPL-3.0-or-later

---

## English

### 1. Zero Telemetry & Zero Third-Party Data Transmission
**RushDrop Download & Media Bridge** (the browser companion extension for the open-source RushDrop desktop download manager) does **not** collect, track, profile, sell, or transmit any user data, browsing history, cookies, or analytics to any developer-controlled or third-party server.

All processing happens strictly **on your local device**. Communication between the browser extension and the RushDrop desktop application occurs solely through the operating system's standard **Native Messaging (`stdio`)** bridge (`com.rushdrop.bridge`).

### 2. Permissions & Local-Only Purpose
| Permission | Why it is required (local-only) |
| --- | --- |
| `downloads` | Detect supported browser download items when auto-handoff is enabled, pause/cancel them only after the local RushDrop host confirms durable preparation, and resume them in the browser if handoff aborts. |
| `nativeMessaging` | Communicate over local `stdio` with the user-installed RushDrop desktop native host (`com.rushdrop.bridge`) to queue downloads, query media formats, and sync optional session cookies. |
| `storage` | Persist local user preferences inside the browser profile (auto-intercept toggle and floating download bar display mode). |
| `tabs` | Read the active tab's URL, title, and tab ID only when the user opens the popup or clicks a download button, to associate detected streams with the correct tab. |
| `webNavigation` | Reset per-tab sniffed media candidates on top-frame navigation (including SPA history updates) so stale streams from a previous page are never downloaded by mistake. |
| `webRequest` | Observe media response headers (`Content-Type`, `Content-Length`, `Content-Range`, `Referer`) locally in memory to populate the downloadable stream list for the active tab. No traffic data leaves your machine. |
| `contextMenus` | Add a right-click menu entry ("使用 RushDrop 下载") for links, video, audio, and pages. |
| `optional_permissions: cookies` | **Not requested at install time.** Only requested interactively if the user clicks "Sync Current Site Cookies" in the popup to authenticate a local desktop download on a login-protected site. Cookies are passed strictly over local `stdio` to RushDrop, saved locally with restricted file permissions, and never logged or sent to any external server. |
| `host_permissions` (`http://*/*`, `https://*/*`) | Required to render the floating download bar on user-visited video elements and sniff HTTP/HLS/DASH media streams locally. |

### 3. Data Retention & Security
- Sniffed media candidates exist only in transient extension memory (`Map`) and are cleared when a tab navigates or closes.
- If the user enables local cookie sync, RushDrop stores the Netscape-format file strictly inside the user's local application data directory (`synced_cookies.txt`, mode `0600` on Unix) and provides a one-click **Clear** button in Settings.
- All diagnostic logs inside RushDrop redact `Cookie`, `Authorization`, `Proxy-Authorization`, URL credentials, and query signatures (`sig`/`token`).

### 4. Remote Code & Open Source Auditability
This extension executes **zero remote code**. All scripts are bundled in the signed store package and match the public GPL-3.0 source code at https://github.com/northwaterzuma/RushDrop/tree/main/extension.

### 5. Contact
For privacy or security questions, open an issue at https://github.com/northwaterzuma/RushDrop/issues.

---

## 简体中文

### 1. 零遥测、零第三方上传
**RushDrop Download & Media Bridge**（开源桌面下载器 RushDrop 的浏览器配套扩展）**不会**向开发者或任何第三方服务器收集、统计、追踪、出售或上传任何浏览历史、Cookies、个人身份信息或使用数据。

全部操作仅在**用户本机**完成。扩展与桌面端之间仅通过浏览器标准的 **Native Messaging（本地 `stdio` 管道）** 宿主 `com.rushdrop.bridge` 通信。

### 2. 权限与最小化用途说明
| 权限 | 本地用途 |
| --- | --- |
| `downloads` | 开启自动接管后暂停浏览器下载，待本地 RushDrop 返回持久化确认后才交接；若交接中断则自动恢复浏览器下载。 |
| `nativeMessaging` | 通过本地 `stdio` 与用户自行安装的 RushDrop 桌面宿主通信（投递任务、探测清晰度、按需同步站点 Cookies）。 |
| `storage` | 在浏览器本地保存用户偏好（自动接管开关、视频浮动条显示模式）。 |
| `tabs` | 仅在打开弹窗或点击下载时读取当前标签页 URL 与标题，避免跨标签页混淆。 |
| `webNavigation` | 在顶层导航或 SPA 路由切换时清空旧标签页的媒体嗅探缓存，防止误下上一页视频。 |
| `webRequest` | 仅在内存中读取媒体响应头（`Content-Type`、`Content-Length`、`Content-Range`、`Referer`）供用户选择下载流，绝不外发。 |
| `contextMenus` | 提供右键菜单「使用 RushDrop 下载」。 |
| `optional_permissions: cookies` | **安装时不强制申请。** 仅当用户主动点击弹窗中的「同步当前站点 Cookies」按钮并授权后，才读取当前站点 Cookies 并经本地 `stdio` 交给桌面端，用于需要登录的视频站；桌面端仅本地存储（Unix 权限 `0600`），日志零明文记录，可在设置中一键清除。 |
| `host_permissions` (`http://*/*`, `https://*/*`) | 用于在网页视频元素上渲染悬浮下载条，并在本地识别 HTTP/HLS/DASH 流媒体地址。 |

### 3. 数据留存与安全
- 嗅探到的媒体候选仅保存在浏览器扩展内存中，切换页面或关闭标签页立即清除。
- 桌面端诊断日志会对 `Cookie`、`Authorization`、URL 密码及签名参数（`sig` / `token`）强制脱敏。
- 本扩展**不包含任何远程执行代码**，源码全部公开于 https://github.com/northwaterzuma/RushDrop/tree/main/extension，问题反馈请提交至 GitHub Issues。
