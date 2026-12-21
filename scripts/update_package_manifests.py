#!/usr/bin/env python3
"""Generate Scoop, Homebrew, and Winget manifests for a RushDrop release."""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import shutil
import sys

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
REPO_URL = "https://github.com/northwaterzuma/RushDrop"
WIN_ASSET = "rushdrop-win64-portable.zip"
LINUX_ASSET = "rushdrop-linux-x86_64-portable.tar.gz"
MACOS_ASSET = "rushdrop-macos-arm64-portable.tar.gz"
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")


def validate_sha256(value: str, label: str) -> str:
    cleaned = value.strip().lower()
    if not SHA256_RE.match(cleaned):
        raise SystemExit(f"Invalid SHA-256 for {label}: {value!r}")
    return cleaned


def parse_sha256sums(path: pathlib.Path) -> dict[str, str]:
    digests: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2:
            continue
        digest = parts[0].strip().lower()
        name = parts[-1].lstrip("*").strip()
        if SHA256_RE.match(digest):
            digests[name] = digest
    return digests


def write_scoop_manifest(version: str, win_sha: str) -> pathlib.Path:
    out_path = REPO_ROOT / "bucket" / "rushdrop.json"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    manifest = {
        "version": version,
        "description": "Fast native Rust + egui cross-platform download manager (No Electron) with IDM-style UI, video floating bar, remote ZIP Range preview, and AI-agent CLI/MCP.",
        "homepage": REPO_URL,
        "license": "GPL-3.0-or-later",
        "architecture": {
            "64bit": {
                "url": f"{REPO_URL}/releases/download/v{version}/{WIN_ASSET}",
                "hash": win_sha,
            }
        },
        "bin": [
            "rushdrop.exe",
            "rushdrop-cli.exe",
            "rushdrop-mcp.exe",
            "rushdrop-nmhost.exe",
        ],
        "shortcuts": [["rushdrop.exe", "RushDrop"]],
        "persist": ["data", "logs", "Downloads"],
        "notes": [
            "Launch rushdrop.exe once to register the Chrome/Edge Native Host (com.rushdrop.bridge) and sync extension files into %LOCALAPPDATA%\\RushDrop\\extension.",
            "Load that stable folder in chrome://extensions or edge://extensions (Developer mode) once; future upgrades only need a quick extension refresh.",
        ],
        "checkver": "github",
        "autoupdate": {
            "architecture": {
                "64bit": {
                    "url": f"{REPO_URL}/releases/download/v$version/{WIN_ASSET}",
                    "hash": {
                        "url": f"{REPO_URL}/releases/download/v$version/SHA256SUMS.txt",
                        "regex": "$sha256\\s+$basename",
                    },
                }
            }
        },
    }
    out_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return out_path


def write_homebrew_formula(version: str, macos_sha: str, linux_sha: str) -> pathlib.Path:
    out_path = REPO_ROOT / "Formula" / "rushdrop.rb"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    content = f'''class Rushdrop < Formula
  desc "Fast native Rust + egui download manager with video floating bar and AI-agent CLI/MCP"
  homepage "{REPO_URL}"
  version "{version}"
  license "GPL-3.0-or-later"

  on_macos do
    on_arm do
      url "{REPO_URL}/releases/download/v{version}/{MACOS_ASSET}"
      sha256 "{macos_sha}"
    end
  end

  on_linux do
    on_intel do
      url "{REPO_URL}/releases/download/v{version}/{LINUX_ASSET}"
      sha256 "{linux_sha}"
    end
  end

  def install
    libexec.install Dir["*"]
    %w[rushdrop rushdrop-cli rushdrop-mcp rushdrop-nmhost].each do |bin_name|
      bin.write_exec_script libexec/bin_name
    end
  end

  def caveats
    <<~EOS
      Launch `rushdrop` once to register com.rushdrop.bridge and sync the MV3 browser extension into:
        macOS: ~/Library/Application Support/RushDrop/extension
        Linux: $XDG_DATA_HOME/rushdrop/extension (default ~/.local/share/rushdrop/extension)
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/rushdrop-cli --version")
  end
end
'''
    out_path.write_text(content, encoding="utf-8")
    return out_path


def write_winget_manifests(version: str, win_sha: str, clean_old: bool) -> pathlib.Path:
    pkg_root = REPO_ROOT / "packaging" / "winget" / "manifests" / "n" / "northwaterzuma" / "RushDrop"
    if clean_old and pkg_root.exists():
        for child in pkg_root.iterdir():
            if child.is_dir() and child.name != version:
                shutil.rmtree(child)
    out_dir = pkg_root / version
    out_dir.mkdir(parents=True, exist_ok=True)
    win_sha_upper = win_sha.upper()
    url = f"{REPO_URL}/releases/download/v{version}/{WIN_ASSET}"

    version_yaml = f"""# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.1.6.0.schema.json
PackageIdentifier: northwaterzuma.RushDrop
PackageVersion: {version}
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.6.0
"""

    installer_yaml = f"""# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.1.6.0.schema.json
PackageIdentifier: northwaterzuma.RushDrop
PackageVersion: {version}
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
  - RelativeFilePath: rushdrop.exe
    PortableCommandAlias: rushdrop
  - RelativeFilePath: rushdrop-cli.exe
    PortableCommandAlias: rushdrop-cli
ReleaseDate: 2026-12-20
Installers:
  - Architecture: x64
    InstallerUrl: {url}
    InstallerSha256: {win_sha_upper}
ManifestType: installer
ManifestVersion: 1.6.0
"""

    locale_en = f"""# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.1.6.0.schema.json
PackageIdentifier: northwaterzuma.RushDrop
PackageVersion: {version}
PackageLocale: en-US
Publisher: northwaterzuma
PublisherUrl: {REPO_URL}
PublisherSupportUrl: {REPO_URL}/issues
PackageName: RushDrop
PackageUrl: {REPO_URL}
License: GPL-3.0-or-later
LicenseUrl: {REPO_URL}/blob/main/LICENSE
ShortDescription: Fast native Rust + egui cross-platform download manager with CLI and MCP
Description: >-
  RushDrop is a native Rust + egui download manager with no embedded browser (~113 MB RAM),
  featuring IDM-style multi-segment HTTP/FTP downloads, browser video floating bar with quality
  selection, remote ZIP Range preview, socks5h remote DNS support, and 1:1 CLI + MCP control.
ReleaseNotesUrl: {REPO_URL}/releases/tag/v{version}
Tags:
  - download-manager
  - downloader
  - rust
  - egui
  - yt-dlp
  - mcp
ManifestType: defaultLocale
ManifestVersion: 1.6.0
"""

    locale_zh = f"""# yaml-language-server: $schema=https://aka.ms/winget-manifest.locale.1.6.0.schema.json
PackageIdentifier: northwaterzuma.RushDrop
PackageVersion: {version}
PackageLocale: zh-CN
Publisher: northwaterzuma
PublisherUrl: {REPO_URL}
PublisherSupportUrl: {REPO_URL}/issues
PackageName: RushDrop
PackageUrl: {REPO_URL}
License: GPL-3.0-or-later
LicenseUrl: {REPO_URL}/blob/main/LICENSE
ShortDescription: 纯 Rust + egui 原生跨平台高速下载管理器，支持视频悬浮条与 AI Agent CLI/MCP
ReleaseNotesUrl: {REPO_URL}/releases/tag/v{version}
Tags:
  - 下载器
  - 下载管理
  - rust
  - egui
  - yt-dlp
  - mcp
ManifestType: locale
ManifestVersion: 1.6.0
"""

    (out_dir / "northwaterzuma.RushDrop.yaml").write_text(version_yaml, encoding="utf-8")
    (out_dir / "northwaterzuma.RushDrop.installer.yaml").write_text(installer_yaml, encoding="utf-8")
    (out_dir / "northwaterzuma.RushDrop.locale.en-US.yaml").write_text(locale_en, encoding="utf-8")
    (out_dir / "northwaterzuma.RushDrop.locale.zh-CN.yaml").write_text(locale_zh, encoding="utf-8")
    return out_dir


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release version without leading 'v', e.g. 0.7.1")
    parser.add_argument("--sha256sums", type=pathlib.Path, help="Path to SHA256SUMS.txt from GitHub Release")
    parser.add_argument("--win-sha", help="SHA-256 of rushdrop-win64-portable.zip")
    parser.add_argument("--linux-sha", help="SHA-256 of rushdrop-linux-x86_64-portable.tar.gz")
    parser.add_argument("--macos-sha", help="SHA-256 of rushdrop-macos-arm64-portable.tar.gz")
    parser.add_argument("--keep-old-winget", action="store_true", help="Do not delete older Winget version directories")
    args = parser.parse_args()

    version = args.version.strip().lstrip("v")
    if not re.match(r"^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$", version):
        raise SystemExit(f"Invalid semantic version: {version!r}")

    parsed = parse_sha256sums(args.sha256sums) if args.sha256sums else {}
    win_sha = validate_sha256(args.win_sha or parsed.get(WIN_ASSET, ""), WIN_ASSET)
    linux_sha = validate_sha256(args.linux_sha or parsed.get(LINUX_ASSET, ""), LINUX_ASSET)
    macos_sha = validate_sha256(args.macos_sha or parsed.get(MACOS_ASSET, ""), MACOS_ASSET)

    scoop_path = write_scoop_manifest(version, win_sha)
    brew_path = write_homebrew_formula(version, macos_sha, linux_sha)
    winget_dir = write_winget_manifests(version, win_sha, clean_old=not args.keep_old_winget)
    print(f"Updated manifests for v{version}:")
    print(f"  Scoop:    {scoop_path}")
    print(f"  Homebrew: {brew_path}")
    print(f"  Winget:   {winget_dir}")


if __name__ == "__main__":
    main()
