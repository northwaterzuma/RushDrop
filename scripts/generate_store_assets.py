#!/usr/bin/env python3
"""Deterministic store visual asset generator for Chrome Web Store, Edge Add-ons, and Firefox AMO.

Outputs strictly full-bleed, square-cornered, exact-size PNGs into `docs/store/assets/`:
  - icon-128.png                              (128x128 RGBA, 96x96 icon + 16px margin)
  - promo-small-440x280.png                   (440x280 RGB 24-bit)
  - promo-marquee-1400x560.png                (1400x560 RGB 24-bit)
  - screenshot-1-floating-bar-1280x800.png    (1280x800 RGB 24-bit)
  - screenshot-2-popup-and-bridge-1280x800.png (1280x800 RGB 24-bit)
"""

from __future__ import annotations

import argparse
import pathlib
import sys

from PIL import Image, ImageDraw, ImageFont

ROOT = pathlib.Path(__file__).resolve().parent.parent
SRC_ICON = ROOT / "assets" / "icons" / "icon-256.png"
DEFAULT_OUT = ROOT / "docs" / "store" / "assets"

BG_DARK = (14, 27, 46)
BG_NAVY = (21, 52, 97)
ACCENT_BLUE = (27, 106, 201)
ACCENT_LIGHT = (79, 163, 255)
CARD_WHITE = (255, 255, 255)
CARD_BG = (244, 246, 250)
BORDER = (213, 220, 230)
TEXT_DARK = (26, 34, 48)
TEXT_MUTED = (92, 105, 122)
GREEN = (37, 133, 90)
WHITE = (255, 255, 255)


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\msyhbd.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        ]
        if bold
        else [
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\msyh.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        ]
    )
    for path in candidates:
        p = pathlib.Path(path)
        if p.is_file():
            try:
                return ImageFont.truetype(str(p), size)
            except OSError:
                continue
    return ImageFont.load_default()


def vertical_gradient(w: int, h: int, top_rgb: tuple[int, int, int], bot_rgb: tuple[int, int, int]) -> Image.Image:
    base = Image.new("RGB", (w, h))
    draw = ImageDraw.Draw(base)
    for y in range(h):
        t = y / max(1, h - 1)
        color = tuple(int(top_rgb[i] * (1 - t) + bot_rgb[i] * t) for i in range(3))
        draw.line([(0, y), (w, y)], fill=color)
    return base


def paste_icon(canvas: Image.Image, icon_rgba: Image.Image, size: int, x: int, y: int) -> None:
    resized = icon_rgba.resize((size, size), Image.Resampling.LANCZOS)
    canvas.paste(resized, (x, y), resized)


def make_icon_128(icon_rgba: Image.Image, out_path: pathlib.Path) -> None:
    canvas = Image.new("RGBA", (128, 128), (0, 0, 0, 0))
    paste_icon(canvas, icon_rgba, 96, 16, 16)
    canvas.save(out_path, format="PNG")


def make_promo_small(icon_rgba: Image.Image, out_path: pathlib.Path) -> None:
    img = vertical_gradient(440, 280, BG_DARK, BG_NAVY)
    draw = ImageDraw.Draw(img)
    draw.ellipse([280, -70, 520, 170], fill=(28, 72, 132))
    draw.ellipse([-60, 170, 170, 360], fill=(19, 44, 82))
    paste_icon(img, icon_rgba, 86, 177, 40)
    f_title = load_font(34, bold=True)
    f_sub = load_font(16, bold=False)
    f_pill = load_font(12, bold=True)
    title = "RushDrop"
    tb = draw.textbbox((0, 0), title, font=f_title)
    draw.text(((440 - (tb[2] - tb[0])) // 2, 138), title, font=f_title, fill=WHITE)
    sub = "Native Download & Media Bridge"
    sb = draw.textbbox((0, 0), sub, font=f_sub)
    draw.text(((440 - (sb[2] - sb[0])) // 2, 184), sub, font=f_sub, fill=(196, 217, 245))
    badge = "ZERO TELEMETRY  •  GPL-3.0"
    bb = draw.textbbox((0, 0), badge, font=f_pill)
    bw = bb[2] - bb[0] + 24
    bx = (440 - bw) // 2
    draw.rounded_rectangle([bx, 222, bx + bw, 248], radius=13, fill=ACCENT_BLUE)
    draw.text((bx + 12, 227), badge, font=f_pill, fill=WHITE)
    img.save(out_path, format="PNG")


def make_promo_marquee(icon_rgba: Image.Image, out_path: pathlib.Path) -> None:
    img = vertical_gradient(1400, 560, BG_DARK, BG_NAVY)
    draw = ImageDraw.Draw(img)
    draw.ellipse([980, -140, 1520, 420], fill=(28, 72, 132))
    draw.ellipse([-120, 320, 360, 720], fill=(19, 44, 82))
    paste_icon(img, icon_rgba, 168, 76, 196)

    f_title = load_font(74, bold=True)
    f_sub = load_font(27, bold=False)
    f_item = load_font(20, bold=False)
    draw.text((284, 138), "RushDrop", font=f_title, fill=WHITE)
    draw.text((288, 228), "Download & Media Bridge for Desktop", font=f_sub, fill=(202, 222, 248))

    chip_rows = [
        ["Multi-Segment Handoff", "HLS / DASH Sniffer"],
        ["Local-Only stdio", "Zero Telemetry"],
    ]
    cy = 294
    for row_items in chip_rows:
        cx = 288
        for text in row_items:
            tb = draw.textbbox((0, 0), text, font=f_item)
            cw = tb[2] - tb[0] + 34
            draw.rounded_rectangle([cx, cy, cx + cw, cy + 44], radius=8, fill=(32, 82, 150), outline=ACCENT_LIGHT, width=1)
            draw.text((cx + 17, cy + 9), text, font=f_item, fill=WHITE)
            cx += cw + 14
        cy += 58

    # Mini preview card on right side
    draw.rounded_rectangle([1018, 155, 1330, 405], radius=10, fill=CARD_WHITE, outline=ACCENT_LIGHT, width=2)
    f_ct = load_font(17, bold=True)
    f_cl = load_font(15, bold=False)
    draw.text((1042, 178), "com.rushdrop.bridge", font=f_ct, fill=ACCENT_BLUE)
    draw.rounded_rectangle([1042, 214, 1306, 250], radius=6, fill=(230, 245, 236))
    draw.text((1056, 223), "Native Host Connected", font=f_cl, fill=GREEN)
    rows = [("HLS", "master_1080p.m3u8"), ("DASH", "paired_stream.mp4"), ("MP4", "sample_clip.mp4")]
    ry = 270
    for tag, name in rows:
        draw.rounded_rectangle([1042, ry, 1102, ry + 26], radius=4, fill=(219, 234, 254))
        draw.text((1053, ry + 5), tag, font=load_font(13, bold=True), fill=ACCENT_BLUE)
        draw.text((1114, ry + 5), name, font=f_cl, fill=TEXT_DARK)
        ry += 40

    img.save(out_path, format="PNG")


def make_screenshot_floating_bar(icon_rgba: Image.Image, out_path: pathlib.Path) -> None:
    img = Image.new("RGB", (1280, 800), (239, 243, 249))
    draw = ImageDraw.Draw(img)

    # Top browser header strip
    draw.rectangle([0, 0, 1280, 66], fill=WHITE)
    draw.line([(0, 66), (1280, 66)], fill=BORDER, width=2)
    draw.rounded_rectangle([84, 16, 1140, 50], radius=17, fill=CARD_BG, outline=BORDER, width=1)
    draw.text((108, 24), "https://example.org/videos/open-source-demo", font=load_font(16), fill=TEXT_MUTED)
    paste_icon(img, icon_rgba, 32, 1170, 17)
    paste_icon(img, icon_rgba, 32, 24, 17)

    # Page headline
    draw.text((84, 96), "HTML5 Video Player — Floating Download Bar", font=load_font(28, bold=True), fill=TEXT_DARK)
    draw.text((84, 134), "Hover or click to choose resolution, direct MP4, HLS/DASH mux, or audio-only handoff.", font=load_font(18), fill=TEXT_MUTED)

    # Mock video player area
    draw.rounded_rectangle([84, 176, 1196, 718], radius=10, fill=(22, 33, 52))
    # Subtle player play glyph
    draw.ellipse([580, 386, 700, 506], fill=(38, 56, 86), outline=(105, 134, 178), width=3)
    draw.polygon([(626, 418), (626, 474), (674, 446)], fill=WHITE)
    # Player bottom controls bar
    draw.rectangle([84, 664, 1196, 718], fill=(14, 21, 35))
    draw.rectangle([110, 686, 1170, 692], fill=(64, 82, 110))
    draw.rectangle([110, 686, 520, 692], fill=ACCENT_LIGHT)
    draw.ellipse([513, 680, 527, 698], fill=WHITE)

    # RushDrop Floating Bar
    draw.rounded_rectangle([910, 198, 1176, 238], radius=6, fill=WHITE, outline=(15, 76, 150), width=2)
    draw.rounded_rectangle([914, 202, 1138, 234], radius=4, fill=ACCENT_BLUE)
    fb_label = "Download with RushDrop"
    fb_font = load_font(15, bold=True)
    fb_box = draw.textbbox((0, 0), fb_label, font=fb_font)
    fb_x = 914 + (224 - (fb_box[2] - fb_box[0])) // 2
    draw.text((fb_x, 208), fb_label, font=fb_font, fill=WHITE)
    draw.text((1152, 207), "x", font=load_font(16, bold=True), fill=TEXT_MUTED)

    # Quality dropdown menu
    draw.rounded_rectangle([870, 246, 1176, 538], radius=8, fill=WHITE, outline=(15, 76, 150), width=2)
    draw.text((890, 260), "Select Stream Quality (Local Probe)", font=load_font(14, bold=True), fill=TEXT_MUTED)
    draw.line([(882, 286), (1164, 286)], fill=BORDER, width=1)
    options = [
        ("Best Quality (Auto)", True),
        ("1080p Full HD  •  MP4", False),
        ("720p HD  •  MP4", False),
        ("480p SD  •  MP4", False),
        ("Audio Only  •  M4A", False),
    ]
    oy = 298
    for label, active in options:
        if active:
            draw.rounded_rectangle([882, oy, 1164, oy + 40], radius=5, fill=(235, 244, 255))
        draw.text((896, oy + 10), label, font=load_font(16, bold=active), fill=ACCENT_BLUE if active else TEXT_DARK)
        oy += 44

    # Footer bar
    draw.text((84, 744), "RushDrop Download & Media Bridge  •  100% Local Native Messaging  •  GPL-3.0", font=load_font(16), fill=TEXT_MUTED)
    img.save(out_path, format="PNG")


def make_screenshot_popup(icon_rgba: Image.Image, out_path: pathlib.Path) -> None:
    img = vertical_gradient(1280, 800, (238, 243, 250), (221, 232, 247))
    draw = ImageDraw.Draw(img)

    # Left feature panel
    paste_icon(img, icon_rgba, 84, 96, 118)
    draw.text((96, 224), "RushDrop Bridge", font=load_font(46, bold=True), fill=TEXT_DARK)
    draw.text((96, 286), "One-click handoff to your native Rust downloader.", font=load_font(22), fill=TEXT_MUTED)

    bullets = [
        ("Two-Phase Safe Handoff", "Browser download resumes automatically if handoff aborts."),
        ("Per-Tab Media Sniffer", "Detects MP4, HLS (.m3u8), and paired DASH streams cleanly."),
        ("Optional Cookie Sync", "Requested only when you click Sync for login-protected sites."),
        ("Zero Telemetry", "No analytics, no remote code, stdio Native Messaging only."),
    ]
    by = 362
    for title, desc in bullets:
        draw.rounded_rectangle([96, by + 6, 110, by + 20], radius=3, fill=ACCENT_BLUE)
        draw.text((126, by), title, font=load_font(21, bold=True), fill=TEXT_DARK)
        draw.text((126, by + 30), desc, font=load_font(16), fill=TEXT_MUTED)
        by += 82

    # Right popup card mockup (faithful to popup.html)
    px, py, pw, ph = 700, 116, 484, 568
    draw.rounded_rectangle([px + 6, py + 8, px + pw + 6, py + ph + 8], radius=10, fill=(195, 207, 225))
    draw.rounded_rectangle([px, py, px + pw, py + ph], radius=10, fill=CARD_BG, outline=BORDER, width=2)
    draw.text((px + 24, py + 22), "RushDrop Media Sniffer & Bridge", font=load_font(21, bold=True), fill=ACCENT_BLUE)

    # Status card
    draw.rounded_rectangle([px + 24, py + 62, px + pw - 24, py + 272], radius=6, fill=WHITE, outline=BORDER, width=1)
    draw.text((px + 42, py + 80), "Native Host Connected (com.rushdrop.bridge)", font=load_font(17, bold=True), fill=GREEN)
    draw.rounded_rectangle([px + 42, py + 118, px + 60, py + 136], radius=3, fill=ACCENT_BLUE)
    draw.text((px + 70, py + 117), "Auto-intercept direct links", font=load_font(15), fill=TEXT_DARK)
    draw.rounded_rectangle([px + 294, py + 112, px + pw - 42, py + 146], radius=4, fill=ACCENT_BLUE)
    draw.text((px + 312, py + 119), "Download Page", font=load_font(15, bold=True), fill=WHITE)

    draw.text((px + 42, py + 164), "Floating download bar:", font=load_font(15), fill=TEXT_MUTED)
    draw.rounded_rectangle([px + 274, py + 158, px + pw - 42, py + 190], radius=4, fill=CARD_BG, outline=BORDER, width=1)
    draw.text((px + 288, py + 164), "Always visible  v", font=load_font(14), fill=TEXT_DARK)

    draw.line([(px + 42, py + 206), (px + pw - 42, py + 206)], fill=BORDER, width=1)
    draw.text((px + 42, py + 220), "Optional local cookie sync (no logs)", font=load_font(14), fill=TEXT_MUTED)
    draw.rounded_rectangle([px + 306, py + 216, px + pw - 42, py + 252], radius=4, fill=(234, 239, 246), outline=BORDER, width=1)
    draw.text((px + 324, py + 224), "Sync Cookies", font=load_font(14, bold=True), fill=TEXT_DARK)

    # Candidates card
    draw.rounded_rectangle([px + 24, py + 292, px + pw - 24, py + ph - 24], radius=6, fill=WHITE, outline=BORDER, width=1)
    draw.text((px + 42, py + 310), "Detected Streams in Active Tab", font=load_font(17, bold=True), fill=TEXT_DARK)
    cands = [
        ("DASH MUX", "video_1080p_avc1 + audio.mp4 (42.6 MB)"),
        ("HLS", "master_playlist.m3u8"),
        ("MP4", "open_demo_clip.mp4 (18.4 MB)"),
    ]
    cy = py + 356
    for badge, name in cands:
        draw.line([(px + 42, cy - 10), (px + pw - 42, cy - 10)], fill=(237, 241, 247), width=1)
        draw.rounded_rectangle([px + 42, cy + 4, px + 122, cy + 28], radius=4, fill=(219, 234, 254))
        draw.text((px + 50, cy + 8), badge, font=load_font(12, bold=True), fill=ACCENT_BLUE)
        draw.text((px + 132, cy + 7), name, font=load_font(13), fill=TEXT_DARK)
        draw.rounded_rectangle([px + 382, cy, px + pw - 42, cy + 32], radius=4, fill=ACCENT_BLUE)
        draw.text((px + 394, cy + 6), "Save", font=load_font(14, bold=True), fill=WHITE)
        cy += 62

    img.save(out_path, format="PNG")


def verify_assets(out_dir: pathlib.Path) -> None:
    specs = {
        "icon-128.png": ((128, 128), "RGBA"),
        "promo-small-440x280.png": ((440, 280), "RGB"),
        "promo-marquee-1400x560.png": ((1400, 560), "RGB"),
        "screenshot-1-floating-bar-1280x800.png": ((1280, 800), "RGB"),
        "screenshot-2-popup-and-bridge-1280x800.png": ((1280, 800), "RGB"),
    }
    for name, (expected_size, expected_mode) in specs.items():
        p = out_dir / name
        assert p.is_file(), f"Missing store asset: {p}"
        with Image.open(p) as im:
            assert im.size == expected_size, f"{name}: expected {expected_size}, got {im.size}"
            assert im.mode == expected_mode, f"{name}: expected mode {expected_mode}, got {im.mode}"
    print(f"STORE_ASSETS_OK count={len(specs)} dir={out_dir}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out-dir", type=pathlib.Path, default=DEFAULT_OUT)
    parser.add_argument("--verify", action="store_true")
    args = parser.parse_args()

    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    if not SRC_ICON.is_file():
        print(f"Missing source icon: {SRC_ICON}", file=sys.stderr)
        return 1

    icon_rgba = Image.open(SRC_ICON).convert("RGBA")
    make_icon_128(icon_rgba, out_dir / "icon-128.png")
    make_promo_small(icon_rgba, out_dir / "promo-small-440x280.png")
    make_promo_marquee(icon_rgba, out_dir / "promo-marquee-1400x560.png")
    make_screenshot_floating_bar(icon_rgba, out_dir / "screenshot-1-floating-bar-1280x800.png")
    make_screenshot_popup(icon_rgba, out_dir / "screenshot-2-popup-and-bridge-1280x800.png")

    if args.verify:
        verify_assets(out_dir)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
