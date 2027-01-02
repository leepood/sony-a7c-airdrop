#!/usr/bin/env python3
"""Pure-Python + Clang/LLD builder for AirDrop.mod (SMOD v2 for Sony ILCE-7C FW 2.00).

Runs inside the existing `a7c-airdrop-builder` Docker container (uses clang + ld.lld,
NO Zig or pyelftools required!).
"""
from __future__ import annotations

import hashlib
import struct
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT_DIR = HERE / "build"
OUT_MOD = OUT_DIR / "AirDrop.mod"
REF_LAYOUT = HERE / "reference_layout_a7c200.txt"

sys.path.insert(0, str(HERE))
import pack_smod as ps  # noqa: E402

CLANG_FLAGS = [
    "-target", "thumbv7-none-eabi",
    "-mthumb",
    "-mcpu=cortex-a5",
    "-mfpu=vfpv3-d16",
    "-mfloat-abi=softfp",
    "-Os",
    "-ffreestanding",
    "-fno-builtin",
    "-fno-stack-protector",
    "-fomit-frame-pointer",
    "-fPIE",
    "-fvisibility=hidden",
    "-Wall",
    "-Wextra",
    "-Wno-unused-function",
]


def run(cmd: list[str]) -> None:
    print("$", " ".join(cmd), flush=True)
    p = subprocess.run(cmd, capture_output=True, text=True)
    if p.stdout:
        print(p.stdout, end="")
    if p.stderr:
        print(p.stderr, file=sys.stderr, end="")
    if p.returncode != 0:
        raise SystemExit(p.returncode)


def main() -> int:
    pack_only = "--pack-only" in sys.argv[1:]
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    objs = {
        "main": (HERE / "a7c_airdrop_mod.c", OUT_DIR / "a7c_airdrop_mod.o"),
        "div": (HERE / "div.c", OUT_DIR / "div.o"),
        "hooks": (HERE / "a7c_hooks.S", OUT_DIR / "a7c_hooks.o"),
        "bssaddr": (HERE / "bssaddr.c", OUT_DIR / "bssaddr.o"),
    }

    elf_path = OUT_DIR / "a7c_airdrop_mod.elf"
    if not pack_only:
        for key, (src, obj) in objs.items():
            cmd = ["clang", *CLANG_FLAGS, "-I", str(HERE), "-c", str(src), "-o", str(obj)]
            run(cmd)

        link_cmd = [
            "ld.lld",
            "-T", str(HERE / "mod_v2.ld"),
            "--no-gc-sections",
            "-e", "a7c_airdrop_on",
            "--build-id=none",
            "-o", str(elf_path),
            str(objs["main"][1]),
            str(objs["div"][1]),
            str(objs["hooks"][1]),
            str(objs["bssaddr"][1]),
        ]
        run(link_cmd)

    elf_bytes = elf_path.read_bytes()
    _addr, code, syms = ps.extract_elf_text(elf_bytes, expected_code_addr=0)

    onsym = syms.get("a7c_airdrop_on")
    offsym = syms.get("a7c_airdrop_off")
    ev_off = syms.get("a7c_event_tramp")
    fs_off = syms.get("a7c_fsys_tramp")
    if None in (onsym, offsym, ev_off, fs_off):
        raise SystemExit(f"Missing expected symbols in linked ELF: {syms}")

    print(
        f"Linked ELF: code={len(code)} B, on={hex(onsym)}, off={hex(offsym)}, "
        f"ev_tramp={hex(ev_off)}, fs_tramp={hex(fs_off)}"
    )

    hook_defs = [
        (0x0659A0C8, bytes.fromhex("0d461646fff76cff"), ev_off),
        (0x04B15422, bytes.fromhex("2b4602af364e2246cdf80080"), fs_off),
    ]
    hooks = []
    for target, orig, entry_off in hook_defs:
        if target % 4 == 0 and len(orig) == 8:
            tmpl = bytes.fromhex("dff800f0") + struct.pack("<I", entry_off)
            fix = 4
        else:
            tmpl, fix = ps.thumb_abs_template(target, entry_off, len(orig))
        hooks.append((target, orig, tmpl, fix))
        print(f"  hook {hex(target)}: fix={fix} tmpl={tmpl.hex()}")

    layout = ps.read_layout(REF_LAYOUT)
    libnames = ["libObj.so", "libInfraFsys.so"]
    data_word_offs = {o for o, _reg in ps.data_words(elf_bytes)}
    rel_words = []
    for value, libname in (
        (0x06599FA9, "libObj.so"),
        (0x0659A0D1, "libObj.so"),
        (0x04B1542F, "libInfraFsys.so"),
    ):
        packed_val = struct.pack("<I", value)
        matches = [o for o in data_word_offs if code[o : o + 4] == packed_val]
        if len(matches) != 1 or (matches[0] % 4) != 0:
            raise SystemExit(f"Reloc literal not found, unaligned, or ambiguous: {hex(value)} -> {matches}")
        off = matches[0]
        assert (off % 4) == 0, f"unaligned reloc offset {hex(off)}"
        rel_words.append(off | (libnames.index(libname) << 24))

    rlc = struct.pack("<IHH", ps.RELOC_MAGIC, len(libnames), len(rel_words))
    for name in libnames:
        lo, hi = layout[name]
        rlc += struct.pack("<II24s", lo, hi, name.encode("ascii"))
    for w in rel_words:
        rlc += struct.pack("<I", w)
    rlc += struct.pack("<I", ps.fnv1a_32(rlc))

    expected_flags = ps.FLAG_RELOC | ps.FLAG_AUTO_ON
    blob = ps.pack_smod_v2(
        "AirDrop",
        code,
        on_off=onsym,
        off_off=offsym,
        bss_size=0x18000,
        hooks=hooks,
        flags=expected_flags,
    ) + rlc

    OUT_MOD.write_bytes(blob)
    verify_smod_blob(blob, onsym, offsym, ev_off, fs_off)
    sha = hashlib.sha256(blob).hexdigest()
    print(f"SUCCESS & VERIFIED: {OUT_MOD} ({len(blob)} B, sha256={sha})")
    return 0


def verify_smod_blob(blob: bytes, onsym: int, offsym: int, ev_off: int, fs_off: int) -> None:
    magic, ver, flags, raw_name, code_len, code_crc, bss_sz, on_off, off_off, nhooks = (
        struct.unpack_from("<III32s6I", blob, 0)
    )
    assert magic == ps.SMOD_MAGIC, f"bad magic {hex(magic)}"
    assert ver == 2, f"bad version {ver}"
    assert flags == (ps.FLAG_RELOC | ps.FLAG_AUTO_ON), f"unexpected flags {hex(flags)}"
    assert raw_name.split(b"\x00", 1)[0] == b"AirDrop"
    assert bss_sz == 0x18000
    assert on_off == onsym and (on_off & 1) == 1
    assert off_off == offsym and (off_off & 1) == 1
    assert nhooks == 2

    off = 68
    expected_hooks = [(0x0659A0C8, 8, 4, ev_off), (0x04B15422, 12, 6, fs_off)]
    for exp_t, exp_len, exp_fix, exp_sym in expected_hooks:
        t, hlen, hfix, orig, tmpl = struct.unpack_from("<IBB2x16s16s", blob, off)
        off += 40
        assert (t, hlen, hfix) == (exp_t, exp_len, exp_fix), f"hook mismatch at {hex(t)}"
        patched_off = struct.unpack_from("<I", tmpl, hfix)[0]
        assert patched_off == exp_sym, f"hook entry {hex(patched_off)} != {hex(exp_sym)}"

    code = blob[off : off + code_len]
    assert len(code) == code_len
    assert ps.fnv1a_32(code) == code_crc, "code FNV-1a mismatch"
    off += code_len

    rlc = blob[off:]
    rmagic, nlibs, nwords = struct.unpack_from("<IHH", rlc, 0)
    assert (rmagic, nlibs, nwords) == (ps.RELOC_MAGIC, 2, 3)
    rcrc_stored = struct.unpack_from("<I", rlc, len(rlc) - 4)[0]
    rcrc_calc = ps.fnv1a_32(rlc[:-4])
    assert rcrc_stored == rcrc_calc, "RLC1 CRC mismatch"
    words_off = 8 + nlibs * 32
    expected_vals = [0x06599FA9, 0x0659A0D1, 0x04B1542F]
    for idx, exp_val in enumerate(expected_vals):
        w = struct.unpack_from("<I", rlc, words_off + idx * 4)[0]
        code_off = w & 0x00FFFFFF
        actual_val = struct.unpack_from("<I", code, code_off)[0]
        assert actual_val == exp_val, f"reloc[{idx}] {hex(actual_val)} != {hex(exp_val)}"
    print("  [verify] SMOD v2 header, hooks, FNV-1a, and RLC1 relocation table: ALL PASS")


if __name__ == "__main__":
    raise SystemExit(main())
