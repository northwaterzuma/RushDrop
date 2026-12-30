// RushDrop MV3 Background Service Worker
// Implements:
// 1. 4-stage Native Messaging hello handshake (negotiate -> enroll -> challenge -> prove) via WebCrypto HMAC-SHA256
// 2. Two-phase download handoff (pause browser -> handoff.prepare -> confirm cancel -> handoff.commit; safe abort fallback)
// 3. Integrated media sniffer with nav_epoch isolation, auto-intercept toggle, context menu & Cat-Catch bridge

const NATIVE_HOST_NAME = "com.rushdrop.bridge";
const MAX_FRAME_BYTES = 262144;
const KNOWN_REPLAYABLE_EXTENSIONS = [
  ".zip", ".7z", ".rar", ".tar.gz", ".tar.xz", ".iso", ".exe", ".msi", ".dmg",
  ".apk", ".deb", ".rpm", ".pdf", ".mp4", ".mkv", ".webm", ".mp3", ".flac"
];
const MAX_CANDIDATES_PER_TAB = 100;
const MAX_REFERER_TRACK = 500;

const tabNavEpoch = new Map(); // tabId -> nav_epoch integer
const tabMediaCandidates = new Map(); // tabId -> Map<url, candidate>
const tabDashTracks = new Map(); // tabId -> { videos: Map<url, track>, audios: Map<url, track> }
const MAX_DASH_TRACKS_PER_ROLE = 40;
const requestRefererById = new Map(); // requestId -> referer string
let autoInterceptEnabled = true;

function trackRequestReferer(requestId, referer) {
  if (!requestId || !referer) return;
  if (requestRefererById.size >= MAX_REFERER_TRACK) {
    const oldestKey = requestRefererById.keys().next().value;
    if (oldestKey !== undefined) requestRefererById.delete(oldestKey);
  }
  requestRefererById.set(requestId, referer);
}

function takeRequestReferer(requestId) {
  if (!requestId) return null;
  const val = requestRefererById.get(requestId) || null;
  requestRefererById.delete(requestId);
  return val;
}

function getNavEpoch(tabId) {
  return tabNavEpoch.get(tabId) || 1;
}

function bumpNavEpoch(tabId) {
  const next = getNavEpoch(tabId) + 1;
  tabNavEpoch.set(tabId, next);
  tabMediaCandidates.delete(tabId);
  tabDashTracks.delete(tabId);
  return next;
}

function hexToBytes(hex) {
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

function bytesToHex(bytes) {
  return Array.from(bytes)
    .map((b) => b.toString(16).padStart(2, "0"))
    .join("");
}

async function computeHelloProofHex(secretHex, protocolVersion, challengeId, nonce, callerOrigin, instanceId) {
  const encoder = new TextEncoder();
  const key = await crypto.subtle.importKey(
    "raw",
    hexToBytes(secretHex),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"]
  );
  const msg = `rustcatch-hello-v${protocolVersion}:${challengeId}:${nonce}:${callerOrigin}:${instanceId}`;
  const sig = await crypto.subtle.sign("HMAC", key, encoder.encode(msg));
  return bytesToHex(new Uint8Array(sig));
}

function canonicalizeVideoPageUrl(rawUrl) {
  if (!rawUrl || (!rawUrl.startsWith("http://") && !rawUrl.startsWith("https://"))) {
    return rawUrl || "";
  }
  try {
    const parsed = new URL(rawUrl);
    const host = parsed.hostname.toLowerCase();
    const p = parsed.pathname.toLowerCase();
    if ((host === "douyin.com" || host.endsWith(".douyin.com")) && host !== "live.douyin.com") {
      if (!p.startsWith("/video/") && !p.startsWith("/note/")) {
        const modalId = (parsed.searchParams.get("modal_id") || "").trim();
        if (/^\d{10,}$/.test(modalId)) {
          return `https://www.douyin.com/video/${modalId}`;
        }
      }
    }
  } catch (_) {}
  return rawUrl;
}

function isCanonicalVideoSitePage(rawUrl) {
  const normalized = canonicalizeVideoPageUrl(rawUrl);
  if (!normalized || (!normalized.startsWith("http://") && !normalized.startsWith("https://"))) {
    return false;
  }
  try {
    const parsed = new URL(normalized);
    const host = parsed.hostname.toLowerCase();
    const p = parsed.pathname.toLowerCase();
    if (host === "youtu.be" && p.length > 1) return true;
    if (host === "youtube.com" || host.endsWith(".youtube.com")) {
      if ((p === "/watch" && parsed.searchParams.has("v")) || p.startsWith("/shorts/")) {
        return true;
      }
    }
    if ((host === "bilibili.com" || host.endsWith(".bilibili.com")) && (p.startsWith("/video/") || p.startsWith("/bangumi/play/"))) {
      return true;
    }
    if (host === "b23.tv" && p.length > 1) return true;
    if (host === "video.weibo.com") return true;
    if ((host === "weibo.com" || host.endsWith(".weibo.com")) && (p.startsWith("/tv/show/") || p.startsWith("/show"))) {
      return true;
    }
    if (host === "t.cn" && p.length > 1) return true;
    if (
      (host === "douyin.com" || host.endsWith(".douyin.com")) &&
      host !== "live.douyin.com" &&
      (p.startsWith("/video/") || p.startsWith("/note/"))
    ) {
      return true;
    }
    if ((host === "tiktok.com" || host.endsWith(".tiktok.com")) && p.includes("/video/")) return true;
    if ((host === "x.com" || host.endsWith(".x.com") || host === "twitter.com" || host.endsWith(".twitter.com")) && p.includes("/status/")) {
      return true;
    }
    if (host === "fb.watch" && p.length > 1) return true;
    if (
      (host === "facebook.com" || host.endsWith(".facebook.com")) &&
      (((p === "/watch" || p === "/watch/" || p.startsWith("/watch/live")) && parsed.searchParams.has("v")) ||
        p.includes("/videos/") ||
        /^\/reel\/[^/]+/i.test(p) ||
        p.startsWith("/share/v/") ||
        p.startsWith("/share/r/") ||
        p.includes("/posts/") ||
        (p === "/permalink.php" && parsed.searchParams.has("story_fbid")))
    ) {
      return true;
    }
    if (
      (host === "instagram.com" || host.endsWith(".instagram.com")) &&
      (p.startsWith("/reel/") || p.startsWith("/p/") || p.startsWith("/tv/"))
    ) {
      return true;
    }
    if ((host === "reddit.com" || host.endsWith(".reddit.com")) && p.includes("/comments/")) {
      return true;
    }
    if (host.endsWith(".vimeo.com") || host === "vimeo.com") {
      return true;
    }
  } catch (_) {}
  return false;
}

function isFeedOrHomeLandingPage(rawUrl) {
  if (!rawUrl || (!rawUrl.startsWith("http://") && !rawUrl.startsWith("https://"))) {
    return false;
  }
  try {
    const parsed = new URL(rawUrl);
    const host = parsed.hostname.toLowerCase();
    const p = parsed.pathname.toLowerCase();
    if (host === "weibo.com" || host === "www.weibo.com" || host === "s.weibo.com") {
      if (p === "/" || p === "/hot" || p.startsWith("/mygroups") || p.startsWith("/newlogin")) {
        return true;
      }
    }
    if (host === "youtube.com" || host.endsWith(".youtube.com")) {
      if (p === "/" || p.startsWith("/feed")) {
        return true;
      }
    }
    if ((host === "bilibili.com" || host.endsWith(".bilibili.com")) && p === "/") {
      return true;
    }
    if (host === "facebook.com" || host.endsWith(".facebook.com")) {
      if (
        p === "/" ||
        p === "/home.php" ||
        ((p === "/watch" || p === "/watch/") && !parsed.searchParams.has("v")) ||
        p === "/reel" ||
        p === "/reel/"
      ) {
        return true;
      }
    }
    if ((host === "douyin.com" || host.endsWith(".douyin.com")) && host !== "live.douyin.com") {
      if (
        !p.startsWith("/video/") &&
        !p.startsWith("/note/") &&
        !/^\d{10,}$/.test((parsed.searchParams.get("modal_id") || "").trim()) &&
        (p === "/" ||
          p.startsWith("/discover") ||
          p.startsWith("/jingxuan") ||
          p.startsWith("/follow") ||
          p.startsWith("/friend") ||
          p.startsWith("/hot") ||
          p.startsWith("/user/") ||
          p.startsWith("/search/"))
      ) {
        return true;
      }
    }
  } catch (_) {}
  return false;
}

function isDashRangeSegmentUrl(parsed) {
  if (!parsed) return false;
  if (parsed.searchParams.has("bytestart") || parsed.searchParams.has("byteend")) {
    return true;
  }
  // Filter ByteDance/Douyin split DASH tracks (e.g. media-video-avc1, media-video-hvc1, media-audio-und-mp4a).
  if (/\/media-(?:video|audio)-[a-z0-9_-]+(?:$|[/?])/i.test(parsed.pathname || "")) {
    return true;
  }
  const host = parsed.hostname.toLowerCase();
  const isKnownDashCdn =
    host === "fbcdn.net" ||
    host.endsWith(".fbcdn.net") ||
    host === "cdninstagram.com" ||
    host.endsWith(".cdninstagram.com") ||
    host === "bilivideo.com" ||
    host.endsWith(".bilivideo.com");
  if (isKnownDashCdn) {
    if (parsed.searchParams.has("range")) return true;
    const efg = parsed.searchParams.get("efg");
    if (efg) {
      try {
        const decoded = atob(efg.replace(/-/g, "+").replace(/_/g, "/")).toLowerCase();
        if (decoded.includes("dash_") || decoded.includes("vencode_tag\":\"xpv_progressive") === false && decoded.includes("dash")) {
          if (parsed.searchParams.has("bytestart") || parsed.searchParams.has("byteend") || /\/(?:m\d+|o\d+)\//i.test(parsed.pathname) || decoded.includes("audio") || decoded.includes("video_dash")) {
            return true;
          }
        }
      } catch (_) {}
    }
  }
  return false;
}

const LIVE_CAM_AD_HOSTS = [
  "saawsedge.com",
  "doppiocdn.com",
  "doppiocdn.org",
  "doppiocdn.net",
  "mmcdn.com",
  "stripchat.com",
  "chaturbate.com",
  "bongacams.com",
  "tsyndicate.com",
  "exoclick.com",
  "realsrv.com",
  "juicyads.com",
  "trafficjunky.net",
  "popads.net"
];

function isLiveCamOrAdStreamUrl(parsed) {
  if (!parsed) return false;
  const host = (parsed.hostname || "").toLowerCase();
  if (LIVE_CAM_AD_HOSTS.some((d) => host === d || host.endsWith(`.${d}`))) {
    return true;
  }
  const lowerPath = (parsed.pathname || "").toLowerCase();
  if (/\/b-hls-\d+\//i.test(lowerPath)) return true;
  if (/_(?:144|180|240)p(?:_h264)?\.m3u8$/i.test(lowerPath)) return true;
  if (/_(?:144|180|240)p_h264_\d+_/i.test(lowerPath)) return true;
  return false;
}

function isDirectNonBlobHttpUrl(rawUrl) {
  if (!rawUrl || typeof rawUrl !== "string") return false;
  if (!rawUrl.startsWith("http://") && !rawUrl.startsWith("https://")) return false;
  try {
    const parsed = new URL(rawUrl);
    const host = parsed.hostname.toLowerCase();
    if (host === "googlevideo.com" || host.endsWith(".googlevideo.com")) return false;
    if (isLiveCamOrAdStreamUrl(parsed)) return false;
    if (isDashRangeSegmentUrl(parsed)) return false;
    return true;
  } catch (_) {
    return false;
  }
}

function getContentLength(headers) {
  if (!Array.isArray(headers)) return 0;
  // 206 Partial Content 分片响应的 Content-Length 仅代表单段大小，需优先从 Content-Range 读取总字节数。
  const cr = headers.find((h) => h.name && h.name.toLowerCase() === "content-range");
  if (cr && cr.value) {
    const m = String(cr.value).trim().match(/^bytes\s+(?:\d+-\d+|\*)\/(\d+)$/i);
    if (m) {
      const total = parseInt(m[1], 10);
      if (Number.isFinite(total) && total > 0) return total;
    }
  }
  const cl = headers.find((h) => h.name && h.name.toLowerCase() === "content-length");
  const n = cl && cl.value ? parseInt(String(cl.value).trim(), 10) : 0;
  return Number.isFinite(n) && n > 0 ? n : 0;
}

function classifySplitDashTrackUrl(rawUrl, headers) {
  if (!rawUrl || (!rawUrl.startsWith("http://") && !rawUrl.startsWith("https://"))) {
    return null;
  }
  let parsed;
  try {
    parsed = new URL(rawUrl);
  } catch (_) {
    return null;
  }
  const host = (parsed.hostname || "").toLowerCase();
  if (host === "googlevideo.com" || host.endsWith(".googlevideo.com")) return null;
  if (isLiveCamOrAdStreamUrl(parsed)) return null;
  if (parsed.searchParams.has("bytestart") || parsed.searchParams.has("byteend")) return null;
  const pathname = parsed.pathname || "";
  const m = pathname.match(/\/media-(video|audio)-([a-z0-9_-]+)(?:$|[/?])/i);
  if (!m) return null;
  const role = m[1].toLowerCase() === "video" ? "video" : "audio";
  const codecHint = m[2].toLowerCase();
  const prefix = pathname.slice(0, m.index);
  const segs = prefix.split("/").filter(Boolean);
  const lastSeg = segs.length > 0 ? segs[segs.length - 1] : "";
  const assetGroupKey = lastSeg.length >= 8 ? lastSeg : null;
  return {
    role,
    codecHint,
    assetGroupKey,
    contentLength: getContentLength(headers)
  };
}

function recordSplitDashTrack(tabId, details, reqReferer) {
  const info = classifySplitDashTrackUrl(details.url, details.responseHeaders);
  if (!info) return;
  let bucket = tabDashTracks.get(tabId);
  if (!bucket) {
    bucket = { videos: new Map(), audios: new Map() };
    tabDashTracks.set(tabId, bucket);
  }
  const targetMap = info.role === "video" ? bucket.videos : bucket.audios;
  if (!targetMap.has(details.url) && targetMap.size >= MAX_DASH_TRACKS_PER_ROLE) {
    const oldestKey = targetMap.keys().next().value;
    if (oldestKey !== undefined) targetMap.delete(oldestKey);
  }
  targetMap.set(details.url, {
    url: details.url,
    role: info.role,
    codecHint: info.codecHint,
    assetGroupKey: info.assetGroupKey,
    contentLength: info.contentLength,
    referer: reqReferer,
    frameId: typeof details.frameId === "number" ? details.frameId : 0,
    navEpoch: getNavEpoch(tabId),
    ts: Date.now()
  });
}

function isAdOrChunkVideo(parsed, contentLength) {
  if (isDashRangeSegmentUrl(parsed)) return true;
  const lowerPath = parsed.pathname.toLowerCase();
  if (/_(?:144|180|240)p_h264_\d+_/i.test(lowerPath)) return true;
  if (/(?:^|[_-])(?:chunk|segment|frag|part)[_-]?\d+\.(?:mp4|m4s|webm)$/i.test(lowerPath)) {
    return true;
  }
  if (contentLength > 0 && contentLength < 512 * 1024) return true;
  return false;
}

function isMediaResourceUrl(url, headers) {
  if (!url || (!url.startsWith("http://") && !url.startsWith("https://"))) {
    return null;
  }
  const contentLength = getContentLength(headers);
  let parsed;
  try {
    parsed = new URL(url);
    const host = parsed.hostname.toLowerCase();
    // Filter raw googlevideo media chunks; canonical YouTube page goes via yt-dlp.
    if (host === "googlevideo.com" || host.endsWith(".googlevideo.com")) {
      return null;
    }
    // Filter embedded third-party cam/ad live streams (including .m3u8 playlists).
    if (isLiveCamOrAdStreamUrl(parsed)) {
      return null;
    }
    const lowerPath = parsed.pathname.toLowerCase();
    // Ignore media segments, subtitle tracks, keys, and images so playlist detection stays clean.
    if (
      lowerPath.endsWith(".ts") ||
      lowerPath.endsWith(".m4s") ||
      lowerPath.endsWith(".vtt") ||
      lowerPath.endsWith(".srt") ||
      lowerPath.endsWith(".key")
    ) {
      return null;
    }
    const lowerPathAndQuery = `${lowerPath}${parsed.search.toLowerCase()}`;
    if (lowerPathAndQuery.includes(".m3u8")) return "hls";
    if (lowerPathAndQuery.includes(".mpd")) return "dash";
    if (lowerPath.endsWith(".mp4") || lowerPath.endsWith(".m4v")) {
      return isAdOrChunkVideo(parsed, contentLength) ? null : "mp4";
    }
    if (lowerPath.endsWith(".webm")) {
      return isAdOrChunkVideo(parsed, contentLength) ? null : "webm";
    }
  } catch (_) {
    return null;
  }
  if (Array.isArray(headers)) {
    const ct = headers.find((h) => h.name && h.name.toLowerCase() === "content-type");
    const val = (ct && ct.value ? ct.value : "").toLowerCase();
    if (val.includes("video/mp2t")) return null;
    if (val.includes("application/vnd.apple.mpegurl") || val.includes("application/x-mpegurl")) return "hls";
    if (val.includes("application/dash+xml")) return "dash";
    if (val.startsWith("video/")) {
      if (isAdOrChunkVideo(parsed, contentLength)) return null;
      return val.slice(6).split(";")[0] || "video";
    }
  }
  return null;
}

class NativeBridgeClient {
  constructor() {
    this.port = null;
    this.pending = new Map();
    this.reqSeq = 0;
    this.authenticated = false;
    this.instanceId = "inst-pending";
    this.lastError = null;
    this.connectPromise = null;
  }

  disconnect(reason) {
    this.authenticated = false;
    this.connectPromise = null;
    if (reason) this.lastError = reason;
    for (const entry of this.pending.values()) {
      entry.reject(new Error(reason || "Native host disconnected"));
    }
    this.pending.clear();
    if (this.port) {
      try {
        this.port.disconnect();
      } catch (_) {}
      this.port = null;
    }
  }

  async ensureConnected() {
    if (this.port && this.authenticated) {
      return true;
    }
    if (this.connectPromise) {
      return this.connectPromise;
    }
    this.connectPromise = (async () => {
      try {
        const port = chrome.runtime.connectNative(NATIVE_HOST_NAME);
        this.port = port;
        this.lastError = null;
        port.onMessage.addListener((msg) => {
          const rid = msg && msg.request_id;
          if (rid && this.pending.has(rid)) {
            const p = this.pending.get(rid);
            this.pending.delete(rid);
            p.resolve(msg);
          }
        });
        port.onDisconnect.addListener(() => {
          const msg = chrome.runtime.lastError ? chrome.runtime.lastError.message : "Native host closed";
          this.disconnect(msg);
        });

        // 1. Negotiate
        const neg = await this.sendRaw({
          version: 1,
          request_id: this.nextId("hello-neg"),
          idempotency_key: "hello-neg",
          op: "hello",
          payload: { stage: "negotiate", supported_versions: [1] }
        });
        if (!neg || neg.status !== "ok") {
          throw new Error((neg && neg.error && neg.error.message) || "hello.negotiate failed");
        }
        if (neg.data) {
          this.hostVersion = neg.data.host_version || null;
          this.minExtensionVersion = neg.data.min_extension_version || null;
        }

        // 2. Enroll
        const enr = await this.sendRaw({
          version: 1,
          request_id: this.nextId("hello-enr"),
          idempotency_key: "hello-enr",
          op: "hello",
          payload: { stage: "enroll", supported_versions: [1] }
        });
        if (!enr || enr.status !== "ok" || !enr.data) {
          throw new Error((enr && enr.error && enr.error.message) || "hello.enroll failed");
        }
        const instId = enr.data.registered_instance_id;
        const secretHex = enr.data.enrollment_secret;

        // 3. Challenge
        const chal = await this.sendRaw({
          version: 1,
          request_id: this.nextId("hello-chal"),
          idempotency_key: "hello-chal",
          op: "hello",
          payload: { stage: "challenge", supported_versions: [1], registered_instance_id: instId }
        });
        if (!chal || chal.status !== "ok" || !chal.data) {
          throw new Error((chal && chal.error && chal.error.message) || "hello.challenge failed");
        }
        const rtId = String(chrome.runtime.id || "").trim();
        const origin = (rtId.includes("@") || rtId.startsWith("{"))
          ? `moz-addon://${rtId}/`
          : `chrome-extension://${rtId}/`;
        const proof = await computeHelloProofHex(
          secretHex,
          1,
          chal.data.challenge_id,
          chal.data.challenge,
          origin,
          instId
        );

        // 4. Prove
        const prv = await this.sendRaw({
          version: 1,
          request_id: this.nextId("hello-prv"),
          idempotency_key: "hello-prv",
          op: "hello",
          payload: {
            stage: "prove",
            supported_versions: [1],
            registered_instance_id: instId,
            challenge_id: chal.data.challenge_id,
            auth_proof: proof
          }
        });
        if (!prv || prv.status !== "ok") {
          throw new Error((prv && prv.error && prv.error.message) || "hello.prove failed");
        }

        this.instanceId = instId;
        this.authenticated = true;
        return true;
      } catch (err) {
        this.disconnect(err && err.message ? err.message : String(err));
        return false;
      } finally {
        this.connectPromise = null;
      }
    })();
    return this.connectPromise;
  }

  nextId(prefix) {
    this.reqSeq += 1;
    return `${prefix}-${Date.now()}-${this.reqSeq}`;
  }

  sendRaw(msg) {
    return new Promise((resolve, reject) => {
      if (!this.port) {
        reject(new Error("Native host port unavailable"));
        return;
      }
      const rid = msg.request_id || this.nextId("req");
      msg.request_id = rid;
      const timeoutMs =
        msg.op === "media.formats" ? 28000 : msg.op === "cookies.sync" ? 15000 : 6000;
      const timer = setTimeout(() => {
        if (this.pending.has(rid)) {
          this.pending.delete(rid);
          reject(new Error(`Timeout waiting for ${rid}`));
        }
      }, timeoutMs);
      this.pending.set(rid, {
        resolve: (val) => {
          clearTimeout(timer);
          resolve(val);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        }
      });
      this.port.postMessage(msg);
    });
  }

  async send(msg) {
    const ok = await this.ensureConnected();
    if (!ok) {
      return { status: "error", error: { message: this.lastError || "Native host unreachable" } };
    }
    return this.sendRaw(msg);
  }

  async cancelBrowserDownload(downloadId) {
    try {
      await chrome.downloads.cancel(downloadId);
      await chrome.downloads.erase({ id: downloadId });
      return true;
    } catch (_) {
      return false;
    }
  }

  async resumeBrowserDownload(downloadId) {
    try {
      await chrome.downloads.resume(downloadId);
      return true;
    } catch (_) {
      return false;
    }
  }
}

const nativeClient = new NativeBridgeClient();

async function sendDirectTaskToCore(
  url,
  fileNameHint,
  pageUrl,
  kind = "direct_http",
  promptDialog = true,
  qualityOpts = null,
  referer = null,
  audioUrl = null
) {
  const rid = nativeClient.nextId("task");
  const ok = await nativeClient.ensureConnected();
  if (!ok) {
    return { ok: false, error: nativeClient.lastError || "Native host disconnected" };
  }
  const isDashPair =
    kind === "dash_pair" && typeof audioUrl === "string" && /^https?:\/\//i.test(audioUrl.trim());
  const source =
    kind === "page_url"
      ? { kind: "page_url", url, page_url: pageUrl || url, platform_media_id: null }
      : kind === "hls" || kind === "dash"
      ? { kind, url, page_url: pageUrl || url, candidate_id: rid }
      : {
          kind: "direct_http",
          url,
          page_url: pageUrl || url,
          method: "GET",
          replayability: "known_replayable",
          replayability_evidence_ref: "browser_extension_action"
        };
  const payload = {
    source,
    output: {
      directory_policy: "category_default",
      file_name_hint: fileNameHint || "download.bin"
    },
    context_ref: null,
    network_profile_id: "system-default",
    media_intent: null,
    prompt_dialog: Boolean(promptDialog)
  };
  if (isDashPair) {
    payload.audio_url = audioUrl.trim();
  }
  if (referer && typeof referer === "string" && referer.trim()) {
    payload.referer = referer.trim();
  }
  if (qualityOpts && typeof qualityOpts === "object") {
    if (isDashPair) {
      if (qualityOpts.audioOnly) payload.audio_only = true;
      if (qualityOpts.qualityLabel) payload.quality_label = String(qualityOpts.qualityLabel);
    } else if (kind === "direct_http") {
      // 单文件直链不透传 max_height / format_id，避免内核因显式分辨率参数误路由到 yt-dlp。
      if (qualityOpts.audioOnly) payload.audio_only = true;
      if (qualityOpts.qualityLabel) payload.quality_label = String(qualityOpts.qualityLabel);
    } else {
      if (qualityOpts.maxHeight) payload.max_height = Number(qualityOpts.maxHeight);
      if (qualityOpts.formatId) payload.format_id = String(qualityOpts.formatId);
      if (qualityOpts.audioOnly) payload.audio_only = true;
      if (qualityOpts.qualityLabel) payload.quality_label = String(qualityOpts.qualityLabel);
    }
  }
  const resp = await nativeClient.send({
    version: 1,
    request_id: rid,
    idempotency_key: `ext-${rid}`,
    op: "task.add",
    payload
  });
  const okStatus =
    resp &&
    (resp.status === "ok" ||
      resp.status === "accepted" ||
      resp.status === "queued" ||
      resp.status === "committed");
  const forwarded = resp && resp.data && resp.data.forwarded_to_core === true;
  const prompted = Boolean(resp && resp.data && resp.data.prompted_dialog);
  return {
    ok: Boolean(okStatus && (!resp.data || resp.data.forwarded_to_core !== false)),
    prompted,
    forwarded,
    response: resp,
    error:
      (resp && resp.data && resp.data.forward_error) ||
      (resp && resp.error ? resp.error.message : null)
  };
}

async function fetchMediaFormats(targetUrl, referer = null) {
  const ok = await nativeClient.ensureConnected();
  if (!ok) {
    return { ok: false, error: nativeClient.lastError || "Native host disconnected" };
  }
  try {
    const payload = { url: targetUrl };
    if (referer && typeof referer === "string" && referer.trim()) {
      payload.referer = referer.trim();
    }
    const resp = await nativeClient.send({
      version: 1,
      request_id: nativeClient.nextId("fmt"),
      idempotency_key: nativeClient.nextId("fmt-idem"),
      op: "media.formats",
      payload
    });
    if (resp && resp.status === "ok" && resp.data) {
      return {
        ok: true,
        title: resp.data.title || null,
        cached: Boolean(resp.data.cached),
        formats: Array.isArray(resp.data.formats) ? resp.data.formats : []
      };
    }
    return {
      ok: false,
      error: (resp && resp.error && resp.error.message) || "Probe failed"
    };
  } catch (err) {
    return { ok: false, error: (err && err.message) || String(err) };
  }
}

export function isReplayableDirectGet(downloadItem, siteRuleRef) {
  if (downloadItem.method && downloadItem.method !== "GET") {
    return { replayable: "non_replayable", evidence_ref: null };
  }
  if (!downloadItem.url || downloadItem.url.startsWith("blob:") || downloadItem.url.startsWith("data:")) {
    return { replayable: "non_replayable", evidence_ref: null };
  }
  if (siteRuleRef) {
    return { replayable: "known_replayable", evidence_ref: siteRuleRef };
  }
  return { replayable: "unknown", evidence_ref: null };
}

export async function queryCatCatchBridgeIfConfigured(catCatchExtensionId, tabId) {
  if (!catCatchExtensionId) return [];
  return new Promise((resolve) => {
    try {
      chrome.runtime.sendMessage(catCatchExtensionId, { action: "getData", tabId }, (response) => {
        if (chrome.runtime.lastError || !Array.isArray(response)) {
          resolve([]);
          return;
        }
        resolve(response);
      });
    } catch (_) {
      resolve([]);
    }
  });
}

export async function executeTwoPhaseHandoff(bridgeClient, installationId, profileId, downloadItem, siteRuleRef) {
  const check = isReplayableDirectGet(downloadItem, siteRuleRef);
  if (check.replayable !== "known_replayable" || !check.evidence_ref) {
    return { outcome: "kept_in_browser" };
  }

  const idemKey = `${installationId}:${profileId}:download-${downloadItem.id}`;
  const prepareReq = {
    version: 1,
    request_id: `prep-${downloadItem.id}-1`,
    idempotency_key: idemKey,
    op: "handoff.prepare",
    payload: {
      mode: "browser_intercept",
      browser: {
        installation_id: installationId,
        profile_id: profileId,
        download_id: downloadItem.id,
        tab_id: downloadItem.tabId || 0,
        frame_id: 0,
        document_id: `doc-${downloadItem.id}`,
        nav_epoch: getNavEpoch(downloadItem.tabId || 0)
      },
      source: {
        kind: "direct_http",
        url: downloadItem.url,
        page_url: downloadItem.referrer || "https://example.invalid/",
        method: "GET",
        replayability: "known_replayable",
        replayability_evidence_ref: check.evidence_ref
      },
      output: {
        directory_policy: "category_default",
        file_name_hint: downloadItem.filename || "download.bin"
      },
      context_ref: null,
      network_profile_id: "system-default",
      media_intent: null
    }
  };

  const prepResp = await bridgeClient.send(prepareReq);
  if (!prepResp || prepResp.status !== "prepared" || !prepResp.durable) {
    return { outcome: "prepare_rejected_keep_browser" };
  }

  const cancelConfirmed = await bridgeClient.cancelBrowserDownload(downloadItem.id);
  if (!cancelConfirmed) {
    const abortResp = await bridgeClient.send({
      version: 1,
      request_id: `abort-${downloadItem.id}-1`,
      idempotency_key: idemKey,
      op: "handoff.abort",
      payload: {
        task_id: prepResp.task_id,
        expected_revision: prepResp.revision,
        handoff_token: prepResp.handoff_token
      }
    });
    if (abortResp && abortResp.status === "aborted" && abortResp.durable) {
      await bridgeClient.resumeBrowserDownload(downloadItem.id);
    }
    return { outcome: "aborted_and_resumed_browser" };
  }

  const commitResp = await bridgeClient.send({
    version: 1,
    request_id: `commit-${downloadItem.id}-1`,
    idempotency_key: idemKey,
    op: "handoff.commit",
    payload: {
      task_id: prepResp.task_id,
      expected_revision: prepResp.revision,
      handoff_token: prepResp.handoff_token,
      browser_download_id: downloadItem.id,
      browser_cancel_confirmed: true,
      prompt_dialog: true
    }
  });

  return { outcome: "committed_to_desktop", response: commitResp };
}

function filenameFromUrl(rawUrl, fallbackExt) {
  const safeExt =
    !fallbackExt || fallbackExt === "hls" || fallbackExt === "dash" || fallbackExt === "video"
      ? "mp4"
      : fallbackExt;
  try {
    const u = new URL(rawUrl);
    const tail = u.pathname.split("/").filter(Boolean).pop();
    if (tail) {
      const decoded = decodeURIComponent(tail);
      if (/\.[a-z0-9]{2,5}$/i.test(decoded)) return decoded;
      return `${decoded}.${safeExt}`;
    }
  } catch (_) {}
  return `media.${safeExt || "bin"}`;
}

function filenameFromTitle(rawTitle, fallbackExt = "mp4") {
  if (!rawTitle || typeof rawTitle !== "string") return "";
  let cleaned = rawTitle
    .replace(/[\\/:*?"<>|\r\n]+/g, "_")
    .replace(/\.{2,}/g, "_")
    .replace(/\s+/g, " ")
    .trim()
    .replace(/^[.\s_]+|[.\s_]+$/g, "");
  if (!cleaned) return "";
  const encoder = typeof TextEncoder !== "undefined" ? new TextEncoder() : null;
  const chars = Array.from(cleaned);
  let out = "";
  let byteLen = 0;
  for (const ch of chars) {
    if (out.length >= 60) break;
    const chBytes = encoder ? encoder.encode(ch).length : 3;
    if (byteLen + chBytes > 120) break;
    out += ch;
    byteLen += chBytes;
  }
  out = out.trim().replace(/^[.\s_]+|[.\s_]+$/g, "");
  if (!out) return "";
  return `${out}.${fallbackExt || "mp4"}`;
}

function scoreMediaCandidate(cand) {
  let score = 50;
  if (cand.kind === "hls") score = 100;
  else if (cand.kind === "dash") score = 90;
  else if (cand.kind === "mp4") score = 60;
  const u = (cand.url || "").toLowerCase();
  const frameId = typeof cand.frameId === "number" ? cand.frameId : 0;
  if (frameId === 0) score += 20;
  else score -= 25;
  if (cand.kind === "hls") {
    if (u.includes("master") || u.includes("playlist") || u.includes("index")) score += 25;
    if (u.includes("chunklist") || /\/(240|360|480|720|1080)p\//.test(u)) score -= 10;
    if (/_(?:144|180|240)p(?:[._/?&#]|$)/i.test(u) || u.includes("playlisttype=standard")) {
      score -= 40;
    }
  } else {
    const bytes = Number(cand.contentLength || 0);
    if (bytes >= 5 * 1024 * 1024) score += 15;
    else if (bytes >= 1024 * 1024) score += 5;
  }
  return score;
}

export function pickBestSniffedMedia(tabId, opts = null) {
  if (tabId == null || !tabMediaCandidates.has(tabId)) return null;
  const epoch = getNavEpoch(tabId);
  const playStartedAt =
    opts && Number.isFinite(Number(opts.playStartedAt)) && Number(opts.playStartedAt) > 0
      ? Number(opts.playStartedAt)
      : null;

  const eligible = [];
  for (const cand of tabMediaCandidates.get(tabId).values()) {
    if (cand.navEpoch !== epoch) continue;
    eligible.push(cand);
  }
  if (eligible.length === 0) return null;

  // When the user explicitly started playing a specific video, prefer candidates fetched around/after play start.
  let pool = eligible;
  if (playStartedAt !== null) {
    const windowCands = eligible.filter((c) => Number(c.ts || 0) >= playStartedAt - 2000);
    if (windowCands.length > 0) {
      pool = windowCands;
    }
  }

  let best = null;
  let bestScore = -1;
  let bestTimeDist = Infinity;
  for (const cand of pool) {
    const score = scoreMediaCandidate(cand);
    const timeDist =
      playStartedAt !== null ? Math.abs(Number(cand.ts || 0) - playStartedAt) : 0;
    if (!best) {
      best = cand;
      bestScore = score;
      bestTimeDist = timeDist;
      continue;
    }
    if (playStartedAt !== null && pool !== eligible) {
      if (timeDist + 1500 < bestTimeDist) {
        best = cand;
        bestScore = score;
        bestTimeDist = timeDist;
      } else if (Math.abs(timeDist - bestTimeDist) <= 1500 && score > bestScore) {
        best = cand;
        bestScore = score;
        bestTimeDist = timeDist;
      }
    } else if (score > bestScore || (score === bestScore && (cand.ts || 0) >= (best.ts || 0))) {
      best = cand;
      bestScore = score;
      bestTimeDist = timeDist;
    }
  }
  return best;
}

export function pickBestPairedDashMedia(tabId, opts = null) {
  if (tabId == null || !tabDashTracks.has(tabId)) return null;
  const epoch = getNavEpoch(tabId);
  const bucket = tabDashTracks.get(tabId);
  const videos = Array.from(bucket.videos.values()).filter((c) => c.navEpoch === epoch);
  const audios = Array.from(bucket.audios.values()).filter((c) => c.navEpoch === epoch);
  // 必须同时具备视频轨与音频轨才返回合流任务，绝不单独输出无声视频轨。
  if (videos.length === 0 || audios.length === 0) return null;

  const playStartedAt =
    opts && Number.isFinite(Number(opts.playStartedAt)) && Number(opts.playStartedAt) > 0
      ? Number(opts.playStartedAt)
      : null;
  let videoPool = videos;
  let narrowed = false;
  if (playStartedAt !== null) {
    const windowVideos = videos.filter((c) => Number(c.ts || 0) >= playStartedAt - 2500);
    if (windowVideos.length > 0) {
      videoPool = windowVideos;
      narrowed = true;
    }
  }

  let bestVideo = null;
  for (const cand of videoPool) {
    if (!bestVideo) {
      bestVideo = cand;
      continue;
    }
    const candSize = Number(cand.contentLength || 0);
    const bestSize = Number(bestVideo.contentLength || 0);
    const candAvc = String(cand.codecHint || "").includes("avc1") ? 1 : 0;
    const bestAvc = String(bestVideo.codecHint || "").includes("avc1") ? 1 : 0;
    if (narrowed) {
      const candDist = Math.abs(Number(cand.ts || 0) - playStartedAt);
      const bestDist = Math.abs(Number(bestVideo.ts || 0) - playStartedAt);
      if (candDist + 1500 < bestDist) {
        bestVideo = cand;
      } else if (Math.abs(candDist - bestDist) <= 1500) {
        if (candSize > bestSize || (candSize === bestSize && candAvc > bestAvc)) {
          bestVideo = cand;
        }
      }
    } else {
      const tsDiff = Number(cand.ts || 0) - Number(bestVideo.ts || 0);
      if (tsDiff > 2000) {
        bestVideo = cand;
      } else if (Math.abs(tsDiff) <= 2000) {
        if (candSize > bestSize || (candSize === bestSize && candAvc > bestAvc)) {
          bestVideo = cand;
        }
      }
    }
  }
  if (!bestVideo) return null;

  let bestAudio = null;
  if (bestVideo.assetGroupKey) {
    const sameGroup = audios.filter((a) => a.assetGroupKey === bestVideo.assetGroupKey);
    for (const a of sameGroup) {
      if (!bestAudio) {
        bestAudio = a;
        continue;
      }
      const aSize = Number(a.contentLength || 0);
      const bSize = Number(bestAudio.contentLength || 0);
      const aDist = Math.abs(Number(a.ts || 0) - Number(bestVideo.ts || 0));
      const bDist = Math.abs(Number(bestAudio.ts || 0) - Number(bestVideo.ts || 0));
      if (aSize > bSize || (aSize === bSize && aDist < bDist)) {
        bestAudio = a;
      }
    }
  }
  if (!bestAudio) {
    let bestDist = Infinity;
    for (const a of audios) {
      const dist = Math.abs(Number(a.ts || 0) - Number(bestVideo.ts || 0));
      if (dist <= 15000 && dist < bestDist) {
        bestDist = dist;
        bestAudio = a;
      }
    }
  }
  if (!bestAudio) return null;

  return {
    url: bestVideo.url,
    audioUrl: bestAudio.url,
    kind: "dash_pair",
    filename: "dash_pair.mp4",
    referer: bestVideo.referer || bestAudio.referer || null,
    contentLength: Number(bestVideo.contentLength || 0) + Number(bestAudio.contentLength || 0),
    ts: Math.max(Number(bestVideo.ts || 0), Number(bestAudio.ts || 0))
  };
}

function isDouyinUrl(rawUrl) {
  if (!rawUrl || (!rawUrl.startsWith("http://") && !rawUrl.startsWith("https://"))) {
    return false;
  }
  try {
    const h = new URL(rawUrl).hostname.toLowerCase();
    return (h === "douyin.com" || h.endsWith(".douyin.com")) && h !== "live.douyin.com";
  } catch (_) {
    return false;
  }
}

function extractDouyinIdFromUrl(rawUrl) {
  if (!isDouyinUrl(rawUrl)) return null;
  try {
    const parsed = new URL(rawUrl);
    const pathMatch = parsed.pathname.match(/^\/(?:video|note)\/(\d{10,})/);
    if (pathMatch) return pathMatch[1];
    const modalId = (parsed.searchParams.get("modal_id") || "").trim();
    if (/^\d{10,}$/.test(modalId)) return modalId;
  } catch (_) {}
  return null;
}

export function resolveDownloadTargetForMessage(msg, tabId, tabUrl, tabTitle = "") {
  const rawPageUrl = tabUrl || msg.pageUrl || "";
  const pageUrl = canonicalizeVideoPageUrl(rawPageUrl);
  const pageTitle = msg.title || tabTitle || "";
  const rawCardVideoUrl = msg.videoPageUrl ? canonicalizeVideoPageUrl(msg.videoPageUrl) : null;
  const cardVideoUrl =
    rawCardVideoUrl && isCanonicalVideoSitePage(rawCardVideoUrl) ? rawCardVideoUrl : null;
  // Douyin detail API enforces dynamic a_bogus signing (403 even with cookies); prefer direct streams or
  // paired MSE DASH tracks already captured in this tab before ever falling back to page_url (yt-dlp).
  if (isDouyinUrl(rawPageUrl)) {
    const dyId = extractDouyinIdFromUrl(cardVideoUrl || rawPageUrl);
    const dyHint = (fallbackUrl) =>
      dyId
        ? `douyin_${dyId}.mp4`
        : filenameFromTitle(pageTitle, "mp4") || filenameFromUrl(fallbackUrl, "mp4");
    if (isDirectNonBlobHttpUrl(msg.srcUrl)) {
      return {
        ok: true,
        targetUrl: msg.srcUrl,
        kind: "direct_http",
        hint: dyHint(msg.srcUrl),
        referer: "https://www.douyin.com/"
      };
    }
    if (msg.multiVideoPage && !msg.clickedVideoIsPlaying && msg.anotherVideoIsPlaying) {
      return {
        ok: false,
        userHint: "请先播放该视频再点下载",
        error: "当前页面存在多个视频，请先点击播放目标视频 1 秒后再点该视频的悬浮条，避免误下其他视频"
      };
    }
    const playOpts = { playStartedAt: msg.videoPlayStartedAt || null };
    const dySniffed = tabId != null ? pickBestSniffedMedia(tabId, playOpts) : null;
    if (dySniffed) {
      const kind =
        dySniffed.kind === "hls" ? "hls" : dySniffed.kind === "dash" ? "dash" : "direct_http";
      return {
        ok: true,
        targetUrl: dySniffed.url,
        kind,
        hint: dyHint(dySniffed.url),
        referer: "https://www.douyin.com/"
      };
    }
    const dyPair = tabId != null ? pickBestPairedDashMedia(tabId, playOpts) : null;
    if (dyPair) {
      return {
        ok: true,
        targetUrl: dyPair.url,
        audioUrl: dyPair.audioUrl,
        kind: "dash_pair",
        hint: dyHint(dyPair.url),
        referer: "https://www.douyin.com/"
      };
    }
  }
  if (isCanonicalVideoSitePage(pageUrl)) {
    return { ok: true, targetUrl: pageUrl, kind: "page_url", hint: "", referer: null };
  }
  if (isDirectNonBlobHttpUrl(msg.srcUrl)) {
    const targetUrl = msg.srcUrl;
    const detected = isMediaResourceUrl(targetUrl, null);
    const kind = detected === "hls" ? "hls" : detected === "dash" ? "dash" : "direct_http";
    const fallbackExt = kind === "hls" || kind === "dash" ? "mp4" : detected || "mp4";
    return {
      ok: true,
      targetUrl,
      kind,
      hint: filenameFromTitle(pageTitle, fallbackExt) || filenameFromUrl(targetUrl, fallbackExt),
      referer: pageUrl
    };
  }
  if (cardVideoUrl) {
    return { ok: true, targetUrl: cardVideoUrl, kind: "page_url", hint: "", referer: null };
  }
  // Multi-video guard: never fall back to another currently playing video's sniffed stream.
  if (msg.multiVideoPage && !msg.clickedVideoIsPlaying && msg.anotherVideoIsPlaying) {
    return {
      ok: false,
      userHint: "请先播放该视频再点下载",
      error: "当前页面存在多个视频，请先点击播放目标视频 1 秒后再点该视频的悬浮条，避免误下其他视频"
    };
  }
  const sniffed =
    tabId != null
      ? pickBestSniffedMedia(tabId, { playStartedAt: msg.videoPlayStartedAt || null })
      : null;
  if (sniffed) {
    const targetUrl = sniffed.url;
    const kind = sniffed.kind === "hls" ? "hls" : sniffed.kind === "dash" ? "dash" : "direct_http";
    const fallbackExt = kind === "hls" || kind === "dash" ? "mp4" : sniffed.kind || "mp4";
    return {
      ok: true,
      targetUrl,
      kind,
      hint: filenameFromTitle(pageTitle, fallbackExt) || filenameFromUrl(targetUrl, fallbackExt),
      referer: sniffed.referer || pageUrl
    };
  }
  if (msg.postPageUrl && /^https?:\/\//i.test(msg.postPageUrl)) {
    return {
      ok: true,
      targetUrl: msg.postPageUrl,
      kind: "page_url",
      hint: filenameFromTitle(pageTitle, "mp4"),
      referer: pageUrl
    };
  }
  if (isFeedOrHomeLandingPage(pageUrl)) {
    return {
      ok: false,
      userHint: "请先播放 1 秒再点下载",
      error: "当前为信息流首页，请先点击播放该视频 1 秒后再点下载，或进入单条视频详情页"
    };
  }
  return {
    ok: true,
    targetUrl: pageUrl,
    kind: "page_url",
    hint: filenameFromTitle(pageTitle, "mp4"),
    referer: pageUrl
  };
}

if (typeof chrome !== "undefined" && chrome.storage && chrome.storage.local) {
  chrome.storage.local.get({ autoInterceptEnabled: true }, (items) => {
    autoInterceptEnabled = Boolean(items.autoInterceptEnabled);
  });
}

if (typeof chrome !== "undefined" && chrome.webNavigation) {
  const onTopFrameNav = (details) => {
    if (details && details.frameId === 0) {
      bumpNavEpoch(details.tabId);
    }
  };
  chrome.webNavigation.onCommitted.addListener(onTopFrameNav);
  if (chrome.webNavigation.onHistoryStateUpdated) {
    chrome.webNavigation.onHistoryStateUpdated.addListener(onTopFrameNav);
  }
  if (chrome.webNavigation.onReferenceFragmentUpdated) {
    chrome.webNavigation.onReferenceFragmentUpdated.addListener(onTopFrameNav);
  }
}

if (typeof chrome !== "undefined" && chrome.tabs) {
  chrome.tabs.onRemoved.addListener((tabId) => {
    tabNavEpoch.delete(tabId);
    tabMediaCandidates.delete(tabId);
    tabDashTracks.delete(tabId);
  });
}

if (typeof chrome !== "undefined" && chrome.webRequest) {
  const MEDIA_WEBREQUEST_FILTER = {
    urls: ["http://*/*", "https://*/*"],
    types: ["media", "xmlhttprequest", "object", "other"]
  };
  if (chrome.webRequest.onBeforeSendHeaders) {
    const captureHeaders = (details) => {
      if (details.tabId < 0) return;
      let ref = details.initiator || null;
      if (Array.isArray(details.requestHeaders)) {
        const refHeader = details.requestHeaders.find(
          (h) => h.name && h.name.toLowerCase() === "referer"
        );
        if (refHeader && refHeader.value) ref = refHeader.value;
      }
      if (ref) trackRequestReferer(details.requestId, ref);
    };
    chrome.webRequest.onBeforeSendHeaders.addListener(
      captureHeaders,
      MEDIA_WEBREQUEST_FILTER,
      ["requestHeaders"]
    );
  }
  if (chrome.webRequest.onErrorOccurred) {
    chrome.webRequest.onErrorOccurred.addListener(
      (details) => {
        takeRequestReferer(details.requestId);
      },
      MEDIA_WEBREQUEST_FILTER
    );
  }
  chrome.webRequest.onResponseStarted.addListener(
    (details) => {
      const reqReferer = takeRequestReferer(details.requestId) || details.initiator || null;
      if (details.tabId < 0) return;
      const kind = isMediaResourceUrl(details.url, details.responseHeaders);
      if (!kind) {
        recordSplitDashTrack(details.tabId, details, reqReferer);
        return;
      }
      let tabMap = tabMediaCandidates.get(details.tabId);
      if (!tabMap) {
        tabMap = new Map();
        tabMediaCandidates.set(details.tabId, tabMap);
      }
      const contentLength = getContentLength(details.responseHeaders);
      const newCand = {
        url: details.url,
        kind,
        filename: filenameFromUrl(details.url, kind),
        referer: reqReferer,
        contentLength,
        frameId: typeof details.frameId === "number" ? details.frameId : 0,
        navEpoch: getNavEpoch(details.tabId),
        ts: Date.now()
      };
      if (tabMap.size >= MAX_CANDIDATES_PER_TAB && !tabMap.has(details.url)) {
        let evictKey = null;
        let evictScore = Infinity;
        let evictTs = Infinity;
        for (const [k, existing] of tabMap.entries()) {
          if (existing.kind === "hls" || existing.kind === "dash") continue;
          const sc = scoreMediaCandidate(existing);
          if (sc < evictScore || (sc === evictScore && (existing.ts || 0) < evictTs)) {
            evictKey = k;
            evictScore = sc;
            evictTs = existing.ts || 0;
          }
        }
        if (evictKey !== null) {
          tabMap.delete(evictKey);
        } else if (kind !== "hls" && kind !== "dash") {
          return;
        }
      }
      tabMap.set(details.url, newCand);
    },
    MEDIA_WEBREQUEST_FILTER,
    ["responseHeaders"]
  );
}

if (typeof chrome !== "undefined" && chrome.downloads) {
  chrome.downloads.onCreated.addListener((item) => {
    if (!autoInterceptEnabled || !item || !item.url) return;
    const lowerUrl = item.url.split("?")[0].toLowerCase();
    const matched = KNOWN_REPLAYABLE_EXTENSIONS.some((ext) => lowerUrl.endsWith(ext));
    if (!matched) return;

    (async () => {
      const ok = await nativeClient.ensureConnected();
      if (!ok) return;
      try {
        await chrome.downloads.pause(item.id);
      } catch (_) {}
      const res = await executeTwoPhaseHandoff(
        nativeClient,
        nativeClient.instanceId,
        "default",
        item,
        "mv3_extension_rule"
      );
      if (res.outcome !== "committed_to_desktop") {
        await nativeClient.resumeBrowserDownload(item.id);
      }
    })();
  });
}

if (typeof chrome !== "undefined" && chrome.runtime && chrome.runtime.onInstalled) {
  chrome.runtime.onInstalled.addListener(() => {
    if (chrome.contextMenus) {
      chrome.contextMenus.removeAll(() => {
        chrome.contextMenus.create({
          id: "rushdrop-download-target",
          title: "使用 RushDrop 下载",
          contexts: ["link", "video", "audio", "page"]
        });
      });
    }
  });
}

if (typeof chrome !== "undefined" && chrome.contextMenus) {
  chrome.contextMenus.onClicked.addListener((info, tab) => {
    if (info.menuItemId !== "rushdrop-download-target") return;
    const targetUrl = info.linkUrl || info.srcUrl || info.pageUrl;
    if (!targetUrl) return;
    const kind = info.linkUrl || info.srcUrl ? "direct_http" : "page_url";
    const nameHint = kind === "page_url" ? "" : filenameFromUrl(targetUrl, "bin");
    sendDirectTaskToCore(targetUrl, nameHint, (tab && tab.url) || info.pageUrl, kind);
  });
}

const MAX_SYNC_COOKIES_BYTES = 160_000;
const PRIORITY_COOKIE_NAMES = new Set([
  "SID",
  "HSID",
  "SSID",
  "APISID",
  "SAPISID",
  "__Secure-1PSID",
  "__Secure-3PSID",
  "__Secure-1PAPISID",
  "__Secure-3PAPISID",
  "__Secure-1PSIDTS",
  "__Secure-3PSIDTS",
  "__Secure-1PSIDCC",
  "__Secure-3PSIDCC",
  "LOGIN_INFO",
  "VISITOR_INFO1_LIVE",
  "VISITOR_PRIVACY_METADATA",
  "YSC",
  "PREF",
  "SOCS",
  "CONSENT",
  "NID",
  "c_user",
  "xs",
  "fr",
  "datr",
  "sb",
  "SESSDATA",
  "bili_jct",
  "DedeUserID",
  "buvid3",
  "SUB",
  "SUBP",
  "sessionid",
  "sessionid_ss",
  "ttwid",
  "s_v_web_id",
  "passport_csrf_token",
  "odin_tt",
  "uid_tt"
]);

function isRelevantGoogleCookieDomain(rawDomain) {
  const d = String(rawDomain || "").toLowerCase().replace(/^\./, "");
  return d === "google.com" || d === "accounts.google.com";
}

const AUTO_COOKIE_SYNC_TTL_MS = 5 * 60 * 1000;
const AUTO_COOKIE_SYNC_DOMAINS = new Set([
  "douyin.com",
  "youtube.com",
  "youtu.be",
  "bilibili.com",
  "weibo.com",
  "facebook.com",
  "fb.watch",
  "instagram.com",
  "tiktok.com",
  "x.com",
  "twitter.com"
]);
const lastAutoCookieSyncByDomain = new Map(); // rootDomain -> timestamp ms

async function maybeAutoSyncSiteCookies(pageUrl) {
  if (typeof chrome === "undefined" || !chrome.cookies || !chrome.cookies.getAll) {
    return;
  }
  if (!pageUrl || (!pageUrl.startsWith("http://") && !pageUrl.startsWith("https://"))) {
    return;
  }
  let rootDomain = "";
  try {
    const host = new URL(pageUrl).hostname.toLowerCase().replace(/^www\./, "");
    const parts = host.split(".").filter(Boolean);
    rootDomain = parts.length >= 2 ? parts.slice(-2).join(".") : host;
  } catch (_) {
    return;
  }
  if (!AUTO_COOKIE_SYNC_DOMAINS.has(rootDomain)) return;
  const now = Date.now();
  const prev = lastAutoCookieSyncByDomain.get(rootDomain) || 0;
  if (now - prev < AUTO_COOKIE_SYNC_TTL_MS) return;
  lastAutoCookieSyncByDomain.set(rootDomain, now);
  try {
    await syncSiteCookiesToCore(pageUrl);
  } catch (_) {
    // Best-effort silent sync must never block user downloads.
  }
}

async function syncSiteCookiesToCore(pageUrl) {
  try {
    if (typeof chrome === "undefined" || !chrome.cookies || !chrome.cookies.getAll) {
      return {
        ok: false,
        error: "当前浏览器未授予 cookies 权限，请在 chrome://extensions 重新加载 RushDrop 扩展"
      };
    }
    let parsed;
    try {
      parsed = new URL(pageUrl);
    } catch (_) {
      return { ok: false, error: "无效的当前页面地址" };
    }
    const host = parsed.hostname.toLowerCase().replace(/^www\./, "");
    const parts = host.split(".").filter(Boolean);
    const rootDomain = parts.length >= 2 ? parts.slice(-2).join(".") : host;
    const isYouTube = rootDomain === "youtube.com" || rootDomain === "youtu.be";
    let domains = [rootDomain];
    if (isYouTube) {
      domains = ["youtube.com", "google.com"];
    } else if (rootDomain === "facebook.com" || rootDomain === "fb.watch" || rootDomain === "fb.com") {
      domains = ["facebook.com", "fb.com"];
    } else if (rootDomain === "weibo.com") {
      domains = ["weibo.com", "sina.com.cn"];
    } else if (rootDomain === "instagram.com") {
      domains = ["instagram.com", "facebook.com"];
    }

    const seen = new Set();
    const candidates = [];
    for (const dom of domains) {
      let list = [];
      try {
        list = await chrome.cookies.getAll({ domain: dom });
      } catch (_) {
        list = [];
      }
      for (const c of list) {
        if (!c || !c.name || typeof c.value !== "string") continue;
        const cDom = String(c.domain || dom);
        // For YouTube, avoid sweeping mail/docs/drive/ads subdomains of google.com (prevents frame overflow).
        if (isYouTube && dom === "google.com" && !isRelevantGoogleCookieDomain(cDom)) {
          continue;
        }
        const cPath = String(c.path || "/");
        const key = `${cDom.toLowerCase()}|${cPath}|${c.name}`;
        if (seen.has(key)) continue;
        seen.add(key);
        const includeSub = cDom.startsWith(".") || !c.hostOnly ? "TRUE" : "FALSE";
        const domainCol = c.httpOnly ? `#HttpOnly_${cDom}` : cDom;
        const secureCol = c.secure ? "TRUE" : "FALSE";
        const exp =
          !c.session && Number.isFinite(c.expirationDate) && c.expirationDate > 0
            ? Math.floor(c.expirationDate)
            : 0;
        const safeName = String(c.name).replace(/[\r\n\t]/g, "");
        const safeVal = String(c.value).replace(/[\r\n\t]/g, "");
        const row = `${domainCol}\t${includeSub}\t${cPath}\t${secureCol}\t${exp}\t${safeName}\t${safeVal}`;
        const prio =
          PRIORITY_COOKIE_NAMES.has(safeName) ? 0 : cDom.toLowerCase().includes(rootDomain) ? 1 : 2;
        candidates.push({ prio, row });
      }
    }
    if (candidates.length === 0) {
      return {
        ok: false,
        error: `未读取到 ${domains.join(" / ")} 的登录 Cookies，请确认已在浏览器登录该网站`
      };
    }

    candidates.sort((a, b) => a.prio - b.prio);
    const header = "# Netscape HTTP Cookie File\n# Exported locally by RushDrop extension\n";
    let usedBytes = header.length;
    const rows = [];
    let trimmed = false;
    for (const item of candidates) {
      const rowBytes = item.row.length + 1;
      if (usedBytes + rowBytes > MAX_SYNC_COOKIES_BYTES) {
        trimmed = true;
        continue;
      }
      rows.push(item.row);
      usedBytes += rowBytes;
    }
    if (rows.length === 0) {
      return { ok: false, error: "Cookies 体积过大，无法发送给 RushDrop 宿主" };
    }

    const netscapeContent = `${header}${rows.join("\n")}\n`;
    const resp = await nativeClient.send({
      version: 1,
      request_id: nativeClient.nextId("cookies-sync"),
      idempotency_key: `cookies-sync-${rootDomain}-${Date.now()}`,
      op: "cookies.sync",
      payload: {
        domain: rootDomain,
        netscape_content: netscapeContent,
        cookie_count: rows.length
      }
    });
    if (!resp || resp.status !== "ok") {
      const rawErr = (resp && resp.error && resp.error.message) || "同步 Cookies 到 RushDrop 失败";
      if (/unsupported op/i.test(rawErr)) {
        return {
          ok: false,
          error: "检测到旧版宿主不支持同步 Cookies，请先退出旧版 RushDrop、运行最新版 RushDrop 并重启浏览器后重试"
        };
      }
      return { ok: false, error: rawErr };
    }
    return {
      ok: true,
      domain: (resp.data && resp.data.domain) || rootDomain,
      syncedCount: (resp.data && resp.data.synced_count) || rows.length,
      totalCount: (resp.data && resp.data.total_count) || rows.length,
      trimmed
    };
  } catch (err) {
    return {
      ok: false,
      error: (err && err.message) ? err.message : String(err)
    };
  }
}

if (typeof globalThis !== "undefined" && globalThis.__RUSHDROP_TEST_HOOK__) {
  globalThis.__RUSHDROP_TEST_HOOK__.background = {
    tabMediaCandidates,
    tabDashTracks,
    getNavEpoch,
    bumpNavEpoch,
    getContentLength,
    classifySplitDashTrackUrl,
    canonicalizeVideoPageUrl,
    isCanonicalVideoSitePage,
    isMediaResourceUrl,
    filenameFromUrl,
    pickBestSniffedMedia,
    pickBestPairedDashMedia,
    resolveDownloadTargetForMessage
  };
}

if (typeof chrome !== "undefined" && chrome.runtime && chrome.runtime.onMessage) {
  chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
    if (!msg || !msg.type) return false;
    (async () => {
      try {
      if (msg.type === "rushdrop.spa_navigation" && sender.tab) {
        bumpNavEpoch(sender.tab.id);
        sendResponse({ ok: true, navEpoch: getNavEpoch(sender.tab.id) });
        return;
      }
      if (msg.type === "rushdrop.probe_formats") {
        const rawProbePageUrl = (sender.tab && sender.tab.url) || msg.pageUrl;
        const pageUrl = canonicalizeVideoPageUrl(rawProbePageUrl);
        await maybeAutoSyncSiteCookies(rawProbePageUrl);
        const tabId = sender.tab ? sender.tab.id : null;
        if (isDouyinUrl(rawProbePageUrl)) {
          if (msg.multiVideoPage && !msg.clickedVideoIsPlaying && msg.anotherVideoIsPlaying && !isDirectNonBlobHttpUrl(msg.srcUrl)) {
            sendResponse({
              ok: false,
              noStreamYet: true,
              error: "当前页面存在多个视频，请先点击播放目标视频 1 秒后再探测"
            });
            return;
          }
          const playOpts = { playStartedAt: msg.videoPlayStartedAt || null };
          if (
            isDirectNonBlobHttpUrl(msg.srcUrl) ||
            (tabId != null && pickBestSniffedMedia(tabId, playOpts))
          ) {
            sendResponse({
              ok: true,
              title: (sender.tab && sender.tab.title) || null,
              cached: true,
              formats: [
                {
                  label: "浏览器当前播放直链 (原画极速)",
                  format_id: "",
                  height: null,
                  is_audio_only: false
                }
              ]
            });
            return;
          }
          if (tabId != null && pickBestPairedDashMedia(tabId, playOpts)) {
            sendResponse({
              ok: true,
              title: (sender.tab && sender.tab.title) || null,
              cached: true,
              formats: [
                {
                  label: "浏览器 DASH 音视频合流 (原画极速)",
                  format_id: "",
                  height: null,
                  is_audio_only: false
                },
                {
                  label: "仅音频 (原声 M4A)",
                  format_id: "",
                  height: null,
                  is_audio_only: true
                }
              ]
            });
            return;
          }
        }
        const rawCardVideoUrl = msg.videoPageUrl ? canonicalizeVideoPageUrl(msg.videoPageUrl) : null;
        const cardVideoUrl = rawCardVideoUrl && isCanonicalVideoSitePage(rawCardVideoUrl) ? rawCardVideoUrl : null;
        let probeUrl = null;
        let probeReferer = null;
        if (isCanonicalVideoSitePage(pageUrl)) {
          probeUrl = pageUrl;
        } else if (isDirectNonBlobHttpUrl(msg.srcUrl)) {
          probeUrl = msg.srcUrl;
          probeReferer = pageUrl;
        } else if (cardVideoUrl) {
          probeUrl = cardVideoUrl;
        } else if (msg.multiVideoPage && !msg.clickedVideoIsPlaying && msg.anotherVideoIsPlaying) {
          sendResponse({
            ok: false,
            noStreamYet: true,
            error: "当前页面存在多个视频，请先点击播放目标视频 1 秒后再探测"
          });
          return;
        } else {
          const sniffed = sender.tab
            ? pickBestSniffedMedia(sender.tab.id, { playStartedAt: msg.videoPlayStartedAt || null })
            : null;
          if (sniffed) {
            probeUrl = sniffed.url;
            probeReferer = sniffed.referer || pageUrl;
          } else {
            sendResponse({
              ok: false,
              noStreamYet: true,
              error: "请先播放视频 1 秒后再点下载（以便捕获真实视频流）"
            });
            return;
          }
        }
        if (!probeUrl || (!probeUrl.startsWith("http://") && !probeUrl.startsWith("https://"))) {
          sendResponse({ ok: false, error: "Invalid page URL" });
          return;
        }
        const res = await fetchMediaFormats(probeUrl, probeReferer);
        sendResponse(res);
        return;
      }
      if (msg.type === "rushdrop.download_video") {
        const rawPageUrl = (sender.tab && sender.tab.url) || msg.pageUrl;
        const pageUrl = rawPageUrl;
        await maybeAutoSyncSiteCookies(rawPageUrl);
        const pageTitle = msg.title || (sender.tab && sender.tab.title) || "";
        const resolved = resolveDownloadTargetForMessage(
          msg,
          sender.tab ? sender.tab.id : null,
          pageUrl,
          pageTitle
        );
        if (!resolved.ok) {
          sendResponse({
            ok: false,
            userHint: resolved.userHint,
            error: resolved.error
          });
          return;
        }
        const { targetUrl, kind, hint, referer, audioUrl } = resolved;
        const promptDialog = msg.promptDialog !== false;
        const qualityOpts = {
          maxHeight: msg.maxHeight || null,
          formatId: msg.formatId || null,
          audioOnly: Boolean(msg.audioOnly),
          qualityLabel: msg.qualityLabel || null
        };
        const res = await sendDirectTaskToCore(
          targetUrl,
          hint,
          pageUrl,
          kind,
          promptDialog,
          qualityOpts,
          referer,
          audioUrl || null
        );
        sendResponse(res);
        return;
      }
      if (msg.type === "get_tab_state") {
        const connected = await nativeClient.ensureConnected();
        const tabId = msg.tabId;
        const list = tabId != null && tabMediaCandidates.has(tabId)
          ? Array.from(tabMediaCandidates.get(tabId).values()).sort((a, b) => {
              const diff = scoreMediaCandidate(b) - scoreMediaCandidate(a);
              return diff !== 0 ? diff : (b.ts || 0) - (a.ts || 0);
            })
          : [];
        const dashPair = tabId != null ? pickBestPairedDashMedia(tabId) : null;
        if (dashPair) {
          list.unshift(dashPair);
        }
        sendResponse({
          connected,
          lastError: nativeClient.lastError,
          extensionId: chrome.runtime.id,
          extensionVersion: chrome.runtime.getManifest ? chrome.runtime.getManifest().version : "1.4.0",
          hostVersion: nativeClient.hostVersion || null,
          minExtensionVersion: nativeClient.minExtensionVersion || null,
          autoInterceptEnabled,
          candidates: list
        });
        return;
      }
      if (msg.type === "sync_site_cookies") {
        const pageUrl = msg.pageUrl || (sender.tab && sender.tab.url) || "";
        const res = await syncSiteCookiesToCore(pageUrl);
        sendResponse(res);
        return;
      }
      if (msg.type === "toggle_intercept") {
        autoInterceptEnabled = Boolean(msg.enabled);
        chrome.storage.local.set({ autoInterceptEnabled });
        sendResponse({ ok: true, autoInterceptEnabled });
        return;
      }
      if (msg.type === "send_candidate") {
        const res = await sendDirectTaskToCore(
          msg.url,
          msg.filename,
          msg.pageUrl,
          msg.kind || "direct_http",
          true,
          null,
          msg.referer || msg.pageUrl,
          msg.audioUrl || null
        );
        sendResponse(res);
        return;
      }
      if (msg.type === "send_page_url") {
        await maybeAutoSyncSiteCookies(msg.pageUrl);
        if (isDouyinUrl(msg.pageUrl) && msg.tabId != null) {
          const dyId = extractDouyinIdFromUrl(msg.pageUrl);
          const dyHint = (fallbackUrl) =>
            dyId
              ? `douyin_${dyId}.mp4`
              : filenameFromTitle(msg.title || "", "mp4") || filenameFromUrl(fallbackUrl, "mp4");
          const sniffed = pickBestSniffedMedia(msg.tabId);
          if (sniffed) {
            const kind =
              sniffed.kind === "hls" ? "hls" : sniffed.kind === "dash" ? "dash" : "direct_http";
            const res = await sendDirectTaskToCore(
              sniffed.url,
              dyHint(sniffed.url),
              msg.pageUrl,
              kind,
              true,
              null,
              "https://www.douyin.com/"
            );
            sendResponse(res);
            return;
          }
          const pair = pickBestPairedDashMedia(msg.tabId);
          if (pair) {
            const res = await sendDirectTaskToCore(
              pair.url,
              dyHint(pair.url),
              msg.pageUrl,
              "dash_pair",
              true,
              null,
              "https://www.douyin.com/",
              pair.audioUrl
            );
            sendResponse(res);
            return;
          }
        }
        const canonicalPageUrl = canonicalizeVideoPageUrl(msg.pageUrl);
        const res = await sendDirectTaskToCore(canonicalPageUrl, "", canonicalPageUrl, "page_url", true);
        sendResponse(res);
      }
      } catch (err) {
        try {
          sendResponse({
            ok: false,
            error: (err && err.message) ? err.message : String(err)
          });
        } catch (_) {}
      }
    })();
    return true;
  });
}
