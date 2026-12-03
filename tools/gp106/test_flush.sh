#!/bin/sh
# Selected GP106 flush owner, actual Rust/C DMA bridge, controlled OS/MMIO.
set -eu
cd "$(dirname "$0")/../.."
export CCACHE_DIR="${CCACHE_DIR:-$PWD/target/ccache}"
task_out=target/gp106-flush-runtime
mkdir -p "$task_out"
task_rustc=${RUSTC:-rustc}
cc -std=c11 -Wall -Wextra -Werror -pthread -Itests/dma-mock \
    -c tests/gp106-runtime/flush.c -o "$task_out/adapter.o"
"$task_rustc" --edition=2024 --crate-name nv_rs_abi --crate-type=rlib \
    src/common/abi/src/lib.rs -o "$task_out/libnv_rs_abi.rlib"
"$task_rustc" --edition=2024 -C opt-level=2 --crate-name nv_rs_core --crate-type=rlib \
    src/nvidia/src/lib.rs --extern nv_rs_abi="$task_out/libnv_rs_abi.rlib" \
    -o "$task_out/libnv_rs_core.rlib"
"$task_rustc" --edition=2024 -C opt-level=2 --test tests/gp106-runtime/flush.rs \
    --extern nv_rs_abi="$task_out/libnv_rs_abi.rlib" \
    --extern nv_rs_core="$task_out/libnv_rs_core.rlib" -L dependency="$task_out" \
    -C relocation-model=static -C link-arg="$task_out/adapter.o" -C link-arg=-lpthread -o "$task_out/flush-test"
"$task_out/flush-test" --test-threads=1
