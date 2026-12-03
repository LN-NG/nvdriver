#!/bin/sh
# Compile the production GP106 owner, runtime and DMA bridge against offline fixtures.
set -eu
cd "$(dirname "$0")/../.."
export CCACHE_DIR="${CCACHE_DIR:-$PWD/target/ccache}"
task_out=target/gp106-runtime
mkdir -p "$task_out"
task_rustc=${RUSTC:-rustc}
# Reuse the offline extractor's artifacts only when all fixture inputs exist.
if [ ! -s target/firmware/nvidia-rs/580.178.04/gp106-acr.fw ] ||
   [ ! -s target/gp106-acr/image-1.bin ] ||
   [ ! -s target/gp106-acr/loader-code.bin ]; then
    "${REA_PYTHON:-python3}" tools/gp106/acr_firmware.py
fi
# Resolve the reference 580 object exactly as the offline oracles do, so an
# object supplied through NV_RS_580_BINARY (or the system /usr/src copy) is
# compared too, not only target/reference-580.178.04. The comparison stays
# optional: without an object the cached fixture above is all there is.
task_object=$(python3 -c 'import sys; sys.path.insert(0, "tools"); from _binary_path import resolve_580_binary; print(resolve_580_binary())')
if [ -f "$task_object" ]; then
    # Compare the standard packaging path with the original getter output.
    python3 tools/extract_gv100_firmware.py --rm-object "$task_object" --family gp106-acr --check
fi
cc -std=c11 -Wall -Wextra -Werror -pthread -Itests/dma-mock \
    -Dnv_rs_clock_store_alloc=fixture_dma_clock_alloc \
    -Dnv_rs_clock_store_free=fixture_dma_clock_free \
    -c tests/gp106-runtime/flush.c -o "$task_out/adapter.o"
"$task_rustc" --edition=2024 --crate-name nv_rs_abi --crate-type=rlib \
    src/common/abi/src/lib.rs -o "$task_out/libnv_rs_abi.rlib"
"$task_rustc" --edition=2024 -C opt-level=2 --crate-name nv_rs_core --crate-type=rlib \
    src/nvidia/src/lib.rs --extern nv_rs_abi="$task_out/libnv_rs_abi.rlib" \
    -o "$task_out/libnv_rs_core.rlib"
"$task_rustc" --edition=2024 -C opt-level=2 --test tests/gp106-runtime/fixture.rs \
    --extern nv_rs_abi="$task_out/libnv_rs_abi.rlib" \
    --extern nv_rs_core="$task_out/libnv_rs_core.rlib" -L dependency="$task_out" \
    -C relocation-model=static -C link-arg="$task_out/adapter.o" -C link-arg=-lpthread \
    -o "$task_out/runtime-test"
"$task_out/runtime-test" --test-threads=1
