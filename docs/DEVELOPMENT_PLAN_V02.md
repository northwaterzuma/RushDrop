# RustCatch Download Manager v0.2 首席工程师通盘开发文档

- **产品定位**：媲美 IDM 的桌面下载管理器（纯 Rust + `egui`/`eframe` + `Tokio`，零内嵌浏览器内核）
- **基线版本**：`v0.1.5-weibo-redirect`（commit `cd02a9d`，分支 `rustcatch/v0.2-chief-upgrade`）
- **核心原则**：真实用户的体感是唯一裁判；从用户想完成的任务出发，盯住最差时刻（Worst-Case / P99）；冲突取舍顺序严格为 **数据安全 > 稳定 > 速度 > 易用 > 精致**；每个改动都是可证伪假设，先量后改再量，留回归检查；优先删除无效路径。

---

## 一、动手前先写下的三件事

### 1. 这个产品最核心的 5 件事与世界级体验标准

贯穿 **首次打开 → 每天使用几十次 → 用了半年后**，覆盖等待、失败、空状态与默认值：

| # | 核心任务 | 世界级体验（首次 / 日常高频 / 半年后） | 等待 / 失败 / 空状态 / 默认值要求 |
|---|---|---|---|
| **1** | **把链接变成磁盘上完整可用的文件**（直链大文件 & 视频页） | **首次**：贴入 URL 或浏览器点击，1 次确认即跑满宽带，成品自动落入清晰默认目录且音画完整无残片。<br>**日常**：直链走原生多段 HTTP Range 并行拉满带宽；视频页走受控 `yt-dlp` 管线且不阻塞其他任务；多任务并行互不卡顿。<br>**半年后**：下载目录整洁，重名自动安全编号，无 `.part` / `.f399` 残留。 | **等待**：提交后 `<100ms` 出现任务行并显示阶段（连接中/解析中/传输中），绝不静默假死。<br>**失败**：明确告知“失败原因 + 能否一键重试 + 日志路径”，禁止 `NetworkError` 类笼统报错。<br>**默认值**：便携模式默认 `<exe_dir>/Downloads/`，默认 8 线程动态切分、自动按类型归类。 |
| **2** | **随时暂停、续传、取消、重启电脑不丢进度** | **首次**：点“停止”，流量与子进程在 1 秒内归零；再点“恢复”，从断点精准续传。<br>**日常**：休眠、断网重连、强杀重启后，未完成任务与历史完整保留，断点零损坏。<br>**半年后**：5,000+ 条记录下启动不卡，`Delete` 只删记录绝不误删磁盘文件。 | **等待**：停止/取消过渡态显示 `Pausing/Cancelling` 直到进程树与句柄确认释放。<br>**失败**：远端 ETag/长度变化拒绝拼接脏字节，明确提示“源文件已变更”。<br>**空状态**：空列表展示“粘贴链接 / 拖入文件 / 浏览器扩展接管”三步引导。 |
| **3** | **一眼看清全局进度、速度与瓶颈，且能精确掌控** | **首次**：高 DPI 字体锐利、数字不跳动，无需学习即可看懂每列（文件名、状态/进度条、大小、速度、剩余时间、队列、添加时间）。<br>**日常**：双击打开成品、右键打开目录、批量暂停/恢复、全局限速同时约束原生 HTTP 与 `yt-dlp`。<br>**半年后**：分类筛选、关键词搜索、列排序毫秒响应。 | **等待**：未知大小流显示已收字节与实时速率，不显示假 `0%`。<br>**失败**：失败行高亮错误摘要，一键直达对应网站对话日志。<br>**默认值**：关闭主窗口最小化到托盘（保持后台传输不断流）。 |
| **4** | **浏览器无缝接管与嗅探，不破坏网页原下载** | **首次**：装完 MV3 扩展即可接管直链与视频浮条，无需自配 Python/Node。<br>**日常**：两阶段交接（先落盘 ACK 再取消浏览器下载）；POST/一次性签名/不可重放链接自动放回浏览器。<br>**半年后**：多标签页 SPA 切换不串候选（`nav_epoch` 隔离），不残留过期凭据。 | **失败**：扩展与桌面端失联时退回浏览器原生下载并给出温和提示。<br>**安全默认**：上下文 TTL 15 分钟，过期/撤销立即断流，敏感参数零入日志。 |
| **5** | **人与 AI 均可用同一套确定性命令指挥软件 & 秒级排障** | **首次**：AI 参考根目录 `agent.md` 即可执行添加、查询、限速与排障闭环。<br>**日常**：GUI 每个操作均有 1:1 CLI 子命令 + `--json` + 标准退出码；所有网站对话沉淀至独立日志目录。<br>**半年后**：日志按天与总容量自动滚动清理，不撑爆磁盘。 | **空状态/参数错**：缺参返回退出码 `2` + 结构化 JSON 错误与最短用法。<br>**安全默认**：CLI/MCP 默认无删物理文件权限，删盘必须显式 `--confirm-delete-files`。 |

### 2. 无等待体感红线（只盯最差时刻 Worst-Case / P99）

| 关键路径 | 验收红线（最差时刻） | Phase 0 基线状态 |
|---|---|---|
| 冷启动到主窗口首帧可输入 | ≤ 150 ms（热启 ≤ 60 ms） | `[未验证]`（待 CI 产出运行采样） |
| 地址提交 / 按钮点击 → UI 反馈 | ≤ 16 ms（1 帧内） | `[已验证-不达标]` 依赖 500ms 轮询重绘 |
| 提交下载 → 首个网络字节发出 | 原生 HTTP ≤ 200 ms；`yt-dlp` ≤ 600 ms | `[已验证-不达标]` 每次同步读取 ~200MB 组件做 SHA-256，且单线程排队 |
| 点击“停止 / 取消” → 流量归零 & 进程退出 | ≤ 500 ms（强杀兜底 ≤ 1.5 s） | `[已验证-失效]` 未取消后台子进程 |
| 5,000 条任务下筛选 / 滚动 / 排序 | ≤ 16 ms / 帧（稳定 60 FPS） | `[已验证-风险]` 每帧 10 次全量扫描且无虚拟滚动 |
| CLI 单次指令往返（`list`/`pause`/`add`） | ≤ 50 ms（本机 IPC） | `[已验证-假实现]` 当前仅打印固定 JSON |
| 空闲常驻内存 / 后台 CPU | 内存 ≤ 50 MB，空闲 CPU < 0.3% | `[未验证]` |

### 3. 信任损失红线（零容忍清单）

1. **数据安全**：`Delete` 误删磁盘文件、重名静默覆盖、拼接不匹配 Range 字节、重启丢失任务与断点、Cookie/Authorization/`?sig=` 明文进日志或导出。
2. **稳定**：假成功（无声分片/0 字节文件）、假停止（点停止仍偷跑流量或锁文件）、浏览器交接丢链接、占用 100% 线程卡死 UI。
3. **速度**：直链走 `yt-dlp` 单流、多任务串行排队。
4. **易用**：失败只抛笼统错误码、界面存在“将在后续补齐”的占位按钮。

---

## 二、三大架构专项设计

### 专项 1：独立网站对话日志目录（面向 AI 排障）

- **默认路径**：`<exe_dir>/logs/`（可用 `--log-dir <path>` 或配置覆盖）。
- **目录结构**：
  ```text
  <data_root>/logs/
  ├── index.jsonl                           # 全局任务摘要索引（task_id, host, engine, outcome, error_code, log_file, started_at, duration_ms）
  ├── site-dialogue/                        # 独立网站对话日志目录
  │   └── YYYY-MM-DD/
  │       └── <task_id>__<attempt_id>__<sanitized_host>.jsonl
  ├── daemon/
  │   └── daemon-YYYY-MM-DD.jsonl           # IPC、崩溃恢复、守护生命周期日志
  └── retention.json                        # 自动清理水印（默认 14 天或总计 ≤ 200 MiB）
  ```
- **核心事件 Schema（JSONL）**：包含 `ts_utc`、`seq`、`task_id`、`attempt_id`、`engine` (`http_native | ytdlp | local_relay | probe`)、`event` (`http_request | http_response | redirect | range_reject | ytdlp_stdout | ytdlp_stderr | finalize | error`)、`method`、`url_redacted`、`host`、`segment_id`、`status_code`、`req_headers_redacted`、`resp_headers_redacted`、`latency_ms`、`bytes_transferred`、`body_preview_redacted`（非二进制错误页截断前 2 KiB）、`error_code`、`hint_for_ai`。
- **硬脱敏护栏**：统一经 `LogRedactor` 写入，强制抹除 `Cookie`、`Set-Cookie`、`Authorization`、`Proxy-Authorization`、URL 用户密码、敏感查询参数（`sig/signature/token/expire/key/auth/hdnea/policy/cookie`）以及任何已知代理凭据。
- **AI 检索入口**：`rustcatch-cli logs list`、`rustcatch-cli logs tail <task_id> --json`、`rustcatch-cli logs path --task <id>`、`rustcatch-cli logs export-bundle <task_id>`。

### 专项 2：单核 IPC + 全操作 CLI 参数化 + 独立 `agent.md`

- **架构升级**：告别 GUI / CLI / NMHost / MCP 四进程各自孤立内存的现状。
  - 主核服务托管唯一 `TaskCoordinator`、原子 JSON + WAL 持久化存储、原生 HTTP 多段引擎、受控 `yt-dlp` 进程池与 `site-dialogue` 日志器。
  - 本机 IPC 采用 Windows Named Pipe（`\\.\pipe\rustcatch-v1-<sid>`）/ Unix Domain Socket，复用 `crates/ipc` 256 KiB 帧与协议校验。
  - `rustcatch.exe` 为无黑框 Windows GUI 进程（托管或连接核心服务）；`rustcatch-cli.exe` 为纯控制台入口，未检测到核心服务时支持自动拉起 `--headless` 服务（或通过 `--no-autostart` 严格检查）。
- **CLI 全操作矩阵（与 GUI `AppAction` 1:1 映射）**：
  - `task add|list|show|pause|resume|retry|cancel|edit|remove|delete-files|wait|open|reveal`
  - `media inspect <url>`、`zip preview <url>`
  - `batch add|export|import`、`grabber start|status`
  - `queue list|start|stop|config`、`schedule add|list|remove`
  - `config get|set`、`limit get|set`、`network set`
  - `ui show|hide-to-tray|select-category|open-dialog|status`
  - `logs list|tail|path|export-bundle`、`doctor`、`register-host`
- **全局参数与退出码**：统一支持 `--json`、`--quiet`、`--data-dir`、`--log-dir`、`--pipe`、`--timeout-ms`；退出码严格为 `0`（成功）、`2`（参数错）、`3`（服务不可达）、`4`（权限/上下文拒绝）、`5`（状态/版本冲突）、`10`（执行失败）。
- **防漂移护栏**：根目录与发布包附带 `agent.md`，CI 单元测试遍历 `clap` 命令树，断言所有子命令与关键参数均在 `agent.md` 登记，缺失直接编译/测试失败。

### 专项 3：`egui` 自绘字排版方案（零浏览器内核）

- **结论**：坚持 `egui`/`eframe`，不内嵌 WebView2/Electron，兼顾 `<150ms` 启动、`~30-50MB` 内存与精装桌面样式。
- **五项核心改造**：
  1. **字体栈重构**：修复 `Monospace` 首选被非等宽 `NotoSansSC` 抢占的问题；分离 `Proportional` 与 `TabularNum/Monospace`，西文数字等宽置顶防止速率与时间列抖动；Windows 运行时按需加载系统字体（`msyh.ttc`/`simsun.ttc`）覆盖生僻字，失败自动回退内嵌 `NotoSansSC-subset.ttf`。
  2. **Design Tokens 与视觉系统**：统一 IDM 经典浅色配色（主区 `#FFFFFF`、侧栏 `#F4F6FA`、强调蓝 `#1D63D5`、进度绿 `#16A34A`、暂停琥珀 `#D97706`、失败红 `#DC2626`、细线 `#E2E8F0`）与 `pixels_per_point` 像素网格对齐。
  3. **自绘虚拟滚动任务表**：用 `egui::Painter` + `Galley` 替换 `selectable_label` 文本拼接；支持点击列头排序、拖拽调列宽、内嵌进度条、状态徽章、空状态引导，可视区固定渲染实现 5,000+ 任务 60 FPS。
  4. **UI-04 自绘分段热力进度条 & 速率微图**：直观绘制多段下载块完成状态与瞬时速度曲线。
  5. **事件驱动即时重绘 + 快捷键 + 托盘**：后台事件到达立即 `ctx.request_repaint()`，取消 500ms 盲轮询；隐藏未接通后端的占位入口（D6）。

---

## 三、分阶段路线图与可证伪假设（Phase 0 – Phase 4）

> **流程纪律**：每完成一个 Phase，先通过 GitHub Actions CI 构建并下载 Windows Release 产物回传本机实测，自动更新 `docs/handoff/HANDOFF_PHASE_<N>.md` 与 `HANDOFF.md`，经评审确认后再进入下一 Phase。

| Phase | 范围 | 优先删除项 | 可证伪假设 & 回归检查 | 回退方案 |
|---|---|---|---|---|
| **Phase 0**（本阶段） | 建立工作仓与分支、清理编译告警、落盘开发规划、CI 三平台基线实测与 Windows 产物下载验证 | 无 | **H0**：`cargo check` 0 warnings，离线套件 25/25，CI 三平台全绿且产出可执行 `rustcatch-cli.exe` 完成基线采样 | 纯文档与告警清理，零行为变更 |
| **Phase 1** | 原子 JSON + WAL 任务持久化、Windows Job Object 进程树真取消、组件 SHA-256 元数据缓存（消掉每次 200MB 重复读盘）、独立网站对话日志目录（`site-dialogue` + `LogRedactor`） | 删掉写死的时间戳；删掉每次启动全量 `fs::read` 200MB 校验 | **H1**：强杀重启 100% 保留任务与进度；点停止 ≤ 500ms 子进程树归零；注入含敏感头请求后扫描 `logs/` 明文出现次数为 0 | 持久化与日志均走 trait/独立模块，数据 schema 向前兼容 |
| **Phase 2** | 原生 HTTP 多段 Range 引擎接线（`reqwest` + `SegmentPlanner` + `http_validator` + `SharedRateLimiter`）、直链/媒体双引擎并行调度池、`yt-dlp` 结构化进度模板与 HTTP 对话全埋点 | 删掉单线程串行 worker；删掉正则猜单位的 `parse_downloaded_bytes` | **H2**：对比本地限速夹具，8 线程原生 HTTP 吞吐 ≥ 单流 4x 且 SHA-256 一致；断网重连零脏拼接；3 任务并发不阻塞 | 保留 `--engine=native|ytdlp|auto` 切换开关 |
| **Phase 3** | 单核 Named Pipe / UDS IPC 控制面、全操作 `clap` CLI、独立 `agent.md` 与 CI 防漂移校验、NMHost/MCP 接入同一核心 | 彻底删掉 `crates/cli/src/main.rs` 假打印 Stub | **H3**：GUI 运行中 CLI 添加/控制 100ms 内同步可见；无 GUI 时 CLI 自动完成下载并退 0；无上下文 AI 仅凭 `agent.md` 完成下载与日志诊断闭环 | IPC 不可达明确返回退出码 `3`，绝不双写状态文件 |
| **Phase 4** | 字体栈与数字等宽修正、IDM 浅色 Design Tokens、`Painter/Galley` 虚拟滚动多列表格、分段热力图、设置页/快捷键/托盘、隐藏占位入口 | 删掉 `selectable_label` 拼字符串任务行、删掉 500ms 轮询、删掉假占位提示 | **H4**：5,000 任务 P99 帧时间 ≤ 16ms；100%/125%/150% DPI 数字零抖动；核心全路径无死按钮 | 视觉与表格封装于独立 UI 模块，不影响引擎与 IPC |

---

## 四、已锁定的工程决策（D1–D6）

- **D1 仓库位置**：`<workspace>/rushdrop`。
- **D2 持久化**：Phase 1 采用纯 Rust 原子 JSON + WAL（零 C 依赖），预留 Repository trait；历史规模突破 20,000 条或需复杂聚合查询时切换 SQLite。
- **D3 日志默认位置**：`<exe_dir>/logs/site-dialogue/`，支持 `--log-dir` 覆盖。
- **D4 命令行形态**：保留 `rustcatch.exe`（Windows GUI）与 `rustcatch-cli.exe`（控制台 CLI）双入口，共用同一核心服务。
- **D5 `egui` 版本**：先守 `egui 0.29` 基线保编译稳定；若真机实测中文 IME 候选框偏移明显，再专项评估升级新版本。
- **D6 占位功能策略**：先隐藏未接通后端的占位界面入口（如未实现的站点抓取占位窗），核心 5 件事打磨到位后再提案逐个亮出。
- **构建验证模式**：GitHub Actions CI 为权威编译与三平台单测节点，每个 Phase 均下载 CI Windows Release 产物回传本机实测并写交接文档。
