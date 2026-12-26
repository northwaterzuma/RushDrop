// RushDrop IDM-Style Multi-Video Floating Bars + Quality Dropdown (UI-09):
// Displays a floating download bar on every visible <video> (up to MAX_FLOATING_BARS)
// including side-by-side multi-video grids, Shadow DOM, <bwp-video>, and Weibo poster wraps.
(() => {
  const BAR_CLASS = "rushdrop-idm-floating-bar";
  const MENU_ID = "rushdrop-idm-quality-menu";
  const MAX_FLOATING_BARS = 8;
  const dismissedElements = new WeakSet();
  const barRecords = new Map(); // Element -> { barEl, dlBtn, statusResetTimer, compact, rect }
  const PRESET_OPTIONS = [
    { label: "★ 最高画质 (自动最佳)", maxHeight: null, formatId: null, audioOnly: false },
    { label: "4K 超清 (2160p 上限)", maxHeight: 2160, formatId: null, audioOnly: false },
    { label: "2K 高清 (1440p 上限)", maxHeight: 1440, formatId: null, audioOnly: false },
    { label: "1080p 全高清", maxHeight: 1080, formatId: null, audioOnly: false },
    { label: "720p 高清", maxHeight: 720, formatId: null, audioOnly: false },
    { label: "480p 标清", maxHeight: 480, formatId: null, audioOnly: false },
    { label: "360p 流畅", maxHeight: 360, formatId: null, audioOnly: false },
    { label: "仅音频 (最佳音质)", maxHeight: null, formatId: null, audioOnly: true }
  ];

  let lastPageUrl = location.href;
  let menuEl = null;
  let menuOpen = false;
  let activeBarRecord = null;
  let cachedFormatsUrl = null;
  let cachedFormats = null;
  let probeStatusText = "";
  let probeSeq = 0;
  let triggerMode = "always"; // "always" | "hover"

  function applyTriggerMode(mode) {
    triggerMode = mode === "hover" ? "hover" : "always";
    for (const [targetEl, rec] of barRecords.entries()) {
      if (triggerMode === "always") {
        cancelHoverHide(rec);
        rec.barEl.style.opacity = "1";
        rec.barEl.style.pointerEvents = "auto";
      } else if (!rec.hovering && activeBarRecord !== rec) {
        rec.barEl.style.opacity = "0";
        rec.barEl.style.pointerEvents = "none";
      }
      void targetEl;
    }
    updateFloatingBars();
  }

  try {
    if (chrome && chrome.storage && chrome.storage.local) {
      chrome.storage.local.get({ floatingBarTriggerMode: "always" }, (res) => {
        if (res && res.floatingBarTriggerMode) {
          applyTriggerMode(res.floatingBarTriggerMode);
        }
      });
    }
    if (chrome && chrome.storage && chrome.storage.onChanged) {
      chrome.storage.onChanged.addListener((changes, area) => {
        if (area === "local" && changes.floatingBarTriggerMode) {
          applyTriggerMode(changes.floatingBarTriggerMode.newValue);
        }
      });
    }
  } catch (_) {}

  function cancelHoverHide(rec) {
    if (rec && rec.hoverHideTimer) {
      clearTimeout(rec.hoverHideTimer);
      rec.hoverHideTimer = null;
    }
  }

  function scheduleHoverHide(rec) {
    if (triggerMode !== "hover") return;
    cancelHoverHide(rec);
    rec.hoverHideTimer = setTimeout(() => {
      if (triggerMode !== "hover" || rec.hovering || (menuOpen && activeBarRecord === rec)) {
        return;
      }
      rec.barEl.style.opacity = "0";
      rec.barEl.style.pointerEvents = "none";
    }, 800);
  }

  function revealOnHover(rec) {
    rec.hovering = true;
    cancelHoverHide(rec);
    rec.barEl.style.opacity = "1";
    rec.barEl.style.pointerEvents = "auto";
  }

  function attachHoverListeners(targetEl, rec) {
    if (rec.hoverBound) return;
    rec.hoverBound = true;
    const onEnter = () => revealOnHover(rec);
    const onLeave = () => {
      rec.hovering = false;
      scheduleHoverHide(rec);
    };
    targetEl.addEventListener("mouseenter", onEnter);
    targetEl.addEventListener("mouseleave", onLeave);
    rec.barEl.addEventListener("mouseenter", onEnter);
    rec.barEl.addEventListener("mouseleave", onLeave);
    rec.cleanupHover = () => {
      targetEl.removeEventListener("mouseenter", onEnter);
      targetEl.removeEventListener("mouseleave", onLeave);
      rec.barEl.removeEventListener("mouseenter", onEnter);
      rec.barEl.removeEventListener("mouseleave", onLeave);
    };
  }

  const CANDIDATE_SELECTORS =
    "video, bwp-video, xg-video-container, xg-video, .xgplayer, .wbpv-video-wrap, .wbpv-tech, .wbpv-poster, .video-js, .vue-video-player, .bpx-player-video-area";
  const WEIBO_CONTAINER_SELECTORS =
    '[class*="VideoBox"], [class*="FeedVideo"], [class*="video_box"], [class*="card-video"], [class*="media-video"], [class*="video-player"]';
  const SHADOW_HOST_SELECTORS =
    "bwp-video, xg-video, xg-video-container, shreddit-player, ytd-player, vm-player, media-controller, mux-player, video-player, d-player";

  function isWeiboHost() {
    const h = (location.hostname || "").toLowerCase();
    return h === "weibo.com" || h.endsWith(".weibo.com") || h === "video.weibo.com";
  }
  function isDouyinHost() {
    const h = (location.hostname || "").toLowerCase();
    return (h === "douyin.com" || h.endsWith(".douyin.com")) && h !== "live.douyin.com";
  }
  const weiboHost = isWeiboHost();

  const trackedCandidates = new Set();
  const visibleCandidates = new Set();
  const videoPlayMeta = new WeakMap(); // Element -> { playStartedAt }
  let lastPlayedVideoEl = null;
  let rafPending = false;
  let viewportListenersBound = false;

  const intersectionObs =
    typeof IntersectionObserver === "function"
      ? new IntersectionObserver(
          (entries) => {
            let changed = false;
            for (const entry of entries) {
              if (entry.isIntersecting && entry.intersectionRatio > 0) {
                if (!visibleCandidates.has(entry.target)) {
                  visibleCandidates.add(entry.target);
                  changed = true;
                }
              } else if (visibleCandidates.delete(entry.target)) {
                removeBarRecord(entry.target);
                changed = true;
              }
            }
            syncViewportListenerBinding();
            if (changed) {
              scheduleLayoutSync();
            }
          },
          { root: null, rootMargin: "32px", threshold: [0, 0.1] }
        )
      : null;

  const resizeObs =
    typeof ResizeObserver === "function"
      ? new ResizeObserver(() => {
          if (visibleCandidates.size > 0) {
            scheduleLayoutSync();
          }
        })
      : null;

  function scheduleLayoutSync() {
    if (rafPending || document.hidden) return;
    rafPending = true;
    requestAnimationFrame(() => {
      rafPending = false;
      updateFloatingBars();
    });
  }

  function syncViewportListenerBinding() {
    const shouldBind = visibleCandidates.size > 0 && !document.hidden;
    if (shouldBind && !viewportListenersBound) {
      viewportListenersBound = true;
      window.addEventListener("scroll", scheduleLayoutSync, { passive: true });
      window.addEventListener("resize", scheduleLayoutSync, { passive: true });
    } else if (!shouldBind && viewportListenersBound) {
      viewportListenersBound = false;
      window.removeEventListener("scroll", scheduleLayoutSync);
      window.removeEventListener("resize", scheduleLayoutSync);
    }
  }

  function defaultButtonLabel(compact) {
    return compact ? "↓ RushDrop ▾" : "↓ 用 RushDrop 下载 ▾";
  }

  function triggerDownload(record, meta, qualityOpt) {
    closeMenu();
    const btn = record && record.dlBtn;
    if (!btn) return;
    if (record.statusResetTimer) {
      clearTimeout(record.statusResetTimer);
      record.statusResetTimer = null;
    }
    btn.textContent = record.compact ? "唤起中..." : "正在唤起 RushDrop...";
    btn.title = "";
    btn.style.background = "#1b6ac9";
    chrome.runtime.sendMessage(
      {
        type: "rushdrop.download_video",
        srcUrl: meta ? meta.srcUrl : null,
        videoPageUrl: meta ? meta.videoPageUrl : null,
        postPageUrl: meta ? meta.postPageUrl : null,
        pageUrl: location.href,
        title: document.title || "",
        multiVideoPage: Boolean(meta && meta.multiVideoPage),
        clickedVideoIsPlaying: Boolean(meta && meta.clickedVideoIsPlaying),
        anotherVideoIsPlaying: Boolean(meta && meta.anotherVideoIsPlaying),
        videoPlayStartedAt: (meta && meta.videoPlayStartedAt) || null,
        promptDialog: true,
        maxHeight: qualityOpt ? qualityOpt.maxHeight : null,
        formatId: qualityOpt ? qualityOpt.formatId : null,
        audioOnly: Boolean(qualityOpt && qualityOpt.audioOnly),
        qualityLabel: qualityOpt ? qualityOpt.label : null
      },
      (res) => {
        if (chrome.runtime.lastError || !res || !res.ok) {
          const reason =
            (chrome.runtime.lastError && chrome.runtime.lastError.message) ||
            (res && res.error) ||
            "请先在 RushDrop 注册扩展 ID";
          if (res && res.userHint) {
            btn.textContent = res.userHint;
            btn.title = reason;
            btn.style.background = "#b7791f";
          } else if (
            /native messaging host|disconnected|unreachable|forbidden|not found|exited/i.test(
              reason
            )
          ) {
            btn.textContent = record.compact ? "未注册插件" : "请先在 RushDrop 注册插件";
            btn.title = reason;
            btn.style.background = "#c53030";
          } else {
            btn.textContent = `失败: ${String(reason).slice(0, record.compact ? 10 : 22)}`;
            btn.title = reason;
            btn.style.background = "#c53030";
          }
        } else if (res.prompted) {
          btn.textContent = record.compact ? "已弹出 ✓" : "已弹出下载框 ✓";
          btn.style.background = "#1e7e34";
        } else {
          btn.textContent = record.compact ? "已加入队列 ✓" : "已加入下载队列 ✓";
          btn.style.background = "#1e7e34";
        }
        record.statusResetTimer = setTimeout(() => {
          btn.textContent = defaultButtonLabel(record.compact);
          btn.style.background = "#1b6ac9";
        }, 2400);
      }
    );
  }

  function ensureMenu() {
    if (menuEl && document.documentElement && document.documentElement.contains(menuEl)) {
      return menuEl;
    }
    menuEl = document.createElement("div");
    menuEl.id = MENU_ID;
    Object.assign(menuEl.style, {
      position: "fixed",
      zIndex: "2147483647",
      display: "none",
      flexDirection: "column",
      minWidth: "240px",
      maxWidth: "320px",
      maxHeight: "340px",
      overflowY: "auto",
      padding: "4px",
      background: "#ffffff",
      border: "1px solid #0f4c96",
      borderRadius: "6px",
      boxShadow: "0 6px 22px rgba(0, 0, 0, 0.28)",
      fontFamily: "system-ui, -apple-system, 'Segoe UI', sans-serif",
      fontSize: "12px",
      color: "#1a202c",
      pointerEvents: "auto"
    });
    const stopHostPropagation = (ev) => {
      ev.stopPropagation();
    };
    menuEl.addEventListener("pointerdown", stopHostPropagation);
    menuEl.addEventListener("mousedown", stopHostPropagation);
    (document.documentElement || document.body).appendChild(menuEl);
    return menuEl;
  }

  function closeMenu() {
    menuOpen = false;
    activeBarRecord = null;
    if (menuEl) {
      menuEl.style.display = "none";
    }
  }

  function renderMenuItems(record, meta) {
    const menu = ensureMenu();
    while (menu.firstChild) {
      menu.removeChild(menu.firstChild);
    }

    const header = document.createElement("div");
    header.textContent = probeStatusText || "选择下载分辨率";
    Object.assign(header.style, {
      padding: "5px 8px",
      fontSize: "11px",
      color: "#4a5568",
      borderBottom: "1px solid #e2e8f0",
      marginBottom: "3px"
    });
    menu.appendChild(header);

    const bestItem = createMenuButton(PRESET_OPTIONS[0], () =>
      triggerDownload(record, meta, PRESET_OPTIONS[0])
    );
    menu.appendChild(bestItem);

    const sep = document.createElement("div");
    Object.assign(sep.style, { height: "1px", background: "#edf2f7", margin: "3px 0" });
    menu.appendChild(sep);

    const targetPage = meta.cacheKey || null;
    const list =
      targetPage &&
      cachedFormatsUrl === targetPage &&
      Array.isArray(cachedFormats) &&
      cachedFormats.length > 0
        ? cachedFormats.map((f) => ({
            label: f.label,
            maxHeight: f.height || null,
            formatId: f.format_id || null,
            audioOnly: Boolean(f.is_audio_only)
          }))
        : PRESET_OPTIONS.slice(1);

    for (const opt of list) {
      menu.appendChild(createMenuButton(opt, () => triggerDownload(record, meta, opt)));
    }
  }

  function createMenuButton(opt, onClick) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = opt.label;
    Object.assign(btn.style, {
      display: "block",
      width: "100%",
      textAlign: "left",
      padding: "6px 9px",
      background: "transparent",
      color: "#1a202c",
      border: "none",
      borderRadius: "4px",
      fontSize: "12px",
      fontWeight: opt.maxHeight === null && !opt.audioOnly ? "600" : "500",
      cursor: "pointer",
      whiteSpace: "nowrap",
      overflow: "hidden",
      textOverflow: "ellipsis"
    });
    btn.addEventListener("mouseenter", () => {
      btn.style.background = "#ebf4ff";
      btn.style.color = "#0f4c96";
    });
    btn.addEventListener("mouseleave", () => {
      btn.style.background = "transparent";
      btn.style.color = "#1a202c";
    });
    btn.addEventListener("click", (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      onClick();
    });
    return btn;
  }

  function positionMenu() {
    if (!activeBarRecord || !activeBarRecord.barEl || !menuEl || !menuOpen) return;
    if (!document.documentElement || !document.documentElement.contains(activeBarRecord.barEl)) {
      closeMenu();
      return;
    }
    const barRect = activeBarRecord.barEl.getBoundingClientRect();
    const vw = window.innerWidth || document.documentElement.clientWidth || 1280;
    const vh = window.innerHeight || document.documentElement.clientHeight || 720;
    const menuW = Math.min(300, Math.max(240, menuEl.offsetWidth || 250));
    const left = Math.max(8, Math.min(barRect.left, vw - menuW - 8));
    const spaceBelow = vh - barRect.bottom - 12;
    if (spaceBelow >= 200 || spaceBelow >= barRect.top) {
      menuEl.style.top = `${Math.round(barRect.bottom + 4)}px`;
    } else {
      const estH = Math.min(320, menuEl.offsetHeight || 260);
      menuEl.style.top = `${Math.max(8, Math.round(barRect.top - estH - 4))}px`;
    }
    menuEl.style.left = `${Math.round(left)}px`;
  }

  function openMenuWithProbe(record, meta) {
    // On multi-video pages without an exclusive link or non-blob URL, never share format cache under `location.href`.
    const targetPage = meta.cacheKey || null;
    activeBarRecord = record;
    menuOpen = true;
    const hasFreshFormats =
      Boolean(targetPage) &&
      cachedFormatsUrl === targetPage &&
      Array.isArray(cachedFormats) &&
      cachedFormats.length > 0;
    probeStatusText = hasFreshFormats
      ? `已获取 ${cachedFormats.length} 档真实清晰度（点击即可下载）`
      : "正在探测可用分辨率（下方预设可直接点选）...";

    const menu = ensureMenu();
    renderMenuItems(record, meta);
    menu.style.display = "flex";
    positionMenu();

    if (hasFreshFormats) return;
    const mySeq = ++probeSeq;
    chrome.runtime.sendMessage(
      {
        type: "rushdrop.probe_formats",
        pageUrl: location.href,
        videoPageUrl: meta.videoPageUrl || null,
        srcUrl: meta.srcUrl && !meta.srcUrl.startsWith("blob:") ? meta.srcUrl : null,
        multiVideoPage: Boolean(meta.multiVideoPage),
        clickedVideoIsPlaying: Boolean(meta.clickedVideoIsPlaying),
        anotherVideoIsPlaying: Boolean(meta.anotherVideoIsPlaying),
        videoPlayStartedAt: meta.videoPlayStartedAt || null
      },
      (res) => {
        if (chrome.runtime.lastError) {
          if (mySeq === probeSeq && menuOpen && activeBarRecord === record) {
            probeStatusText = "预设分辨率（未连接或站点受限）";
            renderMenuItems(record, meta);
            positionMenu();
          }
          return;
        }
        if (mySeq !== probeSeq) return;
        if (res && res.ok && Array.isArray(res.formats) && res.formats.length > 0) {
          if (targetPage) {
            cachedFormatsUrl = targetPage;
            cachedFormats = res.formats;
          }
          probeStatusText = `已获取 ${res.formats.length} 档真实清晰度`;
        } else {
          probeStatusText = res && res.error
            ? `预设分辨率（探测提示: ${String(res.error).slice(0, 28)}）`
            : "选择预设分辨率";
        }
        if (menuOpen && activeBarRecord === record) {
          renderMenuItems(record, meta);
          positionMenu();
        }
      }
    );
  }

  function removeBarRecord(targetEl) {
    const rec = barRecords.get(targetEl);
    if (!rec) return;
    if (activeBarRecord === rec) {
      closeMenu();
    }
    cancelHoverHide(rec);
    if (typeof rec.cleanupHover === "function") {
      rec.cleanupHover();
    }
    if (rec.statusResetTimer) {
      clearTimeout(rec.statusResetTimer);
      rec.statusResetTimer = null;
    }
    if (rec.barEl && rec.barEl.parentNode) {
      rec.barEl.parentNode.removeChild(rec.barEl);
    }
    barRecords.delete(targetEl);
  }

  function clearAllBars() {
    for (const el of Array.from(barRecords.keys())) {
      removeBarRecord(el);
    }
    closeMenu();
  }

  function getOrCreateBarRecord(targetEl, compact) {
    let rec = barRecords.get(targetEl);
    if (rec && rec.barEl && document.documentElement && document.documentElement.contains(rec.barEl)) {
      if (rec.compact !== compact) {
        rec.compact = compact;
        rec.dlBtn.textContent = defaultButtonLabel(compact);
        rec.dlBtn.style.padding = compact ? "3px 7px" : "4px 9px";
        rec.dlBtn.style.fontSize = compact ? "11px" : "12px";
      }
      return rec;
    }
    const barEl = document.createElement("div");
    barEl.className = BAR_CLASS;
    Object.assign(barEl.style, {
      position: "fixed",
      zIndex: "2147483647",
      display: "none",
      alignItems: "center",
      gap: "2px",
      padding: "2px",
      background: "rgba(255, 255, 255, 0.96)",
      border: "1px solid #0f4c96",
      borderRadius: "4px",
      boxShadow: "0 2px 10px rgba(0, 0, 0, 0.28)",
      fontFamily: "system-ui, -apple-system, 'Segoe UI', sans-serif",
      pointerEvents: triggerMode === "hover" ? "none" : "auto",
      opacity: triggerMode === "hover" ? "0" : "1",
      transition: "opacity 160ms ease",
      userSelect: "none"
    });

    const dlBtn = document.createElement("button");
    dlBtn.type = "button";
    dlBtn.textContent = defaultButtonLabel(compact);
    Object.assign(dlBtn.style, {
      padding: compact ? "3px 7px" : "4px 9px",
      background: "#1b6ac9",
      color: "#ffffff",
      border: "none",
      borderRadius: "3px",
      fontSize: compact ? "11px" : "12px",
      fontWeight: "600",
      lineHeight: "16px",
      cursor: "pointer",
      whiteSpace: "nowrap"
    });

    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.textContent = "×";
    closeBtn.title = "隐藏此视频的浮动条";
    Object.assign(closeBtn.style, {
      padding: "2px 5px",
      background: "transparent",
      color: "#4a5568",
      border: "none",
      borderRadius: "3px",
      fontSize: "13px",
      fontWeight: "700",
      lineHeight: "16px",
      cursor: "pointer"
    });

    rec = {
      barEl,
      dlBtn,
      statusResetTimer: null,
      hoverHideTimer: null,
      hovering: false,
      hoverBound: false,
      cleanupHover: null,
      compact,
      rect: null
    };
    attachHoverListeners(targetEl, rec);

    const stopHostPropagation = (ev) => {
      ev.stopPropagation();
    };
    closeBtn.addEventListener("pointerdown", stopHostPropagation);
    closeBtn.addEventListener("mousedown", stopHostPropagation);
    closeBtn.addEventListener("click", (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      dismissedElements.add(targetEl);
      removeBarRecord(targetEl);
    });

    dlBtn.addEventListener("pointerdown", stopHostPropagation);
    dlBtn.addEventListener("mousedown", stopHostPropagation);
    dlBtn.addEventListener("click", (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      if (menuOpen && activeBarRecord === rec) {
        closeMenu();
        return;
      }
      const meta = extractVideoMetadata(targetEl);
      openMenuWithProbe(rec, meta);
    });

    barEl.appendChild(dlBtn);
    barEl.appendChild(closeBtn);
    (document.documentElement || document.body).appendChild(barEl);
    barRecords.set(targetEl, rec);
    return rec;
  }

  function registerCandidateElement(el) {
    if (!el || el.nodeType !== 1 || trackedCandidates.has(el) || dismissedElements.has(el)) {
      return;
    }
    trackedCandidates.add(el);
    if (intersectionObs) {
      intersectionObs.observe(el);
    } else {
      visibleCandidates.add(el);
    }
    if (resizeObs) {
      resizeObs.observe(el);
    }
    scheduleLayoutSync();
  }

  function scanAddedSubtree(root, depth) {
    if (!root || depth > 5) return;
    if (root.nodeType === 1) {
      if (root.matches && root.matches(CANDIDATE_SELECTORS)) {
        registerCandidateElement(root);
      } else if (
        weiboHost &&
        root.matches &&
        root.matches(WEIBO_CONTAINER_SELECTORS) &&
        root.querySelector &&
        root.querySelector('video, img, canvas, svg, [class*="play"]')
      ) {
        registerCandidateElement(root);
      }
      if (root.shadowRoot) {
        scanAddedSubtree(root.shadowRoot, depth + 1);
      }
    }
    if (!root.querySelectorAll) return;
    const direct = root.querySelectorAll(CANDIDATE_SELECTORS);
    for (const el of direct) {
      registerCandidateElement(el);
      if (el.shadowRoot) {
        scanAddedSubtree(el.shadowRoot, depth + 1);
      }
    }
    if (weiboHost) {
      const wbDirect = root.querySelectorAll(WEIBO_CONTAINER_SELECTORS);
      for (const el of wbDirect) {
        if (el.querySelector && el.querySelector('video, img, canvas, svg, [class*="play"]')) {
          registerCandidateElement(el);
        }
      }
    }
    // Only inspect custom elements (hyphenated tags) or known player hosts for open shadowRoots,
    // never `querySelectorAll("*")` across 10,000+ standard text/layout elements.
    const shadowHosts = root.querySelectorAll(SHADOW_HOST_SELECTORS);
    for (const host of shadowHosts) {
      if (host.shadowRoot) {
        scanAddedSubtree(host.shadowRoot, depth + 1);
      }
    }
  }

  function isElementHidden(el) {
    const cs = window.getComputedStyle(el);
    return cs.display === "none" || cs.visibility === "hidden" || Number(cs.opacity) === 0;
  }

  function canonicalizeDouyinVideoUrl(href) {
    if (!href) return href;
    try {
      const parsed = new URL(href);
      const h = (parsed.hostname || "").toLowerCase();
      const p = (parsed.pathname || "").toLowerCase();
      if ((h === "douyin.com" || h.endsWith(".douyin.com")) && h !== "live.douyin.com") {
        if (!p.startsWith("/video/") && !p.startsWith("/note/")) {
          const modalId = (parsed.searchParams.get("modal_id") || "").trim();
          if (/^\d{10,}$/.test(modalId)) {
            return `https://www.douyin.com/video/${modalId}`;
          }
        }
      }
    } catch (_) {}
    return href;
  }

  function isKnownVideoLink(href) {
    if (!href) return false;
    return (
      href.includes("/tv/show/") ||
      href.includes("video.weibo.com") ||
      href.includes("/video/BV") ||
      /\/video\/\d+/i.test(href) ||
      /\/note\/\d+/i.test(href) ||
      /(?:^|[?&])modal_id=\d{10,}(?:&|$)/i.test(href) ||
      href.includes("/watch?v=") ||
      href.includes("/watch/?v=") ||
      href.includes("/shorts/") ||
      href.includes("/videos/") ||
      /\/reel\/[^/]+/i.test(href) ||
      href.includes("/share/v/") ||
      href.includes("/share/r/") ||
      href.includes("/posts/") ||
      href.includes("story_fbid=") ||
      href.includes("fb.watch/") ||
      /\/status\/\d+/i.test(href) ||
      /instagram\.com\/(?:p|reel|tv)\//i.test(href)
    );
  }

  function isWeiboPostLink(href) {
    return /^https?:\/\/(?:www\.)?weibo\.com\/(?:\d+\/[A-Za-z0-9]{6,}|detail\/\d+)/i.test(href || "");
  }

  function isDirectHttpVideoUrl(url) {
    return Boolean(
      url &&
      typeof url === "string" &&
      (url.startsWith("http://") || url.startsWith("https://"))
    );
  }

  function countDistinctMediaElements(container) {
    if (!container || !container.querySelectorAll) return 0;
    const raw = Array.from(container.querySelectorAll(CANDIDATE_SELECTORS));
    const unique = new Set();
    for (const el of raw) {
      if (el.tagName === "VIDEO") {
        unique.add(el);
      } else if (el.querySelector && el.querySelector("video")) {
        // Count the inner <video> once instead of double-counting wrapper + video.
        continue;
      } else {
        unique.add(el);
      }
    }
    const filtered = [];
    for (const el of unique) {
      let containedByOther = false;
      for (const other of unique) {
        if (other !== el && other.contains && other.contains(el)) {
          containedByOther = true;
          break;
        }
      }
      if (!containedByOther) filtered.push(el);
    }
    return filtered.length;
  }

  function pickClosestAnchorForRect(targetRect, anchors, siblingRects) {
    if (!targetRect || !Array.isArray(anchors) || anchors.length === 0) return null;
    const cx = targetRect.left + targetRect.width / 2;
    const cy = targetRect.top + targetRect.height / 2;
    let bestAnchor = null;
    let bestScore = Infinity;

    for (const a of anchors) {
      if (!a || !a.getBoundingClientRect) continue;
      const ar = a.getBoundingClientRect();
      if (ar.width === 0 && ar.height === 0) continue;
      const acx = ar.left + ar.width / 2;
      const acy = ar.top + ar.height / 2;

      const overlaps =
        ar.left < targetRect.right &&
        ar.right > targetRect.left &&
        ar.top < targetRect.bottom &&
        ar.bottom > targetRect.top;
      const horizontalOverlap =
        Math.min(ar.right, targetRect.right) - Math.max(ar.left, targetRect.left);
      const alignedColumn =
        horizontalOverlap > 0 || Math.abs(acx - cx) <= Math.max(targetRect.width * 0.65, 60);
      if (!overlaps && !alignedColumn) {
        continue;
      }

      const distToTarget = Math.hypot(acx - cx, acy - cy);
      // Ensure this anchor isn't strictly closer to a sibling video in the same row/column.
      let closerToSibling = false;
      for (const sr of siblingRects) {
        const scx = sr.left + sr.width / 2;
        const scy = sr.top + sr.height / 2;
        const distToSibling = Math.hypot(acx - scx, acy - scy);
        if (distToSibling + 12 < distToTarget) {
          closerToSibling = true;
          break;
        }
      }
      if (closerToSibling) continue;

      const verticalPenalty = ar.top >= targetRect.bottom - 8 ? ar.top - targetRect.bottom : Math.abs(acy - cy) + 80;
      const score = overlaps ? distToTarget * 0.5 : distToTarget + verticalPenalty * 0.25;
      if (score < bestScore) {
        bestScore = score;
        bestAnchor = a;
      }
    }
    return bestAnchor;
  }

  function extractVideoMetadata(targetEl) {
    let srcUrl = null;
    let videoPageUrl = null;
    let postPageUrl = null;
    let clickedVideoIsPlaying = false;
    let anotherVideoIsPlaying = false;
    let videoPlayStartedAt = null;
    const allVideos =
      typeof document !== "undefined" && document.querySelectorAll
        ? Array.from(document.querySelectorAll("video, bwp-video"))
        : [];
    const multiVideoPage = allVideos.length > 1;

    if (targetEl) {
      const videoEl =
        targetEl.tagName === "VIDEO"
          ? targetEl
          : (targetEl.querySelector && targetEl.querySelector("video")) || null;
      if (videoEl) {
        const rawSources = [videoEl.currentSrc, videoEl.src];
        if (videoEl.querySelectorAll) {
          for (const s of videoEl.querySelectorAll("source[src]")) {
            if (s && s.src) rawSources.push(s.src);
          }
        }
        const directSource = rawSources.find((u) => {
          if (!isDirectHttpVideoUrl(u)) return false;
          try {
            const p = new URL(u);
            const h = (p.hostname || "").toLowerCase();
            if (h === "googlevideo.com" || h.endsWith(".googlevideo.com")) return false;
            if (/\/media-(?:video|audio)-[a-z0-9_-]+(?:$|[/?])/i.test(p.pathname || "")) return false;
            return true;
          } catch (_) {
            return false;
          }
        });
        srcUrl = directSource || videoEl.currentSrc || videoEl.src || null;
        clickedVideoIsPlaying = Boolean(
          !videoEl.paused && !videoEl.ended && Number(videoEl.currentTime || 0) > 0
        );
        const meta = videoPlayMeta.get(videoEl) || videoPlayMeta.get(targetEl) || null;
        videoPlayStartedAt = meta ? meta.playStartedAt : null;
      } else {
        const meta = videoPlayMeta.get(targetEl) || null;
        videoPlayStartedAt = meta ? meta.playStartedAt : null;
      }

      for (const other of allVideos) {
        if (other === targetEl || other === videoEl) continue;
        if (other.tagName === "VIDEO" && !other.paused && !other.ended && Number(other.currentTime || 0) > 0) {
          anotherVideoIsPlaying = true;
          break;
        }
        if (lastPlayedVideoEl && lastPlayedVideoEl === other) {
          anotherVideoIsPlaying = true;
        }
      }

      // 1. Direct wrapping video anchor takes highest priority.
      const directAnchor = targetEl.closest && targetEl.closest("a[href]");
      if (directAnchor && directAnchor.href) {
        if (isKnownVideoLink(directAnchor.href)) {
          videoPageUrl = canonicalizeDouyinVideoUrl(directAnchor.href);
        } else if (isWeiboPostLink(directAnchor.href)) {
          postPageUrl = directAnchor.href;
        }
      }

      // 2. Single-Video Exclusive Scope Invariant:
      // Walk up ancestors strictly stopping BEFORE any container holding >1 distinct video/player.
      let sharedMultiContainer = null;
      if (!videoPageUrl) {
        let cur = targetEl.parentElement;
        let steps = 0;
        const body = typeof document !== "undefined" ? document.body : null;
        while (cur && cur !== body && cur.tagName !== "HTML" && steps < 10) {
          const mediaCount = countDistinctMediaElements(cur);
          if (mediaCount > 1) {
            sharedMultiContainer = cur;
            break;
          }
          if (isDouyinHost() && typeof cur.getAttribute === "function") {
            const dyId = (cur.getAttribute("data-e2e-vid") || cur.getAttribute("data-aweme-id") || "").trim();
            if (/^\d{10,}$/.test(dyId)) {
              videoPageUrl = `https://www.douyin.com/video/${dyId}`;
              break;
            }
          }
          if (cur.querySelectorAll) {
            const anchors = cur.querySelectorAll("a[href]");
            for (const a of anchors) {
              const href = a.href || "";
              if (isKnownVideoLink(href)) {
                videoPageUrl = canonicalizeDouyinVideoUrl(href);
                break;
              }
              if (!postPageUrl && isWeiboPostLink(href)) {
                postPageUrl = href;
              }
            }
          }
          if (videoPageUrl) break;
          cur = cur.parentElement;
          steps += 1;
        }
      }

      // 3. Flat DOM fallback (multiple sibling videos directly under one container with no per-video wrapper):
      // Match strictly by geometric proximity so a side-by-side grid never steals video #1's link.
      if (!videoPageUrl && sharedMultiContainer && targetEl.getBoundingClientRect && sharedMultiContainer.querySelectorAll) {
        const targetRect = targetEl.getBoundingClientRect();
        const siblingRects = Array.from(sharedMultiContainer.querySelectorAll("video, bwp-video"))
          .filter((el) => el !== targetEl && el !== videoEl && el.getBoundingClientRect)
          .map((el) => el.getBoundingClientRect());
        const videoAnchors = Array.from(sharedMultiContainer.querySelectorAll("a[href]")).filter((a) =>
          isKnownVideoLink(a.href)
        );
        const nearestVideo = pickClosestAnchorForRect(targetRect, videoAnchors, siblingRects);
        if (nearestVideo && nearestVideo.href) {
          videoPageUrl = canonicalizeDouyinVideoUrl(nearestVideo.href);
        } else if (!postPageUrl) {
          const postAnchors = Array.from(sharedMultiContainer.querySelectorAll("a[href]")).filter((a) =>
            isWeiboPostLink(a.href)
          );
          const nearestPost = pickClosestAnchorForRect(targetRect, postAnchors, siblingRects);
          if (nearestPost && nearestPost.href) {
            postPageUrl = nearestPost.href;
          }
        }
      }
    }

    const cacheKey =
      videoPageUrl ||
      (isDirectHttpVideoUrl(srcUrl) ? srcUrl : null) ||
      (!multiVideoPage ? location.href : null);

    return {
      srcUrl,
      videoPageUrl,
      postPageUrl,
      multiVideoPage,
      clickedVideoIsPlaying,
      anotherVideoIsPlaying,
      videoPlayStartedAt,
      cacheKey
    };
  }

  function isValidCandidateRect(v, vw, vh) {
    if (!v || !v.getBoundingClientRect) return null;
    const rect = v.getBoundingClientRect();
    if (rect.width < 120 || rect.height < 90) return null;
    if (rect.bottom <= 20 || rect.right <= 20 || rect.top >= vh - 20 || rect.left >= vw - 20) {
      return null;
    }
    if (
      isWeiboHost() &&
      v.tagName !== "VIDEO" &&
      v.tagName !== "BWP-VIDEO" &&
      rect.width > vw * 0.95 &&
      rect.height > vh * 0.92
    ) {
      return null;
    }
    if (isElementHidden(v)) return null;
    return rect;
  }

  function resolvePreferredMediaElement(el, vw, vh) {
    if (!el) return null;
    if (el.tagName !== "VIDEO" && el.querySelector) {
      const innerVideo = el.querySelector("video");
      if (innerVideo && isValidCandidateRect(innerVideo, vw, vh)) {
        return innerVideo;
      }
    }
    return el;
  }

  function rectsOverlap(a, b) {
    return a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top;
  }

  function findVisibleVideos() {
    const vw = window.innerWidth || document.documentElement.clientWidth || 0;
    const vh = window.innerHeight || document.documentElement.clientHeight || 0;

    const unique = new Set();
    for (const raw of Array.from(visibleCandidates)) {
      if (!raw.isConnected) {
        visibleCandidates.delete(raw);
        trackedCandidates.delete(raw);
        if (intersectionObs) intersectionObs.unobserve(raw);
        if (resizeObs) resizeObs.unobserve(raw);
        removeBarRecord(raw);
        continue;
      }
      if (!isValidCandidateRect(raw, vw, vh)) continue;
      const preferred = resolvePreferredMediaElement(raw, vw, vh);
      if (!preferred || dismissedElements.has(preferred)) continue;
      if (!isValidCandidateRect(preferred, vw, vh)) continue;
      unique.add(preferred);
    }
    syncViewportListenerBinding();

    const deduped = Array.from(unique).filter((el) => {
      for (const other of unique) {
        if (other !== el && el.contains && el.contains(other)) {
          return false;
        }
      }
      return true;
    });

    deduped.sort((a, b) => {
      const ra = a.getBoundingClientRect();
      const rb = b.getBoundingClientRect();
      const rowDiff = Math.round(ra.top / 40) - Math.round(rb.top / 40);
      if (rowDiff !== 0) return rowDiff;
      return ra.left - rb.left;
    });

    return deduped.slice(0, MAX_FLOATING_BARS);
  }

  function updateFloatingBars() {
    if (location.href !== lastPageUrl) {
      lastPageUrl = location.href;
      cachedFormatsUrl = null;
      cachedFormats = null;
      clearAllBars();
      if (document.documentElement) {
        scanAddedSubtree(document.documentElement, 0);
      }
      for (const el of Array.from(trackedCandidates)) {
        if (el && el.isConnected && !dismissedElements.has(el)) {
          visibleCandidates.add(el);
        }
      }
    }
    if (!document.documentElement) return;
    if (document.fullscreenElement) {
      clearAllBars();
      return;
    }

    const videos = findVisibleVideos();
    const activeSet = new Set();
    const placedRects = [];
    const vw = window.innerWidth || document.documentElement.clientWidth || 1280;
    const vh = window.innerHeight || document.documentElement.clientHeight || 720;

    for (const video of videos) {
      const rect = video.getBoundingClientRect();
      const compact = rect.width < 320;
      const barWidth = compact ? 136 : 188;
      const barHeight = 28;
      const minTop =
        isDouyinHost() && rect.top < 64 && rect.bottom > 120
          ? 68
          : isWeiboHost() && rect.top < 64 && rect.bottom > 116
          ? 64
          : 8;
      const rightInset = isDouyinHost() && rect.width > vw * 0.65 ? 72 : 8;
      // 避开播放器底部 56px 原生控制栏热区，绝不遮挡进度条与全屏按钮。
      const bottomSafeLimit =
        rect.height >= 120
          ? Math.min(vh - barHeight - 8, rect.bottom - 56 - barHeight)
          : vh - barHeight - 8;
      const maxTop = Math.max(minTop, bottomSafeLimit);
      const top = Math.max(minTop, Math.min(rect.top + 8, maxTop));
      const left = Math.max(8, Math.min(rect.right - barWidth - rightInset, vw - barWidth - rightInset));
      const candidateBox = { left, top, right: left + barWidth, bottom: top + barHeight };
      if (placedRects.some((r) => rectsOverlap(r, candidateBox))) {
        continue;
      }
      placedRects.push(candidateBox);
      activeSet.add(video);

      const rec = getOrCreateBarRecord(video, compact);
      rec.barEl.style.top = `${Math.round(top)}px`;
      rec.barEl.style.left = `${Math.round(left)}px`;
      rec.barEl.style.display = "inline-flex";
      if (triggerMode === "always" || rec.hovering || (menuOpen && activeBarRecord === rec)) {
        rec.barEl.style.opacity = "1";
        rec.barEl.style.pointerEvents = "auto";
      } else {
        rec.barEl.style.opacity = "0";
        rec.barEl.style.pointerEvents = "none";
      }
      rec.rect = candidateBox;
    }

    for (const el of Array.from(barRecords.keys())) {
      if (!activeSet.has(el) || !document.documentElement.contains(el)) {
        removeBarRecord(el);
      }
    }

    if (menuOpen) {
      positionMenu();
    }
  }

  function onCapturedMediaEvent(ev) {
    const path = typeof ev.composedPath === "function" ? ev.composedPath() : [ev.target];
    for (const node of path) {
      if (node && node.nodeType === 1 && (node.tagName === "VIDEO" || node.tagName === "BWP-VIDEO")) {
        if (ev.type === "play" || ev.type === "playing") {
          videoPlayMeta.set(node, { playStartedAt: Date.now() });
          lastPlayedVideoEl = node;
        }
        registerCandidateElement(node);
        visibleCandidates.add(node);
        syncViewportListenerBinding();
        break;
      }
    }
    scheduleLayoutSync();
    // Re-sync after short CSS opacity/layout fade-in transitions (e.g. Douyin xgplayer modal/feed).
    setTimeout(scheduleLayoutSync, 350);
  }

  document.addEventListener("play", onCapturedMediaEvent, true);
  document.addEventListener("playing", onCapturedMediaEvent, true);
  document.addEventListener("loadedmetadata", onCapturedMediaEvent, true);
  document.addEventListener("loadeddata", onCapturedMediaEvent, true);
  document.addEventListener("canplay", onCapturedMediaEvent, true);
  // Capture scroll events from inner scroll containers (e.g. Douyin feed/modal containers).
  document.addEventListener("scroll", scheduleLayoutSync, { passive: true, capture: true });
  window.addEventListener("popstate", scheduleLayoutSync);
  window.addEventListener("hashchange", scheduleLayoutSync);
  document.addEventListener(
    "click",
    (ev) => {
      if (!menuOpen) return;
      if (menuEl && menuEl.contains(ev.target)) return;
      if (activeBarRecord && activeBarRecord.barEl && activeBarRecord.barEl.contains(ev.target)) {
        return;
      }
      closeMenu();
    },
    true
  );
  document.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape" && menuOpen) {
      closeMenu();
    }
  });

  if (document.documentElement) {
    scanAddedSubtree(document.documentElement, 0);
  }
  const obs = new MutationObserver((mutations) => {
    if (location.href !== lastPageUrl) {
      scheduleLayoutSync();
    }
    for (const m of mutations) {
      if (!m.addedNodes || m.addedNodes.length === 0) continue;
      for (const node of m.addedNodes) {
        if (node.nodeType === 1) {
          scanAddedSubtree(node, 0);
        }
      }
    }
  });
  if (document.documentElement) {
    obs.observe(document.documentElement, { childList: true, subtree: true });
  }
  document.addEventListener("fullscreenchange", scheduleLayoutSync);
  document.addEventListener("visibilitychange", () => {
    syncViewportListenerBinding();
    if (!document.hidden && visibleCandidates.size > 0) {
      scheduleLayoutSync();
    }
  });

  // Lightweight self-heal scan only when no floating bar is currently mounted (e.g. SPA modal/opacity toggle).
  if (typeof setInterval === "function" && !(typeof globalThis !== "undefined" && globalThis.__RUSHDROP_TEST_HOOK__)) {
    setInterval(() => {
      if (document.hidden || barRecords.size > 0 || !document.documentElement) return;
      scanAddedSubtree(document.documentElement, 0);
      for (const el of Array.from(trackedCandidates)) {
        if (el && el.isConnected && !dismissedElements.has(el)) {
          visibleCandidates.add(el);
        }
      }
      scheduleLayoutSync();
    }, 1500);
  }

  if (typeof globalThis !== "undefined" && globalThis.__RUSHDROP_TEST_HOOK__) {
    globalThis.__RUSHDROP_TEST_HOOK__.video = {
      extractVideoMetadata,
      countDistinctMediaElements,
      pickClosestAnchorForRect,
      recordVideoPlay(el, ts) {
        videoPlayMeta.set(el, { playStartedAt: ts });
        lastPlayedVideoEl = el;
      }
    };
  }
})();
