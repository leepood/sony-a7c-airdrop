#!/usr/bin/env python3
"""Stage and verify Sony ILCE-7C AirDrop SD-card files (zero firmware writes).

Outputs:
  <target>/mods/AirDrop.mod
  <target>/airdrop/a7c-airdrop

Usage:
  # Build local dist/ folder for drag-and-drop:
  python3 scripts/prepare_sd_airdrop.py

  # Or install directly onto a mounted SD card (preserves all existing files):
  python3 scripts/prepare_sd_airdrop.py --sd-dir /Volumes/Untitled
"""
from __future__ import annotations

import argparse
import hashlib
import os
import struct
import sys
from pathlib import Path

PROJECT_DIR = Path(__file__).resolve().parent.parent
MOD_SRC = PROJECT_DIR / "mod" / "build" / "AirDrop.mod"
BIN_SRC = PROJECT_DIR / "target" / "armv7-unknown-linux-musleabi" / "release" / "a7c-airdrop"
DEFAULT_DIST = PROJECT_DIR / "dist"

# mod/a7c_airdrop_mod.c mounts a 6 MiB tmpfs at /tmp_network/airdrop for binary + log + sock.
MAX_BIN_BYTES = int(5.0 * 1024 * 1024)


def sha256_file(p: Path) -> str:
    h = hashlib.sha256()
    with p.open("rb") as f:
        while chunk := f.read(65536):
            h.update(chunk)
    return h.hexdigest()


def validate_artifacts(mod_path: Path, bin_path: Path) -> None:
    mod_hdr = mod_path.read_bytes()[:8]
    if len(mod_hdr) < 8 or mod_hdr[:4] != b"SMOD":
        raise RuntimeError(f"Invalid AirDrop.mod magic (expected SMOD): {mod_path}")
    mod_ver = struct.unpack_from("<I", mod_hdr, 4)[0]
    if mod_ver != 2:
        raise RuntimeError(f"Unexpected AirDrop.mod SMOD version {mod_ver} (expected 2): {mod_path}")

    bin_size = bin_path.stat().st_size
    if bin_size == 0 or bin_size > MAX_BIN_BYTES:
        raise RuntimeError(
            f"a7c-airdrop size {bin_size:,} B exceeds safe 4 MiB tmpfs budget ({MAX_BIN_BYTES:,} B)"
        )
    with bin_path.open("rb") as f:
        elf_hdr = f.read(20)
    if len(elf_hdr) < 20 or elf_hdr[:4] != b"\x7fELF":
        raise RuntimeError(f"Invalid ELF magic in {bin_path}")
    ei_class, ei_data = elf_hdr[4], elf_hdr[5]
    e_machine = struct.unpack_from("<H", elf_hdr, 18)[0]
    if ei_class != 1 or ei_data != 1 or e_machine != 40:
        raise RuntimeError(
            f"Expected 32-bit little-endian ARM ELF (class=1, data=1, machine=40), "
            f"got class={ei_class}, data={ei_data}, machine={e_machine}"
        )


def copy_and_verify(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    src_hash = sha256_file(src)
    with src.open("rb") as rf, dst.open("wb") as wf:
        while chunk := rf.read(65536):
            wf.write(chunk)
        wf.flush()
        os.fsync(wf.fileno())
    apple_double = dst.parent / f"._{dst.name}"
    if apple_double.exists():
        apple_double.unlink()
    dst_hash = sha256_file(dst)
    if src_hash != dst_hash:
        raise RuntimeError(f"SHA-256 mismatch copying {src} -> {dst}")
    print(f"  [OK] {dst} ({dst.stat().st_size:,} B, sha256={dst_hash[:16]}...)")


def main() -> int:
    ap = argparse.ArgumentParser(description="Package & verify AirDrop.mod + a7c-airdrop for Sony ILCE-7C SD card")
    ap.add_argument("--sd-dir", type=Path, default=None, help="Mounted SD card root (e.g. /Volumes/Untitled)")
    args = ap.parse_args()

    for p in (MOD_SRC, BIN_SRC):
        if not p.is_file():
            print(f"[ERROR] Missing build artifact: {p}", file=sys.stderr)
            return 1

    validate_artifacts(MOD_SRC, BIN_SRC)

    target = args.sd_dir if args.sd_dir is not None else DEFAULT_DIST
    if args.sd_dir is not None and not args.sd_dir.is_dir():
        print(f"[ERROR] SD card directory not found: {args.sd_dir}", file=sys.stderr)
        return 1

    print(f"Staging AirDrop files into: {target}")
    copy_and_verify(MOD_SRC, target / "mods" / "AirDrop.mod")
    copy_and_verify(BIN_SRC, target / "airdrop" / "a7c-airdrop")
    if hasattr(os, "sync"):
        os.sync()

    if args.sd_dir is not None:
        mods_dir = target / "mods"
        existing = sorted(
            p.name for p in mods_dir.glob("*.mod") if not p.name.startswith("._")
        )
        print(f"Existing /mods/*.mod on SD card: {', '.join(existing)}")
        print("\nNext steps:")
        print("  1. Eject the SD card safely (diskutil eject) and insert it into your Sony a7C.")
        print("  2. Pull the battery for ~30s for a clean cold boot, then power on and wait ~15s.")
        print("  3. AirDrop auto-enables on boot (FLAG_AUTO_ON) — you can also toggle it in MENU -> Mods.")
        print("  4. Enter Playback mode, view any photo or video, and press Fn!")
    else:
        print("\nDist folder ready! Copy both 'mods/AirDrop.mod' and 'airdrop/a7c-airdrop' to the SD card root.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
