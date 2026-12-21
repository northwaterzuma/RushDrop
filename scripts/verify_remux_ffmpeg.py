#!/usr/bin/env python3
"""Verify minimal remux-only FFmpeg + ffprobe builds across Windows, Linux, and macOS."""

from __future__ import annotations

import argparse
import base64
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

# 1s 64x64 pure-blue H.264 Annex-B (220 B) and 1s silent mono AAC-LC ADTS (512 B)
SAMPLE_H264_B64 = (
    "AAAAAWdCwBSMaEJMBAeEQjUAAAABaM48gAAAAAFluAAECeIxQABE7jgACF9HAAEAOTk5OuuuuuuuupK668"
    "AAAAABYeAAfkCeEYAAAAABYeAAvkD+EYAAAAABYeAA/kBXhGAAAAABYeABPkBvhGAAAAABZ0LAFIxoQkwE"
    "B4RCNQAAAAFozjyAAAAAAWW4AAYJ4jFAAETuOAAIX0cAAQA5OTk666666666krrrwAAAAAFh4AB+QP4RgA"
    "AAAAFh4AC+QFeEYAAAAAFh4AD+QG+EYAAAAAFh4AE+QHeEYA=="
)
SAMPLE_AAC_B64 = (
    "//FQQAOf/N4CAExhdmM2My4yNC4xMDAAAABADv/xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB/"
    "/xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8"
    "AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8V"
    "BAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAA"
    "IAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQA"
    "F//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH"
    "//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/"
    "wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//xUEABf/wAACAH//FQQAF//AAAIAf/8VBAAX/8AAAgB//x"
    "UEABf/wAACAH//FQQAF//AAAIAc="
)

REQUIRED_MUXERS = {"mp4", "matroska", "webm", "mpegts", "ipod", "flv", "ogg", "mp3", "flac"}
REQUIRED_DEMUXERS = {"mov", "matroska", "hls", "mpegts", "flv", "aac", "mp3", "ogg", "flac"}
REQUIRED_PROTOCOLS = {"file", "pipe", "http", "https", "tls", "crypto", "httpproxy"}
REQUIRED_BSFS = {"aac_adtstoasc", "h264_mp4toannexb", "hevc_mp4toannexb", "vp9_superframe", "av1_frame_merge"}

WINDOWS_SYSTEM_DLLS = {
    "advapi32.dll",
    "bcrypt.dll",
    "cfgmgr32.dll",
    "comctl32.dll",
    "crypt32.dll",
    "gdi32.dll",
    "imm32.dll",
    "iphlpapi.dll",
    "kernel32.dll",
    "msvcrt.dll",
    "ncrypt.dll",
    "ntdll.dll",
    "ole32.dll",
    "oleaut32.dll",
    "psapi.dll",
    "rpcrt4.dll",
    "secur32.dll",
    "setupapi.dll",
    "shell32.dll",
    "shlwapi.dll",
    "ucrtbase.dll",
    "user32.dll",
    "userenv.dll",
    "version.dll",
    "winmm.dll",
    "wldap32.dll",
    "ws2_32.dll",
}


def run_cmd(cmd: list[str]) -> str:
    res = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30)
    if res.returncode != 0:
        raise AssertionError(f"Command failed ({res.returncode}): {cmd}\nstderr={res.stderr}\nstdout={res.stdout}")
    return res.stdout


def parse_capability_names(output: str, pattern: str) -> set[str]:
    names: set[str] = set()
    rx = re.compile(pattern)
    in_table = False
    for line in output.splitlines():
        if line.strip().startswith("--"):
            in_table = True
            continue
        if not in_table:
            continue
        m = rx.match(line)
        if m:
            for tok in m.group(1).split(","):
                tok = tok.strip()
                if tok:
                    names.add(tok)
    return names


def parse_list_after_header(output: str, header_substr: str) -> set[str]:
    items: set[str] = set()
    active = False
    for line in output.splitlines():
        if header_substr in line:
            active = True
            continue
        if active:
            s = line.strip()
            if not s or s.endswith(":"):
                if items:
                    break
                continue
            items.add(s)
    return items


def parse_pe_imports(exe_path: Path) -> list[str]:
    data = exe_path.read_bytes()
    e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
    if data[e_lfanew : e_lfanew + 4] != b"PE\x00\x00":
        raise AssertionError(f"Not a valid PE file: {exe_path}")
    num_sec = struct.unpack_from("<H", data, e_lfanew + 6)[0]
    opt_size = struct.unpack_from("<H", data, e_lfanew + 20)[0]
    opt_off = e_lfanew + 24
    magic = struct.unpack_from("<H", data, opt_off)[0]
    is_pe64 = magic == 0x20B
    dd_off = opt_off + (112 if is_pe64 else 96)
    imp_rva, _ = struct.unpack_from("<II", data, dd_off + 8)
    if imp_rva == 0:
        return []

    sec_off = opt_off + opt_size
    sections = []
    for i in range(num_sec):
        s = sec_off + i * 40
        vsize, vrva, rsize, rptr = struct.unpack_from("<IIII", data, s + 8)
        sections.append((vrva, vsize, rptr, rsize))

    def rva_to_off(rva: int) -> int | None:
        for vrva, vsize, rptr, rsize in sections:
            if vrva <= rva < vrva + max(vsize, rsize):
                return rptr + (rva - vrva)
        return None

    imp_off = rva_to_off(imp_rva)
    if imp_off is None:
        return []

    dlls: list[str] = []
    pos = imp_off
    while pos + 20 <= len(data):
        orig_first, _, _, name_rva, first_thunk = struct.unpack_from("<IIIII", data, pos)
        if orig_first == 0 and name_rva == 0 and first_thunk == 0:
            break
        noff = rva_to_off(name_rva)
        if noff is not None:
            end = data.find(b"\x00", noff)
            dlls.append(data[noff:end].decode("ascii", errors="replace"))
        pos += 20
    return dlls


def check_dynamic_libs(bin_path: Path) -> None:
    if sys.platform == "win32":
        dlls = parse_pe_imports(bin_path)
        bad = [
            d
            for d in dlls
            if d.lower() not in WINDOWS_SYSTEM_DLLS and not d.lower().startswith("api-ms-win-")
        ]
        if bad:
            raise AssertionError(f"Non-system DLL imports in {bin_path.name}: {bad} (all={dlls})")
        print(f"DEPS_OK windows {bin_path.name}: {len(dlls)} system DLL(s)")
    elif sys.platform == "darwin":
        out = run_cmd(["otool", "-L", str(bin_path)])
        bad = []
        for line in out.splitlines()[1:]:
            dep = line.strip().split(" ", 1)[0]
            if not dep:
                continue
            if not (dep.startswith("/usr/lib/") or dep.startswith("/System/Library/")):
                bad.append(dep)
        if bad:
            raise AssertionError(f"Non-system dylib dependencies in {bin_path.name}: {bad}")
        print(f"DEPS_OK macos {bin_path.name}")
    else:
        out = run_cmd(["ldd", str(bin_path)])
        if "not found" in out:
            raise AssertionError(f"Missing shared libraries for {bin_path.name}:\n{out}")
        print(f"DEPS_OK linux {bin_path.name}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("ffmpeg_dir", help="Directory containing ffmpeg and ffprobe executables")
    parser.add_argument("--allow-full-ffmpeg", action="store_true", help="Skip size & zero-codec checks")
    parser.add_argument("--max-dir-mb", type=float, default=25.0, help="Maximum allowed directory size in MB")
    args = parser.parse_args()

    ff_dir = Path(args.ffmpeg_dir).resolve()
    suffix = ".exe" if os.name == "nt" else ""
    ffmpeg = ff_dir / f"ffmpeg{suffix}"
    ffprobe = ff_dir / f"ffprobe{suffix}"
    if not ffmpeg.is_file() or not ffprobe.is_file():
        raise AssertionError(f"Missing ffmpeg/ffprobe in {ff_dir}")

    # 1. Version & directory size
    ver_ff = run_cmd([str(ffmpeg), "-version"]).splitlines()[0]
    ver_fp = run_cmd([str(ffprobe), "-version"]).splitlines()[0]
    total_bytes = sum(p.stat().st_size for p in ff_dir.rglob("*") if p.is_file())
    total_mb = total_bytes / (1024 * 1024)
    print(f"VERSION ffmpeg={ver_ff}")
    print(f"VERSION ffprobe={ver_fp}")
    print(f"DIR_SIZE bytes={total_bytes} MB={total_mb:.2f}")
    if not args.allow_full_ffmpeg and total_mb >= args.max_dir_mb:
        raise AssertionError(f"ffmpeg dir too large: {total_mb:.2f} MB >= {args.max_dir_mb:.2f} MB")

    # 2. Capabilities
    mux_out = run_cmd([str(ffmpeg), "-hide_banner", "-muxers"])
    demux_out = run_cmd([str(ffmpeg), "-hide_banner", "-demuxers"])
    proto_out = run_cmd([str(ffmpeg), "-hide_banner", "-protocols"])
    bsf_out = run_cmd([str(ffmpeg), "-hide_banner", "-bsfs"])

    muxers = parse_capability_names(mux_out, r"^\s*[D ][E ][d ]\s+([^\s]+)\s+")
    demuxers = parse_capability_names(demux_out, r"^\s*[D ][E ][d ]\s+([^\s]+)\s+")
    protocols = parse_list_after_header(proto_out, "Input:") | parse_list_after_header(proto_out, "Output:")
    bsfs = {l.strip() for l in bsf_out.splitlines() if l.strip() and not l.strip().endswith(":")}

    for label, required, actual in [
        ("muxers", REQUIRED_MUXERS, muxers),
        ("demuxers", REQUIRED_DEMUXERS, demuxers),
        ("protocols", REQUIRED_PROTOCOLS, protocols),
        ("bsfs", REQUIRED_BSFS, bsfs),
    ]:
        missing = sorted(required - actual)
        if missing:
            raise AssertionError(f"Missing required {label}: {missing}")
    if not args.allow_full_ffmpeg:
        buildconf_out = run_cmd([str(ffmpeg), "-hide_banner", "-buildconf"])
        if "--enable-parsers" not in buildconf_out:
            raise AssertionError("Expected --enable-parsers in ffmpeg -buildconf")
    print(f"CAPABILITIES_OK muxers={len(muxers)} demuxers={len(demuxers)} protocols={len(protocols)} bsfs={len(bsfs)}")

    # 3. Codec assertion (zero encoders; only minimal aac probe decoder allowed for ADTS/HLS)
    if not args.allow_full_ffmpeg:
        enc_out = run_cmd([str(ffmpeg), "-hide_banner", "-encoders"])
        dec_out = run_cmd([str(ffmpeg), "-hide_banner", "-decoders"])
        enc_codecs = parse_capability_names(enc_out, r"^\s*[VAS][F.][S.][X.][B.][D.]\s+([^\s]+)\s+")
        dec_codecs = parse_capability_names(dec_out, r"^\s*[VAS][F.][S.][X.][B.][D.]\s+([^\s]+)\s+")
        extra_dec = dec_codecs - {"aac"}
        if enc_codecs or extra_dec:
            raise AssertionError(
                f"Expected zero encoders and only aac probe decoder in remux build, found encoders={sorted(enc_codecs)[:10]} extra_decoders={sorted(extra_dec)[:10]}"
            )
        print(f"REMUX_CODECS_OK encoders=0 decoders={sorted(dec_codecs)}")

    # 4. Real lossless remux (MP4 -> MKV -> MPEG-TS) + ffprobe inspection
    tmp = Path(tempfile.mkdtemp(prefix="rd_remux_"))
    try:
        v_in = tmp / "v.h264"
        a_in = tmp / "a.aac"
        mp4 = tmp / "merged.mp4"
        mkv = tmp / "merged.mkv"
        ts = tmp / "merged.ts"
        v_in.write_bytes(base64.b64decode(SAMPLE_H264_B64))
        a_in.write_bytes(base64.b64decode(SAMPLE_AAC_B64))

        run_cmd([str(ffmpeg), "-y", "-v", "error", "-f", "h264", "-i", str(v_in), "-f", "aac", "-i", str(a_in), "-c", "copy", "-bsf:a", "aac_adtstoasc", str(mp4)])
        run_cmd([str(ffmpeg), "-y", "-v", "error", "-i", str(mp4), "-c", "copy", str(mkv)])
        run_cmd([str(ffmpeg), "-y", "-v", "error", "-i", str(mp4), "-c", "copy", "-bsf:v", "h264_mp4toannexb", "-f", "mpegts", str(ts)])

        for out_file in (mp4, mkv, ts):
            types = {
                l.strip()
                for l in run_cmd([str(ffprobe), "-v", "error", "-show_entries", "stream=codec_type", "-of", "csv=p=0", str(out_file)]).splitlines()
                if l.strip()
            }
            if types != {"video", "audio"}:
                raise AssertionError(f"Expected video+audio in {out_file.name}, got {types}")
            print(f"REMUX_PROBE_OK {out_file.name} bytes={out_file.stat().st_size} types={sorted(types)}")
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    # 5. Dynamic library hygiene
    if not args.allow_full_ffmpeg:
        check_dynamic_libs(ffmpeg)
        check_dynamic_libs(ffprobe)

    print("ALL_REMUX_FFMPEG_CHECKS_PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
