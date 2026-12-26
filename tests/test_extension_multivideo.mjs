#!/usr/bin/env node
// Shift-Left regression test for RushDrop multi-video floating bar scoping and sniffed-stream disambiguation.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

function makeElement(tagName, opts = {}) {
  const el = {
    nodeType: 1,
    tagName: tagName.toUpperCase(),
    href: opts.href || "",
    src: opts.src || "",
    currentSrc: opts.currentSrc || opts.src || "",
    paused: opts.paused !== undefined ? opts.paused : true,
    ended: Boolean(opts.ended),
    currentTime: Number(opts.currentTime || 0),
    className: opts.className || "",
    attrs: opts.attrs || {},
    children: [],
    parentElement: null,
    isConnected: true,
    shadowRoot: null,
    rect: opts.rect || { left: 0, top: 0, right: 320, bottom: 240, width: 320, height: 240 },
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(this.attrs, name) ? this.attrs[name] : null;
    },
    appendChild(child) {
      child.parentElement = this;
      this.children.push(child);
      return child;
    },
    getBoundingClientRect() {
      return this.rect;
    },
    matches(sel) {
      const tokens = sel.split(",").map((s) => s.trim().toLowerCase());
      const tag = this.tagName.toLowerCase();
      return tokens.some((t) => {
        if (t === tag) return true;
        if (t.startsWith(".") && this.className.toLowerCase().split(/\s+/).includes(t.slice(1))) return true;
        return false;
      });
    },
    querySelectorAll(sel) {
      const out = [];
      const walk = (node) => {
        for (const ch of node.children || []) {
          if (matchesSimple(ch, sel)) out.push(ch);
          walk(ch);
        }
      };
      walk(this);
      return out;
    },
    querySelector(sel) {
      return this.querySelectorAll(sel)[0] || null;
    },
    closest(sel) {
      let cur = this;
      while (cur && cur.nodeType === 1) {
        if (matchesSimple(cur, sel)) return cur;
        cur = cur.parentElement;
      }
      return null;
    },
    contains(other) {
      let cur = other;
      while (cur) {
        if (cur === this) return true;
        cur = cur.parentElement;
      }
      return false;
    },
    addEventListener() {},
    removeEventListener() {}
  };
  return el;
}

function matchesSimple(el, sel) {
  const tokens = sel.split(",").map((s) => s.trim());
  return tokens.some((t) => {
    if (t === "a[href]") return el.tagName === "A" && Boolean(el.href);
    if (t === "source[src]") return el.tagName === "SOURCE" && Boolean(el.src);
    if (t.includes("[class*=")) {
      const m = t.match(/\[class\*="([^"]+)"\]/);
      return Boolean(m && el.className.includes(m[1]));
    }
    return el.matches(t);
  });
}

function loadVideoScript(rootDoc, pageUrl) {
  const hook = {};
  const videoSrc = fs.readFileSync(path.join(repoRoot, "extension", "video.js"), "utf8");
  const ctx = {
    __RUSHDROP_TEST_HOOK__: hook,
    console,
    setTimeout,
    clearTimeout,
    Date,
    Math,
    URL,
    Set,
    WeakSet,
    Map,
    WeakMap,
    Array,
    Number,
    String,
    Boolean,
    Object,
    RegExp,
    location: { href: pageUrl, hostname: new URL(pageUrl).hostname },
    document: {
      documentElement: rootDoc,
      body: rootDoc,
      hidden: false,
      title: "Demo Feed",
      fullscreenElement: null,
      addEventListener() {},
      removeEventListener() {},
      createElement: (t) => makeElement(t),
      querySelectorAll: (s) => rootDoc.querySelectorAll(s),
      querySelector: (s) => rootDoc.querySelector(s)
    },
    window: {
      innerWidth: 1280,
      innerHeight: 720,
      addEventListener() {},
      removeEventListener() {},
      getComputedStyle: () => ({ display: "block", visibility: "visible", opacity: "1" })
    },
    requestAnimationFrame: () => 0,
    MutationObserver: class { observe() {} },
    globalThis: null
  };
  ctx.globalThis = ctx;
  vm.runInNewContext(videoSrc, ctx, { filename: "extension/video.js" });
  return hook.video;
}

// 1. Shared <article> holding 3 side-by-side video cards: clicking video #2 or #3 must never steal video #1's link.
{
  const body = makeElement("body");
  const sharedArticle = makeElement("article", { className: "Feed_body" });
  const card1 = makeElement("div");
  const a1 = makeElement("a", { href: "https://example.com/watch?v=vid1" });
  const v1 = makeElement("video", { src: "blob:https://example.com/111", rect: { left: 0, top: 0, right: 300, bottom: 200, width: 300, height: 200 } });
  card1.appendChild(a1);
  card1.appendChild(v1);

  const card2 = makeElement("div");
  const a2 = makeElement("a", { href: "https://example.com/watch?v=vid2" });
  const v2 = makeElement("video", { src: "blob:https://example.com/222", rect: { left: 320, top: 0, right: 620, bottom: 200, width: 300, height: 200 } });
  card2.appendChild(a2);
  card2.appendChild(v2);

  const card3 = makeElement("div");
  const v3 = makeElement("video", { src: "blob:https://example.com/333", rect: { left: 640, top: 0, right: 940, bottom: 200, width: 300, height: 200 } });
  // Card 3 has NO exclusive link inside its card; must NOT escape into sharedArticle and steal vid1!
  card3.appendChild(v3);

  sharedArticle.appendChild(card1);
  sharedArticle.appendChild(card2);
  sharedArticle.appendChild(card3);
  body.appendChild(sharedArticle);

  const { extractVideoMetadata } = loadVideoScript(body, "https://example.com/feed");
  assert.equal(extractVideoMetadata(v1).videoPageUrl, "https://example.com/watch?v=vid1");
  assert.equal(extractVideoMetadata(v2).videoPageUrl, "https://example.com/watch?v=vid2");
  const m3 = extractVideoMetadata(v3);
  assert.equal(m3.videoPageUrl, null, "card3 without exclusive link must never steal video #1's link");
  assert.equal(m3.multiVideoPage, true);
  assert.equal(m3.cacheKey, null, "multi-video blob card must not share cacheKey under location.href");
}

// 2. Flat DOM (3 videos directly under one container with sibling links below each video): geometric matching.
{
  const body = makeElement("body");
  const grid = makeElement("div");
  const v1 = makeElement("video", { src: "blob:https://example.com/a", rect: { left: 0, top: 100, right: 300, bottom: 300, width: 300, height: 200 } });
  const a1 = makeElement("a", { href: "https://example.com/watch?v=flat1", rect: { left: 0, top: 305, right: 300, bottom: 330, width: 300, height: 25 } });
  const v2 = makeElement("video", { src: "blob:https://example.com/b", rect: { left: 340, top: 100, right: 640, bottom: 300, width: 300, height: 200 } });
  const a2 = makeElement("a", { href: "https://example.com/watch?v=flat2", rect: { left: 340, top: 305, right: 640, bottom: 330, width: 300, height: 25 } });
  const v3 = makeElement("video", { src: "blob:https://example.com/c", rect: { left: 680, top: 100, right: 980, bottom: 300, width: 300, height: 200 } });
  const a3 = makeElement("a", { href: "https://example.com/watch?v=flat3", rect: { left: 680, top: 305, right: 980, bottom: 330, width: 300, height: 25 } });
  for (const node of [a1, v1, v2, a2, v3, a3]) grid.appendChild(node);
  body.appendChild(grid);

  const { extractVideoMetadata } = loadVideoScript(body, "https://example.com/grid");
  assert.equal(extractVideoMetadata(v1).videoPageUrl, "https://example.com/watch?v=flat1");
  assert.equal(extractVideoMetadata(v2).videoPageUrl, "https://example.com/watch?v=flat2");
  assert.equal(extractVideoMetadata(v3).videoPageUrl, "https://example.com/watch?v=flat3");
}

// 3. Multi-video blob guard & playStartedAt window selection in background.js.
const bgHook = {};
globalThis.__RUSHDROP_TEST_HOOK__ = bgHook;
await import("../extension/background.js");
const { tabMediaCandidates, getNavEpoch, pickBestSniffedMedia, resolveDownloadTargetForMessage } = bgHook.background;

const tabId = 42;
const epoch = getNavEpoch(tabId);
const tabMap = new Map();
tabMap.set("https://cdn.example.com/videoA/master.m3u8", {
  url: "https://cdn.example.com/videoA/master.m3u8",
  kind: "hls",
  filename: "master.m3u8",
  referer: "https://example.com/feed",
  frameId: 0,
  navEpoch: epoch,
  ts: 100_000
});
tabMap.set("https://cdn.example.com/videoB/playlist.m3u8", {
  url: "https://cdn.example.com/videoB/playlist.m3u8",
  kind: "hls",
  filename: "playlist.m3u8",
  referer: "https://example.com/feed",
  frameId: 0,
  navEpoch: epoch,
  ts: 120_500
});
tabMediaCandidates.set(tabId, tabMap);

// 3a. Clicking unplayed video B while video A is playing must refuse rather than download video A.
const blocked = resolveDownloadTargetForMessage(
  {
    srcUrl: "blob:https://example.com/bbb",
    videoPageUrl: null,
    multiVideoPage: true,
    clickedVideoIsPlaying: false,
    anotherVideoIsPlaying: true,
    videoPlayStartedAt: null
  },
  tabId,
  "https://example.com/feed",
  "Feed"
);
assert.equal(blocked.ok, false);
assert.match(blocked.userHint, /播放/);

// 3b. Once video B starts playing at t=120_000, pickBestSniffedMedia & resolver must select video B's stream.
const pickedB = pickBestSniffedMedia(tabId, { playStartedAt: 120_000 });
assert.equal(pickedB.url, "https://cdn.example.com/videoB/playlist.m3u8");
const resolvedB = resolveDownloadTargetForMessage(
  {
    srcUrl: "blob:https://example.com/bbb",
    videoPageUrl: null,
    multiVideoPage: true,
    clickedVideoIsPlaying: true,
    anotherVideoIsPlaying: false,
    videoPlayStartedAt: 120_000
  },
  tabId,
  "https://example.com/feed",
  "Feed"
);
assert.equal(resolvedB.ok, true);
assert.equal(resolvedB.targetUrl, "https://cdn.example.com/videoB/playlist.m3u8");

// 4. Douyin modal_id canonicalization, split DASH track filtering, filename extension, and xgplayer card ID extraction.
{
  const { canonicalizeVideoPageUrl, isCanonicalVideoSitePage, isMediaResourceUrl, filenameFromUrl } =
    bgHook.background;

  const modalUrl =
    "https://www.douyin.com/user/self?from_tab_name=main&modal_id=7721541441248169103&showTab=like";
  assert.equal(
    canonicalizeVideoPageUrl(modalUrl),
    "https://www.douyin.com/video/7721541441248169103"
  );
  assert.equal(isCanonicalVideoSitePage(modalUrl), true);
  assert.equal(isCanonicalVideoSitePage("https://live.douyin.com/123456?modal_id=7721541441248169103"), false);

  const resolvedDy = resolveDownloadTargetForMessage(
    {
      srcUrl: "blob:https://www.douyin.com/xyz",
      multiVideoPage: true,
      clickedVideoIsPlaying: false,
      anotherVideoIsPlaying: true
    },
    tabId,
    modalUrl,
    "Douyin"
  );
  assert.equal(resolvedDy.ok, true);
  assert.equal(resolvedDy.targetUrl, "https://www.douyin.com/video/7721541441248169103");
  assert.equal(resolvedDy.kind, "page_url");

  // Split DASH tracks without extension must be rejected by the sniffer.
  const dashHeaders = [
    { name: "content-type", value: "video/mp4" },
    { name: "content-length", value: "9343109" }
  ];
  assert.equal(
    isMediaResourceUrl("https://v26-web.douyinvod.com/abc/media-video-avc1", dashHeaders),
    null
  );
  assert.equal(
    isMediaResourceUrl("https://v26-web.douyinvod.com/abc/media-audio-und-mp4a", dashHeaders),
    null
  );

  // Extensionless video URLs receive .mp4 fallback instead of bare names.
  assert.equal(
    filenameFromUrl("https://v26-web.douyinvod.com/abc/play_item", "video"),
    "play_item.mp4"
  );
  assert.equal(
    filenameFromUrl("https://cdn.example.com/clip.mp4", "mp4"),
    "clip.mp4"
  );

  // Douyin xg-video-container card with data-e2e-vid resolves to canonical /video/<id>.
  const body = makeElement("body");
  const feed = makeElement("div");
  const item1 = makeElement("div", { attrs: { "data-e2e-vid": "7721541441248169101" } });
  const xg1 = makeElement("xg-video-container");
  const v1 = makeElement("video", { src: "blob:https://www.douyin.com/111" });
  xg1.appendChild(v1);
  item1.appendChild(xg1);

  const item2 = makeElement("div", { attrs: { "data-e2e-vid": "7721541441248169102" } });
  const xg2 = makeElement("xg-video-container");
  const v2 = makeElement("video", { src: "blob:https://www.douyin.com/222" });
  xg2.appendChild(v2);
  item2.appendChild(xg2);

  feed.appendChild(item1);
  feed.appendChild(item2);
  body.appendChild(feed);

  const { extractVideoMetadata } = loadVideoScript(body, "https://www.douyin.com/jingxuan");
  assert.equal(
    extractVideoMetadata(xg1).videoPageUrl,
    "https://www.douyin.com/video/7721541441248169101"
  );
  assert.equal(
    extractVideoMetadata(v2).videoPageUrl,
    "https://www.douyin.com/video/7721541441248169102"
  );

  // 5. <video src="blob:..."> with embedded direct HTTP <source> extracts the direct stream, skipping DASH split tracks.
  const srcBody = makeElement("body");
  const srcVideo = makeElement("video", { src: "blob:https://www.douyin.com/opaque-blob" });
  srcVideo.appendChild(
    makeElement("source", { src: "https://v26-web.douyinvod.com/abc/media-video-avc1" })
  );
  srcVideo.appendChild(
    makeElement("source", { src: "https://v3-web.douyinvod.com/xyz/play.mp4?token=ok" })
  );
  srcBody.appendChild(srcVideo);
  const srcHook = loadVideoScript(srcBody, "https://www.douyin.com/user/self?modal_id=7721541441248169103");
  assert.equal(
    srcHook.extractVideoMetadata(srcVideo).srcUrl,
    "https://v3-web.douyinvod.com/xyz/play.mp4?token=ok"
  );

  // 6. Douyin modal page prefers clicked video's direct HTTP stream over 403-prone detail API, falls back to canonical page_url when blob.
  const resolvedDirectDy = resolveDownloadTargetForMessage(
    {
      srcUrl: "https://v3-web.douyinvod.com/xyz/play.mp4?token=ok",
      multiVideoPage: true,
      clickedVideoIsPlaying: true,
      anotherVideoIsPlaying: false
    },
    tabId,
    modalUrl,
    "Douyin"
  );
  assert.equal(resolvedDirectDy.ok, true);
  assert.equal(resolvedDirectDy.kind, "direct_http");
  assert.equal(resolvedDirectDy.targetUrl, "https://v3-web.douyinvod.com/xyz/play.mp4?token=ok");
  assert.equal(resolvedDirectDy.hint, "douyin_7721541441248169103.mp4");
  assert.equal(resolvedDirectDy.referer, "https://www.douyin.com/");
}

console.log("EXTENSION_MULTIVIDEO_TEST_OK cases=10");
