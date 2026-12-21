#!/usr/bin/env python3
"""Repository privacy guardrail: blocks local user paths, session IDs, and real test video URLs."""

from __future__ import annotations

import base64
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

SKIP_PREFIXES = (
    "docs/agent-spec/",
    "assets/",
)
SKIP_FILES = {
    "scripts/check_repo_privacy.py",
}
BINARY_EXTS = {
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".ico",
    ".icns",
    ".webp",
    ".zip",
    ".gz",
    ".tar",
    ".pdf",
    ".woff",
    ".woff2",
    ".ttf",
    ".otf",
    ".exe",
    ".dll",
    ".so",
    ".dylib",
    ".bin",
}

# Encoded tokens avoid embedding real test URLs/IDs in plaintext inside the guardrail script itself.
BLOCKED_SUBSTRINGS_B64 = [
    ("blocked adult site domain", "bWlzc2F2"),
    ("blocked adult test code 1", "ZGFzZC00NzY="),
    ("blocked adult test code 2", "ZnRrZC0wMzA="),
    ("blocked adult test code 3", "YXVrZy01Mzc="),
    ("blocked stream CDN host", "c3Vycml0LmNvbQ=="),
    ("blocked local typo path", "ZG93bG9hZCB0ZXN0"),
    ("blocked legacy workspace name", "V29ya0J1ZGR5"),
    ("blocked session UUID", "NDBlYjc5MDctNmI5Yy00NDg3LWE3NTAtNWQzYzJhYjI0ZGY4"),
    ("blocked video id 1", "bDdzQ0wzZ2VGMFU="),
    ("blocked video id 2", "ekVZYlMyRHVHUTQ="),
    ("blocked video id 3", "TGZRdVRCbVc0UlU="),
    ("blocked video id 4", "ZVNFNW1tQjVsMms="),
    ("blocked video id 5", "OEd6N1pyYVZFcUk="),
    ("blocked video id 6", "ZHBXLVl6dUNLQUE="),
    ("blocked bili id 1", "QlYxY2NrWHpyRW85"),
    ("blocked bili id 2", "QlYxUVdVeHphRXhK"),
    ("blocked shortlink id", "QVhUaDJFV2s="),
    ("blocked weibo numeric id", "NTM2NDU5NjY4NTYwMjg1OQ=="),
    ("blocked local workspace dir", "ZzIwMjd3b3Jr"),
    ("blocked local github dir", "MDBnaXRodWI="),
    ("blocked legacy temp repo name", "d2JoeTRmYWxzaHYx"),
]

REGEX_RULES = [
    (
        "real Windows user profile path",
        re.compile(r"(?i)\bC:(?:\\|\\\\|/)+Users(?:\\|\\\\|/)+(?!demo\b|test\b|runner\b|username\b|your_name\b)[A-Za-z0-9._-]+"),
    ),
    (
        "local workspace root path",
        re.compile(
            r"(?i)\bC:(?:\\|\\\\|/)+(?:"
            + base64.b64decode("MDBnaXRodWI=").decode("utf-8")
            + "|"
            + base64.b64decode("ZzIwMjd3b3Jr").decode("utf-8")
            + r")\b"
        ),
    ),
    (
        "local agent brain/scratch path",
        re.compile(r"(?i)\.gemini(?:\\|\\\\|/)+antigravity(?:\\|\\\\|/)+brain"),
    ),
]


def main() -> int:
    blocked = [(label, base64.b64decode(tok).decode("utf-8").lower()) for label, tok in BLOCKED_SUBSTRINGS_B64]
    proc = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=ROOT,
        capture_output=True,
        check=True,
    )
    rel_paths = [p.decode("utf-8", errors="ignore") for p in proc.stdout.split(b"\0") if p]

    violations: list[str] = []
    for rel in rel_paths:
        norm = rel.replace("\\", "/")
        if norm in SKIP_FILES or any(norm.startswith(pref) for pref in SKIP_PREFIXES):
            continue
        fp = ROOT / norm
        if not fp.is_file() or fp.suffix.lower() in BINARY_EXTS:
            continue
        raw = fp.read_bytes()
        if b"\x00" in raw[:4096]:
            continue
        text = raw.decode("utf-8", errors="ignore")
        for lineno, line in enumerate(text.splitlines(), 1):
            low = line.lower()
            for label, needle in blocked:
                if needle in low:
                    violations.append(f"{norm}:{lineno}: matched {label}")
            for label, rx in REGEX_RULES:
                if rx.search(line):
                    violations.append(f"{norm}:{lineno}: matched {label}")

    if violations:
        print(f"PRIVACY_GUARD_FAILED ({len(violations)} violation(s)):", file=sys.stderr)
        for v in violations[:50]:
            print(f"  {v}", file=sys.stderr)
        return 1

    print(f"PRIVACY_GUARD_OK scanned_files={len(rel_paths)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
