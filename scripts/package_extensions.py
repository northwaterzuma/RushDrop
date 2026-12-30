#!/usr/bin/env python3
"""Deterministic multi-channel browser extension packager for RushDrop.

Generates from `extension/`:
  1. `rushdrop-ext-chromium-store.zip` (Chrome Web Store / Edge Add-ons: no `key`, optional `cookies`, service_worker)
  2. `rushdrop-ext-firefox-amo.zip`     (Firefox AMO: no `key`, optional `cookies`, scripts[], gecko.id)
  3. `unpacked/`                         (Offline/portable fallback keeping `key`)
"""

from __future__ import annotations

import argparse
import json
import shutil
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC_DIR = ROOT / "extension"
DEFAULT_OUT = ROOT / "dist" / "extensions"
FIREFOX_GECKO_ID = "extension@rushdrop.app"
FIREFOX_MIN_VER = "140.0"
FORBIDDEN_JS_PATTERNS = ("innerHTML", "outerHTML", "eval(", "new Function", "document.write")


def _make_store_base_manifest(src_manifest: dict) -> dict:
    m = json.loads(json.dumps(src_manifest))
    m.pop("key", None)
    perms = [p for p in m.get("permissions", []) if p != "cookies"]
    opt_perms = list(m.get("optional_permissions", []))
    if "cookies" not in opt_perms:
        opt_perms.append("cookies")
    m["permissions"] = perms
    m["optional_permissions"] = opt_perms
    return m


def _write_variant_zip(out_zip: Path, manifest_override: dict) -> None:
    out_zip.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for file_path in sorted(SRC_DIR.rglob("*")):
            if not file_path.is_file():
                continue
            rel = file_path.relative_to(SRC_DIR).as_posix()
            info = zipfile.ZipInfo(rel, date_time=(2026, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            if rel == "manifest.json":
                payload = json.dumps(manifest_override, ensure_ascii=False, indent=2).encode("utf-8") + b"\n"
            else:
                payload = file_path.read_bytes()
            zf.writestr(info, payload)


def _copy_unpacked(out_dir: Path) -> None:
    if out_dir.exists():
        shutil.rmtree(out_dir)
    shutil.copytree(SRC_DIR, out_dir)


def build_all(out_root: Path) -> tuple[Path, Path, Path]:
    src_manifest = json.loads((SRC_DIR / "manifest.json").read_text(encoding="utf-8"))

    chromium_manifest = _make_store_base_manifest(src_manifest)
    chromium_manifest["background"] = {"service_worker": "background.js", "type": "module"}

    firefox_manifest = _make_store_base_manifest(src_manifest)
    firefox_manifest["background"] = {"scripts": ["background.js"], "type": "module"}
    firefox_manifest["browser_specific_settings"] = {
        "gecko": {
            "id": FIREFOX_GECKO_ID,
            "strict_min_version": FIREFOX_MIN_VER,
            "data_collection_permissions": {
                "required": ["none"],
            },
        }
    }

    chromium_zip = out_root / "rushdrop-ext-chromium-store.zip"
    firefox_zip = out_root / "rushdrop-ext-firefox-amo.zip"
    unpacked_dir = out_root / "unpacked"

    _write_variant_zip(chromium_zip, chromium_manifest)
    _write_variant_zip(firefox_zip, firefox_manifest)
    _copy_unpacked(unpacked_dir)
    return chromium_zip, firefox_zip, unpacked_dir


def _verify_common_zip(zf: zipfile.ZipFile, manifest: dict, label: str) -> None:
    assert "key" not in manifest, f"{label} must not contain top-level 'key'"
    assert "cookies" not in manifest.get("permissions", []), f"{label} must not require 'cookies'"
    assert "cookies" in manifest.get("optional_permissions", []), f"{label} must declare optional 'cookies'"
    assert str(manifest.get("homepage_url", "")).startswith("https://"), f"{label} must set https homepage_url"
    names = set(zf.namelist())
    icons = manifest.get("icons", {})
    for size in ("16", "32", "48", "128"):
        icon_rel = icons.get(size)
        assert icon_rel and icon_rel in names, f"{label} missing icon {size}x{size}: {icon_rel}"
    for name in sorted(names):
        if name.endswith(".js"):
            js_text = zf.read(name).decode("utf-8")
            for pat in FORBIDDEN_JS_PATTERNS:
                assert pat not in js_text, f"{label} {name} contains forbidden store-linter pattern: {pat}"


def verify_outputs(chromium_zip: Path, firefox_zip: Path, unpacked_dir: Path) -> None:
    with zipfile.ZipFile(chromium_zip, "r") as zf:
        cm = json.loads(zf.read("manifest.json").decode("utf-8"))
        _verify_common_zip(zf, cm, "Chromium store zip")
        assert cm.get("background", {}).get("service_worker") == "background.js", "Chromium store zip must keep service_worker"
        assert "browser_specific_settings" not in cm, "Chromium store zip must not inject gecko settings"

    with zipfile.ZipFile(firefox_zip, "r") as zf:
        fm = json.loads(zf.read("manifest.json").decode("utf-8"))
        _verify_common_zip(zf, fm, "Firefox AMO zip")
        bg = fm.get("background", {})
        assert bg.get("scripts") == ["background.js"] and "service_worker" not in bg, "Firefox AMO zip must use background.scripts"
        gecko = fm.get("browser_specific_settings", {}).get("gecko", {})
        assert gecko.get("id") == FIREFOX_GECKO_ID, f"Unexpected gecko.id: {gecko}"
        assert gecko.get("strict_min_version") == FIREFOX_MIN_VER, f"Unexpected strict_min_version: {gecko}"
        assert gecko.get("data_collection_permissions") == {"required": ["none"]}, (
            f"Unexpected data_collection_permissions: {gecko}"
        )

    um = json.loads((unpacked_dir / "manifest.json").read_text(encoding="utf-8"))
    assert "key" in um and len(um["key"]) > 100, "Unpacked fallback must preserve RSA 'key'"

    print(
        f"PACKAGE_EXTENSIONS_OK chromium={chromium_zip.stat().st_size}B "
        f"firefox={firefox_zip.stat().st_size}B version={cm.get('version')}"
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out-dir", type=Path, default=DEFAULT_OUT)
    parser.add_argument("--verify", action="store_true")
    args = parser.parse_args()

    chromium_zip, firefox_zip, unpacked_dir = build_all(args.out_dir.resolve())
    if args.verify:
        verify_outputs(chromium_zip, firefox_zip, unpacked_dir)
    else:
        print(f"Built: {chromium_zip}, {firefox_zip}, {unpacked_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
