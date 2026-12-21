document.addEventListener("DOMContentLoaded", async () => {
  const statusEl = document.getElementById("bridge-status");
  const installEl = document.getElementById("install-cmd");
  const listEl = document.getElementById("candidate-list");
  const toggleEl = document.getElementById("toggle-intercept");
  const msgEl = document.getElementById("action-msg");
  const pageBtn = document.getElementById("btn-download-page");
  const syncCookiesBtn = document.getElementById("btn-sync-cookies");
  const refreshBtn = document.getElementById("btn-refresh");

  let activeTab = null;
  try {
    const tabs = await chrome.tabs.query({ active: true, currentWindow: true });
    activeTab = tabs[0] || null;
  } catch (_) {}

  async function refreshState() {
    chrome.runtime.sendMessage(
      { type: "get_tab_state", tabId: activeTab ? activeTab.id : null },
      (state) => {
        if (!state) return;
        toggleEl.checked = Boolean(state.autoInterceptEnabled);
        if (state.connected) {
          statusEl.textContent = "Native Host 已连接 (com.rushdrop.bridge)";
          statusEl.className = "status-ok";
          installEl.style.display = "none";
        } else {
          statusEl.textContent = `未连接: ${state.lastError || "请注册宿主并启动 RushDrop"}`;
          statusEl.className = "status-err";
          installEl.style.display = "block";
          installEl.textContent = `rushdrop-cli register-host --extension-id ${state.extensionId} --install`;
        }

        const cands = state.candidates || [];
        if (cands.length === 0) {
          listEl.textContent = "当前标签页暂无嗅探到的流媒体资源";
          return;
        }
        listEl.innerHTML = "";
        for (const item of cands) {
          const row = document.createElement("div");
          row.className = "cand-item";
          const left = document.createElement("div");
          left.className = "cand-name";
          left.title = item.url;
          const badge = document.createElement("span");
          badge.className = "badge";
          badge.textContent = String(item.kind || "media").toUpperCase();
          left.appendChild(badge);
          const sizeBytes = Number(item.contentLength || 0);
          const sizeSuffix =
            sizeBytes >= 1024 * 1024
              ? ` (${(sizeBytes / (1024 * 1024)).toFixed(1)} MB)`
              : sizeBytes >= 1024
              ? ` (${Math.round(sizeBytes / 1024)} KB)`
              : "";
          left.appendChild(document.createTextNode(`${String(item.filename || item.url)}${sizeSuffix}`));
          const btn = document.createElement("button");
          btn.className = "btn";
          btn.textContent = "下载";
          btn.addEventListener("click", () => {
            msgEl.textContent = "正在发送到 RushDrop...";
            chrome.runtime.sendMessage(
              {
                type: "send_candidate",
                url: item.url,
                filename: item.filename,
                kind: item.kind,
                pageUrl: activeTab ? activeTab.url : item.url,
                referer: item.referer || (activeTab ? activeTab.url : null)
              },
              (res) => {
                msgEl.textContent = res && res.ok ? "已加入 RushDrop 下载队列" : `发送失败: ${(res && res.error) || "未知错误"}`;
              }
            );
          });
          row.appendChild(left);
          row.appendChild(btn);
          listEl.appendChild(row);
        }
      }
    );
  }

  toggleEl.addEventListener("change", () => {
    chrome.runtime.sendMessage({ type: "toggle_intercept", enabled: toggleEl.checked });
  });

  pageBtn.addEventListener("click", () => {
    if (!activeTab || !activeTab.url) return;
    msgEl.textContent = "正在发送当前页面地址到 RushDrop...";
    chrome.runtime.sendMessage({ type: "send_page_url", pageUrl: activeTab.url }, (res) => {
      msgEl.textContent = res && res.ok ? "已发送页面至 RushDrop 媒体引擎" : `发送失败: ${(res && res.error) || "未知错误"}`;
    });
  });

  if (syncCookiesBtn) {
    syncCookiesBtn.addEventListener("click", () => {
      if (!activeTab || !activeTab.url) {
        msgEl.textContent = "未获取到当前标签页地址";
        msgEl.className = "status-err";
        return;
      }
      let settled = false;
      syncCookiesBtn.disabled = true;
      msgEl.className = "";
      msgEl.textContent = "正在同步当前站点 Cookies 到 RushDrop...";
      const watchdog = setTimeout(() => {
        if (settled) return;
        settled = true;
        syncCookiesBtn.disabled = false;
        msgEl.className = "status-err";
        msgEl.textContent =
          "同步超时（15 秒未响应）：请确认 RushDrop v0.7.5 已启动，并在 chrome://extensions 刷新扩展或重启浏览器后重试";
      }, 15000);
      chrome.runtime.sendMessage(
        { type: "sync_site_cookies", pageUrl: activeTab.url },
        (res) => {
          if (settled) return;
          settled = true;
          clearTimeout(watchdog);
          syncCookiesBtn.disabled = false;
          if (chrome.runtime.lastError || !res || !res.ok) {
            msgEl.className = "status-err";
            msgEl.textContent = `同步失败: ${(chrome.runtime.lastError && chrome.runtime.lastError.message) || (res && res.error) || "未知错误"}`;
          } else {
            msgEl.className = "status-ok";
            const suffix = res.trimmed ? "（已自动精简多余子域）" : "";
            msgEl.textContent = `已同步 ${res.domain} 的 ${res.syncedCount} 条 Cookies${suffix}（本地共 ${res.totalCount} 条），请重试下载`;
          }
        }
      );
    });
  }

  refreshBtn.addEventListener("click", refreshState);
  refreshState();
});
