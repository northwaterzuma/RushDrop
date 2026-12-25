#!/usr/bin/env python3
"""
Shift-Left static contract & boundary verifier (runs in <1s inside CI offline gate).
Prevents:
1. Companion binaries (`rushdrop-cli`, `rushdrop-nmhost`, `rushdrop-mcp`) re-coupling to `mdm-app` (GUI/TLS bloat).
2. `[profile.release]` optimization flags (`lto`, `strip`, `panic = "abort"`) drifting or disappearing.
3. `.github/workflows/release.yml` artifact/SHA256SUMS/publish-files mismatches.
4. `docker/Dockerfile.nas` drifting from `COMPONENT_LOCK.json` executable paths.
"""

from __future__ import annotations

import pathlib
import re
import sys

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent


def parse_toml_section(text: str, section_header: str) -> str:
    lines = text.splitlines()
    collecting = False
    out: list[str] = []
    target = f"[{section_header}]"
    for line in lines:
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            if stripped == target:
                collecting = True
                continue
            if collecting:
                break
        if collecting:
            out.append(line)
    return "\n".join(out)


def check_companion_crate_decoupling(errors: list[str]) -> None:
    for crate in ("cli", "nmhost", "mcp"):
        cargo_path = REPO_ROOT / "crates" / crate / "Cargo.toml"
        text = cargo_path.read_text(encoding="utf-8")
        deps = parse_toml_section(text, "dependencies")
        if re.search(r"(?m)^\s*mdm-app\b", deps):
            errors.append(
                f"crates/{crate}/Cargo.toml must not depend on `mdm-app` in [dependencies] "
                "(only allowed in [dev-dependencies] to keep helper binaries lightweight)."
            )


def check_root_release_profile(errors: list[str]) -> None:
    text = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    pkg = parse_toml_section(text, "workspace.package")
    if not re.search(r'(?m)^\s*version\s*=\s*"\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?"\s*$', pkg):
        errors.append("Root Cargo.toml [workspace.package] is missing a valid semver `version`.")
    rel = parse_toml_section(text, "profile.release")
    for required in ("lto", "strip", "panic"):
        if not re.search(rf"(?m)^\s*{required}\s*=", rel):
            errors.append(f"Root Cargo.toml [profile.release] is missing `{required}` setting.")


def check_dockerfile_ssot(errors: list[str]) -> None:
    dockerfile = (REPO_ROOT / "docker" / "Dockerfile.nas").read_text(encoding="utf-8")
    if "COMPONENT_LOCK.json" not in dockerfile or "relative_executable" not in dockerfile:
        errors.append(
            "docker/Dockerfile.nas must derive component chmod targets from COMPONENT_LOCK.json "
            "`relative_executable` instead of hardcoding component binary filenames."
        )


def check_release_workflow_symmetry(errors: list[str]) -> None:
    wf = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")

    # Collect uploaded platform archives (.zip / .tar.gz) from build-* upload steps
    uploaded_archives: set[str] = set()
    for match in re.finditer(r"dist/(rushdrop-[a-z0-9_.-]+\.(?:zip|tar\.gz))", wf):
        uploaded_archives.add(match.group(1))

    sha_line_match = re.search(r"(?m)^\s*sha256sum\s+(.+?)\s*>\s*SHA256SUMS\.txt\s*$", wf)
    if not sha_line_match:
        errors.append(".github/workflows/release.yml is missing `sha256sum ... > SHA256SUMS.txt`.")
        return
    sha_files = set(sha_line_match.group(1).split())

    publish_block_match = re.search(r"(?ms)uses:\s*softprops/action-gh-release@v2.*?files:\s*\|\n((?:\s+dist/[^\n]+\n)+)", wf)
    if not publish_block_match:
        errors.append(".github/workflows/release.yml is missing Publish to GitHub Release `files:` block.")
        return
    publish_files = {
        line.strip().removeprefix("dist/")
        for line in publish_block_match.group(1).splitlines()
        if line.strip().startswith("dist/")
    }

    missing_in_sha = sorted(uploaded_archives - sha_files)
    if missing_in_sha:
        errors.append(f"Release archives missing from SHA256SUMS.txt: {missing_in_sha}")

    missing_in_publish = sorted(uploaded_archives - publish_files)
    if missing_in_publish:
        errors.append(f"Release archives missing from GitHub Release files list: {missing_in_publish}")

    extra_in_sha = sorted(sha_files - publish_files)
    if extra_in_sha:
        errors.append(f"Files hashed in SHA256SUMS.txt but missing from Release files list: {extra_in_sha}")


def main() -> int:
    errors: list[str] = []
    check_companion_crate_decoupling(errors)
    check_root_release_profile(errors)
    check_dockerfile_ssot(errors)
    check_release_workflow_symmetry(errors)
    if errors:
        print("RELEASE_CONTRACT_CHECK_FAILED:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1
    print("RELEASE_CONTRACT_CHECK_OK crates=3 release_symmetry=ok dockerfile_ssot=ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
