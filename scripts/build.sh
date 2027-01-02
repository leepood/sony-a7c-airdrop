#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${A7C_BUILDER_IMAGE:-a7c-airdrop-builder}"

if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
  echo "[build] Building Docker toolchain image '$IMAGE'..."
  docker build -f "$ROOT/Dockerfile.build" -t "$IMAGE" "$ROOT"
fi

echo "[build] 1/3 Building static ARMv7 musl Rust engine (a7c-airdrop)..."
docker run --rm \
  -v "$ROOT:/src" \
  -v a7c-cargo-cache:/usr/local/cargo/registry \
  -v a7c-cargo-git:/usr/local/cargo/git \
  -e RUSTFLAGS="-C target-feature=-soft-float,+vfp3d16,-d32,-neon" \
  -w /src \
  "$IMAGE" \
  cargo build --release --target armv7-unknown-linux-musleabi

echo "[build] 2/3 Building freestanding ARMv7 SMOD v2 plugin (AirDrop.mod)..."
docker run --rm \
  -v "$ROOT:/work" \
  -w /work/mod \
  "$IMAGE" \
  sh -c '
    set -e
    mkdir -p build
    FLAGS="-target thumbv7-none-eabi -mthumb -mcpu=cortex-a5 -mfpu=vfpv3-d16 -mfloat-abi=softfp -Os -ffreestanding -fno-builtin -fno-stack-protector -fomit-frame-pointer -fPIE -fvisibility=hidden -Wall -Wextra -Wno-unused-function -I."
    clang $FLAGS -c a7c_airdrop_mod.c -o build/a7c_airdrop_mod.o
    clang $FLAGS -c div.c -o build/div.o
    clang $FLAGS -c a7c_hooks.S -o build/a7c_hooks.o
    clang $FLAGS -c bssaddr.c -o build/bssaddr.o
    ld.lld -T mod_v2.ld --no-gc-sections -e a7c_airdrop_on --build-id=none -o build/a7c_airdrop_mod.elf build/a7c_airdrop_mod.o build/div.o build/a7c_hooks.o build/bssaddr.o
  '

python3 -B "$ROOT/mod/build_mod.py" --pack-only

echo "[build] 3/3 Staging verified SD-card layout into dist/..."
python3 -B "$ROOT/scripts/prepare_sd_airdrop.py"
