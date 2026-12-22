//! Optional, default-OFF, token-protected LAN Web Drop server for phones/tablets
//! (HarmonyOS, iOS, Android, iPad) to push download links to RushDrop desktop or fnOS NAS.
//!
//! Security boundaries:
//! - Disabled by default on desktop (`lan_drop_enabled = false`); auto-enabled in headless NAS mode (`--nas` / `RUSHDROP_NAS_MODE=1`).
//! - Only accepts private/loopback/link-local/CGNAT peer IPs (public IPs receive 403).
//! - All `/api/*` endpoints require constant-time bearer/header token authentication.
//! - Rate-limits repeated bad tokens per IP (10 failures / 60s -> 429).
//! - Bounded request size (256 KiB for cookie uploads in NAS mode, 64 KiB otherwise).
//! - Desktop mode restricts IPC to task add/list/pause/resume/retry/remove and daemon.status.
//! - NAS mode additionally unlocks token-authenticated proxy settings, network test, and cookie sync.
//! - Never allows `task.delete_files` or `daemon.stop`; never logs raw access tokens or cookies.

use crate::control_ipc::{IpcRequest, IpcResponse, PendingIpcCall};
use mdm_ipc::ErrorCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DEFAULT_LAN_DROP_PORT: u16 = 18765;
pub const MAX_HTTP_REQUEST_BYTES: usize = 65_536;
pub const MAX_NAS_COOKIES_REQUEST_BYTES: usize = 262_144;
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(60);
const MAX_AUTH_FAILS_PER_WINDOW: usize = 10;
const MAX_BATCH_URLS_PER_REQUEST: usize = 20;

const SECURITY_HEADERS: &str = "\
X-Content-Type-Options: nosniff\r\n\
X-Frame-Options: DENY\r\n\
Cache-Control: no-store\r\n\
Referrer-Policy: no-referrer\r\n\
Connection: close\r\n";

/// Built-in single-file mobile-friendly Web Drop page (zero external dependencies, blue/white theme).
const LAN_DROP_HTML: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,viewport-fit=cover">
<meta name="apple-mobile-web-app-capable" content="yes">
<meta name="mobile-web-app-capable" content="yes">
<title>RushDrop 投递中心</title>
<style>
:root{--bg:#f2f6fb;--card:#ffffff;--ink:#132238;--muted:#5b6e87;--line:#d5e1f0;--blue:#1b6ac9;--blue-dk:#1251a1;--ok:#1f7a4c;--err:#b91c1c;--warn:#9a5b00}
*{box-sizing:border-box}
body{margin:0;padding:14px;background:var(--bg);color:var(--ink);font-family:-apple-system,BlinkMacSystemFont,"HarmonyOS Sans SC","PingFang SC","Microsoft YaHei",sans-serif;line-height:1.45}
.wrap{max-width:580px;margin:0 auto;display:flex;flex-direction:column;gap:12px}
.hdr{display:flex;align-items:center;justify-content:space-between;background:var(--blue);color:#fff;padding:14px 16px;border-radius:10px;box-shadow:0 4px 14px rgba(27,106,201,.2)}
.hdr h1{margin:0;font-size:18px;font-weight:700;letter-spacing:.2px}
.hdr .sub{font-size:12px;opacity:.88;margin-top:2px}
.badge{font-size:11px;padding:4px 8px;border-radius:999px;background:rgba(255,255,255,.18);white-space:nowrap}
.card{background:var(--card);border:1px solid var(--line);border-radius:10px;padding:14px;box-shadow:0 2px 8px rgba(19,34,56,.05)}
.card h2{margin:0 0 10px;font-size:14px;color:#0f3a70;display:flex;align-items:center;justify-content:space-between;gap:8px}
details.card>summary{cursor:pointer;font-size:14px;font-weight:600;color:#0f3a70;list-style:none;display:flex;align-items:center;justify-content:space-between}
details.card>summary::-webkit-details-marker{display:none}
label{display:block;font-size:12px;color:var(--muted);margin:8px 0 4px}
textarea,input,select{width:100%;font-size:15px;padding:10px 12px;border:1px solid var(--line);border-radius:8px;background:#fbfdff;color:var(--ink);outline:none}
textarea:focus,input:focus,select:focus{border-color:var(--blue);box-shadow:0 0 0 2px rgba(27,106,201,.16)}
textarea{min-height:92px;resize:vertical}
.row{display:flex;gap:8px;margin-top:8px}
.row>*{flex:1}
.btn{width:100%;margin-top:12px;padding:12px 14px;border:none;border-radius:8px;background:var(--blue);color:#fff;font-size:16px;font-weight:600;cursor:pointer}
.btn:active{background:var(--blue-dk)}
.btn:disabled{opacity:.6}
.btn-sm{width:auto;margin:0;padding:5px 10px;font-size:12px;font-weight:500;background:#e8f1fc;color:var(--blue);border:1px solid #c5daf4;border-radius:6px;cursor:pointer}
.btn-danger{background:#fdecec;color:var(--err);border-color:#f4c2c2}
.msg{margin-top:10px;font-size:13px;padding:8px 10px;border-radius:6px;display:none;word-break:break-word}
.msg.ok{display:block;background:#e9f7ef;color:var(--ok);border:1px solid #b8e4cb}
.msg.err{display:block;background:#fdecec;color:var(--err);border:1px solid #f4c2c2}
.msg.info{display:block;background:#eef4fc;color:#154a8a;border:1px solid #c9ddf5}
.hint{font-size:12px;color:var(--muted);margin-top:6px}
.task{border-top:1px solid #edf2f8;padding:10px 0}
.task:first-child{border-top:none;padding-top:2px}
.t-top{display:flex;justify-content:space-between;gap:8px;align-items:flex-start}
.t-name{font-size:14px;font-weight:600;word-break:break-all}
.t-state{font-size:11px;padding:2px 7px;border-radius:999px;background:#edf2f8;color:#334e6f;white-space:nowrap}
.t-state.running{background:#dbeafe;color:#1b6ac9}
.t-state.completed{background:#e3f5ec;color:var(--ok)}
.t-state.failed{background:#fdecec;color:var(--err)}
.bar{height:6px;background:#e6edf6;border-radius:999px;overflow:hidden;margin:6px 0 4px}
.bar>i{display:block;height:100%;background:var(--blue);transition:width .25s ease}
.t-meta{font-size:12px;color:var(--muted);display:flex;justify-content:space-between;gap:8px}
.t-ops{display:flex;gap:6px;margin-top:6px;flex-wrap:wrap}
.t-err{font-size:12px;color:var(--err);margin-top:3px;word-break:break-word}
.empty{font-size:13px;color:var(--muted);text-align:center;padding:14px 0}
.hide{display:none!important}
.foot{font-size:11px;color:var(--muted);text-align:center;padding:4px 0 12px}
.dir-pill{font-size:11.5px;color:#154a8a;background:#eef4fc;border:1px solid #d2e3f8;border-radius:6px;padding:5px 8px;margin-bottom:8px;word-break:break-all}
</style>
</head>
<body>
<div class="wrap">
  <div class="hdr">
    <div>
      <h1 id="pageTitle">RushDrop 手机投递</h1>
      <div id="pageSub" class="sub">鸿蒙 / iOS / 安卓 / iPad · 复用代理与登录态</div>
    </div>
    <div id="connBadge" class="badge">未验证</div>
  </div>

  <div id="authCard" class="card hide">
    <h2>输入访问口令</h2>
    <input id="tokenInput" type="password" placeholder="粘贴 RushDrop 显示或配置的访问口令" autocomplete="off">
    <button id="authBtn" class="btn" type="button">连接 RushDrop</button>
    <div id="authMsg" class="msg"></div>
    <div class="hint">桌面端可打开「设置 → 手机局域网投递」扫码免输口令；飞牛 NAS 版请使用 docker-compose.yml 中配置的口令。</div>
  </div>

  <div id="mainArea" class="hide" style="display:flex;flex-direction:column;gap:12px">
    <div class="card">
      <h2>
        <span>推送下载链接</span>
        <button id="logoutBtn" class="btn-sm" type="button">更换口令</button>
      </h2>
      <div id="nasDirPill" class="dir-pill hide"></div>
      <label for="urlBox">粘贴链接或分享文案（自动提取 https:// 链接，支持多条）</label>
      <textarea id="urlBox" placeholder="直接粘贴 B站 / YouTube / Facebook / 微博 / 抖音分享口令或文件直链…"></textarea>
      <div class="row">
        <div>
          <label for="qualitySel">画质偏好</label>
          <select id="qualitySel">
            <option value="best">自动最佳画质</option>
            <option value="1080">1080p 上限</option>
            <option value="720">720p 上限</option>
            <option value="audio">仅音频</option>
          </select>
        </div>
        <div>
          <label for="nameInput">自定义文件名（可选，单条生效）</label>
          <input id="nameInput" type="text" placeholder="留空自动命名">
        </div>
      </div>
      <button id="sendBtn" class="btn" type="button">推送到 RushDrop 下载</button>
      <div id="sendMsg" class="msg"></div>
    </div>

    <div class="card">
      <h2>
        <span id="queueTitle">下载队列</span>
        <button id="refreshBtn" class="btn-sm" type="button">刷新</button>
      </h2>
      <div id="taskList"><div class="empty">正在读取任务…</div></div>
    </div>

    <details id="nasSettingsCard" class="card hide">
      <summary>
        <span>NAS 代理与登录态 Cookies 设置</span>
        <span style="font-size:12px;color:#5b6e87">展开 ▾</span>
      </summary>
      <div style="margin-top:8px">
        <div id="nasCompStatus" class="hint"></div>
        <label for="netModeSel">网络模式</label>
        <select id="netModeSel">
          <option value="system">system (跟随容器环境变量)</option>
          <option value="manual">manual (自定义代理)</option>
          <option value="direct">direct (直连)</option>
        </select>
        <label for="proxyInput">自定义代理地址（socks5:// 自动转为 socks5h://）</label>
        <input id="proxyInput" type="text" placeholder="http://192.168.1.2:7890 或 socks5://192.168.1.2:1080">
        <div class="row">
          <button id="saveNetBtn" class="btn-sm" type="button" style="padding:8px 10px">保存代理</button>
          <button id="testNetBtn" class="btn-sm" type="button" style="padding:8px 10px">测试连通性</button>
        </div>
        <div id="netMsg" class="msg"></div>

        <hr style="border:none;border-top:1px solid #edf2f8;margin:12px 0">
        <label for="cookieDomain">导入 Netscape cookies.txt（解决 YouTube / Facebook 人机验证）</label>
        <input id="cookieDomain" type="text" value="youtube.com" placeholder="站点域名，如 youtube.com">
        <label for="cookieFile">选择本地 cookies.txt 文件（或粘贴到下方）</label>
        <input id="cookieFile" type="file" accept=".txt,text/plain">
        <textarea id="cookieText" placeholder="# Netscape HTTP Cookie File&#10;…" style="min-height:72px;font-family:monospace;font-size:12px;margin-top:6px"></textarea>
        <div class="row">
          <button id="syncCookieBtn" class="btn-sm" type="button" style="padding:8px 10px">上传同步 Cookies</button>
          <button id="clearCookieBtn" class="btn-sm btn-danger" type="button" style="padding:8px 10px">清除已同步</button>
        </div>
        <div id="cookieMsg" class="msg"></div>
      </div>
    </details>
  </div>

  <div class="foot">仅限同一局域网使用 · 所有 API 均需口令鉴权 · 不在日志记录口令与 Cookies</div>
</div>

<script>
(function(){
  const STORE_KEY = "rushdrop_lan_token_v1";
  let token = "";
  let isNasMode = false;
  let pollTimer = null;

  const qs = new URLSearchParams(location.search);
  const urlToken = (qs.get("token") || "").trim();
  if (urlToken) {
    token = urlToken;
    try { localStorage.setItem(STORE_KEY, token); } catch (_) {}
    try { history.replaceState(null, "", location.pathname); } catch (_) {}
  } else {
    try { token = (localStorage.getItem(STORE_KEY) || "").trim(); } catch (_) {}
  }

  const $ = (id) => document.getElementById(id);
  const authCard = $("authCard"), mainArea = $("mainArea"), connBadge = $("connBadge");
  const authMsg = $("authMsg"), sendMsg = $("sendMsg"), taskList = $("taskList");
  const nasSettingsCard = $("nasSettingsCard"), nasDirPill = $("nasDirPill");

  function showMsg(el, kind, text) {
    el.className = "msg " + kind;
    el.textContent = text;
  }
  function clearMsg(el) { el.className = "msg"; el.textContent = ""; }

  function extractUrls(text) {
    const raw = String(text || "").match(/https?:\/\/[^\s"'<>]+|ftps?:\/\/[^\s"'<>]+/gi) || [];
    const seen = new Set();
    const out = [];
    for (let u of raw) {
      u = u.replace(/[),.;!?，。；！？、】》」]+$/g, "");
      if (!seen.has(u)) { seen.add(u); out.push(u); }
    }
    return out;
  }

  function fmtBytes(n) {
    n = Number(n || 0);
    if (!Number.isFinite(n) || n <= 0) return "0 B";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let i = 0;
    while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
    return (i === 0 ? n.toFixed(0) : n.toFixed(1)) + " " + units[i];
  }

  async function api(path, opts) {
    const headers = Object.assign({ "Authorization": "Bearer " + token }, (opts && opts.headers) || {});
    const res = await fetch(path, Object.assign({}, opts, { headers, cache: "no-store" }));
    const data = await res.json().catch(() => ({}));
    return { status: res.status, data };
  }

  function showAuth(reason) {
    if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
    mainArea.classList.add("hide");
    authCard.classList.remove("hide");
    connBadge.textContent = "未连接";
    if (reason) showMsg(authMsg, "err", reason);
  }

  async function loadNasSettings() {
    if (!isNasMode) return;
    const r = await api("/api/settings");
    if (r.status === 200 && r.data && r.data.ok) {
      const s = r.data;
      $("netModeSel").value = s.network_mode || "system";
      $("proxyInput").value = s.proxy_url || "";
      $("nasCompStatus").textContent =
        `组件校验：${s.component_lock_status || "unknown"} | Cookies：${s.cookies_configured ? "已配置" : "未配置"}`;
      if (s.default_download_dir) {
        nasDirPill.textContent = `飞牛 NAS 保存目录：${s.default_download_dir}`;
        nasDirPill.classList.remove("hide");
      }
    }
  }

  function showMain(statusData) {
    authCard.classList.add("hide");
    mainArea.classList.remove("hide");
    isNasMode = Boolean(statusData && statusData.nas_mode);
    if (isNasMode) {
      $("pageTitle").textContent = "RushDrop 飞牛 NAS 投递";
      $("pageSub").textContent = "鸿蒙 / iOS / 安卓 / iPad · 24h 离线下载到 NAS";
      $("queueTitle").textContent = "NAS 下载队列";
      $("sendBtn").textContent = "推送到飞牛 NAS 下载";
      nasSettingsCard.classList.remove("hide");
      if (statusData.download_dir) {
        nasDirPill.textContent = `飞牛 NAS 保存目录：${statusData.download_dir}`;
        nasDirPill.classList.remove("hide");
      }
      loadNasSettings();
    } else {
      $("pageTitle").textContent = "RushDrop 手机投递";
      $("pageSub").textContent = "鸿蒙 / iOS / 安卓 / iPad · 复用电脑代理与登录态";
      $("queueTitle").textContent = "电脑下载队列";
      $("sendBtn").textContent = "推送到电脑下载";
      nasSettingsCard.classList.add("hide");
      nasDirPill.classList.add("hide");
    }
    connBadge.textContent = "已连接";
    refreshTasks();
    if (!pollTimer) pollTimer = setInterval(refreshTasks, 2000);
  }

  async function verifyAndEnter(cand) {
    token = String(cand || "").trim();
    if (!token) { showAuth("请输入口令"); return; }
    clearMsg(authMsg);
    try {
      const r = await api("/api/status");
      if (r.status === 200 && r.data && r.data.ok) {
        try { localStorage.setItem(STORE_KEY, token); } catch (_) {}
        showMain(r.data);
      } else if (r.status === 429) {
        showAuth("错误次数过多，请 60 秒后重试");
      } else {
        showAuth((r.data && r.data.error) || "口令无效或已更换，请重新确认");
      }
    } catch (e) {
      showAuth("无法连接 RushDrop，请确认在同一局域网且服务已开启");
    }
  }

  function stateLabel(st) {
    const map = {
      queued: ["排队中", ""],
      resolving: ["解析中", "running"],
      running: ["下载中", "running"],
      finishing: ["收尾中", "running"],
      paused: ["已暂停", ""],
      completed: ["已完成", "completed"],
      failed: ["失败", "failed"],
      cancelled: ["已取消", ""]
    };
    const k = String(st || "").toLowerCase();
    return map[k] || [st || "未知", ""];
  }

  async function controlTask(taskId, action) {
    if (action === "remove" && !confirm("确认仅从列表中移除该任务记录？（不会删除硬盘文件）")) {
      return;
    }
    const r = await api("/api/task/control", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ task_id: taskId, action })
    });
    if (r.status === 401) { showAuth("口令已失效，请重新验证"); return; }
    if (r.status !== 200) {
      showMsg(sendMsg, "err", (r.data && r.data.error) || "操作失败");
    }
    refreshTasks();
  }

  function renderTasks(tasks) {
    taskList.innerHTML = "";
    if (!Array.isArray(tasks) || tasks.length === 0) {
      const d = document.createElement("div");
      d.className = "empty";
      d.textContent = "队列暂无任务，在上方粘贴链接即可推送";
      taskList.appendChild(d);
      return;
    }
    for (const t of tasks.slice(0, 15)) {
      const item = document.createElement("div");
      item.className = "task";
      const top = document.createElement("div");
      top.className = "t-top";
      const name = document.createElement("div");
      name.className = "t-name";
      name.textContent = t.file_name || t.task_id || "下载任务";
      const [label, cls] = stateLabel(t.state);
      const st = document.createElement("span");
      st.className = "t-state " + cls;
      st.textContent = label;
      top.appendChild(name);
      top.appendChild(st);
      item.appendChild(top);

      const recv = Number(t.bytes_received || 0);
      const total = Number(t.total_bytes || 0);
      const pct = total > 0 ? Math.min(100, Math.round((recv / total) * 100)) : (cls === "completed" ? 100 : 0);
      const bar = document.createElement("div");
      bar.className = "bar";
      const fill = document.createElement("i");
      fill.style.width = pct + "%";
      bar.appendChild(fill);
      item.appendChild(bar);

      const meta = document.createElement("div");
      meta.className = "t-meta";
      const left = document.createElement("span");
      left.textContent = total > 0 ? `${fmtBytes(recv)} / ${fmtBytes(total)} (${pct}%)` : fmtBytes(recv);
      const right = document.createElement("span");
      right.textContent = Number(t.speed_bps || 0) > 0 ? `${fmtBytes(t.speed_bps)}/s` : "";
      meta.appendChild(left);
      meta.appendChild(right);
      item.appendChild(meta);

      if (t.last_error) {
        const err = document.createElement("div");
        err.className = "t-err";
        err.textContent = t.last_error;
        item.appendChild(err);
      }

      const stLow = String(t.state || "").toLowerCase();
      const ops = document.createElement("div");
      ops.className = "t-ops";
      const tid = String(t.task_id || "");
      if (tid) {
        if (stLow === "running" || stLow === "resolving" || stLow === "finishing") {
          const b = document.createElement("button");
          b.className = "btn-sm"; b.type = "button"; b.textContent = "暂停";
          b.addEventListener("click", () => controlTask(tid, "pause"));
          ops.appendChild(b);
        } else if (stLow === "paused" || stLow === "queued") {
          const b = document.createElement("button");
          b.className = "btn-sm"; b.type = "button"; b.textContent = "继续";
          b.addEventListener("click", () => controlTask(tid, "resume"));
          ops.appendChild(b);
        } else if (stLow === "failed" || stLow === "cancelled") {
          const b = document.createElement("button");
          b.className = "btn-sm"; b.type = "button"; b.textContent = "重试";
          b.addEventListener("click", () => controlTask(tid, "retry"));
          ops.appendChild(b);
        }
        const rm = document.createElement("button");
        rm.className = "btn-sm btn-danger"; rm.type = "button"; rm.textContent = "移除记录";
        rm.addEventListener("click", () => controlTask(tid, "remove"));
        ops.appendChild(rm);
      }
      if (ops.children.length > 0) item.appendChild(ops);
      taskList.appendChild(item);
    }
  }

  async function refreshTasks() {
    if (!token) return;
    try {
      const r = await api("/api/tasks");
      if (r.status === 401 || r.status === 403) { showAuth("口令已失效，请重新验证"); return; }
      if (r.status === 200 && r.data && r.data.ok) {
        connBadge.textContent = r.data.queue_running ? "运行中" : "已连接";
        renderTasks(r.data.tasks || []);
      }
    } catch (_) {
      connBadge.textContent = "连接中断";
    }
  }

  $("authBtn").addEventListener("click", () => verifyAndEnter($("tokenInput").value));
  $("tokenInput").addEventListener("keydown", (e) => { if (e.key === "Enter") verifyAndEnter($("tokenInput").value); });
  $("logoutBtn").addEventListener("click", () => {
    try { localStorage.removeItem(STORE_KEY); } catch (_) {}
    token = "";
    $("tokenInput").value = "";
    showAuth("");
  });
  $("refreshBtn").addEventListener("click", refreshTasks);

  $("sendBtn").addEventListener("click", async () => {
    const urls = extractUrls($("urlBox").value);
    if (urls.length === 0) {
      showMsg(sendMsg, "err", "未识别到 http://、https:// 或 ftp:// 链接，请检查粘贴内容");
      return;
    }
    const q = $("qualitySel").value;
    const payload = {
      urls,
      filename: urls.length === 1 ? ($("nameInput").value || "").trim() || null : null,
      max_height: (q === "1080" || q === "720") ? Number(q) : null,
      audio_only: q === "audio"
    };
    const btn = $("sendBtn");
    btn.disabled = true;
    showMsg(sendMsg, "info", `正在推送 ${urls.length} 条链接…`);
    try {
      const r = await api("/api/add", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload)
      });
      if (r.status === 401) { showAuth("口令已失效，请重新验证"); return; }
      if (r.status === 200 && r.data && r.data.ok) {
        const added = (r.data.added || []).length;
        const errs = r.data.errors || [];
        if (errs.length === 0) {
          showMsg(sendMsg, "ok", `已推送 ${added} 条任务，正在后台下载`);
          $("urlBox").value = "";
          $("nameInput").value = "";
        } else {
          showMsg(sendMsg, "err", `成功 ${added} 条，失败 ${errs.length} 条：${errs[0]}`);
        }
        refreshTasks();
      } else {
        showMsg(sendMsg, "err", (r.data && r.data.error) || "推送失败");
      }
    } catch (_) {
      showMsg(sendMsg, "err", "网络异常，请检查是否处于同一局域网");
    } finally {
      btn.disabled = false;
    }
  });

  $("saveNetBtn").addEventListener("click", async () => {
    const mode = $("netModeSel").value;
    const proxy_url = $("proxyInput").value.trim();
    const r = await api("/api/settings", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ network_mode: mode, proxy_url })
    });
    if (r.status === 200 && r.data && r.data.ok) {
      showMsg($("netMsg"), "ok", `代理已保存：${r.data.network_mode}${r.data.proxy_url ? " (" + r.data.proxy_url + ")" : ""}`);
      $("proxyInput").value = r.data.proxy_url || "";
    } else {
      showMsg($("netMsg"), "err", (r.data && r.data.error) || "保存失败");
    }
  });

  $("testNetBtn").addEventListener("click", async () => {
    const mode = $("netModeSel").value;
    const proxy = $("proxyInput").value.trim();
    showMsg($("netMsg"), "info", "正在测试连通性…");
    const r = await api("/api/network/test", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ mode, proxy: proxy || null })
    });
    if (r.status === 200 && r.data && r.data.ok) {
      showMsg($("netMsg"), "ok", `连通成功：HTTP ${r.data.status_code || "-"}，延迟 ${r.data.latency_ms || 0} ms`);
    } else {
      showMsg($("netMsg"), "err", `测通失败：${(r.data && r.data.error) || "无法连接目标"}`);
    }
  });

  $("cookieFile").addEventListener("change", (e) => {
    const f = e.target.files && e.target.files[0];
    if (!f) return;
    const reader = new FileReader();
    reader.onload = () => { $("cookieText").value = String(reader.result || ""); };
    reader.readAsText(f, "utf-8");
  });

  $("syncCookieBtn").addEventListener("click", async () => {
    const domain = $("cookieDomain").value.trim() || "youtube.com";
    const netscape_content = $("cookieText").value;
    if (!netscape_content.includes("# Netscape HTTP Cookie File")) {
      showMsg($("cookieMsg"), "err", "请提供包含 # Netscape HTTP Cookie File 头的 cookies.txt 内容");
      return;
    }
    const r = await api("/api/cookies", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ domain, netscape_content })
    });
    if (r.status === 200 && r.data && r.data.ok) {
      showMsg($("cookieMsg"), "ok", `已同步 ${r.data.domain} 的 ${r.data.synced_count} 条 Cookies（共 ${r.data.total_count} 条）`);
      $("cookieText").value = "";
      loadNasSettings();
    } else {
      showMsg($("cookieMsg"), "err", (r.data && r.data.error) || "同步失败");
    }
  });

  $("clearCookieBtn").addEventListener("click", async () => {
    if (!confirm("确认清除 NAS 上已同步的 Cookies？")) return;
    const r = await api("/api/cookies", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ clear: true })
    });
    if (r.status === 200 && r.data && r.data.ok) {
      showMsg($("cookieMsg"), "ok", "已清除已同步 Cookies");
      loadNasSettings();
    } else {
      showMsg($("cookieMsg"), "err", (r.data && r.data.error) || "清除失败");
    }
  });

  if (token) verifyAndEnter(token);
  else showAuth("");
})();
</script>
</body>
</html>
"##;

pub fn generate_lan_drop_token() -> String {
    let mut hasher = Sha256::new();
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

/// Detects the primary outbound LAN IPv4 address using the OS routing table (zero packets sent).
pub fn detect_lan_ipv4() -> String {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("192.0.2.1:80").is_ok()
        && let Ok(addr) = sock.local_addr()
        && let IpAddr::V4(v4) = addr.ip()
        && !v4.is_unspecified()
    {
        return v4.to_string();
    }
    "127.0.0.1".to_string()
}

/// Returns true only for loopback, RFC1918 private, link-local, CGNAT (100.64.0.0/10),
/// and IPv6 loopback / ULA / link-local peers.
pub fn is_allowed_lan_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_allowed_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                is_allowed_ipv4(mapped)
            } else {
                is_allowed_ipv6(v6)
            }
        }
    }
}

fn is_allowed_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64;
    v4.is_loopback() || v4.is_private() || v4.is_link_local() || is_cgnat
}

fn is_allowed_ipv6(v6: Ipv6Addr) -> bool {
    let seg0 = v6.segments()[0];
    let is_ula = (seg0 & 0xfe00) == 0xfc00;
    let is_link_local = (seg0 & 0xffc0) == 0xfe80;
    v6.is_loopback() || is_ula || is_link_local
}

/// Generates a square boolean QR module matrix (`true` = dark module) for native `egui` painting.
pub fn build_qr_matrix(text: &str) -> Option<(usize, Vec<bool>)> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let width = code.width();
    let modules = code
        .into_colors()
        .into_iter()
        .map(|c| c == qrcode::Color::Dark)
        .collect();
    Some((width, modules))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Default)]
struct AuthRateLimiter {
    failures: HashMap<IpAddr, VecDeque<Instant>>,
}

impl AuthRateLimiter {
    fn is_blocked(&mut self, ip: IpAddr, now: Instant) -> bool {
        let Some(queue) = self.failures.get_mut(&ip) else {
            return false;
        };
        while queue
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > AUTH_FAIL_WINDOW)
        {
            queue.pop_front();
        }
        queue.len() >= MAX_AUTH_FAILS_PER_WINDOW
    }

    fn record_failure(&mut self, ip: IpAddr, now: Instant) {
        let queue = self.failures.entry(ip).or_default();
        while queue
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > AUTH_FAIL_WINDOW)
        {
            queue.pop_front();
        }
        queue.push_back(now);
    }

    fn clear_ip(&mut self, ip: IpAddr) {
        self.failures.remove(&ip);
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum HttpParseError {
    TooLarge,
    BadRequest(&'static str),
}

fn read_http_request(
    stream: &mut TcpStream,
    max_bytes: usize,
) -> Result<ParsedHttpRequest, HttpParseError> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= max_bytes {
            return Err(HttpParseError::TooLarge);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err(HttpParseError::BadRequest("Empty request")),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return Err(HttpParseError::BadRequest("Read failed")),
        }
    };

    let head_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpParseError::BadRequest("Invalid UTF-8 headers"))?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines
        .next()
        .ok_or(HttpParseError::BadRequest("Missing request line"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(HttpParseError::BadRequest("Missing method"))?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or(HttpParseError::BadRequest("Missing target"))?;
    let path = raw_target.split('?').next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if header_end + 4 + content_length > max_bytes {
        return Err(HttpParseError::TooLarge);
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let to_read = (content_length - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => return Err(HttpParseError::BadRequest("Truncated body")),
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => return Err(HttpParseError::BadRequest("Body read failed")),
        }
    }
    body.truncate(content_length);

    Ok(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}\r\n",
        status,
        reason,
        content_type,
        body.len(),
        SECURITY_HEADERS
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn write_json(stream: &mut TcpStream, status: u16, reason: &str, value: &serde_json::Value) {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_http_response(
        stream,
        status,
        reason,
        "application/json; charset=utf-8",
        &bytes,
    );
}

fn extract_request_token(headers: &HashMap<String, String>) -> Option<&str> {
    if let Some(auth) = headers.get("authorization") {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            return Some(rest.trim());
        }
    }
    headers.get("x-rushdrop-token").map(|s| s.trim())
}

fn dispatch_core_command(
    call_tx: &Sender<PendingIpcCall>,
    on_wake: Option<&Arc<dyn Fn() + Send + Sync>>,
    command: &str,
    args: serde_json::Value,
    timeout: Duration,
) -> IpcResponse {
    let (reply_tx, reply_rx) = mpsc::channel();
    let req = IpcRequest {
        version: 1,
        token: String::new(),
        command: command.to_string(),
        args,
    };
    if call_tx
        .send(PendingIpcCall {
            request: req,
            reply_tx,
        })
        .is_err()
    {
        return IpcResponse::err(10, ErrorCode::InternalError, "RushDrop core is shutting down");
    }
    if let Some(cb) = on_wake {
        cb();
    }
    reply_rx.recv_timeout(timeout).unwrap_or_else(|_| {
        IpcResponse::err(10, ErrorCode::InternalError, "Timed out waiting for RushDrop core")
    })
}

/// Parses task list payload from either real `ipc_task_list` (`data.items[].snapshot`)
/// or simplified stub shape (`data.tasks[]`).
fn map_task_list_response(data: &serde_json::Value) -> Vec<serde_json::Value> {
    if let Some(items) = data.get("items").and_then(|v| v.as_array()) {
        return items
            .iter()
            .rev()
            .take(30)
            .map(|entry| {
                let snap = entry.get("snapshot").unwrap_or(entry);
                let file_name = snap
                    .get("display_name")
                    .or_else(|| snap.get("file_name"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let last_error = snap
                    .get("last_error")
                    .and_then(|e| e.get("message"))
                    .or_else(|| snap.get("reason"))
                    .or_else(|| snap.get("error_code"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "task_id": snap.get("task_id"),
                    "file_name": file_name,
                    "state": snap.get("state"),
                    "bytes_received": snap.get("bytes_received"),
                    "total_bytes": snap.get("total_bytes"),
                    "speed_bps": entry.get("speed_bps").or_else(|| snap.get("speed_bps")),
                    "category": entry.get("category"),
                    "last_error": last_error,
                })
            })
            .collect();
    }
    data.get("tasks")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .rev()
                .take(30)
                .map(|t| {
                    serde_json::json!({
                        "task_id": t.get("task_id"),
                        "file_name": t.get("file_name"),
                        "state": t.get("state"),
                        "bytes_received": t.get("bytes_received"),
                        "total_bytes": t.get("total_bytes"),
                        "speed_bps": t.get("speed_bps"),
                        "last_error": t.get("last_error").and_then(|e| e.get("message")),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Deserialize)]
struct AddPayload {
    url: Option<String>,
    urls: Option<Vec<String>>,
    filename: Option<String>,
    max_height: Option<u32>,
    #[serde(default)]
    audio_only: bool,
}

#[derive(Debug, Deserialize)]
struct TaskControlPayload {
    task_id: String,
    action: String,
}

#[derive(Debug, Deserialize)]
struct SettingsPayload {
    network_mode: Option<String>,
    proxy_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NetworkTestPayload {
    mode: Option<String>,
    proxy: Option<String>,
    target_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CookiesPayload {
    #[serde(default)]
    clear: bool,
    domain: Option<String>,
    netscape_content: Option<String>,
}

fn is_supported_drop_url(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("ftps://")
}

#[allow(clippy::too_many_arguments)]
fn handle_connection(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    expected_token: &str,
    nas_mode: bool,
    limiter: &Arc<Mutex<AuthRateLimiter>>,
    call_tx: &Sender<PendingIpcCall>,
    on_wake: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(12)));

    if !is_allowed_lan_peer(peer_ip) {
        write_json(
            &mut stream,
            403,
            "Forbidden",
            &serde_json::json!({ "ok": false, "error": "仅允许局域网设备访问" }),
        );
        return;
    }

    let max_bytes = if nas_mode {
        MAX_NAS_COOKIES_REQUEST_BYTES
    } else {
        MAX_HTTP_REQUEST_BYTES
    };
    let req = match read_http_request(&mut stream, max_bytes) {
        Ok(r) => r,
        Err(HttpParseError::TooLarge) => {
            write_json(
                &mut stream,
                413,
                "Payload Too Large",
                &serde_json::json!({ "ok": false, "error": "请求体积超过上限" }),
            );
            return;
        }
        Err(HttpParseError::BadRequest(msg)) => {
            write_json(
                &mut stream,
                400,
                "Bad Request",
                &serde_json::json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    if req.path == "/" || req.path == "/index.html" {
        if req.method != "GET" && req.method != "HEAD" {
            write_json(
                &mut stream,
                405,
                "Method Not Allowed",
                &serde_json::json!({ "ok": false, "error": "Method not allowed" }),
            );
            return;
        }
        let body = if req.method == "HEAD" {
            &[][..]
        } else {
            LAN_DROP_HTML.as_bytes()
        };
        write_http_response(
            &mut stream,
            200,
            "OK",
            "text/html; charset=utf-8",
            body,
        );
        return;
    }

    if !req.path.starts_with("/api/") {
        write_json(
            &mut stream,
            404,
            "Not Found",
            &serde_json::json!({ "ok": false, "error": "Not found" }),
        );
        return;
    }

    let now = Instant::now();
    if let Ok(mut guard) = limiter.lock()
        && guard.is_blocked(peer_ip, now)
    {
        write_json(
            &mut stream,
            429,
            "Too Many Requests",
            &serde_json::json!({ "ok": false, "error": "错误口令次数过多，请 60 秒后重试" }),
        );
        return;
    }

    let supplied = extract_request_token(&req.headers).unwrap_or("");
    if !constant_time_eq(supplied, expected_token) {
        if let Ok(mut guard) = limiter.lock() {
            guard.record_failure(peer_ip, now);
        }
        write_json(
            &mut stream,
            401,
            "Unauthorized",
            &serde_json::json!({ "ok": false, "error": "访问口令无效或已更换" }),
        );
        return;
    }
    if let Ok(mut guard) = limiter.lock() {
        guard.clear_ip(peer_ip);
    }

    let default_timeout = Duration::from_secs(8);
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/status") => {
            let resp = dispatch_core_command(
                call_tx,
                on_wake,
                "daemon.status",
                serde_json::json!({}),
                default_timeout,
            );
            if !resp.ok {
                write_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &serde_json::json!({ "ok": false, "error": "读取状态失败" }),
                );
                return;
            }
            let data = resp.data.unwrap_or_default();
            let mut out = serde_json::json!({
                "ok": true,
                "project": "RushDrop",
                "version": env!("CARGO_PKG_VERSION"),
                "nas_mode": nas_mode,
                "task_count": data.get("task_count").cloned().unwrap_or_else(|| serde_json::json!(0)),
                "queue_running": data.get("queue_running").cloned().unwrap_or_else(|| serde_json::json!(false)),
            });
            if nas_mode {
                let cfg_resp = dispatch_core_command(
                    call_tx,
                    on_wake,
                    "config.get",
                    serde_json::json!({}),
                    default_timeout,
                );
                if cfg_resp.ok
                    && let Some(cfg) = cfg_resp.data
                    && let Some(map) = out.as_object_mut()
                {
                    let redacted_proxy = cfg
                        .get("proxy_url")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(mdm_engine::redact_proxy_url);
                    let cookies_configured = cfg
                        .get("ytdlp_cookies_file")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                    map.insert(
                        "download_dir".to_string(),
                        cfg.get("default_download_dir").cloned().unwrap_or(serde_json::Value::Null),
                    );
                    map.insert(
                        "network_mode".to_string(),
                        cfg.get("network_mode").cloned().unwrap_or_else(|| serde_json::json!("system")),
                    );
                    map.insert(
                        "proxy_url_redacted".to_string(),
                        serde_json::to_value(redacted_proxy).unwrap_or(serde_json::Value::Null),
                    );
                    map.insert(
                        "cookies_configured".to_string(),
                        serde_json::Value::Bool(cookies_configured),
                    );
                }
            }
            write_json(&mut stream, 200, "OK", &out);
        }
        ("GET", "/api/tasks") => {
            let status_resp = dispatch_core_command(
                call_tx,
                on_wake,
                "daemon.status",
                serde_json::json!({}),
                default_timeout,
            );
            let queue_running = status_resp
                .data
                .as_ref()
                .and_then(|d| d.get("queue_running"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let resp = dispatch_core_command(
                call_tx,
                on_wake,
                "task.list",
                serde_json::json!({}),
                default_timeout,
            );
            if !resp.ok {
                write_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &serde_json::json!({ "ok": false, "error": "读取任务列表失败" }),
                );
                return;
            }
            let items = resp
                .data
                .as_ref()
                .map(map_task_list_response)
                .unwrap_or_default();
            write_json(
                &mut stream,
                200,
                "OK",
                &serde_json::json!({
                    "ok": true,
                    "queue_running": queue_running,
                    "tasks": items,
                }),
            );
        }
        ("POST", "/api/add") => {
            let Ok(payload) = serde_json::from_slice::<AddPayload>(&req.body) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": "JSON 格式无效" }),
                );
                return;
            };
            let mut candidates = Vec::new();
            if let Some(u) = payload.url {
                let t = u.trim();
                if !t.is_empty() {
                    candidates.push(t.to_string());
                }
            }
            if let Some(list) = payload.urls {
                for u in list {
                    let t = u.trim();
                    if !t.is_empty() && !candidates.iter().any(|x| x == t) {
                        candidates.push(t.to_string());
                    }
                }
            }
            if candidates.is_empty() {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": "请至少提供一条有效链接" }),
                );
                return;
            }
            candidates.truncate(MAX_BATCH_URLS_PER_REQUEST);

            let mut added = Vec::new();
            let mut errors = Vec::new();
            let single = candidates.len() == 1;
            for url in candidates {
                if !is_supported_drop_url(&url) {
                    errors.push(format!("不支持的协议: {}", url));
                    continue;
                }
                let mut args = serde_json::Map::new();
                args.insert("url".to_string(), serde_json::Value::String(url.clone()));
                args.insert("start_now".to_string(), serde_json::Value::Bool(true));
                if single
                    && let Some(ref fname) = payload.filename
                    && !fname.trim().is_empty()
                {
                    args.insert(
                        "filename".to_string(),
                        serde_json::Value::String(fname.trim().to_string()),
                    );
                }
                if let Some(h) = payload.max_height {
                    args.insert("max_height".to_string(), serde_json::json!(h));
                }
                if payload.audio_only {
                    args.insert("audio_only".to_string(), serde_json::Value::Bool(true));
                }
                let resp = dispatch_core_command(
                    call_tx,
                    on_wake,
                    "task.add",
                    serde_json::Value::Object(args),
                    default_timeout,
                );
                if resp.ok {
                    let tid = resp
                        .data
                        .as_ref()
                        .and_then(|d| d.get("task_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    added.push(serde_json::json!({ "task_id": tid, "url": url }));
                } else {
                    let msg = resp
                        .error
                        .as_ref()
                        .map(|e| e.message.clone())
                        .unwrap_or_else(|| "添加任务失败".to_string());
                    errors.push(msg);
                }
            }

            let status = if added.is_empty() && !errors.is_empty() {
                400
            } else {
                200
            };
            let reason = if status == 200 { "OK" } else { "Bad Request" };
            write_json(
                &mut stream,
                status,
                reason,
                &serde_json::json!({
                    "ok": status == 200,
                    "added": added,
                    "errors": errors,
                }),
            );
        }
        ("POST", "/api/task/control") => {
            let Ok(payload) = serde_json::from_slice::<TaskControlPayload>(&req.body) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": "JSON 格式无效" }),
                );
                return;
            };
            let cmd = match payload.action.trim().to_ascii_lowercase().as_str() {
                "pause" => "task.pause",
                "resume" => "task.resume",
                "retry" => "task.retry",
                "remove" => "task.remove",
                "delete_files" => {
                    write_json(
                        &mut stream,
                        403,
                        "Forbidden",
                        &serde_json::json!({ "ok": false, "error": "Web 端禁止删除硬盘文件" }),
                    );
                    return;
                }
                _ => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &serde_json::json!({ "ok": false, "error": "不支持的操作" }),
                    );
                    return;
                }
            };
            let tid = payload.task_id.trim();
            if tid.is_empty() {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": "缺少 task_id" }),
                );
                return;
            }
            let resp = dispatch_core_command(
                call_tx,
                on_wake,
                cmd,
                serde_json::json!({ "task_id": tid }),
                default_timeout,
            );
            if resp.ok {
                write_json(&mut stream, 200, "OK", &serde_json::json!({ "ok": true, "data": resp.data }));
            } else {
                let err_msg = resp
                    .error
                    .as_ref()
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| "操作失败".to_string());
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": err_msg }),
                );
            }
        }
        ("GET", "/api/settings") => {
            if !nas_mode {
                write_json(
                    &mut stream,
                    403,
                    "Forbidden",
                    &serde_json::json!({ "ok": false, "error": "仅 NAS 无头模式开放远程设置" }),
                );
                return;
            }
            let cfg_resp = dispatch_core_command(
                call_tx,
                on_wake,
                "config.get",
                serde_json::json!({}),
                default_timeout,
            );
            let doc_resp = dispatch_core_command(
                call_tx,
                on_wake,
                "doctor",
                serde_json::json!({ "verify_components": false }),
                default_timeout,
            );
            if !cfg_resp.ok {
                write_json(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &serde_json::json!({ "ok": false, "error": "读取配置失败" }),
                );
                return;
            }
            let cfg = cfg_resp.data.unwrap_or_default();
            let redacted_proxy = cfg
                .get("proxy_url")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(mdm_engine::redact_proxy_url);
            let cookies_configured = cfg
                .get("ytdlp_cookies_file")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            let lock_status = doc_resp
                .data
                .as_ref()
                .and_then(|d| d.get("component_lock_status"))
                .cloned()
                .unwrap_or_else(|| serde_json::json!("unknown"));
            write_json(
                &mut stream,
                200,
                "OK",
                &serde_json::json!({
                    "ok": true,
                    "network_mode": cfg.get("network_mode").cloned().unwrap_or_else(|| serde_json::json!("system")),
                    "proxy_url": redacted_proxy,
                    "default_download_dir": cfg.get("default_download_dir"),
                    "cookies_configured": cookies_configured,
                    "component_lock_status": lock_status,
                }),
            );
        }
        ("POST", "/api/settings") => {
            if !nas_mode {
                write_json(
                    &mut stream,
                    403,
                    "Forbidden",
                    &serde_json::json!({ "ok": false, "error": "仅 NAS 无头模式开放远程设置" }),
                );
                return;
            }
            let Ok(payload) = serde_json::from_slice::<SettingsPayload>(&req.body) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": "JSON 格式无效" }),
                );
                return;
            };
            let mode = payload
                .network_mode
                .as_deref()
                .map(str::trim)
                .unwrap_or("system");
            let normalized_proxy = payload
                .proxy_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(mdm_engine::normalize_proxy_url_for_remote_dns);
            let resp = dispatch_core_command(
                call_tx,
                on_wake,
                "network.set",
                serde_json::json!({
                    "mode": mode,
                    "proxy": normalized_proxy,
                }),
                default_timeout,
            );
            if resp.ok {
                let d = resp.data.unwrap_or_default();
                let redacted_proxy = d
                    .get("proxy_url")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(mdm_engine::redact_proxy_url);
                write_json(
                    &mut stream,
                    200,
                    "OK",
                    &serde_json::json!({
                        "ok": true,
                        "network_mode": d.get("network_mode"),
                        "proxy_url": redacted_proxy,
                    }),
                );
            } else {
                let err_msg = resp
                    .error
                    .as_ref()
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| "保存代理失败".to_string());
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": err_msg }),
                );
            }
        }
        ("POST", "/api/network/test") => {
            if !nas_mode {
                write_json(
                    &mut stream,
                    403,
                    "Forbidden",
                    &serde_json::json!({ "ok": false, "error": "仅 NAS 无头模式开放远程测通" }),
                );
                return;
            }
            let payload: NetworkTestPayload =
                serde_json::from_slice(&req.body).unwrap_or(NetworkTestPayload {
                    mode: None,
                    proxy: None,
                    target_url: None,
                });
            let resp = dispatch_core_command(
                call_tx,
                on_wake,
                "network.test",
                serde_json::json!({
                    "mode": payload.mode,
                    "proxy": payload.proxy,
                    "url": payload.target_url,
                    "timeout_ms": 5000,
                }),
                Duration::from_secs(10),
            );
            if resp.ok {
                let d = resp.data.unwrap_or_default();
                write_json(&mut stream, 200, "OK", &d);
            } else {
                let err_msg = resp
                    .error
                    .as_ref()
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| "测通失败".to_string());
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": err_msg }),
                );
            }
        }
        ("POST", "/api/cookies") => {
            if !nas_mode {
                write_json(
                    &mut stream,
                    403,
                    "Forbidden",
                    &serde_json::json!({ "ok": false, "error": "仅 NAS 无头模式开放远程同步 Cookies" }),
                );
                return;
            }
            let Ok(payload) = serde_json::from_slice::<CookiesPayload>(&req.body) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": "JSON 格式无效" }),
                );
                return;
            };
            if payload.clear {
                let resp = dispatch_core_command(
                    call_tx,
                    on_wake,
                    "cookies.clear",
                    serde_json::json!({}),
                    default_timeout,
                );
                if resp.ok {
                    write_json(&mut stream, 200, "OK", &serde_json::json!({ "ok": true, "cleared": true }));
                } else {
                    write_json(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &serde_json::json!({ "ok": false, "error": "清除 Cookies 失败" }),
                    );
                }
                return;
            }
            let domain = payload
                .domain
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("youtube.com");
            let Some(content) = payload.netscape_content.as_deref() else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": "缺少 netscape_content" }),
                );
                return;
            };
            let resp = dispatch_core_command(
                call_tx,
                on_wake,
                "cookies.sync",
                serde_json::json!({
                    "domain": domain,
                    "netscape_content": content,
                }),
                default_timeout,
            );
            if resp.ok {
                let d = resp.data.unwrap_or_default();
                write_json(
                    &mut stream,
                    200,
                    "OK",
                    &serde_json::json!({
                        "ok": true,
                        "domain": d.get("domain"),
                        "synced_count": d.get("synced_count"),
                        "total_count": d.get("total_count"),
                    }),
                );
            } else {
                let err_msg = resp
                    .error
                    .as_ref()
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| "同步 Cookies 失败".to_string());
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({ "ok": false, "error": err_msg }),
                );
            }
        }
        (
            "/api/status"
            | "/api/tasks"
            | "/api/add"
            | "/api/task/control"
            | "/api/settings"
            | "/api/network/test"
            | "/api/cookies",
            _,
        )
        | (
            _,
            "/api/status"
            | "/api/tasks"
            | "/api/add"
            | "/api/task/control"
            | "/api/settings"
            | "/api/network/test"
            | "/api/cookies",
        ) => {
            write_json(
                &mut stream,
                405,
                "Method Not Allowed",
                &serde_json::json!({ "ok": false, "error": "Method not allowed" }),
            );
        }
        _ => {
            write_json(
                &mut stream,
                404,
                "Not Found",
                &serde_json::json!({ "ok": false, "error": "Not found" }),
            );
        }
    }
}

pub struct LanDropServer {
    addr: SocketAddr,
    nas_mode: bool,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl LanDropServer {
    pub fn start(
        bind_host: &str,
        port: u16,
        token: String,
        nas_mode: bool,
        on_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> std::io::Result<(Self, Receiver<PendingIpcCall>)> {
        let bind_addr = format!("{}:{}", bind_host, port);
        let listener = TcpListener::bind(&bind_addr)?;
        let addr = listener.local_addr()?;

        let (call_tx, call_rx) = mpsc::channel::<PendingIpcCall>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&shutdown);
        let limiter = Arc::new(Mutex::new(AuthRateLimiter::default()));

        let accept_thread = thread::Builder::new()
            .name("rushdrop-lan-drop".to_string())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            if stop_flag.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = stream.set_nodelay(true);
                            let tok = token.clone();
                            let lim = Arc::clone(&limiter);
                            let tx = call_tx.clone();
                            let wake = on_wake.clone();
                            thread::spawn(move || {
                                handle_connection(
                                    stream,
                                    peer.ip(),
                                    &tok,
                                    nas_mode,
                                    &lim,
                                    &tx,
                                    wake.as_ref(),
                                );
                            });
                        }
                        Err(_) => {
                            if stop_flag.load(Ordering::Acquire) {
                                break;
                            }
                        }
                    }
                }
            })?;

        Ok((
            Self {
                addr,
                nas_mode,
                shutdown,
                accept_thread: Some(accept_thread),
            },
            call_rx,
        ))
    }

    pub fn actual_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn is_nas_mode(&self) -> bool {
        self.nas_mode
    }

    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let wake_ip = if self.addr.ip().is_unspecified() {
                if self.addr.is_ipv6() {
                    std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
                } else {
                    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                }
            } else {
                self.addr.ip()
            };
            let wake_addr = SocketAddr::new(wake_ip, self.addr.port());
            let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(50));
            let _ = handle.join();
        }
    }
}

impl Drop for LanDropServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_http(addr: SocketAddr, req: &str) -> (u16, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let status = resp
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|n| n.parse::<u16>().ok())
            .unwrap_or(0);
        let body = resp.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        (status, body)
    }

    #[test]
    fn lan_peer_filter_allows_private_and_blocks_public_ips() {
        assert!(is_allowed_lan_peer("127.0.0.1".parse().unwrap()));
        assert!(is_allowed_lan_peer("192.168.1.25".parse().unwrap()));
        assert!(is_allowed_lan_peer("10.0.0.8".parse().unwrap()));
        assert!(is_allowed_lan_peer("172.16.5.9".parse().unwrap()));
        assert!(is_allowed_lan_peer("169.254.10.1".parse().unwrap()));
        assert!(is_allowed_lan_peer("100.64.1.2".parse().unwrap()));
        assert!(is_allowed_lan_peer("::1".parse().unwrap()));
        assert!(is_allowed_lan_peer("fd00::1".parse().unwrap()));
        assert!(is_allowed_lan_peer("fe80::1".parse().unwrap()));

        assert!(!is_allowed_lan_peer("8.8.8.8".parse().unwrap()));
        assert!(!is_allowed_lan_peer("1.1.1.1".parse().unwrap()));
        assert!(!is_allowed_lan_peer("2001:4860:4860::8888".parse().unwrap()));
    }

    #[test]
    fn qr_matrix_builds_valid_square() {
        let (w, mods) =
            build_qr_matrix("http://192.168.1.10:18765/?token=abcdef0123456789").unwrap();
        assert!(w >= 21);
        assert_eq!(mods.len(), w * w);
        assert!(mods.iter().any(|&b| b) && mods.iter().any(|&b| !b));
    }

    #[test]
    fn maps_real_ipc_task_list_items_shape() {
        let data = serde_json::json!({
            "items": [{
                "snapshot": {
                    "task_id": "task-42",
                    "display_name": "video.mp4",
                    "state": "running",
                    "bytes_received": "4096",
                    "total_bytes": "8192",
                    "reason": "oops"
                },
                "speed_bps": 1024,
                "category": "视频 (Video)"
            }],
            "total": 1
        });
        let mapped = map_task_list_response(&data);
        assert_eq!(mapped.len(), 1);
        assert_eq!(mapped[0]["task_id"], "task-42");
        assert_eq!(mapped[0]["file_name"], "video.mp4");
        assert_eq!(mapped[0]["speed_bps"], 1024);
        assert_eq!(mapped[0]["last_error"], "oops");
    }

    #[test]
    fn desktop_mode_blocks_nas_settings_and_delete_files_and_rate_limits() {
        let token = generate_lan_drop_token();
        assert_eq!(token.len(), 16);
        let (mut srv, rx) =
            LanDropServer::start("127.0.0.1", 0, token.clone(), false, None).unwrap();
        let addr = srv.actual_addr();

        let core_stop = Arc::new(AtomicBool::new(false));
        let core_stop_t = Arc::clone(&core_stop);
        let core_thread = thread::spawn(move || {
            while !core_stop_t.load(Ordering::Acquire) {
                if let Ok(call) = rx.recv_timeout(Duration::from_millis(50)) {
                    let resp = match call.request.command.as_str() {
                        "daemon.status" => IpcResponse::ok(serde_json::json!({
                            "task_count": 1,
                            "queue_running": true,
                        })),
                        "task.add" => IpcResponse::ok(serde_json::json!({
                            "task_id": "task-lan-1",
                        })),
                        "task.list" => IpcResponse::ok(serde_json::json!({
                            "items": [{
                                "snapshot": {
                                    "task_id": "task-lan-1",
                                    "display_name": "demo.mp4",
                                    "state": "running",
                                    "bytes_received": "1024",
                                    "total_bytes": "2048",
                                },
                                "speed_bps": 512,
                            }],
                            "total": 1,
                        })),
                        _ => IpcResponse::err(4, ErrorCode::PermissionDenied, "blocked"),
                    };
                    let _ = call.reply_tx.send(resp);
                }
            }
        });

        let (st_html, html) = raw_http(
            addr,
            "GET /?token=ignored HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert_eq!(st_html, 200);
        assert!(html.contains("RushDrop 手机投递"));

        let (st_unauth, _) = raw_http(addr, "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert_eq!(st_unauth, 401);

        let (st_settings, _) = raw_http(
            addr,
            &format!(
                "GET /api/settings HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
                token
            ),
        );
        assert_eq!(st_settings, 403);

        let del_body = r#"{"task_id":"task-lan-1","action":"delete_files"}"#;
        let (st_del, _) = raw_http(
            addr,
            &format!(
                "POST /api/task/control HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                token,
                del_body.len(),
                del_body
            ),
        );
        assert_eq!(st_del, 403);

        let body = r#"{"url":"https://example.com/demo.mp4","max_height":1080}"#;
        let (st_add, add_body) = raw_http(
            addr,
            &format!(
                "POST /api/add HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                token,
                body.len(),
                body
            ),
        );
        assert_eq!(st_add, 200, "{}", add_body);
        assert!(add_body.contains("task-lan-1"));

        let (st_list, list_body) = raw_http(
            addr,
            &format!(
                "GET /api/tasks HTTP/1.1\r\nHost: 127.0.0.1\r\nX-RushDrop-Token: {}\r\n\r\n",
                token
            ),
        );
        assert_eq!(st_list, 200);
        assert!(list_body.contains("demo.mp4"), "{}", list_body);

        for _ in 0..MAX_AUTH_FAILS_PER_WINDOW {
            let (st, _) = raw_http(
                addr,
                "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer wrong\r\n\r\n",
            );
            assert_eq!(st, 401);
        }
        let (st_429, _) = raw_http(
            addr,
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer wrong\r\n\r\n",
        );
        assert_eq!(st_429, 429);

        core_stop.store(true, Ordering::Release);
        srv.shutdown();
        let _ = core_thread.join();
    }
}
