# RushDrop Browser Extension — Store Listing & Review Kit

> Ready-to-paste copy for **Firefox AMO**, **Microsoft Edge Add-ons**, and **Chrome Web Store**.  
> Recommended submission order: **1) Firefox AMO** (free, fastest) → **2) Microsoft Edge Add-ons** (free) → **3) Chrome Web Store** (\$5 one-time developer registration).  
> **Privacy Policy URL (live once pushed to `main`):**  
> `https://github.com/northwaterzuma/RushDrop/blob/main/docs/PRIVACY_POLICY.md`

---

## 1. Upload Packages & Assets

Generate a clean submission folder locally with:

```powershell
python scripts/generate_store_assets.py --verify
python scripts/package_extensions.py --out-dir dist/extensions --verify
```

| Store | Upload ZIP | Notes |
| --- | --- | --- |
| **Firefox AMO** | `rushdrop-ext-firefox-amo.zip` | Uses `background.scripts`, `gecko.id = extension@rushdrop.app`, `strict_min_version = 140.0`, `data_collection_permissions.required = ["none"]`, optional `cookies`. |
| **Edge Add-ons** | `rushdrop-ext-chromium-store.zip` | MV3 `service_worker`, no top-level `key`, optional `cookies`. |
| **Chrome Web Store** | `rushdrop-ext-chromium-store.zip` | Same ZIP as Edge Add-ons. |

### Graphic Assets (`docs/store/assets/`)
- `icon-128.png` (`128×128` RGBA, centered `96×96` mark with 16px margin)
- `promo-small-440x280.png` (`440×280` RGB 24-bit)
- `promo-marquee-1400x560.png` (`1400×560` RGB 24-bit)
- `screenshot-1-floating-bar-1280x800.png` (`1280×800` RGB 24-bit)
- `screenshot-2-popup-and-bridge-1280x800.png` (`1280×800` RGB 24-bit)

---

## 2. Listing Metadata (Copy-Paste)

- **Name:** `RushDrop Download & Media Bridge`
- **Category:** Productivity / Download Management (`Productivity` on CWS & Edge, `Download Management` on AMO)
- **Homepage / Support URL:** `https://github.com/northwaterzuma/RushDrop`
- **Issues URL:** `https://github.com/northwaterzuma/RushDrop/issues`
- **Privacy Policy URL:** `https://github.com/northwaterzuma/RushDrop/blob/main/docs/PRIVACY_POLICY.md`
- **License:** `GPL-3.0-or-later`

### Short Description (English, ≤ 132 chars)
```text
Fast local Native Messaging bridge and media stream sniffer for the open-source RushDrop desktop download manager. Zero telemetry.
```

### Short Description (中文, ≤ 80 chars)
```text
开源下载管理器 RushDrop 的浏览器配套扩展，支持悬浮下载条、流媒体嗅探与安全两阶段下载接管（零遥测）。
```

### Detailed Description (English — neutral wording, compliant with all 3 stores)
```text
RushDrop Download & Media Bridge connects your browser directly to the open-source RushDrop desktop download manager (pure Rust, GPL-3.0) via local Native Messaging (com.rushdrop.bridge).

Key Features:
- Multi-video floating download bar: Appears on supported HTML5 video players with quality/resolution options and hover-only mode.
- Local media stream sniffer: Detects HTTP MP4, WebM, HLS (.m3u8), and DASH streams in the active tab, with per-tab isolation on SPA navigation.
- Safe two-phase download handoff: Pauses browser downloads and confirms durable preparation with the local RushDrop host before cancelling; automatically resumes in the browser if handoff aborts.
- Right-click context menu: Send any link, video, audio, or page straight to RushDrop.
- Optional on-demand site cookie sync: `cookies` is declared as an optional permission and requested ONLY when you explicitly click "Sync Current Site Cookies" for login-protected sites you are authorized to access.
- Local-first & zero telemetry: No analytics, no ads, no tracking, and zero external server transmission. All communication stays strictly on your computer via stdio Native Messaging.

Companion Desktop App:
This extension pairs with the free, open-source RushDrop desktop application (Windows, macOS, Linux):
https://github.com/northwaterzuma/RushDrop/releases/latest
```

---

## 3. Single Purpose & Permission Justifications (CWS / Edge Dashboard)

### Single Purpose Description
```text
To detect downloadable files and HTML5/HLS/DASH media streams on user-visited pages and hand them off locally via Native Messaging (com.rushdrop.bridge) to the user-installed RushDrop desktop download manager.
```

### Permission Justifications
- **`downloads`**: Used to pause supported browser downloads during two-phase handoff, cancel the browser item only after the local RushDrop host confirms durable acceptance, and resume it if handoff fails or aborts.
- **`nativeMessaging`**: Required to communicate over local OS `stdio` pipes with the user-installed RushDrop desktop native host (`com.rushdrop.bridge`). No remote network service is used.
- **`storage`**: Stores local UI preferences (auto-intercept toggle and floating bar always/hover mode) within browser storage.
- **`tabs`**: Reads the active tab URL, title, and ID strictly when the user opens the popup or triggers a download action, preventing cross-tab confusion.
- **`webNavigation`**: Tracks top-frame and SPA history navigations to clear stale sniffed stream candidates per tab.
- **`webRequest`**: Observes HTTP response headers (`Content-Type`, `Content-Length`, `Content-Range`, `Referer`) locally in memory to identify downloadable media streams and avoid misclassifying partial range chunks. No request data leaves the device.
- **`contextMenus`**: Adds the right-click context menu item to send links or media directly to RushDrop.
- **`cookies` (optional permission)**: Not requested at install. Prompted interactively only when the user clicks "Sync Current Site Cookies" in the popup to transfer session cookies for that active site locally via `stdio` to RushDrop for authorized personal downloads.
- **`host_permissions` (`http://*/*`, `https://*/*`)**: Required so the user can see the floating download bar on HTML5 video elements across web pages and capture media stream URLs locally.

### Remote Code Declaration
- **Are you using remote code?** → **`No, I am not using remote code.`**  
  All JavaScript is self-contained in the uploaded ZIP archive.

### Data Usage Certification (CWS / Edge)
- Does **not** collect or transmit any personal or sensitive data to developer or third-party servers.
- Does **not** sell data or use it for advertising, creditworthiness, or unrelated purposes.
- On Firefox AMO: `browser_specific_settings.gecko.data_collection_permissions.required` is already set to `["none"]`.

---

## 4. Reviewer Notes (Paste into "Notes for Reviewer")

```text
This extension is the open-source companion bridge for RushDrop Desktop (GPL-3.0-or-later, https://github.com/northwaterzuma/RushDrop).

1. Source code & build verification:
   The uploaded archive is generated deterministically from `extension/` using `python3 scripts/package_extensions.py --verify` (no minification, no obfuscation, no remote code).

2. Native Messaging host (`com.rushdrop.bridge`):
   - Users install the optional desktop binary from GitHub Releases or Scoop/Homebrew.
   - Launching RushDrop registers `com.rushdrop.bridge` per-user via HKCU (Windows) or standard user-level NativeMessagingHosts JSON manifests (macOS/Linux).
   - Uninstall: click "Uninstall Bridge" inside RushDrop Settings → Browser Integration, or run `rushdrop-cli register-host --uninstall`.
   - Security handshake: 4-stage HMAC-SHA256 challenge-response (`negotiate -> enroll -> challenge -> prove`) with strict origin checks and a 256 KiB frame cap.

3. Testing without the desktop app:
   - Install the extension and open the toolbar popup.
   - Verify it cleanly reports "Native host not connected" along with the registration command, without throwing errors.
   - Visit any public page with an HTML5 `<video>` element (e.g., an open-source sample MP4 page) to verify the floating download bar and quality dropdown UI render safely.
   - Confirm the `cookies` permission is NOT requested until the user clicks "Sync Current Site Cookies".
```

---

## 5. Post-Approval Wiring (After Stores Assign 32-Char IDs)

When **Chrome Web Store** and **Microsoft Edge Add-ons** approve the extension, they each assign a permanent 32-character extension ID (`a`–`p`).

Send those IDs back (or edit [`crates/ipc/src/autostart.rs`](../../crates/ipc/src/autostart.rs)):

```rust
pub const OFFICIAL_STORE_CHROME_IDS: &[&str] = &[
    "<chrome_web_store_32_char_id>",
    "<edge_addons_32_char_id>",
];
```

Firefox AMO already uses the locked Gecko ID `extension@rushdrop.app` (`OFFICIAL_FIREFOX_EXTENSION_ID`), so Firefox works immediately after AMO approval with zero code changes!
