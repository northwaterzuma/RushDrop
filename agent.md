# RushDrop CLI Agent 操作手册 (`agent.md`)

> 本文档是 **RushDrop Download Manager** 对 AI Agent 与自动化脚本的唯一权威命令行契约。
> 无论 GUI 是否启动，`rushdrop-cli` 均可通过本机控制面 IPC 直接指挥唯一核心服务干活；若后台未运行，默认自动静默拉起 `rushdrop --headless` 并在同目录或 `--data-dir`/`--log-dir` 上协同运行。

---

## 一、3 步快速上手

1. **健康与目录自检**：
   ```powershell
   rushdrop-cli doctor --json
   ```
2. **添加下载并等待完成**（直链自动走原生多段 HTTP Range 引擎；视频站/HLS/DASH 自动走受控 `yt-dlp`）：
   ```powershell
   rushdrop-cli task add "https://example.com/archive.zip" --filename archive.zip --out-dir ./Downloads --wait --json
   ```
3. **失败时秒级定位网站对话日志**（全部敏感头与签名参数已强制脱敏）：
   ```powershell
   rushdrop-cli logs list --failed-only --json
   rushdrop-cli logs tail task-1 --lines 50 --json
   ```

---

## 二、全局参数与确定性退出码

### 全局参数（所有子命令均可用）
- `--json`：输出单行紧凑 JSON（AI/脚本调用**必加**）。
- `--quiet`：成功时静默不打印标准输出。
- `--data-dir <PATH>`：覆盖状态持久化与 IPC 发现文件目录（默认环境变量 `RUSHDROP_DATA_DIR` 或 `<exe_dir>/data`）。
- `--log-dir <PATH>`：覆盖独立日志根目录（默认环境变量 `RUSHDROP_LOG_DIR` 或 `<exe_dir>/logs`）。
- `--timeout-ms <N>`：单次 IPC 请求超时毫秒数（默认 `5000`）。
- `--no-autostart`：核心服务未运行时不自动拉起 `--headless`，直接返回退出码 `3`。

### 退出码决策表

| 退出码 | 语义 | AI 处理建议 |
|---:|---|---|
| `0` | 成功 / 查询正常 | 读取 stdout JSON 结果 |
| `2` | 参数非法 / 格式错误 / 不支持的版本 | 修正命令行参数或 URL/文件名格式 |
| `3` | 核心服务不可达（仅 `--no-autostart` 或拉起失败时） | 去掉 `--no-autostart` 重试，或检查 `rushdrop.exe` 路径 |
| `4` | 权限拒绝（如删除文件缺少 `--confirm-delete-files`） | 仅在用户明确授权后补充安全确认参数 |
| `5` | 状态或版本冲突（如对已完成任务 `pause`） | 先用 `task show <id> --json` 刷新最新状态 |
| `10` | 运行执行失败 / 任务未找到 / 等待超时 | 调用 `logs tail <task_id> --json` 排查 `site-dialogue` 根因 |

---

## 三、全量命令与参数速查（1:1 覆盖所有软件交互）

### 1. `task` —— 下载任务全生命周期管理
- `task add <url> [--filename <name>] [--out-dir <dir>] [--category <cat>] [--queue <id>] [--connections <1..32>] [--engine <auto|native|ftp|ytdlp>] [--max-height <2160|1080|720|...>] [--format-id <id>] [--audio-only] [--referer <url>] [--queued] [--pool] [--idempotency-key <key>] [--wait] [--timeout-sec <N>]`
  - 默认立即启动下载；传 `--queued` 仅入队不启动；传 `--pool` 直接加入缓冲下载池（`pending_urls.txt`）；传 `--wait` 阻塞直到 `Completed`/`Failed`/`Cancelled`。
  - **支持协议与认证**：
    - `http://` / `https://`：支持 HTTP `Basic` 与 RFC 7616 `SHA-256` `Digest` 认证（可在 URL 中携带 `user:pass@`；跨站重定向自动剥离 `Authorization`/`Cookie` 与凭据，JSONL 对话日志中 `Authorization` 与 `PASS` 自动脱敏；仅支持 SSPI 协议且无 Basic/Digest 时清晰拒绝）。
    - `ftp://` / `ftps://`：原生 FTP/FTPS 引擎支持 `EPSV`/`PASV`、`FEAT` 协商、`USER`/`PASS` 脱敏、`MDTM`/`SIZE` + `REST` 断点续传（服务端文件变更时自动从 0 重置 `.part`）。`ftps://host[:990]/...` 使用隐式 TLS，`ftps://host:<非990端口>/...` 使用显式 `AUTH TLS` + `PBSZ 0` + `PROT P` 并拒绝降级明文。
    - `magnet:?` / `.torrent`：路由至 `bittorrent` 模块（仅 `--features bittorrent` 构建启用，默认构建显式返回 `ToolUnavailable` 退出码 `10`）。
    - `sftp://`：显式拒绝并返回退出码 `2`（`InvalidRequest`）。
- `task list [--category <cat>] [--state <state>] [--queue <id>] [--search <kw>] [--limit <N>]`
- `task show <task_id>`：返回快照、速度、`owned_artifact_paths`、错误码与原因（URL 已脱敏）。
- `task pause [<task_id>] [--all]`：暂停指定任务或全部活跃任务（立即释放断点并终止子进程树）。
- `task resume [<task_id>] [--all]`：恢复指定任务或全部可恢复任务（从断点检查点精准续传）。
- `task retry <task_id>`：重试失败/暂停任务。
- `task cancel <task_id>`：取消任务。
- `task edit <task_id> [--filename <name>] [--out-dir <dir>] [--queue <id>]`：修改任务输出名、目录或队列。
- `task remove <task_id>`：仅移除列表记录，**绝不删除磁盘文件**。
- `task delete-files <task_id> --confirm-delete-files`：移除记录并删除已登记的磁盘成品（不带 `--confirm-delete-files` 固定返回退出码 `4`）。
- `task wait <task_id> [--timeout-sec <N>]`：阻塞等待任务终态。
- `task open <task_id>`：用系统默认程序打开已完成文件。
- `task reveal <task_id>`：在系统文件管理器中定位已完成文件。

### 2. `media` —— 媒体路由与探测
- `media inspect <url>`：返回将被路由的引擎（`native_http`、`native_ftp` 或 `ytdlp`）、YouTube 标准化 ID 与推荐文件名。
- `media formats <url> [--referer <url>]`：调用受控 `yt-dlp --dump-single-json` 探测视频可用清晰度/帧率/编码/预估体积与仅音频档位（带 5 分钟会话缓存，可选传入 `Referer` 请求头）。

### 3. `batch` —— 批量导入与脱敏导出
- `batch add --file <urls.txt> [--queue <id>] [--start-now]`：按行校验并去重导入 URL 列表。
- `batch export --out <bundle.json>`：导出强制脱敏的任务清单（不含凭据、`context_ref` 与敏感参数）。
- `batch import --file <bundle.json>`：安全导入任务为 `Queued`（不自动触发全量下载）。

### 4. `queue` —— 队列批量调度
- `queue list`：查询队列运行状态与任务数。
- `queue start`：启动所有 `Queued` 任务。
- `queue stop`：暂停所有活跃任务。

### 5. `config` —— 持久化配置读写
- `config get [<key>]`：查看全部或单项配置（`close_to_tray`, `default_download_dir`, `default_max_connections`, `enable_high_concurrency_cap`, `hf_endpoint`, `theme_mode`, `network_mode`, `proxy_url`, `ytdlp_cookies_file`, `clipboard_monitor_enabled`, `browser_auto_start_without_dialog`, `global_rate_limit_bps`, `use_system_cjk_font`, `launch_at_startup`, `category_rules` 及 `category_rules.<video|music|compressed|programs|documents>`）。
- `config set <key> <value>`：修改并立即持久化配置（例如 `config set theme_mode dark` 切换主题为 `light|dark|system` 默认 `light`，`config set use_system_cjk_font true` 开启系统生僻字回退，`config set launch_at_startup true` 配置 Windows 开机自启，`config set clipboard_monitor_enabled true` 开关剪贴板链接自动弹框，`config set browser_auto_start_without_dialog false` 控制浏览器点击后弹窗确认或静默直下，`config set ytdlp_cookies_file "C:\cookies.txt"` 或 `clear` 配置/清除媒体 Cookies，`config set category_rules.compressed "zip,rar,7z,iso"` 修改压缩包后缀规则，`config set category_rules default` 恢复默认分类规则）。

### 6. `limit` —— 全局限速控制（同时作用于原生 HTTP 与受控媒体引擎）
- `limit get`：读取当前全局限速（bytes/sec，`0` 表示不限速）。
- `limit set --global-bps <N>`：动态调整全局带宽上限并落盘。

### 7. `network` —— 网络与代理策略
- `network get`：查看当前网络模式与代理地址。
- `network set --mode <system|manual|direct> [--proxy <url>]`：切换代理模式（`manual` 必须提供 `--proxy`，严禁失败后静默直连）。
- `network test [--url <url>] [--mode <system|manual|direct>] [--proxy <url>] [--timeout-ms <N>]`：一键探测代理/直连连通性并返回 HTTP 状态码与往返延迟（默认探测 `https://www.gstatic.com/generate_204`，支持自定义 URL，代理密码自动脱敏且失败绝不回退直连）。

### 8. `ui` —— 实时界面联动（当 GUI 运行时即时生效）
- `ui status`：查看当前选中的分类、打开的弹窗、状态栏摘要与托盘隐藏状态（`hidden_to_tray`）。
- `ui select-category <category>`：切换主窗口分类过滤（如 `"已完成 (Finished)"`）。
- `ui open-dialog <add|info|options|scheduler|grabber|zip|browser|pool|lan_drop|log|about>`：唤起对应界面弹窗。
- `ui prompt-download <url> [--filename <name>] [--out-dir <dir>] [--max-height <px>] [--format-id <id>] [--audio-only] [--referer <url>]`：从托盘恢复并置顶主窗口，立即弹出预填好地址、文件名与画质/分辨率选择的“下载信息”确认框（供浏览器扩展/外部脚本实现 IDM 式一键弹框）。
- `ui close-dialog`：关闭当前弹窗。
- `ui show`：从托盘显示并恢复主窗口焦点。
- `ui hide`：将主窗口隐藏到系统托盘后台常驻。

### 9. `zip` —— 远程 ZIP/ZIP64 Range 预览与单文件提取
- `zip preview <url> [--mode <system|manual|direct>] [--proxy <url>] [--timeout-ms <N>]`：仅通过 HTTP Range 拉取 EOCD 与 Central Directory 预览压缩包内文件列表（服务器不支持 206 Range 或存在目录穿越/炸弹压缩比时立即拒绝，绝不回退下载整包）。
- `zip extract <url> --entry <name> [--out-dir <dir>] [--mode <system|manual|direct>] [--proxy <url>] [--timeout-ms <N>]`：按字节范围仅下载并解压单个未加密条目，强制核验 CRC-32 并输出 SHA-256（支持 Stored=0 与 Deflate=8）。

### 10. `completion` —— 下载完成后动作与可取消关机倒计时
- `completion get`：读取完成后动作配置与当前关机倒计时状态。
- `completion set [--notify-desktop <true|false>] [--open-folder <true|false>] [--shutdown-on-complete <true|false>] [--shutdown-countdown <secs>=30..86400]`：修改并持久化完成后动作（队列无失败全完成且开启自动关机时进入 ≥30 秒倒计时）。
- `completion cancel-shutdown`：立即中断进行中的自动关机倒计时。

### 11. `grabber` —— 静态 HTML 站点抓取与离线链接重写
- `grabber run <url> [--out-dir <dir>] [--depth <0..5>] [--max-pages <1..500>] [--extensions <csv>] [--same-site <true|false>] [--rewrite-offline <true|false>] [--allow-lan] [--mode <system|manual|direct>] [--proxy <url>] [--timeout-ms <N>]`：执行有界 BFS 静态 HTML 抓取（不执行页面 JS，永久阻断 `169.254.*`/`file://` SSRF）。
- `grabber history`：查询历史站点抓取摘要记录。

### 12. `sync` —— 周期同步订阅与非破坏冲突备份
- `sync add <url> --target <path> [--interval-min <N>]`：注册周期同步条目。
- `sync list`：查看全部周期同步订阅及上次 ETag/SHA-256 状态。
- `sync run <sync_id> [--mode <system|manual|direct>] [--proxy <url>] [--timeout-ms <N>]`：立即执行同步（未变更跳过；远端 404/410 保留本地；本地被修改先备份 `.conflict.bak` 绝不静默覆盖；正常更新备份 `.prev.bak`）。
- `sync remove <sync_id>`：移除订阅记录（绝不删除本地磁盘文件）。

### 13. `logs` —— 独立网站对话日志排障与清理
- `logs list [--task <id>] [--host <domain>] [--failed-only] [--limit <N>]`：检索 `<log_dir>/index.jsonl`。
- `logs tail <task_id> [--lines <N>]`：读取指定任务最新 `site-dialogue` JSONL 事件。
- `logs path [--task <id>]`：返回日志根目录、`site-dialogue` 目录及任务日志绝对路径。
- `logs cleanup`：执行 14 天 / 200 MiB 日志保留策略清理并生成 `retention.json`。

### 14. `daemon` —— 后台核心服务控制
- `daemon status`：查询核心服务 PID、任务数与队列状态。
- `daemon stop`：保存状态并优雅退出后台核心服务（删除 `control.endpoint.json`）。

### 15. `doctor` & `register-host` —— 诊断与浏览器宿主注册
- `doctor [--verify-components]`：检查组件锁 `COMPONENT_LOCK.json`、数据/日志目录、当前平台桌面能力适配器（`platform.os`、`autostart_backend`、`nmh_backend`、`tray_supported`）、编译特性开关（`compiled_features.bittorrent`）与服务健康状态（加 `--verify-components` 触发流式 SHA-256 核验）。
- `register-host [--exe <path>] [--extension-id <id>] [--extra-extension-id <csv>] [--manifest-out <path>] [--browser <all|chrome|edge|chromium|firefox>] [--install | --uninstall]`：输出或安装 Chrome/Edge/Chromium/Firefox Native Messaging 清单（Windows 写 `HKCU` 注册表；macOS 写 `~/Library/Application Support/.../NativeMessagingHosts/`；Linux 写 `$XDG_CONFIG_HOME` / `~/.mozilla/native-messaging-hosts/`，默认已内置固定 Chromium 扩展 ID `dhijcoaeibjnahlopghmegilfdcebbef` 与 Firefox 扩展 ID `extension@rushdrop.app` 且 GUI 启动自动双清单注册，`--extra-extension-id` 支持逗号分隔附加商店/自定义扩展 ID，Firefox 自动使用 `allowed_extensions` 格式，无需核心服务运行即可执行）。

### 16. `lan-drop` —— 手机局域网 Web 投递（鸿蒙 / iOS / 安卓）
- 默认关闭、仅允许局域网/回环/私网 IP、所有 `/api/*` 需 `Bearer` 或 `X-RushDrop-Token` 口令鉴权，且仅开放 `task.add`、`task.list`、`daemon.status` 最小权限。
- `lan-drop status [--show-token]`：查看运行状态、监听端口与访问地址（默认脱敏，显式加 `--show-token` 才输出完整口令与扫码 URL）。
- `lan-drop enable [--port <0..=65535>] [--bind-host <addr>]`：启用局域网投递服务（默认端口 `18765`，首次启用自动生成随机 16 位口令）。
- `lan-drop disable`：关闭服务并立即释放监听端口。
- `lan-drop rotate-token`：重新生成访问口令并热重启服务，旧二维码与链接立即失效（`401`）。

### 17. `hf` —— Hugging Face 模型/数据集仓库下载与镜像切换
- 纯 Rust 调用 Hub Tree API 并复用原生多分段 HTTP 引擎；单仓库仅创建 1 个顶层任务，支持 `hf-mirror.com` 镜像、通配符过滤、LFS SHA-256 强校验与子文件级断点续传；Token 独立存于 `<data_dir>/secrets/hf_token.secret` 且日志强制脱敏 `hf_[REDACTED]`。
- `hf inspect <repo_or_url> [--repo-type <model|dataset|space>] [--rev <main>] [--endpoint <url>] [--include <glob>...] [--exclude <glob>...]`：列出并过滤仓库文件与总字节数。
- `hf add <repo_or_url> [--repo-type <model|dataset|space>] [--rev <main>] [--endpoint <url>] [--include <glob>...] [--exclude <glob>...] [--out-dir <dir>] [--connections <1..32>] [--queued] [--wait] [--timeout-sec <N>]`：创建单任务多子文件仓库下载。
- `hf token <set [--token <val> | --token-stdin] | clear | status>`：管理访问令牌（推荐 `--token-stdin` 避免进入 shell 历史，`status` 仅返回是否已配置）。

### 18. `aria2` —— 默认关闭的 `aria2` JSON-RPC 2.0 兼容服务（对接 AriaNg / 油猴 / 群晖 NAS）
- 桌面模式强制仅绑定 `127.0.0.1:<port>`，含 Host 防 DNS Rebinding、精确 `Origin` 白名单（禁止 `*` 与 `"null"`）、常量时间 `token:<secret>` 鉴权（含 `system.multicall` 全部子调用，上限 64）；`aria2.remove` / `removeDownloadResult` / `purgeDownloadResult` **仅删记录绝不删盘**。
- `aria2 status`：查询运行状态、监听端点与白名单 Origins（不回显 Secret）。
- `aria2 enable [--port <N>] [--allow-origin <origin>...]`：启用兼容服务（默认端口 `6800`，首次启用自动生成 32B 随机 hex Secret）。
- `aria2 disable`：关闭服务并释放监听端口。
- `aria2 rotate-secret`：轮换 Secret 并热重启服务。

### 19. `pool` —— 缓冲下载池（文本文件 + 定时长间隔 + 自动清理 + AI 自动入池）
- 默认链接文件：`<data_dir>/pool/pending_urls.txt`（每行一条 URL，`#` 开头为注释，支持记事本直接增删）；附加元信息在同目录 `pool_meta.json`，达重试上限的失败条目迁至 `failed_urls.txt`。下载**落盘完成后**自动清除对应行。
- MCP 工具 `downloads_add` 在 `ai_auto_pool=true`（默认）时自动写入缓冲池（传 `immediate: true` 可绕过并立即下载）；同时提供 `pool_add`、`pool_list`、`pool_remove`、`pool_clear`、`pool_configure`、`pool_trigger`。
- `pool add [urls...] [--text-file <urls.txt>] [--filename <name>] [--out-dir <dir>] [--category <cat>] [--referer <url>]`：批量校验去重加入缓冲池。
- `pool list`：查询缓冲池文件路径、待下/进行中/失败列表、冷却剩余秒数与时段状态。
- `pool remove <url>`：从 `pending_urls.txt` 移除单条链接。
- `pool clear [--include-failed]`：清空待下载链接（可选一并清空失败记录）。
- `pool config [--enabled <true|false>] [--ai-auto-pool <true|false>] [--interval-seconds <N>] [--max-active <1..8>] [--window-enabled <true|false>] [--window-start <HH:MM>] [--window-end <HH:MM>] [--max-retries <1..20>] [--pool-file <path>]`：配置定时自动下载、防阻塞长间隔、最大并行数、每日时段窗口（支持跨午夜）与自定义池文件。
- `pool trigger [--max-count <1..8>]`：忽略冷却/时段窗口，立即放行指定数量的待下载任务。
- `pool requeue-failed`：将 `failed_urls.txt` 中的失败链接重新投回 `pending_urls.txt`。

---

## 四、网站对话日志排障 SOP（给 AI 的诊断指南）

所有与远端网站、CDN、媒体提取器的交互都独立保存在：
`<log_dir>/site-dialogue/YYYY-MM-DD/<task_id>__<attempt_id>__<host>.jsonl`

当任意下载失败或异常时，按以下固定顺序排查：
1. 运行 `rushdrop-cli logs list --failed-only --json` 获取失败任务与对应 `log_file_rel`。
2. 运行 `rushdrop-cli logs tail <task_id> --lines 80 --json` 或直接用文件读取工具查看该 `.jsonl` 文件。
3. 关注关键字段：
   - `event`：`http_request` / `redirect` / `http_response` / `range_reject` / `ytdlp_stdout` / `ytdlp_stderr` / `error`
   - `status_code` + `resp_headers_redacted`：
     - `401` / `403`：防盗链、Referer 缺失或登录态过期，提示用户在浏览器完成授权或重新抓取；
     - `IpBlocked` / `BotBlocked`：YouTube/媒体接口返回 `403` 拦截页或人机验证（如仅剩缩略图且提示 `Only images are available`），切换干净代理节点或通过 `config set ytdlp_cookies_file <cookies.txt>` 配置登录态 Cookies 后 `task retry`；
     - `429` / `503`：限流，建议通过 `limit set --global-bps` 降速或等待 `Retry-After` 后 `task retry`；
     - `range_reject` / `ResourceChanged`：断点期间远端 `ETag` 或文件长度已变化，不能续传旧 `.part`，需重建任务重下；
     - `ToolUnavailable`：运行 `rushdrop-cli doctor --verify-components --json` 检查打包的 `yt-dlp/deno/ffmpeg` 是否齐全。

---

## 五、安全护栏

1. **绝不主动删盘**：`task remove` 只删列表记录；仅当用户明确要求彻底删除磁盘文件时，才允许使用 `task delete-files <id> --confirm-delete-files`。
2. **日志与导出零泄密**：`Cookie`、`Authorization`、`Proxy-Authorization`、URL 密码及 `?sig=`/`?token=` 等敏感参数均已在落盘前替换为 `REDACTED`。
3. **不绕过反爬/验证**：遇到 CAPTCHA、DRM 或强登录墙如实汇报状态与 `logs tail` 证据，由用户亲自处理。
